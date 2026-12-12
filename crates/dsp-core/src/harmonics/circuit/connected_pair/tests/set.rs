use super::super::*;
use crate::harmonics::circuit::HarmonicsCircuit;
use crate::{Complex64 as Z, Stage};
use audivane_protocol::circuit::{
    LINE_STAGE_REFERENCE as LINE, SE_TRIODE_CANCEL, SE_TRIODE_REFERENCE as SET, SeInputNetwork,
};
use audivane_protocol::{
    CircuitModel, CircuitSolverRate, HARMONICS_LINE_PEAK_V, HarmonicsCircuitModel, HarmonicsConfig,
    HarmonicsDevice, HarmonicsDeviceKind, HarmonicsInputJack, HarmonicsJackLevel, ImpedanceCurve,
    ImpedancePoint, LoadRef, harmonics_preset,
};

const RATE: f64 = 192_000.0;
const WINDOW: usize = RATE as usize / 5;

fn resistive(ohm: f64) -> LoadRef {
    LoadRef::Curve(ImpedanceCurve {
        name: format!("{ohm} ohm"),
        points: [20.0, 1_000.0, 20_000.0]
            .map(|hz| ImpedancePoint {
                hz,
                ohm,
                deg: Some(0.0),
            })
            .to_vec(),
    })
}

fn speaker() -> LoadRef {
    LoadRef::Archetype {
        id: "ported_2way_8".into(),
    }
}

fn amp(line: LineStageCircuit, model: SeTriodeCircuit, load: &LoadRef) -> Amp {
    amp_with_input(line, model, SeInputNetwork::default(), load)
}

fn amp_with_input(
    line: LineStageCircuit,
    model: SeTriodeCircuit,
    input: SeInputNetwork,
    load: &LoadRef,
) -> Amp {
    Amp::new_set(&line, &model, input, &Load::from_ref(load).unwrap(), RATE).unwrap()
}

/// Signed sine phasors at the actual jack and primary-referred terminal.
fn measure<const N: usize>(
    mut amp: Amp,
    input: impl Fn(f64) -> f64,
    frequencies: [f64; N],
) -> ([[Z; 2]; N], [Z; N]) {
    let mut voltage = [[Z::default(); 2]; N];
    let mut digital = [Z::default(); N];
    let cap = amp.iter_cap();
    for i in 0..3 * WINDOW {
        let t = i as f64 / RATE;
        let x = input(t) * (t / 0.02).min(1.0);
        let y = amp.tick(x, 1, cap, 3 * cap).0.expect("converged");
        if i >= 2 * WINDOW {
            for (j, f) in frequencies.into_iter().enumerate() {
                let (s, c) = (TAU * f * t).sin_cos();
                let projection = Z::new(s, c) * (2.0 / WINDOW as f64);
                for (dst, v) in voltage[j].iter_mut().zip(amp.voltages()) {
                    *dst += projection * v;
                }
                digital[j] += projection * y;
            }
        }
    }
    (voltage, digital)
}

fn sine(t: f64, hz: f64) -> f64 {
    (TAU * t * hz).sin()
}

fn db(ratio: f64) -> f64 {
    20.0 * ratio.log10()
}

