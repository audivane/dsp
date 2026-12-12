//! Separable readout tones and their cache ([`crate::harmonics::readouts::sim`]).

use super::super::*;
use crate::harmonics::fitted_system;
use crate::harmonics::readouts::sim::ReadoutCache;
use audivane_protocol::{HarmonicsBias, HarmonicsSag, HarmonicsSupplyLink};

fn layer(id: &str) -> HarmonicsLayer {
    HarmonicsAnalysisConfig::from_preset(id).unwrap().layers[0].clone()
}

fn stage_of(layers: Vec<HarmonicsLayer>) -> HarmonicsAnalysisConfig {
    HarmonicsAnalysisConfig {
        enabled: true,
        layers,
        ..Default::default()
    }
}

/// Preset `id`'s curve with sag and bias (tilt kept or dropped).
fn sag_bias(id: &str, tilted: bool, sag_db: f64, bias: f64) -> HarmonicsLayer {
    let mut l = layer(id);
    if let HarmonicsLayer::Chebyshev(c) = &mut l {
        if !tilted {
            c.tilt = None;
        }
        c.sag = Some(HarmonicsSag::new(sag_db, 20.0, 200.0));
        c.bias = (bias > 0.0).then_some(HarmonicsBias::new(bias, 300.0, 2_000.0));
    }
    l
}

#[test]
fn a_cached_core_builds_the_stage_bit_for_bit() {
    let cfg = stage_of(vec![
        layer("tape_vintage"),
        sag_bias("pp_pentode_feedback", true, 3.0, 0.1),
    ]);
    let run = |st: &mut Harmonics| {
        let mut l: Vec<f64> = (0..20_000)
            .map(|i| 0.9 * (i as f64 * 0.013).sin())
            .collect();
        let mut r: Vec<f64> = (0..20_000)
            .map(|i| 0.7 * (i as f64 * 0.021).cos())
            .collect();
        st.process(&mut [&mut l, &mut r]);
        (l, r)
    };
    let mut fresh = Harmonics::try_analysis(&cfg, 192_000.0, 2).unwrap();
    assert!(crate::harmonics::readouts::sim::cached_cores() > 0);
    let mut cached = Harmonics::try_analysis(&cfg, 192_000.0, 2).unwrap();
    assert_eq!(
        fresh.peak_gain_db().to_bits(),
        cached.peak_gain_db().to_bits()
    );
    assert_eq!(run(&mut fresh), run(&mut cached));
}

#[test]
fn changing_the_supply_donor_invalidates_the_whole_stage_cache() {
    let mut receiver = layer("se_triode_high_mu");
    let HarmonicsLayer::Chebyshev(c) = &mut receiver else {
        unreachable!();
    };
    c.drive_db = -1.0;
    c.levels_db = [Some(-20.0), None, None, None, None, None, None, None];
    c.shared_supply = Some(HarmonicsSupplyLink {
        donor_layer: 2,
        rc_ms: 25.0,
        plate_depth_db: None,
    });

    let low = sag_bias("se_triode_low_mu", false, 1.0, 0.0);
    let high = sag_bias("se_triode_low_mu", false, 5.0, 0.0);
    let mut bypassed = low.clone();
    let HarmonicsLayer::Chebyshev(c) = &mut bypassed else {
        unreachable!();
    };
    c.enabled = false;
    let original = stage_of(vec![
        receiver.clone(),
        low.clone(),
        high.clone(),
        bypassed.clone(),
    ]);
    // Same active layers in the same order, but absolute index 2 now
    // refers to the 1 dB donor instead of the 5 dB donor.
    let changed = stage_of(vec![receiver, bypassed, low, high]);
    assert_supply_cache_refresh(&original, &changed);

    // Disabling a zero-sag donor invalidates the whole stage cache too.
    {
        let mut original = fitted_system("set_amp_cancel");
        original.layers.truncate(2);
        original.output_stage = None;
        let HarmonicsLayer::Chebyshev(receiver) = &mut original.layers[0] else {
            unreachable!();
        };
        receiver.amount = 1.0;
        receiver.drive_db = -1.0;
        receiver.levels_db[0] = Some(-20.0);
        receiver.sag = Some(HarmonicsSag::new(5.0, 5.0, 90.0));
        receiver.bias = Some(HarmonicsBias::new(0.05, 5.0, 90.0));
        let HarmonicsLayer::Chebyshev(donor) = &mut original.layers[1] else {
            unreachable!();
        };
        donor.sag = None;
        let mut disabled = donor.clone();
        disabled.enabled = false;
        original.layers.push(HarmonicsLayer::Chebyshev(disabled));

        // Swapping the otherwise identical donors leaves the active layers
        // unchanged. The receiver now uses its own sag instead of steady B+.
        let mut changed = original.clone();
        changed.layers.swap(1, 2);
        assert_supply_cache_refresh(&original, &changed);
    }
}

fn assert_supply_cache_refresh(
    original: &HarmonicsAnalysisConfig,
    changed: &HarmonicsAnalysisConfig,
) {
    let rate = 48_000.0;
    let read = |cfg: &HarmonicsAnalysisConfig, cache: &ReadoutCache| {
        let stage = Harmonics::try_analysis(cfg, rate, 1).unwrap();
        let tones = Tones {
            output_rate: rate,
            plan: ReadoutPlan {
                level_step: 1,
                freq_step: 1,
                settle_s: 0.5,
                measure_s: 0.125,
            },
            cache,
            output: None,
        };
        let source = ToneSource::whole(&stage, cfg, rate);
        let h2 = tones.points(&source, &[(1_000.0, 0.0)])[0].harmonics_db[0];
        let level = StageSim::new(&stage).loudness_change_db(cfg, cache, 1);
        (h2, level)
    };
    let cache = ReadoutCache::new();
    let original = read(original, &cache);
    let warm = read(changed, &cache);
    let cold = read(changed, &ReadoutCache::new());
    assert!(
        (original.0 - cold.0).abs() > 1.0,
        "{original:?} vs {cold:?}"
    );
    assert!(
        (original.1 - cold.1).abs() > 1e-3,
        "{original:?} vs {cold:?}"
    );
    assert_eq!(warm, cold);
}

#[test]
fn a_settling_tail_does_not_become_a_high_order_fold() {
    let make = || {
        let HarmonicsLayer::Chebyshev(mut c) = layer("se_triode_low_mu") else {
            unreachable!();
        };
        c.levels_db = [Some(-20.0), None, None, None, None, None, None, None];
        c.sag = None;
        c.bias = None;
        c.tilt = None;
        c.clip = None;
        c.load_law = None;
        HarmonicsLayer::Chebyshev(c)
    };
    let mut config = stage_of(vec![make(), make()]);
    config.dc_block = true;
    let rate = 44_100.0;
    let stage = Harmonics::try_analysis(&config, rate, 1).unwrap();
    let cache = ReadoutCache::new();
    let tones = Tones {
        output_rate: rate,
        plan: ReadoutPlan {
            level_step: 1,
            freq_step: 1,
            settle_s: 0.5,
            measure_s: 0.25,
        },
        cache: &cache,
        output: None,
    };
    let source = ToneSource::whole(&stage, &config, rate);
    let pts = tones.points(&source, &[(40.0, -18.0)]);
    assert!(pts[0].aliased.is_empty(), "{:?}", pts[0].aliased);
}
