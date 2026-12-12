//! The core's sample path: the curve at its rail and bias point.

use super::core::{DynamicsCore, DynamicsState, FLUSH_BELOW};
use crate::harmonics::{LEN, T_AT_0, T_SLOPE_0};

/// How far past its edge the fitted curve is continued under a sagging
/// rail, dB (rail plus screen of the typical supplies stay within it).
pub const PAST_EDGE_DB: f64 = 3.0;

/// The curve's argument `v` where a sagging rail (or a bias point) drives
/// it, held within the reach `m` its certificate covers. For now the
/// fitted curve is continued past its edge as it is (its polynomial: the
/// same distortion law, smooth and band-limited) up to [`super::PAST_EDGE_DB`]
/// beyond it, and held there; a device's own curve past its full swing
/// (grid current, cutoff, rail clip) replaces this one function. Within
/// the edge it is the identity.
#[inline(always)]
pub(crate) fn past_edge(v: f64, m: f64) -> f64 {
    v.clamp(-m, m)
}

/// The detectors' inputs at one sample, each in `[0, 1]`: `plate`, the
/// output current over its full value (the supply's draw: the plate
/// envelope), and `grid`, the effective grid swing (the screen's and the
/// cathode bias's). Into the nominal load they are equal; a load-following
/// layer's current follows its load ([`crate::harmonics::layer::load`]).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Swing {
    pub(crate) plate: f64,
    pub(crate) grid: f64,
}

impl Swing {
    /// Both at the grid swing `env |xc|` (at most 1).
    #[inline(always)]
    pub(crate) fn of(xc: f64, env: f64) -> Self {
        let g = (env * xc.abs()).min(1.0);
        Self { plate: g, grid: g }
    }
}

/// `(a s, b s)`.
#[inline(always)]
fn scale2((a, b): (f64, f64), s: f64) -> (f64, f64) {
    (s * a, s * b)
}

/// The curve's argument and operating point at rail `s`: `v / s` and
/// `b / s` (rail compression, `s c(v / s)`), the argument held by
/// [`past_edge`] within `max(min(end, E R), min(1/s, E R)) − |b / s|`
/// (`E` = `edge`, where the curve ends, `R` the reach of
/// [`super::PAST_EDGE_DB`]; `end`: where a biased excursion stops without sag, a
/// load-following layer's curve end, infinite on a plain layer). At
/// `s = 1` both pass exactly and the reach is the old one.
#[inline(always)]
pub(crate) fn rail_arg(v: f64, s: f64, b: Option<f64>, end: f64, edge: f64) -> (f64, Option<f64>) {
    let z = 1.0 / s;
    let bz = b.map(|b| b * z);
    let cap = edge * PAST_EDGE_REACH;
    let reach = end.min(cap).max(z.min(cap));
    let m = (reach - bz.map_or(0.0, f64::abs)).max(0.0);
    (past_edge(v * z, m), bz)
}

/// Minimum fraction of `reach` used as the denominator of `od_scale` so
/// shrinking `m -> 0` under extreme sag + bias cannot blow up the certified
/// bound (normal cathode bias depths keep `m >= 0.6 * reach`).
pub(crate) const OVERDRIVE_M_FLOOR: f64 = 0.25;

/// Smooth overdrive version of [`rail_arg`] for a load-following layer: maps
/// `v / s` smoothly into `(-m, m)` (`m = (reach − |b / s|).max(0.0)`) via
/// [`crate::harmonics::layer::load::overdrive`] (no hard clamp corner at the curve's
/// edge or bias margin) and returns `(w, bz, od_scale)` with
/// `od_scale = overdrive(v / (s * max(m, 0.25 * reach))).1 >= 1.0`.
#[inline(always)]
pub(crate) fn rail_arg_overdrive(
    v: f64,
    s: f64,
    b: Option<f64>,
    end: f64,
    edge: f64,
) -> (f64, Option<f64>, f64) {
    let z = 1.0 / s;
    let bz = b.map(|b| b * z);
    let cap = edge * PAST_EDGE_REACH;
    let reach = end.min(cap).max(z.min(cap));
    let m = (reach - bz.map_or(0.0, f64::abs)).max(0.0);
    let vz = v * z;
    if !m.is_finite() {
        return (vz, bz, 1.0);
    }
    if m <= 0.0 {
        return (0.0, bz, 1.0);
    }
    let (wp, s_m) = crate::harmonics::layer::load::overdrive(vz / m);
    let m_floor = OVERDRIVE_M_FLOOR * reach;
    let od_scale = if m >= m_floor {
        s_m
    } else {
        crate::harmonics::layer::load::overdrive(vz / m_floor).1
    };
    (wp * m, bz, od_scale)
}

