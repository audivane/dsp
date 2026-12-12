use crate::math::db::db_to_lin;
use audivane_protocol::{BiasClass, CrossoverLaw, HarmonicsCrossover};
use std::f64::consts::PI;
use std::sync::Arc;

/// Crossover table: the fine part's reach and the points of each part.
const X_FINE: f64 = 0.0625;
const X_POINTS: usize = 4096;
/// Exponential crossover: the emitter resistor's drop at full-scale
/// current over the thermal voltage (about 0.8 V for 0.22 ohm at 3.75 A),
/// and the load over the emitter resistor (8 ohm over 0.22 ohm).
const EXP_RHO: f64 = 32.0;
const EXP_LOAD: f64 = 36.0;
/// Class B's idle for the exponential law (the bias at conduction onset).
const EXP_CLASS_B_IDLE: f64 = 0.01;

/// The crossover error and its feedback filter.
#[derive(Clone, Debug)]
pub(super) struct Crossover {
    /// `X` on `[0, X_FINE]` and `[0, 1]` (odd: the sign is the input's).
    fine: Arc<Vec<f64>>,
    coarse: Arc<Vec<f64>>,
    /// The feedback's first-order shelf `(b0, b1, a1)` (`None`: none).
    pub(super) shelf: Option<(f64, f64, f64)>,
    /// `X'(0)` (the small-signal gain it adds, before the shelf).
    pub(super) slope0: f64,
    /// `max |X|`, and the shelf's L1 norm.
    pub(super) peak: f64,
    pub(super) l1: f64,
    /// The shelf's DC gain, `1 / (1 + T0)`.
    pub(super) dc: f64,
}

impl Crossover {
    #[inline(always)]
    pub(super) fn table(&self, u: f64) -> f64 {
        let a = u.abs().min(1.0);
        let (tab, scale) = if a < X_FINE {
            (&self.fine, (X_POINTS - 1) as f64 / X_FINE)
        } else {
            (&self.coarse, (X_POINTS - 1) as f64)
        };
        let pos = a * scale;
        let i = (pos as usize).min(X_POINTS - 2);
        let f = pos - i as f64;
        let v = tab[i] + f * (tab[i + 1] - tab[i]);
        if u < 0.0 { -v } else { v }
    }

    pub(super) fn new(c: &HarmonicsCrossover, os_rate: f64) -> Option<Self> {
        if !c.is_on() {
            return None;
        }
        let x = crossover_curve(c)?;
        let fine: Vec<f64> = (0..X_POINTS)
            .map(|i| x(X_FINE * i as f64 / (X_POINTS - 1) as f64))
            .collect();
        let coarse: Vec<f64> = (0..X_POINTS)
            .map(|i| x(i as f64 / (X_POINTS - 1) as f64))
            .collect();
        let peak = fine
            .iter()
            .chain(&coarse)
            .fold(0.0f64, |m, v| m.max(v.abs()));
        // A slope margin between points (the table is what runs).
        let slope0 = fine[1] * (X_POINTS - 1) as f64 / X_FINE;
        // `feedback_db` is the feedback's amount, `20 log10(1 + T0)`.
        let t0 = db_to_lin(c.feedback_db) - 1.0;
        let (shelf, l1, dc) = if c.feedback_db > 0.0 {
            // E(s) = (s + ωz) / (s + ωz (1 + T0)), bilinear: unity at Nyquist.
            let k = 2.0 * os_rate;
            let wz = 2.0 * PI * c.loop_hz;
            let wp = wz * (1.0 + t0);
            let den = k + wp;
            let b0 = (k + wz) / den;
            let b1 = (wz - k) / den;
            let a1 = (wp - k) / den;
            let l1 = b0.abs() + (b1 - a1 * b0).abs() / (1.0 - a1.abs());
            (Some((b0, b1, a1)), l1, 1.0 / (1.0 + t0))
        } else {
            (None, 1.0, 1.0)
        };
        Some(Self {
            fine: Arc::new(fine),
            coarse: Arc::new(coarse),
            shelf,
            slope0,
            peak,
            l1,
            dc,
        })
    }
}

/// `X(u)` for `u` in `[0, 1]` (odd), `None` when it is zero (class A).
fn crossover_curve(c: &HarmonicsCrossover) -> Option<Box<dyn Fn(f64) -> f64>> {
    match c.law {
        CrossoverLaw::ThreeHalves | CrossoverLaw::Square => {
            let n = if c.law == CrossoverLaw::Square {
                2.0
            } else {
                1.5
            };
            let beta = match c.class {
                BiasClass::A => return None,
                BiasClass::B => 0.0,
                BiasClass::Ab => c.idle,
            };
            if beta >= 1.0 {
                return None;
            }
            let s = move |b: f64, u: f64| (b + u).max(0.0).powf(n) - (b - u).max(0.0).powf(n);
            let (sb, s1) = (s(beta, 1.0), s(1.0, 1.0));
            Some(Box::new(move |u| s(beta, u) / sb - s(1.0, u) / s1))
        }
        CrossoverLaw::Exponential => {
            let idle = match c.class {
                BiasClass::A => return None,
                BiasClass::B => EXP_CLASS_B_IDLE,
                BiasClass::Ab => c.idle,
            };
            Some(Box::new(exponential_crossover(idle)))
        }
    }
}

/// Oliver's complementary emitter-follower pair (module docs), tabulated by
/// its top half's current and inverted to `X(u)` on `[0, 1]`.
fn exponential_crossover(idle: f64) -> impl Fn(f64) -> f64 {
    let q = idle / EXP_RHO;
    let rho = EXP_RHO;
    let lambda = EXP_RHO * EXP_LOAD;
    let phi = move |j: f64| (j / q).ln() + rho * (j - q);
    // The other half's current for the top's `j1`: φ(j2) = −φ(j1).
    let other = move |j1: f64| {
        let target = -phi(j1);
        let (mut lo, mut hi) = (q * 1e-30, q);
        for _ in 0..200 {
            let mid = (lo * hi).sqrt();
            if phi(mid) < target {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        (lo * hi).sqrt()
    };
    let point = move |j1: f64| {
        let j2 = other(j1);
        let vo = lambda * (j1 - j2);
        (vo + phi(j1), vo)
    };
    let (v_fs, vo_fs) = point(1.0);
    // Log-spaced from the idle to past full scale: dense at the crossing.
    let n = 20_000;
    let mut pts: Vec<(f64, f64)> = vec![(0.0, 0.0)];
    for i in 1..=n {
        let j1 = q * (1.05 / q).powf(i as f64 / n as f64);
        let (v, vo) = point(j1);
        pts.push((v / v_fs, vo / vo_fs));
    }
    move |u: f64| {
        let i = pts.partition_point(|p| p.0 < u).clamp(1, pts.len() - 1);
        let (a, b) = (pts[i - 1], pts[i]);
        let f = if b.0 > a.0 {
            (u - a.0) / (b.0 - a.0)
        } else {
            0.0
        };
        a.1 + f * (b.1 - a.1) - u
    }
}
