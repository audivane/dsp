//! [`Chain::inherit_filter_state`]: a chain built from the same config
//! that takes over a running chain's EQ and convolution state plays on bit
//! for bit as that chain does (per-channel IRs or a filter matrix, whole
//! or on channel workers); another filter is not taken over.
//! [`Chain::take_over_upstream`]: an edit before an unchanged convolution,
//! taken over in place with a fade at its input, as long as the IR's fade
//! bound allows.

use crate::common::lcg;
use audivane_dsp_core::chain::workers::LanePool;
use audivane_dsp_core::chain::{Chain, ChainSpec};
use audivane_dsp_core::convolution::matrix::{ConvIrs, FilterMatrix};
use audivane_dsp_core::level::gain::StereoGainRamp;
use audivane_dsp_core::stereo::binaural::{BinauralPosition, BinauralSet};
use audivane_protocol::{
    Band, ChainConfig, ConvolutionConfig, CrossfeedConfig, CrossfeedMode, DitherKind, EqProfile,
    FilterType, OutputConfig,
};
use std::sync::Arc;
use std::time::Duration;

const RATE: u32 = 48_000;
const BLOCK: usize = 512;
const TAPS: usize = 20_000;

fn ir(seed: u64) -> Vec<f64> {
    let mut s = seed;
    (0..TAPS)
        .map(|i| lcg(&mut s) * (-(i as f64) / 6_000.0).exp() * 0.05)
        .collect()
}

/// A room-calibration-like filter: a peak 30 ms in, ringing around it
/// (low-passed noise, 3 ms before, 6 ms after with a faint 40 ms floor),
/// about as rough as a full-phase correction the calibration makes.
fn cal_ir(seed: u64, direct: f64, ring: f64) -> Vec<f64> {
    const PEAK: i64 = 1_440;
    let mut s = seed;
    let mut lp = 0.0;
    (0..TAPS as i64)
        .map(|i| {
            lp += 0.02 * (lcg(&mut s) - lp);
            let d = i - PEAK;
            let env = if d > 0 {
                (-(d as f64) / 300.0).exp() + 0.01 * (-(d as f64) / 2_000.0).exp()
            } else {
                (d as f64 / 150.0).exp()
            };
            ring * lp * env + if d == 0 { direct } else { 0.0 }
        })
        .collect()
}

fn config(gain_db: f64) -> ChainConfig {
    ChainConfig {
        eq: Some(EqProfile {
            name: "eq".into(),
            preamp_db: -6.0,
            bands: vec![Band {
                kind: FilterType::Peaking,
                freq_hz: 60.0,
                gain_db,
                q: 2.0,
                enabled: true,
            }],
            ..Default::default()
        }),
        convolution: vec![ConvolutionConfig {
            name: None,
            enabled: true,
            ir_path: "unused.wav".into(),
            gain_db: 0.0,
            matrix: None,
            calibration: true,
            ir_lead: None,
        }],
        output: OutputConfig {
            bits: 32,
            dither: DitherKind::None,
        },
        ..ChainConfig::neutral()
    }
}

fn chain(gain_db: f64, irs: &ConvIrs, workers: Option<&Arc<LanePool>>) -> Chain {
    chain_with(config(gain_db), irs, workers, BLOCK)
}

fn chain_with(
    config: ChainConfig,
    irs: &ConvIrs,
    workers: Option<&Arc<LanePool>>,
    block: usize,
) -> Chain {
    let mut c = Chain::new(ChainSpec {
        config,
        sample_rate: RATE,
        channels: 2,
        max_block: block,
        irs: Some(irs.clone()),
    });
    if let Some(pool) = workers {
        c.attach_workers(pool);
    }
    c
}

fn pool() -> Arc<LanePool> {
    let p = LanePool::spawn(1, |_| {}).unwrap();
    assert!(p.wait_started(Duration::from_secs(10)));
    p.set_min_wait(Duration::from_secs(60));
    p
}