impl DynamicsCore {
    /// A push-pull pair's unbiased excursion at rail `s` (its even part at
    /// rest reads the curve there: [`rail_arg`] without the bias), else `w`.
    #[inline(always)]
    pub(crate) fn rest_arg(&self, v: f64, s: f64, end: f64, edge: f64, w: f64) -> f64 {
        if self.bias.pair {
            rail_arg(v, s, None, end, edge).0
        } else {
            w
        }
    }

    /// Smooth overdrive version of [`Self::rest_arg`], returning `(w0, scale_e)`.
    #[inline(always)]
    pub(crate) fn rest_arg_overdrive(
        &self,
        v: f64,
        s: f64,
        end: f64,
        edge: f64,
        w: f64,
        scale: f64,
    ) -> (f64, f64) {
        if self.bias.pair {
            let (w0, _, od0) = rail_arg_overdrive(v, s, None, end, edge);
            (w0, s * od0)
        } else {
            (w, scale)
        }
    }
}

/// `10^(PAST_EDGE_DB / 20)`.
pub(crate) const PAST_EDGE_REACH: f64 = 1.412_537_544_622_754_4;

/// `k` as a float, by `k`.
pub(super) const ORDER: [f64; LEN] = [0.0, 1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0, 9.0];

impl DynamicsCore {
    /// One sample for the clamped input `xc`.
    #[inline(always)]
    pub(crate) fn tick(&self, st: &mut DynamicsState, xc: f64) -> f64 {
        if self.tilted {
            self.tick_as::<true>(st, xc)
        } else {
            self.tick_as::<false>(st, xc)
        }
    }

    /// [`Self::tick`] with the tilt known ([`Self::tilted`]): a loop over
    /// samples picks it once, so an untilted core's state stays in
    /// registers.
    #[inline(always)]
    pub(crate) fn tick_as<const TILTED: bool>(&self, st: &mut DynamicsState, xc: f64) -> f64 {
        let sw = self.swing(xc);
        let (o, e) = self.step_driven::<TILTED, false>(st, xc, f64::INFINITY, self.edge, sw);
        self.linear * xc + o + e
    }

    /// Whether an order is filtered.
    #[inline(always)]
    pub(crate) fn tilted(&self) -> bool {
        self.tilted
    }

    /// One sample split for the harmonics stage's supply, the tilt known:
    /// the curve's distortion `s δ(x/s)` at its own rail (DC blocker
    /// included); the direct path `L x` is left to the stage
    /// ([`crate::harmonics::layer`], "Supply").
    #[inline(always)]
    pub(crate) fn tick_parts_as<const TILTED: bool>(&self, st: &mut DynamicsState, xc: f64) -> f64 {
        let sw = self.swing(xc);
        let (o, e) = self.step_driven::<TILTED, false>(st, xc, f64::INFINITY, self.edge, sw);
        o + e
    }

    /// [`Self::tick_parts_as`] with the curve driven by `v` (in core units,
    /// before smooth overdrive) while the detectors see `sw`: `s δ(w/·)`, the
    /// excursion smoothly limited within `reach − |b/s|` at operating point `b`
    /// via [`crate::harmonics::layer::load::overdrive`], so both biased points stay
    /// where the curve is defined (`end`: where it ends, at least 1). A
    /// load-following layer ([`crate::harmonics::layer::load`]) drives its curve
    /// through an emphasis and its plate detector with its load's current.
    #[inline(always)]
    pub(crate) fn tick_parts_driven(
        &self,
        st: &mut DynamicsState,
        sw: Swing,
        v: f64,
        end: f64,
    ) -> f64 {
        let (o, e) = if self.tilted {
            self.step_driven::<true, true>(st, v, end, end, sw)
        } else {
            self.step_driven::<false, true>(st, v, end, end, sw)
        };
        o + e
    }

