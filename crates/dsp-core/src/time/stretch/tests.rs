//! Tests of the Rust Signalsmith Stretch port: latencies per rate and
//! quality, determinism, finite output, and no allocation in process/reset.

use super::bridge as port;
use crate::Stage;
use crate::time::pitch::{PitchShifter, stft_geometry};
use crate::time::tempo::{MAX_FRAMES, QUALITY, TempoSpec, TempoStretch};
use audivane_protocol::PitchQuality;

#[path = "../../../../../test-support/no_alloc.rs"]
mod no_alloc;

#[global_allocator]
static ALLOCATOR: no_alloc::Counting = no_alloc::Counting::new(None);

fn lcg(state: &mut u64) -> f64 {
    *state = state
        .wrapping_mul(6_364_136_223_846_793_005)
        .wrapping_add(1_442_695_040_888_963_407);
    ((*state >> 11) as f64) / ((1u64 << 53) as f64) * 2.0 - 1.0
}

fn hash_noise(channel: usize, index: usize) -> f64 {
    let mut x = (index as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15)
        ^ (channel as u64).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x ^= x >> 30;
    x = x.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x ^= x >> 27;
    x = x.wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^= x >> 31;
    (x as f64 / u64::MAX as f64) * 2.0 - 1.0
}

/// Deterministic, harmonic-rich input: tones plus a little seeded noise, so
/// peaks, formants and phase prediction all engage.
fn test_signal(rate: u32, channels: usize, frames: usize, cutoff: usize) -> Vec<Vec<f64>> {
    let mut state = 0x1234_5678_9abc_def0u64;
    let sr = f64::from(rate);
    (0..channels)
        .map(|c| {
            (0..frames)
                .map(|i| {
                    if i >= cutoff {
                        return 0.0;
                    }
                    let t = i as f64 / sr;
                    let base = 0.22
                        * (2.0 * std::f64::consts::PI * (220.0 + 55.0 * c as f64) * t).sin()
                        + 0.13
                            * (2.0 * std::f64::consts::PI * (523.25 + 37.0 * c as f64) * t).sin()
                        + 0.06 * (2.0 * std::f64::consts::PI * 1318.5 * t).sin();
                    base + 0.01 * lcg(&mut state)
                })
                .collect()
        })
        .collect()
}

fn tempo_sample(rate: u32, channel: usize, index: usize, cutoff: usize) -> f64 {
    if index >= cutoff {
        return 0.0;
    }
    let sr = f64::from(rate);
    let t = index as f64 / sr;
    let base = 0.2 * (2.0 * std::f64::consts::PI * (180.0 + 40.0 * channel as f64) * t).sin()
        + 0.12 * (2.0 * std::f64::consts::PI * (610.0 + 53.0 * channel as f64) * t).sin()
        + 0.05 * (2.0 * std::f64::consts::PI * 1490.0 * t).sin();
    base + 0.01 * hash_noise(channel, index)
}

struct PortBridge(*mut std::ffi::c_void);

impl Drop for PortBridge {
    fn drop(&mut self) {
        unsafe { port::av_pitch_free(self.0) };
    }
}

const PITCH_BLOCKS: [usize; 14] = [512, 37, 1, 129, 256, 63, 509, 128, 257, 7, 384, 17, 31, 101];

fn quality_tag(q: PitchQuality) -> &'static str {
    match q {
        PitchQuality::Low => "low",
        PitchQuality::High => "high",
        PitchQuality::Max => "max",
    }
}

struct PitchCase {
    name: String,
    rate: u32,
    channels: usize,
    cents: f64,
    quality: PitchQuality,
    formant: bool,
    total: usize,
    fixed_block: Option<usize>,
    reset_at: Option<usize>,
    cutoff: usize,
    /// `(frame, new_cents, new_preserve_formants)` applied between calls.
    change_at: Option<(usize, f64, bool)>,
}

