//! The layer interface of the harmonics stage ([`crate::harmonics`]).
//!
//! Every layer has a **Chebyshev bank** and optional nonlinear paths.
//! The bank is the fast path for a static Chebyshev layer: one table of
//! terms, evaluated by one Chebyshev recurrence per sample. Tilted orders
//! have their own filters, and the even sum has a DC blocker. Other
//! curve paths implement [`LayerKind`]:
//!
//! - **build** at an output rate from its protocol layer ([`build_layer`];
//!   calibration here, off the audio thread);
//! - **run** per sample on the clamped input ([`LayerKind::tick`]), with one
//!   state per channel, so the stage splits for channel workers by handing
//!   each part its channel's states; two channels in lockstep where the kind
//!   vectorizes ([`LayerKind::tick_pair`], bit for bit as two ticks). A
//!   [`Group`] holds a core and its channel state. The stage dispatches
//!   once per path and block of samples;
//! - **bound**: its path as a linear part moved onto the stage's direct
//!   path plus a certified remainder ([`Split`]), combined by
//!   [`compose_bound`];
//! - **warnings** ([`layer_warnings`]: orders that alias);
//! - **readouts**: its steady-state tone in closed form when it has one
//!   ([`LayerKind::steady_tone`]), else simulated, with a cost hint
//!   ([`LayerKind::readout_cost`]) that thins the readout's sweeps when
//!   several slow layers are on;
//! - **validation** ([`validate_layer`], shared with the daemon);
//! - **end of block** ([`LayerKind::end_block`]): filter states that flush
//!   once per block rather than per sample (a tilted sag/bias layer's
//!   per-order filters).
//!
//! Adding a kind: implement [`LayerKind`] for its core, add a [`LayerGroup`]
//! variant with its lines in `each_kind!` and [`LayerGroup::split_channels`],
//! and its arms in [`build_layer`], [`layer_warnings`] and
//! [`validate_layer`]. A Chebyshev layer with sag or bias
//! ([`crate::tube_dynamics`]: its operating point moves per sample) leaves
//! the bank and runs as such a kind, [`DynamicsCore`]: its path is its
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
//! - [`Split::Fixed`] `{ linear: g, delayed: q, residual: R }`:
//!   `p[n] = −g x[n] − q x[n−1] + ρ'[n]` with `|ρ'| <= R`, so `r = |q| + R`.
//!   A flux layer's certified split is this with `g = q = λ/2`.
//! - [`Split::Between`] `{ g0, r0, g1, r1 }`: the segment between any two
//!   certified splits `(g0, r0)` and `(g1, r1)` of one path, its `θ = 0` end
//!   anywhere: for every `θ ∈ [0, 1]`,
//!   `p[n] = −((1 − θ) g0 + θ g1) x[n] + ρ_θ[n]` with
//!   `|ρ_θ| <= (1 − θ) r0 + θ r1`. The stage treats it as the fixed split
//!   `(g0, r0)` plus `θ` of the gain `g1 − g0` at `(r1 − r0)/(g1 − g0)` per
//!   unit (its ends ordered so that `g1 >= g0`).
//!
//! A hysteresis layer is the segment `{0, Y, 1, Q}`: its runtime holds its
//! path within `|p| <= Y` and `|x_c + p| <= Q` ([`crate::hysteresis`],
//! "Peak bound"), the splits `(0, Y)` and `(1, Q)`.
//!
//! **Sag and bias layers** ([`DynamicsCore`]) are the other case for the
//! second form. Layer `j`'s core gives `y_j = L_j x + δ_j`, its distortion
//! at its rail `s_j` (rail compression, `s δ(x/s)`: the rail never moves
//! the direct gain) with `|δ_j| <= R_j`, and `|y_j| <= B_j` (the core's
//! certified bounds over every rail in `[s_min,j, 1]`, every bias point `b`
//! the clamped envelope reaches, `[0, reach]`, and any DC-blocker past:
//! every envelope value the followers can hold, since they stay in
//! `[0, 1]`).
//!
//! **Supply.** Each sag/bias layer has its own plate and screen rail
//! ([`Supply`]). Its path adds `p = y − x = δ + (L − 1) x` to the bank's
//! dry signal. The two certified splits are
//!
//! ```text
//! p = −(1 − L)·x + δ                   (g0, r0) = (1 − L, R)
//! p = −x + y                           (g1, r1) = (1, B)
//! ```
//!
//! The far end keeps the curve's joint cancellations and gives the
//! standalone [`crate::tube_dynamics`] bound. Both ends hold at the same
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
//! times `1 +` the largest margin of the parts ([`LayerKind::margin`]).
//!
//! **Each kind's split.** With flux layers (`g = q = λ_j/2`,
//! `R_j`), hysteresis layers (`{0, Y_i, 1, Q_i}`) and the bank's filtered
//! terms (`T = Σ T_t`) the formula is term for term the one in the
//! [`crate::harmonics`] docs,
//! `B_cheb(L − Σλ/2 − Σθ) + Σ(λ/2 + R) + Σ((1 − θ)Y + θQ) + ΣT_t`, with
//! margins 1 ppm for hysteresis and 1e-12 for flux, sag/bias layers and
//! filtered terms (0 for the bank alone). [`compose_bound`] adds the terms in
//! a fixed order (fixed splits in config order, then segments in the greedy
//! order; `T` last), so the bounds of stages without hysteresis are
//! bit-identical; a [`Split::Between`] only
//! adds terms where one is present.

use crate::flux::{ChannelState as FluxState, FluxConfig, FluxCore};
use crate::harmonics::HarmonicsAnalysisConfig;
use crate::harmonics::{HarmonicsError, LEN, ToneSpectrum, check_chebyshev};
use crate::harmonics_circuit::resample::Resampler;
use crate::harmonics_clip::ClipCore;
use crate::harmonics_load::{LOAD_OVERSAMPLE, LoadCore};
use crate::harmonics_sim::{SimUnit, cached_core, cached_scaled_core, max_threads, par_map};
use crate::harmonics_tilt::TiltFilter;
use crate::hysteresis::{ChannelState as HysteresisState, HysteresisConfig, HysteresisCore};
use crate::tube_dynamics::{DynamicsCore, DynamicsState, Terms, TubeDynamicsConfig};
use audivane_protocol::{ALLOWED_RATES, HARMONICS_ORDERS, HIGH_OUTPUT_RATES, HarmonicsLayer};
use std::fmt;

/// Top of the audio band, for the order cap ([`layer_warnings`]).
pub(crate) const AUDIO_BAND_HZ: f64 = 20_000.0;
/// Rate the daemon calibrates flux layers at when it validates them
/// ([`validate_layer`]).
const VALIDATION_RATE_HZ: f64 = 96_000.0;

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

impl LayerKind for FluxCore {
    type State = FluxState;

    #[inline(always)]
    fn tick(&self, st: &mut FluxState, xc: f64) -> f64 {
        FluxCore::tick(self, st, xc)
    }

    #[inline(always)]
    fn tick_scaled(&self, st: &mut FluxState, xc: f64, gin: f64, gout: f64) -> f64 {
        FluxCore::tick_gain(self, st, xc, gin, gout)
    }

    #[inline(always)]
    fn tick_pair_scaled(
        &self,
        st0: &mut FluxState,
        st1: &mut FluxState,
        xc: [f64; 2],
        gin: f64,
        gout: f64,
    ) -> (f64, f64) {
        (
            FluxCore::tick_gain(self, st0, xc[0], gin, gout),
            FluxCore::tick_gain(self, st1, xc[1], gin, gout),
        )
    }

    fn split(&self) -> Split {
        // −(λ/2)(x[n] + x[n−1]) plus a residual within R.
        let (lambda, residual) = FluxCore::split(self);
        Split::Fixed {
            linear: 0.5 * lambda,
            delayed: 0.5 * lambda,
            residual,
        }
    }

    fn margin(&self) -> f64 {
        // Rounding in the shelves (as the flux stage).
        1e-12
    }

    fn reach_bound(&self) -> Option<f64> {
        match self {
            Self::Transformer(core) => core.series_growth(),
            Self::Head(_) => None,
        }
    }

    fn steady_tone(&self, rate: f64, freq: f64, amp: f64) -> Option<ToneSpectrum> {
        Some(self.tone_harmonics(freq, rate, amp))
    }

    fn readout_cost(&self, _rate: f64) -> f64 {
        0.0
    }

    #[inline]
    fn end_block(&self, st: &mut FluxState) {
        FluxCore::end_block(self, st);
    }
}

impl LayerKind for HysteresisCore {
    type State = HysteresisState;
    const PAIRED: bool = true;

    #[inline(always)]
    fn tick(&self, st: &mut HysteresisState, xc: f64) -> f64 {
        HysteresisCore::tick(self, st, xc)
    }

