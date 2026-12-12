//! Dynamic tube behaviour on a Chebyshev curve: supply sag and bias shift.
//!
//! The sag and bias options of a Chebyshev layer
//! ([`audivane_protocol::ChebyshevLayer::sag`] and `bias`). `DynamicsCore`
//! is the layer kind the harmonics stage runs for such a layer
//! (`crate::harmonics::layer`): built at an output rate, one sample at a time, its
//! bound split into a linear part plus a remainder, its envelopes presettled
//! for readouts; [`TubeDynamics`] wraps one core as a [`crate::Stage`] for tests and
//! benches (overs, and an output scale `1/B` that puts the bound at full
//! scale, so the tests can check the bound against 0 dBFS; the harmonics
//! stage itself plays unscaled).
//!
//! # Model
//!
//! The static curve is the one a Chebyshev layer applies,
//! `c(v) = v + S(v) − S(0)` with `S(v) = Σ_{k=2..9} a_k T_k(v)` and the
//! signed amplitudes of [`crate::harmonics::layer_amplitudes`]. Its small-signal gain is
//! `L = c'(0) = 1 + Σ_odd a_k T_k'(0)`. Envelope followers move the rail
//! and the operating point (`Swing`): the plate's follows the output
//! current, the screen's and the cathode bias's the effective grid swing
//! `r = g |x_c|` (`x_c` the input clamped to ±1, `g` the layer's drive: the
//! fraction of the curve's swing a full-scale input reaches, so the
//! detectors follow the drive and the drive follow, as a supply sees the
//! stage's current and a cathode its average current). Into the nominal
//! load the current is `r`; a load-following layer's is `g |i|`, `i` the
//! current its load draws per unit input (`crate::harmonics::layer::load`),
//! bounded at full current:
//!
//! ```text
//! e[n] = e[n−1] + α (r[n] − e[n−1]),  α = α_att if r[n] > e[n−1] else α_rel
//! α    = 1 − exp(−1 / (τ f_s))        (τ the time constant, f_s the rate)
//! s    = (1 − (1 − 10^(−D/20)) e_s)(1 − (1 − 10^(−D_g2/20)) e_g2)   the rail
//! b    = β e_b                        cathode bias (fixed: module docs below)
//! y    = L x_c + s δ(w; b/s),   w = past_edge(x_c / s, ·)
//! δ(u; b) = S(b + u) − S(b) − S'(b) u
//! ```
//!
//! **Sag is rail compression.** A class AB stage draws more current on loud
//! passages; its supply (source resistance into the reservoir) lets the
//! rail fall, and a lower rail scales the whole transfer characteristic
//! down: `s C(v / s)`, `s` the rail over its idle value (plate swing,
//! cutoff and grid-current onset all scale with it). The same grid drive
//! then reaches further along the curve: loud passages come out quieter at
//! the top and more distorted (harmonic `k` rises by about `(k − 1)` dB per
//! dB of sag on the low-level terms), as a real amp's do (a push-pull
//! pentode with 14 dB of feedback at −4 dB of drive simulated with a 1 dB
//! rail sag: −0.47 dB of gain, H3 +7 dB, H5 +10 dB). The small-signal gain
//! stays `L` (a tube's gain hardly depends on its rail), so the direct path
//! is `L x` at every rail and only the distortion `s δ(x/s)` moves. `D` is
//! the rail's drop at full output current (the supply's regulation: about
//! 7 % for a solid-state rectifier into a capacitor, 15 % for a tube
//! rectifier, [`audivane_protocol::HarmonicsSupply::typical`]). A pentode's
//! screen supply (`D_g2`, its detector `r²`: screen current rises steeply
//! toward full swing) multiplies in, since a pentode's plate current
//! follows its screen voltage. Its dropping resistor sets a local drop
//! (`DynamicsCore::rail_at`). The envelope's ripple (it follows `|x|`
//! within a cycle) modulates the rail a little, which adds faint odd
//! products at low frequencies, as a real supply's ripple does.
//!
//! **Past the edge.** The curve is the device's up to its end (input
//! units `1/g`, where the preset's grid swing ends); a sagging rail drives
//! it there and beyond, which in real gear is clipping. No headroom is
//! reserved. `process::past_edge` is where the curve's argument goes past full
//! scale; for now the fitted polynomial continues there (the same
//! distortion law, smooth and band-limited: more compression and more
//! distortion as the rail falls) up to [`PAST_EDGE_DB`] beyond the edge,
//! which covers the typical supplies' rail and screen, and is held there.
//! A device's own curve past its swing (grid current, cutoff, rail clip)
//! replaces that one function.
//!
//! **Bias shift** (`β` in ±0.25 of full scale) evaluates the curve at
//! `b + u` minus its value at `b`, so odd orders produce even harmonics and
//! the even/odd balance shifts. Two kinds (`core::BiasShift`):
//!
//! - *cathode bias* (the default): the average current under drive raises
//!   the cathode's voltage through its resistor, so the operating point
//!   follows an envelope of the grid swing (attack and release: the
//!   resistor on its bypass capacitor; toward cutoff, `β < 0`, in a class
//!   AB stage), and it scales with the rail (`b/s`): a cathode-biased stage
//!   re-centres itself as the rail sags;
//! - *fixed bias* (its own negative supply): drive does not move it, but the
//!   rail does: the fixed grid voltage sits `(1/s − 1)` of its bias further
//!   out on the compressed curve, so `b/s = β (1/s − 1)/(1/s_min − 1)`,
//!   reaching `β` at the full sag (about `(10^(D/20) − 1)` of the bias
//!   voltage in the curve's units). It needs a sag to act.
//!
//! The slope at the operating point, `c'(b)`, differs from `L` by about
//! `Σ_even a_k T_k''(0) b`; it is compensated (the `− S'(b) u` term): the
//! direct path stays exactly `L x` at every `b`, so the slow envelope
//! changes the harmonic balance and never the level; the distortion terms
//! keep no linear part, the harmonics stage's rule, so per-order filters on
//! them never change the music's response; and the split into linear part
//! and remainder is exact. It costs one more lane (`U_k(b)`, as
//! `T_k' = k U_{k−1}`) in the same recurrence. `core::BiasShift` is the
//! operating point's source and reach on its own, for any other slow shift
//! (a coupling capacitor charged by grid current: blocking).
//!
//! **Push-pull.** A balanced pair's halves shift together and the output
//! is their difference, `f(b + u) − f(b − u)`: odd in `u` at every common
//! shift, so the shift moves the odd harmonics only. The combined curve
//! fixes the half's odd part (`f_o = S_o / 2`, `S_o` the curve's odd part),
//! so a pair plays `δ_o(u; b)` of the shifted curve with its even part at
//! rest, `Σ_even a_k D_k(u_0)` (the pair's mismatch, which a common shift
//! does not translate), `u_0` the unbiased excursion on the same rail
//! (`process::rail_arg` without the bias: near the curve's end the bias clamp
//! shortens only the shifted one). The half's even part (its cutoff asymmetry) cancels
//! in a balanced pair at rest and is not known from the combined curve, so
//! its first-order effect under a shift (odd terms linear in `b`) is not
//! modelled. A pure cubic pair reads the same at every shift.
//!
//! **DC.** `δ(0; b) = 0` exactly for every `b`, so `b` moving in silence
//! never makes a DC step. Under signal only the part of `δ` even in `u`,
//! `δ_e = (S(b+u) + S(b−u))/2 − S(b)`, makes DC; it goes (times `s`)
//! through the 5 Hz first-order DC blocker of the harmonics stage, and the
//! odd part `δ_o = (S(b+u) − S(b−u))/2 − S'(b) u` and the direct path pass
//! unfiltered (as in [`crate::harmonics`]). Its DC drifts with `b` and `s`
//! at the envelopes' pace (tens of ms to seconds), mostly slower than the
//! blocker's 32 ms time constant.
//!
//! # Bound
//!
//! Without sag the output depends on `(u, b)` only, `|u| <= 1`. The bias
//! range `[min(0, β), max(0, β)]` is certified on a grid of `b`: at each
//! grid point the power form of `L u + δ_o + b_0 δ_e` and of `δ_e` in `u`
//! goes through the harmonics stage's certified range (grid in `u` plus a
//! second-derivative margin), and between grid points a second margin
//! `h_b²/8 · max|∂²/∂b²|` covers the gap. With the blocker,
//! `y = L u + δ_o + b_0 δ_e − b_0 w`, `w` a positive average of past `δ_e`
//! over any reachable `(u, b)`, as in [`crate::harmonics`].
//!
//! **With sag** the rail `z = 1/s` runs over `[1, 1/s_min]` in
//! `RAIL_GRID` cells. In cell `[z_j, z_{j+1}]` the curve's argument stays
//! within `V_j = z_{j+1}` and its operating point `b/s` within
//! `[0, β z_{j+1}]`: the same certified ranges, each order's coefficient
//! scaled by `V_j^k` (the power form in `t = w / V_j`, `|t| <= 1`; `V_j`
//! is also held at the curve's reach past its edge, [`PAST_EDGE_DB`], where
//! the output is `L x + s δ(±m)` and joins the bound as such), the
//! operating points on a grid of spacing `h z_{j+1}` with the margin from
//! `∂²/∂b²` over `|w| <= V_j`, and every range times `s` in
//! `[1/z_{j+1}, 1/z_j]` (its interval product). A load-following layer's
//! clamp of a biased excursion (`max(end, z) − |b/s|`) only shortens `w`,
//! so its remainder stays within the distortion's range.
//!
//! A push-pull pair's even part is taken at `b = 0` at every grid point (the
//! `∂²/∂b²` margin of the whole curve still covers its odd part), on its
//! own excursion (the unbiased one, `|w_0| <= V_j` as well): its range adds
//! to the odd part's as an interval, never joined with it.
//!
//! The curve is evaluated beyond full scale by up to `|β|` (and by the
//! rail), where Chebyshev terms grow fast (`T_9(1.25) ≈ 256`). So the bias
//! reach is cut where the bound would exceed the curve's own under its
//! rail alone (at least 1) by [`BIAS_BOUND_BUDGET_DB`]: the `b` grid is
//! walked outward from 0 and stops before the first cell that would pass
//! it, and `b` is clamped to the certified reach
//! ([`TubeDynamics::bias_reach`], [`TubeDynamics::bias_limited`] for a
//! warning). Hi-fi curves keep the full ±0.25; every order at −20 dB keeps
//! only a few thousandths. The stage multiplies by `s = min(1, 1/B)`, so
//! inputs within full scale never exceed it; overs pass at unity slope
//! times `s`.
//!
//! With both depths 0 the core runs the harmonics stage's term-by-term
//! evaluation and certified bound, so it matches a one-layer
//! [`crate::harmonics::Harmonics`] bit for bit (while that stage's blocker
//! state stays above `2^-100`; below it this one flushes to 0).
//!
//! # Tilt
//!
//! A tilted layer's filtered orders (`crate::harmonics::layer::tilt`: the orders whose
//! filter `G_k` is not unity) leave the curve `S` above, which keeps the
//! unfiltered ones; `L` keeps every order's slope. Each filtered order is
//! split as the curve is, from the same recurrence (`T_k' = k U_{k−1}`,
//! `U_{k−1}(b)` the fourth lane before step `k`):
//!
//! ```text
//! e_k = (T_k(b+u) + T_k(b−u))/2 − T_k(b)          even in u (its DC)
//! o_k = (T_k(b+u) − T_k(b−u))/2 − k U_{k−1}(b) u   odd in u, no linear part
//! z_k = s o_k + HPF₅Hz(s e_k)                      its own one-state blocker
//! y   = L x + s δ_o + HPF₅Hz(s δ_e) + Σ_k a_k G_k(z_k)
//! ```
//!
//! So each order keeps its own corners, the low shelf on the odd orders
//! only, and its per-order override, as on a static layer (one filter on the
//! total distortion would lose them). At rest (`b = 0`, `d = 1`) an odd
//! order is all `o_k = D_k` and an even one all `e_k = D_k`, so the output
//! is the static tilted layer's (the blocker and the filter swap places on
//! an even order: equal up to rounding), and the static readouts, which
//! are the curves at rest in closed form, stay valid. Without a filtered
//! order nothing of this runs: the evaluation is the untilted one, bit for
//! bit.
//!
//! **Bound.** At each grid point `b` the certified ranges of `o_k + b_0 e_k`
//! and of `e_k` in `u` (their power forms, the same `b` margin from their
//! own second derivatives) widen each order's running ranges over
//! `[0, b]`. With the blocker `z_k = o_k + b_0 e_k − b_0 w_k`, `w_k` a
//! positive average of past `e_k`, so `z_k` lies in
//! `[lo, hi] = [min(o + b_0 e) − b_0 max e, max(o + b_0 e) − b_0 min e]`
//! (without it, the range of `o_k + e_k`), widened to hold 0 (the filter's
//! state at rest). Every past input of `G_k` lies there too, so with
//! `m, r` its middle and radius
//! `|a_k G_k(z_k)| <= |a_k| (|m G_k(1)| + r ‖g_k‖₁)`, `‖g_k‖₁` the filter's
//! certified L1 norm. Each order adds that to the curve's bound and to its
//! remainder (the triangle inequality over the parts). At `b = 0` it is
//! the static tilted stage's per-term bound, which this uses there, so a
//! tilted layer with sag alone has exactly the static tilted bound; the
//! reach is cut at [`BIAS_BOUND_BUDGET_DB`] over that bound. The per-order
//! filter and blocker states flush their decaying tails once per block
//! (`DynamicsCore::end_block`).
//!
//! # In the harmonics stage
//!
//! A Chebyshev layer with sag or bias cannot merge into the stage's
//! Chebyshev bank (its operating point moves per sample), so it runs on its
//! own, with its own envelopes and DC blocker per channel. Both depths
//! scale with the layer's amount (sag `depth_db × amount` dB, bias
//! `depth × amount`), so amount 0 (or both depths 0) keeps the layer in the
//! bank, the static stage bit for bit. Each layer reads its own plate
//! and screen rail. The dry signal and the linear part of the curve are
//! on the direct path. The live readout is the rail and bias point of the
//! layer. Its path
//! is its curve minus the dry signal, `p = y − x_c = (L − 1) x_c + s δ`.
//! Its bound is a `Split::Between` from leaving the direct gain on the
//! bank (residual `R`) to taking the dry signal (its own
//! certified bound `DynamicsCore::peak_bound`, which keeps the curve's joint
//! cancellations), certified over every envelope value (proof in
//! `crate::harmonics::layer`, "Bound"); alone in the stage, the composed bound is
//! exactly its own. It has no closed-form tone (the envelopes ripple with
//! it): readouts simulate it, presettling its envelopes to the tone's
//! periodic steady state (`DynamicsCore::presettle`) so second-long
//! envelopes cost no settling. A tilt on the layer runs in it ("Tilt"
//! above), not in the bank's filtered terms.