fn run_pitch(case: &PitchCase) -> Vec<Vec<f64>> {
    let input = test_signal(case.rate, case.channels, case.total, case.cutoff);
    let max_block = PITCH_BLOCKS.iter().copied().max().unwrap();
    let mut shifter = PitchShifter::try_new(
        case.rate,
        case.channels,
        max_block,
        case.cents,
        case.quality,
        case.formant,
    )
    .unwrap();
    let mut out = vec![vec![0.0; case.total]; case.channels];
    let mut pos = 0usize;
    let mut idx = 0usize;
    let mut reset_done = false;
    let mut change_done = false;
    while pos < case.total {
        if let Some((at, new_cents, new_formant)) = case.change_at
            && !change_done
            && pos >= at
        {
            shifter.set_cents(new_cents).unwrap();
            shifter.set_preserve_formants(new_formant).unwrap();
            change_done = true;
        }
        let n = case
            .fixed_block
            .unwrap_or(PITCH_BLOCKS[idx % PITCH_BLOCKS.len()])
            .min(case.total - pos);
        let mut block: Vec<Vec<f64>> = (0..case.channels)
            .map(|c| input[c][pos..pos + n].to_vec())
            .collect();
        {
            let mut refs: Vec<&mut [f64]> = block.iter_mut().map(Vec::as_mut_slice).collect();
            shifter.process(&mut refs);
        }
        for c in 0..case.channels {
            out[c][pos..pos + n].copy_from_slice(&block[c]);
        }
        pos += n;
        idx += 1;
        if let Some(at) = case.reset_at
            && !reset_done
            && pos >= at
        {
            shifter.reset();
            reset_done = true;
        }
    }
    out
}

fn assert_finite_non_silent(out: &[Vec<f64>], name: &str) {
    let mut max_abs = 0.0f64;
    for (c, channel) in out.iter().enumerate() {
        for (i, &v) in channel.iter().enumerate() {
            assert!(v.is_finite(), "{name}: channel {c} frame {i} is {v}");
            max_abs = max_abs.max(v.abs());
        }
    }
    assert!(max_abs > 1e-3, "{name}: output is silent");
}

fn assert_same_bits(a: &[Vec<f64>], b: &[Vec<f64>], name: &str) {
    assert_eq!(a.len(), b.len(), "{name}: channel count");
    for (c, (ca, cb)) in a.iter().zip(b).enumerate() {
        assert_eq!(ca.len(), cb.len(), "{name}: channel {c} length");
        for (i, (x, y)) in ca.iter().zip(cb).enumerate() {
            assert_eq!(
                x.to_bits(),
                y.to_bits(),
                "{name}: channel {c} frame {i}: {x} vs {y}"
            );
        }
    }
}

