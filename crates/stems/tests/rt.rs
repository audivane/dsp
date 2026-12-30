//! The audio-thread stage with a real worker on a fake model: exact
//! neutral, the remix, misses and recovery, delay switches, retirement and
//! no heap use on the audio path.

mod common;

#[path = "../../../test-support/no_alloc.rs"]
mod no_alloc;

#[global_allocator]
static ALLOCATOR: no_alloc::Counting = no_alloc::Counting::new(None);

use audivane_dsp_core::stems::MixTarget;
use audivane_protocol::StereoWidthShape;
use audivane_protocol::ipc::{StemControl, StemCrossfeed, StemDynamics, StemStereo, StemsLayout};
use audivane_stems::host::{StageParts, build_stage};
use audivane_stems::rt::{DelayTable, RtMsg, RtState, RtStatus, StemsRt, guard_frames};
use audivane_stems::worker::{RtEnds, Worker, produced_end};
use audivane_stems::{import, manifest::Manifest};
use common::*;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

const RATE: u32 = 48_000;
const D: usize = 7_200;
const BLOCK: usize = 1024;
/// The 5 ms stage fade at the test rate.
const FADE: usize = 240;

struct Rig {
    _root: TempDir,
    _worker: Worker,
    rt: StemsRt,
    ctl: rtrb::Producer<RtMsg>,
    retired: rtrb::Consumer<Box<RtEnds>>,
    status: Arc<RtStatus>,
    shared: Arc<audivane_stems::worker::Shared>,
    m: Manifest,
}

fn rig(d: usize) -> Rig {
    let src = TempDir::new("rt-src");
    write_package(src.path(), true, false, false, false);
    let root = TempDir::new("rt-root");
    let m = import::import_dir(src.path(), root.path(), &|_| {}).unwrap();
    let StageParts { worker, ends, .. } = build_stage(
        &root.path().join(&m.id),
        &m,
        StemsLayout::Four,
        RATE,
        audivane_stems::model::Threads::One,
    )
    .unwrap();
    let shared = ends.shared.clone();
    let (ctl, ctl_rx) = rtrb::RingBuffer::new(16);
    let (retire_tx, retired) = rtrb::RingBuffer::new(4);
    let status = Arc::new(RtStatus::default());
    let table = DelayTable::fixed(RATE, d);
    let rt = StemsRt::new(ends, table, ctl_rx, retire_tx, status.clone(), 8192, RATE);
    Rig {
        _root: root,
        _worker: worker,
        rt,
        ctl,
        retired,
        status,
        shared,
        m,
    }
}

/// Low tones (well inside the band the resamplers keep).
fn music(frames: usize, seed: u64) -> Vec<f32> {
    let mut s = seed;
    let f: Vec<f64> = (0..4)
        .map(|_| 80.0 + 4000.0 * f64::from(lcg(&mut s).abs()))
        .collect();
    (0..frames)
        .flat_map(|t| {
            let tt = t as f64 / f64::from(RATE);
            let v: f64 = f
                .iter()
                .map(|f| 0.1 * (std::f64::consts::TAU * f * tt).sin())
                .sum();
            [v as f32, (0.8 * v) as f32]
        })
        .collect()
}

/// Wait until the worker has the stems a block at source index `end`
/// needs (as a real-time source would allow).
fn wait_for(r: &Rig, need: u64) {
    let t0 = Instant::now();
    let epoch = r.shared.epoch.load(Ordering::Acquire);
    while produced_end(r.shared.produced.load(Ordering::Acquire), epoch).unwrap_or(0) < need {
        if t0.elapsed() > Duration::from_secs(5) {
            break;
        }
        std::thread::sleep(Duration::from_micros(200));
    }
}

/// Run `x` through the stage in blocks; `pace`: let the worker keep up.
fn play(r: &mut Rig, x: &[f32], pace: bool, from: usize) -> Vec<f32> {
    let mut out = Vec::with_capacity(x.len());
    for (b, chunk) in x.chunks(BLOCK * 2).enumerate() {
        r.rt.poll(true);
        let n = chunk.len() / 2;
        if pace {
            // Stems for this block's output end plus the guard.
            let end = (from + b * BLOCK + n) as u64;
            if end > D as u64 {
                wait_for(r, end - D as u64 + 240 + 1);
            }
        }
        out.extend_from_slice(r.rt.process(chunk, RATE));
    }
    out
}

fn mute(stem: usize) -> MixTarget {
    let mut c = vec![StemControl::default(); 4];
    c[stem].muted = true;
    let refs: Vec<Option<&StemControl>> = c.iter().map(Some).collect();
    MixTarget::design(&refs, f64::from(RATE))
}

#[test]
fn neutral_is_the_delayed_source_bit_for_bit() {
    let mut r = rig(D);
    let x = noise(RATE as usize * 2, 1);
    // Feed a first block so the stage's epoch starts.
    let y = play(&mut r, &x, true, 0);
    assert_eq!(r.rt.delay_frames(), D);
    // The stage arrives while the source plays: the unprocessed source
    // fades out over 5 ms (no step to silence), a gap of D, a 5 ms fade
    // in, then exact.
    for t in 0..FADE {
        assert!(y[t * 2].abs() <= x[t * 2].abs(), "fade-out frame {t}");
    }
    assert!(y[FADE * 2 - 2].abs() < 0.01 + x[FADE * 2 - 2].abs() / 100.0);
    assert!(y[FADE * 2..(FADE + D) * 2].iter().all(|v| *v == 0.0));
    for t in D + 2 * FADE..x.len() / 2 {
        assert_eq!(y[t * 2], x[(t - D) * 2], "frame {t}");
        assert_eq!(y[t * 2 + 1], x[(t - D) * 2 + 1]);
    }
}