/// Independent small-signal nodal reference for the default fixed-bias
/// SET and unbypassed line stage. The output transformer's linearised
/// branches are reduced analytically. Use the bilinear frequency so the
/// comparison isolates the physical model from trapezoidal warping.
fn small_signal(f: f64, load_ohm: f64) -> [Z; 2] {
    use super::super::super::devices::koren;

    const GL: usize = 0;
    const PL: usize = 1;
    const KL: usize = 2;
    const JACK: usize = 3;
    const AI: usize = 4;
    const GD: usize = 5;
    const PD: usize = 6;
    const PI: usize = 7;
    const GP: usize = 8;
    const PP: usize = 9;
    const GND: usize = 10;
    const N: usize = GND;
    let s = Z::i() * (2.0 * RATE * (std::f64::consts::PI * f / RATE).tan());
    let mut y = [[Z::default(); N]; N];
    let mut stamp = |a: usize, b: usize, admittance: Z| {
        if a < N {
            y[a][a] += admittance;
        }
        if b < N {
            y[b][b] += admittance;
            if a < N {
                y[a][b] -= admittance;
                y[b][a] -= admittance;
            }
        }
    };
    let t = SET.transformer;
    let n2 = (t.plate_load_ohm - t.primary_ohm) / (t.nominal_ohm + t.secondary_ohm);
    let z_load = (s * t.winding_nf * 1e-9 + 1.0 / (n2 * load_ohm)).inv();
    let z_winding = s * t.leakage_mh * 1e-3 + t.secondary_ohm * n2 + z_load;
    let z_parallel = ((s * t.primary_h).inv() + z_winding.inv()).inv();
    let z_primary = t.primary_ohm + z_parallel;
    let source_admittance = 1.0 / 2000.0;
    for (a, b, g) in [
        (GL, GND, source_admittance),
        (KL, GND, LINE.cathode_ohm.recip()),
        (PL, GND, LINE.plate_ohm.recip()),
        (JACK, GND, 1e-7),
        (AI, GND, 1e-5),
        (AI, GD, 1e-3),
        (PI, GND, 1.0 / 150e3),
        (PI, GP, 1e-3),
    ] {
        stamp(a, b, Z::from(g));
    }
    stamp(PL, JACK, s * LINE.coupling_uf * 1e-6);
    stamp(JACK, AI, s * 1e-6);
    stamp(PD, PI, s * SET.grid.cap_uf * 1e-6);
    stamp(PP, GND, z_primary.inv());
    for (g, p, k, caps) in [
        (GL, PL, KL, [4.0, 2.2, 0.7]),
        (GD, PD, GND, [4.0, 2.2, 0.7]),
        (GP, PP, GND, [15.0, 9.0, 4.3]),
    ] {
        for (a, b, cap) in [(g, p, caps[0]), (g, k, caps[1]), (p, k, caps[2])] {
            stamp(a, b, s * cap * 1e-12);
        }
    }
    let (mut lo, mut hi) = (0.0, LINE.bplus_v / (LINE.plate_ohm + LINE.cathode_ohm));
    let line = koren(LINE.tube);
    for _ in 0..48 {
        let i = (lo + hi) * 0.5;
        let ip = line
            .ip(
                -i * LINE.cathode_ohm,
                LINE.bplus_v - i * (LINE.plate_ohm + LINE.cathode_ohm),
            )
            .0;
        if i < ip {
            lo = i;
        } else {
            hi = i;
        }
    }
    let (_, gd, pd) = line.ip(
        -lo * LINE.cathode_ohm,
        LINE.bplus_v - lo * (LINE.plate_ohm + LINE.cathode_ohm),
    );
    let (_, gm_d, gp_d) = koren(SET.driver.tube).ip(SET.driver.bias_v, SET.driver.plate_v);
    let (_, gm_p, gp_p) = koren(SET.power.tube).ip(SET.power.bias_v, SET.power.plate_v);
    for (g, p, k, gm, gp) in [
        (GL, PL, KL, gd, pd),
        (GD, PD, GND, gm_d, gp_d),
        (GP, PP, GND, gm_p, gp_p),
    ] {
        y[p][g] += gm;
        y[p][p] += gp;
        if k < N {
            y[p][k] -= gm + gp;
            y[k][k] += gm + gp;
            y[k][g] -= gm;
            y[k][p] -= gp;
        }
    }
    let mut v = [Z::default(); N];
    v[GL] = Z::from(source_admittance);
    for k in 0..N {
        let pivot = (k..N)
            .max_by(|&a, &b| y[a][k].norm_sqr().total_cmp(&y[b][k].norm_sqr()))
            .unwrap();
        y.swap(k, pivot);
        v.swap(k, pivot);
        for i in k + 1..N {
            let factor = y[i][k] / y[k][k];
            for j in k + 1..N {
                let entry = y[k][j];
                y[i][j] -= factor * entry;
            }
            let rhs = v[k];
            v[i] -= factor * rhs;
        }
    }
    for i in (0..N).rev() {
        let sum: Z = (i + 1..N).map(|j| y[i][j] * v[j]).sum();
        v[i] = (v[i] - sum) / y[i][i];
    }
    [v[JACK], v[PP] * z_parallel / z_primary * z_load / z_winding]
}