fn input(block: usize, len: usize) -> Vec<f32> {
    let mut s = 1_000 + block as u64;
    (0..len * 2).map(|_| (lcg(&mut s) * 0.4) as f32).collect()
}

fn play(c: &mut Chain, block: usize) -> Vec<i32> {
    play_len(c, block, BLOCK)
}

fn play_len(c: &mut Chain, block: usize, len: usize) -> Vec<i32> {
    let mut out = vec![0i32; len * 2];
    let mut gain = StereoGainRamp::unity(RATE);
    c.process_f32_with_gain(&input(block, len), &mut out, &mut gain);
    out
}

fn per_channel() -> ConvIrs {
    ConvIrs::Channels(vec![ir(1), ir(2)])
}

fn matrix() -> ConvIrs {
    let mut m = FilterMatrix::new(2);
    m.set(0, 0, ir(1));
    m.set(1, 1, ir(2));
    m.set(0, 1, ir(3));
    ConvIrs::Matrix(m)
}

fn cal_matrix() -> ConvIrs {
    let mut m = FilterMatrix::new(2);
    m.set(0, 0, cal_ir(1, 0.7, 0.15));
    m.set(1, 1, cal_ir(2, 0.7, 0.15));
    m.set(0, 1, cal_ir(3, 0.0, 0.05));
    ConvIrs::Matrix(m)
}

/// Run `a` for longer than its IR (and a partial block on the grid), hand
/// it to `b`, then both play the same input.
fn continues(what: &str, mut a: Chain, mut b: Chain) {
    for k in 0..50 {
        play(&mut a, k);
    }
    assert!(
        b.inherit_filter_state(&mut a, usize::MAX),
        "{what}: handed over"
    );
    for k in 50..100 {
        assert_eq!(play(&mut a, k), play(&mut b, k), "{what}: block {k}");
    }
}

#[test]
fn a_chain_that_takes_over_plays_on_bit_for_bit() {
    let workers = pool();
    for (what, irs) in [("per channel", per_channel()), ("matrix", matrix())] {
        continues(what, chain(3.0, &irs, None), chain(3.0, &irs, None));
        continues(
            &format!("{what}, on workers"),
            chain(3.0, &irs, Some(&workers)),
            chain(3.0, &irs, Some(&workers)),
        );
    }
    // A stereo amp whose chassis takes the worker splits a matrix chain
    // that otherwise runs whole: the room history moves either way.
    let amp = || {
        let mut config = config(3.0);
        let system = audivane_protocol::harmonics_system("set_amp_cathode_bias").unwrap();
        config.harmonics = Some(system.to_config());
        let mut c = chain_with(config, &matrix(), None, BLOCK);
        assert!(c.attach_workers(&workers));
        c
    };
    let plain = || chain(3.0, &matrix(), Some(&workers));
    for (what, make_old, make_new) in [
        (
            "whole to split",
            &plain as &dyn Fn() -> Chain,
            &amp as &dyn Fn() -> Chain,
        ),
        ("split to whole", &amp, &plain),
    ] {
        let mut old = make_old();
        play(&mut old, 0);
        assert!(
            make_new().inherit_filter_state(&mut old, usize::MAX),
            "{what}"
        );
        assert!(make_new().take_input_filter_state(&mut old), "{what}");
    }
}

