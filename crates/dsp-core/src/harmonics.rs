//! Harmonic distortion ("tube" / THD) waveshaper stage.
//!
//! Placed **after** the upsampler (at the output sample rate) and before
//! volume/quantizer, so the harmonics (2nd–9th) sit below Nyquist when
//! upsampling is high enough ([`aliasing`] measures what folds back). The
//! shaper is a sum of signed Chebyshev terms `a_k T_k(x)`, which makes
//! `|a_k|` the exact k-th harmonic amplitude relative to the fundamental at
//! full scale.
//!
//! The terms are evaluated one by one (the Chebyshev recurrence) as pure
//! distortion, `D_k(x) = T_k(x) − T_k'(0)·x − T_k(0)`: no offset and no
//! linear part. The linear parts go on the direct path,
//! `L = 1 + Σ_odd a_k T_k'(0)`, so a filter after one term (a later step)
//! never changes the music's frequency response. Only the even terms can
//! create DC, so only their sum goes through the 5 Hz first-order DC
//! blocker; the odd terms and the direct path carry the music unfiltered.
//!
//! The stage plays at its natural level: there is no cut for safety. `B`, a
//! certified bound of its output over `|x| <= 1`, is its worst-case peak
//! gain ([`Harmonics::peak_gain_db`]); the limiter and the output headroom
//! after it handle what goes over full scale, as for every stage. Samples
//! beyond full scale (inter-sample overs from the upsampler) are shaped at
//! `±1` and the excess passes with unity slope, so the quantizer still sees
//! and counts them.
//!
//! The small-signal gain is `L` (`T_k'(0) = k (−1)^((k−1)/2)` for odd `k`);
//! a full-scale fundamental also carries the odd terms' compression.
//!
//! # Layers
//!
//! A stage runs its layers in a chain (see "Series" below). One layer on its
//! own is the building block every layer of the chain is made of, and a stage
//! of one active layer is exactly it. Chebyshev layers are static polynomials,
//! so their terms merge exactly into one table of amplitudes, the
//! **Chebyshev bank**: the layer's levels with its signs, read at its drive
//! ([`layer_amplitudes`]) and scaled by its amount, summed order by order.
//! Every other layer kind runs on its own through the common layer interface
//! (`harmonics_layer`): build at a rate, per-sample tick with per-channel
//! state, bound split, warnings, readout hooks.
//! Flux layers ([`crate::flux`]) add their distortion path
//! `P⁻¹(ADAA₁(D)(P x))` with its own filter state; they carry no linear part
//! and no DC. Hysteresis layers ([`crate::hysteresis`]) add their
//! distortion-only Jiles-Atherton path `w · P⁻¹ HPF₅Hz(u − z)` (`z = P x_c`
//! the core's input through the optional bass EQ, `u` its normalized
//! magnetization around the rest point of an optional field offset) with its
//! own magnetic, EQ and DC-blocker state; they likewise carry no linear part
//! and decay to zero DC in silence. A Chebyshev layer with sag or bias
//! ([`crate::tube_dynamics`]) moves its operating point per sample, so it
//! leaves the bank and adds its distortion under its rail,
//! `s δ(x_c / s; b / s)` (rail compression), with its own envelopes and DC
//! blocker (and its tilt, if any: each filtered order through its own
//! blocker and filter). The layer has its own supply rail, with its
//! linear part and the dry signal forming the direct path. With both
//! depths at zero it stays in the bank. A layer with zero amount
//! contributes no signal.
//!
//! One bound covers the whole stage. A flux layer's path is
//! `−(λ/2)(x[n] + x[n−1])` plus a residual of at most `R` (its certified
//! split). A hysteresis layer's path is held by its runtime within
//! `|p| <= Y` and `|x_c + p| <= Q` (both probed through the whole layer
//! with margin and enforced for every input: [`crate::hysteresis`], "Peak
//! bound"), so for any split weight `θ ∈ [0, 1]`,
//! `p[n] = −θ x[n] + ρ_θ[n]` with `|ρ_θ| <= (1 − θ) Y + θ Q`. Filtered
//! (tilted) Chebyshev terms carry no linear part and are bounded on their
//! own (`T_t` each, see "Tilt" below). The stage output is the unfiltered
//! Chebyshev part with its direct gain lowered by `Σ λ_j/2 + Σ θ_i`,
//! plus everything else, so
//!
//! ```text
//! B = B_cheb(L − Σ_j λ_j/2 − Σ_i θ_i)
//!   + Σ_j (λ_j/2 + R_j)                       flux layers
//!   + Σ_i ((1 − θ_i) Y_i + θ_i Q_i)           hysteresis layers
//!   + Σ_t T_t                                 filtered Chebyshev terms
//! ```
//!
//! with `B_cheb(g)` the certified grid bound of the unfiltered terms with
//! direct gain `g` (DC blocker included) and `L` the direct gain of every
//! Chebyshev term, filtered or not. Choosing `θ_i ∈ [0, 1]` greedily so the
//! direct gain is not driven below zero (and taking the tighter of that
//! split and `θ_i = 0`) recovers the core's own hysteresis bound exactly for
//! a single hysteresis layer, the flux core's own bound for a single flux
//! layer, and the exact Chebyshev bound when none of flux, hysteresis and
//! tilt is present. Each part keeps its own certification; the margins are
//! 1 ppm with hysteresis (its RK4 step), else 1e-12 with flux or tilt. For
//! these kinds it is the generic composition of the layers' splits
//! (`harmonics_layer`, "Bound"): a hysteresis layer is a `Split::Between`
//! segment `{0, Y, 1, Q}`;
//! a sag/bias layer adds one too (its proof is there), and its bias reach is
//! cut where it would raise the bound more than 1 dB over its static
//! curve's ([`Harmonics::bias_limits`]).
//!
//! # Tilt
//!
//! A Chebyshev layer's tilt ([`audivane_protocol::HarmonicsTilt`]) sends
//! each order's term `a_k D_k` through its own filter `G_k`
//! (`harmonics_tilt`), unity at `k × 1 kHz`, so harmonic `k` of a sine at `f`
//! is `a_k G_k(k f)` relative to the input. The linear parts stay
//! on the direct path, so small signals keep a flat response; but `D_k` of
//! an odd order also carries fundamental-frequency content (the curve's
//! compression), which `G_k(f)` shapes: a full-scale fundamental's level
//! changes with frequency (the readouts and the level change count it).
//! Orders whose filter is unity stay in the merged table above, so a layer
//! without tilt (or with a flat one) runs as the untilted stage. Filtered
//! terms stay in the bank (one recurrence, one DC blocker for the even terms).
//! A tilted layer with sag or bias runs its filters in its own run instead
//! ([`crate::tube_dynamics`], "Tilt"), with the same per-term bound at rest.
//!
//! Bound with filters: the bank is bounded jointly, lag by lag
//! (`JointBound`). Every term is a memoryless `D_k(x_c)` through a linear
//! filter (its tilt filter, then the DC blocker for an even term), so the
//! output is `g x_c[n] + Σ_m F_m(x_c[n − m])` with `F_m` a polynomial whose
//! coefficients are the terms' impulse responses at lag `m`; each lag reads
//! its own input sample, so the supremum over all inputs within full scale is
//! the sum over lags of each `F_m`'s own maximum on `[−1, 1]`: the exact
//! worst case, certified on a grid with a curvature margin and a certified
//! rest. The stage also has the per-term bound (each filtered term at
//! `T = |w| (|m G(1)| + r ‖g‖₁)` on its own, `[m − r, m + r]` the range of
//! `D_k` on `[−1, 1]`, `‖g‖₁` a certified L1 norm, `2 b0 r ‖g‖₁` through the
//! blocker) and takes the smaller of the two. Strong tilts (say ±24 dB on
//! loud levels) raise the peak gain by what their true worst case needs. A
//! tilted layer with sag or bias keeps the per-term bound
//! ([`crate::tube_dynamics`]).
//!
//! # Series
//!
//! Two or more active layers (enabled, amount above 0) run one after the
//! other, in list order: each layer is its own device, layer `j` alone as the
//! single-layer stage above, with its own calibration (as if alone at
//! full-scale input), its own certified bound `B_j`, its own sag/bias supply
//! (nothing shared across layers) and its own DC blockers. The blockers sit at
//! each layer's output, like the coupling capacitor between two real stages,
//! so one layer's DC never moves the next one's operating point. With `P_j`
//! layer `j`'s output (the single-layer stage's, dry signal included):
//!
//! ```text
//! y_0 = x,    y_j = P_j(y_{j−1}),    y = y_n
//! ```
//!
//! **Gain staging.** Every layer feeds the next at the level it puts out:
//! later layers are driven at the music's level, as chained gear is, and
//! the levels compound (the readouts show the real result). Where a layer's
//! output goes past full scale, the next layer takes it as its device would
//! ("Series edge" below).
//!
//! **Series edge.** A layer driven at full scale puts out a little more
//! than full scale (its even orders lift one peak: about 1 % for a
//! driver), and a loud passage or a clipping layer more. Each layer of a
//! chain reads past `±1` what its device does there:
//!
//! - a static Chebyshev layer (`harmonics_clip::PastEdge`) at drive `d <= 1` is
//!   `(1 − a) x + a F(d x) / N`, and keeps reading `F`: its polynomial up
//!   to `|d x| = 1` (the curve's own edge, past the stage's full scale when
//!   `d < 1`), then its device's clip curve ([`audivane_protocol::ChebyshevLayer::clip`]), so
//!   the chain saturates as the amp does. Its even part goes through the DC
//!   blocker, its odd part straight on; its tilted terms hold their value
//!   at the edge;
//! - a clipping layer runs its curve as always; a load-following layer
//!   takes the input up to `1 + ε` (`SERIES_EDGE`; its emphasis and
//!   curve continue by themselves, `LayerKind::reach_bound`);
//! - an unlinked transformer winding or hysteresis tape layer can drive
//!   its magnetic state up to `1 + ε`. Linked transformers, windings with
//!   drive follow, and tape cores without spare integration range hold at
//!   full scale. The dry path carries excess beyond the magnetic reach;
//! - sag/bias layers and the flux record head hold at full scale and pass
//!   the excess at unity slope.
//!
//! Value and slope are continuous at `±1`, so a chain at exactly 0 dBFS
//! has no corner at its peaks (with the excess passed at unity, a
//! single-ended amp's H7 to H9 jumped from about -120 dBc to -85 there).
//! In a stage of one layer, the bank passes the excess at unity slope,
//! except in a wired approximation with no current fit: there a single
//! static Chebyshev layer reads `PastEdge` as in a chain, and plays the
//! wired clip core instead when the device's certified input reach passes
//! the curve's own edge `1 / d`. A clipping core processes the overs
//! through its own curve.
//!
//! **Bound.** The single-layer composition `B_bank(L − Σ g) + …` assumes
//! every part sees the same `x`; in a chain it is composed stage by stage.
//! For an input within `±R` (`R >= 1`) layer `j`'s output is within
//!
//! ```text
//! C_j(R) = B_j + P_j(R − 1)
//! ```
//!
//! (`B_j` bounds the shaped part for full-scale input histories, with its
//! margin; `P_j(t) = t` where the excess passes at unity, else the
//! certified reach past the edge: `harmonics_clip::PastReach`. A winding
//! adds at most `min(t, ε)` in magnetising-current drop, including recovery
//! from earlier samples within that input reach. A load-following layer's
//! continuation is in `B_j`). By induction from `R_0 = 1`, `R_j =
//! C_j(max(R_{j−1}, 1))` (times `1 + 1e-12` for rounding), and `R_n` is
//! the stage's certified peak gain for every input within full scale
//! ([`peak_reach`], [`LayerReach`]). A series config is refused only where
//! one of its layers is (and, defensively, where a layer's bound is not
//! finite and positive: [`HarmonicsError::Series`]).
//!
//! With one active layer the stage is built as the single-layer stage above
//! (bit for bit). On the audio thread each layer runs over the whole block
//! in turn, in place: no allocation and no locks; the channel split gives
//! each channel its part of every layer.
//!
//! **Readouts** are not separable in a chain: every tone runs through the
//! whole stage at the simulation rate (`StageSim`), each layer's
//! envelopes presettled on the steady state of its own input. The tones and
//! the level-change path are cached as one unit (every layer in order).
//! Cross terms reach orders above H9 (up to the product of the layers'
//! orders, at the product of their levels); the readouts show H2–H15, and
//! the aliasing ([`aliasing`]) is measured through the whole chain at the
//! output rate, every order included.
//!
//! # Output stage
//!
//! An optional output stage ([`audivane_protocol::OutputStage`],
//! [`crate::output_stage`]: the amp's output network into its load, a
//! linear filter `H`) runs after the layers, on every
//! channel, with its own state per channel (the channel split hands each
//! part its channel's). It is fitted off the audio thread when the stage
//! builds; disabled is the same as none, and a stage with an output stage
//! and no active layer runs only it. Its response is normalised to 0 dB
//! over the midband, so it changes the response, not the level. Its
//! magnitude follows the circuit's through 20 kHz and stays under a ceiling
//! to Nyquist at every rate; its phase is the circuit's where the rate and
//! the network allow it, else the minimum phase of that magnitude.
//!
//! **Bound.** A linear filter's peak gain for inputs within `±R` is
//! `R ‖h‖₁`, so the stage's is the layers' reach times the filter's
//! certified L1 norm ([`Harmonics::output_l1`]): `peak_reach(B, 1) · L1`
//! ([`Harmonics::peak_gain_db`]; the A/B headroom composes it the same way).
//!
//! # Input high-pass
//!
//! A fitted device (an Approximation in a wired path) can carry its
//! circuit's sub-sonic coupling as a cascade of first-order high-passes
//! after its input trim and before its layers
//! ([`crate::harmonics_input_hp`], [`audivane_protocol::HarmonicsInputHighPass`]):
//! DC never reaches the layers, so a Source's offset neither passes nor
//! moves the curves' operating point, as in the circuit. Its corners are
//! measured from the circuit when it is fitted.
//!
//! **Bound.** The cascade is linear, so for inputs within `±R` it puts out
//! at most `R ‖h‖₁` (its certified L1 norm, just under 2 for one corner);
//! the layers' reach is then composed from that (`peak_reach` continues
//! past full scale), and the output stage multiplies the result as above:
//! `L1_out · peak_reach([trim, ‖h‖₁, B], 1)`. A sub-sonic square within
//! full scale reaches that bound; music does not come near it.
//!
//! **Live tap.** The chain's live tap ([`crate::chain::HarmonicsTap`])
//! reads the whole path, from its input to the output stage and the load
//! calibration ([`Harmonics::process_layers`], then
//! [`Harmonics::process_output`]). It carries the level gains inside it
//! (the Source cut, the load calibration) for the live analysis' quiet
//! reference; [`Harmonics::linear_gain`] and [`Harmonics::live_dc`] are the
//! layers'.
//!
//! **Readouts** include it in closed form: harmonic `k` of a tone at `f`
//! leaves the layers at `k f` (folded at Nyquist) and the output stage
//! scales it by `|H(k f)|`, so against the fundamental it changes by
//! `|H(k f)| / |H(f)|` (the phases stay the layers', so the signs and `Gm`
//! are the curve's); `gain_db` includes `|H(f)|`. The aliasing probe and
//! the distortion spectrum weigh each partial by the response where it
//! lands (the spectrum's whole-stage line runs its window through `H`
//! exactly, bin by bin), and the level change runs the reference through
//! the filter after the layers. The small-signal gain stays the layers'
//! (the output stage is 0 dB at midband).