#[test]
fn a_muted_stem_leaves_the_rest_after_warm_up() {
    let mut r = rig(D);
    r.rt.poll(true);
    r.ctl
        .push(RtMsg::Mix {
            target: mute(0),
            rate: RATE,
        })
        .ok()
        .unwrap();
    let x = music(RATE as usize * 2, 2);
    let y = play(&mut r, &x, true, 0);
    // Warm-up (0.5 s of stems) and a 20 ms fade in.
    let from = D + RATE as usize / 2 + 2000;
    let mut worst = 0.0f32;
    for t in from..x.len() / 2 {
        worst = worst.max((y[t * 2] - 0.9 * x[(t - D) * 2]).abs());
    }
    assert!(worst < 1e-4, "remix error {worst}");
    assert_eq!(
        RtState::from_u8(r.status.state.load(Ordering::Relaxed)),
        RtState::Active
    );
    assert_eq!(r.status.misses.load(Ordering::Relaxed), 0);
}

#[test]
fn misses_fade_to_the_delayed_source_and_recover() {
    let mut r = rig(D);
    r.rt.poll(true);
    let _ = r.ctl.push(RtMsg::Mix {
        target: mute(0),
        rate: RATE,
    });
    let x = music(RATE as usize * 4, 3);
    let n1 = RATE as usize;
    let y1 = play(&mut r, &x[..n1 * 2], true, 0);
    // Run ahead of the worker: misses.
    let n2 = RATE as usize;
    let y2 = play(&mut r, &x[n1 * 2..(n1 + n2) * 2], false, n1);
    assert!(r.status.misses.load(Ordering::Relaxed) > 0);
    // The step at a miss stays small: the delta fades over the guard.
    let y: Vec<f32> = y1.iter().chain(&y2).copied().collect();
    let max_step = y
        .chunks(2)
        .collect::<Vec<_>>()
        .windows(2)
        .map(|w| (w[1][0] - w[0][0]).abs())
        .fold(0.0f32, f32::max);
    let x_step = x
        .chunks(2)
        .collect::<Vec<_>>()
        .windows(2)
        .map(|w| (w[1][0] - w[0][0]).abs())
        .fold(0.0f32, f32::max);
    assert!(
        max_step < 1.2 * x_step + 0.01,
        "step {max_step} against the source's {x_step}"
    );
    // Keeping up again: the remix returns.
    let y3 = play(&mut r, &x[(n1 + n2) * 2..], true, n1 + n2);
    let base = n1 + n2;
    let tail = y3.len() / 2;
    let mut worst = 0.0f32;
    for t in tail - RATE as usize / 4..tail {
        worst = worst.max((y3[t * 2] - 0.9 * x[(base + t - D) * 2]).abs());
    }
    assert!(worst < 1e-4, "after recovery {worst}");
    assert!(r.status.fallback_frames.load(Ordering::Relaxed) > 0);
}

fn compressed(stem: usize, threshold_db: f64) -> MixTarget {
    let mut c = vec![StemControl::default(); 4];
    c[stem].dynamics = Some(StemDynamics {
        threshold_db,
        ratio: 8.0,
        attack_ms: 1.0,
        release_ms: 100.0,
        knee_db: 0.0,
        makeup_db: 6.0,
        enabled: true,
    });
    let refs: Vec<Option<&StemControl>> = c.iter().map(Some).collect();
    MixTarget::design(&refs, f64::from(RATE))
}

/// A compressor on a stem: its gain reduction is reported, and a miss
/// still fades without a step over the same short guard.
#[test]
fn a_compressor_reports_gain_reduction_and_misses_stay_smooth() {
    let mut r = rig(D);
    let _ = r.ctl.push(RtMsg::Delays(DelayTable::fixed(RATE, D)));
    let _ = r.ctl.push(RtMsg::Mix {
        target: compressed(0, -40.0),
        rate: RATE,
    });
    r.rt.poll(true);
    let x = music(RATE as usize * 3, 21);
    // Paced with a 20 ms lead.
    let n1 = RATE as usize * 3 / 2;
    let mut y = Vec::new();
    for (b, chunk) in x[..n1 * 2].chunks(BLOCK * 2).enumerate() {
        r.rt.poll(true);
        let end = (b * BLOCK + chunk.len() / 2) as u64;
        if end > D as u64 {
            wait_for(&r, end - D as u64 + 960 + 1);
        }
        y.extend_from_slice(r.rt.process(chunk, RATE));
    }
    assert_eq!(
        RtState::from_u8(r.status.state.load(Ordering::Relaxed)),
        RtState::Active
    );
    let gr = r.status.take_gain_reduction();
    assert!(gr[0].is_some_and(|g| g > 3.0), "{gr:?}");
    assert_eq!(gr[1], None);
    // Run ahead of the worker: misses fade the compressed delta out.
    let y2 = play(&mut r, &x[n1 * 2..], false, n1);
    assert!(r.status.misses.load(Ordering::Relaxed) > 0);
    y.extend_from_slice(&y2);
    let max_step = y
        .chunks(2)
        .collect::<Vec<_>>()
        .windows(2)
        .map(|w| (w[1][0] - w[0][0]).abs())
        .fold(0.0f32, f32::max);
    let x_step = x
        .chunks(2)
        .collect::<Vec<_>>()
        .windows(2)
        .map(|w| (w[1][0] - w[0][0]).abs())
        .fold(0.0f32, f32::max);
    assert!(
        max_step < 1.5 * x_step + 0.01,
        "step {max_step} against the source's {x_step}"
    );
}

/// Stem 0 alone: the rest and the residual muted, a silent fallback.
fn solo_stem0() -> MixTarget {
    let mut c = vec![StemControl::default(); 4];
    for x in &mut c[1..] {
        x.muted = true;
    }
    let muted = StemControl {
        muted: true,
        ..StemControl::default()
    };
    let refs: Vec<Option<&StemControl>> = c.iter().map(Some).collect();
    MixTarget::design(&refs, f64::from(RATE)).with_residual(Some(&muted), true)
}

