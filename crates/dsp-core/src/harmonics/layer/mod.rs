//! The layer interface of the harmonics stage ([`crate::harmonics`]).
//!
//! Every layer has a **Chebyshev bank** and optional nonlinear paths.
//! The bank is the fast path for a static Chebyshev layer: one table of
//! terms, evaluated by one Chebyshev recurrence per sample. Tilted orders
//! have their own filters, and the even sum has a DC blocker. Other
//! curve paths implement `LayerKind`:
//!
//! - **build** at an output rate from its protocol layer (`build_layer_scaled`;
//!   calibration here, off the audio thread);
//! - **run** per sample on the clamped input (`LayerKind::tick`), with one
//!   state per channel, so the stage splits for channel workers by handing
//!   each part its channel's states; two channels in lockstep where the kind
//!   vectorizes (`LayerKind::tick_pair`, bit for bit as two ticks). A
//!   `group::Group` holds a core and its channel state. The stage dispatches
//!   once per path and block of samples;
//! - **bound**: its path as a linear part moved onto the stage's direct
//!   path plus a certified remainder (`Split`), combined by
//!   `compose_bound`;
//! - **warnings** ([`layer_warnings`]: orders that alias);
//! - **readouts**: its steady-state tone in closed form when it has one
//!   (`LayerKind::steady_tone`), else simulated, with a cost hint
//!   (`LayerKind::readout_cost`) that thins the readout's sweeps when
//!   several slow layers are on;
//! - **validation** ([`validate_layer`], shared with the daemon);
//! - **end of block** (`LayerKind::end_block`): filter states that flush
//!   once per block rather than per sample (a tilted sag/bias layer's
//!   per-order filters).
//!
//! Adding a kind: implement `LayerKind` for its core, add a `dispatch::LayerGroup`
//! variant with its lines in `each_kind!` and `dispatch::LayerGroup::split_channels`,
//! and its arms in `build_layer_scaled`, [`layer_warnings`] and
//! [`validate_layer`]. A Chebyshev layer with sag or bias
//! ([`crate::harmonics::layer::tube_dynamics`]: its operating point moves per sample) leaves
//! the bank and runs as such a kind, `tube_dynamics::DynamicsCore`: its path is its
//! curve minus the dry signal the bank already carries.
//!
//! # Bound
//!
//! Every part of the stage is written, for inputs within full scale, as
//! `p[n] = −g x[n] + ρ[n]` with `|ρ[n]| <= r`. Moving every `g` onto the
//! bank's direct path, the stage output is the bank with
//! direct gain `L − Σ g` plus every `ρ`, so
//!
//! ```text
//! B = B_bank(L − Σ_j g_j) + Σ_j r_j + T,
//! ```
//!
//! with `B_bank(g)` the bank's certified bound with direct gain `g` (its
//! unfiltered terms and DC blocker) and `T` its filtered terms, bounded on
//! their own. A kind offers its splits in one of two forms:
//!
//! - `Split::Fixed` `{ linear: g, delayed: q, residual: R }`:
//!   `p[n] = −g x[n] − q x[n−1] + ρ'[n]` with `|ρ'| <= R`, so `r = |q| + R`.
//!   A flux layer's certified split is this with `g = q = λ/2`.
//! - `Split::Between` `{ g0, r0, g1, r1 }`: the segment between any two
//!   certified splits `(g0, r0)` and `(g1, r1)` of one path, its `θ = 0` end
//!   anywhere: for every `θ ∈ [0, 1]`,
//!   `p[n] = −((1 − θ) g0 + θ g1) x[n] + ρ_θ[n]` with
//!   `|ρ_θ| <= (1 − θ) r0 + θ r1`. The stage treats it as the fixed split
//!   `(g0, r0)` plus `θ` of the gain `g1 − g0` at `(r1 − r0)/(g1 − g0)` per
//!   unit (its ends ordered so that `g1 >= g0`).
//!
//! A hysteresis layer is the segment `{0, Y, 1, Q}`: its runtime holds its
//! path within `|p| <= Y` and `|x_c + p| <= Q` ([`crate::harmonics::layer::hysteresis`],
//! "Peak bound"), the splits `(0, Y)` and `(1, Q)`.
//!
//! **Sag and bias layers** (`tube_dynamics::DynamicsCore`) are the other case for the
//! second form. Layer `j`'s core gives `y_j = L_j x + δ_j`, its distortion
//! at its rail `s_j` (rail compression, `s δ(x/s)`: the rail never moves
//! the direct gain) with `|δ_j| <= R_j`, and `|y_j| <= B_j` (the core's
//! certified bounds over every rail in `[s_min,j, 1]`, every bias point `b`
//! the clamped envelope reaches, `[0, reach]`, and any DC-blocker past:
//! every envelope value the followers can hold, since they stay in
//! `[0, 1]`).
//!
//! **Supply.** Each sag/bias layer has its own plate and screen rail
//! (`supply::Supply`). Its path adds `p = y − x = δ + (L − 1) x` to the bank's
//! dry signal. The two certified splits are
//!
//! ```text
//! p = −(1 − L)·x + δ                   (g0, r0) = (1 − L, R)
//! p = −x + y                           (g1, r1) = (1, B)
//! ```
//!
//! The far end keeps the curve's joint cancellations and gives the
//! standalone [`crate::harmonics::layer::tube_dynamics`] bound. Both ends hold at the same
//! sample, so their convex combination holds as well.
//!
//! The stage picks `θ` per segment greedily, in increasing
//! `(r1 − r0)/(g1 − g0)` (the remainder each unit of gain moved costs),
//! until the direct gain left, `L − Σ g_fixed` (`g0` counted as fixed),
//! reaches zero, and keeps the smaller of that bound and the one with every
//! `θ = 0`. Any `θ` is certified, so the choice only decides how tight the
//! bound is:
//!
//! ```text
//! B = min over {greedy θ, θ = 0} of
//!       B_bank(L − Σ_fixed g_j − Σ_seg θ_i (g1,i − g0,i))
//!     + Σ_fixed (|q_j| + R_j) + Σ_seg (r0,i + θ_i (r1,i − r0,i))
//!   + T
//! ```
//!
//! times `1 +` the largest margin of the parts (`LayerKind::margin`).
//!
//! **Each kind's split.** With flux layers (`g = q = λ_j/2`,
//! `R_j`), hysteresis layers (`{0, Y_i, 1, Q_i}`) and the bank's filtered
//! terms (`T = Σ T_t`) the formula is term for term the one in the
//! [`crate::harmonics`] docs,
//! `B_cheb(L − Σλ/2 − Σθ) + Σ(λ/2 + R) + Σ((1 − θ)Y + θQ) + ΣT_t`, with
//! margins 1 ppm for hysteresis and 1e-12 for flux, sag/bias layers and
//! filtered terms (0 for the bank alone). `compose_bound` adds the terms in
//! a fixed order (fixed splits in config order, then segments in the greedy
//! order; `T` last), so the bounds of stages without hysteresis are
//! bit-identical; a `Split::Between` only
//! adds terms where one is present.

