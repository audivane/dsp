//! The level rule through changes: volume steps, a need learned on one A/B
//! side, measuring a match, a new stream and A/B turning on or off.
//!
//! - A master step down never raises the output at any sample, in every
//!   volume position, on a single chain and on either A/B side, with
//!   learned headroom.
//! - One shared need for an A/B pair: whichever side learns it, both apply
//!   it, under the balance as each side's own cut counts it; a need that
//!   rises never raises any side.
//! - A measured match meters each side at the gains it plays, and a
//!   measurement that hears the output limiter at work says so.
//! - A new stream forgets the Source point's need. Chain swaps (A/B on or
//!   off, rebuilds, edits, a volume position change, a preset load) are in
//!   `headroom_switches.rs`.

use audivane_dsp_core::ab_level::AbLevel;
use audivane_dsp_core::chain::{AbChain, Chain, ChainSpec, Side};
use audivane_dsp_core::dither::ClipStats;
use audivane_dsp_core::gain::StereoGainRamp;
use audivane_dsp_core::loudness::LufsMeter;
use audivane_protocol::ipc::AbHeadroom;
use audivane_protocol::{
    Band, ChainConfig, DitherKind, EqProfile, FilterType, HarmonicsVolumePosition, LimiterMode,
    harmonics_system,
};

const FS: u32 = 48_000;
/// Small blocks: a gain ramped per block would show within one.
const BLOCK: usize = 96;

fn config(
    harmonics: bool,
    boost_db: f64,
    position: HarmonicsVolumePosition,
    mode: LimiterMode,
) -> ChainConfig {
    let mut c = ChainConfig::neutral();
    c.output.dither = DitherKind::None;
    c.output.bits = 32;
    c.limiter.mode = mode;
    if boost_db != 0.0 {
        c.eq = Some(EqProfile {
            preamp_db: boost_db,
            bands: vec![Band {
                kind: FilterType::Peaking,
                freq_hz: 1_000.0,
                gain_db: 0.0,
                q: 1.0,
                enabled: true,
            }],
            ..EqProfile::default()
        });
    }
    if harmonics {
        let mut h = harmonics_system("set_amp").unwrap().to_config();
        h.enabled = true;
        h.volume_position = position;
        c.harmonics = Some(h);
    }
    c
}

fn spec(config: ChainConfig) -> ChainSpec {
    ChainSpec {
        config,
        sample_rate: FS,
        channels: 2,
        max_block: BLOCK,
        irs: None,
    }
}

fn pair(a: ChainConfig, b: ChainConfig) -> AbChain {
    pair_with(a, b, AbHeadroom::Auto)
}

fn pair_with(a: ChainConfig, b: ChainConfig, headroom: AbHeadroom) -> AbChain {
    let level = AbLevel {
        headroom,
        ..AbLevel::fixed(0.0)
    };
    AbChain::new(spec(a), spec(b), level).unwrap()
}

/// One block of a 1 kHz sine at `amplitude`, both channels.
fn sine(amplitude: f32) -> Vec<f32> {
    (0..BLOCK)
        .flat_map(|i| [amplitude * (std::f32::consts::TAU * (i % 48) as f32 / 48.0).sin(); 2])
        .collect()
}

fn peak(tap: &[f32]) -> f64 {
    f64::from(tap.iter().fold(0.0_f32, |m, x| m.max(x.abs())))
}

fn db(x: f64) -> f64 {
    20.0 * x.log10()
}

type PlayFn = dyn FnMut(&[f32], &mut StereoGainRamp, &mut [f32]) -> ClipStats;

/// A chain or a pair with its knob and the caller's gain.
struct Player {
    play: Box<PlayFn>,
    knob: Box<dyn FnMut(f64)>,
    reset: Box<dyn FnMut()>,
    gain: StereoGainRamp,
    tap: Vec<f32>,
}

impl Player {
    fn single(c: ChainConfig) -> Self {
        let chain = std::rc::Rc::new(std::cell::RefCell::new(Chain::new(spec(c))));
        let (p, k, z) = (chain.clone(), chain.clone(), chain);
        let mut out = vec![0i32; BLOCK * 2];
        Self {
            play: Box::new(move |x, g, tap| {
                p.borrow_mut()
                    .process_f32_with_gain_tapped(x, &mut out, g, Some(tap))
            }),
            knob: Box::new(move |db| k.borrow_mut().set_harmonics_master_volume(db)),
            reset: Box::new(move || z.borrow_mut().reset()),
            gain: StereoGainRamp::unity(FS),
            tap: vec![0.0; BLOCK * 2],
        }
    }

    fn ab(a: ChainConfig, b: ChainConfig, side: Side) -> Self {
        let mut ab = pair(a, b);
        ab.select(side, 0);
        let ab = std::rc::Rc::new(std::cell::RefCell::new(ab));
        let (p, k, z) = (ab.clone(), ab.clone(), ab);
        let mut out = vec![0i32; BLOCK * 2];
        Self {
            play: Box::new(move |x, g, tap| {
                p.borrow_mut()
                    .process_f32_with_gain_tapped(x, &mut out, g, Some(tap))
            }),
            knob: Box::new(move |db| k.borrow_mut().set_harmonics_master_volume(db)),
            reset: Box::new(move || z.borrow_mut().reset()),
            gain: StereoGainRamp::unity(FS),
            tap: vec![0.0; BLOCK * 2],
        }
    }

    fn set(&mut self, knob_db: f64) {
        (self.knob)(knob_db);
        self.gain
            .set_volume_targets(knob_db, 0.0, false, false, false, true);
    }

    /// Play `blocks` blocks of `x`; the loudest sample of each.
    fn run(&mut self, x: &[f32], blocks: usize) -> (Vec<f64>, ClipStats) {
        let mut peaks = Vec::with_capacity(blocks);
        let mut last = ClipStats::default();
        for _ in 0..blocks {
            last = (self.play)(x, &mut self.gain, &mut self.tap);
            peaks.push(peak(&self.tap));
        }
        (peaks, last)
    }
}

