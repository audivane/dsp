//! The harmonics stage's runtime circuit (`set_amp`'s single-ended triode
//! amp) against the circuit study's oracle numbers
//! (`examples/harm_circuit_study/main.rs`, a 384 kHz solver of the same circuit)
//! and against the layer model where the two should agree.
//!
//! ```text
//! cargo nextest run -p audivane-dsp-core --release --test harmonics --no-capture \
//!     -E 'test(/^harmonics_circuit::/)'
//! ```
//!
//! prints the comparison tables.

use crate::common::harmonics_wiring as wiring;

use audivane_dsp_core::Stage;
use audivane_dsp_core::harmonics::circuit::{BUDGET, RESERVE_S};
use audivane_dsp_core::harmonics::{
    Harmonics, HarmonicsAnalysisConfig, at_wiring_volume, wiring_readout, wiring_spectrum,
};
use audivane_protocol::circuit::{CircuitBias, SE_TRIODE_REFERENCE, SeTriodeCircuit, SupplyKind};
use audivane_protocol::{
    CircuitModel, HARMONICS_LINE_PEAK_V, HarmonicsCircuitModel, HarmonicsConfig, HarmonicsDevice,
    HarmonicsDeviceKind, HarmonicsInputJack, HarmonicsJackLevel, HarmonicsModelKind,
    ImpedanceCurve, ImpedancePoint, LoadRef, PpPentodeRectifier, harmonics_system,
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

#[test]
fn tape_and_curve_feed_the_connected_amp_in_order() {
    use audivane_protocol::ipc::{HarmonicsSpectrumTrace, HarmonicsSpectrumWord};
    use audivane_protocol::{CircuitSolverRate, harmonics_preset};

    let rate = 48_000.0;
    let line = harmonics_system("tube_output_stage")
        .unwrap()
        .to_config()
        .active_circuit()
        .unwrap()
        .model
        .clone();
    let power_circuit = harmonics_system("class_a_ss_amp")
        .unwrap()
        .to_config()
        .active_circuit()
        .unwrap()
        .clone();
    let layers = ["tape_studio", "triode"]
        .map(|id| harmonics_preset(id).unwrap().to_layer())
        .to_vec();
    let front_dev = HarmonicsDevice::fitted_line("front", layers.clone());
    let preamp_dev = HarmonicsDevice::with_circuit(
        "preamp",
        HarmonicsCircuitModel {
            model: line,
            solver_rate: CircuitSolverRate::Standard,
            input_network: None,
        },
        HARMONICS_LINE_PEAK_V,
    );
    let power_dev = HarmonicsDevice::with_circuit("power", power_circuit, 8.0);
    let load = HarmonicsInputJack {
        level: HarmonicsJackLevel::Speaker,
        impedance: LoadRef::Archetype {
            id: audivane_protocol::output_stage::DEFAULT_LOAD.into(),
        },
        nominal_peak_v: 8.0,
        ..HarmonicsInputJack::line()
    };

    let cfg = HarmonicsConfig::linear(
        vec![front_dev.clone(), preamp_dev.clone(), power_dev.clone()],
        load.clone(),
        HARMONICS_LINE_PEAK_V,
    );
    let front_cfg = HarmonicsConfig::linear(
        vec![front_dev],
        HarmonicsInputJack::line(),
        HARMONICS_LINE_PEAK_V,
    );
    let bare = HarmonicsConfig::linear(vec![preamp_dev, power_dev], load, HARMONICS_LINE_PEAK_V);

    let mut stage = Harmonics::try_new(&cfg, rate, 2).unwrap();
    let mut front = Harmonics::try_new(&front_cfg, rate, 1).unwrap();
    let mut amp = Harmonics::try_new(&bare, rate, 1).unwrap();
    assert!(front.latency_frames() > 0);
    assert_eq!(
        stage.latency_frames(),
        front.latency_frames() + amp.latency_frames()
    );

    let x: Vec<_> = (0..5_120)
        .map(|i| 0.8 * (TAU * i as f64 * 1001.0 / rate).sin())
        .collect();
    let front_output = run(&mut front, &x);
    let expected = run(&mut amp, &front_output);
    assert_ne!(
        expected,
        run(&mut Harmonics::try_new(&bare, rate, 1).unwrap(), &x)
    );
    let mut left = x.clone();
    let mut right = x.clone();
    stage.process(&mut [&mut left[..1000], &mut right[..1000]]);
    let mut channels = stage.split_channels();
    for (ch, buf) in channels.iter_mut().zip([&mut left, &mut right]) {
        ch.process(&mut [&mut buf[1000..]]);
        assert_eq!(&*buf, &expected);
        ch.reset();
        assert_eq!(run(ch, &x), expected);
    }
    let word = HarmonicsSpectrumWord {
        bits: 24,
        dither: audivane_protocol::DitherKind::Tpdf,
        source_bits: None,
        source_rate_hz: None,
    };
    let lines = wiring_spectrum(
        &cfg,
        rate,
        1001.0,
        -6.0,
        &[
            HarmonicsSpectrumTrace::Device {
                device: "front".into(),
                isolated: false,
            },
            HarmonicsSpectrumTrace::Stage,
        ],
        word,
    )
    .unwrap()
    .lines;
    let prefix = wiring_spectrum(&front_cfg, rate, 1001.0, -6.0, &[], word).unwrap();
    assert_eq!(lines[0].wave, prefix.lines[0].wave);
    assert_ne!(lines[1].wave, lines[0].wave);
}

/// `amp cos(w t)` with a 30 ms fade-in: `settle` s then 0.25 s (whole
/// cycles for multiples of 4 Hz).
fn tone(rate: f64, f: f64, amp: f64, settle: f64) -> (Vec<f64>, usize) {
    let ns = (settle * rate) as usize;
    let nw = (0.25 * rate).round() as usize;
    let fade = (0.03 * rate) as usize;
    let w = TAU * f / rate;
    let x = (0..ns + nw)
        .map(|s| {
            let g = if s < fade {
                0.5 - 0.5 * (std::f64::consts::PI * s as f64 / fade as f64).cos()
            } else {
                1.0
            };
            g * amp * (w * s as f64).cos()
        })
        .collect();
    (x, ns)
}

/// Magnitude of `y[from..]` at `f`.
fn mag(y: &[f64], from: usize, rate: f64, f: f64) -> f64 {
    let seg = &y[from..];
    let w = TAU * f / rate;
    let (mut re, mut im) = (0.0, 0.0);
    for (i, &s) in seg.iter().enumerate() {
        let ph = w * (i + from) as f64;
        re += s * ph.cos();
        im += s * ph.sin();
    }
    2.0 * re.hypot(im) / seg.len() as f64
}

fn db(x: f64) -> f64 {
    20.0 * x.abs().max(1e-12).log10()
}

#[test]
fn reduced_se_drive_preserves_the_circuit_overload_curve() {
    let rate = 48_000.0;
    let reference = SE_TRIODE_REFERENCE;
    let mut low = reference;
    low.drive_v *= 0.5;
    let mut low_stage = Harmonics::try_new(&config(false, low, true), rate, 1).unwrap();
    let mut ref_stage = Harmonics::try_new(&config(false, reference, true), rate, 1).unwrap();
    let (mut driven, _) = tone(rate, 80.0, 3.0, 0.0);
    let mut expected: Vec<_> = driven.iter().map(|sample| sample * 0.5).collect();
    low_stage.process(&mut [&mut driven]);
    ref_stage.process(&mut [&mut expected]);
    for (at_low_drive, at_reference) in driven.into_iter().zip(expected) {
        assert!(
            (0.5 * at_low_drive - at_reference).abs() < 1e-6,
            "reduced drive changed the physical output"
        );
    }
}

struct Tone {
    h: Vec<f64>,
    amp: f64,
}

impl Tone {
    fn dbc(&self, k: usize) -> f64 {
        db(self.h[k] / self.h[1])
    }
    fn thd(&self) -> f64 {
        let p: f64 = self.h[2..].iter().map(|x| x * x).sum();
        10.0 * (p / (self.h[1] * self.h[1])).max(1e-24).log10()
    }
    fn gain(&self) -> f64 {
        db(self.h[1] / self.amp)
    }
}

fn measure(cfg: &HarmonicsConfig, rate: f64, f: f64, dbfs: f64) -> Tone {
    let mut st = Harmonics::try_new(cfg, rate, 1).expect("stage");
    measure_stage(&mut st, rate, f, dbfs)
}

fn measure_analysis(cfg: &HarmonicsAnalysisConfig, rate: f64, f: f64, dbfs: f64) -> Tone {
    let mut st = Harmonics::try_analysis(cfg, rate, 1).expect("stage");
    measure_stage(&mut st, rate, f, dbfs)
}

fn measure_stage(st: &mut Harmonics, rate: f64, f: f64, dbfs: f64) -> Tone {
    let amp = 10f64.powf(dbfs / 20.0);
    let (x, from) = tone(rate, f, amp, 0.6);
    let y = run(st, &x);
    let h = (0..=9)
        .map(|k| {
            if (k as f64) * f < 0.5 * rate {
                mag(&y, from, rate, k as f64 * f)
            } else {
                0.0
            }
        })
        .collect();
    Tone { h, amp }
}

fn par<T: Send>(n: usize, f: impl Fn(usize) -> T + Sync) -> Vec<T> {
    std::thread::scope(|s| {
        let hs: Vec<_> = (0..n)
            .map(|i| {
                s.spawn({
                    let f = &f;
                    move || f(i)
                })
            })
            .collect();
        hs.into_iter().map(|h| h.join().unwrap()).collect()
    })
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

fn pp_midband(config: &HarmonicsConfig, level: f64) -> Tone {
    let mut stage = Harmonics::try_new(config, RATE, 1).unwrap();
    measure_stage(&mut stage, RATE, 1_000.0, level)
}

#[test]
fn pp_triode_systems_keep_the_measured_swing_and_midband_spectrum() {
    for (id, h2, h3) in [
        ("pp_triode_amp", -49.10, -56.69),
        ("pp_triode_amp_mismatched", -52.35, -57.06),
    ] {
        let system = wiring::without_input_gains(harmonics_system(id).unwrap().to_config());
        // The study's drive: a 0.1 V source at full scale. The system's
        // Source is hotter (line level), so the knob takes it back down.
        let source_v = system.devices[0].outputs[0].nominal_peak_v;
        let mut cfg = at_wiring_volume(&system, 20.0 * (0.1 / source_v).log10());
        assert_eq!(
            power_device(&mut cfg).active_model,
            HarmonicsModelKind::Circuit
        );

        let speaker = pp_midband(&cfg, -6.0);
        assert!(
            (speaker.dbc(2) - h2).abs() < 1.0,
            "{id} H2: {}",
            speaker.dbc(2)
        );
        assert!(
            (speaker.dbc(3) - h3).abs() < 1.0,
            "{id} H3: {}",
            speaker.dbc(3)
        );

        let load = power_load(&mut cfg);
        load.impedance = LoadRef::Resistor { ohm: 8.0 };
        let reference_v = load.nominal_peak_v;
        let volts = pp_midband(&cfg, 0.0).h[1] * reference_v;
        assert!((6.0..6.8).contains(&volts), "{id}: {volts:.2} V peak");
    }
}

#[test]
fn pp_triode_swing_and_compression_survive_digital_recalibration() {
    let mut cfg = harmonics_system("pp_triode_amp").unwrap().to_config();
    let nominal = measure(&cfg, RATE, 1_000.0, -6.0);
    let nominal_volts = nominal.h[1] * power_load(&mut cfg).nominal_peak_v;
    let source = cfg
        .devices
        .iter_mut()
        .find(|d| matches!(d.kind, HarmonicsDeviceKind::Source))
        .unwrap();
    let recalibration = 10f64.powf(12.0 / 20.0);
    source.outputs[0].nominal_peak_v /= recalibration;
    let load = power_load(&mut cfg);
    load.nominal_peak_v /= recalibration;
    let scale_v = load.nominal_peak_v;
    let prepared = Harmonics::try_new(&cfg, RATE, 1).unwrap();
    let low = measure_stage(&mut prepared.clone(), RATE, 1_000.0, 6.0);
    let low_volts = low.h[1] * scale_v;
    assert!(
        low_volts > scale_v,
        "{low_volts} V peak with {scale_v} V nominal"
    );
    assert!(db(low_volts / nominal_volts).abs() < 0.1);
    assert!((low.dbc(3) - nominal.dbc(3)).abs() < 0.5);

    let hot = measure_stage(&mut prepared.clone(), RATE, 1_000.0, 18.0);
    let hot_volts = hot.h[1] * scale_v;
    assert!(
        hot_volts > low_volts && hot.gain() < low.gain() - 0.5,
        "compression above nominal: {low_volts:.3} V -> {hot_volts:.3} V"
    );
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
fn pp_pentode_circuits_respond_to_the_load_and_rectifier_at_nominal_drive() {
    let spectra = ["pp_amp", "pp_amp_tube_rectifier"].map(|id| {
        let mut cfg = pp_pentode_circuit_graph(id);
        let reference_v = power_load(&mut cfg).nominal_peak_v;
        let speaker = pp_midband(&cfg, 0.0);
        power_load(&mut cfg).impedance = LoadRef::Resistor { ohm: 8.0 };
        let resistor = pp_midband(&cfg, 0.0);
        for tone in [&speaker, &resistor] {
            let volts = tone.h[1] * reference_v;
            assert!((13.5..16.0).contains(&volts), "{id}: {volts:.2} V peak");
            assert!(tone.dbc(3) > tone.dbc(2) + 15.0, "{id}: H3 should lead H2");
        }
        let load_rise = speaker.dbc(3) - resistor.dbc(3);
        assert!(load_rise > 1.0, "{id}: speaker H3 rise {load_rise:.2} dB");
        [speaker.dbc(3), resistor.dbc(3)]
    });
    let [silicon, tube] = spectra;
    for (silicon, tube) in silicon.into_iter().zip(tube) {
        assert!(
            tube > silicon + 2.0,
            "tube H3 {tube:.2}, silicon H3 {silicon:.2} dBc"
        );
    }
}

#[test]
fn pp_pentode_mains_modulates_audio_at_twice_the_line_frequency() {
    let rate = 48_000.0;
    let hz = 1_000.0;
    let (mut input, from) = tone(rate, hz, 0.5, 1.0);
    input.extend_from_within(from..);
    for id in ["pp_amp", "pp_amp_tube_rectifier"] {
        let mut config = pp_pentode_circuit_graph(id);
        let mut render = |mains_hz| {
            let CircuitModel::PpPentode(c) =
                &mut power_device(&mut config).circuit.as_mut().unwrap().model
            else {
                unreachable!()
            };
            c.supply.mains_hz = mains_hz;
            let mut stage = Harmonics::try_new(&config, rate, 1).unwrap();
            let output = run(&mut stage, &input);
            let bound = 10f64.powf(stage.peak_gain_db() / 20.0);
            assert!(
                output
                    .iter()
                    .all(|sample| sample.is_finite() && sample.abs() <= bound)
            );
            output
        };
        let average = render(None);
        for (mains, other) in [(50.0, 60.0), (60.0, 50.0)] {
            let output = render(Some(mains));
            let signal = mag(&output, from, rate, hz);
            assert!((0.4..0.6).contains(&signal), "{id}: carrier {signal}");
            for sign in [-1.0, 1.0] {
                let sideband = |y: &[f64], offset| mag(y, from, rate, hz + sign * offset);
                let ripple = sideband(&output, 2.0 * mains);
                let background = sideband(&average, 2.0 * mains)
                    .max(sideband(&output, mains))
                    .max(sideband(&output, 2.0 * other));
                assert!(
                    ripple > 100.0 * background && db(ripple / signal) < -90.0,
                    "{id}, {mains} Hz mains: {:+.0} Hz sideband {:.2} dBc, background {:.2} dBc",
                    sign * 2.0 * mains,
                    db(ripple / signal),
                    db(background / signal),
                );
            }
        }
    }
}

#[test]
fn line_circuits_clip_at_the_same_voltage_after_digital_recalibration() {
    for id in ["tube_output_stage", "tube_otl_headphone"] {
        let rate = 48_000.0;
        let hz = 1_000.0;
        let mut config = wiring::calibrate_native(harmonics_system(id).unwrap().to_config(), rate);
        let (input, from) = tone(rate, hz, 4.0, 0.5);
        let reference = run(&mut Harmonics::try_new(&config, rate, 1).unwrap(), &input);
        // Use one quarter of the original source reference. Four times the
        // digital input must then reach the same analogue grid swing.
        config.devices[0].outputs[0].nominal_peak_v /= 4.0;
        let raised: Vec<_> = input.into_iter().map(|x| 4.0 * x).collect();
        let reduced = run(&mut Harmonics::try_new(&config, rate, 1).unwrap(), &raised);
        let a = mag(&reference, from, rate, hz);
        let b = mag(&reduced, from, rate, hz);
        let error = db(b / a);
        let harmonic =
            |output: &[f64]| db(mag(output, from, rate, 3.0 * hz) / mag(output, from, rate, hz));
        let h3_error = harmonic(&reduced) - harmonic(&reference);
        eprintln!("{id}: gain error {error:+.3} dB, H3 error {h3_error:+.3} dB");
        assert!(error.abs() < 0.05 && h3_error.abs() < 0.2);
    }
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
fn overdrive_compresses_as_the_study() {
    let oracle = [(6.0, -0.36), (8.0, -2.0), (10.0, -4.2), (12.0, -6.4)];
    let c = config(true, SE_TRIODE_REFERENCE, true);
    let rows = par(oracle.len(), |i| measure(&c, RATE, 1000.0, oracle[i].0));
    for (t, &(l, g)) in rows.iter().zip(&oracle) {
        println!(
            "{l:+} dBFS: gain {:+.2} (study {g:+.2}) H2 {:.1} H3 {:.1} THD {:.1}",
            t.gain(),
            t.dbc(2),
            t.dbc(3),
            t.thd()
        );
        assert!((t.gain() - g).abs() < 0.5, "{l}: {} vs {g}", t.gain());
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
fn imd_matches_the_study() {
    let c = config(false, SE_TRIODE_REFERENCE, true);
    let l = fitted_set(false);
    let out = par(4, |j| {
        let mut st = if j % 2 == 0 {
            Harmonics::try_new(&c, RATE, 1).unwrap()
        } else {
            Harmonics::try_analysis(&l, RATE, 1).unwrap()
        };
        let smpte = j < 2;
        let (f1, f2, a1, a2) = if smpte {
            (60.0, 7000.0, 0.8, 0.2)
        } else {
            (19_000.0, 20_000.0, 0.5, 0.5)
        };
        let (ns, nw) = ((0.6 * RATE) as usize, (0.25 * RATE) as usize);
        let fade = (0.03 * RATE) as usize;
        let x: Vec<f64> = (0..ns + nw)
            .map(|s| {
                let g = if s < fade {
                    0.5 - 0.5 * (std::f64::consts::PI * s as f64 / fade as f64).cos()
                } else {
                    1.0
                };
                let t = s as f64 / RATE;
                g * (a1 * (TAU * f1 * t).cos() + a2 * (TAU * f2 * t).cos())
            })
            .collect();
        let y = run(&mut st, &x);
        let at = |f: f64| mag(&y, ns, RATE, f);
        let c = at(f2);
        if smpte {
            let side: f64 = (1..=3)
                .map(|n| at(f2 - n as f64 * f1).powi(2) + at(f2 + n as f64 * f1).powi(2))
                .sum();
            10.0 * (side / (c * c)).log10()
        } else {
            db(at(f2 - f1) / c)
        }
    });
    println!(
        "speaker 0 dBFS: SMPTE circuit {:.1} | layer {:.1} (study -27.6 | -29.1); CCIF d2 circuit {:.1} | layer {:.1}",
        out[0], out[1], out[2], out[3]
    );
    assert!((out[0] - -27.6).abs() < 1.0, "SMPTE {}", out[0]);
    assert!(
        (out[2] - out[3]).abs() < 1.5,
        "CCIF {} vs {}",
        out[2],
        out[3]
    );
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

#[test]
fn the_readout_matches_the_audio_path_and_reports_latency() {
    let c = config(false, SE_TRIODE_REFERENCE, true);
    for rate in [44_100.0, 96_000.0] {
        let r = wiring_readout(&c, rate, None).unwrap();
        let st = Harmonics::try_new(&c, rate, 1).unwrap();
        assert!(st.latency_frames() > 0, "{rate}");
        let t = measure(&c, rate, 1000.0, 0.0);
        let p = &r.points[0];
        assert_eq!((p.freq_hz, p.input_dbfs), (1000.0, 0.0));
        println!(
            "{rate}: readout H2 {:.2} H3 {:.2} THD {:.2} | path H2 {:.2} H3 {:.2}; latency {} frames, peak gain {:.2} dB, level change {:.2} dB, aliasing {:.1} dB",
            p.harmonics_db[0],
            p.harmonics_db[1],
            p.thd_db,
            t.dbc(2),
            t.dbc(3),
            st.latency_frames(),
            r.peak_gain_db,
            r.level_vs_off_db,
            r.aliasing.level_db
        );
        assert!((p.harmonics_db[0] - t.dbc(2)).abs() < 0.2);
        assert!((p.harmonics_db[1] - t.dbc(3)).abs() < 0.3);
        assert!(r.output_stage.is_none());
    }
}

/// The native SET with its source `gain_db` hotter than the circuit's
/// reference, so the master volume (the knob, at the Source) can
/// drive it that far past the reference.
fn hot_source(model: SeTriodeCircuit, gain_db: f64) -> HarmonicsConfig {
    let mut cfg = config(false, model, true);
    for dev in &mut cfg.devices {
        if matches!(dev.kind, audivane_protocol::HarmonicsDeviceKind::Source) {
            dev.outputs[0].nominal_peak_v *= 10f64.powf(gain_db / 20.0);
        }
    }
    cfg
}

#[test]
fn sustained_treble_overdrive_holds_its_budget_and_recovers() {
    let rate = 96_000.0;
    let cfg = hot_source(SE_TRIODE_REFERENCE, 20.0);
    let fresh = Harmonics::try_new(&cfg, rate, 1).unwrap();
    let w = TAU * 10_000.0 / rate;
    let over: Vec<f64> = (0..rate as usize).map(|i| (w * i as f64).sin()).collect();
    let (calm, from) = tone(rate, 1000.0, 0.1, 0.5);
    let play = |block: usize| {
        let mut st = fresh.clone();
        st.set_master_volume_db(0.0);
        let c = st.last_circuit().unwrap();
        let rate_c = c.circuit_rate();
        let mut y = over.clone();
        let mut worst = 0.0f64;
        let mut before = c.solve_stats().iters;
        for b in y.chunks_mut(block) {
            st.process(&mut [b]);
            let now = st.last_circuit().unwrap().solve_stats().iters;
            worst = worst.max((now - before) as f64 - BUDGET * b.len() as f64 * rate_c / rate);
            before = now;
        }
        let s_over = st.last_circuit().unwrap().solve_stats();
        let mut z = calm.clone();
        for b in z.chunks_mut(block) {
            st.process(&mut [b]);
        }
        let s_calm = st.last_circuit().unwrap().solve_stats();
        (y, z, s_over, s_calm, worst, rate_c)
    };
    let (y64, z64, s64, c64, worst, rate_c) = play(64);
    let (y4k, z4k, s4k, c4k, _, _) = play(4096);
    println!(
        "overdrive: {s64:?}\nthen calm: {c64:?}\nworst block over its refill: {worst:.0} iterations"
    );
    assert_eq!(y64, y4k, "the output depends on the block size");
    assert_eq!(z64, z4k);
    assert_eq!((s64, c64), (s4k, c4k));
    let samples = rate_c * over.len() as f64 / rate;
    let reserve = BUDGET * RESERVE_S * rate_c;
    assert!(s64.iters as f64 <= BUDGET * samples + reserve, "{s64:?}");
    assert!(worst <= reserve + 100.0, "{worst}");
    assert!(s64.failed < 100, "{s64:?}");
    assert!(s64.skipped > 0 && s64.resets > 0, "{s64:?}");
    assert_eq!(s64.supers, 0);
    let skipped_after = c64.skipped - s64.skipped;
    println!("skipped after the overdrive: {skipped_after} circuit samples");
    assert!(
        skipped_after as f64 <= 2.0 * 96.0 / BUDGET + 16.0,
        "{c64:?}"
    );
    assert_eq!(c64.failed, s64.failed);
    let mut st = fresh.clone();
    st.set_master_volume_db(0.0);
    let z0 = run(&mut st, &calm);
    let g = db(mag(&z64, from, rate, 1000.0) / mag(&z0, from, rate, 1000.0));
    println!("level after the overdrive against a fresh stage: {g:.3} dB");
    assert!(g.abs() < 0.2, "{g}");
}

#[test]
fn the_wired_master_leaves_post_knob_hum_unchanged() {
    let rate = 44_100.0;
    let preset = audivane_protocol::circuit::circuit_preset("se_triode_choke_input").unwrap();
    let CircuitModel::SeTriode(model) = preset.circuit.model else {
        panic!("a single-ended triode preset")
    };
    let model = SeTriodeCircuit {
        drive_v: 1.0,
        ..model
    };
    let full = config(false, model, true);
    let stage = Harmonics::try_new(&full, rate, 1).unwrap();
    let window = rate as usize / 10; // whole 50 and 60 Hz mains periods
    let input = vec![0.0; window];
    let rms = |y: &[f64]| (y.iter().map(|v| v * v).sum::<f64>() / y.len() as f64).sqrt();
    let [top, quiet] = [0.0, -40.0].map(|knob| {
        let mut stage = stage.clone();
        stage.set_master_volume_db(knob);
        let bound = 10f64.powf(stage.peak_gain_db() / 20.0);
        let mut previous = f64::NAN;
        for frame in 0..10 {
            let y = run(&mut stage, &input);
            assert!(
                y.iter()
                    .all(|v| v.is_finite() && v.abs() < bound * (1.0 - 1e-9)),
                "{knob} dB, mains window {frame}: clamped hum"
            );
            let level = db(rms(&y));
            if frame >= 2 && (level - previous).abs() < 0.1 {
                assert!(rms(&y) > 1e-6, "{knob} dB: expected real idle hum");
                return level;
            }
            previous = level;
        }
        panic!("{knob} dB: idle hum did not settle");
    });
    assert!(
        (quiet - top).abs() < 1.0,
        "{quiet:.2} dBFS at -40 dB vs {top:.2} at top"
    );
    let t = measure(&full, rate, 1000.0, 0.0);
    let r = wiring_readout(&full, rate, None).unwrap();
    let p = &r.points[0];
    assert_eq!((p.freq_hz, p.input_dbfs), (1000.0, 0.0));
    println!(
        "0 dBFS 1 kHz: path gain {:.2} dB, readout {:.2} dB",
        t.gain(),
        p.gain_db
    );
    // The output is calibrated so the amp's most lands at full scale.
    assert!(t.gain() < 0.1, "{}", t.gain());
    assert!((t.gain() - p.gain_db).abs() < 0.1);
}

#[test]
fn the_hum_stays_in_phase_after_overdrive_in_debt() {
    let rate = 96_000.0;
    let preset = audivane_protocol::circuit::circuit_preset("se_triode_choke_input").unwrap();
    let CircuitModel::SeTriode(model) = preset.circuit.model else {
        panic!("a single-ended triode preset")
    };
    let cfg = hot_source(model, 20.0);
    let fresh = Harmonics::try_new(&cfg, rate, 1).unwrap();
    let w = TAU * 10_000.0 / rate;
    let over: Vec<f64> = (0..(rate * 0.5) as usize)
        .map(|i| (w * i as f64).sin())
        .collect();
    let silent = vec![0.0; (4.0 * rate) as usize];
    let tail = (3.0 * rate) as usize;
    let rms =
        |y: &[f64]| (y[tail..].iter().map(|v| v * v).sum::<f64>() / (y.len() - tail) as f64).sqrt();
    let mut st = fresh.clone();
    st.set_master_volume_db(0.0);
    run(&mut st, &over);
    let s = st.last_circuit().unwrap().solve_stats();
    assert!(s.resets > 0 && s.skipped > 0, "{s:?}");
    st.set_master_volume_db(-60.0);
    let y = run(&mut st, &silent);
    let mut quiet = fresh.clone();
    quiet.set_master_volume_db(-60.0);
    let y0 = run(&mut quiet, &silent);
    let d = db(rms(&y)) - db(rms(&y0));
    println!(
        "{s:?}\nidle hum after the overdrive {:.1} dBFS, fresh {:.1} dBFS ({d:+.1} dB)",
        db(rms(&y)),
        db(rms(&y0))
    );
    assert!(d.abs() < 1.0, "{d}");
}

#[test]
fn the_readout_keys_on_the_volume() {
    let rate = 48_000.0;
    let cfg = config(false, SE_TRIODE_REFERENCE, true);
    let sweeps = audivane_dsp_core::harmonics::ReadoutSweeps {
        level_sweep_hz: Some(1_000.0),
        freq_sweep_dbfs: Some(0.0),
    };
    let at = |v| wiring_readout(&at_wiring_volume(&cfg, v), rate, Some(sweeps)).unwrap();
    let (full, down) = (at(0.0), at(-20.0));
    assert!(full.drive_follow.is_none());
    let (g0, g20) = (full.points[0].gain_db, down.points[0].gain_db);
    println!("1 kHz 0 dBFS gain: knob 0 dB {g0:.2} dB, knob -20 dB {g20:.2} dB");
    assert!((g0 - g20 - 20.0).abs() < 3.0, "{g0} {g20}");
    assert_eq!(at(0.0).points[0].gain_db.to_bits(), g0.to_bits());
    assert_eq!(at(0.0).points[0].gain_db.to_bits(), g0.to_bits());
}

#[test]
fn a_current_source_without_headroom_is_refused() {
    let mut model = SE_TRIODE_REFERENCE;
    model.driver.plate_v = 1000.0;
    let err = Harmonics::try_new(&config(false, model, true), RATE, 1)
        .unwrap_err()
        .to_string();
    println!("{err}");
    assert!(
        err.contains("driver.plate_v") && err.contains("current source"),
        "{err}"
    );
    model.driver.plate_v = 370.0;
    assert!(Harmonics::try_new(&config(false, model, true), RATE, 1).is_err());
    model.driver.plate_v = 200.0;
    Harmonics::try_new(&config(false, model, true), RATE, 1).unwrap();
}