    #[inline(always)]
    fn tick_pair(
        &self,
        st0: &mut HysteresisState,
        st1: &mut HysteresisState,
        xc0: f64,
        xc1: f64,
    ) -> (f64, f64) {
        // Two independent ODE chains in 2-lane packed instructions.
        HysteresisCore::tick_pair(self, st0, st1, xc0, xc1)
    }

    #[inline(always)]
    fn tick_scaled(&self, st: &mut HysteresisState, xc: f64, gin: f64, gout: f64) -> f64 {
        // The core is built at the top of its range (`gin <= 1`): its path
        // brought back to the stage's level is held to its own bound.
        self.tick_held(st, xc, gin, gout)
    }

    #[inline(always)]
    fn tick_pair_scaled(
        &self,
        st0: &mut HysteresisState,
        st1: &mut HysteresisState,
        xc: [f64; 2],
        gin: f64,
        gout: f64,
    ) -> (f64, f64) {
        self.tick_pair_held([st0, st1], xc, gin, gout)
    }

    fn split(&self) -> Split {
        HysteresisCore::split(self)
    }

    fn margin(&self) -> f64 {
        // RK4 discretization and rounding (as the hysteresis stage).
        1e-6
    }

    fn reach_bound(&self) -> Option<f64> {
        self.series_growth()
    }

    fn steady_tone(&self, _rate: f64, _freq: f64, _amp: f64) -> Option<ToneSpectrum> {
        None
    }

    fn readout_cost(&self, rate: f64) -> f64 {
        // One RK4 step per sample, plus the substeps of big jumps (measured:
        // the step dominates, `tape_vintage` costs ~1.2× `tape_master` on
        // the readout tones and ~2.6× on music-level noise).
        self.readout_substeps(rate)
    }

    fn readout_settle_s(&self) -> f64 {
        // Its DC blocker and magnetization (the readout's default).
        crate::harmonics::READOUT_SETTLE_SECONDS
    }
}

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
        crate::tube_dynamics::READOUT_COST * self.cost_factor()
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

/// One layer path with its per-channel states.
#[derive(Clone, Debug)]
pub(crate) struct Group<K: LayerKind> {
    pub(crate) cores: Vec<K>,
    /// Each core's index in the config's layers.
    pub(crate) indices: Vec<usize>,
    /// `channels × cores.len()`, channel-major.
    states: Vec<K::State>,
    channels: usize,
    /// With the drive following the volume: each core's gains in front and
    /// after, `[gin, gout]` ([`FollowRamp`]; empty: none).
    pub(crate) gains: Vec<FollowRamp>,
    resampling: Vec<LoadResampling>,
}

#[derive(Clone, Debug)]
struct LoadResampling {
    fir: Resampler,
    direct: crate::harmonics::InputDelay,
    live: Vec<(f64, f64)>,
    live_pos: usize,
    live_now: (f64, f64),
    pentode: Option<crate::harmonics_load::pentode::PentodeState>,
}

impl LoadResampling {
    fn new(fir: Resampler, core: &LoadCore) -> Self {
        let latency = fir.latency_frames();
        Self {
            fir,
            direct: crate::harmonics::InputDelay::new(latency, 1).expect("FIR delay"),
            live: vec![(1.0, 0.0); latency / 2],
            live_pos: 0,
            live_now: (1.0, 0.0),
            pentode: core
                .pentode_fit()
                .map(|fit| crate::harmonics_load::pentode::PentodeState::new(fit, latency)),
        }
    }

    fn reset(&mut self) {
        self.fir.clear();
        self.direct.reset();
        self.live.fill((1.0, 0.0));
        self.live_pos = 0;
        self.live_now = (1.0, 0.0);
        if let Some(pentode) = &mut self.pentode {
            pentode.reset();
        }
    }

    #[inline]
    fn push_live(&mut self, point: (f64, f64)) {
        self.live_now = std::mem::replace(&mut self.live[self.live_pos], point);
        self.live_pos += 1;
        if self.live_pos == self.live.len() {
            self.live_pos = 0;
        }
    }
}

/// Values a drive-follow ramp moves linearly over one sub-block
/// ([`crate::harmonics::follow`]): at sample `i` of it, `v + (i + 1) d`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct FollowRamp {
    pub(crate) v: [f64; 3],
    pub(crate) d: [f64; 3],
}

impl FollowRamp {
    /// Held at `v`.
    pub(crate) fn at(v: [f64; 3]) -> Self {
        Self { v, d: [0.0; 3] }
    }

    /// The values at sample `i` of the sub-block.
    #[inline(always)]
    pub(crate) fn get(&self, i: usize) -> [f64; 3] {
        let k = (i + 1) as f64;
        [
            self.v[0] + k * self.d[0],
            self.v[1] + k * self.d[1],
            self.v[2] + k * self.d[2],
        ]
    }

    /// Move from where it is to `to` over the next `n` samples.
    pub(crate) fn toward(&mut self, to: [f64; 3], n: usize) {
        let inv = 1.0 / n.max(1) as f64;
        self.d = std::array::from_fn(|j| (to[j] - self.v[j]) * inv);
        // The end of the ramp lands on `to` exactly.
        self.v = std::array::from_fn(|j| to[j] - n as f64 * self.d[j]);
    }

    /// The sub-block is over: hold at its end.
    pub(crate) fn settle(&mut self, n: usize) {
        self.v = self.get(n.max(1) - 1);
        self.d = [0.0; 3];
    }
}

impl<K: LayerKind> Group<K> {
    /// [`LayerGroup::add_steady_tone`] of its layers.
    fn add_steady_tone(&self, y: &mut ToneSpectrum, rate: f64, freq: f64, amp: f64) {
        for (j, core) in self.cores.iter().enumerate() {
            // With the drive following the volume: the tone `gin` times
            // louder into the layer, `gout` after.
            let [gin, gout, _] = self.gains.get(j).map_or([1.0, 1.0, 0.0], |r| r.v);
            if let Some(tone) = core.steady_tone(rate, freq, gin * amp) {
                for (ym, f) in y.iter_mut().zip(tone) {
                    *ym += f * gout;
                }
            }
        }
    }

    fn new(core: K, index: usize, channels: usize) -> Self {
        Self {
            cores: vec![core],
            indices: vec![index],
            states: vec![K::State::default(); channels],
            channels,
            gains: Vec::new(),
            resampling: Vec::new(),
        }
    }

    /// [`Self::run`] with the follow gains ramping.
    #[inline(always)]
    fn run_follow(&mut self, c: usize, xc: &[f64], sum: &mut [f64], elapsed: usize) {
        let n = self.cores.len();
        let Some(st) = self.states.get_mut(c * n..(c + 1) * n) else {
            return;
        };
        for (i, (y, &x)) in sum.iter_mut().zip(xc).enumerate() {
            let mut h = 0.0;
            for ((core, s), g) in self.cores.iter().zip(st.iter_mut()).zip(&self.gains) {
                h += core.tick_follow(s, x, elapsed + i, g);
            }
            *y = h;
        }
    }

    /// [`Self::run_pair`] with the follow gains ramping.
    #[inline(always)]
    fn run_pair_follow(&mut self, c: usize, xc: [&[f64]; 2], sum: [&mut [f64]; 2], elapsed: usize) {
        let n = self.cores.len();
        let Some(st) = self.states.get_mut(c * n..(c + 2) * n) else {
            return;
        };
        let (st0, st1) = st.split_at_mut(n);
        let [x0, x1] = xc;
        let [y0, y1] = sum;
        let lanes = y0.iter_mut().zip(y1.iter_mut()).zip(x0).zip(x1);
        for (i, (((y0, y1), &x0), &x1)) in lanes.enumerate() {
            let (mut h0, mut h1) = (0.0, 0.0);
            let layers = self.cores.iter().zip(st0.iter_mut()).zip(st1.iter_mut());
            for (((core, s0), s1), g) in layers.zip(&self.gains) {
                let (p0, p1) = core.tick_pair_follow(s0, s1, [x0, x1], elapsed + i, g);
                h0 += p0;
                h1 += p1;
            }
            *y0 = h0;
            *y1 = h1;
        }
    }

    /// `sum[i] = p(xc[i])` on channel `c`.
    #[inline(always)]
    fn run(&mut self, c: usize, xc: &[f64], sum: &mut [f64], elapsed: usize) {
        if !self.gains.is_empty() {
            return self.run_follow(c, xc, sum, elapsed);
        }
        let n = self.cores.len();
        let Some(st) = self.states.get_mut(c * n..(c + 1) * n) else {
            return;
        };
        if let ([core], [st]) = (&self.cores[..], &mut *st) {
            // One layer: its state stays in registers.
            let mut s = *st;
            for (y, &x) in sum.iter_mut().zip(xc) {
                let mut h = 0.0;
                h += core.tick(&mut s, x);
                *y = h;
            }
            *st = s;
        }
    }