fn positions() -> [HarmonicsVolumePosition; 4] {
    [
        HarmonicsVolumePosition::Digital,
        HarmonicsVolumePosition::pot(),
        HarmonicsVolumePosition::Device {
            device: "power".into(),
        },
        HarmonicsVolumePosition::AfterHarmonics,
    ]
}

/// A master step down never raises the output at any sample, in every
/// volume position, on a single chain and on both A/B sides, with 10 dB of
/// learned headroom: 0 to -6 dB (inside the learned headroom: the level
/// holds) and -6 to -20 dB (below it).
#[test]
fn a_master_step_down_never_raises_the_output() {
    assert_quiet_master_drop(60, 100, 60);
}

#[cfg(feature = "qualification")]
#[test]
fn qualification_master_step_down_never_raises_output_over_long_plateaus() {
    assert_quiet_master_drop(60, 100, 100);
}

fn assert_quiet_master_drop(train_blocks: usize, settle_blocks: usize, step_blocks: usize) {
    let (hot, quiet) = (sine(0.97), sine(0.1));
    for position in positions() {
        let harmonics = || config(true, 10.0, position.clone(), LimiterMode::AutoHeadroom);
        let plain = || {
            config(
                false,
                0.0,
                HarmonicsVolumePosition::Digital,
                LimiterMode::AutoHeadroom,
            )
        };
        let players = [
            ("single", Player::single(harmonics())),
            (
                "A/B, Harmonics side",
                Player::ab(harmonics(), plain(), Side::A),
            ),
            ("A/B, plain side", Player::ab(harmonics(), plain(), Side::B)),
        ];
        for (name, mut p) in players {
            p.run(&hot, train_blocks);
            let (settled, stats) = p.run(&quiet, settle_blocks);
            assert!(
                stats.limiter.learned_db >= 5.0,
                "{position:?} {name}: learned {}",
                stats.limiter.learned_db
            );
            let mut before = settled[settled.len() - 20..]
                .iter()
                .copied()
                .fold(0.0, f64::max);
            for knob in [-6.0, -20.0] {
                p.set(knob);
                let (after, _) = p.run(&quiet, step_blocks);
                for (i, &x) in after.iter().enumerate() {
                    // 0.02 dB: rounding of a level that holds.
                    assert!(
                        db(x) <= db(before) + 0.02,
                        "{position:?} {name}: the step to {knob} dB raised block {i} to {:+.2} dB (from {:+.2})",
                        db(x),
                        db(before)
                    );
                }
                before = after[after.len() - 20..]
                    .iter()
                    .copied()
                    .fold(0.0, f64::max);
            }
        }
    }
}

/// A hot SET used to get louder when the master's decrease restored the
/// shared cut ahead of the saturated amp. Learn from a separate plain side
/// and move the master both within and beyond the measured need.
fn assert_hot_master_drop(protection: audivane_protocol::AmpProtection) {
    use audivane_dsp_core::db_to_lin;
    use audivane_protocol::AmpGain;

    const PLATEAU: usize = 80;
    let mode = LimiterMode::AutoHeadroom;
    let mut amp = config(true, 0.0, HarmonicsVolumePosition::Digital, mode);
    let h = amp.harmonics.as_mut().unwrap();
    h.amp_gain = AmpGain::Plus6;
    h.amp_protection = protection;
    let plain = config(false, 12.0, HarmonicsVolumePosition::Digital, mode);
    let mut ab = pair(amp, plain);
    ab.set_harmonics_tap(true);
    let mut gain = StereoGainRamp::unity(FS);
    let mut pcm = [0; BLOCK * 2];
    let mut tap = [0.0; BLOCK * 2];
    let loud = sine(db_to_lin(-1.0) as f32);
    let quiet = sine(db_to_lin(-21.0) as f32);
    let mut play = |ab: &mut AbChain, gain: &mut StereoGainRamp, input: &[f32], blocks| {
        let mut peaks = Vec::with_capacity(blocks);
        let mut status = ClipStats::default();
        for _ in 0..blocks {
            status.merge(ab.process_f32_with_gain_tapped(input, &mut pcm, gain, Some(&mut tap)));
            peaks.push(peak(&tap));
        }
        (peaks, status)
    };
    let max = |samples: &[f64]| samples.iter().copied().fold(0.0_f64, f64::max);
    let settled = |peaks: &[f64]| {
        let last = max(&peaks[PLATEAU - 4..]);
        let prior = max(&peaks[PLATEAU - 8..PLATEAU - 4]);
        assert!(
            last > 0.01 && (db(last) - db(prior)).abs() < 0.1,
            "{protection:?}: unsettled output {prior} -> {last}"
        );
        last
    };
    play(&mut ab, &mut gain, &quiet, PLATEAU);
    let quiet_amp = peak(ab.harmonics_tap().unwrap().output);
    play(&mut ab, &mut gain, &loud, PLATEAU);
    let hot_amp = peak(ab.harmonics_tap().unwrap().output);
    assert!(
        hot_amp > quiet_amp && db(hot_amp / quiet_amp) < 17.0,
        "{protection:?}: no amp compression, quiet {quiet_amp}, hot {hot_amp}"
    );

    ab.select(Side::B, 0);
    let (_, trained) = play(&mut ab, &mut gain, &loud, PLATEAU);
    let need = trained.limiter.learned_db;
    assert!(need >= 8.0, "{protection:?}: plain side learned {need} dB");

    let mut before: Option<[f64; 2]> = None;
    for (step, knob) in [0.0, -need / 2.0, -need - 3.0].into_iter().enumerate() {
        ab.set_harmonics_master_volume(knob);
        gain.set_volume_targets(knob, 0.0, false, false, false, step != 0);
        let endpoints = [Side::A, Side::B].map(|side| {
            ab.select(side, 0);
            let (peaks, status) = play(&mut ab, &mut gain, &loud, PLATEAU);
            assert_eq!(status.limiter.learned_db, need);
            settled(&peaks)
        });
        if let Some(before) = before {
            for (side, (now, old)) in endpoints.into_iter().zip(before).enumerate() {
                assert!(
                    db(now) <= db(old) + 0.1,
                    "{protection:?} at {knob:.2} dB, side {side}: {} after {}",
                    db(now),
                    db(old)
                );
            }
        }
        before = Some(endpoints);
        if step == 1 {
            for side in [Side::A, Side::B] {
                ab.select(side, 4096);
                let blocks = (4096 + ab.latency_out_frames()).div_ceil(BLOCK);
                let (fade, _) = play(&mut ab, &mut gain, &loud, blocks);
                assert!(
                    max(&fade) <= max(&endpoints) * db_to_lin(0.05),
                    "{protection:?} fade to {side:?}: {} over {}",
                    db(max(&fade)),
                    db(max(&endpoints))
                );
            }
        }
    }
}

