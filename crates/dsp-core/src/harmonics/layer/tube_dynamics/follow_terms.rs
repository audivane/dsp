//! A sag/bias core with its curve's terms given per sample: the harmonics
//! stage's drive follow ([`crate::harmonics::follow`]).
//!
//! The core is the layer as configured (its envelopes, bias reach, DC
//! blockers and filter states); the follow re-expands the curve at the
//! drive now and hands its terms in. While they ramp, each filtered order's
//! amplitude is applied before anything with state (its DC blocker and its
//! tilt filter at unit gain), so a moving drive never rescales a filter's
//! stored history. Held, the terms run as the configured core runs its
//! own: each order's blocker on the unit term, then its filter scaled by
//! the amplitude (no work per order beyond the configured layer's; an order
//! held at amplitude 0 is skipped once its tail has drained). The two forms
//! share the filters' states (transposed direct form: scaling the
//! numerator scales its states as scaling the input does); only the
//! blockers' states differ, by the amplitude, and are rescaled where a ramp
//! starts and ends ([`DynamicsState::rescale_order`]). Held at the
//! configured drive it is the configured layer.

use super::{DynamicsCore, DynamicsState, FLUSH_BELOW, ORDER, Swing};
use crate::harmonics::layer::tilt::TiltFilter;
use crate::harmonics::{LEN, T_AT_0, T_SLOPE_0};

/// A curve's terms at one sample.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Terms<'a> {
    /// The unfiltered terms by order (0 for a filtered order).
    pub(crate) coef: &'a [f64; LEN],
    /// `S'(b)`'s weights from the unfiltered terms, `(k + 1) a_{k+1}` by
    /// `k`.
    pub(crate) dcoef: &'a [f64; LEN],
    /// Each filtered order's amplitude, by order (while ramping).
    pub(crate) weight: &'a [f64; LEN],
    /// Each filtered order's tilt filter at unit gain, by order.
    pub(crate) filters: &'a [Option<TiltFilter>; LEN],
    /// Held: each filtered order's filter scaled by its amplitude (`None`
    /// where it is 0).
    pub(crate) scaled: &'a [Option<TiltFilter>; LEN],
    /// Held: the filtered orders (bit `k − 2`) at amplitude 0.
    pub(crate) zero: u8,
    /// Highest unfiltered order that can carry a term (1: none).
    pub(crate) top: usize,
    /// Highest order that can carry a term, filtered or not (1: none).
    pub(crate) top_all: usize,
    /// The layer's drive now, linear (a plain layer's follow: its curve
    /// ends at `1/drive` and its envelopes see `drive |x|`; a
    /// load-following layer passes its own).
    pub(crate) drive: f64,
}

impl DynamicsState {
    /// Order `k`'s blocker state times `f` (a change between the follow's
    /// two forms, module docs).
    pub(crate) fn rescale_order(&mut self, k: usize, f: f64) {
        if let Some(z) = self.tilt_dc.get_mut(k.wrapping_sub(2)) {
            *z *= f;
        }
    }
}

impl DynamicsCore {
    /// End of a block with the follow's filters `filters` (the configured
    /// core's [`Self::end_block`] only knows its own): flush their tails and
    /// mark which are at rest.
    #[inline]
    pub(crate) fn end_block_terms(
        &self,
        st: &mut DynamicsState,
        filters: &[Option<TiltFilter>; LEN],
    ) {
        st.flush_tilt();
        let mut idle = 0u8;
        for (i, f) in filters.iter().skip(2).enumerate() {
            if f.is_some() && st.tilt_dc[i] == 0.0 && st.tilt[i].at_rest() {
                idle |= 1 << i;
            }
        }
        st.idle = idle;
    }

    /// [`Self::operating_point`] with the bias at `(depth, lo, hi)` (a
    /// follow's, in this core's units).
    pub(crate) fn operating_point_at(
        &self,
        st: &DynamicsState,
        bias: (f64, f64, f64),
    ) -> (f64, f64) {
        let p = self.plate_now(st);
        let s = self.rail_at(st, p);
        (s, self.bias.read(st.bias, self.bias_rail(p, s), bias))
    }

