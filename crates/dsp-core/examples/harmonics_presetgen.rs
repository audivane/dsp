//! Offline harmonic-preset generator: device equations to Chebyshev tables.
//!
//! For each preset the static transfer curve is solved over the stated grid
//! swing, projected onto Chebyshev terms `T2..T9` with a DCT at Chebyshev
//! nodes, and normalised so the fundamental of a full-scale sine is 1. The
//! printed `h2..h9` values are then the signed levels in dBc at 0 dBFS (the
//! model is static: no frequency dependence). The levels at -6, -12 and -20
//! dBFS follow from the same table (parallel Chebyshev terms, linear path
//! calibrated for unit full-scale fundamental), so they check the level law
//! the engine will actually produce.
//!
//! Run:
//!
//! ```text
//! cargo run --release -p audivane-dsp-core --example harmonics_presetgen
//! cargo test -p audivane-dsp-core --example harmonics_presetgen
//! ```
//!
//! Output is JSON on stdout:
//!
//! ```text
//! { "schema": ..., "reference": ..., "conventions": ..., "presets": [ ... ] }
//! ```
//!
//! Signed dBc convention: amplitude `a_k = -sign(x) * 10^(-|x|/20)`; a negative
//! value is the same polarity as the fundamental, a positive value is inverted.
//! The values are floored at the engine's -120 dB minimum.
//!
//! Tube equations and parameters: Norman Koren, "Improved vacuum tube models
//! for SPICE simulations",
//! <https://www.normankoren.com/Audio/Tubemodspice_article.html>. The page
//! carries a copyright notice ("Images and text copyright (C) 2000-2012 by
//! Norman Koren") but states no licence or terms of use. Only the published
//! equations and numeric parameter values are used here, with attribution;
//! no text or images are copied.

use std::f64::consts::PI;
use std::fmt::Write as _;

/// Highest harmonic order in a preset.
const ORDERS: usize = 9;
/// Chebyshev nodes in the DCT. Ten terms need only ten; 64 leaves room to see
/// a non-polynomial device curve's residual, and keeps the projection exact
/// for any curve of degree <= 63.
const NODES: usize = 64;
/// Floor in dB, matching `HARMONICS_MIN_DB` in the protocol.
const MIN_DB: f64 = -120.0;
/// Largest Taylor term used by the independent `tanh` check.
#[cfg(test)]
const TANH_SERIES_TERMS: usize = 81;

const KOREN_URL: &str = "https://www.normankoren.com/Audio/Tubemodspice_article.html";

// --------------------------------------------------------------- device models

/// Koren triode parameters for a tube archetype.
#[derive(Clone, Copy)]
struct Triode {
    kind: &'static str,
    mu: f64,
    ex: f64,
    kg1: f64,
    kp: f64,
    kvb: f64,
}

/// Koren pentode parameters for a power pentode archetype. `kg2` only affects
/// screen current, which the plate-current equation does not use; it is kept
/// so the source line names the full parameter set.
#[derive(Clone, Copy)]
struct Pentode {
    kind: &'static str,
    mu: f64,
    ex: f64,
    kg1: f64,
    kg2: f64,
    kp: f64,
    kvb: f64,
}

const HIGH_MU_TRIODE: Triode = Triode {
    kind: "high-mu small-signal triode",
    mu: 100.0,
    ex: 1.4,
    kg1: 1060.0,
    kp: 600.0,
    kvb: 300.0,
};

const LINE_TRIODE: Triode = Triode {
    kind: "medium-mu line-stage triode",
    mu: 21.5,
    ex: 1.3,
    kg1: 1180.0,
    kp: 84.0,
    kvb: 300.0,
};

const POWER_TRIODE: Triode = Triode {
    kind: "directly heated low-mu power triode",
    mu: 3.92,
    ex: 1.5,
    kg1: 2140.3,
    kp: 64.0,
    kvb: 300.0,
};

const OTL_TRIODE: Triode = Triode {
    kind: "low-mu OTL output triode",
    mu: 2.0,
    ex: 1.4,
    kg1: 1400.0,
    kp: 14.0,
    kvb: 300.0,
};

const POWER_PENTODE: Pentode = Pentode {
    kind: "power pentode",
    mu: 7.9,
    ex: 1.35,
    kg1: 890.0,
    kg2: 4800.0,
    kp: 60.0,
    kvb: 24.0,
};

/// `log(1 + exp(x))` without overflow on either side.
fn softplus(x: f64) -> f64 {
    if x > 0.0 {
        x + (-x).exp().ln_1p()
    } else {
        x.exp().ln_1p()
    }
}

impl Triode {
    /// Koren triode plate current, equation (4) of the article. The published
    /// `(1 + sgn(E1))` factor is kept as written; some SPICE libraries halve it,
    /// which scales current and moves the load-line operating point.
    fn plate_current(&self, vp: f64, vg: f64) -> f64 {
        let e1 =
            (vp / self.kp) * softplus(self.kp * (1.0 / self.mu + vg / (self.kvb + vp * vp).sqrt()));
        if e1 <= 0.0 {
            0.0
        } else {
            2.0 * e1.powf(self.ex) / self.kg1
        }
    }

    /// Plate voltage on a resistive load line: solve `vp + ip(vp, vg) R = V+`.
    fn plate_voltage(&self, supply: f64, load: f64, vg: f64) -> f64 {
        solve_plate(supply, load, |vp| self.plate_current(vp, vg))
    }

    /// Plate voltage on a transformer-coupled AC load line through `(vp_q, ip_q)`:
    /// solve `vp + (ip(vp, vg) - ip_q) * load_ac = vp_q`.
    fn ac_plate_voltage(&self, vp_q: f64, ip_q: f64, load_ac: f64, vg: f64) -> f64 {
        solve_plate(vp_q + ip_q * load_ac, load_ac, |vp| {
            self.plate_current(vp, vg)
        })
    }

    /// AC cathode voltage of a cathode follower biased at `(vak_q, ip_q)`
    /// driving an AC-coupled load `load_ac` for AC grid voltage `vg_ac`:
    /// solve `ip(vak_q - vk, bias + vg_ac - vk) = ip_q + vk / load_ac`.
    fn cf_cathode_voltage(
        &self,
        vak_q: f64,
        ip_q: f64,
        bias: f64,
        load_ac: f64,
        vg_ac: f64,
    ) -> f64 {
        let (mut lo, mut hi) = (-ip_q * load_ac * 2.0 - 50.0, vak_q - 0.1);
        for _ in 0..100 {
            let vk = 0.5 * (lo + hi);
            let lhs = self.plate_current(vak_q - vk, bias + vg_ac - vk);
            let rhs = ip_q + vk / load_ac;
            if lhs > rhs {
                lo = vk;
            } else {
                hi = vk;
            }
        }
        0.5 * (lo + hi)
    }

    fn source(&self) -> String {
        format!(
            "Koren triode model ({}, mu={}, ex={}, kg1={}, kp={}, kvb={})",
            self.kind, self.mu, self.ex, self.kg1, self.kp, self.kvb
        )
    }
}

impl Pentode {
    /// Koren pentode plate current, equation (5) of the article.
    fn plate_current(&self, vp: f64, vg: f64, screen: f64) -> f64 {
        let e1 = (screen / self.kp) * softplus(self.kp * (1.0 / self.mu + vg / screen));
        if e1 <= 0.0 {
            0.0
        } else {
            2.0 * e1.powf(self.ex) / self.kg1 * (vp / self.kvb).atan()
        }
    }

    /// Plate voltage on a transformer-coupled AC load line through `(vp_q, ip_q)`.
    fn ac_plate_voltage(&self, vp_q: f64, ip_q: f64, load_ac: f64, vg: f64, screen: f64) -> f64 {
        solve_plate(vp_q + ip_q * load_ac, load_ac, |vp| {
            self.plate_current(vp, vg, screen)
        })
    }

    fn source(&self) -> String {
        format!(
            "Koren pentode model ({}, mu={}, ex={}, kg1={}, kg2={} [screen current, \
             not used], kp={}, kvb={})",
            self.kind, self.mu, self.ex, self.kg1, self.kg2, self.kp, self.kvb
        )
    }
}

/// Solve `vp + current(vp) * load = v_eff` by bisection. The plate current is
/// monotonic in `vp` for both models, and grid current is ignored (the stated
/// swings stay below 0 V).
fn solve_plate<F>(v_eff: f64, load: f64, current: F) -> f64
where
    F: Fn(f64) -> f64,
{
    let (mut lo, mut hi) = (0.0, v_eff);
    for _ in 0..100 {
        let vp = 0.5 * (lo + hi);
        if vp + current(vp) * load < v_eff {
            lo = vp;
        } else {
            hi = vp;
        }
    }
    0.5 * (lo + hi)
}

// ------------------------------------------------- past the edge: clip fits

/// Grid current past `vg0` (about 0 V): `i_g = (v_g − vg0)^1.5 / k` (the
/// grid-cathode diode's Child-law conduction, `vg0` its contact potential),
/// fed from a driver of source impedance `rs` (`v_s = v_g + i_g rs`). Inside the stated swings the grid never reaches
/// 0 V, so the presets' levels are unchanged; past the edge it divides the
/// drive (the soft half of a triode's clipping).
#[derive(Clone, Copy)]
struct GridDrive {
    /// Driver source impedance, ohm.
    rs: f64,
    /// Grid conduction constant (`v^1.5 / i`).
    k: f64,
    /// Where conduction starts, V.
    vg0: f64,
}

impl GridDrive {
    /// The grid voltage for a source voltage `vs`.
    fn vg(&self, vs: f64) -> f64 {
        if vs <= self.vg0 {
            return vs;
        }
        let (mut lo, mut hi) = (self.vg0, vs);
        for _ in 0..80 {
            let vg = 0.5 * (lo + hi);
            if vg + (vg - self.vg0).powf(1.5) / self.k * self.rs < vs {
                lo = vg;
            } else {
                hi = vg;
            }
        }
        0.5 * (lo + hi)
    }

