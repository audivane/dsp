//! Contract tests for the `pp_pentode` part: its Jacobian against finite
//! differences, the custom deck against the stock amplifier's nominal idle,
//! both fixtures through the gate, and the builder's rejections.

use super::*;
use crate::harmonics::circuit::custom::{TerminalLoad, admit};
use crate::harmonics::circuit::solver::dk::Integrator;

const CTX: StepCtx = StepCtx {
    h: 1.0 / 192_000.0,
    integ: Integrator::Trapezoidal,
};

fn eval(v: [f64; 3]) -> ([f64; 3], [f64; 3], [f64; 4]) {
    let (mut i, mut jd, mut jo) = ([0.0; 3], [0.0; 3], [0.0; 4]);
    Pentode.eval(CTX, &v, &[], &mut i, &mut jd, &mut jo);
    (i, jd, jo)
}

/// Every analytic slope against a central difference, over grid -80 to
/// +12 V, plate -30 to 700 V and screen -10 to 480 V (both polarities of
/// every port), away from the laws' deliberate slope breaks (grid and
/// plate at 0 V, screen at 1 V).
#[test]
fn the_jacobian_matches_finite_differences() {
    let grids = [-80.0, -45.0, -30.0, -12.5, -3.0, -0.4, 0.3, 2.0, 12.0];
    let plates = [
        -30.0, -3.0, -0.6, 0.7, 4.0, 15.0, 37.0, 74.5, 160.0, 420.0, 700.0,
    ];
    let screens = [-10.0, 0.4, 3.0, 40.0, 150.0, 280.0, 480.0];
    let mut checked = 0;
    for &vg in &grids {
        for &vp in &plates {
            for &vs in &screens {
                let v = [vg, vp, vs];
                let (i, jd, jo) = eval(v);
                assert!(i.iter().all(|x| x.is_finite()), "{v:?}");
                // Analytic d i[row] / d v[col].
                let slope = |row: usize, col: usize| -> f64 {
                    if row == col {
                        return jd[row];
                    }
                    match (row, col) {
                        (PLATE, GRID) => jo[0],
                        (PLATE, SCREEN) => jo[1],
                        (SCREEN, GRID) => jo[2],
                        (SCREEN, PLATE) => jo[3],
                        _ => 0.0,
                    }
                };
                for col in 0..3 {
                    let h = 1e-6 * v[col].abs().max(1.0);
                    let (mut a, mut b) = (v, v);
                    a[col] += h;
                    b[col] -= h;
                    let (ia, ib) = (eval(a).0, eval(b).0);
                    for row in 0..3 {
                        let fd = (ia[row] - ib[row]) / (2.0 * h);
                        let an = slope(row, col);
                        // The space current's 1.35 power comes from a
                        // table: allow its interpolation error.
                        let scale = i[row].abs() / v[col].abs().max(1.0);
                        let tol = 1e-5 * an.abs().max(fd.abs()) + 1e-6 * scale + 1e-12;
                        assert!(
                            (fd - an).abs() <= tol,
                            "d i{row} / d v{col} at {v:?}: analytic {an:e}, difference {fd:e}"
                        );
                        checked += 1;
                    }
                }
            }
        }
    }
    assert_eq!(checked, grids.len() * plates.len() * screens.len() * 9);
}

/// Both fixtures pass the gate at both rate families with no failed or
/// half-step ticks, and run a clipped 1 kHz tone without a failed tick.
#[test]
fn the_fixtures_pass_the_gate_and_clip_cleanly() {
    let cases = [
        ("se_resistive", se_resistive().unwrap(), 100e3, 6.0),
        ("se_choke", se_choke().unwrap(), 5e3, 40.0),
    ];
    for (name, deck, ohm, peak) in cases {
        for rate in [176_400.0, 192_000.0] {
            let admitted = admit(&deck, &TerminalLoad::Resistor(ohm), rate)
                .unwrap_or_else(|e| panic!("{name} at {rate}: {e}"));
            let (v, i) = admitted.compiled.operating_point();
            println!("{name} {rate}: v {v:?} i {i:?} {:?}", admitted.reports);
            for report in &admitted.reports {
                assert_eq!(report.stats.failed + report.stats.skipped, 0, "{name}");
            }
            let mut lane = admitted.lane();
            let w = std::f64::consts::TAU * 1000.0 / rate;
            for t in 0..(0.05 * rate) as usize {
                let tick = lane.tick(peak * (w * t as f64).sin());
                assert!(tick.out.is_some(), "{name} at {rate}: {tick:?} at {t}");
            }
            assert_eq!(lane.stats.failed + lane.stats.skipped, 0, "{name}");
        }
    }
}