    /// [`Self::run`] on channels `c` and `c + 1` in lockstep.
    #[inline(always)]
    fn run_pair(&mut self, c: usize, xc: [&[f64]; 2], sum: [&mut [f64]; 2], elapsed: usize) {
        if !self.gains.is_empty() {
            return self.run_pair_follow(c, xc, sum, elapsed);
        }
        let n = self.cores.len();
        let Some(st) = self.states.get_mut(c * n..(c + 2) * n) else {
            return;
        };
        let (st0, st1) = st.split_at_mut(n);
        let [x0, x1] = xc;
        let [y0, y1] = sum;
        let lanes = y0.iter_mut().zip(y1.iter_mut()).zip(x0).zip(x1);
        if let ([core], [st0], [st1]) = (&self.cores[..], &mut *st0, &mut *st1) {
            let (mut s0, mut s1) = (*st0, *st1);
            for (((y0, y1), &x0), &x1) in lanes {
                let (mut h0, mut h1) = (0.0, 0.0);
                let (p0, p1) = core.tick_pair(&mut s0, &mut s1, x0, x1);
                h0 += p0;
                h1 += p1;
                *y0 = h0;
                *y1 = h1;
            }
            *st0 = s0;
            *st1 = s1;
        }
    }

    fn reset(&mut self) {
        self.states.fill(K::State::default());
        for lane in &mut self.resampling {
            lane.reset();
        }
    }

    /// [`LayerKind::end_block`] of every layer on channel `c`.
    #[inline]
    fn end_block(&mut self, c: usize) {
        let n = self.cores.len();
        if let Some(st) = self.states.get_mut(c * n..(c + 1) * n) {
            for (core, s) in self.cores.iter().zip(st) {
                core.end_block(s);
            }
        }
    }

    /// [`LayerKind::presettle`] of every layer on channel `c`.
    fn presettle(&mut self, c: usize, xc: &[f64]) {
        let n = self.cores.len();
        if let Some(st) = self.states.get_mut(c * n..(c + 1) * n) {
            for (j, (core, s)) in self.cores.iter().zip(st).enumerate() {
                let g = self.gains.get(j).map_or(1.0, |r| r.get(0)[0]);
                core.presettle_at(s, xc, g);
            }
        }
    }

    /// One single-channel group per channel, from its states; `self` is
    /// left without states.
    fn split_channels(&mut self) -> Vec<Self> {
        let n = self.cores.len();
        let states = std::mem::take(&mut self.states);
        (0..self.channels)
            .map(|c| Self {
                cores: self.cores.clone(),
                indices: self.indices.clone(),
                states: states.get(c * n..(c + 1) * n).unwrap_or_default().to_vec(),
                channels: 1,
                gains: self.gains.clone(),
                resampling: self.resampling.get(c).cloned().into_iter().collect(),
            })
            .collect()
    }
}

/// One layer's sag/bias curve and its supply (module docs, "Supply").
#[derive(Clone, Debug)]
pub(crate) struct Supply {
    pub(crate) cores: Vec<DynamicsCore>,
    /// Each core's index in the config's layers.
    pub(crate) indices: Vec<usize>,
    /// `channels × cores.len()`, channel-major.
    states: Vec<DynamicsState>,
    channels: usize,
    /// The layer's small-signal gain.
    lambda: f64,
    /// With the drive following the volume: each core's curve terms at the
    /// drive now ([`TermsRamp`]; empty: none). `Λ` stays the reference's.
    pub(crate) terms: Vec<TermsRamp>,
}

impl Group<LoadCore> {
    fn new_load(core: LoadCore, index: usize, channels: usize) -> Self {
        let resampling = core.resampler().map_or_else(Vec::new, |fir| {
            vec![LoadResampling::new(fir, &core); channels]
        });
        let mut group = Self::new(core, index, channels);
        group.resampling = resampling;
        group
    }

    #[inline]
    fn run_load(&mut self, c: usize, xc: &[f64], sum: &mut [f64], elapsed: usize) {
        if self.resampling.is_empty() {
            self.run(c, xc, sum, elapsed);
            return;
        }
        let Some(lane) = self.resampling.get_mut(c) else {
            return;
        };
        let core = &self.cores[0];
        let st = &mut self.states[c];
        let fit = core.pentode_fit();
        let mut high = [0.0; LOAD_OVERSAMPLE];
        sum.copy_from_slice(xc);
        lane.direct.run(0, sum);
        for (i, (y, &x)) in sum.iter_mut().zip(xc).enumerate() {
            lane.fir.up_group(x, &mut high);
            let start = (elapsed + i) * LOAD_OVERSAMPLE;
            for (p, sample) in high.iter_mut().enumerate() {
                *sample = core.distortion(st, *sample, start + p);
                if p == 0 && core.dynamic() {
                    lane.push_live(core.operating_point_sample(st, start));
                }
            }
            *y = core.rest_gain() * *y + lane.fir.down_group(&high);
            if let (Some(fit), Some(state)) = (fit, &mut lane.pentode) {
                *y += state.step(fit, x, core.plate(st));
            }
        }
    }

    fn presettle_load(&mut self, c: usize, xc: &[f64]) {
        let Some(lane) = self.resampling.get_mut(c) else {
            self.presettle(c, xc);
            return;
        };
        if xc.is_empty() {
            return;
        }
        // Feed one FIR's worth of cyclic history before reading the
        // high-rate period, including all fractional sample phases.
        let mut fir = lane.fir.clone();
        let mut high = [0.0; LOAD_OVERSAMPLE];
        let history = fir.latency_frames();
        let start = (xc.len() - history % xc.len()) % xc.len();
        for &x in xc.iter().cycle().skip(start).take(history) {
            fir.up_group(x, &mut high);
        }
        let mut period = Vec::with_capacity(xc.len() * LOAD_OVERSAMPLE);
        for &x in xc {
            fir.up_group(x, &mut high);
            period.extend_from_slice(&high);
        }
        let core = &self.cores[0];
        let state = &mut self.states[c];
        core.presettle(state, &period);
        if let Some(pentode) = &mut lane.pentode {
            pentode.presettle(core.plate(state));
        }
    }

    /// `change` on layer `j`'s follow (`crate::harmonics_load`), its
    /// blocker states moved to the new form on every channel (as
    /// [`Supply`]'s, module docs of [`crate::tube_dynamics::Terms`]).
    pub(crate) fn load_follow(&mut self, j: usize, change: impl FnOnce(&mut LoadCore)) {
        let Some(core) = self.cores.get_mut(j) else {
            return;
        };
        let before = core.follow_forms();
        change(core);
        let after = core.follow_forms();
        let n = self.cores.len();
        for k in 2..LEN {
            let f = before[k] / after[k];
            if f != 1.0 {
                for c in 0..self.channels {
                    if let Some(st) = self.states.get_mut(c * n + j) {
                        st.core_mut().rescale_order(k, f);
                    }
                }
            }
        }
    }
}

/// `dcoef[k] = (k + 1) coef[k + 1]` (as [`DynamicsCore`] derives them).
#[inline(always)]
fn dcoef_of(coef: &[f64; LEN], dcoef: &mut [f64; LEN]) {
    for j in 1..LEN - 1 {
        dcoef[j] = (j + 1) as f64 * coef[j + 1];
    }
}

/// A sag/bias layer's curve terms with the drive following the volume
/// ([`crate::tube_dynamics::Terms`]): each value `v + (i + 1) d` at sample
/// `i` of a sub-block, the filtered orders through their own filters at
/// unit gain.
#[derive(Clone, Debug)]
pub(crate) struct TermsRamp {
    coef_v: [f64; LEN],
    coef_d: [f64; LEN],
    weight_v: [f64; LEN],
    weight_d: [f64; LEN],
    /// `(k + 1) a_{k+1}` of the held terms (`coef_v`).
    dcoef_v: [f64; LEN],
    /// The filtered orders with weight 0 while held (bit `k − 2`; 0 while
    /// it ramps).
    zero: u8,
    pub(crate) filters: [Option<TiltFilter>; LEN],
    /// Held: each filtered order's filter scaled by its amplitude (`None`
    /// at 0), the configured core's form
    /// ([`crate::tube_dynamics::Terms::scaled`]).
    scaled: [Option<TiltFilter>; LEN],
    top: usize,
    top_all: usize,
    pub(crate) tilted: bool,
    /// Whether it ramps this sub-block (held: the values are `v`, nothing
    /// to compute per sample).
    pub(crate) moving: bool,
    /// The layer's drive (linear) as the terms' values, `v + (i + 1) d`
    /// (a plain sag/bias layer's follow: its curve's end and its
    /// envelopes' grid swing).
    drive_v: f64,
    drive_d: f64,
}

