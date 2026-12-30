//! Contract tests for the `Q` adapter: slopes, charge, builder and gate.

use super::{Bjt, BjtModel, fixtures};
use crate::harmonics::circuit::custom::deck::{DeckBuilder, OutputLevel};
use crate::harmonics::circuit::custom::model::Model;
use crate::harmonics::circuit::custom::{Reject, TerminalLoad, admit};
use crate::harmonics::circuit::solver::dk::{Integrator, StepCtx};
use std::sync::Arc;

const CTX: StepCtx = StepCtx {
    h: 1.0 / 192_000.0,
    integ: Integrator::Trapezoidal,
};

/// Junction voltages (NPN frame) across cut-off, BE avalanche, the
/// active region, saturation, high injection and the linear continuation.
/// Not at 0 V base-collector, where the Early factor has its kink.
const BE: [f64; 10] = [-6.0, -4.5, -1.0, 0.0, 0.3, 0.6, 0.7, 0.8, 0.95, 1.2];
const BC: [f64; 8] = [-40.0, -5.0, -0.5, 0.05, 0.4, 0.6, 0.75, 1.1];

#[test]
fn port_slopes_match_finite_differences_for_every_model() {
    for model in BjtModel::ALL {
        let q = Bjt::new(model);
        let s = if model.pnp() { -1.0 } else { 1.0 };
        for be in BE {
            for bc in BC {
                // Port voltages in the part's own polarity, the committed
                // charges from a nearby point.
                let v = [s * be, s * bc];
                let [qe, qc] = q.charges(&[s * (be - 0.01), s * (bc + 0.02)]);
                let state = [qe, qc, 1e-3, -2e-3];
                let (mut i, mut jd, mut jo) = ([0.0; 2], [0.0; 2], [0.0; 2]);
                q.eval(CTX, &v, &state, &mut i, &mut jd, &mut jo);
                let mut only = [0.0; 2];
                q.eval_currents(CTX, &v, &state, &mut only);
                assert_eq!(i, only, "{model:?} {be} {bc}");
                // [di0/dv0, di0/dv1, di1/dv0, di1/dv1] from the stamps.
                let analytic = [jd[0], jo[0], jo[1], jd[1]];
                let at = |v: [f64; 2]| {
                    let mut i = [0.0; 2];
                    q.eval_currents(CTX, &v, &state, &mut i);
                    i
                };
                let h = 1e-7;
                let mut numeric = [0.0; 4];
                for col in 0..2 {
                    let (mut up, mut down) = (v, v);
                    up[col] += h;
                    down[col] -= h;
                    let (a, b) = (at(up), at(down));
                    for row in 0..2 {
                        numeric[2 * row + col] = (a[row] - b[row]) / (2.0 * h);
                    }
                }
                // Central differences cancel the junction currents.
                let scale = analytic.iter().fold(0.0f64, |m, x| m.max(x.abs()));
                for (k, (a, n)) in analytic.iter().zip(numeric).enumerate() {
                    assert!(
                        (a - n).abs() <= 1e-5 * n.abs() + 1e-7 * scale + 1e-12,
                        "{model:?} be {be} bc {bc} entry {k}: {a:e} vs {n:e}"
                    );
                }
            }
        }
    }
}

/// The charge each port delivers over a trajectory is exactly the change
/// of the junction's stored charge (the theta method telescopes:
/// `h (THETA i_n + (1 - THETA) i_(n-1)) = q_n - q_(n-1)`), and the stored
/// charge current is the one the port carried.
#[test]
fn junction_charge_is_conserved_over_a_trajectory() {
    let static_ctx = StepCtx {
        h: f64::INFINITY,
        integ: Integrator::BackwardEuler,
    };
    let th = super::THETA;
    for model in BjtModel::ALL {
        let q = Bjt::new(model);
        let s = if model.pnp() { -1.0 } else { 1.0 };
        // Into saturation and back to cut-off at 5 kHz.
        let v = |t: usize| {
            let x = (std::f64::consts::TAU * 5e3 * t as f64 * CTX.h).sin();
            [s * (0.35 + 0.45 * x), s * (-3.0 + 3.7 * x)]
        };
        let [qe, qc] = q.charges(&v(0));
        let mut state = [qe, qc, 0.0, 0.0];
        let start = state;
        let mut delivered = [0.0; 2];
        let mut last = [0.0; 2];
        for t in 1..400 {
            let v = v(t);
            let (mut i, mut i0) = ([0.0; 2], [0.0; 2]);
            q.eval_currents(CTX, &v, &state, &mut i);
            q.eval_currents(static_ctx, &v, &state, &mut i0);
            q.commit(CTX, &v, &i, &mut state);
            for k in 0..2 {
                // Back to the NPN frame of the stored charge.
                let now = s * (i[k] - i0[k]);
                let scale = now.abs().max(1e-9);
                assert!(
                    (state[2 + k] - now).abs() <= 1e-6 * scale,
                    "{model:?} {t} {k}"
                );
                delivered[k] += CTX.h * (th * now + (1.0 - th) * last[k]);
                last[k] = now;
            }
        }
        for k in 0..2 {
            let stored = state[k] - start[k];
            assert!(
                (delivered[k] - stored).abs() <= 1e-9 * stored.abs().max(1e-15),
                "{model:?} port {k}: {:e} delivered, {:e} stored",
                delivered[k],
                stored
            );
        }
    }
}

