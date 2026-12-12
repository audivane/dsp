use super::ORDERS;
use super::projection::{cheb_at_zero, dct};

// ------------------------------------------------- past the edge: clip fits

/// Grid current past `vg0` (about 0 V): `i_g = (v_g − vg0)^1.5 / k` (the
/// grid-cathode diode's Child-law conduction, `vg0` its contact potential),
/// fed from a driver of source impedance `rs` (`v_s = v_g + i_g rs`). Inside the stated swings the grid never reaches
/// 0 V, so the presets' levels are unchanged; past the edge it divides the
/// drive (the soft half of a triode's clipping).
#[derive(Clone, Copy)]
pub(super) struct GridDrive {
    /// Driver source impedance, ohm.
    pub(super) rs: f64,
    /// Grid conduction constant (`v^1.5 / i`).
    pub(super) k: f64,
    /// Where conduction starts, V.
    pub(super) vg0: f64,
}

impl GridDrive {
    /// The grid voltage for a source voltage `vs`.
    pub(super) fn vg(&self, vs: f64) -> f64 {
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
    pub(super) fn reserve(&self, bias_v: f64, swing_v: f64) -> f64 {
        ((self.vg0 - (bias_v + swing_v)) / swing_v).max(0.0)
    }
}

/// `S(z; p) = z / (1 + z^p)^(1/p)`, the engine's knee
/// (`crate::harmonics::layer::clip`).
fn soft(z: f64, p: f64) -> f64 {
    z / (1.0 + z.powf(p)).powf(1.0 / p)
}

/// One half-wave's curve past the edge in the engine's form: grid divider
/// `(conduct, onset)`, then the limit `(headroom, knee)`.
#[derive(Clone, Copy, Debug)]
pub(super) struct SideFit {
    pub(super) headroom: f64,
    pub(super) knee: f64,
    pub(super) conduct: f64,
    pub(super) onset: f64,
    /// Where the grid starts to conduct past the edge (from the bias).
    pub(super) from: f64,
    /// RMS and largest error of the fitted curve against the device over
    /// the fit range, in full-scale output units.
    pub(super) rms: f64,
    pub(super) max: f64,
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
pub(super) struct ClipFit {
    pub(super) device: &'static str,
    pub(super) pos: SideFit,
    pub(super) neg: SideFit,
    /// `(charge_ms, recover_ms)`.
    pub(super) blocking: Option<(f64, f64)>,
    pub(super) recovery_ms: Option<f64>,
    /// Device against fitted curve at a few points past each edge:
    /// `(u, device, fitted)`.
    pub(super) checks: Vec<(f64, f64, f64)>,
    /// Blocking curves around the shifted rest points (`BlockingCurves`).
    pub(super) curves: Option<ShiftedCurves>,
}

/// The bias shifts the blocking curves are taken at (swing units) and
/// their input span and points.
pub(super) const BLOCK_SHIFTS: [f64; 7] = [0.1, 0.2, 0.35, 0.5, 0.75, 1.0, 1.5];
pub(super) const BLOCK_SPAN: f64 = 4.0;
const BLOCK_POINTS: usize = 129;

/// `BlockingCurves`: per shift the transfer around the shifted rest point
/// less the curve at rest, both from their rest points over the at-rest
/// fundamental (the engine's units).
pub(super) struct ShiftedCurves {
    pub(super) deltas: Vec<Vec<f64>>,
    /// `R_L / (R_L + r_p)` and the primary's time constant, ms.
    pub(super) load_follow: f64,
    pub(super) load_ms: f64,
}

/// `at(c, x)`: the stage's output for input `x` with its bias moved `c`
/// swings toward cutoff and its rest point moved along the DC load line;
/// `at(0, x)` the stage at rest.
pub(super) fn shifted_curves(
    at: &dyn Fn(f64, f64) -> f64,
    load_follow: f64,
    load_ms: f64,
) -> ShiftedCurves {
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
/// both edges in the engine's form (`crate::harmonics::layer::clip`): the engine
/// continues its polynomial `F` from `F(±1)` with slope `F'(±1)`, so each
/// side's target is the device's `E(±(1 + t)) = (curve − curve(0)) / a1`
/// measured from `F(±1)` over that slope. `grid`: where each half starts
/// to conduct grid current past its edge, `(positive, negative)` (`None`:
/// it does not).
pub(super) fn fit_clip(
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
