//! The harmonics stage's runtime circuit (`set_amp`'s single-ended triode
//! amp) against the circuit study's oracle numbers
//! (a 384 kHz solver of the same circuit)
//! and against the layer model where the two should agree.
//!
//! ```text
//! cargo nextest run -p audivane-dsp-core --release --test harmonics --no-capture \
//!     -E 'test(/^harmonics_circuit::/)'
//! ```
//!
//! prints the comparison tables.

use crate::common::harmonics_measure::{Tone, db, mag, par, tone};
use crate::common::harmonics_wiring as wiring;

use audivane_dsp_core::Stage;
use audivane_dsp_core::harmonics::circuit::{BUDGET, RESERVE_S};
use audivane_dsp_core::harmonics::{Harmonics, HarmonicsAnalysisConfig};
use audivane_protocol::circuit::{CircuitBias, SE_TRIODE_REFERENCE, SeTriodeCircuit, SupplyKind};
use audivane_protocol::{
    CircuitModel, HarmonicsConfig, HarmonicsDeviceKind, HarmonicsModelKind, ImpedanceCurve,
    ImpedancePoint, LoadRef, PpPentodeRectifier, harmonics_system,
};
use std::f64::consts::TAU;

const RATE: f64 = 192_000.0;

fn resistive_load() -> LoadRef {
    LoadRef::Curve(ImpedanceCurve {
        name: "8 ohm".into(),
        points: [10.0, 1000.0, 100_000.0]
            .into_iter()
            .map(|hz| ImpedancePoint {
                hz,
                ohm: 8.0,
                deg: Some(0.0),
            })
            .collect(),
    })
}

fn config(resistive: bool, model: SeTriodeCircuit, active: bool) -> HarmonicsConfig {
    let mut cfg = harmonics_system("set_amp").expect("set_amp").to_config();
    cfg.enabled = active;
    power_device(&mut cfg).circuit.as_mut().unwrap().model = CircuitModel::SeTriode(model);
    if resistive {
        power_load(&mut cfg).impedance = resistive_load();
    }
    if active {
        wiring::calibrate_native(cfg, RATE)
    } else {
        cfg
    }
}

fn fitted_set(resistive: bool) -> HarmonicsAnalysisConfig {
    let mut cfg = wiring::fitted_system("set_amp");
    if resistive {
        cfg.output_stage.as_mut().unwrap().load = Some(resistive_load());
    }
    cfg
}

fn run(stage: &mut Harmonics, x: &[f64]) -> Vec<f64> {
    let mut y = x.to_vec();
    for c in y.chunks_mut(512) {
        stage.process(&mut [c]);
    }
    y
}

fn measure(cfg: &HarmonicsConfig, rate: f64, f: f64, dbfs: f64) -> Tone {
    crate::common::harmonics_measure::measure(cfg, rate, f, dbfs, 0.6, run)
}

fn measure_analysis(cfg: &HarmonicsAnalysisConfig, rate: f64, f: f64, dbfs: f64) -> Tone {
    let mut st = Harmonics::try_analysis(cfg, rate, 1).expect("stage");
    measure_stage(&mut st, rate, f, dbfs)
}

fn measure_stage(st: &mut Harmonics, rate: f64, f: f64, dbfs: f64) -> Tone {
    crate::common::harmonics_measure::measure_stage(st, rate, f, dbfs, 0.6, run)
}

