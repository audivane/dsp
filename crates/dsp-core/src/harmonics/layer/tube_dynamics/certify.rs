//! The certified bound: the bias grid and the rail's cells.

use crate::harmonics::layer::tilt::TiltFilter;
use crate::harmonics::{
    LEN, Poly, certified_range, chebyshev_bound, chebyshev_power_forms, eval, tilt_term_bound,
};
use crate::math::db::db_to_lin;

/// Most the bias may raise the certified peak bound over the static
/// curve's, dB: its reach is cut where the bound would grow more.
pub const BIAS_BOUND_BUDGET_DB: f64 = 1.0;

/// Cells of the bias grid in the certification.
const BIAS_GRID: usize = 64;

/// Relative margin on the general bound, for rounding in the differences.
const ROUNDING_MARGIN: f64 = 1e-9;

fn binomials() -> [[f64; LEN]; LEN] {
    let mut c = [[0.0; LEN]; LEN];
    for m in 0..LEN {
        c[m][0] = 1.0;
        for j in 1..=m {
            c[m][j] = c[m - 1][j - 1] + if j < m { c[m - 1][j] } else { 0.0 };
        }
    }
    c
}

/// Power form of `S = Σ_{k>=2} a_k T_k` (`a` by order).
fn power_form(a: &Poly) -> Poly {
    let t = chebyshev_power_forms();
    let mut p: Poly = [0.0; LEN];
    for k in 2..LEN {
        for m in 0..LEN {
            p[m] += a[k] * t[k][m];
        }
    }
    p
}

/// Taylor coefficients of `p` at `b`: `q_j = Σ_m p_m C(m, j) b^(m−j)`.
fn taylor(p: &Poly, b: f64, c: &[[f64; LEN]; LEN]) -> Poly {
    std::array::from_fn(|j| {
        let mut s = 0.0;
        let mut bp = 1.0;
        for m in j..LEN {
            s += p[m] * c[m][j] * bp;
            bp *= b;
        }
        s
    })
}

/// Power forms in `u` of the output's odd part `L u + δ_o` and even part
/// `δ_e` at operating point `b`.
fn parts_at(p: &Poly, b: f64, linear: f64, c: &[[f64; LEN]; LEN]) -> (Poly, Poly) {
    let q = taylor(p, b, c);
    let mut odd: Poly = [0.0; LEN];
    let mut even: Poly = [0.0; LEN];
    odd[1] = linear;
    for j in 2..LEN {
        if j % 2 == 0 {
            even[j] = q[j];
        } else {
            odd[j] = q[j];
        }
    }
    (odd, even)
}

/// The certified range of the output: bounds over `|u| <= 1`, every `b`
/// the bias can reach, and any past (DC blocker included).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Certified {
    /// Bound of the output.
    pub(super) bound: f64,
    /// Bound of the remainder `y − L u`.
    pub(super) remainder: f64,
    /// The bias reach: `b` stays between 0 and this (same sign as `β`).
    pub(super) reach: f64,
}

/// One filtered order in the certification (module docs, "Tilt").
#[derive(Clone, Debug)]
pub(super) struct CertTerm {
    pub(super) k: usize,
    /// `|a_k|`.
    weight: f64,
    filter: TiltFilter,
    /// `G_k(1)` and a certified bound of `‖g_k‖₁` (unit weight).
    dc_gain: f64,
    l1: f64,
    /// Power form of `T_k`.
    unit: Poly,
}

impl CertTerm {
    pub(super) fn new(k: usize, filter: TiltFilter, a: f64) -> Self {
        let mut e: Poly = [0.0; LEN];
        e[k] = 1.0;
        Self {
            k,
            weight: a.abs(),
            filter,
            dc_gain: filter.dc_gain(),
            l1: filter.l1_norm(),
            unit: power_form(&e),
        }
    }

    /// Bound of `|a_k| G_k(z)` for `z` within `[lo, hi]` (widened to hold
    /// 0, the filter's state at rest): the middle at the DC gain plus the
    /// radius times the L1 norm.
    fn filtered(&self, (lo, hi): (f64, f64)) -> f64 {
        let (lo, hi) = (lo.min(0.0), hi.max(0.0));
        let (mid, rad) = (0.5 * (lo + hi), 0.5 * (hi - lo));
        self.weight * ((mid * self.dc_gain).abs() + rad * self.l1)
    }
}