/// With the residual muted the stage plays only the chosen stems, silence
/// while they warm up or miss (the muted material never returns), and the
/// source again for a measurement.
#[test]
fn a_muted_residual_plays_the_stems_or_silence() {
    let mut r = rig(D);
    let _ = r.ctl.push(RtMsg::Mix {
        target: solo_stem0(),
        rate: RATE,
    });
    r.rt.poll(true);
    let x = music(RATE as usize * 4, 31);
    let n1 = RATE as usize * 3 / 2;
    let y1 = play(&mut r, &x[..n1 * 2], true, 0);
    // The first fade is the undelayed source leaving (the stage arrives at
    // delay 0); then silence through the gap, the fade in and the warm-up.
    let warm = D + RATE as usize / 2;
    let loud: Vec<usize> = (FADE..warm).filter(|&t| y1[t * 2] != 0.0).collect();
    assert!(
        loud.is_empty(),
        "{} loud from {:?} to {:?}",
        loud.len(),
        loud.first(),
        loud.last()
    );
    // Then stem 0 alone (the fake model's stem 0 is a tenth of the source).
    let mut worst = 0.0f32;
    for t in warm + 2000..n1 {
        worst = worst.max((y1[t * 2] - 0.1 * x[(t - D) * 2]).abs());
    }
    assert!(worst < 1e-4, "solo error {worst}");
    // Misses: the output fades to silence, never back to the source.
    let n2 = RATE as usize;
    let y2 = play(&mut r, &x[n1 * 2..(n1 + n2) * 2], false, n1);
    assert!(r.status.misses.load(Ordering::Relaxed) > 0);
    let quiet = x.iter().fold(0.0f32, |a, v| a.max(v.abs())) * 0.1 + 1e-3;
    assert!(y2.iter().all(|v| v.abs() <= quiet));
    assert!(y2.contains(&0.0));
    // A measurement: the source returns (a 20 ms ramp), then exactly.
    let mut y3 = Vec::new();
    let base = n1 + n2;
    for (b, chunk) in x[base * 2..].chunks(BLOCK * 2).enumerate() {
        r.rt.poll(true);
        wait_for(&r, (base + (b + 1) * BLOCK - D + FADE + 1) as u64);
        r.rt.set_neutral(true);
        y3.extend_from_slice(r.rt.process(chunk, RATE));
    }
    for t in BLOCK + 960..y3.len() / 2 {
        assert_eq!(y3[t * 2], x[(base + t - D) * 2], "frame {t}");
    }
}

#[test]
fn retiring_returns_the_undelayed_source_exactly() {
    let mut r = rig(D);
    let x = music(RATE as usize, 4);
    let _ = play(&mut r, &x, true, 0);
    r.ctl.push(RtMsg::Retire).ok().unwrap();
    let x2 = music(RATE as usize / 2, 5);
    let y = play(&mut r, &x2, false, RATE as usize);
    assert!(r.rt.retired());
    assert_eq!(r.rt.delay_frames(), 0);
    // A 5 ms fade out, the switch, a 5 ms fade in, then the input itself.
    let settled = 2 * 240 + BLOCK;
    assert_eq!(&y[settled * 2..], &x2[settled * 2..]);
    let link = r.rt.take_link();
    assert!(link.is_some());
    assert!(r.retired.pop().is_err(), "nothing else handed back");
}

#[test]
fn a_switch_while_idle_is_immediate() {
    let mut r = rig(D);
    r.rt.poll(false);
    assert_eq!(r.rt.delay_frames(), D);
    r.ctl.push(RtMsg::Retire).ok().unwrap();
    r.rt.poll(false);
    assert!(r.rt.retired());
    let x = music(BLOCK, 6);
    let y = r.rt.process(&x, RATE).to_vec();
    assert_eq!(y, x);
}

#[test]
fn a_gap_restarts_without_stale_audio() {
    let mut r = rig(D);
    let x = music(RATE as usize, 7);
    let _ = play(&mut r, &x, true, 0);
    let resets = r.status.resets.load(Ordering::Relaxed);
    r.rt.note_gap();
    let x2 = noise(RATE as usize / 2, 8);
    let y = play(&mut r, &x2, true, 0);
    assert!(r.status.resets.load(Ordering::Relaxed) > resets);
    // Nothing from before the gap plays: silence for D, then the new
    // stream faded in.
    assert!(y[..D * 2].iter().all(|v| *v == 0.0));
    for t in D + 240..y.len() / 2 {
        assert_eq!(y[t * 2], x2[(t - D) * 2]);
    }
}

#[test]
fn the_audio_path_does_not_allocate() {
    let mut r = rig(D);
    let x = music(RATE as usize * 2, 9);
    // Warm everything up (first epoch, first mix) outside the count.
    let _ = play(&mut r, &x[..RATE as usize], true, 0);
    let _ = r.ctl.push(RtMsg::Mix {
        target: mute(1),
        rate: RATE,
    });
    // Stereo edits on the way (designed here, off the audio thread): a
    // crossfade, a change pending behind it and a return to neutral.
    let stereo = |width: f64, pan: f64, crossfeed: StemCrossfeed| {
        let mut c = vec![StemControl::default(); 4];
        c[2].stereo = Some(StemStereo {
            width,
            pan,
            crossfeed,
            width_shape: StereoWidthShape::AboveBass,
            ..StemStereo::default()
        });
        let refs: Vec<Option<&StemControl>> = c.iter().map(Some).collect();
        MixTarget::design(&refs, f64::from(RATE))
    };
    let edits = [
        stereo(1.6, 0.3, StemCrossfeed::Linkwitz),
        stereo(0.4, -0.5, StemCrossfeed::Bs2bChuMoy),
        mute(1),
        compressed(0, -40.0),
        compressed(0, -30.0),
        solo_stem0(),
    ];
    let mut out = vec![0.0f32; x.len()];
    let half = x.len() / 2 / 2;
    let blocks: Vec<(usize, usize)> = (half..x.len() / 2)
        .step_by(BLOCK)
        .map(|s| (s, BLOCK.min(x.len() / 2 - s)))
        .collect();
    for (i, &(s, n)) in blocks.iter().enumerate() {
        if i % 4 == 0 && i < blocks.len() / 2 {
            wait_for(&r, (s + n).saturating_sub(D) as u64 + 241);
        }
        if let Some(e) = [4, 5, 20, 24, 25, 30].iter().position(|&at| at == i) {
            let _ = r.ctl.push(RtMsg::Mix {
                target: edits[e],
                rate: RATE,
            });
        }
        if i == blocks.len() / 2 {
            r.rt.note_gap();
        }
        no_alloc::arm();
        r.rt.poll(true);
        let y = r.rt.process(&x[s * 2..(s + n) * 2], RATE);
        out[s * 2..(s + n) * 2].copy_from_slice(y);
        let count = no_alloc::disarm();
        assert_eq!(
            count, 0,
            "block {i}: {count} heap operations on the audio path"
        );
    }
    // A measurement with a delay change waiting, its end (the switch, a
    // gap), a larger block, one past the scratch, and a new stream.
    let table = DelayTable::fixed(RATE, D + 4800);
    let _ = r.ctl.push(RtMsg::Delays(table));
    let big = music(10_000, 14);
    for i in 0..12 {
        no_alloc::arm();
        r.rt.poll(true);
        r.rt.set_neutral(i < 4);
        let _ = match i {
            6 => r.rt.process(&x[..4 * BLOCK * 2], RATE),
            7 => r.rt.process(&big, RATE),
            _ => r.rt.process(&x[..BLOCK * 2], RATE),
        };
        if i == 9 {
            r.rt.reset();
        }
        let count = no_alloc::disarm();
        assert_eq!(count, 0, "step {i}: {count} heap operations");
    }
    assert_eq!(r.rt.delay_frames(), D + 4800);
    no_alloc::arm();
    let _ = r.ctl.push(RtMsg::Retire);
    r.rt.poll(true);
    let _ = r.rt.process(&x[..BLOCK * 2], RATE);
    let count = no_alloc::disarm();
    assert_eq!(count, 0);
    let _ = r.m;
}