#[test]
fn hot_master_drop_with_amp_protection_off() {
    assert_hot_master_drop(audivane_protocol::AmpProtection::Off);
}

#[test]
fn hot_master_drop_with_amp_limiting() {
    assert_hot_master_drop(audivane_protocol::AmpProtection::Limiter);
}

/// Short fades through the same output limiter in both directions. Warm
/// the lower amp first so its independent endpoint carries no gain
/// reduction left over from the higher plain side.
#[test]
fn mixed_ab_fades_stay_within_the_endpoints() {
    use audivane_dsp_core::db_to_lin;
    use audivane_protocol::HarmonicsDeviceKind;

    for (mode, knob, level) in [
        (LimiterMode::Off, -20.0, -6.0),
        (LimiterMode::Limit, 0.0, -0.1),
    ] {
        let position = HarmonicsVolumePosition::Digital;
        let mut amp = config(true, 0.0, position.clone(), mode);
        let mut plain = config(false, 0.0, position, mode);
        amp.limiter.ceiling_dbfs = -6.0;
        plain.limiter.ceiling_dbfs = -6.0;
        if mode == LimiterMode::Limit {
            let h = amp.harmonics.as_mut().unwrap();
            for device in &mut h.devices {
                if matches!(device.kind, HarmonicsDeviceKind::Source) {
                    device
                        .inputs
                        .iter_mut()
                        .for_each(|i| i.nominal_peak_v *= db_to_lin(-12.0));
                    device
                        .outputs
                        .iter_mut()
                        .for_each(|o| o.nominal_peak_v *= db_to_lin(-12.0));
                }
            }
        }
        let mut ab = pair_with(amp, plain, AbHeadroom::Fixed { db: 0.0 });
        ab.set_harmonics_master_volume(knob);
        let mut gain = StereoGainRamp::unity(FS);
        gain.set_volume_targets(knob, 0.0, false, false, false, false);
        let input = sine(db_to_lin(level) as f32);
        let mut out = [0; BLOCK * 2];
        let mut tap = [0.0; BLOCK * 2];
        let mut block = |ab: &mut AbChain| {
            let stats =
                ab.process_f32_with_gain_tapped(&input, &mut out, &mut gain, Some(&mut tap));
            assert_eq!(stats.clipped, 0);
            (peak(&tap), stats.limiter.gain_reduction_db)
        };
        let mut settle = |ab: &mut AbChain, side| {
            ab.select(side, 0);
            for _ in 0..80 {
                block(ab);
            }
            block(ab)
        };
        let (amp_peak, amp_reduction) = settle(&mut ab, Side::A);
        let (plain_peak, plain_reduction) = settle(&mut ab, Side::B);
        assert!(amp_peak > 0.01 && plain_peak > 0.01);
        if mode == LimiterMode::Limit {
            assert_eq!(amp_reduction, 0.0);
            assert!(plain_reduction > 1.0 && amp_peak < 0.9 * plain_peak);
        }
        let ceiling = amp_peak.max(plain_peak)
            * db_to_lin(if mode == LimiterMode::Limit {
                0.05
            } else {
                db(1.06)
            });
        let frames = 4096 + ab.latency_out_frames();
        for side in [Side::A, Side::B] {
            ab.select(side, 4096);
            for n in 0..frames.div_ceil(BLOCK) {
                let (played, _) = block(&mut ab);
                assert!(
                    played <= ceiling,
                    "{mode:?} fade to {side:?} block {n}: {played} > {ceiling}"
                );
            }
            for _ in 0..80 {
                let (played, _) = block(&mut ab);
                assert!(played <= ceiling);
            }
        }
    }
}

/// B's peak at 1 kHz is 6 dB above the neutral A at offset zero.
fn boosted_pair(mode: LimiterMode) -> AbChain {
    let position = HarmonicsVolumePosition::Digital;
    let a = config(false, 0.0, position.clone(), mode);
    let mut b = config(false, 0.0, position, mode);
    b.eq = Some(EqProfile {
        bands: vec![Band {
            kind: FilterType::Peaking,
            freq_hz: 1_000.0,
            gain_db: 6.0,
            q: 1.0,
            enabled: true,
        }],
        ..Default::default()
    });
    let mut ab = pair(a, b);
    ab.select(Side::B, 0);
    ab
}

fn play_in_blocks(ab: &mut AbChain, gain: &mut StereoGainRamp, input: &[f32]) -> ClipStats {
    let mut pcm = [0; BLOCK * 2];
    let mut result = ClipStats::default();
    for block in input.chunks(BLOCK * 2) {
        result.merge(ab.process_f32_with_gain(block, &mut pcm, gain));
    }
    result
}

