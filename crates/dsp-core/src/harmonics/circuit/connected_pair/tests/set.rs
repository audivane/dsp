use super::super::*;
use crate::Complex64 as Z;
use crate::harmonics::circuit::HarmonicsCircuit;
use audivane_protocol::circuit::{
    LINE_STAGE_REFERENCE as LINE, SE_TRIODE_REFERENCE as SET, SeInputNetwork,
};
use audivane_protocol::{CircuitModel, CircuitSolverRate, ImpedanceCurve, ImpedancePoint, LoadRef};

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