/// The rail's reach in a certification: `z = 1/s` up to `z_max` (1: no
/// sag), the curve's argument up to `reach` (its edge times
/// [`super::PAST_EDGE_DB`]); `pair`: a push-pull pair's bias, its even part held
/// at rest (module docs, "Push-pull").
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Rail {
    pub(super) z_max: f64,
    pub(super) reach: f64,
    pub(super) pair: bool,
}

/// [`parts_at`] as the core plays them: `(odd, even, own)`, `even` the part
/// on the same excursion as `odd`, `own` a push-pull pair's even part at
/// rest (`rest`, the even part at `b = 0`), read on its own excursion (the
/// unbiased one: [`super::process::rail_arg`]), so certified as a range of its own (`even`
/// then 0).
fn parts_played(
    p: &Poly,
    b: f64,
    linear: f64,
    c: &[[f64; LEN]; LEN],
    rest: Option<&Poly>,
) -> (Poly, Poly, Option<Poly>) {
    let (odd, even) = parts_at(p, b, linear, c);
    match rest {
        Some(r) => (odd, [0.0; LEN], Some(*r)),
        None => (odd, even, None),
    }
}

/// The interval sum of two ranges.
fn add_ranges(a: (f64, f64), b: (f64, f64)) -> (f64, f64) {
    (a.0 + b.0, a.1 + b.1)
}

/// The range of `w e` over `|t| <= 1` for a pair's own even part `e`
/// ((0, 0) without one), and the even part the blocker's past sees.
fn own_even(own: Option<&Poly>, w: f64, even: &Poly) -> ((f64, f64), Poly) {
    match own {
        Some(e) => (certified_range(&e.map(|c| w * c)), *e),
        None => ((0.0, 0.0), *even),
    }
}

/// Cells of the rail grid in the certification (`z = 1/s` from 1 to
/// `z_max`).
const RAIL_GRID: usize = 8;

/// `|∂²/∂b² f|` for the power form `p` of a curve read at operating
/// points `|b| <= r`, its argument within `|v| <= v_max`: `f(v; b) =
/// Σ_j q_j(b) v^j` (`j >= 2`), `∂²q_j/∂b² = (j+1)(j+2) q_{j+2}`.
fn b_curvature(p: &Poly, c: &[[f64; LEN]; LEN], r: f64, v_max: f64) -> f64 {
    let q_max = |j: usize| -> f64 {
        if j >= LEN {
            return 0.0;
        }
        (j..LEN)
            .map(|m| p[m].abs() * c[m][j] * r.powi((m - j) as i32))
            .sum()
    };
    (2..LEN)
        .map(|j| ((j + 1) * (j + 2)) as f64 * q_max(j + 2) * v_max.powi(j as i32))
        .sum()
}

/// `p(V t)` as a power form in `t`.
fn stretch(p: &Poly, v: f64) -> Poly {
    let mut out = *p;
    let mut f = 1.0;
    for c in &mut out {
        *c *= f;
        f *= v;
    }
    out
}

/// The range of `s y` for `s` in `[s_lo, s_hi]` (positive) and `y` in
/// `(lo, hi)`.
fn times_rail((lo, hi): (f64, f64), s_lo: f64, s_hi: f64) -> (f64, f64) {
    ((s_lo * lo).min(s_hi * lo), (s_lo * hi).max(s_hi * hi))
}

/// Certify the output over `b` between 0 and `beta` and every rail
/// `rail` reaches, for the unfiltered curve `a` and the filtered orders
/// `terms`. The reach is cut where the bound would exceed the curve's own
/// (at the bias point 0; at least 1) by [`BIAS_BOUND_BUDGET_DB`] with
/// `budget` (without, the whole of `[0, beta]` is certified): the grid is
/// walked outward from `b = 0`, and the bound over `[0, b_i]` only grows
/// with `i`.
#[allow(clippy::too_many_arguments)]
pub(super) fn certify(
    a: &Poly,
    terms: &[CertTerm],
    linear: f64,
    dc_block: bool,
    b0: f64,
    beta: f64,
    budget: bool,
    rail: Rail,
) -> Certified {
    if rail.z_max > 1.0 {
        return certify_rail(a, terms, linear, dc_block, b0, beta, budget, rail);
    }
    certify_static_rail(a, terms, linear, dc_block, b0, beta, budget, rail.pair)
}