impl TermsRamp {
    /// Held at zero terms, with `filters` on the orders that have one and
    /// `top` the highest unfiltered order that can carry a term.
    pub(crate) fn new(filters: [Option<TiltFilter>; LEN], top: usize) -> Self {
        let top_all = (2..LEN)
            .filter(|&k| filters[k].is_some())
            .fold(top, usize::max);
        Self {
            coef_v: [0.0; LEN],
            coef_d: [0.0; LEN],
            weight_v: [0.0; LEN],
            weight_d: [0.0; LEN],
            dcoef_v: [0.0; LEN],
            zero: 0,
            tilted: filters.iter().any(Option::is_some),
            moving: false,
            drive_v: 1.0,
            drive_d: 0.0,
            scaled: [None; LEN],
            filters,
            top,
            top_all,
        }
    }

    /// Whether an order is filtered.
    pub(crate) fn filtered(&self, k: usize) -> bool {
        self.filters.get(k).is_some_and(Option::is_some)
    }

    /// The layer's amplitudes `a` (by order) split into unfiltered terms
    /// and filtered weights.
    fn split(&self, a: &[f64; LEN]) -> ([f64; LEN], [f64; LEN]) {
        let mut coef = [0.0; LEN];
        let mut weight = [0.0; LEN];
        for k in 2..LEN {
            if self.filtered(k) {
                weight[k] = a[k];
            } else {
                coef[k] = a[k];
            }
        }
        (coef, weight)
    }

    /// Hold at amplitudes `a` (by order).
    pub(crate) fn hold(&mut self, a: &[f64; LEN]) {
        (self.coef_v, self.weight_v) = self.split(a);
        self.coef_d = [0.0; LEN];
        self.weight_d = [0.0; LEN];
        self.drive_d = 0.0;
        self.held();
    }

    /// Hold at amplitudes `a` and drive `drive` (linear).
    pub(crate) fn hold_at(&mut self, a: &[f64; LEN], drive: f64) {
        self.hold(a);
        self.drive_v = drive;
    }

    /// [`Self::toward`] with the drive moving to `drive` too.
    pub(crate) fn toward_at(&mut self, a: &[f64; LEN], drive: f64, n: usize) {
        self.toward(a, n);
        let nf = n.max(1) as f64;
        self.drive_d = (drive - self.drive_v) / nf;
        self.drive_v = drive - nf * self.drive_d;
    }

    /// Held at `coef_v` and `weight_v`: their derived values.
    fn held(&mut self) {
        self.moving = false;
        dcoef_of(&self.coef_v, &mut self.dcoef_v);
        self.zero = 0;
        for k in 2..LEN {
            let w = self.weight_v[k];
            self.scaled[k] = self.filters[k].filter(|_| w != 0.0).map(|f| f.scaled(w));
            if self.filtered(k) && w == 0.0 {
                self.zero |= 1 << (k - 2);
            }
        }
    }

    /// The scale of each order's blocker state in its form now: the held
    /// amplitude in the configured form, 1 in the ramping one (module docs
    /// of [`crate::tube_dynamics::Terms`]).
    pub(crate) fn forms(&self) -> [f64; LEN] {
        std::array::from_fn(|k| {
            if !self.moving && self.scaled[k].is_some() {
                self.weight_v[k]
            } else {
                1.0
            }
        })
    }

    /// Move from where it is to amplitudes `a` over the next `n` samples
    /// (the end lands on `a` exactly).
    pub(crate) fn toward(&mut self, a: &[f64; LEN], n: usize) {
        let (coef, weight) = self.split(a);
        let inv = 1.0 / n.max(1) as f64;
        let nf = n.max(1) as f64;
        for k in 0..LEN {
            self.coef_d[k] = (coef[k] - self.coef_v[k]) * inv;
            self.coef_v[k] = coef[k] - nf * self.coef_d[k];
            self.weight_d[k] = (weight[k] - self.weight_v[k]) * inv;
            self.weight_v[k] = weight[k] - nf * self.weight_d[k];
        }
        self.moving = true;
        self.zero = 0;
    }

    /// The sub-block is over: hold where it ended.
    pub(crate) fn settle(&mut self, n: usize) {
        if !self.moving {
            return;
        }
        let k = n.max(1) as f64;
        for j in 0..LEN {
            self.coef_v[j] += k * self.coef_d[j];
            self.weight_v[j] += k * self.weight_d[j];
        }
        self.drive_v += k * self.drive_d;
        self.coef_d = [0.0; LEN];
        self.weight_d = [0.0; LEN];
        self.drive_d = 0.0;
        self.held();
    }

    /// The values at sample `i` of a moving sub-block, into `v` (the
    /// unfiltered terms, their `S'` weights and the filtered weights).
    #[inline(always)]
    fn ramp_at(&self, i: usize, v: &mut [[f64; LEN]; 3]) {
        let k = (i + 1) as f64;
        let [coef, dcoef, weight] = v;
        for j in 2..LEN {
            coef[j] = self.coef_v[j] + k * self.coef_d[j];
            weight[j] = self.weight_v[j] + k * self.weight_d[j];
        }
        dcoef_of(coef, dcoef);
    }

    /// The terms at sample `i` of the sub-block (`scratch` holds a moving
    /// one's values).
    #[inline(always)]
    pub(crate) fn at<'a>(&'a self, i: usize, scratch: &'a mut [[f64; LEN]; 3]) -> Terms<'a> {
        if self.moving {
            self.ramp_at(i, scratch);
            self.terms_at(Some(&*scratch), i)
        } else {
            self.terms(None)
        }
    }

    /// The held terms (outside a ramp).
    #[inline(always)]
    pub(crate) fn held_terms(&self) -> Terms<'_> {
        self.terms(None)
    }

    /// The terms over `v` ([`Self::ramp_at`]; `None`: held).
    #[inline(always)]
    fn terms<'a>(&'a self, v: Option<&'a [[f64; LEN]; 3]>) -> Terms<'a> {
        self.terms_at(v, 0)
    }

    /// The drive now (held: its value; ramping: at sample `i`).
    #[inline(always)]
    pub(crate) fn drive_at(&self, i: usize) -> f64 {
        if self.moving {
            self.drive_v + (i + 1) as f64 * self.drive_d
        } else {
            self.drive_v
        }
    }

    /// [`Self::terms`] at sample `i` of the sub-block.
    #[inline(always)]
    fn terms_at<'a>(&'a self, v: Option<&'a [[f64; LEN]; 3]>, i: usize) -> Terms<'a> {
        let drive = self.drive_at(i);
        let (coef, dcoef, weight) = match v {
            Some([c, d, w]) => (c, d, w),
            None => (&self.coef_v, &self.dcoef_v, &self.weight_v),
        };
        Terms {
            coef,
            dcoef,
            weight,
            zero: self.zero,
            filters: &self.filters,
            scaled: &self.scaled,
            top: self.top,
            top_all: self.top_all,
            drive,
        }
    }
}

impl Supply {
    fn new(core: DynamicsCore, index: usize, channels: usize) -> Self {
        Self {
            lambda: core.small_signal(),
            cores: vec![core],
            indices: vec![index],
            states: vec![DynamicsState::default(); channels],
            channels,
            terms: Vec::new(),
        }
    }

    /// [`Self::run`] with the follow's terms ramping (the reference's `Λ`).
    #[inline(always)]
    fn run_follow(&mut self, c: usize, xc: &[f64], sum: &mut [f64], elapsed: usize) {
        let n = self.cores.len();
        let Some(st) = self.states.get_mut(c * n..(c + 1) * n) else {
            return;
        };
        let lambda = self.lambda;
        let mut v = [[0.0; LEN]; 3];
        for (i, (y, &x)) in sum.iter_mut().zip(xc).enumerate() {
            let mut h = 0.0;
            for ((core, s), r) in self.cores.iter().zip(st.iter_mut()).zip(&self.terms) {
                // Held: the values as they are, nothing per sample.
                let t = if r.moving {
                    r.ramp_at(elapsed + i, &mut v);
                    r.terms_at(Some(&v), elapsed + i)
                } else {
                    r.terms(None)
                };
                h += match (r.tilted, r.moving) {
                    (true, false) => core.tick_parts_terms::<true, true>(s, x, &t),
                    (true, true) => core.tick_parts_terms::<true, false>(s, x, &t),
                    (false, _) => core.tick_parts_terms::<false, false>(s, x, &t),
                };
            }
            *y = h + (lambda - 1.0) * x;
        }
    }

    /// Layer `j`'s follow terms held at amplitudes `a` (by order) and
    /// drive `drive` (linear).
    pub(crate) fn terms_hold(&mut self, j: usize, a: &[f64; LEN], drive: f64) {
        self.reform(j, |r| r.hold_at(a, drive));
    }

    /// Layer `j`'s follow terms ramping to amplitudes `a` and drive
    /// `drive` over `n` samples.
    pub(crate) fn terms_toward(&mut self, j: usize, a: &[f64; LEN], drive: f64, n: usize) {
        self.reform(j, |r| r.toward_at(a, drive, n));
    }