    /// How far past the edge a stage biased at `bias_v` with a peak swing
    /// `swing_v` reaches `vg0` on its grid (where grid current starts), in
    /// swings.
    fn reserve(&self, bias_v: f64, swing_v: f64) -> f64 {
        ((self.vg0 - (bias_v + swing_v)) / swing_v).max(0.0)
    }
}

/// `S(z; p) = z / (1 + z^p)^(1/p)`, the engine's knee
/// (`crate::harmonics_clip`).
fn soft(z: f64, p: f64) -> f64 {
    z / (1.0 + z.powf(p)).powf(1.0 / p)
}

/// One half-wave's curve past the edge in the engine's form: grid divider
/// `(conduct, onset)`, then the limit `(headroom, knee)`.
#[derive(Clone, Copy, Debug)]
struct SideFit {
    headroom: f64,
    knee: f64,
    conduct: f64,
    onset: f64,
    /// Where the grid starts to conduct past the edge (from the bias).
    from: f64,
    /// RMS and largest error of the fitted curve against the device over
    /// the fit range, in full-scale output units.
    rms: f64,
    max: f64,
}

impl SideFit {
    fn excess(&self, t: f64) -> f64 {
        let tau = t - self.from;
        let v = if self.conduct >= 1.0 || tau <= 0.0 {
            t
        } else {
            self.from
                + self.conduct * tau
                + (1.0 - self.conduct) * self.onset * soft(tau / self.onset, 2.0)
        };
        if self.headroom <= 0.0 {
            0.0
        } else {
            self.headroom * soft(v / self.headroom, self.knee)
        }
    }
}

/// A preset's clip curve: both halves fitted, the blocking and recovery
/// time constants from the stage's coupling network.
struct ClipFit {
    device: &'static str,
    pos: SideFit,
    neg: SideFit,
    /// `(charge_ms, recover_ms)`.
    blocking: Option<(f64, f64)>,
    recovery_ms: Option<f64>,
    /// Device against fitted curve at a few points past each edge:
    /// `(u, device, fitted)`.
    checks: Vec<(f64, f64, f64)>,
    /// Blocking curves around the shifted rest points (`BlockingCurves`).
    curves: Option<ShiftedCurves>,
}

/// The bias shifts the blocking curves are taken at (swing units) and
/// their input span and points.
const BLOCK_SHIFTS: [f64; 7] = [0.1, 0.2, 0.35, 0.5, 0.75, 1.0, 1.5];
const BLOCK_SPAN: f64 = 4.0;
const BLOCK_POINTS: usize = 129;

/// `BlockingCurves`: per shift the transfer around the shifted rest point
/// less the curve at rest, both from their rest points over the at-rest
/// fundamental (the engine's units).
struct ShiftedCurves {
    deltas: Vec<Vec<f64>>,
    /// `R_L / (R_L + r_p)` and the primary's time constant, ms.
    load_follow: f64,
    load_ms: f64,
}

/// `at(c, x)`: the stage's output for input `x` with its bias moved `c`
/// swings toward cutoff and its rest point moved along the DC load line;
/// `at(0, x)` the stage at rest.
fn shifted_curves(at: &dyn Fn(f64, f64) -> f64, load_follow: f64, load_ms: f64) -> ShiftedCurves {
    let rest = |x: f64| at(0.0, x);
    let a1 = dct(rest)[1];
    let e0 = rest(0.0);
    let deltas = BLOCK_SHIFTS
        .iter()
        .map(|&c| {
            let ec = at(c, 0.0);
            (0..BLOCK_POINTS)
                .map(|j| {
                    let x = -BLOCK_SPAN + 2.0 * BLOCK_SPAN * j as f64 / (BLOCK_POINTS - 1) as f64;
                    ((at(c, x) - ec) - (rest(x) - e0)) / a1
                })
                .collect()
        })
        .collect();
    ShiftedCurves {
        deltas,
        load_follow,
        load_ms,
    }
}

/// Fit range past the edge (to +12 dB of drive) and its points.
const FIT_SPAN: f64 = 3.0;
const FIT_POINTS: usize = 300;

/// Nelder-Mead on `f` from `x0` (each coordinate's step `step`).
fn nelder_mead<const N: usize>(
    f: impl Fn(&[f64; N]) -> f64,
    x0: [f64; N],
    step: [f64; N],
) -> [f64; N] {
    let mut simplex: Vec<([f64; N], f64)> = Vec::with_capacity(N + 1);
    simplex.push((x0, f(&x0)));
    for i in 0..N {
        let mut x = x0;
        x[i] += step[i];
        simplex.push((x, f(&x)));
    }
    for _ in 0..4000 {
        simplex.sort_by(|a, b| a.1.total_cmp(&b.1));
        let (best, worst) = (simplex[0].1, simplex[N].1);
        if (worst - best).abs() <= 1e-15 * (1.0 + best.abs()) {
            break;
        }
        let mut c = [0.0; N];
        for (x, _) in &simplex[..N] {
            for i in 0..N {
                c[i] += x[i] / N as f64;
            }
        }
        let at =
            |t: f64| -> [f64; N] { std::array::from_fn(|i| c[i] + t * (simplex[N].0[i] - c[i])) };
        let r = at(-1.0);
        let fr = f(&r);
        if fr < simplex[0].1 {
            let e = at(-2.0);
            let fe = f(&e);
            simplex[N] = if fe < fr { (e, fe) } else { (r, fr) };
        } else if fr < simplex[N - 1].1 {
            simplex[N] = (r, fr);
        } else {
            let k = at(0.5);
            let fk = f(&k);
            if fk < simplex[N].1 {
                simplex[N] = (k, fk);
            } else {
                let b = simplex[0].0;
                for (x, fx) in simplex.iter_mut().skip(1) {
                    *x = std::array::from_fn(|i| b[i] + 0.5 * (x[i] - b[i]));
                    *fx = f(x);
                }
            }
        }
    }
    simplex.sort_by(|a, b| a.1.total_cmp(&b.1));
    simplex[0].0
}

/// Fit one side: `target(t)` is the device's output past the edge over the
/// curve's slope there (input units; what `SideFit::excess` models).
/// `grid`: the side conducts grid current (else `conduct` is 1).
fn fit_side(target: impl Fn(f64) -> f64, grid: Option<f64>, slope: f64) -> SideFit {
    let from = grid.unwrap_or(0.0);
    let grid = grid.is_some();
    let ts: Vec<f64> = (1..=FIT_POINTS)
        .map(|i| FIT_SPAN * i as f64 / FIT_POINTS as f64)
        .collect();
    let want: Vec<f64> = ts.iter().map(|&t| target(t)).collect();
    let make = |x: &[f64; 4]| SideFit {
        headroom: x[0].clamp(0.0, 8.0),
        knee: x[1].clamp(1.0, 32.0),
        conduct: if grid { x[2].clamp(0.0, 1.0) } else { 1.0 },
        onset: x[3].clamp(0.001, 1.0),
        from,
        rms: 0.0,
        max: 0.0,
    };
    let cost = |x: &[f64; 4]| {
        let s = make(x);
        let pen: f64 = (x[0] - s.headroom).powi(2)
            + (x[1] - s.knee).powi(2)
            + (x[2] - x[2].clamp(0.0, 1.0)).powi(2)
            + (x[3] - s.onset).powi(2);
        ts.iter()
            .zip(&want)
            .map(|(&t, &w)| (s.excess(t) - w).powi(2))
            .sum::<f64>()
            + 1e3 * pen
    };
    // A coarse grid, then the simplex from its best point.
    let mut best = ([0.5, 2.0, 0.5, 0.05], f64::INFINITY);
    for &h in &[0.05, 0.1, 0.2, 0.4, 0.7, 1.0, 1.5, 2.5, 4.0, 6.0, 8.0] {
        for &p in &[1.5, 2.0, 3.0, 5.0, 8.0, 16.0, 32.0] {
            for &r in if grid {
                &[0.02, 0.05, 0.1, 0.2, 0.4, 0.7][..]
            } else {
                &[1.0][..]
            } {
                for &w in if grid {
                    &[0.005, 0.02, 0.05, 0.15][..]
                } else {
                    &[0.05][..]
                } {
                    let x = [h, p, r, w];
                    let c = cost(&x);
                    if c < best.1 {
                        best = (x, c);
                    }
                }
            }
        }
    }
    let x = nelder_mead(cost, best.0, [0.05, 0.5, 0.05, 0.01]);
    let mut s = make(&x);
    let errs: Vec<f64> = ts
        .iter()
        .zip(&want)
        .map(|(&t, &w)| slope * (s.excess(t) - w))
        .collect();
    s.rms = (errs.iter().map(|e| e * e).sum::<f64>() / errs.len() as f64).sqrt();
    s.max = errs.iter().fold(0.0f64, |m, e| m.max(e.abs()));
    s
}

/// The engine's polynomial `F(u)` and `F'(u)` for the projected orders `h`.
fn engine_curve(h: &[f64; ORDERS + 1], u: f64) -> (f64, f64) {
    let (mut t0, mut t1, mut d0, mut d1) = (1.0, u, 0.0, 1.0);
    let (mut f, mut df) = (u, 1.0);
    for (k, &hk) in h.iter().enumerate().skip(2) {
        let t2 = 2.0 * u * t1 - t0;
        let d2 = 2.0 * t1 + 2.0 * u * d1 - d0;
        f += hk * (t2 - cheb_at_zero(k));
        df += hk * d2;
        (t0, t1, d0, d1) = (t1, t2, d1, d2);
    }
    (f, df)
}

