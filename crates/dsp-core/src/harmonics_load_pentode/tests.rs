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

fn line(rate: usize, samples: &[f64], hz: f64) -> Complex64 {
    let step = Complex64::from_polar(1.0, -TAU * hz / rate as f64);
    let mut phase = Complex64::new(1.0, 0.0);
    let mut sum = Complex64::default();
    for &x in samples {
        sum += x * phase;
        phase *= step;
    }
    sum * (2.0 / samples.len() as f64)
}

fn signed_h3(rate: usize, samples: &[f64], hz: f64) -> (f64, Complex64) {
    let samples = &samples[samples.len() - rate / 25..];
    let h1 = line(rate, samples, hz);
    let h3 = line(rate, samples, 3.0 * hz);
    (
        h1.norm(),
        h3 * Complex64::from_polar(h1.norm().recip(), -3.0 * h1.arg()),
    )
}

// Connected circuit references for a 1 kHz, 0 dBFS tone.
const PENTODE_TARGETS: [(bool, bool, f64, f64); 4] = [
    (false, false, -48.52, 20.4),
    (false, true, -44.25, 22.4),
    (true, false, -43.88, -95.0),
    (true, true, -41.66, -85.9),
];

#[test]
fn stock_pentodes_follow_the_signed_circuit_h3() {
    assert_signed_circuit_h3(44_100, PENTODE_TARGETS[0]);
    assert_signed_circuit_h3(48_000, PENTODE_TARGETS[3]);
}

#[cfg(feature = "qualification")]
#[test]
fn qualification_stock_pentodes_follow_the_signed_circuit_h3() {
    for rate in [44_100, 48_000] {
        for target in PENTODE_TARGETS {
            assert_signed_circuit_h3(rate, target);
        }
    }
}

fn assert_signed_circuit_h3(
    rate: usize,
    (speaker, tube, magnitude, phase): (bool, bool, f64, f64),
) {
    let cfg = config(speaker, tube);
    let mut fitted = Harmonics::try_analysis(&cfg, rate as f64, 1).unwrap();
    let mut stock_cfg = cfg.clone();
    let HarmonicsLayer::Chebyshev(layer) = &mut stock_cfg.layers[0] else {
        unreachable!();
    };
    layer.preset = None;
    let mut stock = Harmonics::try_analysis(&stock_cfg, rate as f64, 1).unwrap();
    assert_eq!(fitted.latency_frames(), stock.latency_frames());
    let input = tone(rate, 1000.0, 1.0, rate / 2);
    let corrected = render(&mut fitted, input.clone(), 256);
    let baseline = render(&mut stock, input, 256);
    let (gain, h3) = signed_h3(rate, &corrected, 1000.0);
    let (stock_gain, stock_h3) = signed_h3(rate, &baseline, 1000.0);
    let reference: Complex64 =
        Complex64::from_polar(10_f64.powf(magnitude / 20.0), phase * PI / 180.0);
    assert!(
        (h3 - reference).norm() < 0.25 * (stock_h3 - reference).norm(),
        "{rate} speaker {speaker} tube {tube}: {h3:?} vs {reference:?}, stock {stock_h3:?}"
    );
    assert!((gain / stock_gain - 1.0).abs() < 0.001);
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

#[test]
fn pentode_fit_preserves_drive_follow_at_native_rates() {
    assert_pentode_rate_identity(44_100, &[1]);
    assert_pentode_rate_identity(48_000, &[1]);
}

#[test]
fn pentode_fit_preserves_playback_at_705600_hz() {
    assert_pentode_rate_identity(44_100, &[16]);
}

#[test]
fn pentode_fit_preserves_playback_at_768000_hz() {
    assert_pentode_rate_identity(48_000, &[16]);
}

#[cfg(feature = "qualification")]
#[test]
fn qualification_pentode_fit_preserves_drive_follow_at_all_dac_rates() {
    for native in [44_100, 48_000] {
        assert_pentode_rate_identity(native, &[1, 2, 4, 8, 16]);
    }
}

fn assert_pentode_rate_identity(native: usize, ratios: &[usize]) {
    use audivane_protocol::DriveFollow;
    for &ratio in ratios {
        let rate = native * ratio;
        let follow = ratio == 1;
        let mut cfg = config(true, false);
        cfg.drive_follows_volume = follow.then(|| DriveFollow::new(-4.0));
        let mut stage = Harmonics::try_analysis(&cfg, rate as f64, 1).unwrap();
        let HarmonicsLayer::Chebyshev(layer) = &mut cfg.layers[0] else {
            unreachable!();
        };
        layer.preset = None;
        let mut stock = Harmonics::try_analysis(&cfg, rate as f64, 1).unwrap();
        assert_eq!(stage.latency_frames(), stock.latency_frames());
        assert_eq!(stage.peak_gain_db(), stock.peak_gain_db());
        if follow {
            stage.set_master_volume_db(-6.0);
            stock.set_master_volume_db(-6.0);
        }
        let input = tone(rate, 1000.0, 0.8, rate / 25);
        assert_eq!(
            render(&mut stage, input.clone(), 256),
            render(&mut stock, input, 256),
            "{rate} Hz with Drive Follow {follow}"
        );
    }
}