/// A measurement: the delta fades out, the output is the delayed source
/// bit for bit, and a delay change waits until it ends.
#[test]
fn a_measurement_plays_neutral_and_holds_the_delay() {
    let mut r = rig(D);
    r.rt.poll(true);
    let _ = r.ctl.push(RtMsg::Mix {
        target: mute(0),
        rate: RATE,
    });
    let x = music(RATE as usize * 3, 10);
    let n1 = RATE as usize * 3 / 2;
    let y1 = play(&mut r, &x[..n1 * 2], true, 0);
    assert_eq!(
        RtState::from_u8(r.status.state.load(Ordering::Relaxed)),
        RtState::Active
    );
    assert!((y1[(n1 - 1) * 2] - 0.9 * x[(n1 - 1 - D) * 2]).abs() < 1e-4);
    // A longer delay arrives during the measurement.
    let table = DelayTable::fixed(RATE, D + 4800);
    r.ctl.push(RtMsg::Delays(table)).ok().unwrap();
    let mut y = Vec::new();
    for (b, chunk) in x[n1 * 2..].chunks(BLOCK * 2).enumerate() {
        r.rt.poll(true);
        wait_for(&r, (n1 + (b + 1) * BLOCK - D + FADE + 1) as u64);
        r.rt.set_neutral(true);
        y.extend_from_slice(r.rt.process(chunk, RATE));
        assert_eq!(r.rt.delay_frames(), D, "held while measuring");
    }
    // After the guard fade: exactly the delayed source.
    for t in FADE..y.len() / 2 {
        assert_eq!(y[t * 2], x[(n1 + t - D) * 2], "frame {t}");
        assert_eq!(y[t * 2 + 1], x[(n1 + t - D) * 2 + 1]);
    }
    assert_eq!(r.status.misses.load(Ordering::Relaxed), 0);
    // It ends: the change applies.
    r.rt.set_neutral(false);
    r.rt.poll(true);
    let _ = r.rt.process(&x[..BLOCK * 2], RATE);
    let _ = r.rt.process(&x[..BLOCK * 2], RATE);
    assert_eq!(r.rt.delay_frames(), D + 4800);
}

/// A longer delay while music plays: a fade out, a gap of the difference
/// and a fade in where the source left off (nothing repeats).
#[test]
fn a_longer_delay_leaves_a_gap_instead_of_repeating() {
    let mut r = rig(D);
    let x = music(RATE as usize * 2, 11);
    let n1 = RATE as usize;
    let _ = play(&mut r, &x[..n1 * 2], true, 0);
    let d2 = D + 4800;
    let table = DelayTable::fixed(RATE, d2);
    r.ctl.push(RtMsg::Delays(table)).ok().unwrap();
    let y = play(&mut r, &x[n1 * 2..], false, n1);
    assert_eq!(r.rt.delay_frames(), d2);
    // Faded out over 5 ms at D, silent for d2 − D, faded in at d2.
    for t in 0..FADE {
        assert!(y[t * 2].abs() <= x[(n1 + t - D) * 2].abs() + 1e-6);
    }
    assert!(y[FADE * 2..(FADE + d2 - D) * 2].iter().all(|v| *v == 0.0));
    for t in FADE + d2 - D + FADE..y.len() / 2 {
        assert_eq!(y[t * 2], x[(n1 + t - d2) * 2], "frame {t}");
    }
}

/// Retiring while the remix plays: the remix fades with the output instead
/// of stepping back to the unmixed source first.
#[test]
fn retiring_fades_the_remix_out_with_the_output() {
    let mut r = rig(D);
    r.rt.poll(true);
    let _ = r.ctl.push(RtMsg::Mix {
        target: mute(0),
        rate: RATE,
    });
    let x = music(RATE as usize * 2, 12);
    let n1 = RATE as usize * 3 / 2;
    let _ = play(&mut r, &x[..n1 * 2], true, 0);
    assert_eq!(
        RtState::from_u8(r.status.state.load(Ordering::Relaxed)),
        RtState::Active
    );
    r.ctl.push(RtMsg::Retire).ok().unwrap();
    let y = play(&mut r, &x[n1 * 2..], true, n1);
    for t in 0..FADE {
        let dry = x[(n1 + t - D) * 2];
        if dry.abs() > 0.05 {
            let ratio = y[t * 2] / dry;
            assert!(ratio <= 0.9 + 1e-3, "frame {t}: {ratio}");
        }
    }
    assert!(r.rt.retired());
}

