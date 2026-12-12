//! A flux layer that follows the output stage
//! ([`audivane_protocol::flux_link`]): the engine, readouts and spectrum run
//! the derived layer.

use crate::harmonics::readouts::spectrum::spectrum;
use crate::harmonics::{Harmonics, HarmonicsAnalysisConfig, readout};
use audivane_protocol::ipc::{HarmonicsSpectrumTrace, HarmonicsSpectrumWord};
use audivane_protocol::{DitherKind, FluxLayer, FluxOutputLink, HarmonicsLayer, OutputStage};

const RATE: f64 = 48_000.0;

fn flux(link: Option<f64>) -> FluxLayer {
    FluxLayer {
        calibration_thd: false,
        calibration_level_db: 0.0,
        transformer: None,
        enabled: true,
        preset: None,
        corner_hz: 300.0,
        max_boost_db: 18.0,
        target_h3_db: -60.0,
        calibration_hz: 100.0,
        follow_output: link.map(|power_ratio| FluxOutputLink {
            enabled: true,
            power_ratio,
            headroom_db: 0.0,
        }),
    }
}

fn config(layer: FluxLayer, low_hz: f64) -> HarmonicsAnalysisConfig {
    HarmonicsAnalysisConfig {
        enabled: true,
        layers: vec![
            HarmonicsLayer::Flux(layer),
            audivane_protocol::harmonics_preset("triode")
                .unwrap()
                .to_layer(),
        ],
        dc_block: true,
        system: None,
        output_stage: Some(OutputStage {
            feedback: None,
            enabled: true,
            preset: None,
            source_ohm: 2.0,
            nominal_ohm: 8.0,
            low_hz: Some(low_hz),
            high: None,
            load: None,
        }),
        drive_follows_volume: None,
        volume_position: None,
    }
}

/// The layer with its derived fields and no link.
fn derived(low_hz: f64, ratio: f64) -> FluxLayer {
    let c = config(flux(Some(ratio)), low_hz);
    let HarmonicsLayer::Flux(f) = &c.resolve_flux_links().layers[0] else {
        unreachable!()
    };
    FluxLayer {
        follow_output: None,
        ..f.clone()
    }
}

/// 0.5 s of a 0 dBFS 30 Hz sine plus a quieter 400 Hz one, through the
/// whole stage.
fn output(cfg: &HarmonicsAnalysisConfig) -> Vec<f64> {
    let mut stage = Harmonics::try_analysis(cfg, RATE, 1).unwrap();
    let mut buf: Vec<f64> = (0..24_000)
        .map(|i| {
            let t = i as f64 / RATE;
            0.7 * (std::f64::consts::TAU * 30.0 * t).sin()
                + 0.3 * (std::f64::consts::TAU * 400.0 * t).sin()
        })
        .collect();
    for chunk in buf.chunks_mut(256) {
        stage.process_layers(&mut [chunk]);
        stage.process_output(&mut [chunk]);
    }
    buf
}

#[test]
fn a_linked_layer_runs_as_the_unlinked_layer_with_its_derived_fields() {
    let linked = config(flux(Some(2.5)), 12.0);
    let plain = config(derived(12.0, 2.5), 12.0);
    assert_eq!(output(&linked), output(&plain));

    // Moving the transformer's corner rebuilds the linked layer.
    {
        // Same layer, the transformer's corner moved: the flux layer follows
        // (an unlinked one would not).
        let a = output(&config(flux(Some(2.5)), 12.0));
        let b = output(&config(flux(Some(2.5)), 24.0));
        assert_ne!(a, b);
        let plain = derived(24.0, 2.5);
        assert_eq!(b, output(&config(plain, 24.0)));
        // Without a transformer the layer's own fields apply.
        let mut c = config(flux(Some(2.5)), 12.0);
        c.output_stage.as_mut().unwrap().low_hz = None;
        let mut own = c.clone();
        let HarmonicsLayer::Flux(f) = &mut own.layers[0] else {
            unreachable!()
        };
        f.follow_output = None;
        assert_eq!(output(&c), output(&own));
    }
}

#[test]
fn readouts_and_spectra_agree_with_the_engine() {
    let linked = config(flux(Some(6.0)), 5.0);
    let plain = config(derived(5.0, 6.0), 5.0);
    assert_eq!(
        readout(&linked, RATE, false).unwrap(),
        readout(&plain, RATE, false).unwrap()
    );
    assert_eq!(
        Harmonics::analysis_loudness_change_db(&linked).unwrap(),
        Harmonics::analysis_loudness_change_db(&plain).unwrap()
    );
    // The per-layer traces leave the output stage out; the linked layer
    // keeps its derived fields.
    let word = HarmonicsSpectrumWord {
        bits: 24,
        dither: DitherKind::Tpdf,
        source_bits: None,
        source_rate_hz: None,
    };
    let traces = [
        HarmonicsSpectrumTrace::Stage,
        HarmonicsSpectrumTrace::Layer { layer: 0 },
        HarmonicsSpectrumTrace::After { layer: 0 },
    ];
    assert_eq!(
        spectrum(&linked, RATE, 40.0, 0.0, &traces, word).unwrap(),
        spectrum(&plain, RATE, 40.0, 0.0, &traces, word).unwrap()
    );
}