    /// `(depth, lo, hi)`: the bias depth and its certified clamp.
    pub(crate) fn bias_parts(&self) -> (f64, f64, f64) {
        self.bias.parts()
    }

    /// The certified bias reach (signed, 0 without bias).
    pub(crate) fn bias_reach(&self) -> f64 {
        if self.bias.on {
            self.bias.lo + self.bias.hi
        } else {
            0.0
        }
    }

    /// [`Self::tick_parts_as`] with the curve's terms `t` (module docs;
    /// `HELD`: the held form): the distortion `s δ(x/s)`, the curve ending
    /// at `1/drive`, the envelopes on `drive |x|` (`t.drive`, the drive
    /// now), on its own supply.
    #[inline(always)]
    pub(crate) fn tick_parts_terms<const TILTED: bool, const HELD: bool>(
        &self,
        st: &mut DynamicsState,
        xc: f64,
        t: &Terms<'_>,
    ) -> f64 {
        let bias = self.bias.parts();
        let edge = 1.0 / t.drive;
        let sw = Swing::of(xc, t.drive);
        self.terms_inner::<TILTED, HELD, false>(st, xc, f64::INFINITY, edge, sw, bias, t)
    }

    /// [`Self::tick_parts_driven`] with the curve's terms `t`, the curve's
    /// end `end`, the detectors on `sw` and the bias `(depth, lo, hi)` in
    /// the core's units (a load-following layer's follow,
    /// [`crate::harmonics::layer::load`]: its units move with the drive).
    #[allow(clippy::too_many_arguments)]
    #[inline(always)]
    pub(crate) fn tick_parts_driven_terms<const TILTED: bool, const HELD: bool>(
        &self,
        st: &mut DynamicsState,
        sw: Swing,
        v: f64,
        end: f64,
        bias: (f64, f64, f64),
        t: &Terms<'_>,
    ) -> f64 {
        self.terms_inner::<TILTED, HELD, true>(st, v, end, end, sw, bias, t)
    }

    /// One sample on the terms `t`: the plate factor on `sw`,
    /// the rail and the bias `(depth, lo, hi)`, the curve
    /// at `v / s` around the bias over `s`, held within `end`
    /// ([`super::rail_arg`], or [`super::rail_arg_overdrive`] with `OVERDRIVE`).
    #[allow(clippy::too_many_arguments)]
    #[inline(always)]
    fn terms_inner<const TILTED: bool, const HELD: bool, const OVERDRIVE: bool>(
        &self,
        st: &mut DynamicsState,
        v: f64,
        end: f64,
        edge: f64,
        sw: Swing,
        bias: (f64, f64, f64),
        t: &Terms<'_>,
    ) -> f64 {
        let p = self.rail_step(st, sw);
        let s = self.rail_at(st, p);
        let b = self
            .bias
            .step(&mut st.bias, sw.grid, self.bias_rail(p, s), bias);
        let (w, bz, od_scale) = if OVERDRIVE {
            super::rail_arg_overdrive(v, s, b, end, edge)
        } else {
            let (w, bz) = super::rail_arg(v, s, b, end, edge);
            (w, bz, 1.0)
        };
        let scale = s * od_scale;
        let (o, e) = match bz {
            Some(b) if TILTED => {
                let (w0, scale_e) = if OVERDRIVE {
                    self.rest_arg_overdrive(v, s, end, edge, w, scale)
                } else {
                    (self.rest_arg(v, s, end, edge, w), scale)
                };
                self.shifted_tilted_terms::<HELD>(st, w, w0, b, scale, scale_e, t)
            }
            Some(b) if self.bias.pair => {
                // The pair's even part on the unbiased excursion.
                let (w0, scale_e) = if OVERDRIVE {
                    let (w0, _, od0) = super::rail_arg_overdrive(v, s, None, end, edge);
                    (w0, s * od0)
                } else {
                    (super::rail_arg(v, s, None, end, edge).0, scale)
                };
                (
                    shifted_terms(w, b, t).0 * scale,
                    centred_terms(w0, t).1 * scale_e,
                )
            }
            Some(b) => scaled(shifted_terms(w, b, t), scale),
            None if TILTED => self.centred_tilted_terms::<HELD>(st, w, scale, t),
            None => scaled(centred_terms(w, t), scale),
        };
        if TILTED && !HELD {
            // Every filter ran: none is at rest.
            st.idle = 0;
        }
        let e = if self.dc_block {
            let y = self.hpf_b0 * e + st.dc_z1;
            st.dc_z1 = -self.hpf_b0 * e - self.hpf_a1 * y;
            if st.dc_z1.abs() < FLUSH_BELOW {
                st.dc_z1 = 0.0;
            }
            y
        } else {
            e
        };
        o + e
    }