mod certify;
mod core;
mod process;
mod readout;
mod spec;
mod stage;

mod follow_terms;

#[cfg(test)]
mod tests;

use self::core::FLUSH_BELOW;
use self::process::{ORDER, rail_arg, rail_arg_overdrive};
use super::{LayerKind, Split};
use crate::harmonics::ToneSpectrum;

pub use certify::BIAS_BOUND_BUDGET_DB;
pub use process::PAST_EDGE_DB;
pub use readout::{UnderLoadPoint, under_load};
pub use spec::{
    BIAS_MAX_DEPTH, BiasConfig, ENVELOPE_MAX_MS, ENVELOPE_MIN_MS, SAG_MAX_DEPTH_DB, SagConfig,
    TubeDynamicsConfig, TubeDynamicsError,
};
pub use stage::TubeDynamics;

pub(crate) use core::{DynamicsCore, DynamicsState};
pub(crate) use follow_terms::Terms;
pub(crate) use process::{OVERDRIVE_M_FLOOR, PAST_EDGE_REACH, Swing};
pub(crate) use readout::READOUT_COST;

impl LayerKind for DynamicsCore {
    type State = DynamicsState;

    /// The curve with sag and bias minus the dry signal the bank carries,
    /// for the layer on its own supply.
    #[inline(always)]
    fn tick(&self, st: &mut DynamicsState, xc: f64) -> f64 {
        DynamicsCore::tick(self, st, xc) - xc
    }