/// The largest block of each stream is published; a block larger than the
/// stage's scratch passes unchanged, counts as a miss and restarts the
/// history.
#[test]
fn block_sizes_are_tracked_and_oversize_blocks_pass() {
    let mut r = rig(D);
    r.rt.poll(true);
    let x = music(20_000, 13);
    let (s0, n) = r.status.blocks();
    assert_eq!(n, 0);
    let _ = r.rt.process(&x[..BLOCK * 2], RATE);
    assert_eq!(r.status.blocks(), (s0, BLOCK as u32));
    let _ = r.rt.process(&x[..2 * BLOCK * 2], RATE);
    let _ = r.rt.process(&x[..BLOCK * 2], RATE);
    assert_eq!(r.status.blocks(), (s0, 2 * BLOCK as u32), "grows only");
    r.rt.reset();
    assert_eq!(r.status.blocks(), (s0 + 1, 0), "a new stream");
    let misses = r.status.misses.load(Ordering::Relaxed);
    let big = &x[..10_000 * 2];
    let y = r.rt.process(big, RATE);
    assert_eq!(y, big);
    assert_eq!(r.status.misses.load(Ordering::Relaxed), misses + 1);
    assert_eq!(r.status.blocks(), (s0 + 1, 10_000));
    // The next block starts over: silence until the delay has history.
    let y = r.rt.process(&x[..BLOCK * 2], RATE).to_vec();
    assert!(y.iter().all(|v| *v == 0.0));
}

/// Swaps queued faster than the control side takes links back: the links
/// that do not fit wait on the stage and go out later (none is dropped on
/// the audio thread).
#[test]
fn links_that_do_not_fit_wait_for_room() {
    let src = TempDir::new("rt-src-links");
    write_package(src.path(), true, false, false, false);
    let root = TempDir::new("rt-root-links");
    let m = import::import_dir(src.path(), root.path(), &|_| {}).unwrap();
    let mut workers = Vec::new();
    let mut ends = Vec::new();
    for _ in 0..5 {
        let StageParts {
            worker, ends: e, ..
        } = build_stage(
            &root.path().join(&m.id),
            &m,
            StemsLayout::Four,
            RATE,
            audivane_stems::model::Threads::One,
        )
        .unwrap();
        workers.push(worker);
        ends.push(e);
    }
    let first = ends.remove(0);
    let (mut ctl, ctl_rx) = rtrb::RingBuffer::new(16);
    let (retire_tx, mut retired) = rtrb::RingBuffer::new(2);
    let table = DelayTable::fixed(RATE, D);
    let status = Arc::new(RtStatus::default());
    let mut rt = StemsRt::new(first, table, ctl_rx, retire_tx, status, 8192, RATE);
    // Four swaps in one poll: three replaced pending swaps come back, one
    // of them does not fit.
    for e in ends {
        ctl.push(RtMsg::Swap(e)).ok().unwrap();
    }
    no_alloc::arm();
    rt.poll(false);
    let count = no_alloc::disarm();
    assert_eq!(count, 0, "nothing freed on the audio thread");
    let mut back = 0;
    while retired.pop().is_ok() {
        back += 1;
    }
    assert_eq!(back, 2);
    rt.poll(false);
    while retired.pop().is_ok() {
        back += 1;
    }
    assert_eq!(back, 3, "the stranded link went out on the next poll");
    drop(rt);
    drop(workers);
}

/// The worker dropped a chunk (its ring was full) and moved on: the stems
/// after it do not cover the hole, so the stage takes the miss fade before
/// it instead of cutting the remix at it, and counts the miss.
#[test]
fn a_hole_in_the_stems_is_a_miss_with_a_fade() {
    use audivane_stems::worker::{OutChunk, Shared, pack_produced};
    const N: usize = 110_000;
    const HOLE: (usize, usize) = (59 * 1024, 60 * 1024);
    let stems = 4;
    let (in_samples, _in_rx) = rtrb::RingBuffer::<f32>::new(N * 2 + 4096);
    let (in_ctl, _ctl_rx) = rtrb::RingBuffer::new(1024);
    let (mut out_tx, out_samples) = rtrb::RingBuffer::<f32>::new(N * stems * 2);
    let (mut chunk_tx, out_ctl) = rtrb::RingBuffer::<OutChunk>::new(4096);
    let shared = Arc::new(Shared::default());
    let link = Box::new(RtEnds {
        in_samples,
        in_ctl,
        out_samples,
        out_ctl,
        thread: std::thread::current(),
        shared: shared.clone(),
        stems,
        slots: stems,
    });
    let (mut ctl, ctl_rx) = rtrb::RingBuffer::new(16);
    let (retire_tx, _retired) = rtrb::RingBuffer::new(4);
    let table = DelayTable::fixed(RATE, D);
    let status = Arc::new(RtStatus::default());
    let mut rt = StemsRt::new(link, table, ctl_rx, retire_tx, status.clone(), 8192, RATE);
    ctl.push(RtMsg::Mix {
        target: mute(0),
        rate: RATE,
    })
    .ok()
    .unwrap();
    rt.poll(true);
    let epoch = shared.epoch.load(Ordering::Acquire);
    // A steady source; the first stem is all of it, the rest silent, so
    // with the first muted the remix is silence.
    let x = vec![0.5f32; N * 2];
    let mut frame = vec![0.0f32; stems * 2];
    frame[0] = 0.5;
    frame[1] = 0.5;
    for start in (0..N).step_by(1024) {
        let n = 1024.min(N - start);
        if start >= HOLE.0 && start < HOLE.1 {
            continue;
        }
        for _ in 0..n {
            for v in &frame {
                out_tx.push(*v).unwrap();
            }
        }
        chunk_tx
            .push(OutChunk {
                epoch,
                start: start as u64,
                frames: n as u32,
            })
            .unwrap();
    }
    shared
        .produced
        .store(pack_produced(epoch, N as u64), Ordering::Release);
    let mut y = Vec::with_capacity(N * 2);
    for chunk in x.chunks(BLOCK * 2) {
        rt.poll(true);
        y.extend_from_slice(rt.process(chunk, RATE));
    }
    // The remix played (silence) before the hole and after it.
    let at = |t: usize| y[(t + D) * 2];
    assert!(at(HOLE.0 - 2000).abs() < 1e-3, "{}", at(HOLE.0 - 2000));
    assert!(at(N - D - 2000).abs() < 1e-3);
    assert!(
        at(HOLE.0 + 500).abs() > 0.49,
        "the source while the stems are missing"
    );
    assert!(status.misses.load(Ordering::Relaxed) >= 1);
    // No step anywhere: every change ramps.
    let step = y
        .chunks(2)
        .collect::<Vec<_>>()
        .windows(2)
        .map(|w| (w[1][0] - w[0][0]).abs())
        .fold(0.0f32, f32::max);
    assert!(step < 0.01, "a step of {step}");
}