use crate::harmonics::ToneSpectrum;
use group::FollowRamp;
use std::fmt;

pub(crate) mod clip;
mod construction;
pub(super) mod dispatch;
pub mod flux;
pub(super) mod group;
pub mod hysteresis;
pub(crate) mod input_hp;
pub(crate) mod load;
pub(crate) mod set_primary;
mod supply;
pub(super) mod terms_ramp;
pub(crate) mod tilt;
pub mod tube_dynamics;

pub(crate) use construction::{Built, Held, SlowCore, build_layer_scaled, prebuild_slow_cores};
pub use construction::{LayerWarnings, layer_warnings, validate_layer, validate_load_layers};

/// Top of the audio band, for the order cap ([`layer_warnings`]).
pub(crate) const AUDIO_BAND_HZ: f64 = 20_000.0;

/// One layer's contribution to the stage bound: its path as a linear part
/// on the direct path plus a certified remainder, for inputs within full
/// scale (module docs, "Bound").
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Split {
    /// `p[n] = −linear·x[n] − delayed·x[n−1] + ρ[n]`, `|ρ[n]| <= residual`.
    Fixed {
        linear: f64,
        delayed: f64,
        residual: f64,
    },
    /// For every `θ ∈ [0, 1]`: `p[n] = −((1 − θ)·g0 + θ·g1)·x[n] + ρ_θ[n]`,
    /// `|ρ_θ[n]| <= (1 − θ)·r0 + θ·r1` (two certified splits of one path and
    /// the segment between them).
    Between { g0: f64, r0: f64, g1: f64, r1: f64 },
}

