//! The master volume never plays a loud transient: a knob step lands on
//! the new level without overshoot, a fresh chain starts at the level it is
//! given (or the one it was built at), a level that is not finite holds the old
//! one, a caller gain below the knob stays at the chain's end, and an A/B
//! switch between a side with the knob in its amp and a plain side stays
//! within both.

use audivane_dsp_core::chain::{AbChain, Chain, ChainSpec, Side};
use audivane_dsp_core::level::ab_level::AbLevel;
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

fn db_to_lin(db: f64) -> f64 {
    10f64.powf(db / 20.0)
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
fn a_fresh_chain_starts_at_its_level() {
    let mut at = 0;
    let input = tone(-6.0, 60, &mut at);
    let mut chain = Chain::new(spec(config(true)));
    let mut gain = StereoGainRamp::unity(FS);
    set(&mut chain, &mut gain, -40.0, 0.0, false);
    let p = play(&mut chain, &mut gain, &input);
    let steady = max(&p[30..]);
    println!(
        "fresh at -40 dB: first blocks {:.1} dBFS, steady {:.1} dBFS",
        db(max(&p[..10])),
        db(steady)
    );
    assert!(max(&p[..30]) <= steady * 1.06);

    // Never told a level: it plays at the level it was built at (unity
    // here), with the caller's gain at the end. (A quiet tone: at unity the
    // amp would clip at the quantizer.)
    let input = tone(-30.0, 60, &mut at);
    let mut unset = Chain::new(spec(config(true)));
    let mut gain = StereoGainRamp::unity(FS);
    gain.set_volume_targets(-40.0, 0.0, false, false, false, false);
    let p = play(&mut unset, &mut gain, &input);
    println!("unset knob: {:.1} dBFS", db(max(&p[30..])));
    assert!(
        max(&p)
            <= max(&play(
                &mut Chain::new(spec(config(true))),
                &mut StereoGainRamp::unity(FS),
                &input
            )) * db_to_lin(-40.0)
                * 1.06
    );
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

#[test]
fn a_caller_gain_below_the_knob_stays_at_the_end() {
    let mut at = 0;
    let input = tone(-12.0, 60, &mut at);
    let level = |trim| {
        let mut chain = Chain::new(spec(config(true)));
        let mut gain = StereoGainRamp::unity(FS);
        set(&mut chain, &mut gain, -10.0, trim, false);
        max(&play(&mut chain, &mut gain, &input)[30..])
    };
    let (full, trimmed) = (level(0.0), level(-12.0));
    // The amp hears the same drive; only the output is 12 dB lower.
    assert!(
        (db(full) - db(trimmed) - 12.0).abs() < 0.05,
        "{full} {trimmed}"
    );
}

#[test]
fn a_caller_gain_above_the_knob_never_boosts() {
    let mut at = 0;
    let input = tone(-12.0, 60, &mut at);
    let level = |caller_db: f64| {
        let mut chain = Chain::new(spec(config(true)));
        let mut gain = StereoGainRamp::unity(FS);
        chain.knob(-18.0);
        gain.set_volume_targets(caller_db, 0.0, false, false, false, false);
        max(&play(&mut chain, &mut gain, &input)[30..])
    };
    // Unity from the caller with the knob at -18 dB plays at the knob, not
    // 18 dB above it.
    assert!((db(level(0.0)) - db(level(-18.0))).abs() < 0.05);
}

/// Measured A/B matching meters both sides at the same point (before the
/// knob and their offsets): an amp side with the knob inside and a plain
/// side measure the same difference at any knob, so a matched pair stays
/// matched (a 30 dB knob was 30 dB of error).
#[test]
fn measured_matching_keeps_a_matched_pair() {
    let rms_db = |ab: &mut AbChain, gain: &mut StereoGainRamp, side: Side, at: &mut usize| {
        ab.select(side, 0);
        let mut out = vec![0i32; BLOCK * 2];
        let mut sum = 0.0;
        let mut n = 0usize;
        for (k, b) in tone(-12.0, 80, at).chunks(BLOCK * 2).enumerate() {
            ab.process_f32_with_gain(b, &mut out, gain);
            if k >= 40 {
                for &s in &out {
                    let x = s as f64 / 2f64.powi(31);
                    sum += x * x;
                    n += 1;
                }
            }
        }
        10.0 * (sum / n as f64).log10()
    };
    let measure = |ab: &mut AbChain, gain: &mut StereoGainRamp, at: &mut usize| {
        ab.set_measure_epoch(1);
        let mut out = vec![0i32; BLOCK * 2];
        let (mut ea, mut eb) = (0.0, 0.0);
        for (k, b) in tone(-12.0, 200, at).chunks(BLOCK * 2).enumerate() {
            ab.process_f32_with_gain(b, &mut out, gain);
            while let Some(h) = ab.pop_measure_hop() {
                if k > 40 {
                    ea += h.a;
                    eb += h.b;
                }
            }
        }
        ab.set_measure_epoch(0);
        // B plus this offset is as loud as A.
        10.0 * (ea / eb).log10()
    };
    for knob in [-30.0, -10.0] {
        let mut at = 0;
        let pair = |offset| {
            AbChain::new(
                spec(config(true)),
                spec(config(false)),
                AbLevel::fixed(offset),
            )
            .unwrap()
        };
        let mut ab = pair(0.0);
        let mut gain = StereoGainRamp::unity(FS);
        set(&mut ab, &mut gain, knob, 0.0, false);
        let heard = rms_db(&mut ab, &mut gain, Side::A, &mut at)
            - rms_db(&mut ab, &mut gain, Side::B, &mut at);
        let proposed = measure(&mut ab, &mut gain, &mut at);
        // Already matched at that offset: measuring again proposes it again.
        let mut matched = pair(heard);
        let mut gain = StereoGainRamp::unity(FS);
        set(&mut matched, &mut gain, knob, 0.0, false);
        let again = measure(&mut matched, &mut gain, &mut at);
        println!(
            "knob {knob}: heard {heard:.2} dB, proposed {proposed:.2}, matched again {again:.2}"
        );
        assert!(
            (proposed - heard).abs() < 0.5,
            "{knob}: {proposed} vs {heard}"
        );
        assert!((again - heard).abs() < 0.5, "{knob}: {again} vs {heard}");
    }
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

#[cfg(feature = "qualification")]
#[test]
fn qualification_hot_source_drop_across_the_knob_sweep() {
    assert_hot_source_drop(Some(&[-1.0, -3.0, -5.0, -6.0, -6.93, -8.0, -12.0]));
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

/// The review's A/B case: a SET amp at +6 dB of Gain on A (the knob at its
/// Source), a plain side with a +12 dB EQ boost on B, the auto
/// headroom: lowering the master never raises either side, with amp
/// protection off or the limiter. (The shared cut relaxed with the master
/// on both sides, and A's saturated amp turned that into a rise of 3 to
/// 6 dB; the cut now covers the plain side only.) A switch each way stays
/// a crossfade never above both sides.
#[cfg(feature = "qualification")]
#[test]
fn qualification_lowering_the_master_never_raises_either_ab_side() {
    use audivane_protocol::ipc::AbHeadroom;
    use audivane_protocol::{AmpGain, AmpProtection, EqProfile, LimiterMode};
    for protection in [AmpProtection::Off, AmpProtection::Limiter] {
        let mut amp = config(true);
        amp.limiter.mode = LimiterMode::AutoHeadroom;
        let h = amp.harmonics.as_mut().unwrap();
        h.amp_gain = AmpGain::Plus6;
        h.amp_protection = protection;
        let mut plain = config(false);
        plain.limiter.mode = LimiterMode::AutoHeadroom;
        plain.eq = Some(EqProfile {
            preamp_db: 12.0,
            ..Default::default()
        });
        let level = AbLevel {
            headroom: AbHeadroom::Auto,
            ..AbLevel::fixed(0.0)
        };
        let mut ab = AbChain::new(spec(amp), spec(plain), level).unwrap();
        let mut gain = StereoGainRamp::unity(FS);
        let mut at = 0;
        let mut at2 = 1 << 30;
        let mut steady = |ab: &mut AbChain, gain: &mut StereoGainRamp, side: Side| {
            ab.select(side, 0);
            max(&play(ab, gain, &tone(-1.0, 90, &mut at))[40..])
        };
        set(&mut ab, &mut gain, 0.0, 0.0, false);
        let mut last = [
            steady(&mut ab, &mut gain, Side::A),
            steady(&mut ab, &mut gain, Side::B),
        ];
        println!(
            "{protection:?} knob 0: A {:.2} dBFS, B {:.2}",
            db(last[0]),
            db(last[1])
        );
        for knob in [-1.0, -3.0, -6.0, -9.0, -12.0] {
            set(&mut ab, &mut gain, knob, 0.0, true);
            let now = [
                steady(&mut ab, &mut gain, Side::A),
                steady(&mut ab, &mut gain, Side::B),
            ];
            println!(
                "{protection:?} knob {knob}: A {:.2} dBFS, B {:.2}",
                db(now[0]),
                db(now[1])
            );
            // A switch each way is a crossfade never above both sides.
            for to in [Side::A, Side::B] {
                ab.select(if to == Side::A { Side::B } else { Side::A }, 0);
                let _ = play(&mut ab, &mut gain, &tone(-1.0, 40, &mut at2));
                ab.select(to, 4096);
                let fade = max(&play(&mut ab, &mut gain, &tone(-1.0, 40, &mut at2)));
                assert!(
                    fade <= now[0].max(now[1]) * 10f64.powf(0.05 / 20.0),
                    "{protection:?} {knob}: fade to {to:?} {} over {} / {}",
                    db(fade),
                    db(now[0]),
                    db(now[1])
                );
            }
            // Within 0.1 dB: the amp's own compression changes a little
            // with its drive.
            for k in 0..2 {
                assert!(
                    db(now[k]) <= db(last[k]) + 0.1,
                    "{protection:?} {knob}: side {k} {} after {}",
                    db(now[k]),
                    db(last[k])
                );
            }
            last = now;
        }
    }
}

/// A SET amp at +6 dB of Gain (protection off) peaks over full scale. A/B
/// `auto` with the output limiter in `limit`: side A carries the knob in a
/// hot amp (+6 dB Gain, its load's nominal peak times `load`,
/// `protection`), side B is plain.
#[cfg(feature = "qualification")]
fn hot_pair(load: f64, gain: audivane_protocol::AmpGain, protection: bool) -> AbChain {
    use audivane_protocol::ipc::AbHeadroom;
    use audivane_protocol::{AmpProtection, HarmonicsDeviceKind, LimiterMode};
    let mut amp = config(true);
    amp.limiter.mode = LimiterMode::Limit;
    let h = amp.harmonics.as_mut().unwrap();
    h.amp_gain = gain;
    h.amp_protection = if protection {
        AmpProtection::Limiter
    } else {
        AmpProtection::Off
    };
    for d in &mut h.devices {
        if matches!(d.kind, HarmonicsDeviceKind::Load { .. }) {
            d.inputs.iter_mut().for_each(|i| i.nominal_peak_v *= load);
            d.outputs.iter_mut().for_each(|o| o.nominal_peak_v *= load);
        }
    }
    let mut plain = config(false);
    plain.limiter.mode = LimiterMode::Limit;
    let level = AbLevel {
        headroom: AbHeadroom::Auto,
        ..AbLevel::fixed(0.0)
    };
    AbChain::new(spec(amp), spec(plain), level).unwrap()
}

/// A near-full-scale passage: an 80 Hz square, then a 1 kHz sine, both at
/// -0.1 dBFS, `blocks` blocks each.
#[cfg(feature = "qualification")]
fn loud(blocks: usize, at: &mut usize) -> Vec<f32> {
    let amp = db_to_lin(-0.1);
    let mut v = Vec::with_capacity(blocks * BLOCK * 4);
    for k in 0..2 * blocks * BLOCK {
        let t = *at as f64 / FS as f64;
        let x = if k < blocks * BLOCK {
            amp * (std::f64::consts::TAU * 80.0 * t).sin().signum()
        } else {
            amp * (std::f64::consts::TAU * 1000.0 * t).sin()
        };
        v.extend([x as f32, x as f32]);
        *at += 1;
    }
    v
}

/// The output's peak (linear) and its frames at full scale.
#[cfg(feature = "qualification")]
fn clips(p: &mut impl Play, gain: &mut StereoGainRamp, input: &[f32]) -> (f64, usize) {
    let mut out = vec![0i32; BLOCK * 2];
    let (mut peak, mut clipped) = (0.0f64, 0);
    for b in input.chunks(BLOCK * 2) {
        let n = b.len() / 2;
        p.block(b, &mut out, gain);
        for f in out[..n * 2].chunks(2) {
            if f.iter().any(|&s| s == i32::MAX || s <= i32::MIN + 1) {
                clipped += 1;
            }
            for &s in f {
                peak = peak.max((s as f64 / 2f64.powi(31)).abs());
            }
        }
    }
    (peak, clipped)
}

/// A side whose amp drives its output past full scale goes through the one
/// output limiter, which runs on every side (no skipping for an amp): no
/// frame clips when a loud passage follows quiet playback, when the knob
/// rises into it, or while it holds, however hot the load's calibration.
#[cfg(feature = "qualification")]
#[test]
fn qualification_amp_side_over_full_scale_never_clips() {
    use audivane_protocol::AmpGain;
    // Stock load: a loud passage after quiet playback.
    let mut ab = hot_pair(1.0, AmpGain::Plus6, false);
    let mut gain = StereoGainRamp::unity(FS);
    let mut at = 0;
    set(&mut ab, &mut gain, 0.0, 0.0, false);
    let quiet = clips(&mut ab, &mut gain, &tone(-40.0, 40, &mut at));
    let onset = clips(&mut ab, &mut gain, &loud(40, &mut at));
    println!(
        "stock load: quiet {:.2} dBFS, onset {:.2} dBFS, {} clipped",
        db(quiet.0),
        db(onset.0),
        onset.1
    );
    assert_eq!(quiet.1 + onset.1, 0);
    // Turning down from there never raises it.
    set(&mut ab, &mut gain, -6.0, 0.0, true);
    let down = clips(&mut ab, &mut gain, &loud(40, &mut at));
    assert!(
        down.0 <= onset.0 * db_to_lin(0.1),
        "{} after {}",
        db(down.0),
        db(onset.0)
    );

    // Half the load's nominal peak: the knob rises into a loud passage.
    let mut ab = hot_pair(0.5, AmpGain::Plus6, false);
    let mut gain = StereoGainRamp::unity(FS);
    let mut at = 0;
    set(&mut ab, &mut gain, -20.0, 0.0, false);
    let low = clips(&mut ab, &mut gain, &loud(20, &mut at));
    set(&mut ab, &mut gain, 0.0, 0.0, true);
    let up = clips(&mut ab, &mut gain, &loud(40, &mut at));
    println!(
        "half load peak: {:.2} dBFS at -20, {:.2} dBFS raised, {} clipped",
        db(low.0),
        db(up.0),
        low.1 + up.1
    );
    assert_eq!(low.1 + up.1, 0);

    // A quarter: steady at the top.
    let mut ab = hot_pair(0.25, AmpGain::Plus6, false);
    let mut gain = StereoGainRamp::unity(FS);
    let mut at = 0;
    set(&mut ab, &mut gain, 0.0, 0.0, false);
    let steady = clips(&mut ab, &mut gain, &loud(80, &mut at));
    println!(
        "quarter load peak: {:.2} dBFS, {} clipped",
        db(steady.0),
        steady.1
    );
    assert_eq!(steady.1, 0);
    assert!(steady.0 > db_to_lin(-30.0), "{}", db(steady.0));
}

fn master_moves_systems(systems: impl IntoIterator<Item = &'static str>, blocks: usize) {
    use audivane_protocol::ipc::AbHeadroom;

    let level_drop = |p: &mut dyn FnMut(f64, bool) -> Vec<f64>| {
        let settled_peak = |peaks: Vec<f64>| {
            // Three 512-frame blocks are exactly 32 cycles of the 1 kHz
            // tone. Compare adjacent groups with the same phase coverage.
            let n = peaks.len();
            let recent = max(&peaks[n - 3..]);
            let prior = max(&peaks[n - 6..n - 3]);
            assert!(recent > db_to_lin(-65.0), "silent plateau");
            assert!((db(recent) - db(prior)).abs() < 0.1, "{prior} -> {recent}");
            recent
        };
        let top = settled_peak(p(0.0, false));
        let down = settled_peak(p(-20.0, true));
        db(top) - db(down)
    };
    for id in systems {
        let mut c = config(false);
        let mut h = harmonics_system(id).unwrap().to_config();
        h.enabled = true;
        c.harmonics = Some(h);
        let mut chain = Chain::try_new(spec(c.clone())).unwrap();
        assert!(chain.volume_in_harmonics(), "{id}");
        let mut gain = StereoGainRamp::unity(FS);
        let mut at = 0;
        let single = level_drop(&mut |knob, ramp| {
            set(&mut chain, &mut gain, knob, 0.0, ramp);
            play(&mut chain, &mut gain, &tone(-20.0, blocks, &mut at))
        });
        let level = AbLevel {
            headroom: AbHeadroom::Auto,
            ..AbLevel::fixed(0.0)
        };
        let mut ab = AbChain::new(spec(c), spec(config(false)), level).unwrap();
        ab.select(Side::A, 0);
        let mut gain = StereoGainRamp::unity(FS);
        let mut at = 0;
        let pair = level_drop(&mut |knob, ramp| {
            set(&mut ab, &mut gain, knob, 0.0, ramp);
            play(&mut ab, &mut gain, &tone(-20.0, blocks, &mut at))
        });
        assert!(single > 10.0 && pair > 10.0, "{id}: {single} {pair}");
    }
}

#[test]
fn stock_master_moves_the_amp_and_recording_path() {
    for system in audivane_protocol::harmonics_systems() {
        let mut h = system.to_config();
        h.enabled = true;
        assert!(h.volume_inside(), "{}", system.id);
        audivane_dsp_core::harmonics::validate_wiring(&h)
            .unwrap_or_else(|error| panic!("{}: {error}", system.id));
    }
    master_moves_systems(["set_amp", "tape_mastering"], 12);
}

#[cfg(feature = "qualification")]
#[test]
fn qualification_master_moves_every_stock_preset() {
    let systems = audivane_protocol::harmonics_systems();
    master_moves_systems(systems.iter().map(|s| s.id.as_str()), 40);
}