//!
//! # Drive follows volume
//!
//! With [`audivane_protocol::DriveFollow`] on, the operating point of each
//! layer after the volume control
//! moves with the effective master volume around a reference, each within
//! its kind's range, ramped on the audio thread, the bound taken over every
//! reachable offset and the readouts at the volume the config is built at
//! ([`follow`]).

pub use crate::harmonics_alias::{ALIAS_TONE_HZ, ALIAS_WARN_DB, aliasing};
pub use crate::harmonics_layer::{
    LayerWarnings, layer_warnings, validate_layer, validate_load_layers,
};
pub use crate::harmonics_sim::clear_readout_caches;
pub use crate::harmonics_spectrum::{SPECTRUM_POINTS, WAVE_POINTS, spectrum, wiring_spectrum};

pub(crate) use self::build::SERIES_EDGE;
pub use self::build::{LayerReach, peak_reach};
pub use self::math::harmonic_amplitudes;
pub use self::readouts::{
    MAX_SWEEP_HZ, MIN_SWEEP_DBFS, MIN_SWEEP_HZ, READOUT_FREQS_HZ, READOUT_LEVELS_DBFS,
    READOUT_SWEEP_FREQS_HZ, ReadoutSweeps, below_clean_rate, readout, readout_sweeps,
};
pub use self::spec::{HarmonicsError, ToneSpectrum, amplitudes, layer_amplitudes};
pub use self::stage::{Harmonics, LiveLayer};

