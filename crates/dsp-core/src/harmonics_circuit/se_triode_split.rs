//! The fixed-cathode SET with a prescribed B+. With the rail outside the
//! audio solve, both grids and the driver plate can be solved before the
//! transformer and power plate. Grid current still loads the driver and
//! the driver supply still goes out of compliance.

use super::{Devices, P_CCS, P_GD, P_GP, P_LM, P_PD, P_PP};
use crate::harmonics_circuit::dk::{Dk, MAXK};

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
    jo: &[f64; crate::harmonics_circuit::devices::MAXOFF],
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
fn solve_two(a: f64, b: f64, c: f64, d: f64, x: f64, y: f64) -> Option<(f64, f64)> {
    let det = a * d - b * c;
    (det.abs() > 1e-18 && det.is_finite()).then(|| ((d * x - b * y) / det, (a * y - c * x) / det))
}