#[test]
fn a_master_round_trip_never_creates_a_second_cut() {
    let quiet = sine(0.05).repeat(32);
    let loud = sine(0.9).repeat(250);
    for mode in [
        LimiterMode::Off,
        LimiterMode::Limit,
        LimiterMode::AutoHeadroom,
    ] {
        for ramp in [false, true] {
            let mut ab = boosted_pair(mode);
            let mut gain = StereoGainRamp::unity(FS);
            let fresh = play_in_blocks(&mut ab, &mut gain, &quiet);
            assert_eq!(fresh.limiter.learned_db, 0.0);
            assert_eq!(fresh.clipped, 0);
            ab.reset();
            let onset = play_in_blocks(&mut ab, &mut gain, &loud[..5 * BLOCK * 2]);
            if mode == LimiterMode::Off {
                assert!(
                    onset.clipped <= 2 * 96,
                    "fresh Off stream: {}",
                    onset.clipped
                );
            } else {
                assert_eq!(onset.clipped, 0);
            }

            for _ in 0..2 {
                assert_eq!(play_in_blocks(&mut ab, &mut gain, &loud).clipped, 0);
            }
            let learned = ab.headroom_store().max_need_db(2);
            let expected_need = if mode == LimiterMode::Off { 5.5 } else { 6.0 };
            assert_eq!(learned, expected_need, "{mode:?}");
            let before = play_in_blocks(&mut ab, &mut gain, &loud[..2 * BLOCK * 2]);
            let expected_db = db(0.9) + 6.0 - expected_need;
            assert!(
                (db(before.peak) - expected_db).abs() < 0.05,
                "{mode:?}: {}",
                before.peak
            );

            gain.set_targets([0.1; 3], ramp);
            play_in_blocks(&mut ab, &mut gain, &loud);
            // Wait in frames for existing limiter reduction to release
            // exactly. A residual from training is not a new reduction.
            let block = &loud[..2 * BLOCK];
            let released = (0..3 * FS as usize / BLOCK).any(|_| {
                play_in_blocks(&mut ab, &mut gain, block)
                    .limiter
                    .gain_reduction_db
                    == 0.0
            });
            assert!(released, "{mode:?}, ramp {ramp}: limiter did not release");
            assert_eq!(ab.headroom_db(), 0.0);
            assert_eq!(ab.headroom_store().max_need_db(2), learned);
            ab.select(Side::B, 0);
            gain.set_targets([1.0; 3], ramp);
            let up = play_in_blocks(&mut ab, &mut gain, &loud);
            assert_eq!(up.clipped, 0, "{mode:?}, ramp {ramp}");
            assert_eq!(up.limiter.events, 0, "{mode:?}, ramp {ramp}");
            assert_eq!(up.limiter.gain_reduction_db, 0.0, "{mode:?}, ramp {ramp}");
            assert_eq!(ab.overs(), [0.0, 0.0]);
            assert_eq!(ab.headroom_db(), learned);
            assert_eq!(ab.headroom_store().max_need_db(2), learned);
            let after = play_in_blocks(&mut ab, &mut gain, &loud[..2 * BLOCK * 2]);
            assert!((db(after.peak) - db(before.peak)).abs() < 0.05);
        }
    }
}

/// Without `auto_headroom` the cut covers the larger of the two sides'
/// needs: A's loud peak (a 100 Hz burst at 2x full scale, which B's 1 kHz
/// boost hardly touches) passed, A's need allowed after it would leave B's
/// later 1 kHz peaks (+5.1 dBFS) to clip, or to be limited, alone.
#[test]
fn the_cut_covers_both_sides_without_auto_headroom() {
    let fs = f64::from(FS);
    let burst: Vec<f32> = (0..FS as usize / 4)
        .flat_map(|i| {
            let x = (2.0 * (2.0 * std::f64::consts::PI * 100.0 * i as f64 / fs).sin()) as f32;
            [x, x]
        })
        .collect();
    for mode in [LimiterMode::Off, LimiterMode::Limit] {
        let mut ab = boosted_pair(mode);
        let mut gain = StereoGainRamp::unity(FS);
        gain.set_targets([0.1; 3], false);
        play_in_blocks(&mut ab, &mut gain, &burst);
        let first_need = ab.headroom_store().max_need_db(2);
        assert!(first_need >= 6.0);
        let steady = sine(0.9).repeat(150);
        play_in_blocks(&mut ab, &mut gain, &steady);
        // The volume comes back up with the burst long gone.
        gain.set_targets([1.0; 3], true);
        let stats = play_in_blocks(&mut ab, &mut gain, &steady);
        assert_eq!((stats.limiter.events, stats.clipped), (0, 0), "{mode:?}");
        assert_eq!(stats.limiter.gain_reduction_db, 0.0, "{mode:?}");
        assert!(stats.peak <= 1.0, "{mode:?}: peak {}", stats.peak);
        assert_eq!(ab.headroom_store().max_need_db(2), first_need);
        assert!(ab.headroom_db() >= 6.0, "{mode:?}: {}", ab.headroom_db());
    }
}

