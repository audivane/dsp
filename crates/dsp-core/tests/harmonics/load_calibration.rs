//! The output calibration for the load in use as a live gain
//! ([`audivane_dsp_core::chain::Chain::set_load_calibration`]): the
//! playing chain ramps to a new value (no rebuild, no step; a rise over the
//! slow rise), lands exactly on it, takes only a value measured for what it
//! was built for, and a chain that has not played yet starts at it. An A/B
//! pair with an analytic offset stays matched while a calibration lands.

use audivane_dsp_core::chain::{Chain, ChainSpec};
use audivane_dsp_core::level::gain::StereoGainRamp;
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
