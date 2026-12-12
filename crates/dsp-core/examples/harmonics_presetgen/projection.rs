use super::ORDERS;
use std::f64::consts::PI;

/// Chebyshev nodes in the DCT. Ten terms need only ten; 64 leaves room to see
/// a non-polynomial device curve's residual, and keeps the projection exact
/// for any curve of degree <= 63.
const NODES: usize = 64;
/// Floor in dB, matching `HARMONICS_MIN_DB` in the protocol.
pub(super) const MIN_DB: f64 = -120.0;

// ------------------------------------------------------- Chebyshev projection

/// DCT-II at Chebyshev nodes: `a[j] = 2/N sum f(cos theta_i) cos(j theta_i)`,
/// with `a[0]` halved. For a curve of degree <= N-1 this is exact.
pub(super) fn dct<F>(curve: F) -> [f64; ORDERS + 1]
where
    F: Fn(f64) -> f64,
{
    let mut a = [0.0; ORDERS + 1];
    for (j, slot) in a.iter_mut().enumerate() {
        let mut sum = 0.0;
        for i in 0..NODES {
            let theta = PI * (i as f64 + 0.5) / NODES as f64;
            sum += curve(theta.cos()) * (j as f64 * theta).cos();
        }
        *slot = 2.0 * sum / NODES as f64;
    }
    a[0] *= 0.5;
    a
}

/// Divide by the fundamental so a full-scale sine has unit fundamental. The
/// DC term is dropped: the engine removes it per even order.
pub(super) fn normalized_orders(mut a: [f64; ORDERS + 1]) -> [f64; ORDERS + 1] {
    let a1 = a[1];
    assert!(a1.abs() > 1e-12, "fundamental vanished in projection");
    for value in &mut a {
        *value /= a1;
    }
    a[0] = 0.0;
    a
}

/// Chebyshev sum `c[0] + c[1] T1(x) + ...`, used by the round-trip test.
#[cfg(test)]
pub(super) fn chebyshev_sum(c: &[f64; ORDERS + 1], x: f64) -> f64 {
    let mut sum = c[0];
    let (mut t_prev, mut t_cur) = (1.0, x);
    sum += c[1] * t_cur;
    for &ck in c.iter().skip(2) {
        let t_next = 2.0 * x * t_cur - t_prev;
        sum += ck * t_next;
        t_prev = t_cur;
        t_cur = t_next;
    }
    sum
}

/// `T_k(0)`: 0 for odd k, `(-1)^(k/2)` for even k.
pub(super) fn cheb_at_zero(k: usize) -> f64 {
    if !k.is_multiple_of(2) {
        return 0.0;
    }
    if (k / 2).is_multiple_of(2) { 1.0 } else { -1.0 }
}

/// `T_k'(0)`: 0 for even k, `k (-1)^((k-1)/2)` for odd k.
pub(super) fn cheb_deriv_at_zero(k: usize) -> f64 {
    if k.is_multiple_of(2) {
        0.0
    } else if ((k - 1) / 2).is_multiple_of(2) {
        k as f64
    } else {
        -(k as f64)
    }
}

/// Static curve of the engine's Chebyshev layer. With
/// `L = 1 + sum_odd h_k T_k'(0)` and `D_k = T_k - T_k'(0) x - T_k(0)`,
/// `y = L x + sum_{k=2..9} h_k D_k(x)`, which equals
/// `x + sum h_k T_k(x)` minus the even terms' DC. A full-scale sine then has
/// unit fundamental and `h_k` at order k.
pub(super) fn model_output(h: &[f64; ORDERS + 1], x: f64) -> f64 {
    // The direct path carries the linear parts of the odd distortion terms, so
    // that a full-scale sine keeps unit fundamental.
    let linear_gain = 1.0
        + (3..=ORDERS)
            .step_by(2)
            .map(|k| h[k] * cheb_deriv_at_zero(k))
            .sum::<f64>();
    let mut y = linear_gain * x;
    let (mut t_prev, mut t_cur) = (1.0, x);
    for (k, &hk) in h.iter().enumerate().skip(2) {
        let t_k = 2.0 * x * t_cur - t_prev;
        y += hk * (t_k - cheb_deriv_at_zero(k) * x - cheb_at_zero(k));
        t_prev = t_cur;
        t_cur = t_k;
    }
    y
}

/// Harmonic amplitudes of the model for an input amplitude `a` (linear scale).
pub(super) fn model_harmonics(h: &[f64; ORDERS + 1], a: f64) -> [f64; ORDERS + 1] {
    dct(|x| model_output(h, a * x))
}

/// Signed dB of an amplitude relative to the fundamental. Positive dB means
/// the harmonic is inverted relative to the fundamental; a value at or below
/// -120 dB is floored at -120.
pub(super) fn signed_db(amplitude: f64) -> f64 {
    let magnitude = amplitude.abs();
    if magnitude < 10f64.powf(MIN_DB / 20.0) {
        return MIN_DB;
    }
    let db = 20.0 * magnitude.log10();
    let signed = if amplitude < 0.0 { -db } else { db };
    signed.clamp(MIN_DB, -MIN_DB)
}