/// With no limiter the cut rises over a short smooth ramp, not a step: A
/// playing a steady 250 Hz while B's peaks (a +6 dB boost there, the input
/// slowly louder) raise the cut eleven times shows no discontinuity. The
/// second difference of the output stays near the sine's own (`a w^2`); a
/// 0.5 dB step would add its size times the sample value.
#[test]
fn the_cut_rises_without_clicks_with_no_limiter() {
    let a = config(
        false,
        0.0,
        HarmonicsVolumePosition::Digital,
        LimiterMode::Off,
    );
    let mut b = a.clone();
    b.eq = Some(EqProfile {
        bands: vec![Band {
            kind: FilterType::Peaking,
            freq_hz: 250.0,
            gain_db: 6.0,
            q: 1.0,
            enabled: true,
        }],
        ..Default::default()
    });
    let mut ab = pair(a, b);
    ab.select(Side::A, 0);
    let fs = f64::from(FS);
    let w = 2.0 * std::f64::consts::PI * 250.0 / fs;
    let frames = FS as usize;
    let input: Vec<f32> = (0..frames)
        .flat_map(|i| {
            let amp = 0.4 + 0.5 * i as f64 / frames as f64;
            let x = (amp * (w * i as f64).sin()) as f32;
            [x, x]
        })
        .collect();
    let mut out = vec![0i32; BLOCK * 2];
    let mut y = Vec::with_capacity(frames);
    for block in input.chunks(BLOCK * 2) {
        ab.process_f32(block, &mut out);
        y.extend(
            out[..block.len()]
                .iter()
                .step_by(2)
                .map(|&s| f64::from(s) / 2_147_483_648.0),
        );
    }
    assert!(ab.headroom_db() >= 5.0, "{}", ab.headroom_db());
    let worst = y
        .windows(3)
        .skip(100)
        .map(|v| (v[2] - 2.0 * v[1] + v[0]).abs())
        .fold(0.0_f64, f64::max);
    let sine = 0.9 * w * w;
    assert!(
        worst < 1.5 * sine,
        "second difference {worst} vs the sine's {sine}"
    );
}

/// A need learned at a fixed master never raises any side at any block,
/// in every volume position, on a single chain and on both A/B sides,
/// whichever side learns it.
#[test]
fn a_rising_need_never_raises_the_output() {
    assert_rising_need_is_monotone(24, 40);
}

#[cfg(feature = "qualification")]
#[test]
fn qualification_rising_need_remains_monotone_over_longer_windows() {
    assert_rising_need_is_monotone(40, 80);
}

fn assert_rising_need_is_monotone(prime_blocks: usize, observed_blocks: usize) {
    let quiet = sine(0.1);
    // Hot on the right channel only; the left is watched.
    let mut hot = sine(0.97);
    for (h, q) in hot.iter_mut().zip(&quiet).step_by(2) {
        *h = *q;
    }
    let left = |tap: &[f32]| {
        tap.iter()
            .step_by(2)
            .fold(0.0_f64, |m, &x| m.max(f64::from(x).abs()))
    };
    for position in positions() {
        let harmonics = |boost| config(true, boost, position.clone(), LimiterMode::AutoHeadroom);
        let plain = |boost| {
            config(
                false,
                boost,
                HarmonicsVolumePosition::Digital,
                LimiterMode::AutoHeadroom,
            )
        };
        let players = [
            ("single", Player::single(harmonics(6.0))),
            (
                "Harmonics side learns and plays",
                Player::ab(harmonics(6.0), plain(0.0), Side::A),
            ),
            (
                "plain side learns, Harmonics side plays",
                Player::ab(harmonics(0.0), plain(6.0), Side::A),
            ),
            (
                "Harmonics side learns, plain side plays",
                Player::ab(harmonics(6.0), plain(0.0), Side::B),
            ),
        ];
        for (name, mut p) in players {
            p.set(-6.0);
            p.run(&quiet, prime_blocks);
            let steady = left(&p.tap);
            let mut learned = 0.0;
            for n in 0..observed_blocks {
                let x = if n == 0 { &hot } else { &quiet };
                learned = (p.play)(x, &mut p.gain, &mut p.tap).limiter.learned_db;
                assert!(
                    db(left(&p.tap)) <= db(steady) + 0.02,
                    "{position:?} {name}: block {n} after the need rose played {:+.2} dB over steady",
                    db(left(&p.tap)) - db(steady)
                );
            }
            assert!(learned >= 5.0, "{position:?} {name}: learned {learned}");
        }
    }
}

/// With the balance off centre, a plain side's need is shared as its own
/// cut counts it (after the balance): both sides play the same cut on the
/// channel the balance favours, and the pair reports that cut.
#[test]
fn the_shared_need_follows_the_balance() {
    let quiet = sine(0.1);
    // Hot on the left channel, which a 3 dB balance right turns down.
    let mut hot = sine(0.95);
    for (h, q) in hot.iter_mut().zip(&quiet).skip(1).step_by(2) {
        *h = *q;
    }
    let right = |tap: &[f32]| {
        tap.iter()
            .skip(1)
            .step_by(2)
            .fold(0.0_f64, |m, &x| m.max(f64::from(x).abs()))
    };
    let play = |side: Side, train: bool| {
        let harmonics = config(
            true,
            0.0,
            HarmonicsVolumePosition::Digital,
            LimiterMode::Limit,
        );
        let plain = config(
            false,
            6.0,
            HarmonicsVolumePosition::Digital,
            LimiterMode::Limit,
        );
        let mut p = Player::ab(harmonics, plain, side);
        p.gain
            .set_volume_targets(0.0, 3.0, false, false, false, false);
        p.run(if train { &hot } else { &quiet }, 60);
        // Long enough for the limiter's release after the loud part.
        let (_, stats) = p.run(&quiet, 400);
        (right(&p.tap), stats.ab_headroom_db.unwrap())
    };
    let cut = |side| {
        let (base, _) = play(side, false);
        let (learned, shared) = play(side, true);
        (db(base) - db(learned), shared)
    };
    let (a, shared) = cut(Side::A);
    let (b, _) = cut(Side::B);
    assert!(a > 2.0, "the Harmonics side's cut {a:.2} dB");
    assert!((a - b).abs() < 0.1, "A cut {a:.2} dB, B {b:.2} dB");
    assert!(
        (a - shared).abs() < 0.1,
        "A cut {a:.2} dB, the pair reports {shared:.2}"
    );
}

/// The RMS level over the last 20 of `blocks` blocks of `x`, dB.
fn level(p: &mut Player, x: &[f32], blocks: usize) -> (f64, ClipStats) {
    let mut last = ClipStats::default();
    let mut sum = 0.0;
    for n in 0..blocks {
        last = (p.play)(x, &mut p.gain, &mut p.tap);
        if n >= blocks - 20 {
            sum += p
                .tap
                .iter()
                .map(|&v| f64::from(v) * f64::from(v))
                .sum::<f64>();
        }
    }
    (10.0 * (sum / (20 * p.tap.len()) as f64).log10(), last)
}

