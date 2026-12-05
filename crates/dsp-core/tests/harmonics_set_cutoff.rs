#[path = "common/harmonics_wiring.rs"]
mod wiring;

use audivane_dsp_core::{
    Complex64, Stage,
    harmonics::{Harmonics, HarmonicsAnalysisConfig},
};
use audivane_protocol::{DriveFollow, ImpedanceCurve, ImpedancePoint, LoadRef};
use std::f64::consts::TAU;

const RATE: f64 = 48_000.0;

fn tone(
    cfg: &HarmonicsAnalysisConfig,
    rate: f64,
    hz: f64,
    drive_db: f64,
    circuit: bool,
) -> (f64, [Complex64; 2]) {
    let follow = !circuit && (drive_db >= 0.0 || cfg.drive_follows_volume.is_some());
    let stage = bass_stage(cfg, rate, circuit, follow);
    settled_tone(&stage, rate, hz, drive_db, follow)
}

fn bass_stage(cfg: &HarmonicsAnalysisConfig, rate: f64, circuit: bool, follow: bool) -> Harmonics {
    if circuit {
        let id = cfg.system.as_deref().expect("system id");
        let load = cfg.output_stage.as_ref().unwrap().load_ref();
        Harmonics::try_new(&wiring::reference_graph(id, load, rate), rate, 1).unwrap()
    } else {
        let mut cfg = cfg.clone();
        if follow {
            cfg.drive_follows_volume = Some(DriveFollow::new(-20.0));
        }
        Harmonics::try_analysis(&cfg, rate, 1).unwrap()
    }
}

fn settled_tone(
    prepared: &Harmonics,
    rate: f64,
    hz: f64,
    drive_db: f64,
    follow: bool,
) -> (f64, [Complex64; 2]) {
    let amplitude = if follow {
        1.0
    } else {
        10_f64.powf(drive_db / 20.0)
    };
    // Clone the freshly built initial conditions. A feedback circuit's
    // reset is not an exact return to the post-construction state.
    let mut stage = prepared.clone();
    if follow {
        stage.set_master_volume_db(-20.0 + drive_db);
    }
    let settle = (0.55 * rate) as usize;
    // Integrate over the shortest run of whole periods that lasts at
    // least 200 ms.
    let whole = (rate as u64 / gcd(rate as u64, hz as u64)) as usize;
    let measure = whole * (rate as usize / 5).div_ceil(whole);
    let w = TAU * hz / rate;
    let mut samples: Vec<_> = (0..settle + measure)
        .map(|i| {
            let fade = (1.0 - (0.5 * TAU * (i as f64 / (0.025 * rate)).min(1.0)).cos()) * 0.5;
            amplitude * fade * (w * i as f64).cos()
        })
        .collect();
    for block in samples.chunks_mut(512) {
        stage.process(&mut [block]);
    }

    let harmonics: [Complex64; 3] = std::array::from_fn(|order| {
        let step = -((order + 1) as f64) * w;
        let sum: Complex64 = samples[settle..]
            .iter()
            .enumerate()
            .map(|(i, &sample)| Complex64::from_polar(sample, step * i as f64))
            .sum();
        sum * (2.0 / measure as f64)
    });
    let fundamental = harmonics[0].norm();
    let phase = harmonics[0].conj() / fundamental;
    let gain_db = 20.0 * (fundamental / amplitude).log10();
    (
        gain_db,
        [
            harmonics[1] * phase.powu(2) / fundamental,
            harmonics[2] * phase.powu(3) / fundamental,
        ],
    )
}

fn gcd(a: u64, b: u64) -> u64 {
    if b == 0 { a } else { gcd(b, a % b) }
}

fn resistor(ohm: f64) -> LoadRef {
    LoadRef::Curve(ImpedanceCurve {
        name: format!("{ohm} ohm resistor"),
        points: [10.0, 1000.0, 25_000.0]
            .map(|hz| ImpedancePoint {
                hz,
                ohm,
                deg: Some(0.0),
            })
            .to_vec(),
    })
}

#[test]
fn set_primary_cutoff_tracks_held_out_bass_tones() {
    // The four systems and loads run side by side.
    std::thread::scope(|scope| {
        for (id, resistive, max_error) in [
            ("set_amp", true, [0.17, 0.21, 0.34]),
            ("set_amp", false, [0.17, 0.28, 0.49]),
            ("set_amp_cancel", true, [0.22, 0.34, 0.38]),
            ("set_amp_cancel", false, [0.29, 0.34, 0.54]),
        ] {
            scope.spawn(move || held_out_tones(id, resistive, max_error));
        }
    });
}