/// Two taps of +-1.9 20 ms apart (a null at 1 kHz), the preamp from 0 to
/// -12 dB. A 10 ms fade at the convolution's input would pass the null's
/// (zero) output by about a tap's height times the change (1.28 FS for a
/// 0.9 FS tone): the bound takes it over only with its longest fade
/// (500 ms), and refuses a mute (the edit warms a new chain up). A small
/// edit on the same IR takes the shortest fade; these edits on a
/// calibration-like one take over within 500 ms.
#[test]
fn the_fade_bound_decides_the_takeover() {
    let preamp = |db: f64| {
        let mut c = config(3.0);
        c.eq.as_mut().unwrap().preamp_db = db;
        c.eq.as_mut().unwrap().bands.clear();
        c
    };
    let mut far = vec![0.0; 2_000];
    far[0] = 1.9;
    far[960] = -1.9;
    let far = ConvIrs::Channels(vec![far]);
    let run = |irs: &ConvIrs, a: ChainConfig, b: ChainConfig| {
        let mut old = chain_with(a, irs, None, BLOCK);
        for k in 0..10 {
            play(&mut old, k);
        }
        let mut new = chain_with(b, irs, None, BLOCK);
        new.take_over_upstream(&mut old, usize::MAX)
            .then(|| new.upstream_fade())
    };
    let big = run(&far, preamp(0.0), preamp(-12.0)).expect("taken over");
    eprintln!("far taps, preamp -12 dB: fade {big:?}");
    assert_eq!(big.map(|f| f.0), Some(24_000), "the longest fade");
    assert_eq!(
        run(&far, preamp(0.0), preamp(-200.0)),
        None,
        "a mute refused"
    );
    let small = run(&far, preamp(0.0), preamp(-0.2)).expect("a small edit takes over");
    eprintln!("far taps, preamp -0.2 dB: fade {small:?}");
    assert_eq!(small.map(|f| f.0), Some(480));
    let ms = |frames: usize| frames as f64 * 1000.0 / f64::from(RATE);
    for (what, a, b) in [
        ("band step 3 to 9 dB", config(3.0), config(9.0)),
        ("drag step 3 to 3.5 dB", config(3.0), config(3.5)),
        ("preamp 0 to -12 dB", preamp(0.0), preamp(-12.0)),
    ] {
        let (len, bound) = run(&cal_matrix(), a, b)
            .expect("taken over")
            .expect("a fade");
        eprintln!(
            "calibration, {what}: fade {:.1} ms, bound {bound:.3} FS",
            ms(len)
        );
        assert!(bound <= 0.125);
        assert!(ms(len) <= 500.0);
    }
    // A drag step's fade is the edited band's own (five of its time
    // constants), as on a delay without any bound: the IR adds nothing.
    let mut delay = vec![0.0; TAPS];
    delay[1_440] = 0.7;
    let delay = ConvIrs::Channels(vec![delay]);
    let fade = |irs: &ConvIrs| run(irs, config(3.0), config(3.5)).unwrap().unwrap().0;
    assert_eq!(fade(&cal_matrix()), fade(&delay));
}

/// A reset while a channel worker is late (its lane still out, the
/// pipeline stalled): that lane's convolver was not cleared, so the
/// pipeline is not marked clean, and the reset when the lane is back
/// clears it. Silence in after it plays silence out on both channels (the
/// late block's 0.75 FS does not come back).
/// A measured binaural set at [`RATE`]: four short responses, distinct per
/// path.
fn binaural_set() -> BinauralSet {
    let response = |seed: u64| {
        let mut s = seed;
        (0..256)
            .map(|i| lcg(&mut s) * 0.2 * (-(i as f64) / 60.0).exp())
            .collect()
    };
    let pos = |az: f64| BinauralPosition {
        azimuth_deg: az,
        elevation_deg: 0.0,
        requested_azimuth_deg: az,
        requested_elevation_deg: 0.0,
        distance_deg: 0.0,
        distance_m: 1.4,
    };
    BinauralSet {
        irs: [response(11), response(12), response(13), response(14)],
        sample_rate: RATE,
        left: pos(30.0),
        right: pos(-30.0),
        source: "test".into(),
        note: None,
    }
}

/// A chain running measured responses, with `irs` as the room convolution
/// (none without).
fn binaural_chain(irs: Option<&ConvIrs>) -> Chain {
    binaural_chain_width(irs, CrossfeedConfig::default().width)
}

/// [`binaural_chain`] at stereo width `width`.
fn binaural_chain_width(irs: Option<&ConvIrs>, width: f64) -> Chain {
    binaural_chain_with(
        irs,
        CrossfeedConfig {
            width,
            ..Default::default()
        },
    )
}