/// A need only the Harmonics side learns (at its Source point) cuts the
/// plain side as much, and a small knob move then moves both by what the
/// rule gives back (nothing while the knob stays inside the need).
#[test]
fn a_need_learned_at_the_harmonics_side_cuts_the_plain_side() {
    let harmonics = config(
        true,
        6.0,
        HarmonicsVolumePosition::Digital,
        LimiterMode::AutoHeadroom,
    );
    let plain = config(
        false,
        0.0,
        HarmonicsVolumePosition::Digital,
        LimiterMode::AutoHeadroom,
    );
    let mut fresh = Player::ab(harmonics.clone(), plain.clone(), Side::B);
    let (reference, _) = level(&mut fresh, &sine(0.1), 60);
    let mut p = Player::ab(harmonics, plain, Side::B);
    p.run(&sine(0.8), 60);
    let (cut, stats) = level(&mut p, &sine(0.1), 60);
    let shared = stats.ab_headroom_db.unwrap();
    assert!(shared > 3.0, "the shared need {shared}");
    assert!(
        (reference - cut - shared).abs() < 0.1,
        "B plays {:.2} dB down, the pair reports {shared:.2}",
        reference - cut
    );
    p.set(-0.1);
    let (moved, _) = level(&mut p, &sine(0.1), 60);
    assert!(
        (moved - cut).abs() < 0.05,
        "a 0.1 dB knob move took B from {cut:.2} to {moved:.2} dBFS"
    );
}

/// With a Harmonics side's volume after its Source point, an A/B pair cuts
/// both sides by the whole learned need at any volume (the volume never
/// covers it), whichever side learns it, so the match holds: 12 dB down,
/// each side plays the need quieter than a fresh pair, and the pair reports
/// it.
#[test]
fn a_pair_with_the_volume_after_the_source_cuts_both_sides_alike() {
    for position in [
        HarmonicsVolumePosition::pot(),
        HarmonicsVolumePosition::Device {
            device: "power".into(),
        },
        HarmonicsVolumePosition::AfterHarmonics,
    ] {
        for (harmonics_boost, plain_boost) in [(6.0, 0.0), (0.0, 6.0)] {
            let harmonics = config(
                true,
                harmonics_boost,
                position.clone(),
                LimiterMode::AutoHeadroom,
            );
            let plain = config(
                false,
                plain_boost,
                HarmonicsVolumePosition::Digital,
                LimiterMode::AutoHeadroom,
            );
            let mut cuts = Vec::new();
            for side in [Side::A, Side::B] {
                let mut fresh = Player::ab(harmonics.clone(), plain.clone(), side);
                fresh.set(-12.0);
                let (reference, _) = level(&mut fresh, &sine(0.05), 60);
                let mut p = Player::ab(harmonics.clone(), plain.clone(), side);
                p.set(-12.0);
                // The volume settles before the loud part, and the amp
                // recovers from it before the level is read (after the path
                // it runs at full drive, where the first loud block, clipped
                // at the virtual DAC, blocks its grid for a while).
                p.run(&sine(0.05), 20);
                p.run(&sine(0.9), 60);
                let (cut, stats) = level(&mut p, &sine(0.05), 400);
                let shared = stats.ab_headroom_db.unwrap();
                assert!(
                    shared > 3.0,
                    "{position:?} side {side}: the shared need {shared}"
                );
                assert!(
                    (reference - cut - shared).abs() < 0.05,
                    "{position:?} side {side}: plays {:.2} dB down, the pair reports {shared:.2}",
                    reference - cut
                );
                cuts.push(reference - cut);
            }
            assert!(
                (cuts[0] - cuts[1]).abs() < 0.05,
                "{position:?}: A cut {:.2} dB, B {:.2} dB",
                cuts[0],
                cuts[1]
            );
        }
    }
}

/// A need only the plain side learns (in `limit`, where the Harmonics
/// side's Source point does not learn on a single chain) cuts the Harmonics
/// side as much.
#[test]
fn a_need_learned_at_the_plain_side_cuts_the_harmonics_side() {
    let harmonics = config(
        true,
        0.0,
        HarmonicsVolumePosition::Digital,
        LimiterMode::Limit,
    );
    let plain = |boost| {
        config(
            false,
            boost,
            HarmonicsVolumePosition::Digital,
            LimiterMode::Limit,
        )
    };
    let drop = |side: Side, boost: f64| {
        let mut reference = Player::ab(harmonics.clone(), plain(0.0), side);
        reference.run(&sine(0.8), 60);
        // Long enough for the limiter's release after the loud part.
        let (at, _) = level(&mut reference, &sine(0.1), 400);
        let mut p = Player::ab(harmonics.clone(), plain(boost), side);
        p.run(&sine(0.8), 60);
        let (cut, stats) = level(&mut p, &sine(0.1), 400);
        (at - cut, stats.ab_headroom_db.unwrap())
    };
    let (a, shared) = drop(Side::A, 5.0);
    let (b, _) = drop(Side::B, 5.0);
    // B plays its +5 dB boost less the cut.
    let b = b + 5.0;
    assert!(a > 3.0, "the Harmonics side dropped {a:.2} dB");
    assert!((a - b).abs() < 0.2, "A dropped {a:.2} dB, B {b:.2} dB");
    assert!(
        (a - shared).abs() < 0.2,
        "A dropped {a:.2} dB, the pair reports {shared:.2}"
    );
}