#[test]
fn pitch_is_deterministic_and_finite() {
    let mut cases = Vec::new();
    for quality in [PitchQuality::Low, PitchQuality::High, PitchQuality::Max] {
        for formant in [false, true] {
            cases.push(PitchCase {
                name: format!("48k-{}-fmt{formant}", quality_tag(quality)),
                rate: 48_000,
                channels: 2,
                cents: if formant { 700.0 } else { -300.0 },
                quality,
                formant,
                total: 12_000,
                fixed_block: None,
                reset_at: if quality == PitchQuality::High && formant {
                    Some(6_000)
                } else {
                    None
                },
                cutoff: usize::MAX,
                change_at: if quality == PitchQuality::Low && formant {
                    Some((5_000, -500.0, false))
                } else {
                    None
                },
            });
        }
    }
    for (channels, tag) in [(1usize, "mono"), (4usize, "quad")] {
        cases.push(PitchCase {
            name: format!("48k-high-fmt1-{tag}"),
            rate: 48_000,
            channels,
            cents: 100.0,
            quality: PitchQuality::High,
            formant: true,
            total: 6_000,
            fixed_block: None,
            reset_at: None,
            cutoff: usize::MAX,
            change_at: None,
        });
    }
    cases.push(PitchCase {
        name: "48k-high-fmt0-1frame-blocks".to_string(),
        rate: 48_000,
        channels: 2,
        cents: 31.77,
        quality: PitchQuality::High,
        formant: false,
        total: 8_192,
        fixed_block: Some(1),
        reset_at: None,
        cutoff: usize::MAX,
        change_at: None,
    });
    cases.push(PitchCase {
        name: "48k-high-fmt1-silence-tail".to_string(),
        rate: 48_000,
        channels: 2,
        cents: 700.0,
        quality: PitchQuality::High,
        formant: true,
        total: 12_000,
        fixed_block: None,
        reset_at: None,
        cutoff: 3_000,
        change_at: None,
    });
    cases.push(PitchCase {
        name: "48k-high-toggle-cents-formants".to_string(),
        rate: 48_000,
        channels: 2,
        cents: 100.0,
        quality: PitchQuality::High,
        formant: false,
        total: 12_000,
        fixed_block: None,
        reset_at: None,
        cutoff: usize::MAX,
        change_at: Some((4_500, -500.0, true)),
    });
    cases.push(PitchCase {
        name: "44.1k-max-fmt1-reset".to_string(),
        rate: 44_100,
        channels: 2,
        cents: 700.0,
        quality: PitchQuality::Max,
        formant: true,
        total: 22_050,
        fixed_block: None,
        reset_at: Some(7_777),
        cutoff: usize::MAX,
        change_at: None,
    });
    {
        let (block, interval) = stft_geometry(384_000, PitchQuality::Max);
        cases.push(PitchCase {
            name: "384k-max-fmt1".to_string(),
            rate: 384_000,
            channels: 2,
            cents: 100.0,
            quality: PitchQuality::Max,
            formant: true,
            total: 2 * (block + interval),
            fixed_block: None,
            reset_at: None,
            cutoff: usize::MAX,
            change_at: None,
        });
    }

    for case in &cases {
        let a = run_pitch(case);
        let b = run_pitch(case);
        assert_finite_non_silent(&a, &case.name);
        assert_same_bits(&a, &b, &case.name);
    }
}

const TEMPO_ODD_BLOCKS: [usize; 8] = [128, 37, 1, 509, 257, 17, 512, 63];
const TEMPO_EVEN_BLOCKS: [usize; 8] = [128, 36, 2, 510, 256, 18, 512, 62];
const TEMPO_LARGE_ODD_BLOCKS: [usize; 6] = [2048, 129, 4096, 37, 1024, 1];
const TEMPO_LARGE_EVEN_BLOCKS: [usize; 6] = [2048, 36, 4096, 2, 1024, 18];

struct TempoCase {
    name: String,
    rate: u32,
    channels: usize,
    speed: f64,
    total_out: usize,
    blocks: &'static [usize],
    cutoff: usize,
    reset_at: Option<usize>,
}

fn run_tempo(case: &TempoCase) -> Vec<Vec<f64>> {
    let mut stage = TempoStretch::new(TempoSpec {
        sample_rate: case.rate,
        channels: case.channels,
        max_frames: MAX_FRAMES,
        speed: case.speed,
    })
    .unwrap();
    let mut out = vec![vec![0.0; case.total_out]; case.channels];
    let mut ins = vec![vec![0.0; 2 * MAX_FRAMES + 1]; case.channels];
    let mut outs = vec![vec![0.0; MAX_FRAMES]; case.channels];
    let mut done_out = 0usize;
    let mut src_pos = 0usize;
    let mut k = 0usize;
    let mut reset_done = false;
    while done_out < case.total_out {
        let n = case.blocks[k % case.blocks.len()].min(case.total_out - done_out);
        let n_src = stage.plan(n).unwrap();
        for (c, channel_ins) in ins.iter_mut().enumerate().take(case.channels) {
            for (i, slot) in channel_ins[..n_src].iter_mut().enumerate() {
                *slot = tempo_sample(case.rate, c, src_pos + i, case.cutoff);
            }
        }
        {
            let in_refs: Vec<&[f64]> = ins.iter().map(|x| &x[..n_src]).collect();
            let mut out_refs: Vec<&mut [f64]> = outs.iter_mut().map(|x| &mut x[..n]).collect();
            stage.process(&in_refs, &mut out_refs);
        }
        for c in 0..case.channels {
            out[c][done_out..done_out + n].copy_from_slice(&outs[c][..n]);
        }
        done_out += n;
        src_pos += n_src;
        k += 1;
        if let Some(at) = case.reset_at
            && !reset_done
            && done_out >= at
        {
            stage.reset();
            src_pos = 0;
            reset_done = true;
        }
    }
    out
}