/// Fit a device curve `curve(x)` (any `x`; `x = ±1` the stated swing) past
/// both edges in the engine's form (`crate::harmonics_clip`): the engine
/// continues its polynomial `F` from `F(±1)` with slope `F'(±1)`, so each
/// side's target is the device's `E(±(1 + t)) = (curve − curve(0)) / a1`
/// measured from `F(±1)` over that slope. `grid`: where each half starts
/// to conduct grid current past its edge, `(positive, negative)` (`None`:
/// it does not).
fn fit_clip(
    curve: &dyn Fn(f64) -> f64,
    h: &[f64; ORDERS + 1],
    grid: (Option<f64>, Option<f64>),
    device: &'static str,
    blocking: Option<(f64, f64)>,
    recovery_ms: Option<f64>,
) -> ClipFit {
    let a1 = dct(curve)[1];
    let g0 = curve(0.0);
    let e = |x: f64| (curve(x) - g0) / a1;
    let (fp, sp) = engine_curve(h, 1.0);
    let (fm, sm) = engine_curve(h, -1.0);
    let (sp, sm) = (sp.max(1e-9), sm.max(1e-9));
    let pos = fit_side(|t| (e(1.0 + t) - fp) / sp, grid.0, sp);
    let neg = fit_side(|t| (fm - e(-1.0 - t)) / sm, grid.1, sm);
    let checks = [1.25, 1.5, 2.0, 4.0]
        .into_iter()
        .flat_map(|u: f64| [u, -u])
        .map(|u| {
            let t = u.abs() - 1.0;
            let fit = if u > 0.0 {
                fp + sp * pos.excess(t)
            } else {
                fm - sm * neg.excess(t)
            };
            (u, e(u), fit)
        })
        .collect();
    ClipFit {
        device,
        pos,
        neg,
        blocking,
        recovery_ms,
        checks,
        curves: None,
    }
}

// ------------------------------------------------------- Chebyshev projection