/// Interleaved stereo pink-ish noise (summed xorshift octaves) at `rms_dbfs`.
fn noise(seconds: f64, rms_dbfs: f64) -> Vec<f32> {
    let n = (seconds * f64::from(FS)) as usize;
    let mut seed: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut state = [[0.0f64; 3]; 2];
    let mut x = Vec::with_capacity(n * 2);
    for _ in 0..n {
        for s in &mut state {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            let w = (seed >> 11) as f64 / (1u64 << 53) as f64 * 2.0 - 1.0;
            s[0] = 0.99765 * s[0] + w * 0.099_046_0;
            s[1] = 0.96300 * s[1] + w * 0.296_516_4;
            s[2] = 0.57000 * s[2] + w * 1.052_691_3;
            x.push(s[0] + s[1] + s[2] + w * 0.1848);
        }
    }
    let rms = (x.iter().map(|v| v * v).sum::<f64>() / x.len() as f64).sqrt();
    let g = 10f64.powf(rms_dbfs / 20.0) / rms;
    x.into_iter().map(|v| (v * g) as f32).collect()
}

/// The A/B hop meter and an independent loudness meter read the same
/// settled material. The limiter-flag witnesses need only the first pass.
fn measure_side(
    a: &ChainConfig,
    b: &ChainConfig,
    input: &[f32],
    knob_db: f64,
    headroom: AbHeadroom,
    side: Side,
    measure: bool,
) -> (f64, f64, bool, usize) {
    let mut ab = pair_with(a.clone(), b.clone(), headroom);
    ab.select(side, 0);
    ab.set_measure_epoch(u32::from(measure));
    ab.set_harmonics_master_volume(knob_db);
    let mut gain = StereoGainRamp::unity(FS);
    gain.set_volume_targets(knob_db, 0.0, false, false, false, false);
    let mut out = [0i32; BLOCK * 2];
    let mut tap = [0.0f32; BLOCK * 2];
    let mut meter = LufsMeter::new(f64::from(FS), 2);
    let (mut sa, mut sb, mut limited, mut hops) = (0.0, 0.0, false, 0);
    let (mut l, mut r) = (Vec::new(), Vec::new());
    for (n, block) in input.chunks(BLOCK * 2).enumerate() {
        ab.process_f32_with_gain_tapped(block, &mut out, &mut gain, Some(&mut tap));
        while let Some(hop) = ab.pop_measure_hop() {
            if n * BLOCK >= FS as usize {
                sa += hop.a;
                sb += hop.b;
                limited |= hop.limited;
                hops += 1;
            }
        }
        if n * BLOCK >= FS as usize {
            l.clear();
            r.clear();
            for [left, right] in tap[..block.len()].as_chunks::<2>().0 {
                l.push(f64::from(*left));
                r.push(f64::from(*right));
            }
            meter.push(&[&l, &r]);
        }
    }
    (
        10.0 * (sa / sb).log10(),
        meter.integrated_lufs(),
        limited,
        hops,
    )
}

fn assert_measured_match(position: HarmonicsVolumePosition, input: &[f32]) {
    let a = config(true, 8.0, position.clone(), LimiterMode::AutoHeadroom);
    let b = config(
        false,
        0.0,
        HarmonicsVolumePosition::Digital,
        LimiterMode::AutoHeadroom,
    );
    for knob in [0.0, -12.0] {
        let (offset, la, limited, hops) =
            measure_side(&a, &b, input, knob, AbHeadroom::Auto, Side::A, true);
        let (_, lb, _, _) = measure_side(&a, &b, input, knob, AbHeadroom::Auto, Side::B, false);
        assert!(
            hops > 0 && la.is_finite() && lb.is_finite(),
            "{position:?} at {knob}: no complete measurement"
        );
        assert!(!limited, "{position:?} at {knob}: limited");
        assert!(
            (offset - (la - lb)).abs() < 0.1,
            "{position:?} at {knob}: measured A {offset:+.2} dB over B, the output {:+.2}",
            la - lb
        );
    }
}

#[test]
fn measured_match_meters_the_digital_master() {
    assert_measured_match(HarmonicsVolumePosition::Digital, &noise(2.2, -16.0));
}

#[test]
fn measured_match_meters_the_pot_master() {
    assert_measured_match(HarmonicsVolumePosition::pot(), &noise(2.2, -16.0));
}

#[test]
fn measured_match_meters_the_device_master() {
    assert_measured_match(
        HarmonicsVolumePosition::Device {
            device: "power".into(),
        },
        &noise(2.2, -16.0),
    );
}

#[test]
fn measured_match_meters_the_post_amp_master() {
    assert_measured_match(HarmonicsVolumePosition::AfterHarmonics, &noise(2.2, -16.0));
}

#[cfg(feature = "qualification")]
#[test]
fn qualification_measured_match_meters_each_side_on_long_noise() {
    let input = noise(5.0, -16.0);
    for position in positions() {
        assert_measured_match(position, &input);
    }
}

fn measurement_flags_limiting(
    a: &ChainConfig,
    b: &ChainConfig,
    input: &[f32],
    headroom: AbHeadroom,
) -> bool {
    let (_, _, limited, hops) = measure_side(a, b, input, 0.0, headroom, Side::A, true);
    assert!(
        hops > 0,
        "the limiter flag needs a complete measurement hop"
    );
    limited
}

/// A measurement that hears the output limiter reduce the level says so
/// (the hops are marked limited).
#[test]
fn a_measurement_under_the_limiter_says_so() {
    // The amp's +6 dB gain plays past full scale: the limiter takes it.
    let mut a = config(
        true,
        0.0,
        HarmonicsVolumePosition::AfterHarmonics,
        LimiterMode::Limit,
    );
    a.limiter.ceiling_dbfs = -6.0;
    a.harmonics.as_mut().unwrap().amp_gain = audivane_protocol::AmpGain::Plus6;
    let mut b = config(
        false,
        0.0,
        HarmonicsVolumePosition::Digital,
        LimiterMode::Limit,
    );
    b.limiter.ceiling_dbfs = -6.0;
    let input = noise(1.6, -8.0);
    let limited = measurement_flags_limiting(&a, &b, &input, AbHeadroom::Auto);
    assert!(limited, "the limiter worked on A and no hop says so");
    let quiet = measurement_flags_limiting(&a, &b, &noise(1.6, -30.0), AbHeadroom::Auto);
    assert!(!quiet, "quiet material is not limited");
}