    /// The ramp is over: every layer's terms held where they ended.
    pub(crate) fn terms_settle(&mut self, n: usize) {
        for j in 0..self.terms.len() {
            self.reform(j, |r| r.settle(n));
        }
    }

    /// `change` on layer `j`'s terms, its blocker states moved to the new
    /// form on every channel.
    fn reform(&mut self, j: usize, change: impl FnOnce(&mut TermsRamp)) {
        let Some(r) = self.terms.get_mut(j) else {
            return;
        };
        let before = r.forms();
        change(r);
        let after = r.forms();
        let n = self.cores.len();
        for k in 2..LEN {
            let f = before[k] / after[k];
            if f != 1.0 {
                for c in 0..self.channels {
                    if let Some(st) = self.states.get_mut(c * n + j) {
                        st.rescale_order(k, f);
                    }
                }
            }
        }
    }

    /// `sum[i]` = the supply's path for `xc[i]` on channel `c`:
    /// `δ + (L − 1) x` on the layer's own rail.
    #[inline(always)]
    fn run(&mut self, c: usize, xc: &[f64], sum: &mut [f64], elapsed: usize) {
        if !self.terms.is_empty() {
            return self.run_follow(c, xc, sum, elapsed);
        }
        let n = self.cores.len();
        let Some(st) = self.states.get_mut(c * n..(c + 1) * n) else {
            return;
        };
        let lambda = self.lambda;
        if let ([core], [st]) = (&self.cores[..], &mut *st) {
            // The tilt picked once per block, so an untilted core's state
            // stays in registers.
            if core.tilted() {
                run_one::<true>(core, st, lambda, xc, sum);
            } else {
                run_one::<false>(core, st, lambda, xc, sum);
            }
        }
    }

    /// [`Self::run`] on channels `c` and `c + 1` (one after the other: the
    /// kind does not vectorize).
    #[inline(always)]
    fn run_pair(&mut self, c: usize, xc: [&[f64]; 2], sum: [&mut [f64]; 2], elapsed: usize) {
        let [x0, x1] = xc;
        let [y0, y1] = sum;
        self.run(c, x0, y0, elapsed);
        self.run(c + 1, x1, y1, elapsed);
    }

    fn reset(&mut self) {
        self.states.fill(DynamicsState::default());
    }

    /// [`DynamicsCore::end_block`] of every layer on channel `c` (with the
    /// drive following the volume, on the follow's filters, which can be on
    /// orders the configured layer has none for).
    #[inline]
    fn end_block(&mut self, c: usize) {
        let n = self.cores.len();
        if let Some(st) = self.states.get_mut(c * n..(c + 1) * n) {
            if self.terms.is_empty() {
                for (core, s) in self.cores.iter().zip(st) {
                    core.end_block(s);
                }
            } else {
                for ((core, s), r) in self.cores.iter().zip(st).zip(&self.terms) {
                    if r.tilted {
                        core.end_block_terms(s, &r.filters);
                    }
                }
            }
        }
    }

    fn presettle(&mut self, c: usize, xc: &[f64]) {
        let n = self.cores.len();
        if let Some(st) = self.states.get_mut(c * n..(c + 1) * n) {
            for (j, (core, s)) in self.cores.iter().zip(st).enumerate() {
                // With the follow, its envelopes see the drive now.
                let env = self.terms.get(j).map_or(core.env_gain(), |r| r.drive_at(0));
                core.presettle_env(s, xc, env);
            }
        }
    }

    /// One single-channel supply per channel, from its states.
    fn split_channels(&mut self) -> Vec<Self> {
        let n = self.cores.len();
        let states = std::mem::take(&mut self.states);
        (0..self.channels)
            .map(|c| Self {
                cores: self.cores.clone(),
                indices: self.indices.clone(),
                states: states.get(c * n..(c + 1) * n).unwrap_or_default().to_vec(),
                channels: 1,
                lambda: self.lambda,
                terms: self.terms.clone(),
            })
            .collect()
    }

    /// Its contribution to the stage bound (module docs, "Supply").
    fn split(&self) -> Split {
        LayerKind::split(&self.cores[0])
    }
}

/// [`Supply::run`] with one layer, its tilt known.
#[inline(always)]
fn run_one<const TILTED: bool>(
    core: &DynamicsCore,
    st: &mut DynamicsState,
    lambda: f64,
    xc: &[f64],
    sum: &mut [f64],
) {
    let mut s = *st;
    for (y, &x) in sum.iter_mut().zip(xc) {
        let delta = core.tick_parts_as::<TILTED>(&mut s, x);
        *y = delta + (lambda - 1.0) * x;
    }
    *st = s;
}

/// The layers of one kind, of any kind.
#[derive(Clone, Debug)]
pub(crate) enum LayerGroup {
    Flux(Group<FluxCore>),
    Hysteresis(Group<HysteresisCore>),
    /// A Chebyshev layer with sag or bias.
    Dynamic(Supply),
    /// Chebyshev layers whose distortion follows the load
    /// ([`crate::harmonics_load`]): all with sag or bias, or all without.
    Load(Group<LoadCore>),
    /// Chebyshev layers driven past their edge or crossing over
    /// ([`crate::harmonics_clip`]): each carries the curve whole against the
    /// stage's dry signal, `latency` samples late (the stage delays the rest
    /// to match, `crate::harmonics`, "Latency").
    Clip(Group<ClipCore>),
}

/// `$body` with `$group` bound to the [`Group`] of any [`LayerGroup`].
macro_rules! each_kind {
    ($layers:expr, $group:ident => $body:expr) => {
        match $layers {
            LayerGroup::Flux($group) => $body,
            LayerGroup::Hysteresis($group) => $body,
            LayerGroup::Dynamic($group) => $body,
            LayerGroup::Load($group) => $body,
            LayerGroup::Clip($group) => $body,
        }
    };
}

impl LayerGroup {
    /// An isolated magnetic layer in a series can drive its state past
    /// full scale within the device's certified input range.
    pub(crate) fn enable_magnetic_edge(&mut self, edge: f64, follow: bool) -> Option<f64> {
        match self {
            Self::Flux(g) => match g.cores.as_mut_slice() {
                [FluxCore::Transformer(core)] => core.enable_series_input(follow),
                _ => None,
            },
            Self::Hysteresis(g) => match g.cores.as_mut_slice() {
                [core] => core.enable_series_input(edge),
                _ => None,
            },
            _ => None,
        }
    }

    /// Whether its kind runs channel pairs in lockstep.
    pub(crate) fn paired(&self) -> bool {
        fn paired<K: LayerKind>(_: &Group<K>) -> bool {
            K::PAIRED
        }
        match self {
            LayerGroup::Flux(g) => paired(g),
            LayerGroup::Hysteresis(g) => paired(g),
            LayerGroup::Dynamic(_) | LayerGroup::Load(_) | LayerGroup::Clip(_) => false,
        }
    }

    /// Whether its layers take the stage's input as it comes
    /// ([`LayerKind::full_input`]).
    pub(crate) fn full_input(&self) -> bool {
        each_kind!(self, g => !g.cores.is_empty() && g.cores.iter().all(LayerKind::full_input))
    }

    /// The amounts of its layers that take the input as it comes.
    pub(crate) fn full_amount(&self) -> f64 {
        match self {
            LayerGroup::Clip(g) => g.cores.iter().map(ClipCore::wet_amount).sum(),
            _ => 0.0,
        }
    }

    /// Whether its layers take the input past full scale, and the bound
    /// that adds per unit of reach ([`LayerKind::reach_bound`]): `Some`
    /// only when every one does.
    pub(crate) fn reach_bound(&self) -> Option<f64> {
        each_kind!(self, g => g.cores.iter().map(LayerKind::reach_bound).sum())
    }

    /// Samples its path answers late (a clipping layer's oversampling,
    /// [`HysteresisCore::latency`] for a tape layer's): the stage feeds it
    /// the input now and its other paths the input that far back.
    pub(crate) fn latency(&self) -> usize {
        match self {
            LayerGroup::Load(g) => g.resampling.first().map_or(0, |r| r.fir.latency_frames()),
            LayerGroup::Clip(g) => g.cores.iter().map(ClipCore::latency).max().unwrap_or(0),
            LayerGroup::Hysteresis(g) => g
                .cores
                .iter()
                .map(HysteresisCore::latency)
                .max()
                .unwrap_or(0),
            _ => 0,
        }
    }

    /// Number of layers.
    pub(crate) fn len(&self) -> usize {
        each_kind!(self, g => g.cores.len())
    }

    #[inline]
    pub(crate) fn run(&mut self, c: usize, xc: &[f64], sum: &mut [f64], elapsed: usize) {
        match self {
            Self::Load(g) => g.run_load(c, xc, sum, elapsed),
            _ => each_kind!(self, g => g.run(c, xc, sum, elapsed)),
        }
    }

