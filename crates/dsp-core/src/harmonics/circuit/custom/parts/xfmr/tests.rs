//! Contract tests for the output transformer: its Jacobian, the SET
//! fixture against the stock amp, polarity, flux and the wiring rules.

use super::{Transformer, TransformerModel, set_amp};
use crate::harmonics::circuit::custom::deck::{DeckBuilder, OutputLevel};
use crate::harmonics::circuit::custom::model::Model;
use crate::harmonics::circuit::custom::{Reject, TerminalLoad, admit};
use crate::harmonics::circuit::solver::dk::{Integrator, StepCtx};

#[test]
fn the_jacobian_matches_central_differences() {
    let x = Transformer::new(TransformerModel::Se4k8);
    let ls = x.core.lambda_s;
    let rest = x.core.flux_for(x.reference_a);
    for integ in [Integrator::Trapezoidal, Integrator::BackwardEuler] {
        for h in [1.0 / 192e3, 1.0 / 384e3, 1e-3] {
            let ctx = StepCtx { h, integ };
            // Rest, either polarity, the knee and past it (the air line).
            for lam in [0.0, rest, -rest, 0.5 * ls, 0.85 * ls, -0.95 * ls, 1.2 * ls] {
                for (v0, v1) in [(0.0, 0.0), (35.0, -2.0), (-300.0, 14.0), (120.0, 9.0)] {
                    let s = [lam, 0.3 * v0, 0.02, -1.5];
                    let v = [v0, v1];
                    let (mut i, mut jd, mut jo) = ([0.0; 2], [0.0; 4], [0.0; 8]);
                    x.eval(ctx, &v, &s, &mut i, &mut jd, &mut jo);
                    let mut only = [0.0; 2];
                    x.eval_currents(ctx, &v, &s, &mut only);
                    assert_eq!(i, only);
                    // Column c of the 2 x 2 Jacobian by central differences.
                    for c in 0..2 {
                        let e = 1e-4 * (1.0 + v[c].abs());
                        let at = |d: f64| {
                            let mut w = v;
                            w[c] += d;
                            let mut i = [0.0; 2];
                            x.eval_currents(ctx, &w, &s, &mut i);
                            i
                        };
                        let (p, m) = (at(e), at(-e));
                        for r in 0..2 {
                            let fd = (p[r] - m[r]) / (2.0 * e);
                            let an = match (r, c) {
                                (0, 0) => jd[0],
                                (1, 1) => jd[1],
                                (0, 1) => jo[0],
                                _ => jo[1],
                            };
                            let tol = 1e-6 * an.abs().max(fd.abs()) + 1e-9;
                            assert!(
                                (an - fd).abs() <= tol,
                                "{integ:?} h {h} lam {lam} v {v:?}: d{r}/d{c} {an} vs {fd}"
                            );
                        }
                    }
                }
            }
        }
    }
}

/// The core's flux follows the primary voltage exactly: after an
/// overload the flux returns to its rest value, the DC current with it.
#[test]
fn the_flux_returns_to_rest_after_an_overload() {
    let rate = 192_000.0;
    let admitted = admit(&set_amp(false).unwrap(), &TerminalLoad::Resistor(8.0), rate).unwrap();
    let mut lane = admitted.lane();
    let n = lane.state_len();
    let mut rest = vec![0.0; n];
    lane.read_state(&mut rest);
    // The transformer's slots are the bank's only states, at the end.
    let lam = n - 4;
    let w = std::f64::consts::TAU * 30.0 / rate;
    let mut peak = 0.0f64;
    for t in 0..(0.2 * rate) as usize {
        lane.tick(8.0 * (w * t as f64).sin()).out.unwrap();
        let mut s = vec![0.0; n];
        lane.read_state(&mut s);
        peak = peak.max((s[lam] - rest[lam]).abs());
    }
    for _ in 0..(1.5 * rate) as usize {
        lane.tick(0.0).out.unwrap();
    }
    let mut s = vec![0.0; n];
    lane.read_state(&mut s);
    let x = Transformer::new(TransformerModel::Se4k8);
    // Driven well into the core's knee, then back.
    assert!(peak > 0.3 * x.core.lambda_s, "{peak}");
    assert!(
        (s[lam] - rest[lam]).abs() < 1e-5 * x.core.lambda_s,
        "{} vs {}",
        s[lam],
        rest[lam]
    );
    assert_eq!(lane.stats.failed + lane.stats.skipped, 0);
}

/// A primary DC current past 0.8 of the core's saturation flux at rest is
/// refused (the core stays at the reference calibration: about 267 mA
/// there); a moderate one passes.
#[test]
fn the_gate_refuses_a_saturated_core() {
    let deck = |ohm: f64| {
        let mut d = DeckBuilder::new();
        d.set_input("in", 100e3, 1.0).unwrap();
        d.set_output("out", OutputLevel::Speaker, 10.0).unwrap();
        d.voltage("vb", "b", "0", 400.0).unwrap();
        d.resistor("r1", "p", "0", ohm).unwrap();
        d.resistor("r2", "in", "p", 100e3).unwrap();
        d.transformer("x1", "p", "b", "out", "0", TransformerModel::Se4k8)
            .unwrap();
        d.finish().unwrap()
    };
    let load = TerminalLoad::Resistor(8.0);
    let r = admit(&deck(1e3), &load, 192e3);
    assert!(
        matches!(&r, Err(Reject::Rating { part, .. }) if part == "x1"),
        "{:?}",
        r.err()
    );
    admit(&deck(4e3), &load, 192e3).unwrap();
}