fn binaural_chain_with(irs: Option<&ConvIrs>, crossfeed: CrossfeedConfig) -> Chain {
    let mut config = config(0.0);
    if irs.is_none() {
        config.convolution.clear();
    }
    let config = ChainConfig {
        crossfeed: Some(CrossfeedConfig {
            enabled: true,
            mode: CrossfeedMode::Binaural,
            ..crossfeed
        }),
        ..config
    };
    Chain::try_new_with_binaural(
        ChainSpec {
            config,
            sample_rate: RATE,
            channels: 2,
            max_block: BLOCK,
            irs: irs.cloned(),
        },
        Some(binaural_set()),
    )
    .unwrap()
}

/// A block of interleaved silence.
fn silence() -> Vec<f32> {
    vec![0.0; 2 * BLOCK]
}

/// Run one block of `frames` (interleaved) through `c`.
fn render(c: &mut Chain, frames: &[f32]) -> Vec<i32> {
    assert!(frames.len() <= 2 * BLOCK);
    let mut out = vec![0i32; frames.len()];
    let mut gain = StereoGainRamp::unity(RATE);
    c.process_f32_with_gain(frames, &mut out, &mut gain);
    out
}

/// One block with an impulse in both channels, then silence.
fn impulse() -> Vec<f32> {
    let mut v = silence();
    v[0] = 0.5;
    v[1] = 0.5;
    v
}

/// The worker is held (gated, not slept) through the block's deadline and
/// the reset, then released; the lane it brings back plays nothing.
#[test]
fn a_reset_while_a_worker_is_late_clears_its_lane_when_back() {
    use crate::worker_gate::{pausable_pool, worker_fence};

    const LONG: usize = 2_048;
    let mut delta = vec![0.0; 4_096];
    delta[0] = 1.0;
    let irs = ConvIrs::Channels(vec![delta]);
    let (workers, armed, release) = pausable_pool();
    let mut c = chain_with(config(0.0), &irs, Some(&workers), LONG);
    let mut out = vec![0i32; 2 * LONG];
    let mut gain = StereoGainRamp::unity(RATE);
    worker_fence(&workers, 0, Some(armed));
    workers.set_min_wait(Duration::ZERO);
    c.process_f32_with_gain(&vec![0.75; 2 * LONG], &mut out, &mut gain);
    assert_eq!(c.worker_late_blocks(), 1, "the worker missed the block");
    assert!(!workers.is_idle(0));
    c.reset();
    drop(release);
    // The late job, queued ahead of the fence, is back.
    worker_fence(&workers, 0, None);
    workers.set_min_wait(Duration::from_secs(60));
    let mut peak = [0i32; 2];
    for _ in 0..4 {
        c.process_f32_with_gain(&vec![0.0; 2 * LONG], &mut out, &mut gain);
        for (i, &x) in out.iter().enumerate() {
            peak[i % 2] = peak[i % 2].max(x.abs());
        }
    }
    assert_eq!(peak, [0, 0], "what the late lane had came back");
}

#[test]
fn a_refused_binaural_takeover_does_not_copy_the_tail() {
    let mut room = vec![0.0; 2_000];
    room[0] = 1.9;
    room[960] = -1.9;
    let room = ConvIrs::Channels(vec![room]);
    let mut old = binaural_chain(Some(&room));
    render(&mut old, &impulse());
    let mut wider = binaural_chain_width(Some(&room), 1.5);
    let budget = wider.conv_state_bytes();
    assert!(
        !wider.take_over_upstream(&mut old, budget),
        "the room fade bound refuses this width edit"
    );

    let mut after_refusal = (0..4).flat_map(|_| render(&mut wider, &silence()));
    assert!(
        after_refusal.all(|sample| sample == 0),
        "the refusal must leave the measured response's history untouched"
    );
}
