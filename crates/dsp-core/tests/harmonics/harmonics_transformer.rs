//! The transformer form of the flux layer through the whole stage: the
//! drive follow's volume moves, an interstage core's own winding, and the
//! single-ended core's polarity against its tube.

use audivane_dsp_core::harmonics::{Harmonics, HarmonicsAnalysisConfig, VolumePosition};
use audivane_protocol::{DriveFollow, HarmonicsLayer, harmonics_preset};
use std::f64::consts::TAU;

const RATE: f64 = 48_000.0;

fn preset_stage(id: &str) -> HarmonicsAnalysisConfig {
    HarmonicsAnalysisConfig {
        enabled: true,
        layers: vec![harmonics_preset(id).unwrap().to_layer()],
        ..Default::default()
    }
}

fn charged_push_pull_core() -> HarmonicsAnalysisConfig {
    let mut pp = preset_stage("pp_output_transformer");
    pp.volume_position = Some(VolumePosition { first_following: 0 });
    let HarmonicsLayer::Flux(f) = &mut pp.layers[0] else {
        unreachable!("a push-pull transformer");
    };
    f.target_h3_db = -20.0;
    f.calibration_hz = 20.0;
    f.calibration_thd = false;
    pp
}

#[test]
fn a_volume_drop_never_amplifies_the_cores_stored_flux() {
    let mut core = charged_push_pull_core();
    core.dc_block = false;
    let plain = 10f64.powf(
        Harmonics::try_analysis(&core, RATE, 1)
            .unwrap()
            .peak_gain_db()
            / 20.0,
    );
    let (bound, held, dropped) = charged_tails(core);
    assert!(bound <= plain * 1.01);
    let peak = |x: &[f64]| x.iter().fold(0.0_f64, |m, x| m.max(x.abs()));
    let held_peak = peak(&held);
    assert!(
        held_peak > 1e-6,
        "the core must still hold flux at the drop"
    );
    let dropped_peak = peak(&dropped);
    assert!(
        dropped_peak <= 2.0 * held_peak + 1e-5,
        "volume drop lifted {held_peak} to {dropped_peak}"
    );
    assert!(peak(&dropped[4_800..]) < dropped_peak);
}

fn charged_tails(mut cfg: HarmonicsAnalysisConfig) -> (f64, Vec<f64>, Vec<f64>) {
    cfg.drive_follows_volume = Some(DriveFollow::new(-35.0));
    let mut charged = Harmonics::try_analysis(&cfg, RATE, 1).unwrap();
    let bound = 10f64.powf(charged.peak_gain_db() / 20.0);
    let mut prefix = (0..RATE as usize / 4)
        .map(|i| (TAU * (20.0 * i as f64 / RATE + 0.25)).cos())
        .collect::<Vec<_>>();
    charged.set_master_volume_db(0.0);
    charged.process_layers(&mut [&mut prefix]);
    assert!(prefix.iter().any(|x| x.abs() > 0.1));
    let [held, dropped] = [0.0, -95.0].map(|volume| {
        let mut h = charged.clone();
        h.set_master_volume_db(volume);
        let mut tail = vec![0.0; RATE as usize / 5];
        for block in tail.chunks_mut(256) {
            h.process_layers(&mut [block]);
        }
        assert!(
            tail.iter().all(|x| x.is_finite() && x.abs() <= bound),
            "tail at {volume} dB exceeds {bound}"
        );
        tail
    });
    (bound, held, dropped)
}