#[test]
fn loaded_response_matches_the_independent_electrical_reference() {
    let drive = 0.001;
    let nominal = amp(LINE, SET, &resistive(8.0));
    for (ohm, entry) in [
        (8.0, nominal.clone()),
        (4.0, amp(LINE, SET, &resistive(4.0))),
    ] {
        assert_eq!(entry.out_scale, nominal.out_scale);
        for hz in [20.0, 1_000.0, 20_000.0, 35_000.0] {
            let (volts, y) = measure(entry.clone(), |t| drive * sine(t, hz), [hz]);
            let reference = small_signal(hz, ohm).map(|v| v * entry.in_scale * drive);
            for (actual, expected) in volts[0].into_iter().zip(reference) {
                assert!(
                    (actual / expected - 1.0).norm() < 0.01,
                    "{ohm} Ω {hz} Hz: {actual} vs {expected}"
                );
            }
            if hz == 1_000.0 && ohm == 8.0 {
                assert!((y[0].norm() / drive - 1.0).abs() < 0.001);
                println!(
                    "nominal 1 kHz: jack {:.3} V peak and terminal {:.3} V peak per unit input",
                    volts[0][JACK].norm() / drive,
                    volts[0][OUT].norm() / drive / ((4000.0_f64 - 465.0) / 8.25).sqrt()
                );
            }
        }
    }
    let reactive = amp(LINE, SET, &speaker());
    let (_, y) = measure(reactive.clone(), |t| drive * sine(t, 50.0), [50.0]);
    let (_, r) = measure(nominal.clone(), |t| drive * sine(t, 50.0), [50.0]);
    assert_eq!(reactive.out_scale, nominal.out_scale);
    assert!(db(y[0].norm() / r[0].norm()).abs() > 0.2);

    // The connected set accepts a regulated amp and validates its input parts.
    {
        let mut circuit = HarmonicsCircuit {
            solver_rate: CircuitSolverRate::Standard,
            line_input: Some(LINE),
            input_network: None,
            model: CircuitModel::SeTriode(SET),
        };
        circuit.validate().unwrap();
        circuit.input_network = Some(Box::new(SeInputNetwork {
            source_ohm: -1.0,
            ..Default::default()
        }));
        assert!(
            circuit
                .validate()
                .unwrap_err()
                .contains("input_network.source_ohm")
        );
        circuit.input_network = None;
        let CircuitModel::SeTriode(power) = &mut circuit.model else {
            unreachable!()
        };
        power.supply.kind = SupplyKind::TubeRectifier;
        assert!(circuit.validate().unwrap_err().contains("line_input"));
        circuit.line_input = None;
        circuit.validate().unwrap();
    }
}

#[test]
fn bandwidth_parts_shape_the_physical_path() {
    let load = resistive(8.0);
    let base = amp(LINE, SET, &load);
    let modified = |network| amp_with_input(LINE, SET, network, &load);
    let low_cap = modified(SeInputNetwork {
        cap_uf: 0.02,
        ..Default::default()
    });
    let high_z_input = SeInputNetwork {
        source_ohm: 100_000.0,
        ..Default::default()
    };
    let high_z = modified(high_z_input);
    let no_miller = modified(SeInputNetwork {
        line_caps: Some(TriodeCapacitance {
            grid_plate_pf: 0.0,
            ..TriodeCapacitance::for_tube(LINE.tube)
        }),
        ..high_z_input
    });
    let output = amp(
        LINE,
        SeTriodeCircuit {
            transformer: audivane_protocol::circuit::SeTransformer {
                primary_h: 2.0,
                leakage_mh: 100.0,
                ..SET.transformer
            },
            ..SET
        },
        &load,
    );
    let tone = |a, f| measure(a, |t| 0.001 * sine(t, f), [f]);
    let (_, low) = tone(base.clone(), 20.0);
    let (cap, cap_y) = tone(low_cap, 20.0);
    let (xf, xf_y) = tone(output.clone(), 20.0);
    let (v, _) = tone(base.clone(), 20.0);
    assert!(db(cap_y[0].norm() / low[0].norm()) < -7.0);
    assert!(db(xf_y[0].norm() / low[0].norm()) < -6.0);
    assert!((xf[0][JACK] / v[0][JACK] - 1.0).norm() < 0.02);
    assert!((cap[0][OUT] / v[0][OUT]).norm() < 0.5);

    let (v, _) = tone(base, 35_000.0);
    let (z, _) = tone(high_z, 35_000.0);
    let (no_miller, _) = tone(no_miller, 35_000.0);
    let (xf, _) = tone(output, 35_000.0);
    assert!(db(z[0][JACK].norm() / v[0][JACK].norm()) < -1.0);
    assert!(db(no_miller[0][JACK].norm() / z[0][JACK].norm()) > 1.0);
    assert!(db(xf[0][OUT].norm() / v[0][OUT].norm()) < -3.0);
}