/// DCT-II at Chebyshev nodes: `a[j] = 2/N sum f(cos theta_i) cos(j theta_i)`,
/// with `a[0]` halved. For a curve of degree <= N-1 this is exact.
fn dct<F>(curve: F) -> [f64; ORDERS + 1]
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
fn normalized_orders(mut a: [f64; ORDERS + 1]) -> [f64; ORDERS + 1] {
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
fn chebyshev_sum(c: &[f64; ORDERS + 1], x: f64) -> f64 {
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
fn cheb_at_zero(k: usize) -> f64 {
    if !k.is_multiple_of(2) {
        return 0.0;
    }
    if (k / 2).is_multiple_of(2) { 1.0 } else { -1.0 }
}

/// `T_k'(0)`: 0 for even k, `k (-1)^((k-1)/2)` for odd k.
fn cheb_deriv_at_zero(k: usize) -> f64 {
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
fn model_output(h: &[f64; ORDERS + 1], x: f64) -> f64 {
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
fn model_harmonics(h: &[f64; ORDERS + 1], a: f64) -> [f64; ORDERS + 1] {
    dct(|x| model_output(h, a * x))
}

/// Signed dB of an amplitude relative to the fundamental. Positive dB means
/// the harmonic is inverted relative to the fundamental; a value at or below
/// -120 dB is floored at -120.
fn signed_db(amplitude: f64) -> f64 {
    let magnitude = amplitude.abs();
    if magnitude < 10f64.powf(MIN_DB / 20.0) {
        return MIN_DB;
    }
    let db = 20.0 * magnitude.log10();
    let signed = if amplitude < 0.0 { -db } else { db };
    signed.clamp(MIN_DB, -MIN_DB)
}

// ------------------------------------------------------------------- presets

struct LevelCheck {
    input_dbfs: f64,
    fundamental_db: f64,
    h: [f64; ORDERS + 1],
}

struct Preset {
    name: &'static str,
    device: &'static str,
    operating_point: Vec<(&'static str, f64)>,
    h: [f64; ORDERS + 1],
    checks: Vec<LevelCheck>,
    source: String,
    /// The curve past the edge, fitted to the same device ([`fit_clip`]).
    clip: Option<ClipFit>,
}

impl Preset {
    /// With the clip curve fitted to `curve` (the same device, any input).
    fn with_curves(mut self, curves: Option<ShiftedCurves>) -> Self {
        if let Some(c) = &mut self.clip {
            c.curves = curves;
        }
        self
    }

    fn clipped(
        mut self,
        curve: &dyn Fn(f64) -> f64,
        grid: (Option<f64>, Option<f64>),
        device: &'static str,
        blocking: Option<(f64, f64)>,
        recovery_ms: Option<f64>,
    ) -> Self {
        self.clip = Some(fit_clip(
            curve,
            &self.h,
            grid,
            device,
            blocking,
            recovery_ms,
        ));
        self
    }
}

/// Project `curve(x)` (x = -1..1 is the stated grid swing) and build a preset.
fn preset_from_curve<F>(
    name: &'static str,
    device: &'static str,
    operating_point: Vec<(&'static str, f64)>,
    source: String,
    curve: F,
) -> Preset
where
    F: Fn(f64) -> f64,
{
    let h = normalized_orders(dct(curve));
    let checks = [-6.0, -12.0, -20.0]
        .into_iter()
        .map(|input_dbfs| {
            let a = model_harmonics(&h, 10f64.powf(input_dbfs / 20.0));
            LevelCheck {
                input_dbfs,
                fundamental_db: 20.0 * a[1].abs().log10(),
                h: std::array::from_fn(|k| if k < 2 { 0.0 } else { a[k] / a[1] }),
            }
        })
        .collect();
    Preset {
        name,
        device,
        operating_point,
        h,
        checks,
        source,
        clip: None,
    }
}

/// Single-ended triode common-cathode stage with a resistive plate load.
#[allow(clippy::too_many_arguments)]
fn triode_stage(
    name: &'static str,
    tube: Triode,
    supply_v: f64,
    load_ohm: f64,
    bias_v: f64,
    swing_v: f64,
    grid: GridDrive,
    blocking: Option<(f64, f64)>,
) -> Preset {
    let plate = |x: f64| tube.plate_voltage(supply_v, load_ohm, grid.vg(bias_v + swing_v * x));
    let vp_q = plate(0.0);
    let ip_q_ma = (supply_v - vp_q) / load_ohm * 1000.0;
    let v_out_pk = dct(plate)[1].abs();
    let source = format!(
        "{}; common cathode with resistive load, supply {} V, plate load {} kohm, \
         fixed bias {} V, grid swing +/-{} V peak ({:.1} V peak output) = 0 dBFS \
         (grid current ignored); quiescent plate {:.1} V at {:.2} mA; {}",
        tube.source(),
        supply_v,
        load_ohm / 1000.0,
        bias_v,
        swing_v,
        v_out_pk,
        vp_q,
        ip_q_ma,
        KOREN_URL
    );
    preset_from_curve(
        name,
        "triode common cathode",
        vec![
            ("supply_v", supply_v),
            ("load_ohm", load_ohm),
            ("bias_v", bias_v),
            ("grid_swing_v_peak", swing_v),
            ("output_v_peak", v_out_pk),
            ("quiescent_plate_v", vp_q),
            ("quiescent_current_ma", ip_q_ma),
        ],
        source,
        plate,
    )
    .clipped(
        &plate,
        (Some(grid.reserve(bias_v, swing_v)), None),
        "triode",
        blocking,
        None,
    )
}

/// Single-ended triode driver with a constant-current plate load: the plate
/// current source holds the DC point, and the AC load is the next stage's
/// grid resistor (an AC load line through the quiescent point).
#[allow(clippy::too_many_arguments)]
fn triode_ccs_stage(
    name: &'static str,
    tube: Triode,
    plate_v: f64,
    load_ac_ohm: f64,
    bias_v: f64,
    swing_v: f64,
    grid: GridDrive,
    blocking: Option<(f64, f64)>,
) -> Preset {
    let ip_q = tube.plate_current(plate_v, bias_v);
    let ip_q_ma = ip_q * 1000.0;
    let plate =
        |x: f64| tube.ac_plate_voltage(plate_v, ip_q, load_ac_ohm, grid.vg(bias_v + swing_v * x));
    let v_out_pk = dct(plate)[1].abs();
    let source = format!(
        "{}; common cathode with a constant-current plate load, quiescent plate {} V, \
         AC load {} kohm (the next grid's resistor), fixed bias {} V, grid swing +/-{} V \
         peak ({:.1} V peak output) = 0 dBFS (grid current ignored); quiescent current \
         {:.2} mA; {}",
        tube.source(),
        plate_v,
        load_ac_ohm / 1000.0,
        bias_v,
        swing_v,
        v_out_pk,
        ip_q_ma,
        KOREN_URL
    );
    preset_from_curve(
        name,
        "triode driver, constant-current load",
        vec![
            ("plate_v", plate_v),
            ("load_ac_ohm", load_ac_ohm),
            ("bias_v", bias_v),
            ("grid_swing_v_peak", swing_v),
            ("output_v_peak", v_out_pk),
            ("quiescent_current_ma", ip_q_ma),
        ],
        source,
        plate,
    )
    .clipped(
        &plate,
        (Some(grid.reserve(bias_v, swing_v)), None),
        "triode",
        blocking,
        None,
    )
}

/// Transformer-coupled single-ended class-A power triode stage on its AC load line.
#[allow(clippy::too_many_arguments)]
fn triode_ac_stage(
    name: &'static str,
    tube: Triode,
    plate_v: f64,
    load_ac_ohm: f64,
    bias_v: f64,
    swing_v: f64,
    grid: GridDrive,
    blocking: Option<(f64, f64)>,
) -> Preset {
    let ip_q = tube.plate_current(plate_v, bias_v);
    let ip_q_ma = ip_q * 1000.0;
    let plate =
        |x: f64| tube.ac_plate_voltage(plate_v, ip_q, load_ac_ohm, grid.vg(bias_v + swing_v * x));
    let v_out_pk = dct(plate)[1].abs();
    let power_w = v_out_pk * v_out_pk / (2.0 * load_ac_ohm);
    let source = format!(
        "{}; transformer-coupled class-A common cathode, plate supply {} V, AC load \
         {} kohm, fixed bias {} V, grid swing +/-{} V peak ({:.1} W into load) = 0 dBFS \
         (grid current ignored); quiescent {:.1} V at {:.1} mA; {}",
        tube.source(),
        plate_v,
        load_ac_ohm / 1000.0,
        bias_v,
        swing_v,
        power_w,
        plate_v,
        ip_q_ma,
        KOREN_URL
    );
    preset_from_curve(
        name,
        "single-ended power triode",
        vec![
            ("plate_v", plate_v),
            ("load_ac_ohm", load_ac_ohm),
            ("bias_v", bias_v),
            ("grid_swing_v_peak", swing_v),
            ("rated_power_w", power_w),
            ("quiescent_current_ma", ip_q_ma),
        ],
        source,
        plate,
    )
    .clipped(
        &plate,
        (Some(grid.reserve(bias_v, swing_v)), None),
        "triode",
        blocking,
        None,
    )
    .with_curves(blocking.map(|_| {
        // The coupling capacitor's charge moves the bias `c` swings toward
        // cutoff; the rest point moves along the DC load line (the
        // transformer primary's resistance: nearly vertical), and the stage
        // plays on its AC load line through that point.
        // r_p at the rest point, from the plate's slope.
        let h = 0.01;
        let rp = 2.0 * h
            / (tube.plate_current(plate_v + h, bias_v) - tube.plate_current(plate_v - h, bias_v));
        // The primary's time constant: its inductance over the plate's
        // resistance and the load in parallel, from its low corner.
        // The output mean follows over `L / R_L`; with the plate's own
        // response the loop settles over `L / (r_p ∥ R_L)`, the corner's.
        let follow = load_ac_ohm / (load_ac_ohm + rp);
        let load_ms = 1e3 / (2.0 * PI * PRIMARY_LOW_HZ) * (1.0 - follow);
        shifted_curves(
            &|c: f64, x: f64| {
                let vb = bias_v - c * swing_v;
                let mut ip = tube.plate_current(plate_v, vb);
                for _ in 0..60 {
                    ip = tube.plate_current(plate_v + (ip_q - ip) * PRIMARY_DC_OHM, vb);
                }
                let vp = plate_v + (ip_q - ip) * PRIMARY_DC_OHM;
                tube.ac_plate_voltage(vp, ip, load_ac_ohm, grid.vg(vb + swing_v * x))
            },
            follow,
            load_ms,
        )
    }))
}

/// The single-ended output transformer's primary resistance, ohm (the
/// circuit study's: its DC load line), and the low corner its inductance
/// makes with the plate and the load (the system's output stage).
const PRIMARY_DC_OHM: f64 = 466.0;
const PRIMARY_LOW_HZ: f64 = 15.0;

/// Transformer-coupled single-ended class-A power pentode stage on its AC load line.
#[allow(clippy::too_many_arguments)]
fn pentode_ac_stage(
    name: &'static str,
    tube: Pentode,
    plate_v: f64,
    screen_v: f64,
    load_ac_ohm: f64,
    bias_v: f64,
    swing_v: f64,
    grid: GridDrive,
    blocking: Option<(f64, f64)>,
) -> Preset {
    let ip_q = tube.plate_current(plate_v, bias_v, screen_v);
    let ip_q_ma = ip_q * 1000.0;
    let plate = |x: f64| {
        tube.ac_plate_voltage(
            plate_v,
            ip_q,
            load_ac_ohm,
            grid.vg(bias_v + swing_v * x),
            screen_v,
        )
    };
    let v_out_pk = dct(plate)[1].abs();
    let power_w = v_out_pk * v_out_pk / (2.0 * load_ac_ohm);
    let source = format!(
        "{}; transformer-coupled class-A common cathode, plate supply {} V, screen {} V, \
         AC load {} kohm, fixed bias {} V, grid swing +/-{} V peak ({:.1} W into load) = 0 dBFS \
         (grid current ignored); quiescent {:.1} V at {:.1} mA; {}",
        tube.source(),
        plate_v,
        screen_v,
        load_ac_ohm / 1000.0,
        bias_v,
        swing_v,
        power_w,
        plate_v,
        ip_q_ma,
        KOREN_URL
    );
    preset_from_curve(
        name,
        "single-ended power pentode",
        vec![
            ("plate_v", plate_v),
            ("screen_v", screen_v),
            ("load_ac_ohm", load_ac_ohm),
            ("bias_v", bias_v),
            ("grid_swing_v_peak", swing_v),
            ("rated_power_w", power_w),
            ("quiescent_current_ma", ip_q_ma),
        ],
        source,
        plate,
    )
    .clipped(
        &plate,
        (Some(grid.reserve(bias_v, swing_v)), None),
        "pentode",
        blocking,
        None,
    )
}

/// Two transformer-coupled class-A power triode halves in push-pull difference.
/// `second_half_gain_db` is the gain error of the inverting half: 0 dB is
/// perfectly balanced, even orders cancel.
#[allow(clippy::too_many_arguments)]
fn push_pull_ac_stage(
    name: &'static str,
    tube: Triode,
    plate_v: f64,
    load_ac_ohm_per_half: f64,
    bias_v: f64,
    swing_v: f64,
    second_half_gain_db: f64,
    grid: GridDrive,
    blocking: Option<(f64, f64)>,
) -> Preset {
    let ip_q = tube.plate_current(plate_v, bias_v);
    let ip_q_ma = ip_q * 1000.0;
    let half = |x: f64| {
        tube.ac_plate_voltage(
            plate_v,
            ip_q,
            load_ac_ohm_per_half,
            grid.vg(bias_v + swing_v * x),
        )
    };
    let gain = 10f64.powf(second_half_gain_db / 20.0);
    let diff = move |x: f64| half(x) - gain * half(-x);
    let v_pp_pk = dct(diff)[1].abs();
    let load_pp_ohm = 2.0 * load_ac_ohm_per_half;
    let power_w = v_pp_pk * v_pp_pk / (2.0 * load_pp_ohm);
    let source = format!(
        "{}; transformer-coupled class-A push-pull pair, plate supply {} V, \
         {} kohm plate-to-plate ({} kohm per half), fixed bias {} V, grid swing +/-{} V \
         peak per half ({:.1} W into load) = 0 dBFS (grid current ignored); \
         second-half gain {:+.1} dB; quiescent {:.1} V at {:.1} mA per tube; {}",
        tube.source(),
        plate_v,
        load_pp_ohm / 1000.0,
        load_ac_ohm_per_half / 1000.0,
        bias_v,
        swing_v,
        power_w,
        second_half_gain_db,
        plate_v,
        ip_q_ma,
        KOREN_URL
    );
    preset_from_curve(
        name,
        "push-pull power triode pair",
        vec![
            ("halves", 2.0),
            ("plate_v", plate_v),
            ("load_pp_ohm", load_pp_ohm),
            ("bias_v", bias_v),
            ("grid_swing_v_peak", swing_v),
            ("second_half_gain_db", second_half_gain_db),
            ("rated_power_w", power_w),
            ("quiescent_current_ma", ip_q_ma),
        ],
        source,
        diff,
    )
    .clipped(
        &diff,
        (
            Some(grid.reserve(bias_v, swing_v)),
            Some(grid.reserve(bias_v, swing_v)),
        ),
        "triode",
        blocking,
        None,
    )
}

/// Single-ended class-A MOSFET power stage with local degeneration and no
/// global feedback: square-law drain current `i = K (v_gs - V_t)^2` above
/// threshold, the resistance in the source `R_s` giving local feedback,
/// `v_in = v_gs + R_s i` (a source follower's `R_s` is its load).
/// `degeneration` is `g_m R_s` at the quiescent point
/// (`g_m = 2 sqrt(K I_q)`), `swing` the peak drain-current excursion over
/// `I_q` at full scale (below 1: class A, never cut off).
/// Normalised (K = 1, I_q = 1): the levels depend only on the two ratios.
fn mosfet_class_a_stage(name: &'static str, degeneration: f64, swing: f64) -> Preset {
    let (k, iq) = (1.0f64, 1.0f64);
    let v_ov = (iq / k).sqrt();
    let rs = degeneration / (2.0 * (k * iq).sqrt());
    // The input at the quiescent point, and the drain current for an input.
    let v_in_q = v_ov + rs * iq;
    let current = |v_in: f64| {
        // v_in = u + R_s K u^2, u = v_gs - V_t >= 0.
        if v_in <= 0.0 {
            return 0.0;
        }
        let u = if rs > 0.0 {
            (-1.0 + (1.0 + 4.0 * rs * k * v_in).sqrt()) / (2.0 * rs * k)
        } else {
            v_in
        };
        k * u * u
    };
    // The input amplitude whose positive peak lifts the current by `swing`.
    let target = iq * (1.0 + swing);
    let (mut lo, mut hi) = (0.0, 10.0 * v_in_q);
    for _ in 0..100 {
        let a = 0.5 * (lo + hi);
        if current(v_in_q + a) < target {
            lo = a;
        } else {
            hi = a;
        }
    }
    let amp = 0.5 * (lo + hi);
    let i_min = current(v_in_q - amp) / iq;
    let source = format!(
        "Square-law MOSFET (i = K (v_gs - V_t)^2); single-ended class-A stage with local \
         degeneration g_m R_s = {degeneration} (a source follower into its load) and no \
         global feedback; drain \
         current swings +{:.0} % / -{:.0} % of the quiescent current at 0 dBFS (rated \
         output, never cut off)",
        100.0 * swing,
        100.0 * (1.0 - i_min)
    );
    preset_from_curve(
        name,
        "single-ended class-A MOSFET",
        vec![
            ("degeneration_gm_rs", degeneration),
            ("current_swing_up", swing),
            ("current_swing_down", 1.0 - i_min),
        ],
        source,
        move |x: f64| current(v_in_q + amp * x) - iq,
    )
    .clipped(
        // Past the edge: the drain current runs to zero (cutoff) on one
        // half, and the output reaches its rail on the other, the supply
        // MOSFET_RAIL times the rated swing (the follower's drop at full
        // current included).
        &move |x: f64| (current(v_in_q + amp * x) - iq).min(MOSFET_RAIL * swing * iq),
        (None, None),
        "solid_state",
        None,
        None,
    )
}

/// A class-A follower's rail over its rated output swing: the class A
/// MOSFET reference circuit reaches +19.9 V from a 20 V rail at a 12.8 V
/// rated peak; its other half stops where the drain current runs out
/// (-I_q R, -15.9 V on 8 ohm).
const MOSFET_RAIL: f64 = 19.9 / 12.8;

/// EKV FET model (`i = K [F(v_gs - V_t) - F(v_gd - V_t)] (1 + lambda |v_ds|)`),
/// smooth across square-law saturation, triode and subthreshold (Enz,
/// Krummenacher and Vittoz, 1995), matching `examples/harm_circuit_mosfet`.
#[derive(Clone, Copy)]
pub(crate) struct EkvFet {
    k: f64,
    vt: f64,
    s: f64,
    lambda: f64,
}

impl EkvFet {
    fn f(&self, x: f64) -> (f64, f64) {
        let z = x / self.s;
        let l = softplus(z);
        let sig = if z >= 0.0 {
            1.0 / (1.0 + (-z).exp())
        } else {
            let e = z.exp();
            e / (1.0 + e)
        };
        (self.s * self.s * l * l, 2.0 * self.s * l * sig)
    }

    /// `(i_d, di/dv_gs, di/dv_ds)`.
    fn id(&self, vgs: f64, vds: f64) -> (f64, f64, f64) {
        let (ff, dff) = self.f(vgs - self.vt);
        let (fr, dfr) = self.f(vgs - vds - self.vt);
        let base = self.k * (ff - fr);
        let m = 1.0 + self.lambda * vds.abs();
        let dm = self.lambda * vds.signum();
        (
            base * m,
            self.k * (dff - dfr) * m,
            self.k * dfr * m + base * dm,
        )
    }

    fn vgs_for(&self, i: f64, vds: f64) -> f64 {
        let (mut lo, mut hi) = (self.vt - 3.0, self.vt + 40.0);
        for _ in 0..120 {
            let m = 0.5 * (lo + hi);
            if self.id(m, vds).0 < i {
                lo = m;
            } else {
                hi = m;
            }
        }
        0.5 * (lo + hi)
    }

    fn gm_at(&self, i: f64, vds: f64) -> f64 {
        let v = self.vgs_for(i, vds);
        self.id(v, vds).1
    }

    fn k_for_gm(gm: f64, i: f64, vds: f64, vt: f64, s: f64, lambda: f64) -> f64 {
        let (mut lo, mut hi) = (1e-3f64.ln(), 1e3f64.ln());
        for _ in 0..100 {
            let m = 0.5 * (lo + hi);
            let f = Self {
                k: m.exp(),
                vt,
                s,
                lambda,
            };
            if f.gm_at(i, vds) < gm {
                lo = m;
            } else {
                hi = m;
            }
        }
        (0.5 * (lo + hi)).exp()
    }
}

/// Shared-node complementary class-A MOSFET source-follower pair: N and P
/// devices biased at `iq` each through explicit source resistors `rs` into a
/// shared output node, with `±rail` supplies, channel-length modulation
/// `lambda`, `z_out` small-signal output impedance, and `mismatch_db` P-over-N
/// `g_m` mismatch. In a matched square-law pair one device cuts off at `4 I_q`.
#[derive(Clone, Copy)]
pub(crate) struct SharedPpMosfet {
    n: EkvFet,
    p: EkvFet,
    iq: f64,
    rs: f64,
    rail: f64,
    source_ohm: f64,
    vgs_n0: f64,
    vsg_p0: f64,
    /// Input peak amplitude producing `v_out_pk` fundamental into `load_ohm`.
    vin_pk: f64,
}

impl SharedPpMosfet {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        iq: f64,
        rs: f64,
        rail: f64,
        source_ohm: f64,
        lambda: f64,
        mismatch_db: f64,
        load_ohm: f64,
        v_out_pk: f64,
    ) -> Self {
        let vt = 4.0;
        let s = 2.0 * 1.6 * 0.02585;
        let ratio = 10f64.powf(mismatch_db / 20.0);
        let gds = lambda * iq / (1.0 + lambda * rail);
        let z_of = |gm_n: f64| {
            let branch = |gm: f64| 1.0 / (1.0 / (gm + gds) + rs);
            1.0 / (branch(gm_n) + branch(gm_n * ratio))
        };
        let (mut lo, mut hi) = (1e-3f64, 1e3f64);
        for _ in 0..160 {
            let m = (lo * hi).sqrt();
            if z_of(m) > source_ohm {
                lo = m;
            } else {
                hi = m;
            }
        }
        let gm_n = (lo * hi).sqrt();
        let gm_p = gm_n * ratio;
        let n = EkvFet {
            k: EkvFet::k_for_gm(gm_n, iq, rail, vt, s, lambda),
            vt,
            s,
            lambda,
        };
        let p = EkvFet {
            k: EkvFet::k_for_gm(gm_p, iq, rail, vt, s, lambda),
            vt,
            s,
            lambda,
        };
        let vgs_n0 = n.vgs_for(iq, rail - iq * rs);
        let vsg_p0 = p.vgs_for(iq, rail - iq * rs);
        let mut stage = Self {
            n,
            p,
            iq,
            rs,
            rail,
            source_ohm,
            vgs_n0,
            vsg_p0,
            vin_pk: v_out_pk * (1.0 + source_ohm / load_ohm),
        };
        for _ in 0..8 {
            let a1 = dct(|x| stage.vout(stage.vin_pk * x, load_ohm))[1];
            stage.vin_pk *= v_out_pk / a1;
        }
        stage
    }

    fn branch_current(&self, fet: &EkvFet, v_g_rel: f64, v_d_rel: f64) -> (f64, f64) {
        let mut i = self.iq;
        for _ in 0..30 {
            let (val, dg, dd) = fet.id(v_g_rel - i * self.rs, v_d_rel - i * self.rs);
            let res = val - i;
            let df = -(dg + dd) * self.rs - 1.0;
            if res.abs() < 1e-13 {
                // di/dv_out = -(dg + dd) / (1 + (dg + dd) rs) for N (sign handled by caller).
                let g_eff = (dg + dd) / (1.0 + (dg + dd) * self.rs);
                return (i, g_eff);
            }
            i = (i - res / df).max(0.0);
        }
        let (_, dg, dd) = fet.id(v_g_rel - i * self.rs, v_d_rel - i * self.rs);
        (i, (dg + dd) / (1.0 + (dg + dd) * self.rs))
    }

    /// Output voltage into `load_ohm` for input `v_in` (V).
    pub(crate) fn vout(&self, v_in: f64, load_ohm: f64) -> f64 {
        let vgn = v_in + self.vgs_n0 + self.iq * self.rs;
        let vgp = v_in - (self.vsg_p0 + self.iq * self.rs);
        let mut vo = v_in * load_ohm / (load_ohm + self.source_ohm);
        for _ in 0..30 {
            let (i_n, g_n) = self.branch_current(&self.n, vgn - vo, self.rail - vo);
            let (i_p, g_p) = self.branch_current(&self.p, vo - vgp, vo + self.rail);
            let res = i_n - i_p - vo / load_ohm;
            if res.abs() < 1e-12 {
                return vo;
            }
            let df = -(g_n + g_p + 1.0 / load_ohm);
            vo = (vo - res / df).clamp(-self.rail + 0.01, self.rail - 0.01);
        }
        vo
    }

    /// Output voltage at normalised input `x` (`|x| <= 1`) into `load_ohm`.
    pub(crate) fn vout_norm(&self, x: f64, load_ohm: f64) -> f64 {
        self.vout(self.vin_pk * x, load_ohm)
    }
}

/// Complementary push-pull class-A MOSFET source-follower pair on a shared
/// output node with explicit source resistors `rs`, `±rail` supplies,
/// channel-length modulation `lambda`, and `mismatch_db` P-over-N `g_m`
/// mismatch (matching the circuit reference `harm_circuit_mosfet`).
fn mosfet_pp_class_a_stage(name: &'static str) -> Preset {
    let (iq, rs, rail, source_ohm, lambda, mismatch_db, load_ohm, v_out_pk) =
        (1.0, 0.1, 20.0, 0.27, 0.002, 0.5, 8.0, 12.8);
    let pair = SharedPpMosfet::new(
        iq,
        rs,
        rail,
        source_ohm,
        lambda,
        mismatch_db,
        load_ohm,
        v_out_pk,
    );
    let source = format!(
        "EKV complementary class-A MOSFET source-follower pair on a shared output node \
         (V_t = 4 V, K_n = {:.3} / K_p = {:.3} A/V^2, g_m mismatch {:+.1} dB, lambda = {}/V, \
         I_q = {} A each, R_s = {} ohm per source, z_out = {} ohm, +/-{} V rails); \
         {:.1} V peak ({:.2} W) into {} ohm at 0 dBFS, no global feedback",
        pair.n.k,
        pair.p.k,
        mismatch_db,
        lambda,
        iq,
        rs,
        source_ohm,
        rail,
        v_out_pk,
        v_out_pk * v_out_pk / (2.0 * load_ohm),
        load_ohm
    );
    preset_from_curve(
        name,
        "push-pull class-A MOSFET",
        vec![
            ("halves", 2.0),
            ("quiescent_current_a", iq),
            ("source_resistor_ohm", rs),
            ("output_impedance_ohm", source_ohm),
            ("k_n", pair.n.k),
            ("k_p", pair.p.k),
            ("gm_mismatch_db", mismatch_db),
            ("lambda_per_v", lambda),
            ("rail_v", rail),
            ("load_ohm", load_ohm),
            ("output_v_peak", v_out_pk),
        ],
        source,
        move |x: f64| pair.vout_norm(x, load_ohm),
    )
    // Past the edge the pair's own solve: one device cuts off at `4 I_q`
    // of load current (the other carries it all) and the output then
    // rises at one device's slope until the follower reaches its rail.
    .clipped(
        &move |x: f64| pair.vout_norm(x, load_ohm),
        (None, None),
        "solid_state",
        None,
        None,
    )
}

/// Degenerated N-JFET common-source front-end stage driving a class-A MOSFET
/// follower gate (matching `harm_circuit_mosfet`: `I_DSS = 24 mA`,
/// `V_p = -1.2 V`, `12 mA` standing, `g_m R_s = 15`, `+36 / -20 V` rails,
/// `13.23 V` peak drain swing = 0 dBFS rated output into 8 ohm).
fn jfet_driver_stage(name: &'static str) -> Preset {
    let (idss, vp, iq, degen, lambda, v_pos, v_neg) =
        (0.024, -1.2, 0.012, 15.0, 0.005, 36.0, -20.0);
    let jfet = EkvFet {
        k: idss / (vp * vp),
        vt: vp,
        s: 2.0 * 1.3 * 0.02585,
        lambda,
    };
    let gm_j = jfet.gm_at(iq, 15.0);
    let r_sj = degen / gm_j;
    let v_s0 = v_neg + iq * r_sj;
    // Idle drain sits at the single-ended follower's gate voltage (~5.08 V).
    let g_se = 1.0 / 0.27 - (0.002 * 2.0 / (1.0 + 0.002 * 20.0)) - 1.0 / 2000.0;
    let se_fet = EkvFet {
        k: EkvFet::k_for_gm(g_se, 2.0, 20.0, 4.0, 2.0 * 1.6 * 0.02585, 0.002),
        vt: 4.0,
        s: 2.0 * 1.6 * 0.02585,
        lambda: 0.002,
    };
    let v_gate0 = se_fet.vgs_for(2.0, 20.0);
    let vds_j0 = v_gate0 - v_s0;
    let vgs_j0 = jfet.vgs_for(iq, vds_j0);
    let v_gb = v_s0 + vgs_j0;
    let r_d = (v_pos - v_gate0) / iq;
    let drain_ac = move |v_in_ac: f64| {
        let vg = v_gb + v_in_ac;
        let mut i = iq;
        for _ in 0..30 {
            let vs = v_neg + i * r_sj;
            let vd = v_pos - i * r_d;
            let (val, dg, dd) = jfet.id(vg - vs, vd - vs);
            let res = val - i;
            if res.abs() < 1e-14 {
                break;
            }
            let df = -dg * r_sj - dd * (r_d + r_sj) - 1.0;
            i = (i - res / df).max(0.0);
        }
        v_gate0 - (v_pos - i * r_d)
    };
    // Gate swing needed to drive the follower to 12.8 V peak into 8 ohm.
    let target_gate = 12.8 * (1.0 + 0.27 / 8.0);
    let mut vin_pk = target_gate * (r_sj / r_d);
    for _ in 0..8 {
        let a1 = dct(|x| drain_ac(vin_pk * x))[1].abs();
        vin_pk *= target_gate / a1;
    }
    let source = format!(
        "EKV N-JFET common-source front end (I_DSS = {:.0} mA, V_p = {} V, I_q = {:.0} mA, \
         g_m R_s = {degen}, lambda = {lambda}/V, R_s = {:.0} ohm to {v_neg} V, R_d = {:.0} ohm \
         to +{v_pos} V); {:.1} V peak drain swing ({:.2} V peak input) = 0 dBFS, no global feedback",
        idss * 1e3,
        vp,
        iq * 1e3,
        r_sj,
        r_d,
        target_gate,
        vin_pk
    );
    preset_from_curve(
        name,
        "single-ended class-A JFET driver",
        vec![
            ("idss_ma", idss * 1e3),
            ("pinch_off_v", vp),
            ("quiescent_current_ma", iq * 1e3),
            ("degeneration_gm_rs", degen),
            ("source_resistor_ohm", r_sj),
            ("drain_resistor_ohm", r_d),
            ("drain_swing_v_peak", target_gate),
        ],
        source,
        move |x: f64| drain_ac(vin_pk * x),
    )
    // Past the edge the drain's own limits, asymmetric: on one half the
    // JFET cuts off and the drain rises toward its supply through `R_d`;
    // on the other the drain falls until the JFET leaves saturation
    // (`v_ds` collapses), about 1.5 dB past the rated swing.
    .clipped(
        &move |x: f64| drain_ac(vin_pk * x),
        (None, None),
        "solid_state",
        None,
        None,
    )
}

/// Output-transformerless (OTL) triode cathode follower AC-coupled to a
/// headphone load through its quiescent operating point.
fn triode_cf_stage(
    name: &'static str,
    tube: Triode,
    plate_to_cathode_v: f64,
    load_ac_ohm: f64,
    bias_v: f64,
    swing_v: f64,
) -> Preset {
    let ip_q = tube.plate_current(plate_to_cathode_v, bias_v);
    let ip_q_ma = ip_q * 1000.0;
    let h = 1e-3;
    let di_dvp = (tube.plate_current(plate_to_cathode_v + h, bias_v)
        - tube.plate_current(plate_to_cathode_v - h, bias_v))
        / (2.0 * h);
    let di_dvg = (tube.plate_current(plate_to_cathode_v, bias_v + h)
        - tube.plate_current(plate_to_cathode_v, bias_v - h))
        / (2.0 * h);
    let rout_ohm = 1.0 / (di_dvg + di_dvp);
    let cathode = |x: f64| {
        tube.cf_cathode_voltage(plate_to_cathode_v, ip_q, bias_v, load_ac_ohm, swing_v * x)
    };
    let v_out_pk = dct(cathode)[1].abs();
    let power_mw = v_out_pk * v_out_pk / (2.0 * load_ac_ohm) * 1000.0;
    let source = format!(
        "{}; OTL cathode follower AC-coupled to {} ohm load, quiescent plate-to-cathode {} V, \
         bias {} V ({:.1} mA, output impedance {:.0} ohm), grid swing +/-{} V peak ({:.1} V peak / \
         {:.0} mW into load) = 0 dBFS; {}",
        tube.source(),
        load_ac_ohm,
        plate_to_cathode_v,
        bias_v,
        ip_q_ma,
        rout_ohm,
        swing_v,
        v_out_pk,
        power_mw,
        KOREN_URL
    );
    preset_from_curve(
        name,
        "OTL triode cathode follower",
        vec![
            ("plate_to_cathode_v", plate_to_cathode_v),
            ("load_ac_ohm", load_ac_ohm),
            ("bias_v", bias_v),
            ("grid_swing_v_peak", swing_v),
            ("output_v_peak", v_out_pk),
            ("output_impedance_ohm", rout_ohm),
            ("quiescent_current_ma", ip_q_ma),
        ],
        source,
        cathode,
    )
    // Past the edge the follower's own solve: the tube cuts off on one
    // half (the AC-coupled load then sinks at most `I_q R_L`); on the other
    // the grid rises above the cathode and draws current through the
    // driver's source impedance, which holds the grid near the cathode, so
    // the swing stops rising.
    .clipped(
        &otl_driven(tube, plate_to_cathode_v, ip_q, bias_v, load_ac_ohm, swing_v),
        (Some(otl_grid_onset(&cathode, bias_v, swing_v)), None),
        "triode",
        None,
        None,
    )
}

/// The OTL follower's driver: a high-mu plate's source impedance, ohm.
const OTL_DRIVER_OHM: f64 = 40_000.0;

/// The cathode follower's output for input `x` with grid current: the grid
/// (AC volts `vg`) sits where the source `swing x` minus its drop across
/// [`OTL_DRIVER_OHM`] meets the grid current the grid-to-cathode voltage
/// draws (Child law, `GridDrive`).
fn otl_driven(
    tube: Triode,
    vak_q: f64,
    ip_q: f64,
    bias_v: f64,
    load_ac_ohm: f64,
    swing_v: f64,
) -> impl Fn(f64) -> f64 {
    let grid = GridDrive {
        rs: OTL_DRIVER_OHM,
        k: 800.0,
        vg0: 0.0,
    };
    move |x: f64| {
        let vs = swing_v * x;
        let vk = |vg: f64| tube.cf_cathode_voltage(vak_q, ip_q, bias_v, load_ac_ohm, vg);
        let drop = |vg: f64| {
            let vgk = bias_v + vg - vk(vg) - grid.vg0;
            if vgk > 0.0 {
                vgk.powf(1.5) / grid.k * grid.rs
            } else {
                0.0
            }
        };
        if drop(vs) <= 0.0 {
            return vk(vs);
        }
        let (mut lo, mut hi) = (vs.min(0.0), vs);
        for _ in 0..80 {
            let vg = 0.5 * (lo + hi);
            if vg + drop(vg) < vs {
                lo = vg;
            } else {
                hi = vg;
            }
        }
        vk(0.5 * (lo + hi))
    }
}

/// Where the follower's grid rises above its cathode, in swings past the
/// edge (0 if it already does at the edge).
fn otl_grid_onset(cathode: &dyn Fn(f64) -> f64, bias_v: f64, swing_v: f64) -> f64 {
    let vgk = |x: f64| bias_v + swing_v * x - cathode(x);
    if vgk(1.0) >= 0.0 {
        return 0.0;
    }
    let (mut lo, mut hi) = (1.0, 16.0);
    for _ in 0..80 {
        let m = 0.5 * (lo + hi);
        if vgk(m) < 0.0 {
            lo = m;
        } else {
            hi = m;
        }
    }
    0.5 * (lo + hi) - 1.0
}

/// Ideal differential pair: `y = tanh(g x)`, odd orders only.
fn differential_pair(name: &'static str, gain: f64) -> Preset {
    let thermal_mv = 25.85;
    let full_scale_mv = 2.0 * thermal_mv * gain;
    let source = format!(
        "Ideal differential pair (exponential BJT pair), y = tanh(g x), g = {}, \
         x = v_id / (2 V_T), 2 V_T = {:.2} mV at 300 K; full-scale input {:.1} mV peak \
         = 0 dBFS; odd orders only, no DC",
        gain,
        2.0 * thermal_mv,
        full_scale_mv
    );
    preset_from_curve(
        name,
        "differential pair",
        vec![
            ("tanh_gain", gain),
            ("thermal_voltage_mv", thermal_mv),
            ("input_full_scale_mv_peak", full_scale_mv),
        ],
        source,
        move |x| (gain * x).tanh(),
    )
    // The tail current bounds the pair: `tanh` past the edge too.
    .clipped(
        &move |x: f64| (gain * x).tanh(),
        (None, None),
        "solid_state",
        None,
        None,
    )
}

/// Coupling capacitors, in ms per ohm (`R C` in ms).
const COUPLING_100N: f64 = 0.1e-6 * 1e3;
const COUPLING_220N: f64 = 0.22e-6 * 1e3;
const COUPLING_470N: f64 = 0.47e-6 * 1e3;

/// Operating points: each stage is anchored near its clean full rated output
/// (just below grid current for triodes, above the screen knee for the power
/// pentode), so system presets back off `drive_db` to realistic listening or
/// line-level peaks.
fn presets() -> Vec<Preset> {
    vec![
        triode_stage(
            "single-ended triode, high-mu",
            HIGH_MU_TRIODE,
            300.0,
            100_000.0,
            -1.5,
            1.0,
            // Fed from a line source (about 1 kohm), no coupling capacitor.
            GridDrive {
                rs: 1_000.0,
                k: 8_000.0,
                vg0: 0.0,
            },
            None,
        ),
        triode_ac_stage(
            "single-ended triode, low-mu",
            POWER_TRIODE,
            350.0,
            4_000.0,
            -73.0,
            71.0,
            // Driven by a medium-mu driver (about 7.7 kohm) through a 1 kohm
            // stopper, 0.47 uF into a 150 kohm grid leak; its grid conducts
            // from about -0.5 V at 6e-4 A/V^1.5 (the circuit study's values:
            // grid current from +5.2 dBFS in `set_amp`).
            GridDrive {
                rs: 8_700.0,
                k: 1.0 / 6e-4,
                vg0: -0.5,
            },
            Some((COUPLING_470N * (7_700.0 + 1_000.0), COUPLING_470N * 150e3)),
        ),
        triode_ccs_stage(
            "single-ended triode, driver",
            LINE_TRIODE,
            200.0,
            150_000.0,
            -6.0,
            5.5,
            // Driven by an input triode (about 38 kohm), 0.1 uF into 470
            // kohm.
            GridDrive {
                rs: 38_000.0,
                k: 3_000.0,
                vg0: 0.0,
            },
            Some((COUPLING_100N * (38_000.0 + 2_000.0), COUPLING_100N * 470e3)),
        ),
        triode_stage(
            "single-ended triode, line stage",
            LINE_TRIODE,
            250.0,
            22_000.0,
            -6.0,
            2.0,
            GridDrive {
                rs: 38_000.0,
                k: 3_000.0,
                vg0: 0.0,
            },
            Some((COUPLING_100N * (38_000.0 + 2_000.0), COUPLING_100N * 470e3)),
        ),
        pentode_ac_stage(
            "single-ended pentode",
            POWER_PENTODE,
            350.0,
            250.0,
            3_000.0,
            -22.0,
            10.0,
            // Driven by a pentode or high-mu driver (about 20 kohm), 0.1 uF
            // into 220 kohm.
            GridDrive {
                rs: 20_000.0,
                k: 800.0,
                vg0: 0.0,
            },
            Some((COUPLING_100N * (20_000.0 + 1_000.0), COUPLING_100N * 220e3)),
        ),
        push_pull_ac_stage(
            "push-pull triode, balanced",
            POWER_TRIODE,
            350.0,
            2_500.0,
            -70.0,
            68.0,
            0.0,
            // Driven by a phase splitter and driver (about 5 kohm), 0.22 uF
            // into 100 kohm.
            GridDrive {
                rs: 5_000.0,
                k: 800.0,
                vg0: 0.0,
            },
            Some((COUPLING_220N * (5_000.0 + 1_000.0), COUPLING_220N * 100e3)),
        ),
        push_pull_ac_stage(
            "push-pull triode, 1 dB imbalance",
            POWER_TRIODE,
            350.0,
            2_500.0,
            -70.0,
            68.0,
            1.0,
            GridDrive {
                rs: 5_000.0,
                k: 800.0,
                vg0: 0.0,
            },
            Some((COUPLING_220N * (5_000.0 + 1_000.0), COUPLING_220N * 100e3)),
        ),
        differential_pair("differential pair, odd-order", 1.0),
        mosfet_class_a_stage("single-ended MOSFET, class A", 30.0, 0.8),
        mosfet_pp_class_a_stage("push-pull MOSFET, class A"),
        jfet_driver_stage("single-ended JFET, driver"),
        triode_cf_stage(
            "OTL triode cathode follower",
            OTL_TRIODE,
            135.0,
            300.0,
            -45.0,
            30.0,
        ),
    ]
}

// ---------------------------------------------------------------------- JSON

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c < ' ' => write!(out, "\\u{:04x}", c as u32).unwrap(),
            c => out.push(c),
        }
    }
    out
}

/// Fixed-point JSON number; `-0.0` is normalised so the output has no `-0.000`.
fn num(v: f64, decimals: usize) -> String {
    let v = if v == 0.0 { 0.0 } else { v };
    if v.is_finite() {
        format!("{:.*}", decimals, v)
    } else {
        "null".to_string()
    }
}

fn harmonics_json(h: &[f64; ORDERS + 1]) -> String {
    let mut out = String::from("{");
    for (k, &hk) in h.iter().enumerate().skip(2) {
        if k > 2 {
            out.push_str(", ");
        }
        write!(out, "\"h{k}\": {}", num(signed_db(hk), 3)).unwrap();
    }
    out.push('}');
    out
}

fn side_json(s: &SideFit) -> String {
    format!(
        "{{\"headroom\": {}, \"knee\": {}, \"conduct\": {}, \"onset\": {}, \"conduct_from\": {}, \"fit_rms\": {}, \"fit_max\": {}}}",
        num(s.headroom, 4),
        num(s.knee, 3),
        num(s.conduct, 4),
        num(s.onset, 4),
        num(s.from, 4),
        num(s.rms, 5),
        num(s.max, 5)
    )
}

fn clip_json(c: &ClipFit) -> String {
    let mut out = format!(
        "{{\"device\": \"{}\", \"positive\": {}, \"negative\": {}",
        c.device,
        side_json(&c.pos),
        side_json(&c.neg)
    );
    if let Some((charge, recover)) = c.blocking {
        write!(
            out,
            ", \"blocking\": {{\"charge_ms\": {}, \"recover_ms\": {}",
            num(charge, 3),
            num(recover, 3)
        )
        .unwrap();
        if let Some(sc) = &c.curves {
            let list =
                |v: &[f64], d: usize| v.iter().map(|x| num(*x, d)).collect::<Vec<_>>().join(", ");
            write!(
                out,
                ", \"curves\": {{\"shifts\": [{}], \"span\": {}, \"deltas\": [{}], \"load_follow\": {}, \"load_ms\": {}}}",
                list(&BLOCK_SHIFTS, 3),
                num(BLOCK_SPAN, 3),
                sc.deltas.iter().map(|t| format!("[{}]", list(t, 5))).collect::<Vec<_>>().join(", "),
                num(sc.load_follow, 4),
                num(sc.load_ms, 3)
            )
            .unwrap();
        }
        out.push('}');
    }
    if let Some(r) = c.recovery_ms {
        write!(out, ", \"recovery_ms\": {}", num(r, 3)).unwrap();
    }
    out.push_str(", \"checks\": [");
    for (i, (u, dev, fit)) in c.checks.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        write!(
            out,
            "{{\"u\": {}, \"device\": {}, \"fitted\": {}}}",
            num(*u, 2),
            num(*dev, 4),
            num(*fit, 4)
        )
        .unwrap();
    }
    out.push_str("]}");
    out
}

fn operating_point_json(op: &[(&str, f64)]) -> String {
    let mut out = String::from("{");
    for (i, (key, value)) in op.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        write!(out, "\"{key}\": {}", num(*value, 3)).unwrap();
    }
    out.push('}');
    out
}