/// The side not playing while a match is measured would be limited when
/// selected (B's boosted band, no shared headroom): the measurement says
/// so, and does not when B's band is flat.
#[test]
fn a_measurement_hears_the_limiter_on_the_side_not_playing() {
    let mut a = config(
        false,
        0.0,
        HarmonicsVolumePosition::Digital,
        LimiterMode::Limit,
    );
    a.limiter.ceiling_dbfs = -1.5;
    let band = |gain_db| {
        let mut b = a.clone();
        b.eq = Some(EqProfile {
            bands: vec![Band {
                kind: FilterType::Peaking,
                freq_hz: 1_000.0,
                gain_db,
                q: 3.0,
                enabled: true,
            }],
            ..EqProfile::default()
        });
        b
    };
    // A 200 Hz tone with 1 kHz bursts the boosted band lifts past the
    // ceiling.
    let input: Vec<f32> = (0..3 * FS as usize / 2)
        .flat_map(|n| {
            let t = n as f32;
            let base = (std::f32::consts::TAU * t / 240.0).sin() * 0.28;
            let burst = if (n / BLOCK) % 50 < 4 {
                (std::f32::consts::TAU * t / 48.0).sin() * 0.51
            } else {
                0.0
            };
            [base + burst; 2]
        })
        .collect();
    let fixed = AbHeadroom::Fixed { db: 0.0 };
    let limited = measurement_flags_limiting(&a, &band(12.0), &input, fixed);
    assert!(limited, "B would be limited and no hop says so");
    let flat = measurement_flags_limiting(&a, &band(0.0), &input, fixed);
    assert!(!flat, "neither side reaches the ceiling");
}

/// A new stream forgets the Source point's need: a chain reset after loud
/// material plays quiet material as a fresh chain does.
#[test]
fn a_reset_forgets_the_source_need() {
    for position in positions() {
        let c = config(true, 6.0, position.clone(), LimiterMode::AutoHeadroom);
        let mut fresh = Player::single(c.clone());
        let (reference, _) = level(&mut fresh, &sine(0.1), 60);
        let mut p = Player::single(c);
        let (_, hot) = p.run(&sine(0.8), 60);
        assert!(
            hot.limiter.learned_db > 0.0,
            "{position:?}: the source trained"
        );
        (p.reset)();
        let (after, stats) = level(&mut p, &sine(0.1), 60);
        assert_eq!(stats.limiter.learned_db, 0.0, "{position:?}");
        assert!(
            (after - reference).abs() < 0.01,
            "{position:?}: {after:.2} against {reference:.2}"
        );
    }
}

#[test]
fn live_match_on_an_in_stage_knob_has_no_block_edges() {
    use audivane_protocol::HarmonicsVolumePosition;
    for position in [
        HarmonicsVolumePosition::Digital,
        HarmonicsVolumePosition::pot(),
    ] {
        for headroom in [AbHeadroom::Fixed { db: 0.0 }, AbHeadroom::Auto] {
            const QUANTUM: usize = 480;
            let a = config(true, 0.0, position.clone(), LimiterMode::Off);
            let make = |offset| {
                let spec = || ChainSpec {
                    max_block: QUANTUM,
                    ..spec(a.clone())
                };
                AbChain::new(
                    spec(),
                    spec(),
                    AbLevel {
                        headroom,
                        ..AbLevel::fixed(offset)
                    },
                )
                .unwrap()
            };
            let mut live = make(0.0);
            let mut steady = make(0.0);
            let mut volume = StereoGainRamp::unity(FS);
            volume.set_targets([10f64.powf(-12.0 / 20.0); 3], false);
            let input = sine(0.05)
                .into_iter()
                .cycle()
                .skip(24)
                .take(QUANTUM * 2)
                .collect::<Vec<_>>();
            let (mut out, mut tap, mut reference) =
                ([0; QUANTUM * 2], [0.0; QUANTUM * 2], [0.0; QUANTUM * 2]);
            for ab in [&mut live, &mut steady] {
                ab.set_harmonics_master_volume(-12.0);
                for _ in 0..80 {
                    ab.process_f32_with_gain_tapped(&input, &mut out, &mut volume, Some(&mut tap));
                }
            }
            steady.process_f32_with_gain_tapped(
                &input,
                &mut out,
                &mut volume,
                Some(&mut reference),
            );
            live.set_level_offset_db(24.0);
            let mut previous = None::<f64>;
            let mut max_block_step = 0.0_f64;
            let mut max_ratio = f64::NEG_INFINITY;
            for _ in 0..12 {
                live.process_f32_with_gain_tapped(&input, &mut out, &mut volume, Some(&mut tap));
                let ratios =
                    [0, QUANTUM - 1].map(|i| db((tap[2 * i] / reference[2 * i]).abs().into()));
                if let Some(previous) = previous {
                    max_block_step = max_block_step.max((ratios[0] - previous).abs());
                }
                max_ratio = max_ratio.max(ratios[0]);
                previous = Some(ratios[1]);
            }
            eprintln!("{position:?} {headroom:?}: maximum boundary change {max_block_step:.3} dB");
            assert!(
                max_block_step < 0.2,
                "{position:?} {headroom:?}: {max_block_step:.3} dB at a block edge"
            );
            assert!(
                max_ratio < 0.1,
                "{position:?} {headroom:?}: rose {max_ratio:.3} dB"
            );
            assert!((previous.unwrap() + 24.0).abs() < 0.15);
        }
    }
}