fn held_out_tones(id: &str, resistive: bool, max_error: [f64; 3]) {
    let mut cfg = wiring::fitted_system(id);
    if resistive {
        cfg.output_stage.as_mut().unwrap().load = Some(resistor(8.0));
    }
    let mut squared_error = [0.0; 3];
    let reference = bass_stage(&cfg, RATE, true, false);
    let fitted = bass_stage(&cfg, RATE, false, true);
    for (hz, drive) in [(18.0, 3.0), (35.0, 3.0), (47.0, 5.0), (80.0, 5.0)] {
        let (reference_gain, reference) = settled_tone(&reference, RATE, hz, drive, false);
        let (layer_gain, layer) = settled_tone(&fitted, RATE, hz, drive, true);
        squared_error[0] += (layer_gain - reference_gain).powi(2);
        // Compare the signed complex ratios, with a low floor for
        // the residual near a harmonic cancellation.
        for (order, floor) in [0.0005, 0.0007].into_iter().enumerate() {
            let target = reference[order];
            squared_error[order + 1] +=
                (layer[order] - target).norm_sqr() / (target.norm() + floor).powi(2);
        }
    }
    let rms_error = squared_error.map(|e| (e / 4.0).sqrt());
    assert!(
        rms_error.iter().zip(max_error).all(|(&e, max)| e < max),
        "{id}, resistive={resistive}: RMS gain/H2/H3 error {rms_error:?} exceeds {max_error:?}"
    );
    if resistive && id == "set_amp_cancel" {
        let (_, [h2, _]) = tone(&cfg, RATE, 1000.0, 0.0, false);
        assert!(20.0 * h2.norm().log10() < -60.0, "1 kHz H2 null: {h2}");
    }
}

#[test]
fn set_quiet_bass_tracks_loaded_circuit() {
    assert_loaded_bass(
        "set_amp",
        44_100.0,
        LoadRef::Archetype {
            id: "ported_2way_8".into(),
        },
    );
}

#[cfg(feature = "qualification")]
#[test]
fn qualification_set_quiet_bass_tracks_loaded_circuit() {
    for (id, rate) in [("set_amp", 44_100.0), ("set_amp_cancel", 48_000.0)] {
        for load in [
            resistor(8.0),
            LoadRef::Archetype {
                id: "ported_2way_8".into(),
            },
        ] {
            assert_loaded_bass(id, rate, load);
        }
    }
}

fn assert_loaded_bass(id: &str, rate: f64, load: LoadRef) {
    let mut cfg = wiring::fitted_system(id);
    cfg.output_stage.as_mut().unwrap().load = Some(load.clone());
    let (_, [reference, _]) = tone(&cfg, rate, 20.0, -6.0, true);
    for follow in [false, true] {
        cfg.drive_follows_volume = follow.then(|| DriveFollow::new(-20.0));
        let (_, [actual, _]) = tone(&cfg, rate, 20.0, -6.0, false);
        let ratio = actual / reference;
        let error_db = 20.0 * ratio.norm().log10();
        let error_deg = ratio.arg().to_degrees();
        assert!(
            error_db.abs() < 1.0 && error_deg.abs() < 12.0,
            "{id}, {load:?}, follow={follow}: H2 error {error_db:.2} dB, {error_deg:.1} degrees"
        );
    }
}

#[test]
fn set_quiet_bass_tracks_an_unfitted_reactive_load() {
    assert_unfitted_bass(
        LoadRef::Archetype {
            id: "sealed_2way_8".into(),
        },
        0.19,
    );
}

#[cfg(feature = "qualification")]
#[test]
fn qualification_set_quiet_bass_tracks_unfitted_loads_and_tones() {
    for (load, max_rms) in [
        (resistor(4.0), 0.41),
        (resistor(16.0), 0.31),
        (
            LoadRef::Archetype {
                id: "sealed_2way_8".into(),
            },
            0.19,
        ),
    ] {
        assert_unfitted_bass(load, max_rms);
    }
}