/// [`certify`] with the rail compressing the curve (module docs, "Bound"):
/// cell `j` of `z = 1/s` in `[z_j, z_{j+1}]` reads the curve at `|w| <=
/// z_{j+1}` and the operating point `b/s` up to `b z_{j+1}`, its output
/// times `s` in `[1/z_{j+1}, 1/z_j]`; the operating points are a grid of
/// spacing `h z_{j+1}` with the second-derivative margin
/// `(h z_{j+1})²/8 · max|∂²/∂b²|` between them.
#[allow(clippy::too_many_arguments)]
fn certify_rail(
    a: &Poly,
    terms: &[CertTerm],
    linear: f64,
    dc_block: bool,
    b0: f64,
    beta: f64,
    budget: bool,
    rail: Rail,
) -> Certified {
    let c = binomials();
    let p = power_form(a);
    // A pair's even parts at rest, the curve's and each filtered order's.
    let rest = rail.pair.then(|| parts_at(&p, 0.0, linear, &c).1);
    let term_rest: Vec<Option<Poly>> = terms
        .iter()
        .map(|t| rail.pair.then(|| parts_at(&t.unit, 0.0, 0.0, &c).1))
        .collect();
    let r = beta.abs();
    let h = r / BIAS_GRID as f64;
    let w = if dc_block { b0 } else { 1.0 };
    let empty = (f64::INFINITY, f64::NEG_INFINITY);
    let widen = |acc: &mut (f64, f64), (lo, hi): (f64, f64)| {
        acc.0 = acc.0.min(lo);
        acc.1 = acc.1.max(hi);
    };
    let pad = |(lo, hi): (f64, f64), m: f64| (lo - m, hi + m);
    // The range of `f − b0 w` (`f` the part through the blocker's direct
    // gain, `w` an average of past `e`), or of `f` without the blocker.
    let range = |(lo, hi): (f64, f64), even_r: (f64, f64)| -> (f64, f64) {
        if dc_block {
            (lo - b0 * even_r.1, hi - b0 * even_r.0)
        } else {
            (lo, hi)
        }
    };
    let peak = |(lo, hi): (f64, f64)| hi.max(-lo);
    struct Cell {
        s_lo: f64,
        s_hi: f64,
        z_hi: f64,
        v: f64,
        margin: f64,
        term_margins: Vec<f64>,
    }
    let cells: Vec<Cell> = (0..RAIL_GRID)
        .map(|j| {
            let z_lo = 1.0 + (rail.z_max - 1.0) * j as f64 / RAIL_GRID as f64;
            let z_hi = if j + 1 == RAIL_GRID {
                rail.z_max
            } else {
                1.0 + (rail.z_max - 1.0) * (j + 1) as f64 / RAIL_GRID as f64
            };
            let v = z_hi.min(rail.reach);
            let (hz, rz) = (h * z_hi, r * z_hi);
            let m = |p: &Poly| hz * hz / 8.0 * b_curvature(p, &c, rz, v);
            Cell {
                s_lo: 1.0 / z_hi,
                s_hi: 1.0 / z_lo,
                z_hi,
                v,
                margin: m(&p),
                term_margins: terms.iter().map(|t| m(&t.unit)).collect(),
            }
        })
        .collect();
    let (mut full, mut rem, mut even_r) = (empty, empty, empty);
    let mut term_r = vec![(empty, empty); terms.len()];
    // The curve under the rail alone (no bias grid, no margin), and the
    // bias's budget over it.
    let mut best: Option<Certified> = None;
    let mut limit = f64::INFINITY;
    if beta != 0.0 {
        let rest = certify_rail(a, terms, linear, dc_block, b0, 0.0, false, rail);
        if budget {
            limit = rest.bound.max(1.0) * db_to_lin(BIAS_BOUND_BUDGET_DB);
        }
        best = Some(rest);
    }
    let steps = if beta == 0.0 { 0 } else { BIAS_GRID };
    for i in 0..=steps {
        let b = if i == BIAS_GRID {
            beta
        } else {
            beta * i as f64 / BIAS_GRID as f64
        };
        for cell in &cells {
            let bz = b * cell.z_hi;
            let (odd_v, even_v, own_v) = parts_played(&p, bz, linear, &c, rest.as_ref());
            let (odd, even) = (stretch(&odd_v, cell.v), stretch(&even_v, cell.v));
            // A pair's even part on its own excursion, `|w0| <= V` too.
            let own = own_v.map(|e| stretch(&e, cell.v));
            let (pe, blocked) = own_even(own.as_ref(), w, &even);
            let mut f: Poly = std::array::from_fn(|j| odd[j] + w * even[j]);
            let s = |rg| times_rail(pad(rg, cell.margin), cell.s_lo, cell.s_hi);
            widen(&mut full, s(add_ranges(certified_range(&f), pe)));
            f[1] = 0.0;
            let dist = s(add_ranges(certified_range(&f), pe));
            widen(&mut rem, dist);
            // Held past the reach (`past_edge`, `m = reach − |b/s|`), the
            // distortion's argument stops while the direct path goes on:
            // the output is `L x + s δ(σ m)` with `σ x` in `[s m, 1]`. Between
            // this operating point and the one below, `m` is larger by up to
            // the grid step: `δ` moves by at most its slope bound over it.
            let m = (rail.reach - bz.abs()).max(0.0);
            if cell.z_hi > m {
                let mut g: Poly = std::array::from_fn(|j| odd_v[j] + w * even_v[j]);
                g[1] = 0.0;
                let slope: f64 = (2..LEN)
                    .map(|j| j as f64 * g[j].abs() * cell.v.powi(j as i32 - 1))
                    .sum();
                let shift = slope * h * cell.z_hi + cell.margin;
                for sign in [1.0, -1.0] {
                    let at = eval(&g, sign * m);
                    let (lo, hi) = times_rail(
                        add_ranges((at - shift, at + shift), pe),
                        cell.s_lo,
                        cell.s_hi,
                    );
                    let ends = [sign * linear * cell.s_lo * m, sign * linear];
                    let (d_lo, d_hi) = (ends[0].min(ends[1]), ends[0].max(ends[1]));
                    widen(&mut full, (lo + d_lo, hi + d_hi));
                }
            }
            if dc_block {
                widen(&mut even_r, s(certified_range(&blocked)));
            }
            for (((t, zr), &tm), tr) in terms
                .iter()
                .zip(term_r.iter_mut())
                .zip(&cell.term_margins)
                .zip(&term_rest)
            {
                let (odd, even, own) = parts_played(&t.unit, bz, 0.0, &c, tr.as_ref());
                let (odd, even) = (stretch(&odd, cell.v), stretch(&even, cell.v));
                let own = own.map(|e| stretch(&e, cell.v));
                let (pe, blocked) = own_even(own.as_ref(), w, &even);
                let f: Poly = std::array::from_fn(|j| odd[j] + w * even[j]);
                let s = |rg| times_rail(pad(rg, tm), cell.s_lo, cell.s_hi);
                widen(&mut zr.0, s(add_ranges(certified_range(&f), pe)));
                if dc_block {
                    widen(&mut zr.1, s(certified_range(&blocked)));
                }
            }
        }
        let filtered: f64 = terms
            .iter()
            .zip(&term_r)
            .map(|(t, zr)| t.filtered(range(zr.0, zr.1)))
            .sum();
        let bound = (peak(range(full, even_r)) + filtered) * (1.0 + ROUNDING_MARGIN);
        if bound > limit {
            break;
        }
        if i == 0 && beta != 0.0 {
            // The rail alone is `rest`; the grid's ranges carry on from here.
            continue;
        }
        best = Some(Certified {
            bound,
            remainder: (peak(range(rem, even_r)) + filtered) * (1.0 + ROUNDING_MARGIN),
            reach: b,
        });
    }
    best.expect("the rail at b = 0 is always certified")
}

