//! A load-following layer's bound between the drive follow's grid points
//! ([`crate::harmonics::follow`], "Bound").
//!
//! Held at a drive `d`, the layer's distortion is linear in its curve's
//! terms: the envelopes follow the input alone, and the curve, the DC
//! blockers and the tilt filters are linear in the terms. So
//! `δ = Σ_k b_k(d) δ_k`, `δ_k` the output of the core with order `k` alone
//! at unit amplitude, and `|δ| <= Σ_k |b_k(d)| R_k`, `R_k` that core's
//! certified remainder over the largest bias reach (in the core's units)
//! any drive in reach gives: its certificate covers every bias point within
//! it, for any input sequence.
//!
//! Over a span of drives, `sup |b_k|` is bounded piece by piece:
//! `b_k = N_k(d) / C₁(d)`, `N_k(d) = C_k(min(d ‖g‖₁, 1))` times the amount,
//! a polynomial in `d` on each side of the knee `d = 1/‖g‖₁` (a constant
//! above it), `C₁` the curve's fundamental. Each piece (geometric, 16 per
//! dB) is bounded by its middle value plus its half width times a bound of
//! the derivative over it; a piece where the fundamental's lower bound is
//! not positive is halved (the follow's reach check keeps the fundamental
//! away from 0).

use super::LoadCore;
use crate::harmonics::layer::tube_dynamics::{DynamicsCore, TubeDynamicsConfig};
use crate::harmonics::{
    HarmonicsError, LEN, Poly, chebyshev_power_forms, eval, layer_amplitudes, poly_harmonics,
};
use crate::math::db::{db_to_lin, lin_to_db};
use audivane_protocol::ChebyshevLayer;

/// Pieces per dB of drive.
const PIECES_PER_DB: f64 = 16.0;

/// Halvings of a piece before its fundamental is taken as cancelled.
const MAX_DEPTH: u32 = 40;

/// A load-following layer's terms and unit bounds (module docs).
#[derive(Clone, Debug)]
pub(crate) struct LoadSpan {
    /// The curve's harmonics `C_k(x) = Σ_n c[k][n] xⁿ` at level `x`
    /// (amount 1).
    c: [Poly; LEN],
    amount: f64,
    /// `max(‖g‖₁, 1)`.
    l1: f64,
    /// `|reach|`, the largest bias magnitude in the layer's units.
    reach_abs: f64,
    /// Worst-case rail compression factor `1 / s_min` (1 without sag).
    z_max: f64,
    /// `R_k`, layer units per unit amplitude.
    unit: [f64; LEN],
    /// The rail-dependent gain and SET bass terms, in native sample units.
    extra_residual: f64,
    input_peak: f64,
    decimation_l1: f64,
    // A return FIR can mix products generated over different drives.
    all_drives_residual: Option<f64>,
}

impl LoadSpan {
    /// The span of `core` (layer `layer`, index `index`),
    /// `reach` its bias reach in the layer's units (the reference's) and
    /// `d_max` the highest drive it reaches (linear). Off the audio thread:
    /// certifies one core per order.
    pub(crate) fn new(
        core: &LoadCore,
        layer: &ChebyshevLayer,
        index: usize,
        reach: f64,
        d_max: f64,
    ) -> Result<Self, HarmonicsError> {
        let err = |e: String| HarmonicsError::Dynamics(index, e);
        let mut full = layer.clone();
        full.drive_db = 0.0;
        full.amount = 1.0;
        full.sag = None;
        full.bias = None;
        full.load_law = None;
        let raw = layer_amplitudes(&full)?;
        // The shaper `x + Σ a_k (T_k − T_k(0))` in power form, as
        // `harmonic_amplitudes` expands it.
        let t = chebyshev_power_forms();
        let mut p: Poly = [0.0; LEN];
        p[1] = 1.0;
        for (i, &a) in raw.iter().enumerate() {
            for m in 1..LEN {
                p[m] += a * t[i + 2][m];
            }
        }
        let mut c = [[0.0; LEN]; LEN];
        for (n, &pn) in p.iter().enumerate() {
            let mut e: Poly = [0.0; LEN];
            e[n] = 1.0;
            let h = poly_harmonics(&e, 1.0);
            for k in 0..LEN {
                c[k][n] = pn * h[k];
            }
        }
        let l1 = core.emphasis_l1();
        // The core's units at the highest drive: the largest bias reach.
        let u_min = l1.min(1.0 / d_max);
        let mut raised = layer.clone();
        raised.preset = None;
        raised.load_law = None;
        raised.drive_db = 0.0;
        if let Some(bias) = &mut raised.bias {
            bias.depth /= u_min;
        }
        let mut unit = [0.0; LEN];
        for (k, r) in unit.iter_mut().enumerate().skip(2) {
            let mut cfg = TubeDynamicsConfig::from_dynamic_layer(&raised, core.dc_block)
                .map_err(|e| err(e.to_string()))?;
            cfg.amplitudes = [0.0; audivane_protocol::HARMONICS_ORDERS];
            cfg.amplitudes[k - 2] = 1.0;
            // Every end a drive in reach gives.
            cfg.edge = f64::INFINITY;
            let unit_core = DynamicsCore::try_new_plate(
                &cfg,
                core.rate(),
                Some(reach / u_min),
                layer.shared_plate_depth(),
            )
            .map_err(|e| err(e.to_string()))?;
            *r = unit_core.remainder_bound();
        }
        let (input_peak, decimation_l1) = core.distortion_reach();
        Ok(Self {
            c,
            amount: layer.amount,
            l1,
            reach_abs: reach.abs(),
            z_max: core.core.z_max(),
            unit,
            extra_residual: core.supply_residual_bound() + core.bass_residual_bound(),
            input_peak,
            decimation_l1,
            all_drives_residual: None,
        })
    }