pub(crate) use self::math::{
    Poly, certified_range, chebyshev_bound, chebyshev_power_forms, eval, poly_harmonics,
    tilt_term_bound,
};
pub(crate) use self::points::{folded_hz, keep_sampled_bins, spectrum_point};
pub(crate) use self::process::{Source, clamp_input};
pub(crate) use self::readout_sim::{coherent_dft, tone_signal};
pub(crate) use self::readouts::{
    READOUT_FLOOR_DB, READOUT_MAX_SIM_RATE, READOUT_SETTLE_SECONDS, SWEEP_STEP_DB, SWEEP_STEPS,
};
pub(crate) use self::spec::{
    DC_BLOCK_HZ, DEG, LEN, MIN_DRIVEN_FUNDAMENTAL, READOUT_LEN, SimTone, T_AT_0, T_SLOPE_0,
    check_chebyshev, in_bank,
};
pub(crate) use self::stage::InputDelay;

use self::bank::{ChebyshevBank, TiltTerm, joint_terms, split_terms};
#[cfg(test)]
use self::math::add;
use self::math::chebyshev_power_forms_to;
use self::readout_sim::{SERIES_LAYER_COST, StageSim, ToneSource, Tones};
use self::readouts::ReadoutPlan;
use self::spec::{CHUNK, DC_FLUSH_BELOW, GRID, INPUT_LIMIT};