#[test]
fn steady_harmonics_match_the_study_and_the_layers() {
    // The study's oracle (1 kHz, 8 ohm): circuit H2/H3 at -12 and 0 dBFS.
    let oracle = [(-12.0, -58.0, -75.9), (0.0, -44.9, -51.5)];
    let circ = config(true, SE_TRIODE_REFERENCE, true);
    let rows = par(oracle.len(), |i| measure(&circ, RATE, 1000.0, oracle[i].0));
    for (t, &(l, h2, h3)) in rows.iter().zip(&oracle) {
        println!(
            "1 kHz 8 ohm {l:+} dBFS: circuit H2 {:.1} H3 {:.1} (study {h2} {h3}) gain {:+.2}",
            t.dbc(2),
            t.dbc(3),
            t.gain()
        );
        assert!((t.dbc(2) - h2).abs() < 0.5, "H2 {} vs {h2}", t.dbc(2));
        assert!((t.dbc(3) - h3).abs() < 1.0, "H3 {} vs {h3}", t.dbc(3));
    }
    let freqs = [20.0, 40.0, 100.0, 300.0, 1000.0, 3000.0, 10_000.0];
    for resistive in [true, false] {
        let c = config(resistive, SE_TRIODE_REFERENCE, true);
        let l = fitted_set(resistive);
        for level in [0.0, -12.0] {
            let rows = par(freqs.len() * 2, |j| {
                if j % 2 == 0 {
                    measure(&c, RATE, freqs[j / 2], level)
                } else {
                    measure_analysis(&l, RATE, freqs[j / 2], level)
                }
            });
            println!(
                "\n{} at {level} dBFS: circuit | layer (H2, H3, THD dB)",
                if resistive { "8 ohm" } else { "speaker" }
            );
            for (i, f) in freqs.iter().enumerate() {
                let (a, b) = (&rows[2 * i], &rows[2 * i + 1]);
                println!(
                    "  {f:>6.0} Hz  H2 {:6.1} | {:6.1}   H3 {:6.1} | {:6.1}   THD {:6.1} | {:6.1}   gain {:+.2} | {:+.2}",
                    a.dbc(2),
                    b.dbc(2),
                    a.dbc(3),
                    b.dbc(3),
                    a.thd(),
                    b.thd(),
                    a.gain(),
                    b.gain()
                );
                if resistive && (100.0..=10_000.0).contains(f) {
                    assert!(
                        (a.dbc(2) - b.dbc(2)).abs() < 1.5,
                        "{f} Hz {level} dBFS H2 {} vs {}",
                        a.dbc(2),
                        b.dbc(2)
                    );
                    assert!(
                        (a.thd() - b.thd()).abs() < 1.5,
                        "{f} Hz {level} dBFS THD {} vs {}",
                        a.thd(),
                        b.thd()
                    );
                    assert!((a.gain() - b.gain()).abs() < 0.3, "{f} Hz gain");
                }
            }
        }
    }
}

fn power_device(config: &mut HarmonicsConfig) -> &mut audivane_protocol::HarmonicsAmplifier {
    let device = config.devices.iter_mut().find(|d| d.id == "power").unwrap();
    let HarmonicsDeviceKind::Amplifier(amp) = &mut device.kind else {
        panic!("expected a power amp");
    };
    amp
}

fn power_load(config: &mut HarmonicsConfig) -> &mut audivane_protocol::HarmonicsInputJack {
    let device = config.devices.iter_mut().find(|d| d.id == "load").unwrap();
    &mut device.inputs[0]
}

fn pp_pentode_circuit_graph(id: &str) -> HarmonicsConfig {
    let mut config = wiring::without_input_gains(harmonics_system(id).unwrap().to_config());
    power_device(&mut config).active_model = HarmonicsModelKind::Circuit;
    // The study's drive and output reference: a 1.5 V source at full
    // scale, 16 V at the load at full scale (a system's are set so its amp
    // clips at the knob's top and peaks just under full scale, which
    // differs per system).
    for dev in &mut config.devices {
        if matches!(dev.kind, HarmonicsDeviceKind::Source) {
            dev.outputs[0].nominal_peak_v = 1.5;
        }
    }
    power_load(&mut config).nominal_peak_v = 16.0;
    config
}

#[test]
fn pp_pentode_stays_bounded_and_recovers_after_overload() {
    let rate = 48_000.0;
    let (calm, from) = tone(rate, 1_000.0, 0.1, 0.5);
    let omega = TAU * 10_000.0 / rate;
    let overload: Vec<_> = (0..(rate * 0.25) as usize)
        .map(|i| 4.0 * (i as f64 * omega).sin())
        .collect();
    for (rectifier, id) in [
        (PpPentodeRectifier::Silicon, "pp_amp"),
        (PpPentodeRectifier::Tube, "pp_amp_tube_rectifier"),
    ] {
        let cfg = pp_pentode_circuit_graph(id);
        let mut stage = Harmonics::try_new(&cfg, rate, 1).unwrap();
        let mut fresh = stage.clone();
        let y = run(&mut stage, &overload);
        let bound = 10f64.powf(stage.peak_gain_db() / 20.0);
        assert!(
            y.iter().all(|y| y.is_finite() && y.abs() <= bound),
            "{rectifier:?}: output exceeded {bound}"
        );
        let circuit = stage.last_circuit().unwrap();
        let stats = circuit.solve_stats();
        let refill = BUDGET * (0.25 + RESERVE_S) * circuit.circuit_rate();
        assert!(stats.iters as f64 <= refill, "{rectifier:?}: {stats:?}");
        assert_eq!(stats.supers, 0, "{rectifier:?}: {stats:?}");

        let recovered = run(&mut stage, &calm);
        let reference = run(&mut fresh, &calm);
        let gain = db(mag(&recovered, from, rate, 1_000.0) / mag(&reference, from, rate, 1_000.0));
        let after = stage.last_circuit().unwrap().solve_stats();
        assert_eq!(after.failed, stats.failed, "{rectifier:?}: {after:?}");
        assert_eq!(after.resets, stats.resets, "{rectifier:?}: {after:?}");
        assert!(gain.abs() < 0.2, "{rectifier:?}: {gain:.3} dB");
    }
}

