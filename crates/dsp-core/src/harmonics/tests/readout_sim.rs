//! Separable readout tones and their cache ([`crate::harmonics::readouts::sim`]).

use super::super::*;
use audivane_protocol::{HarmonicsBias, HarmonicsSag};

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