fn emit_json(presets: &[Preset]) -> String {
    let mut out = String::new();
    writeln!(out, "{{").unwrap();
    writeln!(out, "  \"schema\": \"audivane-harmonics-presetgen/1\",").unwrap();
    writeln!(
        out,
        "  \"reference\": {{\"level_dbfs\": 0.000, \"frequency_hz\": 1000.000}},"
    )
    .unwrap();
    writeln!(out, "  \"conventions\": {{").unwrap();
    writeln!(
        out,
        "    \"harmonic_levels\": \"signed dBc at 0 dBFS relative to the fundamental: \
         amplitude = -sign(x) * 10^(-|x|/20); negative = same polarity, positive = \
         inverted; -120 = floored at the engine's minimum\","
    )
    .unwrap();
    writeln!(
        out,
        "    \"fundamental_db\": \"dB relative to the full-scale fundamental; it can sit \
         above the input dBFS at low levels because the table is normalised at 0 dBFS\","
    )
    .unwrap();
    writeln!(
        out,
        "    \"levels_at_dbfs\": \"model levels from the same table; not a re-fit at each \
         input level\","
    )
    .unwrap();
    writeln!(
        out,
        "    \"model\": \"parallel Chebyshev terms T2..T9 with the linear path calibrated \
         so a full-scale sine has unit fundamental (wave-2 layer; static, \
         frequency-independent)\""
    )
    .unwrap();
    writeln!(out, "  }},").unwrap();
    writeln!(out, "  \"presets\": [").unwrap();
    for (i, preset) in presets.iter().enumerate() {
        writeln!(out, "    {{").unwrap();
        writeln!(out, "      \"name\": \"{}\",", json_escape(preset.name)).unwrap();
        writeln!(out, "      \"device\": \"{}\",", json_escape(preset.device)).unwrap();
        writeln!(
            out,
            "      \"operating_point\": {},",
            operating_point_json(&preset.operating_point)
        )
        .unwrap();
        writeln!(out, "      \"harmonics\": {},", harmonics_json(&preset.h)).unwrap();
        writeln!(out, "      \"levels_at_dbfs\": [").unwrap();
        for (j, check) in preset.checks.iter().enumerate() {
            write!(
                out,
                "        {{\"input_dbfs\": {}, \"fundamental_db\": {}, \"harmonics\": {}}}",
                num(check.input_dbfs, 1),
                num(check.fundamental_db, 3),
                harmonics_json(&check.h)
            )
            .unwrap();
            writeln!(
                out,
                "{}",
                if j + 1 < preset.checks.len() { "," } else { "" }
            )
            .unwrap();
        }
        writeln!(out, "      ],").unwrap();
        if let Some(c) = &preset.clip {
            writeln!(out, "      \"clip\": {},", clip_json(c)).unwrap();
        }
        writeln!(out, "      \"source\": \"{}\"", json_escape(&preset.source)).unwrap();
        writeln!(
            out,
            "    }}{}",
            if i + 1 < presets.len() { "," } else { "" }
        )
        .unwrap();
    }
    writeln!(out, "  ]").unwrap();
    writeln!(out, "}}").unwrap();
    out
}

