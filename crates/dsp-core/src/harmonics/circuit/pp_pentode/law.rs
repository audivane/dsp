//! The push-pull pentode's unit laws, shared by the stock amplifier and the
//! custom circuit `U` part: plate and screen currents and the grid current,
//! all referred to the cathode.

use crate::harmonics::circuit::solver::fast_math::{
    PENTODE_POWER_EXP, plate_power, softplus_slope,
};
use std::f64::consts::PI;

const KG1: f64 = 890.0;
const KG2: f64 = 4800.0;
const KVB: f64 = 24.0;
const PLATE_SOFT_V: f64 = 2.0;

/// Plate and screen rows, each [current, d/dVp, d/dVg, d/dVs].
/// The screen collects the space current the plate misses below its knee.
#[inline]
pub(in crate::harmonics::circuit) fn pentode(
    vp: f64,
    vg: f64,
    vs: f64,
    scale: f64,
) -> ([f64; 4], [f64; 4]) {
    let s = vs.max(1.0);
    let (log, sig) = softplus_slope(60.0 * (1.0 / 7.9 + vg / s));
    let e = s / 60.0 * log;
    let pow = plate_power(e, PENTODE_POWER_EXP) * scale;
    let q = e * pow;
    let dqg = 1.35 * pow * sig;
    let dqs = if vs > 1.0 {
        1.35 * pow * (log / 60.0 - sig * vg / s)
    } else {
        0.0
    };
    let x = vp / PLATE_SOFT_V;
    // Above 37, exp(-x) is below half an ulp at both 1 and x. The
    // softplus and its slope round to x and 1 exactly in f64.
    let (soft, dsoft) = if x >= 37.0 {
        (x, 1.0)
    } else {
        softplus_slope(x)
    };
    let t = soft * PLATE_SOFT_V / KVB;
    let mut plate = 2.0 / KG1 * t.atan();
    let mut dp = 2.0 / KG1 * dsoft / (KVB * (1.0 + t * t));
    let screen = PI / KG1 + 1.0 / KG2 - plate;
    let ds = -dp;
    // Continue the plate conductance below zero to give Newton a path
    // out of a negative-voltage trial. The screen keeps its physical law.
    if vp < 0.0 {
        plate += 2.0 / KG1 * vp / KVB;
        dp += 2.0 / KG1 / KVB;
    }
    (
        [q * plate, q * dp, dqg * plate, dqs * plate],
        [q * screen, q * ds, dqg * screen, dqs * screen],
    )
}

#[inline]
pub(in crate::harmonics::circuit) fn grid(v: f64) -> (f64, f64) {
    let root = v.max(0.0).sqrt() * 0.00085;
    (v.max(0.0) * root, 1.5 * root)
}