/// Retiring while the stage is not heard (Direct, DSP off): it retires at
/// once instead of waiting for blocks it never gets.
#[test]
fn a_stage_retired_while_not_heard_retires_at_once() {
    let mut r = rig(D);
    let x = music(RATE as usize / 2, 15);
    let _ = play(&mut r, &x, true, 0);
    r.ctl.push(RtMsg::Retire).ok().unwrap();
    r.rt.poll(true);
    assert!(!r.rt.retired());
    r.rt.note_gap();
    r.rt.poll(true);
    assert!(r.rt.retired());
    assert_eq!(r.rt.delay_frames(), 0);
}

/// A measurement arms while a delay switch fades out: the fade reverses
/// and the delay stays until the measurement ends.
#[test]
fn a_measurement_arming_mid_fade_keeps_the_delay() {
    let mut r = rig(D);
    let x = music(RATE as usize * 2, 16);
    let n1 = RATE as usize;
    let _ = play(&mut r, &x[..n1 * 2], true, 0);
    let table = DelayTable::fixed(RATE, D + 4800);
    r.ctl.push(RtMsg::Delays(table)).ok().unwrap();
    r.rt.poll(true);
    // Part of the fade out.
    let mut at = n1;
    let _ = r.rt.process(&x[at * 2..(at + 100) * 2], RATE);
    at += 100;
    let mut out = Vec::new();
    for _ in 0..8 {
        r.rt.poll(true);
        r.rt.set_neutral(true);
        out.extend_from_slice(r.rt.process(&x[at * 2..(at + BLOCK) * 2], RATE));
        at += BLOCK;
        assert_eq!(r.rt.delay_frames(), D, "held");
    }
    // Faded back in on the same delay: the delayed source, exactly.
    for t in FADE..out.len() / 2 {
        assert_eq!(out[t * 2], x[(n1 + 100 + t - D) * 2], "frame {t}");
    }
    r.rt.set_neutral(false);
    r.rt.poll(true);
    let _ = r.rt.process(&x[at * 2..(at + BLOCK) * 2], RATE);
    assert_eq!(r.rt.delay_frames(), D + 4800);
}

/// The same with a muted stem: the reversal keeps fading the delta out with
/// the output instead of dropping it (and later bringing it back) at once.
#[test]
fn a_measurement_arming_mid_fade_with_a_mix_does_not_step() {
    let mut r = rig(D);
    r.rt.poll(true);
    let _ = r.ctl.push(RtMsg::Mix {
        target: mute(0),
        rate: RATE,
    });
    // A slow sine: its own steps are small, so a jump of the delta (the
    // fake model's stem 0 is a tenth of the source) stands out.
    let x: Vec<f32> = (0..RATE as usize * 2)
        .flat_map(|t| {
            let v = 0.8 * (std::f64::consts::TAU * 50.0 * t as f64 / f64::from(RATE)).sin();
            [v as f32, v as f32]
        })
        .collect();
    let n1 = RATE as usize;
    let mut y = play(&mut r, &x[..n1 * 2], true, 0);
    let table = DelayTable::fixed(RATE, D + 4800);
    r.ctl.push(RtMsg::Delays(table)).ok().unwrap();
    r.rt.poll(true);
    let mut at = n1;
    // About half of the 5 ms fade out.
    y.extend_from_slice(r.rt.process(&x[at * 2..(at + 120) * 2], RATE));
    at += 120;
    for _ in 0..16 {
        r.rt.poll(true);
        r.rt.set_neutral(true);
        y.extend_from_slice(r.rt.process(&x[at * 2..(at + BLOCK) * 2], RATE));
        at += BLOCK;
    }
    let step = |v: &[f32]| {
        v.chunks(2)
            .collect::<Vec<_>>()
            .windows(2)
            .map(|w| (w[1][0] - w[0][0]).abs())
            .fold(0.0f32, f32::max)
    };
    let (max_step, x_step) = (step(&y), step(&x[..at * 2]));
    // The 5 ms output fade adds at most 0.8 / 240 per frame.
    assert!(
        max_step < 2.0 * x_step + 0.002,
        "step {max_step} against the source's {x_step}"
    );
    assert_eq!(r.rt.delay_frames(), D, "held");
}

/// A second, longer delay arrives during the first switch's gap: the gap
/// grows by the difference and the output still carries on where it faded
/// out (nothing repeats).
#[test]
fn a_second_longer_delay_during_the_gap_does_not_repeat() {
    let mut r = rig(D);
    let x = music(RATE as usize * 2, 17);
    let n1 = RATE as usize;
    let _ = play(&mut r, &x[..n1 * 2], true, 0);
    let (d2, d3) = (D + 2400, D + 4800);
    let delays = |d: usize| {
        let t = DelayTable::fixed(RATE, d);
        RtMsg::Delays(t)
    };
    r.ctl.push(delays(d2)).ok().unwrap();
    let mut y = Vec::new();
    let mut at = n1;
    for b in 0..RATE as usize / 2 / BLOCK {
        if b == 2 {
            // Inside the gap (it ends FADE + 2400 frames in).
            let _ = r.ctl.push(delays(d3));
        }
        r.rt.poll(true);
        y.extend_from_slice(r.rt.process(&x[at * 2..(at + BLOCK) * 2], RATE));
        at += BLOCK;
    }
    assert_eq!(r.rt.delay_frames(), d3);
    let gap = d3 - D;
    assert!(y[FADE * 2..(FADE + gap) * 2].iter().all(|v| *v == 0.0));
    // Resumes at the source frame the fade out reached.
    for t in FADE + gap + FADE..y.len() / 2 {
        assert_eq!(y[t * 2], x[(n1 + t - d3) * 2], "frame {t}");
    }
}

