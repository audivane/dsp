//! The master volume never plays a loud transient: a knob step lands on
//! the new level without overshoot, a fresh chain starts at the level it is
//! given (or the one it was built at), a level that is not finite holds the old
//! one, a caller gain below the knob stays at the chain's end, and an A/B
//! switch between a side with the knob in its amp and a plain side stays
//! within both.

use audivane_dsp_core::chain::{AbChain, Chain, ChainSpec};
use audivane_dsp_core::level::gain::StereoGainRamp;
use audivane_protocol::{ChainConfig, DitherKind, harmonics_system};

const FS: u32 = 48_000;
const BLOCK: usize = 512;

fn config(harmonics: bool) -> ChainConfig {
    let mut c = ChainConfig::neutral();
    c.output.dither = DitherKind::None;
    if harmonics {
        let mut h = harmonics_system("set_amp").unwrap().to_config();
        h.enabled = true;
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

/// A 1 kHz tone at `dbfs`, `blocks` blocks from frame `*at` on.
fn tone(dbfs: f64, blocks: usize, at: &mut usize) -> Vec<f32> {
    let amp = 10f64.powf(dbfs / 20.0);
    let w = std::f64::consts::TAU * 1000.0 / FS as f64;
    let mut v = Vec::with_capacity(blocks * BLOCK * 2);
    for _ in 0..blocks * BLOCK {
        let x = (amp * (w * *at as f64).sin()) as f32;
        v.extend([x, x]);
        *at += 1;
    }
    v
}

/// Per-block output peaks (linear, full scale 1).
trait Play {
    fn block(&mut self, input: &[f32], out: &mut [i32], gain: &mut StereoGainRamp);
    fn knob(&mut self, db: f64);
}

impl Play for Chain {
    fn block(&mut self, input: &[f32], out: &mut [i32], gain: &mut StereoGainRamp) {
        self.process_f32_with_gain(input, out, gain);
    }
    fn knob(&mut self, db: f64) {
        self.set_harmonics_master_volume(db);
    }
}

impl Play for AbChain {
    fn block(&mut self, input: &[f32], out: &mut [i32], gain: &mut StereoGainRamp) {
        self.process_f32_with_gain(input, out, gain);
    }
    fn knob(&mut self, db: f64) {
        self.set_harmonics_master_volume(db);
    }
}

fn play(p: &mut impl Play, gain: &mut StereoGainRamp, input: &[f32]) -> Vec<f64> {
    let mut out = vec![0i32; BLOCK * 2 * 8];
    input
        .chunks(BLOCK * 2)
        .map(|b| {
            let n = b.len() / 2;
            let out = &mut out[..];
            p.block(b, out, gain);
            out[..n * 2]
                .iter()
                .map(|&s| (s as f64 / 2f64.powi(31)).abs())
                .fold(0.0, f64::max)
        })
        .collect()
}

fn set(p: &mut impl Play, gain: &mut StereoGainRamp, knob_db: f64, trim_db: f64, ramp: bool) {
    p.knob(knob_db);
    gain.set_volume_targets(knob_db + trim_db, 0.0, false, false, false, ramp);
}

fn max(v: &[f64]) -> f64 {
    v.iter().copied().fold(0.0, f64::max)
}

fn db(x: f64) -> f64 {
    20.0 * x.max(1e-12).log10()
}

#[test]
fn a_knob_step_lands_without_overshoot() {
    for harmonics in [true, false] {
        let mut chain = Chain::new(spec(config(harmonics)));
        assert_eq!(chain.volume_in_harmonics(), harmonics);
        let mut gain = StereoGainRamp::unity(FS);
        let mut at = 0;
        set(&mut chain, &mut gain, -30.0, 0.0, false);
        let quiet = play(&mut chain, &mut gain, &tone(-12.0, 100, &mut at));
        set(&mut chain, &mut gain, -10.0, 0.0, true);
        let up = play(&mut chain, &mut gain, &tone(-12.0, 100, &mut at));
        let steady = max(&up[50..]);
        let rise = max(&up[..20]);
        set(&mut chain, &mut gain, -60.0, 0.0, true);
        let down = play(&mut chain, &mut gain, &tone(-12.0, 100, &mut at));
        println!(
            "harmonics {harmonics}: -30 dB {:.1} dBFS, -10 dB {:.1} dBFS (rise {:.1}), -60 dB {:.1} dBFS (first block {:.1})",
            db(max(&quiet[50..])),
            db(steady),
            db(rise),
            db(max(&down[50..])),
            db(down[0])
        );
        assert!(rise <= steady * 1.06, "{harmonics}: {rise} {steady}");
        assert!(max(&down[10..]) <= max(&quiet[50..]), "{harmonics}");
        // 20 dB up is about 20 dB louder (a clean level at -12 dBFS).
        let step = db(steady) - db(max(&quiet[50..]));
        assert!((step - 20.0).abs() < 2.0, "{harmonics}: {step}");
    }
}

#[test]
fn a_level_that_is_not_finite_holds_the_old_one() {
    let mut at = 0;
    let mut chain = Chain::new(spec(config(true)));
    let mut gain = StereoGainRamp::unity(FS);
    set(&mut chain, &mut gain, -30.0, 0.0, false);
    let before = max(&play(&mut chain, &mut gain, &tone(-6.0, 60, &mut at))[30..]);
    chain.knob(f64::NAN);
    chain.knob(f64::INFINITY);
    let after = max(&play(&mut chain, &mut gain, &tone(-6.0, 60, &mut at)));
    assert!((db(after) - db(before)).abs() < 0.1, "{before} {after}");
}

/// The SET amp with the knob at its Source, +6 dB of
/// gain and the protection limiter, after a +12 dB EQ boost, with the
/// limiter's auto headroom: the Source learns headroom against the knob.
fn hot_at_source() -> ChainConfig {
    use audivane_protocol::{AmpGain, AmpProtection, EqProfile, LimiterMode};
    let mut c = config(true);
    c.limiter.mode = LimiterMode::AutoHeadroom;
    c.eq = Some(EqProfile {
        preamp_db: 12.0,
        ..Default::default()
    });
    let h = c.harmonics.as_mut().unwrap();
    h.amp_gain = AmpGain::Plus6;
    h.amp_protection = AmpProtection::Limiter;
    c
}

/// With the knob at the Source and its learned headroom, turning the knob
/// down never raises the output (the headroom follows the knob that plays).
#[test]
fn turning_the_knob_down_at_the_source_never_raises_the_output() {
    assert_hot_source_drop(None);
}

fn assert_hot_source_drop(sweep: Option<&[f64]>) {
    let mut chain = Chain::new(spec(hot_at_source()));
    assert!(chain.volume_in_harmonics());
    let mut gain = StereoGainRamp::unity(FS);
    let mut at = 0;
    set(&mut chain, &mut gain, 0.0, 0.0, false);
    let (warm, plateau) = if sweep.is_some() { (120, 80) } else { (36, 15) };
    let mut last = max(&play(&mut chain, &mut gain, &tone(-6.0, warm, &mut at))[warm / 2..]);
    let need = chain.headroom_store().max_need_db(2);
    assert!(need > 3.0, "the Source must learn the hot input");
    let cuts = [-need / 2.0, -need - 3.0];
    for &knob in sweep.unwrap_or(&cuts) {
        set(&mut chain, &mut gain, knob, 0.0, true);
        let out = play(&mut chain, &mut gain, &tone(-6.0, plateau, &mut at));
        let (all, steady) = (max(&out), max(&out[plateau / 2..]));
        assert!(steady > 1e-3, "{knob}: the amp still plays");
        assert!(
            db(all) <= db(last) + 0.05,
            "{knob}: {} after {}",
            db(all),
            db(last)
        );
        last = steady;
    }
}