    #[inline]
    pub(crate) fn run_pair(
        &mut self,
        c: usize,
        xc: [&[f64]; 2],
        sum: [&mut [f64]; 2],
        elapsed: usize,
    ) {
        if let Self::Load(g) = self
            && !g.resampling.is_empty()
        {
            let [a, b] = sum;
            g.run_load(c, xc[0], a, elapsed);
            g.run_load(c + 1, xc[1], b, elapsed);
        } else {
            each_kind!(self, g => g.run_pair(c, xc, sum, elapsed));
        }
    }

    /// The layers' splits, in order.
    pub(crate) fn splits(&self) -> Vec<Split> {
        match self {
            LayerGroup::Flux(g) => g.cores.iter().map(LayerKind::split).collect(),
            LayerGroup::Hysteresis(g) => g.cores.iter().map(LayerKind::split).collect(),
            // One split for the whole supply.
            LayerGroup::Dynamic(g) => vec![g.split()],
            LayerGroup::Load(g) => g.cores.iter().map(LayerKind::split).collect(),
            LayerGroup::Clip(g) => g.cores.iter().map(LayerKind::split).collect(),
        }
    }

    /// The largest margin of its layers.
    pub(crate) fn margin(&self) -> f64 {
        each_kind!(self, g => g.cores.iter().map(LayerKind::margin).fold(0.0, f64::max))
    }

    /// Add each layer's closed-form tone to `y` (a layer without one adds
    /// nothing: [`Self::readout_cost`] says to simulate) and collect any
    /// sampled-bin aliases above order 15 into `extra`.
    pub(crate) fn add_steady_tone_with_aliases(
        &self,
        y: &mut ToneSpectrum,
        extra: &mut Vec<crate::harmonics_load::ExtraAlias>,
        rate: f64,
        freq: f64,
        amp: f64,
    ) {
        match self {
            LayerGroup::Flux(g) => g.add_steady_tone(y, rate, freq, amp),
            LayerGroup::Hysteresis(g) => g.add_steady_tone(y, rate, freq, amp),
            // The envelopes ripple with the tone: simulated; so is a curve
            // past its edge.
            LayerGroup::Dynamic(_) | LayerGroup::Clip(_) => {}
            // Its own follow, not the gains (`harmonics_load`).
            LayerGroup::Load(g) => {
                for core in &g.cores {
                    if let Some((tone, aliases)) = core.steady_tone_with_aliases(rate, freq, amp) {
                        for (ym, f) in y.iter_mut().zip(tone) {
                            *ym += f;
                        }
                        extra.extend(aliases);
                    }
                }
            }
        }
    }

    /// Cost of simulating its layers in a readout at `rate`, in tape layers.
    pub(crate) fn readout_cost(&self, rate: f64) -> f64 {
        each_kind!(self, g => g.cores.iter().map(|c| c.readout_cost(rate)).sum())
    }

    /// Whether a layer has no closed-form tone (the readout simulates it).
    pub(crate) fn simulated(&self) -> bool {
        self.readout_cost(crate::harmonics::READOUT_MAX_SIM_RATE) > 0.0
    }

    /// The longest settle its layers need in a simulated readout tone.
    pub(crate) fn readout_settle_s(&self) -> f64 {
        each_kind!(self, g => g.cores.iter().map(LayerKind::readout_settle_s).fold(0.0, f64::max))
    }

    /// [`LayerKind::presettle`] of its layers on channel `c`.
    pub(crate) fn presettle(&mut self, c: usize, xc: &[f64]) {
        match self {
            Self::Load(g) => g.presettle_load(c, xc),
            _ => each_kind!(self, g => g.presettle(c, xc)),
        }
    }

    /// The plate detector and its state for a single series layer. A
    /// separate crossover path has no plate detector.
    pub(super) fn supply_state(
        &mut self,
        channel: usize,
    ) -> Option<(&DynamicsCore, &mut DynamicsState)> {
        match self {
            Self::Dynamic(g) => Some((g.cores.first()?, g.states.get_mut(channel)?)),
            Self::Load(g) => Some(g.cores.first()?.supply_state(g.states.get_mut(channel)?)),
            Self::Clip(g) => g.cores.first()?.supply_state(g.states.get_mut(channel)?),
            Self::Flux(_) | Self::Hysteresis(_) => None,
        }
    }

    /// `(config index, depth, reach)` of each layer whose bias reach was cut.
    pub(crate) fn bias_limits(&self) -> Vec<(usize, f64, f64)> {
        each_kind!(self, g => g
            .cores
            .iter()
            .zip(&g.indices)
            .filter_map(|(c, &i)| c.bias_limit().map(|(d, r)| (i, d, r)))
            .collect())
    }

    /// `f(config index, drive d, operating point b)` for each sag/bias
    /// layer on channel `c` now (other kinds have none). A read: no
    /// allocation, nothing steps.
    #[inline]
    pub(crate) fn live(&self, c: usize, mut f: impl FnMut(usize, f64, f64)) {
        if let LayerGroup::Clip(g) = self {
            let n = g.cores.len();
            if let Some(st) = g.states.get(c * n..(c + 1) * n) {
                for ((core, s), &i) in g.cores.iter().zip(st).zip(&g.indices) {
                    if let Some((d, b)) = core.operating_point(s) {
                        f(i, d, b);
                    }
                }
            }
            return;
        }
        if let LayerGroup::Load(g) = self {
            let n = g.cores.len();
            if let Some(st) = g.states.get(c * n..(c + 1) * n) {
                for ((core, s), &i) in g.cores.iter().zip(st).zip(&g.indices) {
                    if core.dynamic() {
                        let (d, b) = g
                            .resampling
                            .get(c)
                            .map_or_else(|| core.operating_point(s), |r| r.live_now);
                        f(i, d, b);
                    }
                }
            }
            return;
        }
        let LayerGroup::Dynamic(g) = self else {
            return;
        };
        let n = g.cores.len();
        if let Some(st) = g.states.get(c * n..(c + 1) * n) {
            for ((core, s), &i) in g.cores.iter().zip(st).zip(&g.indices) {
                let (d, b) = core.operating_point(s);
                f(i, d, b);
            }
        }
    }

    /// Whether a load-following layer with sag or bias is in it (its
    /// simulated tones depend on the rate: [`crate::harmonics::readout`]).
    pub(crate) fn loads_dynamically(&self) -> bool {
        matches!(self, LayerGroup::Load(g) if g.cores.iter().any(LoadCore::dynamic))
    }

    /// Number of its layers with sag or bias (the readouts' under-load
    /// sweep runs for them).
    pub(crate) fn dynamic_len(&self) -> usize {
        match self {
            LayerGroup::Dynamic(g) => g.cores.len(),
            LayerGroup::Load(g) => g.cores.iter().filter(|c| c.dynamic()).count(),
            LayerGroup::Clip(g) => g.cores.iter().filter(|c| c.dynamic()).count(),
            LayerGroup::Flux(_) | LayerGroup::Hysteresis(_) => 0,
        }
    }

    /// The sum of its layers' [`LayerKind::rest_gain`].
    pub(crate) fn rest_gain(&self) -> f64 {
        each_kind!(self, g => g.cores.iter().map(LayerKind::rest_gain).sum())
    }

    pub(crate) fn reset(&mut self) {
        each_kind!(self, g => g.reset())
    }

    /// End of a block on channel `c` ([`LayerKind::end_block`]).
    #[inline]
    pub(crate) fn end_block(&mut self, c: usize) {
        each_kind!(self, g => g.end_block(c))
    }

    /// One single-channel group per channel.
    pub(crate) fn split_channels(&mut self) -> Vec<LayerGroup> {
        match self {
            LayerGroup::Flux(g) => g
                .split_channels()
                .into_iter()
                .map(LayerGroup::Flux)
                .collect(),
            LayerGroup::Hysteresis(g) => g
                .split_channels()
                .into_iter()
                .map(LayerGroup::Hysteresis)
                .collect(),
            LayerGroup::Dynamic(g) => g
                .split_channels()
                .into_iter()
                .map(LayerGroup::Dynamic)
                .collect(),
            LayerGroup::Load(g) => g
                .split_channels()
                .into_iter()
                .map(LayerGroup::Load)
                .collect(),
            LayerGroup::Clip(g) => g
                .split_channels()
                .into_iter()
                .map(LayerGroup::Clip)
                .collect(),
        }
    }
}

/// A slow layer's built core: what its build calibrates and probes (cached
/// across builds, [`crate::harmonics_sim`]).
#[derive(Clone, Debug)]
#[allow(clippy::large_enum_variant)] // Off the audio thread, a few dozen at most.
pub(crate) enum SlowCore {
    Hysteresis(HysteresisCore),
    Dynamics(DynamicsCore),
}

