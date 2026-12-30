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

use audivane_dsp_core::chain::{AbChain, Chain, ChainSpec, Side};
use audivane_dsp_core::level::ab_level::AbLevel;
use audivane_dsp_core::level::gain::StereoGainRamp;
use audivane_dsp_core::output::dither::ClipStats;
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

/// Short fades through the same output limiter in both directions. Warm
/// the lower amp first so its independent endpoint carries no gain
/// reduction left over from the higher plain side.
#[test]
fn mixed_ab_fades_stay_within_the_endpoints() {
    use audivane_dsp_core::math::db::db_to_lin;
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