    /// [`centred_terms`] with the filtered orders (module docs: held, as
    /// [`Self::centred_tilted`]; ramping, each amplitude before the order's
    /// blocker and filter).
    #[inline(always)]
    fn centred_tilted_terms<const HELD: bool>(
        &self,
        st: &mut DynamicsState,
        u: f64,
        s: f64,
        t: &Terms<'_>,
    ) -> (f64, f64) {
        let skip = if HELD { st.idle & t.zero } else { 0 };
        let two_x = 2.0 * u;
        let (mut t_prev, mut tk) = (1.0, u);
        let mut acc = [0.0; 2];
        let mut filtered = 0.0;
        for k in 2..=t.top_all {
            let t_next = two_x * tk - t_prev;
            t_prev = tk;
            tk = t_next;
            let d = tk - T_SLOPE_0[k] * u - T_AT_0[k];
            acc[k & 1] += t.coef[k] * d;
            let i = k - 2;
            let d = s * d;
            let (f, z) = if HELD {
                if let Some(f) = &t.scaled[k] {
                    (f, d)
                } else if skip & (1 << i) == 0
                    && let Some(f) = &t.filters[k]
                {
                    // Amplitude 0: its tail drains, then it is skipped.
                    (f, 0.0)
                } else {
                    continue;
                }
            } else {
                match &t.filters[k] {
                    Some(f) => (f, t.weight[k] * d),
                    None => continue,
                }
            };
            let z = if self.dc_block && k & 1 == 0 {
                self.order_dc_step(z, &mut st.tilt_dc[i])
            } else {
                z
            };
            filtered += f.tick(&mut st.tilt[i], z);
        }
        let [e, o] = acc;
        (s * o + filtered, s * e)
    }

