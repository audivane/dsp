//! Contract tests for `M`: the Jacobian, charge conservation, polarity,
//! the builder's rejections and the push-pull follower against its
//! matched-law ngspice reference.

use super::fixtures;
use super::{Mosfet, MosfetModel};
use crate::harmonics::circuit::custom::deck::{DeckBuilder, OutputLevel};
use crate::harmonics::circuit::custom::model::Model;
use crate::harmonics::circuit::custom::{Reject, TerminalLoad, admit};
use crate::harmonics::circuit::solver::dk::{Integrator, StepCtx};
use std::f64::consts::TAU;

const MODELS: [MosfetModel; 2] = [MosfetModel::ClassAN, MosfetModel::ClassAP];

fn ctxs() -> [StepCtx; 3] {
    [
        StepCtx {
            h: 1.0 / 192e3,
            integ: Integrator::Trapezoidal,
        },
        StepCtx {
            h: 1.0 / 768e3,
            integ: Integrator::Trapezoidal,
        },
        StepCtx {
            h: 1e-3,
            integ: Integrator::BackwardEuler,
        },
    ]
}

/// Analytic port Jacobian against central differences over the operating
/// range: cutoff and subthreshold, saturation, the triode region, reverse
/// channel voltage (body diode), both gate clamp knees and the depletion
/// charge's kink, with a nonzero charge history.
#[test]
fn the_jacobian_matches_central_differences() {
    let vds = [-1.5, -0.62, -0.2, 0.0, 0.3, 2.0, 8.0, 19.8, 45.0];
    let vgs = [-16.0, -15.02, -3.0, 0.0, 3.8, 4.4, 6.0, 12.0, 14.98, 16.0];
    for model in MODELS {
        let m = Mosfet::new(model);
        for ctx in ctxs() {
            let mut state = [0.0; 4];
            m.commit(ctx, &[5.0, 4.5], &[0.0; 2], &mut state);
            m.commit(ctx, &[4.0, 4.6], &[0.0; 2], &mut state);
            for &d in &vds {
                for &g in &vgs {
                    let v = [d, g];
                    let (mut i, mut jd, mut jo) = ([0.0; 2], [0.0; 2], [0.0; 2]);
                    m.eval(ctx, &v, &state, &mut i, &mut jd, &mut jo);
                    let mut c = [0.0; 2];
                    m.eval_currents(ctx, &v, &state, &mut c);
                    assert_eq!(i, c, "{model:?} currents at {v:?}");
                    // J[r][c]: the diagonal, then (0, 1) and (1, 0).
                    let analytic = [[jd[0], jo[0]], [jo[1], jd[1]]];
                    for col in 0..2 {
                        let e = 1e-6;
                        let (mut vp, mut vm) = (v, v);
                        vp[col] += e;
                        vm[col] -= e;
                        let (mut ip, mut im) = ([0.0; 2], [0.0; 2]);
                        m.eval_currents(ctx, &vp, &state, &mut ip);
                        m.eval_currents(ctx, &vm, &state, &mut im);
                        for row in 0..2 {
                            let fd = (ip[row] - im[row]) / (2.0 * e);
                            let a = analytic[row][col];
                            let tol = 1e-5 * a.abs().max(fd.abs()) + 2e-6 * (1.0 + i[row].abs());
                            assert!(
                                (fd - a).abs() <= tol,
                                "{model:?} {:?} d i{row} / d v{col} at {v:?}: {a} vs {fd}",
                                ctx.integ
                            );
                        }
                    }
                }
            }
        }
    }
}

/// The gate's charge is conserved: along a closed path of port voltages
/// that keeps the gate clamp off, the charge into the gate port sums to
/// zero (the depletion gate-drain charge is a charge, not a capacitance
/// times a slope), under both integrators.
#[test]
fn gate_charge_is_conserved_on_a_closed_path() {
    for model in MODELS {
        let m = Mosfet::new(model);
        for ctx in ctxs() {
            let n = 400;
            let at = |k: usize| {
                let p = TAU * k as f64 / n as f64;
                [8.0 + 7.5 * p.sin(), 4.5 + 3.0 * (2.0 * p).cos()]
            };
            let mut state = [0.0; 4];
            m.commit(ctx, &at(0), &[0.0; 2], &mut state);
            // A first cycle settles the trapezoid's current history.
            for k in 1..=n {
                m.commit(ctx, &at(k), &[0.0; 2], &mut state);
            }
            let (mut charge, mut swing) = (0.0, 0.0f64);
            let mut prev = state[3] - state[1];
            for k in 1..=n {
                let mut i = [0.0; 2];
                m.eval_currents(ctx, &at(k), &state, &mut i);
                let gate = i[1];
                charge += match ctx.integ {
                    Integrator::Trapezoidal => 0.5 * ctx.h * (gate + prev),
                    Integrator::BackwardEuler => ctx.h * gate,
                };
                swing = swing.max(gate.abs() * ctx.h);
                prev = gate;
                m.commit(ctx, &at(k), &[0.0; 2], &mut state);
            }
            assert!(swing > 1e-12, "{model:?}: the path moves charge");
            assert!(
                charge.abs() < 1e-20,
                "{model:?} {:?}: {charge:e} C",
                ctx.integ
            );
        }
    }
}