impl LayerGroup {
    /// Its parts a readout simulates on their own, single channel and at
    /// rest ([`crate::harmonics_sim`], "Separable tones").
    /// Flux layers have a closed form: none.
    pub(crate) fn sim_units(&self) -> Vec<SimUnit> {
        match self {
            LayerGroup::Flux(_) => Vec::new(),
            LayerGroup::Hysteresis(g) => g
                .cores
                .iter()
                .zip(&g.indices)
                .enumerate()
                .map(|(j, (core, &i))| SimUnit {
                    indices: vec![i],
                    group: LayerGroup::Hysteresis(Group {
                        gains: g.gains.get(j).map(|r| vec![*r]).unwrap_or_default(),
                        ..Group::new(core.clone(), i, 1)
                    }),
                })
                .collect(),
            LayerGroup::Dynamic(g) => vec![SimUnit {
                indices: g.indices.clone(),
                group: LayerGroup::Dynamic(Supply {
                    cores: g.cores.clone(),
                    indices: g.indices.clone(),
                    states: vec![DynamicsState::default(); g.cores.len()],
                    channels: 1,
                    lambda: g.lambda,
                    terms: g.terms.clone(),
                }),
            }],
            // Each on its own supply: each alone (a closed-form group has
            // none).
            LayerGroup::Load(g) if self.simulated() => g
                .cores
                .iter()
                .zip(&g.indices)
                .map(|(core, &i)| SimUnit {
                    indices: vec![i],
                    group: LayerGroup::Load(Group::new_load(core.clone(), i, 1)),
                })
                .collect(),
            LayerGroup::Load(_) => Vec::new(),
            // With the follow's gain on its drive, as it plays.
            LayerGroup::Clip(g) => g
                .cores
                .iter()
                .zip(&g.indices)
                .enumerate()
                .map(|(j, (core, &i))| SimUnit {
                    indices: vec![i],
                    group: LayerGroup::Clip(Group {
                        gains: g.gains.get(j).map(|r| vec![*r]).unwrap_or_default(),
                        ..Group::new(core.clone(), i, 1)
                    }),
                })
                .collect(),
        }
    }

    /// Its path alone for the clamped input `xc` on
    /// channel 0, from rest, with its slow state presettled on `xc[..period]`
    /// looped (`period == 0`: not presettled), run in one block as the stage
    /// runs one `process` call.
    ///
    /// A group that runs late ([`Self::latency`]) is read `latency` samples
    /// on, its input continued by repeating its last `period` samples (zeros
    /// with `period == 0`), so the path lines up with `xc` as every other
    /// kind's does.
    pub(crate) fn path(&self, xc: &[f64], period: usize) -> Vec<f64> {
        let mut g = self.clone();
        g.reset();
        if period > 0 {
            g.presettle(0, &xc[..period.min(xc.len())]);
        }
        // A path that answers `latency` samples late runs that much further
        // (the input continued periodically, or silence) and is read from
        // there, so it lines up with its input as the stage aligns it.
        let lat = self.latency();
        let n = xc.len();
        let mut input = xc.to_vec();
        input.extend((0..lat).map(|j| {
            if period > 0 && period <= n {
                xc[n - period + j % period]
            } else {
                0.0
            }
        }));
        let mut out = vec![0.0; input.len()];
        g.run(0, &input, &mut out, 0);
        g.end_block(0);
        out.drain(..lat);
        out
    }
}

/// Build every slow layer's core of `config` (tape, sag/bias, a load
/// emphasis) at each of `rates` on the worker threads, so the stage builds
/// that follow find them in the core cache. Errors are left for those
/// builds to report.
pub(crate) fn prebuild_slow_cores(config: &HarmonicsAnalysisConfig, rates: &[f64]) {
    let config = &*crate::harmonics::supply::resolve(config);
    let mut jobs: Vec<(usize, f64)> = Vec::new();
    let output = crate::harmonics_load::output_of(config);
    for (i, layer) in config.layers.iter().enumerate() {
        let slow = match layer {
            HarmonicsLayer::Hysteresis(_) => true,
            HarmonicsLayer::Chebyshev(l) => {
                l.is_dynamic() || crate::harmonics_load::applies(l, config)
            }
            HarmonicsLayer::Flux(_) | HarmonicsLayer::RectifiedSet(_) => false,
        };
        if slow && layer.enabled() {
            for &rate in rates {
                if !jobs.contains(&(i, rate)) {
                    jobs.push((i, rate));
                }
            }
        }
    }
    if jobs.len() > 1 {
        par_map(&jobs, max_threads(), |&(i, rate)| {
            let _ = build_layer(&config.layers[i], i, rate, 1, config.dc_block, output);
        });
    }
}

/// What a config layer becomes in the stage.
pub(crate) enum Built {
    /// A static Chebyshev layer: merged into the bank.
    Bank,
    /// Its own run (a group of one).
    Layer(LayerGroup),
    /// Its own run and its crossover error beside it (a sag/bias or load
    /// layer inside its edge: `crate::harmonics_clip`, "Crossover").
    Crossing(LayerGroup, LayerGroup),
    /// Nothing to apply (off, or amount 0).
    Silent,
}

/// `group` with layer `l`'s crossover error beside it when it crosses over
/// (a crossover-only clip core: inside its edge it adds the error alone).
fn with_crossing(
    l: &audivane_protocol::ChebyshevLayer,
    index: usize,
    rate: f64,
    channels: usize,
    dc_block: bool,
    group: LayerGroup,
) -> Result<Built, HarmonicsError> {
    if !(l.amount > 0.0 && l.has_crossover()) {
        return Ok(Built::Layer(group));
    }
    let core = ClipCore::build(l, rate, dc_block)?;
    Ok(Built::Crossing(
        group,
        LayerGroup::Clip(Group::new(core, index, channels)),
    ))
}

/// Build config layer `index` at `rate` for `channels` (off the audio
/// thread: flux and hysteresis layers are calibrated here, sag/bias layers
/// certified, load emphases fitted). `dc_block` is the stage's, `output`
/// its enabled output stage.
pub(crate) fn build_layer(
    layer: &HarmonicsLayer,
    index: usize,
    rate: f64,
    channels: usize,
    dc_block: bool,
    output: Option<&audivane_protocol::output_stage::OutputStage>,
) -> Result<Built, HarmonicsError> {
    build_layer_scaled(
        layer,
        index,
        rate,
        channels,
        dc_block,
        output,
        1.0,
        Held::default(),
        true,
    )
}

/// What the drive follow holds at the reference when it builds a layer at
/// another drive ([`crate::harmonics::follow`]): a sag/bias core's bias
/// reach (a load-following layer's in its units) and a load-following or
/// clipping layer's direct gain (`None`: the layer's own).
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Held {
    pub(crate) reach: Option<f64>,
    pub(crate) linear: Option<f64>,
    /// A clipping layer the follow drives: the range of gains on its drive
    /// its bound is taken over (`None`: not one; [`ClipCore::bound_at`]).
    pub(crate) clip_gain: Option<(f64, f64)>,
    /// The wired input voltage can reach this fitted layer's clip tail.
    pub(crate) wired_clip: bool,
}