    /// [`shifted_terms`] with the filtered orders (as
    /// [`Self::shifted_tilted`]; module docs for the two forms).
    #[allow(clippy::too_many_arguments)]
    #[inline(always)]
    fn shifted_tilted_terms<const HELD: bool>(
        &self,
        st: &mut DynamicsState,
        u: f64,
        u0: f64,
        b: f64,
        s: f64,
        se: f64,
        t: &Terms<'_>,
    ) -> (f64, f64) {
        let skip = if HELD { st.idle & t.zero } else { 0 };
        let pair = self.bias.pair;
        let x = [b + u, b - u, b, b];
        let two = x.map(|v| 2.0 * v);
        let mut t_prev = [1.0; 4];
        let mut tk = [x[0], x[1], x[2], two[3]];
        let mut acc = [0.0, 0.0, 0.0, t.dcoef[1] * tk[3]];
        let (mut r_prev, mut r) = (1.0, u0);
        let mut rest = 0.0;
        let mut filtered = 0.0;
        for k in 2..=t.top_all {
            let u_prev = tk[3];
            let t_next: [f64; 4] = std::array::from_fn(|i| two[i] * tk[i] - t_prev[i]);
            t_prev = tk;
            tk = t_next;
            let c = t.coef[k];
            let dc = t.dcoef[k];
            let w = [c, c, c, dc];
            for ((sum, w), tv) in acc.iter_mut().zip(w).zip(tk) {
                *sum += w * tv;
            }
            // A push-pull pair's even part at rest (as
            // [`DynamicsCore::shifted_tilted`]).
            let d_rest = if pair {
                let r_next = 2.0 * u0 * r - r_prev;
                r_prev = r;
                r = r_next;
                if k & 1 == 0 {
                    let d = r - T_AT_0[k];
                    rest += c * d;
                    d
                } else {
                    0.0
                }
            } else {
                0.0
            };
            let i = k - 2;
            let (f, wk) = if HELD {
                if let Some(f) = &t.scaled[k] {
                    (f, 1.0)
                } else if skip & (1 << i) == 0
                    && let Some(f) = &t.filters[k]
                {
                    (f, 0.0)
                } else {
                    continue;
                }
            } else {
                match &t.filters[k] {
                    Some(f) => (f, t.weight[k]),
                    None => continue,
                }
            };
            let e = if pair {
                se * d_rest
            } else {
                s * (0.5 * (tk[0] + tk[1]) - tk[2])
            };
            let o = s * (0.5 * (tk[0] - tk[1]) - ORDER[k] * u_prev * u);
            // Held: unit terms into the scaled filter (`wk` 1, exact).
            let (e, o) = if HELD && wk == 1.0 {
                (e, o)
            } else {
                (wk * e, wk * o)
            };
            let e = if self.dc_block {
                self.order_dc_step(e, &mut st.tilt_dc[i])
            } else {
                e
            };
            filtered += f.tick(&mut st.tilt[i], o + e);
        }
        let [s_plus, s_minus, s_b, ds_b] = acc;
        let o = 0.5 * (s_plus - s_minus) - ds_b * u;
        let e = if pair {
            se * rest
        } else {
            s * (0.5 * (s_plus + s_minus) - s_b)
        };
        (s * o + filtered, e)
    }
}

/// `(a s, b s)`.
#[inline(always)]
fn scaled((a, b): (f64, f64), s: f64) -> (f64, f64) {
    (s * a, s * b)
}

/// [`DynamicsCore::centred`] on the terms `t`.
#[inline(always)]
fn centred_terms(u: f64, t: &Terms<'_>) -> (f64, f64) {
    let two_x = 2.0 * u;
    let (mut t_prev, mut tk) = (1.0, u);
    let mut acc = [0.0; 2];
    for k in 2..=t.top {
        let t_next = two_x * tk - t_prev;
        t_prev = tk;
        tk = t_next;
        let d = tk - T_SLOPE_0[k] * u - T_AT_0[k];
        acc[k & 1] += t.coef[k] * d;
    }
    let [e, o] = acc;
    (o, e)
}

/// [`DynamicsCore::shifted`] on the terms `t` (`S'(b)`'s weights from
/// them, `(k + 1) a_{k+1}`).
#[inline(always)]
fn shifted_terms(u: f64, b: f64, t: &Terms<'_>) -> (f64, f64) {
    let x = [b + u, b - u, b, b];
    let two = x.map(|v| 2.0 * v);
    let mut t_prev = [1.0; 4];
    let mut tk = [x[0], x[1], x[2], two[3]];
    let mut acc = [0.0, 0.0, 0.0, t.dcoef[1] * tk[3]];
    for k in 2..=t.top {
        let t_next: [f64; 4] = std::array::from_fn(|i| two[i] * tk[i] - t_prev[i]);
        t_prev = tk;
        tk = t_next;
        let c = t.coef[k];
        let dc = t.dcoef[k];
        let w = [c, c, c, dc];
        for ((sum, w), tv) in acc.iter_mut().zip(w).zip(tk) {
            *sum += w * tv;
        }
    }
    let [s_plus, s_minus, s_b, ds_b] = acc;
    let o = 0.5 * (s_plus - s_minus) - ds_b * u;
    let e = 0.5 * (s_plus + s_minus) - s_b;
    (o, e)
}