#[test]
fn tempo_is_deterministic_and_finite() {
    let mut cases = Vec::new();
    // All ratios at 48 kHz with irregular partial blocks. Speed 0.5 uses
    // even blocks: an odd call makes the local input/output ratio round the
    // STFT hop's input interval to one frame short, so timeFactor crosses
    // maxCleanStretch (2) and draws from the random engine.
    for (speed, blocks, cutoff, reset_at) in [
        (0.5, &TEMPO_EVEN_BLOCKS[..], usize::MAX, Some(12_000)),
        (0.6, &TEMPO_ODD_BLOCKS[..], usize::MAX, None),
        (0.75, &TEMPO_ODD_BLOCKS[..], 12_000, None),
        (1.0, &TEMPO_ODD_BLOCKS[..], usize::MAX, Some(12_000)),
        (1.25, &TEMPO_ODD_BLOCKS[..], usize::MAX, None),
        (1.5, &TEMPO_ODD_BLOCKS[..], usize::MAX, None),
        (2.0, &TEMPO_ODD_BLOCKS[..], 12_000, Some(12_000)),
    ] {
        cases.push(TempoCase {
            name: format!("48k-speed{speed}-odd-partial"),
            rate: 48_000,
            channels: 2,
            speed,
            total_out: 24_000,
            blocks,
            cutoff,
            reset_at,
        });
    }
    for (speed, blocks, reset_at) in [
        (0.5, &TEMPO_EVEN_BLOCKS[..], None),
        (0.75, &TEMPO_ODD_BLOCKS[..], Some(11_000)),
        (1.0, &TEMPO_ODD_BLOCKS[..], None),
        (1.5, &TEMPO_ODD_BLOCKS[..], None),
        (2.0, &TEMPO_ODD_BLOCKS[..], Some(13_000)),
    ] {
        cases.push(TempoCase {
            name: format!("44.1k-speed{speed}-odd-partial"),
            rate: 44_100,
            channels: 2,
            speed,
            total_out: 22_050,
            blocks,
            cutoff: usize::MAX,
            reset_at,
        });
    }
    for (speed, blocks) in [
        (0.5, &TEMPO_LARGE_EVEN_BLOCKS[..]),
        (0.75, &TEMPO_LARGE_ODD_BLOCKS[..]),
        (1.0, &TEMPO_LARGE_ODD_BLOCKS[..]),
        (1.5, &TEMPO_LARGE_ODD_BLOCKS[..]),
        (2.0, &TEMPO_LARGE_ODD_BLOCKS[..]),
    ] {
        cases.push(TempoCase {
            name: format!("48k-speed{speed}-large-blocks"),
            rate: 48_000,
            channels: 2,
            speed,
            total_out: 24_000,
            blocks,
            cutoff: usize::MAX,
            reset_at: None,
        });
    }
    for (speed, blocks, cutoff) in [
        (1.0, &TEMPO_ODD_BLOCKS[..], 6_000usize),
        (0.75, &TEMPO_ODD_BLOCKS[..], 5_000),
        (0.5, &TEMPO_EVEN_BLOCKS[..], 4_000),
    ] {
        cases.push(TempoCase {
            name: format!("48k-speed{speed}-silence-tail"),
            rate: 48_000,
            channels: 2,
            speed,
            total_out: 36_000,
            blocks,
            cutoff,
            reset_at: None,
        });
    }
    for channels in [1usize, 4] {
        cases.push(TempoCase {
            name: format!("48k-speed1.25-{channels}ch"),
            rate: 48_000,
            channels,
            speed: 1.25,
            total_out: 8_000,
            blocks: &TEMPO_ODD_BLOCKS[..],
            cutoff: usize::MAX,
            reset_at: None,
        });
    }

    for case in &cases {
        let a = run_tempo(case);
        let b = run_tempo(case);
        assert_finite_non_silent(&a, &case.name);
        assert_same_bits(&a, &b, &case.name);
    }
}