    /// One sample: the plate factor from `sw`, the rail and the bias,
    /// the curve at `v / s`
    /// around `b / s` held within `end`: `(s δ_o, s δ_e)`, the even part
    /// through the DC blocker. With `OVERDRIVE`, a load-following layer uses
    /// smooth overdrive ([`rail_arg_overdrive`]) instead of a hard clamp.
    #[inline(always)]
    fn step_driven<const TILTED: bool, const OVERDRIVE: bool>(
        &self,
        st: &mut DynamicsState,
        v: f64,
        end: f64,
        edge: f64,
        sw: Swing,
    ) -> (f64, f64) {
        let p = self.rail_step(st, sw);
        let s = self.rail_at(st, p);
        let b = self.bias.step(
            &mut st.bias,
            sw.grid,
            self.bias_rail(p, s),
            self.bias.parts(),
        );
        let (w, bz, od_scale) = if OVERDRIVE {
            rail_arg_overdrive(v, s, b, end, edge)
        } else {
            let (w, bz) = rail_arg(v, s, b, end, edge);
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
                self.shifted_tilted(st, w, w0, b, scale, scale_e)
            }
            Some(b) if self.bias.pair => {
                let (w0, scale_e) = if OVERDRIVE {
                    let (w0, _, od0) = rail_arg_overdrive(v, s, None, end, edge);
                    (w0, s * od0)
                } else {
                    (rail_arg(v, s, None, end, edge).0, scale)
                };
                (self.shifted(w, b).0 * scale, self.centred(w0).1 * scale_e)
            }
            Some(b) => scale2(self.shifted(w, b), scale),
            None if TILTED => self.centred_tilted(st, w, scale),
            None => scale2(self.centred(w), scale),
        };
        (o, self.dc_step(st, e))
    }

    /// The even part through the DC blocker (TDF-II: y = b0 e + z1;
    /// z1 = -b0 e - a1 y).
    #[inline(always)]
    fn dc_step(&self, st: &mut DynamicsState, e: f64) -> f64 {
        if self.dc_block {
            let y = self.hpf_b0 * e + st.dc_z1;
            st.dc_z1 = -self.hpf_b0 * e - self.hpf_a1 * y;
            if st.dc_z1.abs() < FLUSH_BELOW {
                st.dc_z1 = 0.0;
            }
            y
        } else {
            e
        }
    }

    /// `(δ_o, δ_e)` at `b = 0`, term by term exactly as the harmonics stage
    /// evaluates them: `D_k = T_k − T_k'(0) u − T_k(0)`.
    #[inline(always)]
    pub(super) fn centred(&self, u: f64) -> (f64, f64) {
        let two_x = 2.0 * u;
        let (mut t_prev, mut t) = (1.0, u);
        let mut acc = [0.0; 2];
        for k in 2..=self.top {
            let t_next = two_x * t - t_prev;
            t_prev = t;
            t = t_next;
            let d = t - T_SLOPE_0[k] * u - T_AT_0[k];
            acc[k & 1] += self.coef[k] * d;
        }
        let [e, o] = acc;
        (o, e)
    }

    /// `(δ_o, δ_e)` at operating point `b`: one Chebyshev recurrence on four
    /// lanes, `T_k(b + u)`, `T_k(b − u)`, `T_k(b)` and `U_k(b)`, giving
    /// `S(b ± u)`, `S(b)` and `S'(b) = Σ (k+1) a_{k+1} U_k(b)`.
    #[inline(always)]
    pub(super) fn shifted(&self, u: f64, b: f64) -> (f64, f64) {
        let x = [b + u, b - u, b, b];
        let two = x.map(|v| 2.0 * v);
        let mut t_prev = [1.0; 4];
        // T_1 on three lanes, U_1 = 2b on the last.
        let mut t = [x[0], x[1], x[2], two[3]];
        let mut acc = [0.0, 0.0, 0.0, self.dcoef[1] * t[3]];
        for k in 2..=self.top {
            let t_next: [f64; 4] = std::array::from_fn(|i| two[i] * t[i] - t_prev[i]);
            t_prev = t;
            t = t_next;
            let (c, dc) = (self.coef[k], self.dcoef[k]);
            let w = [c, c, c, dc];
            for ((sum, w), t) in acc.iter_mut().zip(w).zip(t) {
                *sum += w * t;
            }
        }
        let [s_plus, s_minus, s_b, ds_b] = acc;
        let o = 0.5 * (s_plus - s_minus) - ds_b * u;
        let e = 0.5 * (s_plus + s_minus) - s_b;
        (o, e)
    }

    /// One step of a filtered order's DC blocker (TDF-II, as the core's).
    #[inline(always)]
    pub(super) fn order_dc_step(&self, e: f64, z1: &mut f64) -> f64 {
        let y = self.hpf_b0 * e + *z1;
        *z1 = -self.hpf_b0 * e - self.hpf_a1 * y;
        y
    }

    /// [`Self::centred`] at rail `s` with filtered orders: each filtered
    /// `s D_k` (an even order's through its own DC blocker) through its
    /// tilt filter, their sum added to `s δ_o` (at `b = 0` an odd order is
    /// all odd part and an even one all even part). Returns `(s δ_o + Σ, s δ_e)`.
    #[inline(always)]
    pub(super) fn centred_tilted(&self, st: &mut DynamicsState, u: f64, s: f64) -> (f64, f64) {
        let two_x = 2.0 * u;
        let (mut t_prev, mut t) = (1.0, u);
        let mut acc = [0.0; 2];
        let mut filtered = 0.0;
        for k in 2..=self.top_all {
            let t_next = two_x * t - t_prev;
            t_prev = t;
            t = t_next;
            let d = t - T_SLOPE_0[k] * u - T_AT_0[k];
            acc[k & 1] += self.coef[k] * d;
            if let Some(f) = &self.tilt[k] {
                let i = k - 2;
                let d = s * d;
                let z = if self.dc_block && k & 1 == 0 {
                    self.order_dc_step(d, &mut st.tilt_dc[i])
                } else {
                    d
                };
                filtered += f.tick(&mut st.tilt[i], z);
            }
        }
        let [e, o] = acc;
        (s * o + filtered, s * e)
    }

    /// [`Self::shifted`] at rail `s` with filtered orders: order `k`'s own
    /// parts at `b`,
    ///
    /// ```text
    /// e_k = (T_k(b+u) + T_k(b−u))/2 − T_k(b)
    /// o_k = (T_k(b+u) − T_k(b−u))/2 − k U_{k−1}(b) u
    /// ```
    ///
    /// (`U_{k−1}(b)` is the fourth lane before step `k`), times `s`, go
    /// through `G_k(o_k + HPF(e_k))`, its own DC blocker and tilt filter;
    /// their sum is added to `s δ_o`.
    ///
    /// A push-pull pair (module docs, "Push-pull") keeps each order's even
    /// part at rest on the unbiased excursion `u0`, `e_k = D_k(u0)` on an
    /// even order and 0 on an odd one, from a fifth recurrence `T_k(u0)`.
    #[inline(always)]
    pub(super) fn shifted_tilted(
        &self,
        st: &mut DynamicsState,
        u: f64,
        u0: f64,
        b: f64,
        s: f64,
        se: f64,
    ) -> (f64, f64) {
        let pair = self.bias.pair;
        let x = [b + u, b - u, b, b];
        let two = x.map(|v| 2.0 * v);
        let mut t_prev = [1.0; 4];
        let mut t = [x[0], x[1], x[2], two[3]];
        let mut acc = [0.0, 0.0, 0.0, self.dcoef[1] * t[3]];
        let (mut r_prev, mut r) = (1.0, u0);
        let mut rest = 0.0;
        let mut filtered = 0.0;
        for k in 2..=self.top_all {
            let u_prev = t[3];
            let t_next: [f64; 4] = std::array::from_fn(|i| two[i] * t[i] - t_prev[i]);
            t_prev = t;
            t = t_next;
            let (c, dc) = (self.coef[k], self.dcoef[k]);
            let w = [c, c, c, dc];
            for ((sum, w), t) in acc.iter_mut().zip(w).zip(t) {
                *sum += w * t;
            }
            // The pair's even part at rest: `D_k(u0)` on an even order.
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
            if let Some(f) = &self.tilt[k] {
                let i = k - 2;
                let e = if pair {
                    se * d_rest
                } else {
                    s * (0.5 * (t[0] + t[1]) - t[2])
                };
                let o = s * (0.5 * (t[0] - t[1]) - ORDER[k] * u_prev * u);
                let e = if self.dc_block {
                    self.order_dc_step(e, &mut st.tilt_dc[i])
                } else {
                    e
                };
                filtered += f.tick(&mut st.tilt[i], o + e);
            }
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