#[cfg(test)]
use crate::Stage;
#[cfg(test)]
use crate::harmonics_tilt::JointBound;
#[cfg(test)]
use crate::{db_to_lin, lin_to_db};
#[cfg(test)]
use audivane_protocol::{ChebyshevLayer, HarmonicsLayer};
#[cfg(test)]
use std::f64::consts::PI;

#[path = "harmonics_analysis.rs"]
mod analysis;
#[cfg(test)]
#[path = "../tests/common/harmonics_reference.rs"]
mod reference;
pub use analysis::{HarmonicsAnalysisConfig, VolumePosition};
#[cfg(test)]
pub(crate) use reference::{fitted_system, preamp_power_curves};

#[path = "harmonics_bank.rs"]
mod bank;
#[path = "harmonics_build.rs"]
mod build;
#[path = "harmonics_math.rs"]
mod math;
#[path = "harmonics_points.rs"]
mod points;
#[path = "harmonics_process.rs"]
pub(crate) mod process;
#[path = "harmonics_readout_sim.rs"]
mod readout_sim;
#[path = "harmonics_readouts.rs"]
mod readouts;
#[path = "harmonics_spec.rs"]
mod spec;
#[path = "harmonics_stage.rs"]
mod stage;
#[path = "harmonics_supply.rs"]
pub(crate) mod supply;
pub use supply::validate_supply_links;