/// A segment of gain the stage may move onto the bank's direct path: a
/// [`Split::Between`] past its fixed end, gain `g1 − g0 > 0` at remainder
/// `r1 − r0` for all of it.
#[derive(Clone, Copy)]
struct Movable {
    gain: f64,
    rem: f64,
}

impl Movable {
    /// Remainder per unit of gain moved.
    fn cost(&self) -> f64 {
        self.rem / self.gain
    }
}

/// The stage's certified bound before its margin, from the bank's direct
/// gain `linear`, its bound `bank(g)` at direct gain `g`, its filtered
/// terms' bound `own`, and the layers' splits (module docs, "Bound").
pub(crate) fn compose_bound(
    linear: f64,
    bank: impl Fn(f64) -> f64,
    own: f64,
    splits: impl IntoIterator<Item = Split>,
) -> f64 {
    let mut fixed_linear = 0.0;
    let mut fixed_rem = 0.0;
    let mut segments: Vec<Movable> = Vec::new();
    for split in splits {
        match split {
            Split::Fixed {
                linear,
                delayed,
                residual,
            } => {
                fixed_linear += linear;
                fixed_rem = fixed_rem + delayed.abs() + residual;
            }
            Split::Between { g0, r0, g1, r1 } => {
                // Ordered so that moving along it lowers the direct gain.
                let ((g0, r0), (g1, r1)) = if g1 >= g0 {
                    ((g0, r0), (g1, r1))
                } else {
                    ((g1, r1), (g0, r0))
                };
                fixed_linear += g0;
                if g1 > g0 {
                    fixed_rem += r0;
                    segments.push(Movable {
                        gain: g1 - g0,
                        rem: r1 - r0,
                    });
                } else {
                    fixed_rem += r0.min(r1);
                }
            }
        }
    }
    let direct = linear - fixed_linear;
    let parts = if segments.is_empty() {
        bank(direct) + fixed_rem
    } else {
        // Cheapest gain first; stop where the direct gain reaches 0.
        segments.sort_by(|x, y| x.cost().total_cmp(&y.cost()));
        let mut left = direct.max(0.0);
        let mut moved = 0.0;
        let mut split_rem = 0.0;
        for seg in &segments {
            let theta = (left / seg.gain).min(1.0);
            left -= theta * seg.gain;
            moved += theta * seg.gain;
            // Its θ = 0 end is in the fixed remainder already.
            split_rem += theta * seg.rem;
        }
        let split = bank(direct - moved) + fixed_rem + split_rem;
        let unsplit = bank(direct) + fixed_rem;
        split.min(unsplit)
    };
    parts + own
}

/// A per-layer kind of the harmonics stage, built at an output rate (module
/// docs). Its path carries no overs: the stage passes them.
pub(crate) trait LayerKind: Clone + fmt::Debug {
    /// Per-channel state.
    type State: Copy + Default + fmt::Debug;

    /// Whether [`Self::tick_pair`] vectorizes: the stage then runs channel
    /// pairs in lockstep (else one channel after the other).
    const PAIRED: bool = false;

    /// One sample of the path for the clamped input `xc` (`|xc| <= 1`).
    fn tick(&self, st: &mut Self::State, xc: f64) -> f64;

    /// Two channels in lockstep, bit for bit as two [`Self::tick`]s (a kind
    /// overrides it where the two lanes vectorize).
    #[inline(always)]
    fn tick_pair(
        &self,
        st0: &mut Self::State,
        st1: &mut Self::State,
        xc0: f64,
        xc1: f64,
    ) -> (f64, f64) {
        (self.tick(st0, xc0), self.tick(st1, xc1))
    }

    /// One sample of the path with a gain `gin` in front of the layer and
    /// `gout` after (the drive follow, [`crate::harmonics::follow`]): flux
    /// layers take it as is; a kind that holds its path to a bound holds
    /// the result to it for `xc`.
    #[inline(always)]
    fn tick_scaled(&self, st: &mut Self::State, xc: f64, gin: f64, gout: f64) -> f64 {
        self.tick(st, gin * xc) * gout
    }

