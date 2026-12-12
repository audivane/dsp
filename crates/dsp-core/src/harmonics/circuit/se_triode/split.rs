//! SET solvers for a prescribed B+. For fixed bias with the rail outside the
//! audio solve, both grids and the driver plate can be solved before the
//! transformer and power plate. Grid current still loads the driver and
//! the driver supply still goes out of compliance.

use super::{Devices, P_CCS, P_GD, P_GP, P_LM, P_PD, P_PP};
use crate::harmonics::circuit::devices::MAXOFF;
use crate::harmonics::circuit::solver::dk::{Dk, MAXK, dense_step};

pub(super) const PLATE_GRID: &[(usize, usize)] = &[(P_PD, P_GD), (P_PP, P_GP)];

#[inline]
pub(super) fn solve(
    dk: &mut Dk,
    u: &[f64],
    dev: &mut Devices,
    out: &mut [f64],
    limit: usize,
) -> (usize, bool) {
    if dev.ccs.is_some() {
        dk.solve_with_linear_step::<_, 6, 0>(u, dev, out, limit, step)
    } else {
        dk.solve_with_linear_step::<_, 5, 0>(u, dev, out, limit, step)
    }
}

#[inline]
fn step<const N: usize>(
    k: &[[f64; MAXK]; MAXK],
    jd: &[f64; MAXK],
    jo: &[f64; MAXOFF],
    r: &mut [f64; N],
) -> bool {
    // J = K J_device - I. The driver grid is isolated by its fixed
    // cathode. For a CCS, dV_ccs + dV_pd is prescribed by the ideal rail.
    let gd = r[P_GD] / (k[P_GD][P_GD] * jd[P_GD] - 1.0);
    let ccs = if N == 6 { -(r[P_PD] + r[P_CCS]) } else { 0.0 };
    let driver_slope = |q| {
        let row: &[f64; MAXK] = &k[q];
        row[P_PD] * jd[P_PD] - row[P_CCS] * jd[P_CCS]
    };
    let driver_residual = |q| {
        let row: &[f64; MAXK] = &k[q];
        r[q] - row[P_PD] * jo[0] * gd - row[P_CCS] * jd[P_CCS] * ccs
    };
    let Some((pd, gp)) = solve_two(
        driver_slope(P_PD) - 1.0,
        k[P_PD][P_GP] * jd[P_GP],
        driver_slope(P_GP),
        k[P_GP][P_GP] * jd[P_GP] - 1.0,
        driver_residual(P_PD),
        driver_residual(P_GP),
    ) else {
        return false;
    };
    let Some((pp, lm)) = solve_two(
        k[P_PP][P_PP] * jd[P_PP] - 1.0,
        k[P_PP][P_LM] * jd[P_LM],
        k[P_LM][P_PP] * jd[P_PP],
        k[P_LM][P_LM] * jd[P_LM] - 1.0,
        r[P_PP] - k[P_PP][P_PP] * jo[1] * gp,
        r[P_LM] - k[P_LM][P_PP] * jo[1] * gp,
    ) else {
        return false;
    };
    r[..5].copy_from_slice(&[gd, pd, gp, pp, lm]);
    if N == 6 {
        r[P_CCS] = ccs - pd;
    }
    true
}

#[inline]
pub(super) fn solve_cathode(
    dk: &mut Dk,
    u: &[f64],
    dev: &mut Devices,
    out: &mut [f64],
    limit: usize,
) -> (usize, bool) {
    dk.solve_with_linear_step::<_, 5, 0>(u, dev, out, limit, cathode_step)
}

#[inline]
fn cathode_step(
    k: &[[f64; MAXK]; MAXK],
    jd: &[f64; MAXK],
    jo: &[f64; MAXOFF],
    r: &mut [f64; 5],
) -> bool {
    if jd[P_GD] == 0.0
        && jd[P_GP] == 0.0
        && let Some(di) = cathode_currents(k, jd, jo, r)
    {
        for (q, value) in r.iter_mut().enumerate() {
            let row = &k[q];
            *value = row[P_PD] * di[0] + row[P_PP] * di[1] + row[P_LM] * di[2] - *value;
        }
        true
    } else {
        dense_step(k, jd, jo, r, PLATE_GRID)
    }
}