    /// Use one certificate for every reachable drive. The FIR and tilt
    /// histories can mix samples generated in different intervals.
    pub(crate) fn cover_drive_span(&mut self, (lo, hi): (f64, f64)) -> Option<()> {
        if self.input_peak > 1.0 {
            self.all_drives_residual = Some(self.residual(lo, hi)?);
        }
        Some(())
    }

    /// `max(‖g‖₁, 1)` (the knee of its range is at drive `1/‖g‖₁`).
    pub(crate) fn l1(&self) -> f64 {
        self.l1
    }

    /// A bound of the layer's residual (its split's) at every drive within
    /// `[lo_db, hi_db]` held (module docs; `None` where the fundamental
    /// cancels there).
    pub(crate) fn residual(&self, lo_db: f64, hi_db: f64) -> Option<f64> {
        if let Some(bound) = self.all_drives_residual {
            return Some(bound);
        }
        let sup = self.sup_terms(lo_db, hi_db)?;
        let d_hi = db_to_lin(lo_db.max(hi_db));
        let d_raised = (d_hi * self.l1).min(1.0);
        let denom = 1.0_f64.max(
            (self.z_max * d_raised).min(crate::harmonics::layer::tube_dynamics::PAST_EDGE_REACH),
        );
        let m_min = (denom - self.reach_abs * d_hi * self.z_max)
            .max(crate::harmonics::layer::tube_dynamics::OVERDRIVE_M_FLOOR * denom);
        let scale_max = super::overdrive(self.input_peak * d_hi * self.l1 * self.z_max / m_min).1;
        let r: f64 = scale_max * (2..LEN).map(|k| sup[k] * self.unit[k]).sum::<f64>();
        Some(self.decimation_l1 * r + self.extra_residual)
    }

    /// `sup |b_k|` over the drives `[lo_db, hi_db]` (module docs).
    fn sup_terms(&self, lo_db: f64, hi_db: f64) -> Option<[f64; LEN]> {
        let (lo, hi) = (db_to_lin(lo_db.min(hi_db)), db_to_lin(lo_db.max(hi_db)));
        let knee = 1.0 / self.l1;
        let mut sup = [0.0; LEN];
        let mut side = |a: f64, b: f64, above: bool| -> Option<()> {
            if b < a {
                return Some(());
            }
            // N_k(d) as a polynomial in d on this side.
            let num: [Poly; LEN] = std::array::from_fn(|k| {
                let mut n: Poly = [0.0; LEN];
                if above {
                    n[0] = self.c[k].iter().sum::<f64>() * self.amount;
                } else {
                    let mut s = self.amount;
                    for (j, nj) in n.iter_mut().enumerate() {
                        *nj = self.c[k][j] * s;
                        s *= self.l1;
                    }
                }
                n
            });
            let den = self.c[1];
            let span_db = lin_to_db(b / a).max(0.0);
            let pieces = ((span_db * PIECES_PER_DB).ceil() as usize).max(1);
            let ratio = (b / a).powf(1.0 / pieces as f64);
            let mut p = a;
            for i in 0..pieces {
                let q = if i + 1 == pieces { b } else { p * ratio };
                piece(&num, &den, p, q, 0, &mut sup)?;
                p = q;
            }
            Some(())
        };
        side(lo, hi.min(knee), false)?;
        side(lo.max(knee), hi, true)?;
        Some(sup)
    }
}

/// `Σ_n n |c_n| qⁿ⁻¹`: a bound of `|c'|` on `[0, q]`.
fn slope(c: &Poly, q: f64) -> f64 {
    let mut s = 0.0;
    let mut qn = 1.0;
    for (n, &cn) in c.iter().enumerate().skip(1) {
        s += n as f64 * cn.abs() * qn;
        qn *= q;
    }
    s
}

/// Widen `sup` by `|num_k / den|` over `[p, q]` (module docs).
fn piece(
    num: &[Poly; LEN],
    den: &Poly,
    p: f64,
    q: f64,
    depth: u32,
    sup: &mut [f64; LEN],
) -> Option<()> {
    let (m, h) = (0.5 * (p + q), 0.5 * (q - p));
    let den_lo = eval(den, m).abs() - h * slope(den, q);
    if den_lo.is_nan() || den_lo <= 0.0 {
        if depth >= MAX_DEPTH || h == 0.0 {
            return None;
        }
        piece(num, den, p, m, depth + 1, sup)?;
        return piece(num, den, m, q, depth + 1, sup);
    }
    for k in 2..LEN {
        let hi = eval(&num[k], m).abs() + h * slope(&num[k], q);
        sup[k] = sup[k].max(hi / den_lo);
    }
    Some(())
}