#[test]
fn clean_and_leaked_images_mix_where_the_bandwidth_changes() {
    let load = speaker();
    let base = amp(LINE, SET, &load);
    let narrow_network = SeInputNetwork {
        source_ohm: 120_000.0,
        ..Default::default()
    };
    let narrow = amp_with_input(LINE, SET, narrow_network, &load);
    let diff = |amp, tones: [f64; 2], level| {
        measure(
            amp,
            |t| level * (sine(t, tones[0]) + sine(t, tones[1])),
            [1000.0, tones[0], tones[1]],
        )
        .1
    };
    let clean = [5_000.0, 6_000.0];
    let images = [34_000.0, 35_000.0];
    let clean_base = diff(base.clone(), clean, 0.2);
    let clean_narrow = diff(narrow.clone(), clean, 0.2);
    let images_base = diff(base.clone(), images, 0.2);
    let images_narrow = diff(narrow, images, 0.2);
    let leakage = diff(base.clone(), images, 0.02);
    let single = measure(base, |t| 0.2 * sine(t, images[0]), [1_000.0]).1;
    let clean_change = db(clean_narrow[0].norm() / clean_base[0].norm());
    let image_change = db(images_narrow[0].norm() / images_base[0].norm());
    println!("clean IM {clean_change:.2} dB, leaked image IM {image_change:.2} dB");
    assert!(clean_change.abs() < 2.0);
    assert!(image_change < clean_change - 3.0);
    assert!(images_base[0].norm() > 100.0 * single[0].norm());
    assert!((db(leakage[0].norm() / images_base[0].norm()) + 40.0).abs() < 1.5);
}

#[test]
fn drive_and_grid_current_load_the_jack_and_recover() {
    let load = speaker();
    let base = amp(LINE, SET, &load);
    let no_current = amp(
        LINE,
        SeTriodeCircuit {
            grid: audivane_protocol::circuit::GridNetwork {
                grid_current: false,
                ..SET.grid
            },
            ..SET
        },
        &load,
    );
    let more_drive = amp(
        LineStageCircuit {
            drive_v: LINE.drive_v * 2.0,
            ..LINE
        },
        SET,
        &load,
    );
    let (quiet, _) = measure(base.clone(), |t| 0.001 * sine(t, 1000.0), [1000.0]);
    let (twice, _) = measure(more_drive, |t| 0.001 * sine(t, 1000.0), [1000.0]);
    assert!((twice[0][JACK].norm() / quiet[0][JACK].norm() - 2.0).abs() < 0.01);
    let (loud, _) = measure(base.clone(), |t| 5.0 * sine(t, 1000.0), [1000.0]);
    let (unloaded, _) = measure(no_current, |t| 5.0 * sine(t, 1000.0), [1000.0]);
    assert!((unloaded[0][JACK] - loud[0][JACK]).norm() > 0.05);
    assert!(loud[0][OUT].norm() < 5_000.0 * quiet[0][OUT].norm() * 0.75);
    let mut driven = base.clone();
    let mut control = base;
    let cap = driven.iter_cap();
    let mut first = 0.0f64;
    let mut last = 0.0f64;
    for i in 0..2 * RATE as usize {
        let t = i as f64 / RATE;
        let tone = sine(t, 1000.0);
        let x = if t < 0.2 { 5.0 * tone } else { 0.01 * tone };
        let y = driven.tick(x, 1, cap, cap * 3).0.unwrap();
        let fresh = control.tick(0.01 * tone, 1, cap, cap * 3).0.unwrap();
        if (0.2..0.25).contains(&t) {
            first = first.max((y - fresh).abs());
        }
        if t > 1.8 {
            last = last.max((y - fresh).abs());
        }
    }
    assert!(first > 0.01);
    assert!(last < 0.001, "{last}");
}