#[test]
fn blocking_recovers_with_the_coupling_time_constant() {
    let c = config(true, SE_TRIODE_REFERENCE, true);
    let mut st = Harmonics::try_new(&c, RATE, 1).unwrap();
    let (pre, on, post) = (0.3, 0.3, 0.6);
    let n = ((pre + on + post) * RATE) as usize;
    let w = TAU * 1000.0 / RATE;
    let hi = 10f64.powf(12.0 / 20.0);
    let x: Vec<f64> = (0..n)
        .map(|s| {
            let t = s as f64 / RATE;
            let a = if (pre..pre + on).contains(&t) {
                hi
            } else {
                0.1
            };
            a * (w * s as f64).cos()
        })
        .collect();
    let y = run(&mut st, &x);
    let frame = (0.01 * RATE) as usize;
    let env = |i: usize| mag(&y[i * frame..(i + 1) * frame], 0, RATE, 1000.0);
    let rest = env(25);
    let oracle = [
        (1usize, -18.6),
        (3, -8.1),
        (6, -2.5),
        (10, -0.86),
        (20, -0.14),
    ];
    for &(ms10, want) in &oracle {
        let g = db(env(60 + ms10) / rest);
        println!("{} ms after: {g:+.2} dB (study {want:+.2})", ms10 * 10);
        let tol = if want < -5.0 { 3.0 } else { 1.0 };
        assert!((g - want).abs() < tol, "{} ms: {g} vs {want}", ms10 * 10);
    }
}

#[test]
fn hostile_input_stays_finite_bounded_and_recovers() {
    for model in [
        SE_TRIODE_REFERENCE,
        SeTriodeCircuit {
            bias: CircuitBias::Cathode,
            supply: audivane_protocol::circuit::CircuitSupply {
                kind: SupplyKind::TubeRectifier,
                mains_hz: Some(50.0),
                ..SE_TRIODE_REFERENCE.supply
            },
            ..SE_TRIODE_REFERENCE
        },
    ] {
        let c = config(false, model, true);
        let mut st = Harmonics::try_new(&c, 96_000.0, 2).unwrap();
        let bound = 10f64.powf(st.peak_gain_db() / 20.0);
        let n = 96_000;
        let mut l: Vec<f64> = (0..n)
            .map(|i| match i / 8000 {
                0 => 100.0 * if (i / 200) % 2 == 0 { 1.0 } else { -1.0 },
                1 => f64::NAN,
                2 => 1e300,
                3 => f64::INFINITY,
                4 => 100.0,
                _ => 0.0,
            })
            .collect();
        let mut r = l.clone();
        r.reverse();
        st.process(&mut [l.as_mut_slice(), r.as_mut_slice()]);
        let s = st.last_circuit().unwrap().solve_stats();
        println!("hostile input: {s:?}");
        assert!(s.resets < 10, "{s:?}");
        assert!(s.failed < 200, "{s:?}");
        for y in l.iter().chain(&r) {
            assert!(y.is_finite() && y.abs() <= bound, "{y} over {bound}");
        }
        let mut z = vec![0.0; 96_000];
        let mut z2 = z.clone();
        st.process(&mut [z.as_mut_slice(), z2.as_mut_slice()]);
        let (x, from) = tone(96_000.0, 1000.0, 0.01, 0.2);
        let mut a = x.clone();
        let mut b = x.clone();
        st.process(&mut [a.as_mut_slice(), b.as_mut_slice()]);
        let g = db(mag(&a, from, 96_000.0, 1000.0) / 0.01);
        assert!(g.abs() < 0.2, "gain after {g}");
    }
}