/// A longer delay set while paused: on resume the output leaves a gap of
/// the difference and carries on where it paused.
#[test]
fn a_longer_delay_set_while_paused_does_not_repeat() {
    let mut r = rig(D);
    let x = music(RATE as usize * 2, 18);
    let n1 = RATE as usize;
    let _ = play(&mut r, &x[..n1 * 2], true, 0);
    let table = DelayTable::fixed(RATE, D + 4800);
    r.ctl.push(RtMsg::Delays(table)).ok().unwrap();
    r.rt.poll(false);
    assert_eq!(r.rt.delay_frames(), D + 4800, "at once while paused");
    let y = play(&mut r, &x[n1 * 2..(n1 + RATE as usize / 2) * 2], false, n1);
    assert!(y[..4800 * 2].iter().all(|v| *v == 0.0));
    for t in 4800 + FADE..y.len() / 2 {
        assert_eq!(y[t * 2], x[(n1 + t - D - 4800) * 2], "frame {t}");
    }
}

/// A worker that keeps up exactly: before each callback it has delivered
/// the stems of every frame fed so far, `lag` frames behind (stem 0 is the
/// source, the others silent).
struct FakeWorker {
    /// The stage's control end (kept alive with it).
    ctl: rtrb::Producer<RtMsg>,
    in_rx: rtrb::Consumer<f32>,
    ctl_rx: rtrb::Consumer<audivane_stems::worker::InMsg>,
    out_tx: rtrb::Producer<f32>,
    chunk_tx: rtrb::Producer<audivane_stems::worker::OutChunk>,
    epoch: u32,
    src: Vec<f32>,
    out: u64,
    lag: usize,
}

impl FakeWorker {
    fn deliver(&mut self) {
        use audivane_stems::worker::{InMsg, OutChunk};
        while let Ok(msg) = self.ctl_rx.pop() {
            match msg {
                InMsg::Reset { epoch, .. } => {
                    self.epoch = epoch;
                    self.src.clear();
                    self.out = 0;
                }
                InMsg::Frames { frames, epoch } => {
                    for _ in 0..frames as usize * 2 {
                        let v = self.in_rx.pop().unwrap();
                        if epoch == self.epoch {
                            self.src.push(v);
                        }
                    }
                }
            }
        }
        let have = (self.src.len() / 2).saturating_sub(self.lag) as u64;
        if have > self.out {
            for t in self.out..have {
                let t = t as usize;
                for v in [
                    self.src[t * 2],
                    self.src[t * 2 + 1],
                    0.0,
                    0.0,
                    0.0,
                    0.0,
                    0.0,
                    0.0,
                ] {
                    self.out_tx.push(v).unwrap();
                }
            }
            self.chunk_tx
                .push(OutChunk {
                    epoch: self.epoch,
                    start: self.out,
                    frames: (have - self.out) as u32,
                })
                .unwrap();
            self.out = have;
        }
    }
}

fn fake_stage(table: DelayTable, lag: usize) -> (StemsRt, FakeWorker, Arc<RtStatus>) {
    use audivane_stems::worker::Shared;
    let n = RATE as usize * 20;
    let (in_samples, in_rx) = rtrb::RingBuffer::<f32>::new(n * 2);
    let (in_ctl, ctl_rx) = rtrb::RingBuffer::new(1 << 16);
    let (out_tx, out_samples) = rtrb::RingBuffer::<f32>::new(n * 8);
    let (chunk_tx, out_ctl) = rtrb::RingBuffer::new(1 << 16);
    let link = Box::new(RtEnds {
        in_samples,
        in_ctl,
        out_samples,
        out_ctl,
        thread: std::thread::current(),
        shared: Arc::new(Shared::default()),
        stems: 4,
        slots: 4,
    });
    let (mut ctl, ctl_rx2) = rtrb::RingBuffer::new(16);
    let (retire_tx, _retired) = rtrb::RingBuffer::new(4);
    let status = Arc::new(RtStatus::default());
    let rt = StemsRt::new(link, table, ctl_rx2, retire_tx, status.clone(), 8192, RATE);
    ctl.push(RtMsg::Mix {
        target: mute(0),
        rate: RATE,
    })
    .ok()
    .unwrap();
    let w = FakeWorker {
        ctl,
        in_rx,
        ctl_rx,
        out_tx,
        chunk_tx,
        epoch: u32::MAX,
        src: Vec::new(),
        out: 0,
        lag,
    };
    (rt, w, status)
}

/// Feed `blocks` blocks of `n` frames from source index `at`, the worker
/// keeping up as [`FakeWorker`] does.
fn run_fake(rt: &mut StemsRt, w: &mut FakeWorker, at: &mut usize, blocks: usize, n: usize) {
    let x = music(*at + blocks * n, 31);
    for _ in 0..blocks {
        w.deliver();
        rt.poll(true);
        let _ = rt.process(&x[*at * 2..(*at + n) * 2], RATE);
        *at += n;
    }
}

const LAG: usize = 300;