#[path = "harmonics_presetgen/load_law.rs"]
mod load_law;

#[cfg(test)]
#[path = "../tests/common/harmonics_wiring.rs"]
mod wiring;

/// `load`: the load law ([`load_law`]); else the presets.
fn main() {
    if std::env::args().nth(1).as_deref() == Some("load") {
        print!("{}", load_law::emit());
    } else {
        print!("{}", emit_json(&presets()));
    }
}

// ---------------------------------------------------------------------- tests

/// Coefficients of `tanh x`: `tanh x = sum c_n x^n`, n odd. From
/// `c_n = 2^(n+1) (2^(n+1) - 1) B_(n+1) / (n+1)!`.
#[cfg(test)]
fn tanh_taylor_coeff(n: usize) -> f64 {
    debug_assert!(!n.is_multiple_of(2));
    let two_pow = 2f64.powi((n + 1) as i32);
    two_pow * (two_pow - 1.0) * bernoulli_even(n + 1) / factorial(n + 1)
}

/// `B_m` for even `m >= 2`, via `B_(2k) = (-1)^(k+1) 2 (2k)! zeta(2k) / (2 pi)^(2k)`.
/// The first four are exact literals; for the rest the zeta sum to 32 terms is
/// accurate to well below 1e-15 (zeta(2k) is 1 + 2^-2k + ...).
#[cfg(test)]
fn bernoulli_even(m: usize) -> f64 {
    debug_assert!(m.is_multiple_of(2) && m >= 2);
    match m {
        2 => 1.0 / 6.0,
        4 => -1.0 / 30.0,
        6 => 1.0 / 42.0,
        8 => -1.0 / 30.0,
        _ => {
            let k = m / 2;
            let zeta: f64 = (1..=32).map(|i| (i as f64).powi(-(m as i32))).sum();
            let sign = if !k.is_multiple_of(2) { 1.0 } else { -1.0 };
            sign * 2.0 * factorial(m) * zeta / (2.0 * PI).powi(m as i32)
        }
    }
}