#[inline]
fn cathode_currents(
    k: &[[f64; MAXK]; MAXK],
    jd: &[f64; MAXK],
    jo: &[f64; MAXOFF],
    r: &[f64; 5],
) -> Option<[f64; 3]> {
    // Solve (J_device K - I) di = J_device r for the two plate
    // currents and magnetising current, then recover dv = K di - r.
    // The prescribed rail and nonconducting power grid leave no path
    // from the power stage back to the driver.
    debug_assert!(k[P_PD][P_PP] == 0.0 && k[P_PD][P_LM] == 0.0);
    debug_assert!(k[P_GD][P_PP] == 0.0 && k[P_GD][P_LM] == 0.0);
    let driver = jd[P_PD] * k[P_PD][P_PD] + jo[0] * k[P_GD][P_PD] - 1.0;
    if driver.abs() <= 1e-12 || !driver.is_finite() {
        return None;
    }
    let pd = (jd[P_PD] * r[P_PD] + jo[0] * r[P_GD]) / driver;
    let power = |p| jd[P_PP] * k[P_PP][p] + jo[1] * k[P_GP][p];
    let magnetising = |p| jd[P_LM] * k[P_LM][p];
    let (a, b, c, d) = (
        power(P_PP) - 1.0,
        power(P_LM),
        magnetising(P_PP),
        magnetising(P_LM) - 1.0,
    );
    let ad = a * d;
    let bc = b * c;
    let det = ad - bc;
    if det.abs() <= 1e-12 * (ad.abs() + bc.abs()).max(1.0) || !det.is_finite() {
        return None;
    }
    let x = jd[P_PP] * r[P_PP] + jo[1] * r[P_GP] - power(P_PD) * pd;
    let y = jd[P_LM] * r[P_LM] - magnetising(P_PD) * pd;
    let pp = (d * x - b * y) / det;
    let lm = (a * y - c * x) / det;
    Some([pd, pp, lm])
}

#[inline]
fn solve_two(a: f64, b: f64, c: f64, d: f64, x: f64, y: f64) -> Option<(f64, f64)> {
    let det = a * d - b * c;
    (det.abs() > 1e-18 && det.is_finite()).then(|| ((d * x - b * y) / det, (a * y - c * x) / det))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cathode_step_matches_dense_with_and_without_grid_conduction() {
        let mut k = [[0.0; MAXK]; MAXK];
        k[P_GD][P_PD] = -20.0;
        k[P_PD][P_GD] = -20.0;
        k[P_PD][P_PD] = -200.0;
        k[P_GP][P_PD] = -120.0;
        k[P_PD][P_GP] = -120.0;
        k[P_GP][P_PP] = -100.0;
        k[P_PP][P_GP] = -100.0;
        k[P_PP][P_PP] = -500.0;
        k[P_PP][P_LM] = 300.0;
        k[P_LM][P_PP] = 300.0;
        k[P_LM][P_LM] = -400.0;
        let mut jd = [0.0; MAXK];
        jd[P_PD] = 0.001;
        jd[P_PP] = 0.003;
        jd[P_LM] = 0.002;
        let mut jo = [0.0; MAXOFF];
        jo[0] = 0.01;
        jo[1] = 0.02;
        for grid_slope in [0.0, 0.005] {
            jd[P_GP] = grid_slope;
            let mut got = [0.1, 2.0, -0.03, 1.5, -1.0];
            let mut want = got;
            assert!(cathode_step(&k, &jd, &jo, &mut got));
            assert!(dense_step(&k, &jd, &jo, &mut want, PLATE_GRID));
            for (a, b) in got.into_iter().zip(want) {
                if grid_slope == 0.0 {
                    assert!((a - b).abs() < 1e-14, "{a} vs {b}");
                } else {
                    assert_eq!(a, b);
                }
            }
        }
    }

    #[test]
    fn cathode_step_pivots_with_the_dense_solver_near_a_singular_block() {
        let mut k = [[0.0; MAXK]; MAXK];
        k[P_PP][P_PP] = 1.0 - 1e-13;
        let mut jd = [0.0; MAXK];
        jd[P_PP] = 1.0;
        let jo = [0.0; MAXOFF];
        let mut got = [0.1, 2.0, -0.03, 1.5, -1.0];
        let mut want = got;
        assert!(cathode_currents(&k, &jd, &jo, &got).is_none());
        assert!(cathode_step(&k, &jd, &jo, &mut got));
        assert!(dense_step(&k, &jd, &jo, &mut want, PLATE_GRID));
        assert_eq!(got, want);
    }
}