fn mixed_config() -> HarmonicsConfig {
    let front = HarmonicsDevice::fitted_line(
        "front",
        ["tape_studio", "triode"]
            .map(|id| harmonics_preset(id).unwrap().to_layer())
            .to_vec(),
    );
    let preamp = HarmonicsDevice::with_circuit(
        "preamp",
        HarmonicsCircuitModel {
            model: CircuitModel::LineStage(LINE),
            solver_rate: CircuitSolverRate::Standard,
            input_network: None,
        },
        HARMONICS_LINE_PEAK_V,
    );
    let mut power = HarmonicsDevice::with_circuit(
        "power",
        HarmonicsCircuitModel {
            model: CircuitModel::SeTriode(SET),
            solver_rate: CircuitSolverRate::Standard,
            input_network: None,
        },
        8.0,
    );
    power.inputs[0].impedance = LoadRef::Resistor {
        ohm: SeInputNetwork::default().leak_kohm * 1e3,
    };
    let load = HarmonicsInputJack {
        level: HarmonicsJackLevel::Speaker,
        impedance: speaker(),
        nominal_peak_v: 8.0,
        ..HarmonicsInputJack::line()
    };
    HarmonicsConfig::linear(vec![front, preamp, power], load, HARMONICS_LINE_PEAK_V)
}

fn bare_connected_config() -> HarmonicsConfig {
    let preamp = HarmonicsDevice::with_circuit(
        "preamp",
        HarmonicsCircuitModel {
            model: CircuitModel::LineStage(LINE),
            solver_rate: CircuitSolverRate::Standard,
            input_network: None,
        },
        HARMONICS_LINE_PEAK_V,
    );
    let mut power = HarmonicsDevice::with_circuit(
        "power",
        HarmonicsCircuitModel {
            model: CircuitModel::SeTriode(SET),
            solver_rate: CircuitSolverRate::Standard,
            input_network: None,
        },
        8.0,
    );
    power.inputs[0].impedance = LoadRef::Resistor {
        ohm: SeInputNetwork::default().leak_kohm * 1e3,
    };
    let load = HarmonicsInputJack {
        level: HarmonicsJackLevel::Speaker,
        impedance: speaker(),
        nominal_peak_v: 8.0,
        ..HarmonicsInputJack::line()
    };
    HarmonicsConfig::linear(vec![preamp, power], load, HARMONICS_LINE_PEAK_V)
}

#[test]
fn calibrated_attached_set_outputs_speaker_volts() {
    let config = bare_connected_config();
    let t = SET.transformer;
    let turns = ((t.plate_load_ohm - t.primary_ohm) / (t.nominal_ohm + t.secondary_ohm)).sqrt();
    let mut raw = amp(LINE, SET, &speaker());
    super::super::super::tests::calibration::check_set_speaker_tap(
        config,
        raw.in_scale,
        turns,
        |x| {
            let cap = raw.iter_cap();
            assert!(raw.tick(x, 1, cap, 3 * cap).0.is_some());
            raw.voltages()[OUT]
        },
    );
}

