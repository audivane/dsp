use crate::common::harmonics_wiring as wiring;

use audivane_dsp_core::harmonics::{Harmonics, HarmonicsAnalysisConfig, LiveLayer};
use audivane_dsp_core::math::db::db_to_lin;
use audivane_protocol::{
    ChebyshevLayer, HarmonicsBias, HarmonicsBiasKind, HarmonicsLayer, HarmonicsSag,
    HarmonicsSupplyLink,
};

const RATE: f64 = 48_000.0;

fn layer(config: &mut HarmonicsAnalysisConfig, i: usize) -> &mut ChebyshevLayer {
    let HarmonicsLayer::Chebyshev(layer) = &mut config.layers[i] else {
        panic!("expected a Chebyshev layer")
    };
    layer
}

fn set_config(rc_ms: f64) -> HarmonicsAnalysisConfig {
    let mut config = wiring::fitted_system("set_amp_cancel");
    config.layers.truncate(2);
    layer(&mut config, 0).shared_supply = Some(HarmonicsSupplyLink {
        donor_layer: 1,
        rc_ms,
        plate_depth_db: None,
    });
    layer(&mut config, 1).sag = Some(HarmonicsSag::new(3.0, 5.0, 40.0));
    config
}

fn live(stage: &Harmonics, index: usize) -> LiveLayer {
    let mut buf = [LiveLayer::default(); 8];
    let n = stage.live_layers(&mut buf);
    *buf[..n].iter().find(|p| p.layer == index).unwrap()
}

#[test]
fn a_plate_step_is_causal_and_filtered_by_the_receiver_rc() {
    let mut config = set_config(80.0);
    config.output_stage = None;
    config.dc_block = false;
    let independent = HarmonicsAnalysisConfig::from_preset("pp_pentode_feedback")
        .unwrap()
        .layers
        .remove(0);
    config.layers.insert(0, independent);
    layer(&mut config, 1)
        .shared_supply
        .as_mut()
        .unwrap()
        .donor_layer = 2;
    for i in 0..3 {
        let l = layer(&mut config, i);
        l.levels_db.fill(None);
        l.drive_db = if i == 1 { -20.0 } else { 0.0 };
        l.tilt = None;
        l.bias = None;
        l.crossover = None;
    }
    let mut fixed = HarmonicsBias::new(-0.05, 6.0, 50.0);
    fixed.kind = Some(HarmonicsBiasKind::Fixed);
    layer(&mut config, 1).bias = Some(fixed);
    layer(&mut config, 0).sag = Some(HarmonicsSag::new(1.0, 15.0, 60.0));
    let mut flat = config.clone();
    layer(&mut flat, 1).shared_supply = None;
    let mut independent = Harmonics::try_analysis(&flat, RATE, 1).unwrap();
    let mut stage = Harmonics::try_analysis(&config, RATE, 1).unwrap();
    let alpha = -(-1.0 / (RATE * 0.080)).exp_m1();
    let full_drop = 1.0 - db_to_lin(-3.0);
    let mut expected = 0.0;
    for i in 0..(RATE as usize / 2) {
        let x = if i < 12_000 { 0.8 } else { 0.0 };
        stage.process_layers(&mut [&mut [x]]);
        independent.process_layers(&mut [&mut [x]]);
        let driver = live(&stage, 1);
        let power = live(&stage, 2);
        let driver_plate = db_to_lin(-driver.sag_db);
        assert!((1.0 - driver_plate - expected).abs() < 2e-13, "frame {i}");
        let fixed_bias = -0.05 * 0.46 * (driver_plate.recip() - 1.0) * driver_plate
            / ((1.0 - full_drop).recip() - 1.0);
        assert!((driver.bias - fixed_bias).abs() < 2e-13, "frame {i}");
        assert_eq!(live(&stage, 0), live(&independent, 0));
        if i == 0 {
            assert!(power.sag_db > 0.0 && driver.sag_db == 0.0);
        }
        if i == 2_399 {
            eprintln!(
                "50 ms into the step: donor {:.3} dB, receiver {:.3} dB",
                power.sag_db, driver.sag_db
            );
            assert!(driver.sag_db > 0.5 && driver.sag_db < power.sag_db * 0.6);
        }
        expected += alpha * (1.0 - db_to_lin(-power.sag_db) - expected);
    }
}