fn assert_unfitted_bass(load: LoadRef, max_rms: f64) {
    let mut squared_error = 0.0;
    for id in ["set_amp", "set_amp_cancel"] {
        let mut cfg = wiring::fitted_system(id);
        cfg.output_stage.as_mut().unwrap().load = Some(load.clone());
        let circuit = bass_stage(&cfg, RATE, true, false);
        let fit = bass_stage(&cfg, RATE, false, false);
        for (hz, drive) in [(18.0, -9.0), (23.0, -18.0), (35.0, -4.5), (80.0, -9.0)] {
            let (_, [reference, _]) = settled_tone(&circuit, RATE, hz, drive, false);
            let (_, [actual, _]) = settled_tone(&fit, RATE, hz, drive, false);
            squared_error += (actual - reference).norm_sqr() / (reference.norm() + 0.0005).powi(2);
        }
    }
    let rms = (squared_error / 8.0).sqrt();
    assert!(
        rms < max_rms,
        "{load:?}: quiet bass complex H2 RMS {rms:.3}"
    );
}

#[test]
fn set_quiet_bass_is_retained_with_a_midband_tone() {
    let mut cfg = wiring::fitted_system("set_amp");
    cfg.output_stage.as_mut().unwrap().load = Some(resistor(8.0));
    let settle = (0.55 * RATE) as usize;
    let measure = RATE as usize;
    let render = |circuit| {
        let mut stage = if circuit {
            let graph = wiring::reference_graph("set_amp", resistor(8.0), RATE);
            Harmonics::try_new(&graph, RATE, 1).unwrap()
        } else {
            Harmonics::try_analysis(&cfg, RATE, 1).unwrap()
        };
        let mut samples: Vec<_> = (0..settle + measure)
            .map(|i| {
                let t = i as f64 / RATE;
                let fade = 0.5 * (1.0 - (0.5 * TAU * (t / 0.025).min(1.0)).cos());
                let bass = 10_f64.powf(-9.0 / 20.0) * (TAU * 20.0 * t).cos();
                let mid = 10_f64.powf(-12.0 / 20.0) * (TAU * 997.0 * t).cos();
                fade * (bass + mid)
            })
            .collect();
        for block in samples.chunks_mut(512) {
            stage.process(&mut [block]);
        }
        let project = |hz: f64| {
            samples[settle..]
                .iter()
                .enumerate()
                .map(|(i, &y)| Complex64::from_polar(y, -TAU * hz * i as f64 / RATE))
                .sum::<Complex64>()
        };
        let h1 = project(20.0);
        project(40.0) * (h1.conj() / h1.norm()).powu(2) / h1.norm()
    };
    let ratio = render(false) / render(true);
    let error_db = 20.0 * ratio.norm().log10();
    let error_deg = ratio.arg().to_degrees();
    assert!(
        error_db.abs() < 2.0 && error_deg.abs() < 12.0,
        "mixed-tone bass H2 error {error_db:.2} dB, {error_deg:.1} degrees"
    );
}

#[test]
fn set_quiet_bass_respects_peak_certificate_during_drive_changes() {
    assert_quiet_bass_certificate(&[44_100.0, 192_000.0]);
}

#[cfg(feature = "qualification")]
#[test]
fn qualification_set_quiet_bass_peak_certificate_all_rates() {
    assert_quiet_bass_certificate(&[44_100.0, 48_000.0, 176_400.0, 192_000.0]);
}

fn assert_quiet_bass_certificate(rates: &[f64]) {
    let mut cfg = wiring::fitted_system("set_amp_cancel");
    cfg.drive_follows_volume = Some(DriveFollow::new(-20.0));
    for &rate in rates {
        let mut stage = Harmonics::try_analysis(&cfg, rate, 1).unwrap();
        let mut frame = 0;
        for (volume, signal) in [(-10.0, 1.0), (-30.0, 0.5), (-25.0, 0.5), (-15.0, 1.0)] {
            let before = stage.peak_gain_db();
            stage.set_master_volume_db(volume);
            let bound = 10_f64.powf(before.max(stage.peak_gain_db()) / 20.0);
            for block_index in 0..(rate as usize / 1024) {
                let mut block = [0.0; 256];
                for sample in &mut block {
                    let phase = TAU * 20.0 * f64::from(frame) / rate;
                    *sample = signal
                        * if block_index % 3 == 0 {
                            phase.cos().signum()
                        } else {
                            phase.cos()
                        };
                    frame += 1;
                }
                stage.process(&mut [&mut block]);
                assert!(
                    block
                        .iter()
                        .all(|s| s.is_finite() && s.abs() <= bound + 1e-9),
                    "peak exceeds certificate {bound} at {rate} Hz, volume {volume} dB"
                );
            }
        }
    }
}