#[test]
fn mixed_playback_and_state_use_the_connected_amp() {
    use crate::harmonics::Harmonics;
    let config = mixed_config();
    let front_cfg = HarmonicsConfig::linear(
        vec![HarmonicsDevice::fitted_line(
            "front",
            ["tape_studio", "triode"]
                .map(|id| harmonics_preset(id).unwrap().to_layer())
                .to_vec(),
        )],
        HarmonicsInputJack::line(),
        HARMONICS_LINE_PEAK_V,
    );
    let bare = bare_connected_config();
    let mut front = Harmonics::try_new(&front_cfg, 48_000.0, 1).unwrap();
    let mut amp = Harmonics::try_new(&bare, 48_000.0, 1).unwrap();
    let mut stage = Harmonics::try_new(&config, 48_000.0, 2).unwrap();
    assert_eq!(
        stage.latency_frames(),
        front.latency_frames() + amp.latency_frames()
    );
    let [left, right] = [0.35, 0.8]
        .map(|a| std::array::from_fn::<_, 2048, _>(|i| a * sine(i as f64 / 48_000.0, 961.0)));
    let mut expected = left;
    front.process(&mut [&mut expected]);
    amp.process(&mut [&mut expected]);
    let (mut l, mut r) = (left, right);
    stage.process(&mut [&mut l[..320], &mut r[..320]]);
    let mut split = stage.clone().split_channels();
    stage.process(&mut [&mut l[320..], &mut r[320..]]);
    assert_eq!(l, expected);
    assert_ne!(l, r);
    for (channel, (input, expected)) in split.iter_mut().zip([(left, l), (right, r)]) {
        let mut y = input;
        channel.process(&mut [&mut y[320..]]);
        assert_eq!(y[320..], expected[320..]);
        channel.reset();
        let mut y = input;
        channel.process(&mut [&mut y]);
        assert_eq!(y, expected);
    }
    let mut edited = config.clone();
    let HarmonicsDeviceKind::Amplifier(power_amp) = &mut edited
        .devices
        .iter_mut()
        .find(|d| d.id == "power")
        .unwrap()
        .kind
    else {
        unreachable!()
    };
    power_amp.circuit.as_mut().unwrap().input_network = Some(SeInputNetwork {
        cap_uf: 0.01,
        ..Default::default()
    });
    let mut edited = Harmonics::try_new(&edited, 48_000.0, 1).unwrap();
    let mut y = left;
    edited.process(&mut [&mut y]);
    assert_ne!(y, l);

    let detached = HarmonicsConfig::linear(
        vec![
            HarmonicsDevice::fitted_line(
                "front",
                ["tape_studio", "triode"]
                    .map(|id| harmonics_preset(id).unwrap().to_layer())
                    .to_vec(),
            ),
            HarmonicsDevice::with_circuit(
                "power",
                HarmonicsCircuitModel {
                    model: CircuitModel::SeTriode(SET),
                    solver_rate: CircuitSolverRate::Standard,
                    input_network: None,
                },
                8.0,
            ),
        ],
        HarmonicsInputJack {
            level: HarmonicsJackLevel::Speaker,
            impedance: speaker(),
            nominal_peak_v: 8.0,
            ..HarmonicsInputJack::line()
        },
        HARMONICS_LINE_PEAK_V,
    );
    let mut detached = Harmonics::try_new(&detached, 48_000.0, 1).unwrap();
    let mut y = left;
    detached.process(&mut [&mut y]);
    assert_ne!(y, l);
}

#[test]
fn coupled_retry_and_direct_coupled_variant_preserve_state() {
    super::check_partial_substep(amp(LINE, SET, &speaker()));
    for model in [
        SE_TRIODE_CANCEL,
        SeTriodeCircuit {
            bias: audivane_protocol::circuit::CircuitBias::Cathode,
            ..SET
        },
    ] {
        let mut alternate = amp(LINE, model, &speaker());
        let rest = alternate.snapshot();
        let cap = alternate.iter_cap();
        let samples = |amp: &mut Amp| {
            std::array::from_fn::<_, 512, _>(|i| {
                amp.tick(0.1 * (i as f64 * 0.12).sin(), 1, cap, 3 * cap)
                    .0
                    .unwrap()
            })
        };
        let first = samples(&mut alternate);
        let _ = samples(&mut alternate);
        alternate.restore(&rest);
        assert_eq!(first, samples(&mut alternate));
        let mut different_standalone_drive = amp(
            LINE,
            SeTriodeCircuit {
                drive_v: 9.0,
                ..model
            },
            &speaker(),
        );
        assert_eq!(first, samples(&mut different_standalone_drive));
    }
}