#[cfg(test)]
#[path = "harmonics_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "harmonics_dynamic_tests.rs"]
mod dynamic_tests;

#[cfg(test)]
#[path = "harmonics_readout_sim_tests.rs"]
mod readout_sim_tests;

#[path = "harmonics_follow.rs"]
pub mod follow;
pub use follow::{at_volume, drive_readout};

#[path = "harmonics_live.rs"]
pub mod live;

#[cfg(test)]
#[path = "harmonics_series_tests.rs"]
mod series_tests;

#[path = "harmonics_wiring.rs"]
mod wiring;
pub use wiring::{
    SMALL_SIGNAL_KNOB_DB, at_wiring_volume, measure_floor_circuit_share, validate_wiring,
    validate_wiring_at, wiring_readout,
};

#[path = "harmonics_chassis.rs"]
mod chassis;

#[path = "harmonics_fit.rs"]
pub mod fit;

#[cfg(all(test, feature = "qualification"))]
#[path = "harmonics_clipping_sweep.rs"]
mod clipping_sweep;
#[cfg(all(test, feature = "qualification"))]
#[path = "harmonics_music_corpus.rs"]
mod music_corpus;

#[cfg(test)]
#[path = "harmonics_feedback_recovery_tests.rs"]
mod feedback_recovery_tests;