    /// [`Self::tick_scaled`] on two channels in lockstep.
    #[inline(always)]
    fn tick_pair_scaled(
        &self,
        st0: &mut Self::State,
        st1: &mut Self::State,
        xc: [f64; 2],
        gin: f64,
        gout: f64,
    ) -> (f64, f64) {
        let (p0, p1) = self.tick_pair(st0, st1, gin * xc[0], gin * xc[1]);
        (p0 * gout, p1 * gout)
    }

    /// One sample at position `i` of a follow sub-block with the gains `g`
    /// ([`Self::tick_scaled`]; a kind that ramps its own follow state reads
    /// it at `i`).
    #[inline(always)]
    fn tick_follow(&self, st: &mut Self::State, xc: f64, i: usize, g: &FollowRamp) -> f64 {
        let [gin, gout, _] = g.get(i);
        self.tick_scaled(st, xc, gin, gout)
    }

    /// [`Self::tick_follow`] on two channels in lockstep.
    #[inline(always)]
    fn tick_pair_follow(
        &self,
        st0: &mut Self::State,
        st1: &mut Self::State,
        xc: [f64; 2],
        i: usize,
        g: &FollowRamp,
    ) -> (f64, f64) {
        let [gin, gout, _] = g.get(i);
        self.tick_pair_scaled(st0, st1, xc, gin, gout)
    }

    /// Its contribution to the stage bound.
    fn split(&self) -> Split;

    /// Relative margin its certification needs on the stage bound
    /// (discretization, rounding in its filters).
    fn margin(&self) -> f64;

    /// Whether it takes a series layer's input past full scale, up to
    /// `|x| <= 1 + ε` ([`crate::harmonics`], "Series edge"): `Some(c)`, its
    /// path then continues by itself and its bound grows by at most `c ε`;
    /// `None` (the default), it sees the clamped input and holds its value
    /// at the edge.
    fn reach_bound(&self) -> Option<f64> {
        None
    }

    /// Whether it takes the stage's input as it comes, past full scale
    /// too, and mixes its own dry signal (a clipping layer: `a (y − x)`,
    /// so with the stage's unity excess the layer is `(1 − a) x + a y`).
    fn full_input(&self) -> bool {
        false
    }

    /// Steady-state complex amplitudes `[DC, H1, …, H15]` (cosine phase) of
    /// its path for `amp · cos(2π f n / rate)`;
    /// `None` when it has no closed form (the readout simulates it).
    fn steady_tone(&self, rate: f64, freq: f64, amp: f64) -> Option<ToneSpectrum>;

    /// Cost of simulating it in a readout at `rate`, in tape layers (0:
    /// closed form; a tape layer without substeps is 1).
    fn readout_cost(&self, rate: f64) -> f64;

    /// Settling a simulated readout tone needs for it, seconds, after
    /// [`Self::presettle`].
    fn readout_settle_s(&self) -> f64 {
        0.0
    }

    /// Put the slow part of `st` (envelopes) where the clamped input `xc`,
    /// looped forever, would leave it at the loop's start, so a simulated
    /// steady tone needs no settling for it. Off the audio thread.
    fn presettle(&self, _st: &mut Self::State, _xc: &[f64]) {}

    /// [`Self::presettle`] with the drive follow's gain `g` on its drive
    /// (a clipping layer's; the others carry their own).
    fn presettle_at(&self, st: &mut Self::State, xc: &[f64], _g: f64) {
        self.presettle(st, xc);
    }

    /// `(depth, reach)` when the bound cut its bias reach short of the
    /// depth (a warning).
    fn bias_limit(&self) -> Option<(f64, f64)> {
        None
    }

    /// Its path's gain for small signals with its state at rest (flux and
    /// hysteresis carry no linear part: 0).
    fn rest_gain(&self) -> f64 {
        0.0
    }

    /// End of a block on one channel's state: flush decaying filter tails
    /// before they reach subnormals (a kind whose filters flush per sample
    /// leaves it empty).
    #[inline]
    fn end_block(&self, _st: &mut Self::State) {}
}