/// The floor `D = Q + lag + F`: a worker that finishes each block by the
/// next callback never misses there, and one frame less always does.
#[test]
fn the_floor_holds_with_a_worker_one_block_behind_and_not_a_frame_less() {
    let floor = BLOCK + LAG + guard_frames(RATE);
    let secs = RATE as usize / BLOCK;
    let (mut rt, mut w, status) = fake_stage(DelayTable::fixed(RATE, floor), LAG);
    let mut at = 0;
    run_fake(&mut rt, &mut w, &mut at, 3 * secs, BLOCK);
    assert_eq!(
        RtState::from_u8(status.state.load(Ordering::Relaxed)),
        RtState::Active
    );
    assert_eq!(status.misses.load(Ordering::Relaxed), 0);
    assert_eq!(status.fallback_frames.load(Ordering::Relaxed), 0);
    // The worker one frame later: every block misses.
    w.lag = LAG + 1;
    run_fake(&mut rt, &mut w, &mut at, secs, BLOCK);
    assert!(status.misses.load(Ordering::Relaxed) > 0);
    assert!(status.fallback_frames.load(Ordering::Relaxed) > 0);

    // One frame under the floor from the start: the remix never plays.
    let (mut rt, mut w, status) = fake_stage(DelayTable::fixed(RATE, floor - 1), LAG);
    let mut at = 0;
    run_fake(&mut rt, &mut w, &mut at, 3 * secs, BLOCK);
    assert_eq!(
        RtState::from_u8(status.state.load(Ordering::Relaxed)),
        RtState::Fallback
    );
    assert!(status.fallback_frames.load(Ordering::Relaxed) > RATE as u64);
}

/// Following blocks: the stream's first block sets `Q` (down from the
/// configured quantum here), and a block of `Q + 1` grows `D` so the
/// larger blocks keep up again.
#[test]
fn the_delay_follows_the_first_block_down_and_any_larger_block_up() {
    use audivane_stems::rt::{RateDelay, follow_quantum};
    let rest = LAG + guard_frames(RATE);
    let mut table = DelayTable {
        follow: true,
        ..DelayTable::default()
    };
    table.rates[0] = RateDelay {
        rate: RATE,
        quantum: 4 * BLOCK as u32,
        rest: rest as u32,
    };
    let secs = RATE as usize / BLOCK;
    let (mut rt, mut w, status) = fake_stage(table, LAG);
    assert_eq!(rt.max_delay_frames(), 4 * BLOCK + rest);
    let mut at = 0;
    run_fake(&mut rt, &mut w, &mut at, 3 * secs, BLOCK);
    assert_eq!(rt.delay_frames(), BLOCK + rest, "followed down");
    assert_eq!(status.quantum.load(Ordering::Relaxed), BLOCK as u32);
    assert_eq!(status.misses.load(Ordering::Relaxed), 0);
    assert_eq!(
        RtState::from_u8(status.state.load(Ordering::Relaxed)),
        RtState::Active
    );
    // One block a frame longer: `D` grows.
    let q = follow_quantum(BLOCK as u32, BLOCK as u32 + 1) as usize;
    assert!(q > BLOCK);
    run_fake(&mut rt, &mut w, &mut at, 1, BLOCK + 1);
    run_fake(&mut rt, &mut w, &mut at, secs, BLOCK);
    assert_eq!(rt.delay_frames(), q + rest);
    let misses = status.misses.load(Ordering::Relaxed);
    // Blocks of the new size keep up.
    run_fake(&mut rt, &mut w, &mut at, 2 * secs, q);
    assert_eq!(status.misses.load(Ordering::Relaxed), misses);
    assert_eq!(
        RtState::from_u8(status.state.load(Ordering::Relaxed)),
        RtState::Active
    );
    // A new stream at the same rate keeps the learned quantum.
    rt.reset();
    run_fake(&mut rt, &mut w, &mut at, 2, BLOCK / 2);
    assert_eq!(rt.delay_frames(), q + rest);
    // Another configured quantum: the next block sets it afresh, rounded
    // up to the follow step.
    table.rates[0].quantum = 2 * BLOCK as u32;
    w.ctl.push(RtMsg::Delays(table)).ok().unwrap();
    run_fake(&mut rt, &mut w, &mut at, secs, BLOCK / 2 - 3);
    assert_eq!(
        rt.delay_frames(),
        follow_quantum(0, BLOCK as u32 / 2 - 3) as usize + rest
    );
}

/// The block sizes and the delay after each block.
fn run_sizes(rt: &mut StemsRt, w: &mut FakeWorker, at: &mut usize, sizes: &[usize]) -> Vec<usize> {
    let x = music(*at + sizes.iter().sum::<usize>(), 31);
    sizes
        .iter()
        .map(|&n| {
            w.deliver();
            rt.poll(true);
            let _ = rt.process(&x[*at * 2..(*at + n) * 2], RATE);
            *at += n;
            rt.delay_frames()
        })
        .collect()
}

/// Varispeed's jitter (blocks of 1023, 1024 and 1025 frames) grows `Q`
/// once per stage; resumes (a reset, a stream start after idle) keep it,
/// so `D` never changes again.
#[test]
fn jittery_blocks_keep_the_delay_across_resumes() {
    use audivane_stems::rt::RateDelay;
    let rest = LAG + guard_frames(RATE);
    let mut table = DelayTable {
        follow: true,
        ..DelayTable::default()
    };
    table.rates[0] = RateDelay {
        rate: RATE,
        quantum: BLOCK as u32,
        rest: rest as u32,
    };
    let (mut rt, mut w, status) = fake_stage(table, LAG);
    let jitter: Vec<usize> = (0..3 * RATE as usize / BLOCK)
        .map(|i| [BLOCK - 1, BLOCK, BLOCK + 1][i % 3])
        .collect();
    let mut at = 0;
    run_sizes(&mut rt, &mut w, &mut at, &jitter);
    let d = rt.delay_frames();
    assert_eq!(d, BLOCK + 32 + rest, "grown once, to the next step");
    let misses = status.misses.load(Ordering::Relaxed);
    // A resume after a reset, then one after idle.
    rt.reset();
    let after_reset = run_sizes(&mut rt, &mut w, &mut at, &jitter);
    assert!(after_reset.iter().all(|&x| x == d), "{after_reset:?}");
    for _ in 0..4 {
        rt.poll(false);
    }
    let after_idle = run_sizes(&mut rt, &mut w, &mut at, &jitter);
    assert!(after_idle.iter().all(|&x| x == d), "{after_idle:?}");
    // Past each resume's warm-up the stems play without a miss.
    assert_eq!(status.misses.load(Ordering::Relaxed), misses);
}