    /// Its split on its own supply.
    fn split(&self) -> Split {
        // The rail leaves the direct gain at `L`.
        let (l, _, rem) = DynamicsCore::split(self);
        Split::Between {
            g0: 1.0 - l,
            r0: rem,
            g1: 1.0,
            r1: self.peak_bound(),
        }
    }

    fn margin(&self) -> f64 {
        // Rounding in the difference with the dry signal (its own bounds
        // carry their own margin).
        1e-12
    }

    fn steady_tone(&self, _rate: f64, _freq: f64, _amp: f64) -> Option<ToneSpectrum> {
        // The envelopes ripple with the tone: simulated.
        None
    }

    fn readout_cost(&self, _rate: f64) -> f64 {
        crate::harmonics::layer::tube_dynamics::READOUT_COST * self.cost_factor()
    }

    fn readout_settle_s(&self) -> f64 {
        // Its envelopes are presettled; its DC blocker settles as a tape
        // layer's.
        crate::harmonics::READOUT_SETTLE_SECONDS
    }

    fn presettle(&self, st: &mut DynamicsState, xc: &[f64]) {
        DynamicsCore::presettle(self, st, xc);
    }

    fn bias_limit(&self) -> Option<(f64, f64)> {
        DynamicsCore::bias_limit(self)
    }

    fn rest_gain(&self) -> f64 {
        // `L − 1`: the drive is 1 and the bias point 0 at rest.
        self.small_signal() - 1.0
    }

    #[inline]
    fn end_block(&self, st: &mut DynamicsState) {
        // The filtered orders' blockers and tilt filters.
        DynamicsCore::end_block(self, st);
    }
}
