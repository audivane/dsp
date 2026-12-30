use super::*;
use crate::Stage;
use crate::harmonics::{Harmonics, HarmonicsAnalysisConfig, fitted_system};
use audivane_protocol::{ImpedanceCurve, ImpedancePoint};
use std::f64::consts::TAU;

fn config(speaker: bool, tube: bool) -> HarmonicsAnalysisConfig {
    let mut cfg = fitted_system(if tube {
        "pp_amp_tube_rectifier"
    } else {
        "pp_amp"
    });
    if !speaker {
        cfg.output_stage.as_mut().unwrap().load = Some(LoadRef::Curve(ImpedanceCurve {
            name: "8 ohm".into(),
            points: [20.0, 1000.0, 20_000.0]
                .map(|hz| ImpedancePoint {
                    hz,
                    ohm: 8.0,
                    deg: Some(0.0),
                })
                .to_vec(),
        }));
    }
    cfg
}

fn render(stage: &mut Harmonics, mut input: Vec<f64>, partition: usize) -> Vec<f64> {
    for block in input.chunks_mut(partition) {
        stage.process(&mut [block]);
    }
    input
}

fn tone(rate: usize, hz: f64, amp: f64, len: usize) -> Vec<f64> {
    (0..len)
        .map(|i| amp * (TAU * hz * i as f64 / rate as f64).cos())
        .collect()
}

#[test]
fn pentode_delta_is_bounded_and_playback_partitions_match() {
    for rate in [44_100, 48_000] {
        let cfg = config(true, true);
        let mut stage = Harmonics::try_analysis(&cfg, rate as f64, 1).unwrap();
        let mut input = tone(rate, 1700.0, 1.0, rate / 2);
        let mut seed = 1_u64;
        for (i, x) in input.iter_mut().enumerate() {
            if (rate / 8..rate / 4).contains(&i) {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                *x = 8.0 * (seed as i64 as f64) / i64::MAX as f64;
            } else if (rate / 4..rate / 3).contains(&i) {
                *x = 0.0;
            }
        }
        let baseline = render(&mut stage, input.clone(), 256);
        assert!(baseline.iter().all(|x| x.is_finite()));
        stage.reset();
        assert_eq!(baseline, render(&mut stage, input.clone(), 47));

        for speaker in [false, true] {
            let fit = PentodeFit::new(rate, speaker).unwrap();
            let mut state = PentodeState::new(&fit, stage.latency_frames());
            let bound = fit.bound();
            for (i, &x) in input.iter().enumerate() {
                let drop = if i < rate / 10 {
                    0.0
                } else if i < rate / 5 {
                    2.0
                } else {
                    0.4
                };
                let y = state.step(&fit, x, 10_f64.powf(-drop / 20.0));
                assert!(y.is_finite() && y.abs() <= bound);
            }
        }
    }
}