/// [`build_layer`] with a flux or tape layer's drive times `scale` (the
/// drive follow, [`crate::harmonics::follow`]; a tape layer's scale is capped
/// where its loop stops integrating stably, [`HysteresisCore::drive_scale`]),
/// a sag/bias core certified at the bias reach `held` gives and a
/// load-following layer at its direct gain (the follow's bound holds the
/// reference's, [`Held`]) and from the core cache only with `cache`
/// (the follow's bound builds one at every offset of its grid).
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_layer_scaled(
    layer: &HarmonicsLayer,
    index: usize,
    rate: f64,
    channels: usize,
    dc_block: bool,
    output: Option<&audivane_protocol::output_stage::OutputStage>,
    scale: f64,
    held: Held,
    cache: bool,
) -> Result<Built, HarmonicsError> {
    let reach = held.reach;
    if !layer.enabled() {
        return Ok(Built::Silent);
    }
    Ok(match layer {
        // Driven past its edge: the device's own curve there, its load law,
        // sag and bias in front (`crate::harmonics_clip`, "Load, sag and
        // bias").
        HarmonicsLayer::Chebyshev(l) if l.amount > 0.0 && (l.drive_db > 0.0 || held.wired_clip) => {
            let output = output.filter(|_| l.follows_load());
            let build = if held.wired_clip {
                ClipCore::build_wired
            } else {
                ClipCore::build_driven
            };
            let mut core = build(l, rate, dc_block, output).map_err(|e| match e {
                HarmonicsError::InvalidLevel(m) if l.follows_load() || l.is_dynamic() => {
                    HarmonicsError::Dynamics(index, m)
                }
                e => e,
            })?;
            if let Some(linear) = held.linear {
                core.hold_linear(linear);
            }
            if let Some((g, g_hi)) = held.clip_gain {
                core.set_followed();
                core.bound_at(g, g_hi);
            }
            Built::Layer(LayerGroup::Clip(Group::new(core, index, channels)))
        }
        HarmonicsLayer::Chebyshev(l) if l.follows_load() && output.is_some() => {
            let stage = output.expect("checked");
            let mut core = LoadCore::build_reach(l, index, stage, rate, dc_block, reach)?;
            if let Some(linear) = held.linear {
                core.set_follow_linear(linear);
            }
            with_crossing(
                l,
                index,
                rate,
                channels,
                dc_block,
                LayerGroup::Load(Group::new_load(core, index, channels)),
            )?
        }
        HarmonicsLayer::Chebyshev(l) if l.is_dynamic() => {
            let build = || {
                let cfg = TubeDynamicsConfig::from_dynamic_layer(l, dc_block)
                    .map_err(|e| HarmonicsError::Dynamics(index, e.to_string()))?;
                DynamicsCore::try_new_plate(&cfg, rate, reach, l.shared_plate_depth())
                    .map(SlowCore::Dynamics)
                    .map_err(|e| HarmonicsError::Dynamics(index, e.to_string()))
            };
            let core = if cache && reach.is_none() {
                cached_core(layer, rate, dc_block, build)?
            } else {
                build()?
            };
            let SlowCore::Dynamics(core) = core else {
                unreachable!("a sag/bias layer's core")
            };
            with_crossing(
                l,
                index,
                rate,
                channels,
                dc_block,
                LayerGroup::Dynamic(Supply::new(core, index, channels)),
            )?
        }
        HarmonicsLayer::Chebyshev(l) if l.clips() => {
            let core = ClipCore::build(l, rate, dc_block)?;
            Built::Layer(LayerGroup::Clip(Group::new(core, index, channels)))
        }
        HarmonicsLayer::Chebyshev(_) => Built::Bank,
        HarmonicsLayer::RectifiedSet(_) => Built::Silent,
        HarmonicsLayer::Flux(l) => {
            // A linked transformer core drives the stage's real load; one on
            // its own has its own winding.
            let linked = output.filter(|_| l.followed_low_hz(output).is_some());
            let mut core = FluxCore::try_new_linked(&FluxConfig::from(l), rate, linked)
                .map_err(|e| HarmonicsError::Flux(index, e))?;
            if scale != 1.0 {
                core = core.scaled(scale);
            }
            Built::Layer(LayerGroup::Flux(Group::new(core, index, channels)))
        }
        HarmonicsLayer::Hysteresis(l) => {
            // Built (validated and calibrated) even at amount 0.
            let core = cached_scaled_core(layer, scale, rate, dc_block, || {
                HysteresisCore::try_new_scaled(&HysteresisConfig::from(l), rate, scale)
                    .map(|(c, _)| SlowCore::Hysteresis(c))
                    .map_err(|e| HarmonicsError::Hysteresis(index, e))
            })?;
            let SlowCore::Hysteresis(core) = core else {
                unreachable!("a tape layer's core")
            };
            if l.amount > 0.0 {
                Built::Layer(LayerGroup::Hysteresis(Group::new(core, index, channels)))
            } else {
                Built::Silent
            }
        }
    })
}

/// A layer's warnings at an output rate.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct LayerWarnings {
    /// Orders (index 0 = H2) that fold back into the audio band: harmonic
    /// `k` of a 20 kHz tone lands at `k × 20 kHz`, which aliases below
    /// 20 kHz when `k × 20 kHz > fs − 20 kHz`. Applied anyway, as at 1×.
    pub aliased_orders: [bool; HARMONICS_ORDERS],
    /// A layer that aliases significantly into the audio band below its
    /// clean rate: that rate, when the output rate is below it (none since
    /// tape layers run oversampled; kept for the readout's field).
    pub clean_rate_hz: Option<f64>,
}

/// The warnings of `layer` at `output_rate` (none when it is off or its
/// amount is 0). Flux layers are anti-aliased (ADAA): none. Sag and bias
/// never raise a curve's degree (the sag's gain modulation adds only narrow
/// sidebands around each harmonic): the Chebyshev order rule holds.
pub fn layer_warnings(layer: &HarmonicsLayer, output_rate: f64) -> LayerWarnings {
    let mut w = LayerWarnings::default();
    let on = layer.enabled() && layer.amount() > 0.0;
    if !on {
        return w;
    }
    match layer {
        HarmonicsLayer::Chebyshev(l) => {
            for (i, (o, level)) in w.aliased_orders.iter_mut().zip(&l.levels_db).enumerate() {
                let k = (i + 2) as f64;
                *o = level.is_some() && k * AUDIO_BAND_HZ > output_rate - AUDIO_BAND_HZ;
            }
        }
        // Tape layers run oversampled (`crate::hysteresis_machine`): none.
        HarmonicsLayer::Flux(_)
        | HarmonicsLayer::Hysteresis(_)
        | HarmonicsLayer::RectifiedSet(_) => {}
    }
    w
}

/// Validate the load-following layers of `config` as the engine builds
/// them: each Chebyshev layer with a load law, enabled or not, built into
/// the output stage, enabled or not (checked first:
/// [`crate::output_stage::validate`]), at 96 kHz. What can fail there does
/// not depend on the rate (the layer's curve, read at its raised drive in
/// polynomial form, and its sag, bias and tilt); the emphasis is fitted per
/// rate, smooth and within ±12 dB. Messages name `field` (e.g.
/// `chain.harmonics`). Off the audio thread (tens of milliseconds per
/// layer the fit cache has not seen).
pub fn validate_load_layers(field: &str, config: &HarmonicsAnalysisConfig) -> Result<(), String> {
    let config = &*crate::harmonics::supply::resolve(config);
    let Some(stage) = &config.output_stage else {
        return Ok(());
    };
    for (i, layer) in config.layers.iter().enumerate() {
        let HarmonicsLayer::Chebyshev(l) = layer else {
            continue;
        };
        // A layer driven past its edge runs its load law in its clip core
        // (built and checked with the stage).
        if l.follows_load() && l.drive_db <= 0.0 {
            let core = LoadCore::build(l, i, stage, VALIDATION_RATE_HZ, config.dc_block)
                .map_err(|e| format!("{field}.layers[{i}]: {e}"))?;
            // With the drive following the volume, at the drives it reaches
            // too (with the reference's bias reach, as the stage builds them).
            let reach = Some(core.layer_reach());
            for d in crate::harmonics::follow::checked_drives(config, i) {
                let at = audivane_protocol::ChebyshevLayer {
                    drive_db: d,
                    ..l.clone()
                };
                LoadCore::build_reach(&at, i, stage, VALIDATION_RATE_HZ, config.dc_block, reach)
                    .map_err(|e| {
                        format!(
                            "{field}.layers[{i}]: at drive {d:.2} dB (the volume reaches it): {e}"
                        )
                    })?;
            }
        }
    }
    Ok(())
}

/// Validate one layer's parameters, enabled or not (so turning it on cannot
/// pick up an invalid value); messages name `field` (e.g.
/// `chain.harmonics.layers[1]`). Flux layers are also calibrated once at
/// 96 kHz and hysteresis layers at every engine rate, so a target they
/// cannot reach fails here rather than when the chain builds. Off the audio
/// thread.
pub fn validate_layer(field: &str, layer: &HarmonicsLayer) -> Result<(), String> {
    match layer {
        HarmonicsLayer::Chebyshev(l) => check_chebyshev(l).map_err(|e| format!("{field}.{e}")),
        HarmonicsLayer::RectifiedSet(l) => l.validate().map_err(|e| format!("{field}.{e}")),
        HarmonicsLayer::Flux(l) => {
            if let Some(link) = &l.follow_output {
                link.validate().map_err(|e| format!("{field}.{e}"))?;
            }
            if let Some(t) = &l.transformer {
                t.validate().map_err(|e| format!("{field}.{e}"))?;
            }
            FluxCore::try_new(&FluxConfig::from(l), VALIDATION_RATE_HZ)
                .map(drop)
                .map_err(|e| format!("{field}: {e}"))
        }
        HarmonicsLayer::Hysteresis(l) => {
            // A bass EQ or machine that is switched off is checked too.
            if let Some(eq) = &l.bass_eq {
                eq.validate()
                    .map_err(|e| format!("{field}: hysteresis: {e}"))?;
            }
            if let Some(m) = &l.machine {
                m.validate()
                    .map_err(|e| format!("{field}: hysteresis: {e}"))?;
            }
            // Calibrated at every engine rate: the drive is rate independent
            // only up to the probe's resolution, and a layer that fails at one
            // rate must fail here, not when the chain builds there.
            let cfg = HysteresisConfig::from(l);
            for &rate in ALLOWED_RATES.iter().chain(HIGH_OUTPUT_RATES) {
                HysteresisCore::check(&cfg, f64::from(rate))
                    .map_err(|e| format!("{field}: {e} (at {rate} Hz)"))?;
            }
            Ok(())
        }
    }
}
