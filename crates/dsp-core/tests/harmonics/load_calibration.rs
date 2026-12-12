//! The output calibration for the load in use as a live gain
//! ([`audivane_dsp_core::chain::Chain::set_load_calibration`]): the
//! playing chain ramps to a new value (no rebuild, no step; a rise over the
//! slow rise), lands exactly on it, takes only a value measured for what it
//! was built for, and a chain that has not played yet starts at it. An A/B
//! pair with an analytic offset stays matched while a calibration lands.

use audivane_dsp_core::chain::{AbChain, Chain, ChainSpec};
use audivane_dsp_core::level::ab_level::{AbLevel, AbOffset};
use audivane_dsp_core::level::gain::StereoGainRamp;
use audivane_dsp_core::level::loudness::Weighting;
use audivane_protocol::ipc::AbHeadroom;
use audivane_protocol::{ChainConfig, DitherKind, harmonics_system};

const FS: u32 = 48_000;
const KEY: u64 = 7;
const BLOCK: usize = 96;

fn config(system: &str) -> ChainConfig {
    let mut c = ChainConfig::neutral();
    c.output.dither = DitherKind::None;
    c.output.bits = 32;
    let mut h = harmonics_system(system).unwrap().to_config();
    h.enabled = true;
    c.harmonics = Some(h);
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

/// A quiet 1 kHz sine block (the amp plays linearly).
fn tone() -> Vec<f32> {
    (0..BLOCK)
        .flat_map(|i| [0.05 * (std::f32::consts::TAU * (i % 48) as f32 / 48.0).sin(); 2])
        .collect()
}

fn peak(tap: &[f32]) -> f64 {
    f64::from(tap.iter().fold(0.0_f32, |m, x| m.max(x.abs())))
}

#[test]
fn a_new_calibration_ramps_on_the_playing_chain() {
    use audivane_dsp_core::harmonics::volume::load_gain::{LOAD_GAIN_MAX_DB, LOAD_GAIN_RISE_S};

    const WARM: usize = 150;
    let mut chain = Chain::new(spec(config("set_amp")));
    let mut gain = StereoGainRamp::unity(FS);
    let (mut out, mut tap) = (vec![0i32; BLOCK * 2], vec![0f32; BLOCK * 2]);
    let x = tone();
    for _ in 0..WARM {
        chain.process_f32_with_gain_tapped(&x, &mut out, &mut gain, Some(&mut tap));
    }
    let before = peak(&tap);
    chain.set_load_calibration(KEY, 0.0);
    // A value measured for something else is not this chain's.
    assert!(!chain.land_load_calibration(KEY + 1, 12.0));
    assert!(chain.land_load_calibration(KEY, -3.0));
    let mut peaks = Vec::new();
    for _ in 0..200 {
        chain.process_f32_with_gain_tapped(&x, &mut out, &mut gain, Some(&mut tap));
        peaks.push(peak(&tap));
    }
    let after = *peaks.last().unwrap();
    let moved = 20.0 * (after / before).log10();
    assert!((moved + 3.0).abs() < 0.01, "moved {moved:.3} dB");
    // A ramp, not a step: the first block after the change is still near
    // the old level, and the level only falls.
    assert!(
        20.0 * (peaks[0] / before).log10() > -0.2,
        "the first block fell {:.2} dB",
        20.0 * (peaks[0] / before).log10()
    );
    for w in peaks.windows(2) {
        assert!(w[1] <= w[0] * 1.001, "rose during the ramp: {w:?}");
    }

    // A chain given the value before it plays starts at it.
    let mut fresh = Chain::new(spec(config("set_amp")));
    fresh.set_load_calibration(KEY, -3.0);
    let mut gain = StereoGainRamp::unity(FS);
    for _ in 0..WARM {
        fresh.process_f32_with_gain_tapped(&x, &mut out, &mut gain, Some(&mut tap));
    }
    let fresh_level = peak(&tap);
    assert!(
        (20.0 * (fresh_level / after).log10()).abs() < 0.01,
        "a fresh chain at {fresh_level} against {after}"
    );

    // Rise on the same warmed path after the fall. The starting point
    // is -3 dB, so a +26.49 dB correction rises by 29.49 dB.
    assert!(chain.land_load_calibration(KEY, 26.49));
    let before = after;
    let rise_db = 29.49;
    let rise_blocks = (LOAD_GAIN_RISE_S * f64::from(FS)) as usize / BLOCK;
    for b in 1..=rise_blocks + 3 {
        chain.process_f32_with_gain_tapped(&x, &mut out, &mut gain, Some(&mut tap));
        let up = 20.0 * (peak(&tap) / before).log10();
        let t = ((b * BLOCK) as f64 / (LOAD_GAIN_RISE_S * f64::from(FS))).min(1.0);
        let allowed = rise_db * (0.5 - 0.5 * (std::f64::consts::PI * t).cos());
        assert!(
            up <= allowed + 0.3,
            "block {b}: up {up:.2} dB, the slow rise allows {allowed:.2}"
        );
    }
    let up = 20.0 * (peak(&tap) / before).log10();
    assert!((up - rise_db).abs() < 0.3, "settled {up:.2} dB");
    chain.land_load_calibration(KEY, 90.0);
    assert_eq!(chain.load_calibration_db(), LOAD_GAIN_MAX_DB);
}

/// An analytic pair stays matched while a calibration lands (re-check 4,
/// P2: the match and the calibration ramped apart, A 10.35 dB louder 20 ms
/// in): A is a set amp, B the 600 ohm tube stage; A's +6 dB and B's
/// +26.49 dB corrections land while both sides play, and A against B (each
/// heard alone) stays within 0.1 dB through the ramp as the calibrated match rises.
#[test]
fn an_analytic_pair_stays_matched_while_a_calibration_lands() {
    use audivane_dsp_core::chain::Side;
    use audivane_dsp_core::harmonics::calibration::path_order;
    use audivane_protocol::{HarmonicsVolumePosition, LimiterMode, LoadRef};
    let analytic = AbLevel {
        offset: AbOffset::Analytic(Weighting::K),
        headroom: AbHeadroom::Auto,
    };
    let mut a = ChainConfig::neutral();
    a.limiter.mode = LimiterMode::Limit;
    a.output.dither = DitherKind::None;
    a.output.bits = 32;
    let mut b = a.clone();
    let mut ha = harmonics_system("set_amp").unwrap().to_config();
    ha.enabled = true;
    ha.volume_position = HarmonicsVolumePosition::AfterHarmonics;
    a.harmonics = Some(ha);
    let mut h = harmonics_system("tube_output_stage").unwrap().to_config();
    h.enabled = true;
    let jack = *path_order(&h).last().unwrap();
    h.devices[jack].inputs[0].impedance = LoadRef::Resistor { ohm: 600.0 };
    h.volume_position = HarmonicsVolumePosition::AfterHarmonics;
    b.harmonics = Some(h);
    let pair = || AbChain::new(spec(a.clone()), spec(b.clone()), analytic).unwrap();
    let (mut on_a, mut on_b) = (pair(), pair());
    on_b.select(Side::B, 0);
    let built = on_a.level_offset_db();
    for p in [&mut on_a, &mut on_b] {
        p.set_load_calibration([(KEY + 1, 0.0), (KEY, 0.0)]);
    }
    let x: Vec<f32> = (0..BLOCK)
        .flat_map(|i| [0.01 * (std::f32::consts::TAU * (i % 48) as f32 / 48.0).sin(); 2])
        .collect();
    let mut out = vec![0i32; BLOCK * 2];
    let (mut ta, mut tb) = (vec![0f32; BLOCK * 2], vec![0f32; BLOCK * 2]);
    let rms = |v: &[f32]| v.iter().map(|&v| f64::from(v).powi(2)).sum::<f64>().sqrt();
    let (mut ga, mut gb) = (StereoGainRamp::unity(FS), StereoGainRamp::unity(FS));
    use audivane_dsp_core::harmonics::volume::load_gain::LOAD_GAIN_RISE_S;
    const LAND: usize = 150;
    let rise_blocks = (LOAD_GAIN_RISE_S * f64::from(FS)) as usize / BLOCK;
    let mut before = 0.0;
    for block in 0..LAND + rise_blocks + 8 {
        if block == LAND {
            before = rms(&tb);
            for p in [&mut on_a, &mut on_b] {
                p.land_load_calibration(KEY + 1, 6.0);
                p.land_load_calibration(KEY, 26.49);
            }
        }
        on_a.process_f32_with_gain_tapped(&x, &mut out, &mut ga, Some(&mut ta));
        on_b.process_f32_with_gain_tapped(&x, &mut out, &mut gb, Some(&mut tb));
        if block >= LAND - 20 {
            let ratio = 20.0 * (rms(&ta) / rms(&tb)).log10();
            assert!(
                ratio.abs() < 0.1,
                "block {block}: A against B {ratio:+.2} dB"
            );
        }
    }
    let rose = 20.0 * (rms(&tb) / before).log10();
    assert!(
        (rose - 26.49).abs() < 0.1,
        "B rose {rose:.2} dB with its own calibration"
    );
    assert!((on_a.level_offset_db() - (built + 6.0 - 26.49)).abs() < 1e-9);
    // A fixed offset: B plays its own calibration.
    let mut fixed = AbChain::new(spec(a.clone()), spec(b.clone()), AbLevel::fixed(2.0)).unwrap();
    fixed.set_load_calibration([(0, 0.0), (KEY, 26.49)]);
    assert_eq!(fixed.load_calibration_db(), [0.0, 26.49]);
    assert_eq!(fixed.level_offset_db(), 2.0);
}

#[test]
fn accepting_a_measured_match_keeps_two_calibrated_sides_aligned() {
    use audivane_dsp_core::chain::Side;
    use audivane_dsp_core::harmonics::calibration::path_order;
    use audivane_protocol::{HarmonicsVolumePosition, LimiterMode, LoadRef};
    let mut a = config("set_amp");
    a.limiter.mode = LimiterMode::Limit;
    a.harmonics.as_mut().unwrap().volume_position = HarmonicsVolumePosition::AfterHarmonics;
    let mut b = config("tube_output_stage");
    b.limiter = a.limiter.clone();
    let h = b.harmonics.as_mut().unwrap();
    h.volume_position = HarmonicsVolumePosition::AfterHarmonics;
    let jack = *path_order(h).last().unwrap();
    h.devices[jack].inputs[0].impedance = LoadRef::Resistor { ohm: 600.0 };

    let calibration = [(KEY + 1, 0.0), (KEY, 26.49)];
    let mut single = Chain::new(spec(a.clone()));
    single.set_load_calibration(calibration[0].0, calibration[0].1);
    let mut pair = AbChain::new(
        spec(a),
        spec(b),
        AbLevel {
            offset: AbOffset::Analytic(Weighting::K),
            headroom: AbHeadroom::Fixed { db: 0.0 },
        },
    )
    .unwrap();
    pair.set_load_calibration(calibration);
    pair.set_measure_epoch(1);
    let mut gain = StereoGainRamp::unity(FS);
    let x = tone();
    let mut tap = vec![0f32; BLOCK * 2];
    let mut out = vec![0i32; BLOCK * 2];
    for _ in 0..400 {
        single.process_f32_with_gain_tapped(&x, &mut out, &mut gain, Some(&mut tap));
    }
    let alone = peak(&tap);
    let mut energies = [0.0; 2];
    for _ in 0..1_000 {
        pair.process_f32_with_gain_tapped(&x, &mut out, &mut gain, Some(&mut tap));
        while let Some(h) = pair.pop_measure_hop() {
            energies[0] += h.a;
            energies[1] += h.b;
        }
    }
    let ab_a = peak(&tap);
    let offset = 10.0 * (energies[0] / energies[1]).log10();
    let db = |v: f64| 20.0 * v.log10();
    eprintln!(
        "single A {:.2} dBFS, analytic A {:.2} dBFS, measured offset {:.2} dB",
        db(alone),
        db(ab_a),
        offset
    );
    pair.set_measure_epoch(0);
    pair.set_level_offset_db(offset);
    for _ in 0..400 {
        pair.process_f32_with_gain_tapped(&x, &mut out, &mut gain, Some(&mut tap));
    }
    let measured_a = peak(&tap);
    pair.select(Side::B, 0);
    for _ in 0..400 {
        pair.process_f32_with_gain_tapped(&x, &mut out, &mut gain, Some(&mut tap));
    }
    let measured_b = peak(&tap);
    eprintln!(
        "measured A {:.2} dBFS, measured B {:.2} dBFS",
        db(measured_a),
        db(measured_b)
    );
    assert!((db(alone) - db(ab_a)).abs() < 0.5);
    assert!((db(measured_a) - db(measured_b)).abs() < 0.5);
}

#[test]
fn delayed_physical_sides_keep_a_common_calibration_envelope() {
    use audivane_dsp_core::chain::Side;
    use audivane_dsp_core::harmonics::calibration::path_order;
    use audivane_protocol::{HarmonicsVolumePosition, LoadRef, PitchQuality};
    const CORRECTION: f64 = 26.49;
    let mut b = config("tube_output_stage");
    let h = b.harmonics.as_mut().unwrap();
    h.volume_position = HarmonicsVolumePosition::Digital;
    let jack = *path_order(h).last().unwrap();
    h.devices[jack].inputs[0].impedance = LoadRef::Resistor { ohm: 600.0 };
    let mut a = b.clone();
    a.pitch.enabled = true;
    a.pitch.cents = 100.0;
    a.pitch.quality = PitchQuality::Max;
    let make = || {
        let mut ab = AbChain::new(spec(a.clone()), spec(b.clone()), AbLevel::fixed(0.0)).unwrap();
        ab.set_harmonics_master_volume(-12.0);
        ab.set_load_calibration([(KEY, 0.0), (KEY, 0.0)]);
        ab
    };
    let mut pairs = [make(), make(), make(), make()];
    pairs[1].select(Side::B, 0);
    pairs[3].select(Side::B, 0);
    let mut gain = StereoGainRamp::unity(FS);
    let input = tone();
    let mut out = [0; BLOCK * 2];
    let mut tap = [0.0; BLOCK * 2];
    eprintln!("latency = {} frames", pairs[0].latency_out_frames());
    let mut render = |pair: &mut AbChain| {
        pair.process_f32_with_gain_tapped(&input, &mut out, &mut gain, Some(&mut tap));
        peak(&tap)
    };
    for _ in 0..400 {
        pairs.iter_mut().for_each(|p| {
            render(p);
        });
    }
    for pair in &mut pairs[..2] {
        assert!(pair.land_load_calibration(KEY, CORRECTION));
    }
    let mut max_diff = 0.0_f64;
    let mut mid = [0.0; 2];
    let mut last = [0.0; 2];
    for block in 0..500 {
        let [a, b, a_ref, b_ref] = pairs.each_mut().map(&mut render);
        let db = |ratio: f64| 20.0 * ratio.log10();
        last = [db(a / a_ref), db(b / b_ref)];
        max_diff = max_diff.max((last[0] - last[1]).abs());
        if block == 124 {
            mid = last;
        }
    }
    eprintln!(
        "common +{CORRECTION} dB calibration at 250 ms: A {:+.2} dB, B {:+.2} dB, max difference {max_diff:.2} dB, settled {last:?}",
        mid[0], mid[1]
    );
    assert!((last[0] - CORRECTION).abs() < 0.1 && (last[1] - CORRECTION).abs() < 0.1);
    assert!((mid[0] - CORRECTION / 2.0).abs() < 0.35);
    assert!(
        max_diff < 0.15,
        "switching sides during a common calibration rise changes the level"
    );
}