#[cfg(test)]
fn factorial(n: usize) -> f64 {
    (1..=n).map(|i| i as f64).product()
}

#[cfg(test)]
fn binomial(n: usize, k: usize) -> f64 {
    let k = k.min(n - k);
    (0..k).fold(1.0, |acc, i| acc * (n - i) as f64 / (i + 1) as f64)
}

/// Closed-form odd harmonics of `tanh(g cos theta)`, normalised to H1.
/// `cos^n theta = 2^(1-n) sum_j C(n,j) cos((n-2j) theta)` for odd n, so the
/// amplitude of harmonic k is `sum_n c_n g^n 2^(1-n) C(n,(n-k)/2)`. The series
/// radius is pi/2; at g = 1.0, 81 terms leave truncation far below 1e-15.
#[cfg(test)]
fn tanh_harmonics(gain: f64) -> [f64; ORDERS + 1] {
    let coeff: Vec<f64> = (0..=TANH_SERIES_TERMS)
        .map(|n| {
            if !n.is_multiple_of(2) {
                tanh_taylor_coeff(n)
            } else {
                0.0
            }
        })
        .collect();
    let mut h = [0.0; ORDERS + 1];
    for k in (1..=ORDERS).step_by(2) {
        let mut sum = 0.0;
        for n in (k..=TANH_SERIES_TERMS).step_by(2) {
            let j = (n - k) / 2;
            sum += coeff[n] * gain.powi(n as i32) * 2f64.powi(1 - n as i32) * binomial(n, j);
        }
        h[k] = sum;
    }
    let h1 = h[1];
    for value in &mut h {
        *value /= h1;
    }
    h
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dct_matches_closed_form_tanh_and_round_trips() {
        let got = normalized_orders(dct(|x| x.tanh()));
        let want = tanh_harmonics(1.0);
        for k in 2..=ORDERS {
            assert!(
                (got[k] - want[k]).abs() < 1e-14,
                "H{k}: got {} vs want {}",
                got[k],
                want[k]
            );
        }
        let poly = dct(|x| chebyshev_sum(&want, x));
        for k in 1..=ORDERS {
            assert!((poly[k] - want[k]).abs() < 1e-14, "round-trip H{k}");
        }
    }

    /// The computed presets shipped in the protocol crate's
    /// `harmonics_presets.json` are this generator's output, converted to
    /// the engine's convention (level `-|x|`, sign `+` for a negative `x`,
    /// floored orders off).
    #[test]
    fn shipped_presets_match_the_generator() {
        use audivane_protocol::{HarmonicSign, HarmonicsLayer, harmonics_preset};
        let ids = [
            ("single-ended triode, high-mu", "se_triode_high_mu"),
            ("single-ended triode, low-mu", "se_triode_low_mu"),
            ("single-ended triode, driver", "se_triode_driver"),
            ("single-ended triode, line stage", "se_triode_line"),
            ("single-ended pentode", "se_pentode"),
            ("push-pull triode, balanced", "pp_triode"),
            ("push-pull triode, 1 dB imbalance", "pp_triode_imbalanced"),
            ("differential pair, odd-order", "diff_pair"),
            ("single-ended MOSFET, class A", "se_mosfet_class_a"),
            ("push-pull MOSFET, class A", "pp_mosfet_class_a"),
            ("single-ended JFET, driver", "se_jfet_driver"),
            ("OTL triode cathode follower", "otl_cathode_follower"),
        ];
        let generated = presets();
        assert_eq!(generated.len(), ids.len());
        for p in &generated {
            let id = ids.iter().find(|(n, _)| *n == p.name).unwrap().1;
            let shipped = harmonics_preset(id).unwrap_or_else(|| panic!("{id} missing"));
            assert!(shipped.source.contains(&p.source), "{id}: source");
            let HarmonicsLayer::Chebyshev(l) = &shipped.layer else {
                panic!("{id} is not a Chebyshev layer")
            };
            // Data integrity: every shipped level within the generator's
            // range. The orders that shape the sound (above -80 dBc) are on,
            // with the device's sign, within 0.5 dB of the generated device
            // (a retune moves a level by a fraction of a dB, a wrong curve by
            // far more); quieter orders may be cut or kept.
            for k in 2..=ORDERS {
                let x = signed_db(p.h[k]);
                let (level, sign) = (l.levels_db[k - 2], l.signs[k - 2]);
                if let Some(level) = level {
                    assert!((MIN_DB..=0.0).contains(&level), "{id} H{k}: {level}");
                }
                if x.abs() < 80.0 {
                    let level = level.unwrap_or_else(|| panic!("{id} H{k} off"));
                    assert!((level + x.abs()).abs() <= 0.5, "{id} H{k}: {level} vs {x}");
                    let want = if x < 0.0 {
                        HarmonicSign::Positive
                    } else {
                        HarmonicSign::Negative
                    };
                    assert_eq!(sign, want, "{id} H{k}");
                }
            }
        }
    }
}
