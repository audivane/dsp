use super::{Side, both, layer_curve};
use crate::harmonics::{LEN, MIN_DRIVEN_FUNDAMENTAL, T_AT_0, harmonic_amplitudes};
use crate::math::db::db_to_lin;
use audivane_protocol::{ChebyshevLayer, HARMONICS_ORDERS};

/// A series layer's curve past full scale (module docs of
/// [`crate::harmonics`], "Series edge"): the layer at drive `d <= 1` is
/// `(1 − a) x + a F(d x) / N`, and past `|x| = 1` it keeps reading `F`
/// there: its polynomial up to `|d x| = 1` (the curve's own edge), then the
/// device's clip curve. Static: a bias shift or blocking past the edge is a
/// clipping layer's ([`super::ClipCore`]).
#[derive(Clone, Debug)]
pub(crate) struct PastEdge {
    coef: [f64; LEN],
    top: usize,
    pos: Side,
    neg: Side,
    d: f64,
    /// `a / N`.
    scale: f64,
    /// `1 − a`.
    keep: f64,
}

/// Points of [`PastReach`]'s table.
const PAST_POINTS: usize = 4096;

/// What a series layer's output can reach past full scale
/// ([`PastEdge::reach`]): for an input `t` past `±1`, its excess over the
/// shaped part's bound is at most `keep t + E(t)`, `E` nondecreasing, on a
/// grid to `t_max` and held at `tail` beyond.
#[derive(Clone, Debug, PartialEq)]
pub struct PastReach {
    dt: f64,
    table: Vec<f64>,
    tail: f64,
    keep: f64,
    /// Additional reach until the device stops accepting excess.
    growth: f64,
    edge: f64,
}

impl PastReach {
    /// Only `keep t` past the edge (the rest held within the bound).
    pub(crate) fn linear(keep: f64) -> Self {
        Self {
            dt: 1.0,
            table: vec![0.0],
            tail: 0.0,
            keep,
            growth: 0.0,
            edge: 0.0,
        }
    }

    /// Unity dry excess plus a bounded extension of the device's path.
    pub(crate) fn with_capped_growth(growth: f64, edge: f64) -> Self {
        Self {
            growth,
            edge,
            ..Self::linear(1.0)
        }
    }

    /// The bound for `t >= 0` past the edge.
    pub(crate) fn at(&self, t: f64) -> f64 {
        let i = (t / self.dt).ceil();
        let e = if i.is_finite() && (i as usize) < self.table.len() {
            self.table[i as usize]
        } else {
            self.tail
        };
        self.keep * t + e + self.growth * t.min(self.edge)
    }
}

impl PastEdge {
    /// For layer `l` (drive at most 0 dB, amount above 0); `None` otherwise.
    pub(crate) fn new(l: &ChebyshevLayer) -> Option<Self> {
        if !(l.drive_db <= 0.0 && l.amount > 0.0) {
            return None;
        }
        let (coef, top, pos, neg) = layer_curve(l);
        let d = db_to_lin(l.drive_db);
        let mut raw = [0.0; HARMONICS_ORDERS];
        raw.copy_from_slice(&coef[2..]);
        let n = if d < 1.0 {
            harmonic_amplitudes(raw, d)[1]
        } else {
            1.0
        };
        if !(n.is_finite() && n.abs() >= MIN_DRIVEN_FUNDAMENTAL * d) {
            return None;
        }
        Some(Self {
            coef,
            top,
            pos,
            neg,
            d,
            scale: l.amount / n,
            keep: 1.0 - l.amount,
        })
    }

    #[inline(always)]
    fn both(&self, u: f64) -> (f64, f64) {
        both(&self.coef, self.top, &self.pos, &self.neg, u)
    }

    /// The even and odd parts of the layer's excess over its value at `xc`
    /// (the input clamped to full scale) for `x` past it: the even part
    /// goes through the stage's DC blocker, the odd part straight on.
    #[inline(always)]
    pub(crate) fn excess(&self, x: f64, xc: f64) -> (f64, f64) {
        let (f, g) = self.both(self.d * x);
        let (fe, ge) = self.both(self.d * xc);
        let even = 0.5 * ((f + g) - (fe + ge));
        let odd = 0.5 * ((f - g) - (fe - ge));
        (self.scale * even, self.scale * odd + self.keep * (x - xc))
    }

    /// Its certified reach past the edge, `blocker` the DC blocker's L1
    /// norm on the even part (1 without it). Off the audio thread.
    pub(crate) fn reach(&self, blocker: f64) -> PastReach {
        // Past the curve's edge every side stays within `edge ± slope h`;
        // inside it the polynomial within `1 + Σ |a_k| (1 + |T_k(0)|)`.
        let inside = 1.0
            + (2..=self.top)
                .map(|k| self.coef[k].abs() * (1.0 + T_AT_0[k].abs()))
                .sum::<f64>();
        let side = |s: &Side| s.edge.abs() + s.slope * s.headroom.max(0.0);
        let g = inside.max(side(&self.pos)).max(side(&self.neg));
        // Lipschitz constant of F, for the grid's margin.
        let lip = 1.0
            + (2..=self.top)
                .map(|k| self.coef[k].abs() * (k * k) as f64)
                .sum::<f64>()
                .max(self.pos.slope)
                .max(self.neg.slope);
        let t_max = 8.0 / self.d;
        let dt = t_max / (PAST_POINTS - 1) as f64;
        let w = self.scale.abs() * (1.0 + blocker);
        let margin = w * self.d * lip * dt;
        let mut table = Vec::with_capacity(PAST_POINTS);
        let mut run: f64 = 0.0;
        for i in 0..PAST_POINTS {
            let t = i as f64 * dt;
            let (even, odd) = self.excess(1.0 + t, 1.0);
            let (e2, o2) = self.excess(-1.0 - t, -1.0);
            let o = (odd - self.keep * t).abs().max((o2 + self.keep * t).abs());
            let e = even.abs().max(e2.abs());
            run = run.max(o + blocker * e + margin);
            table.push(run * (1.0 + 1e-9));
        }
        let tail = (2.0 * g * w).max(run) * (1.0 + 1e-9);
        PastReach {
            growth: 0.0,
            edge: 0.0,
            dt,
            table,
            tail,
            keep: self.keep.abs(),
        }
    }
}