/// Certify the output over `b` between 0 and `beta`, for the unfiltered
/// curve `a` and the filtered orders `terms`. The reach is cut where the
/// bound would exceed the static curve's (at least 1) by
/// [`BIAS_BOUND_BUDGET_DB`] with `budget` (without, the whole of `[0, beta]`
/// is certified): the grid is walked outward from `b = 0`, and the bound
/// over `[0, b_i]` only grows with `i`.
#[allow(clippy::too_many_arguments)]
fn certify_static_rail(
    a: &Poly,
    terms: &[CertTerm],
    linear: f64,
    dc_block: bool,
    b0: f64,
    beta: f64,
    budget: bool,
    pair: bool,
) -> Certified {
    // The static tilted curve: the per-term tilt bound (its filtered terms
    // in the same order). The static stage takes the tighter joint bound
    // where it can, so a tilted layer with sag or bias is trimmed somewhat
    // more than the same layer without.
    let own: f64 = terms
        .iter()
        .map(|t| t.weight * tilt_term_bound(t.k, &t.filter, dc_block, b0))
        .sum();
    let fixed = chebyshev_bound(a, linear, dc_block, b0) + own;
    let at_rest = Certified {
        bound: fixed,
        remainder: chebyshev_bound(a, 0.0, dc_block, b0) + own,
        reach: 0.0,
    };
    if beta == 0.0 {
        return at_rest;
    }
    let limit = if budget {
        fixed.max(1.0) * db_to_lin(BIAS_BOUND_BUDGET_DB)
    } else {
        f64::INFINITY
    };
    let c = binomials();
    let p = power_form(a);
    let rest = pair.then(|| parts_at(&p, 0.0, linear, &c).1);
    let term_rest: Vec<Option<Poly>> = terms
        .iter()
        .map(|t| pair.then(|| parts_at(&t.unit, 0.0, 0.0, &c).1))
        .collect();
    // |q_j(b)| <= Q_j for |b| <= |β|.
    let r = beta.abs();
    // ∂²q_j/∂b² = (j+1)(j+2) q_{j+2}; |u| <= 1 and the weights are <= 1, so
    // between grid points the output moves at most h²/8 · m2 off the chord.
    let m2_of = |p: &Poly| -> f64 {
        let q_max = |j: usize| -> f64 {
            if j >= LEN {
                return 0.0;
            }
            (j..LEN)
                .map(|m| p[m].abs() * c[m][j] * r.powi((m - j) as i32))
                .sum()
        };
        (2..LEN)
            .map(|j| ((j + 1) * (j + 2)) as f64 * q_max(j + 2))
            .sum()
    };
    let h = r / BIAS_GRID as f64;
    let margin = h * h / 8.0 * m2_of(&p);
    let term_margins: Vec<f64> = terms.iter().map(|t| h * h / 8.0 * m2_of(&t.unit)).collect();

    let w = if dc_block { b0 } else { 1.0 };
    let empty = (f64::INFINITY, f64::NEG_INFINITY);
    let (mut full, mut rem, mut even_r) = (empty, empty, empty);
    let widen = |acc: &mut (f64, f64), (lo, hi): (f64, f64)| {
        acc.0 = acc.0.min(lo);
        acc.1 = acc.1.max(hi);
    };
    // The range of `f − b0 w` (`f` the part through the blocker's direct
    // gain, `w` an average of past `e`), or of `f` without the blocker.
    let range = |(lo, hi): (f64, f64), even_r: (f64, f64), margin: f64| -> (f64, f64) {
        let (lo, hi) = (lo - margin, hi + margin);
        if dc_block {
            let (e_lo, e_hi) = (even_r.0 - margin, even_r.1 + margin);
            (lo - b0 * e_hi, hi - b0 * e_lo)
        } else {
            (lo, hi)
        }
    };
    let peak = |(lo, hi): (f64, f64)| hi.max(-lo);
    // Each filtered order's `(o_k + w e_k, e_k)` ranges so far.
    let mut term_r = vec![(empty, empty); terms.len()];
    let mut best = at_rest;
    for i in 0..=BIAS_GRID {
        let b = if i == BIAS_GRID {
            beta
        } else {
            beta * i as f64 / BIAS_GRID as f64
        };
        let (odd, even, own) = parts_played(&p, b, linear, &c, rest.as_ref());
        let (pe, blocked) = own_even(own.as_ref(), w, &even);
        let mut f: Poly = std::array::from_fn(|j| odd[j] + w * even[j]);
        widen(&mut full, add_ranges(certified_range(&f), pe));
        f[1] = 0.0;
        widen(&mut rem, add_ranges(certified_range(&f), pe));
        if dc_block {
            widen(&mut even_r, certified_range(&blocked));
        }
        // z_k = o_k + HPF(e_k) lies in its range, so |a_k G_k(z_k)| within
        // the term's bound.
        let mut filtered = 0.0;
        for (((t, zr), &m), tr) in terms
            .iter()
            .zip(term_r.iter_mut())
            .zip(&term_margins)
            .zip(&term_rest)
        {
            let (odd, even, own) = parts_played(&t.unit, b, 0.0, &c, tr.as_ref());
            let (pe, blocked) = own_even(own.as_ref(), w, &even);
            let f: Poly = std::array::from_fn(|j| odd[j] + w * even[j]);
            widen(&mut zr.0, add_ranges(certified_range(&f), pe));
            if dc_block {
                widen(&mut zr.1, certified_range(&blocked));
            }
            filtered += t.filtered(range(zr.0, zr.1, m));
        }
        let bound = (peak(range(full, even_r, margin)) + filtered) * (1.0 + ROUNDING_MARGIN);
        if bound > limit {
            break;
        }
        if i > 0 {
            best = Certified {
                bound,
                remainder: (peak(range(rem, even_r, margin)) + filtered) * (1.0 + ROUNDING_MARGIN),
                reach: b,
            };
        }
    }
    best
}