#[test]
fn stretch_port_does_not_allocate() {
    // Pitch path with formants on, partial blocks, reset.
    {
        let total = 4_096;
        let (block, interval) = stft_geometry(48_000, PitchQuality::High);
        let bridge = PortBridge(unsafe { port::av_pitch_new() });
        unsafe {
            assert_eq!(
                port::av_pitch_configure(bridge.0, 2, block as i32, interval as i32, true),
                0
            );
            assert_eq!(
                port::av_pitch_set_transpose_semitones(bridge.0, 7.0, 0.0),
                0
            );
            assert_eq!(port::av_pitch_set_preserve_formants(bridge.0, true), 0);
        }
        let input = test_signal(48_000, 2, total, usize::MAX);
        let mut out = vec![vec![0.0; total]; 2];
        let mut plan: Vec<(usize, usize)> = Vec::new();
        let mut pos = 0usize;
        let mut k = 0usize;
        while pos < total {
            let n = PITCH_BLOCKS[k % PITCH_BLOCKS.len()].min(total - pos);
            plan.push((pos, n));
            pos += n;
            k += 1;
        }
        let mut ins = [std::ptr::null::<f64>(); 2];
        let mut outs = [std::ptr::null_mut::<f64>(); 2];
        no_alloc::arm();
        unsafe {
            for &(pos, n) in &plan {
                for c in 0..2 {
                    ins[c] = input[c].as_ptr().add(pos);
                    outs[c] = out[c].as_mut_ptr().add(pos);
                }
                assert_eq!(
                    port::av_pitch_process(bridge.0, ins.as_ptr(), outs.as_ptr(), n as i32),
                    0
                );
            }
            assert_eq!(port::av_pitch_reset(bridge.0), 0);
            for c in 0..2 {
                ins[c] = input[c].as_ptr();
                outs[c] = out[c].as_mut_ptr();
            }
            assert_eq!(
                port::av_pitch_process(bridge.0, ins.as_ptr(), outs.as_ptr(), 64),
                0
            );
        }
        let count = no_alloc::disarm();
        assert_eq!(count, 0, "pitch port process/reset allocated");
    }

    // Tempo path, including the tail lift and silence shortcut.
    {
        let (block, interval) = stft_geometry(48_000, QUALITY);
        let bridge = PortBridge(unsafe { port::av_pitch_new() });
        unsafe {
            assert_eq!(
                port::av_pitch_configure(bridge.0, 2, block as i32, interval as i32, true),
                0
            );
        }
        let n_src_max = 1025usize;
        let n_out = 1024usize;
        let mut ins = vec![vec![0.0; n_src_max]; 2];
        let mut out = vec![vec![0.0; n_out]; 2];
        let mut quiet = [i64::MAX / 2, 0i64];
        let mut in_ptrs = [std::ptr::null::<f64>(); 2];
        let mut out_ptrs = [std::ptr::null_mut::<f64>(); 2];
        for c in 0..2 {
            for (i, slot) in ins[c].iter_mut().enumerate() {
                *slot = tempo_sample(48_000, c, i, 256);
            }
            in_ptrs[c] = ins[c].as_ptr();
            out_ptrs[c] = out[c].as_mut_ptr();
        }
        no_alloc::arm();
        unsafe {
            for _ in 0..32 {
                assert_eq!(
                    port::av_stretch_process(
                        bridge.0,
                        in_ptrs.as_ptr(),
                        n_src_max as i32,
                        out_ptrs.as_ptr(),
                        n_out as i32,
                        2,
                        20_000,
                        quiet.as_mut_ptr(),
                    ),
                    0
                );
            }
            assert_eq!(port::av_pitch_reset(bridge.0), 0);
            quiet = [i64::MAX / 2, 0];
            assert_eq!(
                port::av_stretch_process(
                    bridge.0,
                    in_ptrs.as_ptr(),
                    n_src_max as i32,
                    out_ptrs.as_ptr(),
                    n_out as i32,
                    2,
                    20_000,
                    quiet.as_mut_ptr(),
                ),
                0
            );
        }
        let count = no_alloc::disarm();
        assert_eq!(count, 0, "tempo port process/reset allocated");
    }
}
