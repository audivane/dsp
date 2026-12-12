//! Polynomial and Chebyshev maths, and the certified bounds, of the harmonics stage.

use super::{GRID, LEN, T_AT_0};
use crate::harmonics::layer::tilt::TiltFilter;
use audivane_protocol::HARMONICS_ORDERS;

/// Bound of one filtered term `g * D_k` (unit weight) over `|x| <= 1`: see
/// the module docs ("Tilt").
pub(crate) fn tilt_term_bound(k: usize, filter: &TiltFilter, dc_block: bool, hpf_b0: f64) -> f64 {
    let l1 = filter.l1_norm();
    if k.is_multiple_of(2) {
        // D_k = T_k − T_k(0) spans [0, 2] or [−2, 0]: middle −T_k(0), radius 1.
        if dc_block {
            2.0 * hpf_b0 * l1
        } else {
            (T_AT_0[k] * filter.dc_gain()).abs() + l1
        }
    } else {
        // D_k is odd: middle 0, radius max |D_k|.
        let t = chebyshev_power_forms();
        let mut d = t[k];
        d[1] = 0.0;
        let (lo, hi) = certified_range(&d);
        hi.max(-lo) * l1
    }
}

/// Polynomial in power form, `c[m] x^m`, m = 0..=9.
pub(crate) type Poly = [f64; LEN];

/// Power-form coefficients of `T_0..=T_9`.
pub(crate) fn chebyshev_power_forms() -> [Poly; LEN] {
    chebyshev_power_forms_to()
}

/// Power-form coefficients of `T_0..T_N`.
pub(super) fn chebyshev_power_forms_to<const N: usize>() -> [[f64; N]; N] {
    let mut t = [[0.0; N]; N];
    t[0][0] = 1.0;
    t[1][1] = 1.0;
    for k in 2..N {
        // T_k = 2x T_{k−1} − T_{k−2}.
        for m in 0..N {
            let up = if m > 0 { 2.0 * t[k - 1][m - 1] } else { 0.0 };
            t[k][m] = up - t[k - 2][m];
        }
    }
    t
}

/// Exact harmonic amplitudes `[DC, H1, …, H9]` (signed, cosine phase) of
/// the static shaper `x + Σ a_k (T_k(x) − T_k(0))` (before scaling and DC
/// removal) for an input `A cos θ`, at any level `A`. `a` is `[a2, …, a9]`.
pub fn harmonic_amplitudes(a: [f64; HARMONICS_ORDERS], level: f64) -> [f64; LEN] {
    let t = chebyshev_power_forms();
    let mut p: Poly = [0.0; LEN];
    p[1] = 1.0;
    for (i, &ak) in a.iter().enumerate() {
        let k = i + 2;
        for m in 1..LEN {
            p[m] += ak * t[k][m];
        }
    }
    poly_harmonics(&p, level)
}

/// Harmonic amplitudes `[DC, H1, …, H9]` (cosine phase) of `p(A cos θ)` for
/// a power-form polynomial `p`.
pub(crate) fn poly_harmonics(p: &Poly, level: f64) -> [f64; LEN] {
    // cosⁿθ = 2⁻ⁿ Σ_j C(n, j) cos((n − 2j)θ).
    let mut out = [0.0; LEN];
    let mut an = 1.0;
    for (n, &pn) in p.iter().enumerate() {
        if n > 0 {
            an *= level;
        }
        if pn == 0.0 {
            continue;
        }
        let w = pn * an / f64::powi(2.0, n as i32);
        let mut binom = 1.0;
        for j in 0..=n {
            let m = n.abs_diff(2 * j);
            // Each cos(mθ), m > 0, appears twice (j and n − j); DC once.
            if 2 * j <= n {
                out[m] += if m == 0 { w * binom } else { 2.0 * w * binom };
            }
            binom = binom * (n - j) as f64 / (j + 1) as f64;
        }
    }
    out
}

pub(crate) fn eval(c: &Poly, x: f64) -> f64 {
    c.iter().rev().fold(0.0, |acc, &cm| acc * x + cm)
}

/// Certified `(lower bound of min, upper bound of max)` of `c` on `[-1, 1]`:
/// on each grid cell `f` lies within `h²/8 · max|f''|` of its chord.
pub(crate) fn certified_range(c: &Poly) -> (f64, f64) {
    let h = 2.0 / GRID as f64;
    let m2: f64 = (2..LEN).map(|m| c[m].abs() * (m * (m - 1)) as f64).sum();
    let margin = h * h / 8.0 * m2;
    let (mut lo, mut hi) = (f64::INFINITY, f64::NEG_INFINITY);
    for i in 0..=GRID {
        let y = eval(c, -1.0 + h * i as f64);
        lo = lo.min(y);
        hi = hi.max(y);
    }
    (lo - margin, hi + margin)
}

pub(super) fn add(a: &Poly, b: &Poly, kb: f64) -> Poly {
    std::array::from_fn(|i| a[i] + kb * b[i])
}

/// Certified bound of the Chebyshev part with direct gain `linear` (the
/// terms `a`, indexed by order) over `|x| <= 1`, DC blocker included.
pub(crate) fn chebyshev_bound(a: &Poly, linear: f64, dc_block: bool, hpf_b0: f64) -> f64 {
    // Power forms: odd part o(x) = linear·x + Σ_odd a_k D_k(x) and even
    // part e(x) = Σ_even a_k D_k(x).
    let t = chebyshev_power_forms();
    let mut odd: Poly = [0.0; LEN];
    let mut even: Poly = [0.0; LEN];
    odd[1] = linear;
    for k in 2..LEN {
        let part = if k % 2 == 0 { &mut even } else { &mut odd };
        // D_k: T_k without its constant (even k) or linear (odd k) term.
        for m in 2..LEN {
            part[m] += a[k] * t[k][m];
        }
    }
    // With the blocker, y = o(x) + b0 e(x) − b0 w, where w is a positive
    // weighted average of past e (the blocker's tail sums to −b0).
    if dc_block {
        let (e_lo, e_hi) = certified_range(&even);
        let (s_lo, s_hi) = certified_range(&add(&odd, &even, hpf_b0));
        (s_hi - hpf_b0 * e_lo).max(hpf_b0 * e_hi - s_lo)
    } else {
        let (lo, hi) = certified_range(&add(&odd, &even, 1.0));
        hi.max(-lo)
    }
}