#[test]
fn the_gate_rejects_an_overdissipating_transistor() {
    // A small-signal NPN, base tied to collector through 10 ohm, fed from
    // 12 V: through 470 ohm about 24 mA (17 mW), through 12 ohm about
    // 0.9 A (0.8 W, above the 0.625 W rating).
    for (ohm, ok) in [(470.0, true), (12.0, false)] {
        let mut d = DeckBuilder::new();
        d.set_input("in", 10e3, 0.1).unwrap();
        d.set_output("out", OutputLevel::Line, 1.0).unwrap();
        d.voltage("vcc", "vcc", "0", 12.0).unwrap();
        d.resistor("r1", "vcc", "c", ohm).unwrap();
        d.resistor("r2", "c", "b", 10.0).unwrap();
        d.device("q1", &["c", "b", "0"], Arc::new(Bjt::new(BjtModel::SmallN)))
            .unwrap();
        d.resistor("r3", "in", "x", 1e3).unwrap();
        d.capacitor("c1", "x", "c", 1e-6).unwrap();
        d.capacitor("c2", "c", "out", 1e-6).unwrap();
        let r = admit(&d.finish().unwrap(), &TerminalLoad::Resistor(47e3), 192e3);
        match (ok, r) {
            (true, r) => assert!(!matches!(r, Err(Reject::Rating { .. })), "{:?}", r.err()),
            (false, r) => assert!(
                matches!(&r, Err(Reject::Rating { part, reason }) if part == "q1" && reason.contains("dissipates")),
                "{:?}",
                r.err()
            ),
        }
    }
}

/// The small_p stage at its -0.5 dB crossing against the matched-law
/// ngspice 47 reference (fine step, `spice-ce-p-47k.csv`, level `p0`): gain
/// within 0.1 dB, H2 to H5 within 1 dB with their sign, at 192 kHz.
#[test]
fn the_pnp_stage_matches_the_spice_reference_at_its_crossing() {
    use crate::Complex64;
    const VC: f64 = 0.4495911297582663;
    const GAIN_DB: f64 = 26.984462698133356;
    // H2..H5 over |H1|, phase normalized to n phi1.
    const H: [(f64, f64); 4] = [
        (0.0007888993338232903, -0.03844552131763617),
        (0.028524865350744416, 0.0003854886926016072),
        (0.0006331635161743102, 0.003083576487455135),
        (-0.010231065421962218, -4.834041809533158e-05),
    ];
    let rate = 192_000.0;
    let deck = fixtures::common_emitter(true).unwrap();
    let a = admit(&deck, &TerminalLoad::Resistor(47e3), rate).unwrap();
    let mut lane = a.lane();
    let (settle, window) = ((0.3 * rate) as usize, (0.02 * rate) as usize);
    let w = std::f64::consts::TAU * 1e3 / rate;
    let y: Vec<f64> = (0..settle + window)
        .map(|t| lane.tick(VC * (w * t as f64).sin()).out.unwrap())
        .skip(settle)
        .collect();
    assert_eq!(lane.stats.failed + lane.stats.skipped, 0);
    // Detrended phasors against the sine reference, as the runner.
    let n = y.len() as f64;
    let mid = (n - 1.0) / 2.0;
    let mean = y.iter().sum::<f64>() / n;
    let (sxy, sxx) = y.iter().enumerate().fold((0.0, 0.0), |(a, b), (i, &v)| {
        let x = i as f64 - mid;
        (a + x * (v - mean), b + x * x)
    });
    let h: Vec<Complex64> = (1..=5)
        .map(|k| {
            let s: Complex64 = y
                .iter()
                .enumerate()
                .map(|(i, &v)| {
                    let r = v - mean - sxy / sxx * (i as f64 - mid);
                    r * Complex64::from_polar(1.0, -(k as f64) * w * (settle + i) as f64)
                })
                .sum();
            2.0 * s / n * Complex64::new(0.0, 1.0)
        })
        .collect();
    let gain = 20.0 * (h[0].norm() / VC).log10();
    assert!((gain - GAIN_DB).abs() <= 0.1, "gain {gain} vs {GAIN_DB}");
    for (k, &(re, im)) in H.iter().enumerate() {
        let n = k + 2;
        let ours = h[k + 1] * Complex64::from_polar(1.0, -(n as f64) * h[0].arg()) / h[0].norm();
        let reference = Complex64::new(re, im);
        let d = 20.0 * (ours.norm() / reference.norm()).log10();
        println!("H{n}: {d:+.3} dB");
        assert!(d.abs() <= 1.0, "H{n} {d} dB");
        assert!(
            ours.re * reference.re + ours.im * reference.im > 0.0,
            "H{n} sign"
        );
    }
}