/// A part driven past its dissipation at rest is rejected by the gate with
/// its reason.
#[test]
fn the_gate_rejects_an_overdissipating_mosfet() {
    let mut d = DeckBuilder::new();
    d.set_input("in", 10e3, 1.0).unwrap();
    d.set_output("out", OutputLevel::Speaker, 1.0).unwrap();
    d.voltage("vr", "vr", "0", 100.0).unwrap();
    d.voltage("vb", "g", "in", 8.0).unwrap();
    d.mosfet("m1", "vr", "g", "s", MosfetModel::ClassAN)
        .unwrap();
    d.resistor("rs", "s", "0", 1.0).unwrap();
    d.capacitor("c1", "s", "out", 1e-3).unwrap();
    let r = admit(&d.finish().unwrap(), &TerminalLoad::Resistor(8.0), 192e3);
    assert!(
        matches!(&r, Err(Reject::Rating { part, reason }) if part == "m1" && reason.contains("W")),
        "{:?}",
        r.err()
    );
}

/// The push-pull follower at its -0.5 dB compression crossing (1 kHz,
/// 22.8986 V peak at the input, 8 ohm) against the matched-law ngspice
/// reference (`pp-8r`, level `p0`, fine step): gain within 0.1 dB, H2 to H5
/// within 1 dB with the same sign relative to H1, at 176.4 and 192 kHz.
#[test]
fn the_push_pull_follower_matches_its_ngspice_reference() {
    const VC: f64 = 22.898_569_888_419_77;
    const GAIN_DB: f64 = -0.803_075_486_581_7;
    // H2..H5 over |H1|, phases normalized by n arg H1 (sine reference).
    const H: [(f64, f64); 4] = [
        (4.236_326_149_770e-6, 4.934_923_852_911e-4),
        (4.517_773_983_726e-2, 4.073_289_126_562e-4),
        (-1.274_618_569_722e-8, -1.468_232_989_293e-4),
        (-2.469_396_022_061e-2, 1.108_435_805_783e-4),
    ];
    use crate::Complex64;
    let deck = fixtures::push_pull().unwrap();
    for rate in [176_400.0, 192_000.0] {
        let mut lane = admit(&deck, &TerminalLoad::Resistor(8.0), rate)
            .unwrap()
            .lane();
        let w = TAU * 1000.0 / rate;
        let (skip, n) = ((0.02 * rate) as usize, (0.02 * rate) as usize);
        let mut y = Vec::with_capacity(n);
        for t in 0..skip + n {
            let out = lane.tick(VC * (w * t as f64).sin()).out.expect("solves");
            if t >= skip {
                y.push(out);
            }
        }
        assert_eq!(lane.stats.failed + lane.stats.skipped, 0);
        let h: Vec<Complex64> = (1..=5)
            .map(|k| {
                let s: Complex64 = y
                    .iter()
                    .enumerate()
                    .map(|(i, &v)| {
                        v * Complex64::from_polar(1.0, -(k as f64) * w * (skip + i) as f64)
                    })
                    .sum();
                Complex64::new(0.0, 2.0 / n as f64) * s
            })
            .collect();
        let db = |x: f64| 20.0 * x.log10();
        let gain = db(h[0].norm() / VC);
        assert!(
            (gain - GAIN_DB).abs() <= 0.1,
            "{rate}: gain {gain} vs {GAIN_DB}"
        );
        for (j, &(re, im)) in H.iter().enumerate() {
            let k = j + 2;
            let a = h[k - 1] * Complex64::from_polar(1.0, -(k as f64) * h[0].arg()) / h[0].norm();
            let r = Complex64::new(re, im);
            let d = db(a.norm() / r.norm());
            assert!(d.abs() <= 1.0, "{rate}: H{k} {d:.3} dB");
            assert!(a.re * r.re + a.im * r.im > 0.0, "{rate}: H{k} sign");
        }
    }
}
