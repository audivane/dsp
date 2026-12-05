//! Tape magnetic hysteresis (Jiles-Atherton model): the core of a tape layer
//! of the harmonics stage ([`crate::harmonics`]).
//!
//! Re-derived from J. Chowdhury, *"Real-time physical modelling for analog tape
//! machines"* (DAFx-19), in dimensionless magnetization `m = M / M_s ∈ (-1, 1)`
//! and normalized applied field `h = H / a = g · x`:
//!
//! ```text
//! q      = h + α̃ m
//! m_an   = L(q) = coth(q) − 1/q
//! Δm     = m_an − m
//! δ      = sgn(dh)
//! δ_M    = 1  if δ · Δm > 0, else 0
//! χ_q    = c · L'(q) + δ_M · (Δm / (δ k̃))
//! dm/dh  = χ_q / (1 − α̃ χ_q)
//! ```
//!
//! Using the consistent chain-rule form `dm/dq = c L'(q) + δ_M (m_an − m)/(δ k̃)`
//! with `dq = dh + α̃ dm` avoids the `(1 − c) k̃ − α̃ |Δm|` singularity near
//! `c → 1` on discrete full-scale steps while keeping identical initial
//! susceptibility `χ₀ = (c / 3) / (1 − c α̃ / 3)`, identical Rayleigh low-field
//! hysteresis, and identical `c = 0` pinning dynamics.
//!
//! Over each sample interval `[n − 1, n]`, the applied field ramps linearly
//! `h(s) = h[n − 1] + s · Δh` (`Δh = h[n] − h[n − 1]`, constant sample-difference
//! derivative `dh/dt = Δh / T`), so the sample period cancels out of
//! `dm/ds = (dm/dh) · Δh`. Integration uses one classical 4th-order Runge-Kutta
//! (RK4) step per sample whenever `|Δh| <= min(0.5 k̃, 0.75)` (which covers
//! smooth audio across 44.1–768 kHz); larger discontinuous jumps (such as
//! full-scale digital steps or square waves at high drive) automatically
//! subdivide the linear ramp into equal RK4 substeps so the integrator remains
//! strictly stable and bounded for every input.
//!
//! Distortion-only output structure:
//!
//! ```text
//! z[n] = P(x_c)[n]                         core input (P = 1 without the bass EQ)
//! h[n] = g · z[n] + h_b                    applied field, h_b = asymmetry (knee units)
//! u[n] = (m[n] − m_b) / (χ_b g)
//! d[n] = clamp_D(u[n] − z[n])              residual against the core's own input
//! p[n] = clamp_Y,Q(amount · P⁻¹(HPF₅Hz(d))[n])
//! y[n] = s · (x_c[n] + p[n]) + s · (x[n] − x_c[n])
//! ```
//!
//! where `x_c = clamp(x, -1, 1)`. Without a field offset `m_b = 0` and
//! `χ_b = χ₀`; with one, `(h_b, m_b)` is the core's rest point (the
//! anhysteretic magnetization at the offset: where an AC bias field leaves
//! the tape) and `χ_b` its small-signal susceptibility, so the state starts
//! there (stored relative to it: silence stays exact zero, no DC step) and
//! the offset adds even orders with a phase that holds across levels. Because
//! `u[n] = z[n] + O(z²)` as `z → 0`, the residual has zero linear term: small
//! signals pass flat from 20 Hz to 20 kHz through the unfiltered direct path
//! with gain `s`, whatever `P` is. The **bass EQ pair** is a record/playback
//! pair: a 12 dB/oct low shelf `P` (unity at 1 kHz) in front of the core and
//! its exact inverse on the residual, so only the distortion sees it (bass
//! tones drive the core harder, harmonic `k` leaves through `P⁻¹(k f)`). The
//! 5 Hz first-order Direct Form I high-pass filter sits only on `d[n]` so
//! magnetic remanence after asymmetric transients (and the even orders' DC)
//! decays cleanly to exact zero during silence without altering the music's
//! frequency response.
//!
//! **Calibration.** The drive `g` is solved on the symmetric core
//! (`h_b = 0`): a 0 dBFS sine at the calibration frequency (probed at most
//! at 0.16 of the rate) gives the target H3. The offset then goes on in
//! absolute field units, `h_b = asymmetry` with the Langevin knee (`h = 1`,
//! where `L` has bent to 0.31 of saturation) as the unit, so its size
//! against the loop does not move with the drive and the drive does not move
//! with the offset. A layer is refused at build (and by the daemon, at every
//! engine rate) when a full-scale jump would need more than 4 × 128 stable
//! RK4 steps (each sample takes at most 128 substeps, so they are at most 4×
//! the stable step, still inside RK4's stability region), or when the offset
//! makes it expand: the calibration tone's fundamental more than 1 dB above
//! the small-signal gain at any level from −40 to 0 dBFS (an offset deep in
//! saturation, where the loop's slope grows with level).
//!
//! **Peak bound.** At build the layer's whole path, `p` as above (EQ, core,
//! residual clamp, blocker, inverse EQ, amount), runs from rest on probe
//! signals (`path_probe`: full-scale sines from 20 Hz to 20 kHz and
//! −6 dBFS bass sines, full-scale squares, held steps between the extremes,
//! random ramps, jumps and holds, and a search for the path's worst case:
//! held at an extreme, a swing toward the other and part of the way back
//! within a few milliseconds, and a jump back, where the inverse EQ
//! overshoots; probed at 48 kHz at most (above it, on the layer calibrated
//! there: the loop is rate independent, and so are the probed values to
//! 0.1 %)). The runtime then holds
//!
//! ```text
//! |p[n]| <= Y = min(1.5 · max |p|, amount · ‖p⁻¹‖₁ · 2 b₀ D),
//! |x_c[n] + p[n]| <= Q = max(1, max |x_c + 1.1 · p|)
//! ```
//!
//! for every input by clamping `p` to `[max(−Q − x_c, −Y), min(Q − x_c, Y)]`
//! (an interval holding 0, since `Q >= 1 >= |x_c|`), so the bound holds by
//! construction: `|x_c + p| <= min(Q, 1 + Y) = B`, and scaling by
//! `s = min(1, 1 / B)` (with a 1 ppm margin) keeps full-scale inputs within
//! `[-1, 1]`. The second term of `Y` is certified on its own: the blocker
//! `HPF(d) = b₀ (d − e)` removes an estimate `e` that is a convex mix of
//! past residuals (`e[n] = (1 + a₁) d[n−1] − a₁ e[n−1]`, `−a₁ ∈ (0, 1)`), so
//! `|HPF(d)| <= 2 b₀ D`. `Q`'s margin is small because the probe searches
//! for the worst case: random ramps, jumps and holds reach 1/1.5–1/1.7 of
//! its excess over full scale. Real signals never touch the clamps (checked
//! on random ramps, jumps and holds, the readout tones and music-like noise,
//! at 44.1, 96 and 384 kHz). In a harmonics stage the two inequalities are
//! the splits `(0, Y)` and `(1, Q)` of the path (`HysteresisCore::split`).
//! The residual's own clamp `|d| <= D` (1.5× the largest residual
//! `residual_probe` finds on the first magnetization curve, the major loop,
//! and jumps and reversal ramps from states on it, at most the analytic
//! bound from `|m| <= m*`, `m*` the fixed point of
//! `m* = L(g ‖p‖₁ + |h_b| + α̃ m*)`) keeps the blocker's state bounded.
//! Inter-sample overs pass at unity slope times `s`, matching
//! [`crate::harmonics::Harmonics`].

use crate::harmonics_layer::Split;
use crate::harmonics_tilt::{TiltFilter, TiltState};
use crate::hysteresis_machine::{
    ALIGN_MAX, DOWN_MAX, GapState, Oversampler, Playback, RecordEq, ShortWave, ShortWaveState,
    UP_MAX, biased_width, biquad_tick, dot, ring_push, ring_window,
};
use crate::{Complex64, db_to_lin, lin_to_db};
pub use audivane_protocol::{
    HYSTERESIS_MAX_ASYMMETRY, HYSTERESIS_MAX_CALIBRATION_HZ, HYSTERESIS_MAX_EQ_DB,
    HYSTERESIS_MAX_EQ_HZ, HYSTERESIS_MAX_H3_DB, HYSTERESIS_MIN_CALIBRATION_HZ,
    HYSTERESIS_MIN_CLEAN_RATE_HZ, HYSTERESIS_MIN_EQ_HZ, HYSTERESIS_MIN_H3_DB,
};
use audivane_protocol::{HysteresisLayer, OrderTilt, TapeMachine, TiltShelf};
use std::f64::consts::PI;
use std::fmt;

/// Dimensionless mean-field inter-domain coupling `α̃ = α M_s / a`, matching
/// typical ferric oxide tape (~`5e-3`). Keeps `1 − α̃ χ_q > 0.97` unconditionally
/// across the full parameter range.
const ALPHA_TILDE: f64 = 5.0e-3;

/// First-order DC blocker corner frequency in Hz on the distortion residual.
const DC_BLOCK_HZ: f64 = 5.0;

/// Minimum dimensionless pinning field `k̃` (`saturation = 0.0`).
const K_TILDE_MIN: f64 = 0.5;
/// Ratio `k̃_max / k̃_min` across `saturation ∈ [0, 1]` (`0.5 ..= 8.0`).
const K_TILDE_SPAN: f64 = 16.0;
/// Reversibility span: `c = 1.0 - C_SPAN * width` (`width = 0 -> c = 1.0`,
/// `width = 1 -> c = 0.5`).
const C_SPAN: f64 = 0.5;

/// Maximum RK4 step in dimensionless field `h` relative to the Langevin knee
/// scale (`1.0`). Combined with `0.5 * k̃` to stay well inside RK4's stability
/// region (`|λ| <= 2.785`) and accurately resolve the Langevin curvature.
const MAX_LANGEVIN_STEP_DH: f64 = 0.75;

/// State flush threshold (`2^-100`, about -602 dBFS, matching `dc_block.rs`
/// and `flux.rs`), preventing IEEE-754 subnormals during silence.
const FLUSH_BELOW: f64 = 7.888_609_052_210_118e-31;

/// Switch from Padé `[5/5]` rational evaluation of `L(q)` and `L'(q)` to the
/// exact `exp(-2|q|)` branch above this `|q|`. Across `|q| <= 3.0`, Padé `[5/5]`
/// matches `L(q)` to `< 5e-15` and `L'(q)` to `< 4e-14` while avoiding `exp()`
/// on all typical audio signals.
const LANGEVIN_PADE_THRESHOLD: f64 = 3.0;
/// Above this `|q|`, `exp(-2|q|) < 4.3e-18`, so `coth(q) = sgn(q)` and
/// `csch²(q) = 0` to `f64` precision (and avoids subnormal `exp` outputs).
const LANGEVIN_ASYMPTOTIC_THRESHOLD: f64 = 20.0;

/// Exact `[5/5]` Padé approximant numerator coefficients of `L(q) / q` in
/// `x = q²`: `L(q) / q ≈ P(x) / Q(x)` with `P(x) = sum_{k=0..=5} a_k x^k`.
const L_PADE_A: [f64; 6] = [
    1.0 / 3.0,
    2.608_695_652_173_913e-2,
    5.521_048_999_309_869e-4,
    4.035_854_531_659_261e-6,
    9.249_475_626_415_419e-9,
    3.162_213_889_372_792_6e-12,
];

/// Exact `[5/5]` Padé approximant denominator coefficients of `L(q) / q` in
/// `x = q²`: `Q(x) = 1 + sum_{k=1..=5} b_k x^k`.
const L_PADE_B: [f64; 6] = [
    1.0,
    1.449_275_362_318_840_6e-1,
    4.968_944_099_378_882e-3,
    5.811_630_525_589_335_4e-5,
    2.374_032_077_446_624e-7,
    2.466_526_833_710_778e-10,
];

/// Minimum periodic samples per evaluation in build-time calibration.
const CAL_MIN_POINTS: usize = 256;
/// Highest calibration probe frequency, as a fraction of the output rate
/// (its H3 stays below Nyquist): a higher `calibration_hz` is calibrated
/// here.
const CAL_MAX_PROBE: f64 = 0.16;

/// The residual bound is the probed largest residual times this, when
/// that is below the analytic bound ([`residual_probe`]); the output and DC
/// estimate bounds add this fraction of it (`(PROBE_MARGIN − 1) ×` the
/// probed residual) to what the probe reached.
const PROBE_MARGIN: f64 = 1.5;
/// States on the probe's last major-loop turn that it jumps from.
const PROBE_STATES: usize = 16;
/// The path's output clamp `Q` holds `|x_c + p| <= Q` with `p` this much
/// above what [`path_probe`] reaches: smaller than [`PROBE_MARGIN`], since
/// the probe includes a search for the path's worst case (which reaches
/// 1.5–1.7× the excess over full scale random ramps, jumps and holds do).
const WORST_CASE_MARGIN: f64 = 1.1;
/// The field offset's unit: `asymmetry = 1` offsets the core's field by
/// the Langevin knee (`h = 1`, where `L` has bent to 0.31 of saturation),
/// whatever the drive.
const ASYMMETRY_FIELD: f64 = 1.0;
/// Most RK4 substeps one sample takes; a jump needing more takes this many
/// longer ones, at most [`STEP_STRETCH`] times the stable step (configs that
/// would need longer ones are refused).
const MAX_SUBSTEPS: usize = 128;
const STEP_STRETCH: f64 = 4.0;
/// A layer whose fundamental at the calibration frequency rises more than
/// this above its small-signal gain at any of these levels expands (a field
/// offset deep in saturation): refused.
const MAX_EXPANSION_DB: f64 = 1.0;
const EXPANSION_LEVELS_DB: [f64; 6] = [-40.0, -30.0, -20.0, -12.0, -6.0, 0.0];
/// Highest rate the layer's path is probed at ([`path_probe`]); above it
/// the probe runs on the layer calibrated there (the loop is rate
/// independent; this keeps the build short and the clamps the same at
/// every higher rate).
const PATH_PROBE_MAX_RATE: f64 = 96_000.0;

/// Why a tape layer's core could not be built.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HysteresisError {
    InvalidSampleRate,
    InvalidParameter(String),
    Uncalibratable(String),
}

impl fmt::Display for HysteresisError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidSampleRate => {
                write!(f, "hysteresis requires a positive finite sample rate")
            }
            Self::InvalidParameter(msg) => write!(f, "hysteresis: {msg}"),
            Self::Uncalibratable(msg) => write!(f, "hysteresis calibration failed: {msg}"),
        }
    }
}

impl std::error::Error for HysteresisError {}

/// Configuration of a tape layer's Jiles-Atherton core.
#[derive(Clone, Debug, PartialEq)]
pub struct HysteresisConfig {
    /// Whether the stage processes audio.
    pub enabled: bool,
    /// Saturation character in `0.0..=1.0`. Lower values emphasize Rayleigh
    /// pinning hysteresis across all levels; higher values raise the pinning
    /// scale so calibration drives the core deeper into the soft Langevin
    /// saturation knee near 0 dBFS.
    pub saturation: f64,
    /// Hysteresis loop width in `0.0..=1.0`. `0.0` is pure anhysteretic
    /// Langevin saturation (zero loop area); `1.0` gives a wide magnetic loop
    /// (`c = 0.5`).
    pub width: f64,
    /// Distortion-only wet amount in `0.0..=1.0`. `0.0` is clean bypass; `1.0`
    /// applies the full calibrated distortion.
    pub amount: f64,
    /// Target 3rd harmonic level in dBc for a 0 dBFS sine at `calibration_hz`
    /// (at `amount = 1.0`).
    pub target_h3_db: f64,
    /// Reference sine frequency in Hz for `target_h3_db`.
    pub calibration_hz: f64,
    /// Field offset in the Langevin knee's units (`h = 1`), whatever the
    /// drive (`-1.0..=1.0`, [`HYSTERESIS_MAX_ASYMMETRY`]; 0: symmetric).
    /// Adds even orders; the drive is calibrated without it.
    pub asymmetry: f64,
    /// Bass EQ pair `(corner Hz, boost dB)` around the core (`None`: off).
    pub bass_eq: Option<(f64, f64)>,
    /// The tape machine (`None`: an ideal one; [`crate::hysteresis_machine`]).
    pub machine: Option<TapeMachine>,
}

impl Default for HysteresisConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            saturation: 0.5,
            width: 0.5,
            amount: 1.0,
            target_h3_db: -40.0,
            calibration_hz: 1_000.0,
            asymmetry: 0.0,
            bass_eq: None,
            machine: None,
        }
    }
}

impl HysteresisConfig {
    pub fn is_active(&self) -> bool {
        self.enabled && self.amount > 0.0
    }
}

impl From<&HysteresisLayer> for HysteresisConfig {
    fn from(l: &HysteresisLayer) -> Self {
        Self {
            enabled: l.enabled,
            saturation: l.saturation,
            width: l.width,
            amount: l.amount,
            target_h3_db: l.target_h3_db,
            calibration_hz: l.calibration_hz,
            asymmetry: l.asymmetry(),
            bass_eq: l.active_bass_eq().map(|e| (e.hz, e.db)),
            machine: l.active_machine(),
        }
    }
}

/// Cold path for `|q| > LANGEVIN_PADE_THRESHOLD`, kept out-of-line so the hot
/// Padé path has no `exp()` call clobbering SIMD registers.
#[cold]
#[inline(never)]
fn langevin_and_deriv_large(q: f64, aq: f64) -> (f64, f64) {
    if aq >= LANGEVIN_ASYMPTOTIC_THRESHOLD {
        let inv_q = 1.0 / q;
        let l = 1.0_f64.copysign(q) - inv_q;
        let lp = inv_q * inv_q;
        (l, lp)
    } else {
        let e = (-2.0 * aq).exp();
        let inv_1me = 1.0 / (1.0 - e);
        let coth_aq = (1.0 + e) * inv_1me;
        let inv_q = 1.0 / q;
        let l = coth_aq.copysign(q) - inv_q;
        let lp = inv_q * inv_q - 4.0 * e * (inv_1me * inv_1me);
        (l, lp)
    }
}

/// Pure rational Padé `[5/5]` evaluation of `(L(q), L'(q))` for `|q| <= 3.0`.
#[inline(always)]
fn langevin_and_deriv_pade(q: f64) -> (f64, f64) {
    let x = q * q;
    let x2 = x * x;
    let x4 = x2 * x2;

    let p01 = L_PADE_A[1] * x + L_PADE_A[0];
    let p23 = L_PADE_A[3] * x + L_PADE_A[2];
    let p45 = L_PADE_A[5] * x + L_PADE_A[4];
    let p = p45 * x4 + (p23 * x2 + p01);

    let d01 = L_PADE_B[1] * x + L_PADE_B[0];
    let d23 = L_PADE_B[3] * x + L_PADE_B[2];
    let d45 = L_PADE_B[5] * x + L_PADE_B[4];
    let d = d45 * x4 + (d23 * x2 + d01);

    let pp01 = (2.0 * L_PADE_A[2]) * x + L_PADE_A[1];
    let pp23 = (4.0 * L_PADE_A[4]) * x + 3.0 * L_PADE_A[3];
    let pp = (5.0 * L_PADE_A[5]) * x4 + (pp23 * x2 + pp01);

    let dp01 = (2.0 * L_PADE_B[2]) * x + L_PADE_B[1];
    let dp23 = (4.0 * L_PADE_B[4]) * x + 3.0 * L_PADE_B[3];
    let dp = (5.0 * L_PADE_B[5]) * x4 + (dp23 * x2 + dp01);

    let inv_d = 1.0 / d;
    let f = p * inv_d;
    let l = q * f;
    let lp = f + (2.0 * x * inv_d) * (pp - f * dp);
    (l, lp)
}

/// Pure rational Padé `[5/5]` evaluation for two independent channels in
/// lockstep, compiling to packed 2-lane SSE2/NEON `f64x2` instructions while
/// staying bit-for-bit identical to [`langevin_and_deriv_pade`].
#[inline(always)]
fn langevin_and_deriv_pade_pair(q: [f64; 2]) -> ([f64; 2], [f64; 2]) {
    let x = [q[0] * q[0], q[1] * q[1]];
    let x2 = [x[0] * x[0], x[1] * x[1]];
    let x4 = [x2[0] * x2[0], x2[1] * x2[1]];

    let p01 = [
        L_PADE_A[1] * x[0] + L_PADE_A[0],
        L_PADE_A[1] * x[1] + L_PADE_A[0],
    ];
    let p23 = [
        L_PADE_A[3] * x[0] + L_PADE_A[2],
        L_PADE_A[3] * x[1] + L_PADE_A[2],
    ];
    let p45 = [
        L_PADE_A[5] * x[0] + L_PADE_A[4],
        L_PADE_A[5] * x[1] + L_PADE_A[4],
    ];
    let p = [
        p45[0] * x4[0] + (p23[0] * x2[0] + p01[0]),
        p45[1] * x4[1] + (p23[1] * x2[1] + p01[1]),
    ];

    let d01 = [
        L_PADE_B[1] * x[0] + L_PADE_B[0],
        L_PADE_B[1] * x[1] + L_PADE_B[0],
    ];
    let d23 = [
        L_PADE_B[3] * x[0] + L_PADE_B[2],
        L_PADE_B[3] * x[1] + L_PADE_B[2],
    ];
    let d45 = [
        L_PADE_B[5] * x[0] + L_PADE_B[4],
        L_PADE_B[5] * x[1] + L_PADE_B[4],
    ];
    let d = [
        d45[0] * x4[0] + (d23[0] * x2[0] + d01[0]),
        d45[1] * x4[1] + (d23[1] * x2[1] + d01[1]),
    ];

    let pp01 = [
        (2.0 * L_PADE_A[2]) * x[0] + L_PADE_A[1],
        (2.0 * L_PADE_A[2]) * x[1] + L_PADE_A[1],
    ];
    let pp23 = [
        (4.0 * L_PADE_A[4]) * x[0] + 3.0 * L_PADE_A[3],
        (4.0 * L_PADE_A[4]) * x[1] + 3.0 * L_PADE_A[3],
    ];
    let pp = [
        (5.0 * L_PADE_A[5]) * x4[0] + (pp23[0] * x2[0] + pp01[0]),
        (5.0 * L_PADE_A[5]) * x4[1] + (pp23[1] * x2[1] + pp01[1]),
    ];

    let dp01 = [
        (2.0 * L_PADE_B[2]) * x[0] + L_PADE_B[1],
        (2.0 * L_PADE_B[2]) * x[1] + L_PADE_B[1],
    ];
    let dp23 = [
        (4.0 * L_PADE_B[4]) * x[0] + 3.0 * L_PADE_B[3],
        (4.0 * L_PADE_B[4]) * x[1] + 3.0 * L_PADE_B[3],
    ];
    let dp = [
        (5.0 * L_PADE_B[5]) * x4[0] + (dp23[0] * x2[0] + dp01[0]),
        (5.0 * L_PADE_B[5]) * x4[1] + (dp23[1] * x2[1] + dp01[1]),
    ];

    let inv_d = [1.0 / d[0], 1.0 / d[1]];
    let f = [p[0] * inv_d[0], p[1] * inv_d[1]];
    let l = [q[0] * f[0], q[1] * f[1]];
    let lp = [
        f[0] + (2.0 * x[0] * inv_d[0]) * (pp[0] - f[0] * dp[0]),
        f[1] + (2.0 * x[1] * inv_d[1]) * (pp[1] - f[1] * dp[1]),
    ];
    (l, lp)
}

#[cold]
#[inline(never)]
fn langevin_and_deriv_pair_fallback(q: [f64; 2]) -> ([f64; 2], [f64; 2]) {
    let (l0, lp0) = langevin_and_deriv(q[0]);
    let (l1, lp1) = langevin_and_deriv(q[1]);
    ([l0, l1], [lp0, lp1])
}

#[inline(always)]
fn langevin_and_deriv_pair(q: [f64; 2]) -> ([f64; 2], [f64; 2]) {
    if q[0].abs() <= LANGEVIN_PADE_THRESHOLD && q[1].abs() <= LANGEVIN_PADE_THRESHOLD {
        langevin_and_deriv_pade_pair(q)
    } else {
        langevin_and_deriv_pair_fallback(q)
    }
}

/// Evaluate the Langevin function `L(q) = coth(q) - 1/q` and its derivative
/// `L'(q) = 1/q² - csch²(q)` accurately without overflow, cancellation, or
/// subnormal intermediates for any finite `q`.
#[inline(always)]
fn langevin_and_deriv(q: f64) -> (f64, f64) {
    let aq = q.abs();
    if aq <= LANGEVIN_PADE_THRESHOLD {
        langevin_and_deriv_pade(q)
    } else {
        langevin_and_deriv_large(q, aq)
    }
}

/// Dimensionless Jiles-Atherton parameters shared by the runtime step and
/// build-time calibration solver.
#[derive(Clone, Copy, Debug)]
struct JaParams {
    /// Reversibility ratio `c ∈ [0.5, 1.0]`.
    c: f64,
    /// Reciprocal of dimensionless pinning field `1 / k̃`.
    inv_k: f64,
    /// Maximum single RK4 step in dimensionless field `h`.
    max_step_dh: f64,
    /// Initial normal susceptibility `χ₀ = (c / 3) / (1 − c α̃ / 3)`.
    chi0: f64,
}

impl JaParams {
    fn from_config(config: &HysteresisConfig) -> Self {
        let c = 1.0 - C_SPAN * config.width;
        let k_tilde = K_TILDE_MIN * K_TILDE_SPAN.powf(config.saturation);
        let max_step_dh = (0.5 * k_tilde).min(MAX_LANGEVIN_STEP_DH);
        let chi0 = (c / 3.0) / (1.0 - c * ALPHA_TILDE / 3.0);
        Self {
            c,
            inv_k: 1.0 / k_tilde,
            max_step_dh,
            chi0,
        }
    }

    /// Evaluate `Δh · (dm / dh)` at `(h, m)` for field step `dh` with direction
    /// `delta = sgn(dh) ∈ {-1, +1}`. Branchless on `δ_M` and division-free on
    /// `1 / (1 − α̃ χ_q)` (since `u = α̃ χ_q <= 0.022`, `(1+u)(1+u²)(1+u⁴)` matches
    /// `1/(1-u)` to `< 1e-13` worst-case and `< 1e-16` on normal audio).
    #[inline(always)]
    fn rhs(&self, h: f64, m: f64, dh: f64, delta: f64) -> f64 {
        let q = h + ALPHA_TILDE * m;
        let (l, lp) = langevin_and_deriv(q);
        let irrev = (delta * (l - m)).max(0.0) * self.inv_k;
        let chi_q = self.c * lp + irrev;
        let u = ALPHA_TILDE * chi_q;
        let u2 = u * u;
        let inv_denom = (1.0 + u) * (1.0 + u2) * (1.0 + u2 * u2);
        dh * chi_q * inv_denom
    }

    /// Two-lane lockstep evaluation of [`Self::rhs`], bit-identical per lane.
    #[inline(always)]
    fn rhs_pair(&self, h: [f64; 2], m: [f64; 2], dh: [f64; 2], delta: [f64; 2]) -> [f64; 2] {
        let q = [h[0] + ALPHA_TILDE * m[0], h[1] + ALPHA_TILDE * m[1]];
        let (l, lp) = langevin_and_deriv_pair(q);
        let irrev = [
            (delta[0] * (l[0] - m[0])).max(0.0) * self.inv_k,
            (delta[1] * (l[1] - m[1])).max(0.0) * self.inv_k,
        ];
        let chi_q = [self.c * lp[0] + irrev[0], self.c * lp[1] + irrev[1]];
        let u = [ALPHA_TILDE * chi_q[0], ALPHA_TILDE * chi_q[1]];
        let u2 = [u[0] * u[0], u[1] * u[1]];
        let inv_denom = [
            (1.0 + u[0]) * (1.0 + u2[0]) * (1.0 + u2[0] * u2[0]),
            (1.0 + u[1]) * (1.0 + u2[1]) * (1.0 + u2[1] * u2[1]),
        ];
        [
            dh[0] * chi_q[0] * inv_denom[0],
            dh[1] * chi_q[1] * inv_denom[1],
        ]
    }

    /// One classical RK4 step across `[h0, h0 + dh]` with fixed direction `delta`.
    #[inline(always)]
    fn rk4_substep(&self, h0: f64, m: f64, dh: f64, delta: f64) -> f64 {
        let h_mid = h0 + 0.5 * dh;
        let h_end = h0 + dh;
        let k1 = self.rhs(h0, m, dh, delta);
        let k2 = self.rhs(h_mid, m + 0.5 * k1, dh, delta);
        let k3 = self.rhs(h_mid, m + 0.5 * k2, dh, delta);
        let k4 = self.rhs(h_end, m + k3, dh, delta);
        m + (k1 + 2.0 * (k2 + k3) + k4) * (1.0 / 6.0)
    }

    /// Cold path for discontinuous jumps `|dh| > max_step_dh`:
    /// `ceil(|dh| / max_step_dh)` substeps, at most [`MAX_SUBSTEPS`] (then
    /// each is up to [`STEP_STRETCH`] times the step, still inside RK4's
    /// stability region: the step is at most half the pinning field `k̃`, and
    /// the irreversible term's stiffness is `1/k̃`; longer ones are refused at
    /// build). So a sample costs at most 128× the normal step. Band-limited
    /// audio at high rates never takes it; full-scale noise or glitches near
    /// Nyquist at 44.1 kHz can cost tens of percent of a core while they
    /// last (bounded, never unbounded).
    #[cold]
    #[inline(never)]
    fn step_rk4_subdivided(&self, h0: f64, dh: f64, delta: f64, m: f64) -> f64 {
        let n = ((dh.abs() / self.max_step_dh).ceil() as usize).min(MAX_SUBSTEPS);
        let step_dh = dh / n as f64;
        let mut h = h0;
        let mut cur_m = m;
        for _ in 0..n {
            cur_m = self.rk4_substep(h, cur_m, step_dh, delta);
            h += step_dh;
        }
        cur_m
    }

    /// [`Self::rk4_substep`] and the magnetization's mean over the step
    /// (the cubic Hermite through the ends with the slopes `k1`, `k4`:
    /// `(m0 + m1)/2 + (k1 − k4)/12`).
    #[inline(always)]
    fn rk4_substep_mean(&self, h0: f64, m: f64, dh: f64, delta: f64) -> (f64, f64) {
        let h_mid = h0 + 0.5 * dh;
        let h_end = h0 + dh;
        let k1 = self.rhs(h0, m, dh, delta);
        let k2 = self.rhs(h_mid, m + 0.5 * k1, dh, delta);
        let k3 = self.rhs(h_mid, m + 0.5 * k2, dh, delta);
        let k4 = self.rhs(h_end, m + k3, dh, delta);
        let m1 = m + (k1 + 2.0 * (k2 + k3) + k4) * (1.0 / 6.0);
        (m1, 0.5 * (m + m1) + (k1 - k4) * (1.0 / 12.0))
    }

    #[cold]
    #[inline(never)]
    fn step_rk4_subdivided_mean(&self, h0: f64, dh: f64, delta: f64, m: f64) -> (f64, f64) {
        let n = ((dh.abs() / self.max_step_dh).ceil() as usize).min(MAX_SUBSTEPS);
        let step_dh = dh / n as f64;
        let mut h = h0;
        let mut cur_m = m;
        let mut sum = 0.0;
        for _ in 0..n {
            let (m1, mean) = self.rk4_substep_mean(h, cur_m, step_dh, delta);
            cur_m = m1;
            sum += mean;
            h += step_dh;
        }
        (cur_m, sum / n as f64)
    }

    /// [`Self::step_rk4`] and the magnetization's mean over the step (the
    /// runtime's antialiasing: each core sample is the residual's average
    /// over its interval, a boxcar whose nulls sit where partials would fold
    /// back onto the band).
    #[inline(always)]
    fn step_rk4_mean(&self, h0: f64, h1: f64, m: f64, m_star: f64) -> (f64, f64) {
        let dh = h1 - h0;
        let delta = 1.0_f64.copysign(dh);
        let (m1, mean) = if dh.abs() <= self.max_step_dh {
            self.rk4_substep_mean(h0, m, dh, delta)
        } else {
            self.step_rk4_subdivided_mean(h0, dh, delta, m)
        };
        (m1.clamp(-m_star, m_star), mean.clamp(-m_star, m_star))
    }

    /// [`Self::step_rk4_mean`] on two lanes in lockstep, bit-identical per
    /// lane.
    #[inline(always)]
    fn step_rk4_pair_mean(
        &self,
        h0: [f64; 2],
        h1: [f64; 2],
        m: [f64; 2],
        m_star: f64,
    ) -> [(f64, f64); 2] {
        let dh = [h1[0] - h0[0], h1[1] - h0[1]];
        if dh[0].abs() <= self.max_step_dh && dh[1].abs() <= self.max_step_dh {
            let delta = [1.0_f64.copysign(dh[0]), 1.0_f64.copysign(dh[1])];
            let h_mid = [h0[0] + 0.5 * dh[0], h0[1] + 0.5 * dh[1]];
            let h_end = [h0[0] + dh[0], h0[1] + dh[1]];
            let k1 = self.rhs_pair(h0, m, dh, delta);
            let k2 = self.rhs_pair(h_mid, [m[0] + 0.5 * k1[0], m[1] + 0.5 * k1[1]], dh, delta);
            let k3 = self.rhs_pair(h_mid, [m[0] + 0.5 * k2[0], m[1] + 0.5 * k2[1]], dh, delta);
            let k4 = self.rhs_pair(h_end, [m[0] + k3[0], m[1] + k3[1]], dh, delta);
            std::array::from_fn(|i| {
                let m1 = m[i] + (k1[i] + 2.0 * (k2[i] + k3[i]) + k4[i]) * (1.0 / 6.0);
                let mean = 0.5 * (m[i] + m1) + (k1[i] - k4[i]) * (1.0 / 12.0);
                (m1.clamp(-m_star, m_star), mean.clamp(-m_star, m_star))
            })
        } else {
            [
                self.step_rk4_mean(h0[0], h1[0], m[0], m_star),
                self.step_rk4_mean(h0[1], h1[1], m[1], m_star),
            ]
        }
    }

    /// Advance magnetization `m` from `h0` to `h1` using one RK4 step on the hot
    /// path (`|h1 - h0| <= max_step_dh`) and automatic ramp subdivision on large
    /// discontinuous jumps, clamping to the exact invariant `[-m_star, m_star]`.
    #[inline(always)]
    fn step_rk4(&self, h0: f64, h1: f64, m: f64, m_star: f64) -> f64 {
        let dh = h1 - h0;
        let abs_dh = dh.abs();
        let delta = 1.0_f64.copysign(dh);
        let next_m = if abs_dh <= self.max_step_dh {
            self.rk4_substep(h0, m, dh, delta)
        } else {
            self.step_rk4_subdivided(h0, dh, delta, m)
        };
        next_m.clamp(-m_star, m_star)
    }
}

/// Unique positive fixed point `m* ∈ [0, 1)` of `m* = L(g + α̃ m*)`.
/// Exists and is unique because `α̃ L'(q) <= α̃ / 3 << 1`.
fn saturation_fixed_point(g: f64) -> f64 {
    if g <= 0.0 {
        return 0.0;
    }
    let mut m = langevin_and_deriv(g).0;
    for _ in 0..16 {
        let q = g + ALPHA_TILDE * m;
        let (l, lp) = langevin_and_deriv(q);
        let err = m - l;
        m -= err / (1.0 - ALPHA_TILDE * lp);
        if err.abs() <= 1e-15 * m.abs().max(1e-15) {
            break;
        }
    }
    m.clamp(0.0, 1.0)
}

/// The core's rest point with the field offset `h_bias`: the anhysteretic
/// magnetization there, `m_b = L(h_b + α̃ m_b)` (the state an AC bias field
/// leaves the tape in around the offset), and the small-signal (reversible)
/// susceptibility there, `χ_b = c L'(q_b) / (1 − α̃ c L'(q_b))`. At `m = m_an`
/// the irreversible term is 0, so small signals around the rest point see
/// exactly `χ_b`: the residual `(m − m_b)/(χ_b g) − z` keeps no linear part.
/// Without an offset: `(0, χ₀)`.
fn rest_point(ja: JaParams, h_bias: f64) -> (f64, f64) {
    if h_bias == 0.0 {
        return (0.0, ja.chi0);
    }
    let m = saturation_fixed_point(h_bias.abs()).copysign(h_bias);
    let lp = langevin_and_deriv(h_bias + ALPHA_TILDE * m).1;
    (m, ja.c * lp / (1.0 - ALPHA_TILDE * ja.c * lp))
}

/// The bass EQ pair: a 12 dB/oct low shelf `P` (unity at 1 kHz, the tilt
/// shelf of [`crate::harmonics_tilt`]) in front of the core and its exact
/// inverse after the distortion residual. The residual is taken against the
/// core's own (pre-emphasized) input, so the music's path stays flat; only
/// the distortion sees the EQ.
#[derive(Clone, Copy, Debug)]
struct BassEq {
    /// `P`.
    pre: TiltFilter,
    /// `P⁻¹` (the shelf with its zeros and poles swapped and the inverse
    /// scale).
    post: TiltFilter,
    /// Certified `‖p⁻¹‖₁`.
    post_l1: f64,
}

impl BassEq {
    fn new((hz, db): (f64, f64), rate: f64) -> Option<Self> {
        let shelf = |db: f64| OrderTilt {
            low: TiltShelf::new(hz, db),
            high: TiltShelf::new(crate::harmonics_tilt::UNITY_HZ, 0.0),
        };
        let pre = TiltFilter::new(&shelf(db), 1, rate)?;
        let post = TiltFilter::new(&shelf(-db), 1, rate)?;
        Some(Self {
            pre,
            post,
            post_l1: post.l1_norm(),
        })
    }

    /// `|P(f)|`.
    fn gain(&self, freq: f64, rate: f64) -> f64 {
        self.pre.response(2.0 * PI * freq / rate).norm()
    }
}

/// Everything linear around the core at one rate: the bass EQ pair, the
/// tape machine's record EQ and playback response, and the oversampling
/// ([`crate::hysteresis_machine`]).
#[derive(Clone, Debug)]
struct Emphasis {
    bass: Option<BassEq>,
    rec: Option<RecordEq>,
    /// The short-wavelength saturation after the core.
    sw: Option<ShortWave>,
    play: Option<Playback>,
    os: Oversampler,
    /// Certified bounds of the core's input and of its step from one core
    /// sample to the next, for inputs within full scale
    /// ([`Self::bounds`]).
    z_max: f64,
    jump: f64,
}

impl Emphasis {
    /// `config`'s at `rate`, with the short-wavelength ceiling `f0` (Hz
    /// per ips; from the machine's formulation).
    fn new(config: &HysteresisConfig, rate: f64, f0: Option<f64>) -> Self {
        let m = config.machine.as_ref();
        let mut e = Self {
            bass: config.bass_eq.and_then(|e| BassEq::new(e, rate)),
            rec: m.and_then(|m| RecordEq::new(m, rate)),
            sw: m.zip(f0).and_then(|(m, f)| ShortWave::new(m, f, rate)),
            play: m.and_then(|m| Playback::new(m, rate)),
            os: Oversampler::new(rate, m.map(|m| (m.gap_um, m.speed_ips))),
            z_max: 1.0,
            jump: 2.0,
        };
        (e.z_max, e.jump) = e.bounds();
        e
    }

    /// The exact worst cases of the core's input `z = U(P x)` over inputs
    /// within full scale: `max Σ|c|` over the interpolator's phases, `c` the
    /// coefficients of one core sample on the input (the impulse response
    /// of `P` through that phase), and `max Σ|Δc|` between consecutive core
    /// samples (a phase to the next, and the last to the next input's
    /// first). `P`'s impulse response is run until it has decayed below
    /// 1e-15 of its peak; the rest is covered by a 1e-9 margin.
    fn bounds(&self) -> (f64, f64) {
        let rate = self.os.rate;
        let mut p = Vec::new();
        if self.bass.is_none() && self.rec.is_none() {
            p.push(1.0);
        } else {
            let mut st = ChannelState::default();
            let cap = (2.0 * rate) as usize;
            let mut quiet = 0;
            let mut peak = 0.0_f64;
            while p.len() < cap {
                let v = self.front(&mut st, if p.is_empty() { 1.0 } else { 0.0 });
                peak = peak.max(v.abs());
                p.push(v);
                quiet = if v.abs() < 1e-15 * peak { quiet + 1 } else { 0 };
                if quiet > 64 {
                    break;
                }
            }
        }
        let os = &self.os;
        let (r, k) = (os.factor, os.up_taps);
        // Phase `ph`'s coefficient on the input `t` samples back.
        let coef: Vec<Vec<f64>> = (0..r)
            .map(|ph| {
                let a = &os.up[ph * k..(ph + 1) * k];
                let mut c = vec![0.0; p.len() + k - 1];
                for j in 0..k {
                    let aj = a[k - 1 - j];
                    if aj != 0.0 {
                        for (i, &pi) in p.iter().enumerate() {
                            c[i + j] += aj * pi;
                        }
                    }
                }
                c
            })
            .collect();
        let z_max = coef
            .iter()
            .map(|c| c.iter().map(|v| v.abs()).sum::<f64>())
            .fold(0.0, f64::max);
        let mut jump = 0.0_f64;
        for ph in 0..r {
            let j: f64 = if ph + 1 < r {
                coef[ph + 1]
                    .iter()
                    .zip(&coef[ph])
                    .map(|(a, b)| (a - b).abs())
                    .sum()
            } else {
                // Phase 0 of the next input reads one input later.
                let (next, last) = (&coef[0], &coef[r - 1]);
                (0..=next.len())
                    .map(|u| {
                        let a = next.get(u).copied().unwrap_or(0.0);
                        let b = if u == 0 { 0.0 } else { last[u - 1] };
                        (a - b).abs()
                    })
                    .sum()
            };
            jump = jump.max(j);
        }
        (z_max * (1.0 + 1e-9) + 1e-9, jump * (1.0 + 1e-9) + 1e-9)
    }

    /// The core input at the output rate, as [`HysteresisCore::front`].
    fn front(&self, st: &mut ChannelState, x: f64) -> f64 {
        let mut z = x;
        if let Some(eq) = &self.bass {
            z = eq.pre.tick(&mut st.pre, z);
        }
        if let Some(r) = &self.rec {
            for (f, s) in r.pre.iter().zip(&mut st.rec) {
                z = f.tick(s, z);
            }
        }
        z
    }

    /// `|P(f)|` into the core.
    fn pre_gain(&self, f: f64) -> f64 {
        let rate = self.os.rate;
        self.bass.map_or(1.0, |e| e.gain(f, rate)) * self.rec.map_or(1.0, |r| r.gain(f))
    }

    /// The playback response the whole output leaves through at `f`.
    fn out_gain(&self, f: f64) -> f64 {
        self.play.map_or(1.0, |p| p.response(f).norm()) * self.os.gap_gain(f)
    }
}

/// Complex frequency response of the 1st-order bilinear HPF
/// `H(z) = b0 (1 - z⁻¹) / (1 + a1 z⁻¹)` at `freq_hz`.
fn hpf_response(b0: f64, a1: f64, freq_hz: f64, sample_rate: f64) -> Complex64 {
    let w = 2.0 * PI * freq_hz / sample_rate;
    let (sin_w, cos_w) = w.sin_cos();
    let nr = b0 * (1.0 - cos_w);
    let ni = b0 * sin_w;
    let dr = 1.0 + a1 * cos_w;
    let di = -a1 * sin_w;
    let den = dr * dr + di * di;
    Complex64::new((nr * dr + ni * di) / den, (ni * dr - nr * di) / den)
}

/// Design the 5 Hz 1st-order bilinear HPF `(b0, a1)` at `output_rate`.
fn design_dc_blocker(output_rate: f64) -> (f64, f64) {
    let fc = DC_BLOCK_HZ.min(0.1 * output_rate);
    let k = (PI * fc / output_rate).tan();
    let b0 = 1.0 / (1.0 + k);
    let a1 = (k - 1.0) / (1.0 + k);
    (b0, a1)
}

/// Precomputed coherent cosine table for steady-state periodic H3 evaluation
/// via Poincaré fixed-point iteration.
struct PeriodicProbe {
    ja: JaParams,
    hpf_1: Complex64,
    hpf_3: Complex64,
    /// Field offset `h_b`.
    h_bias: f64,
    /// `|P(f)|` and `|P(3f)|` of the EQ into the core (bass pair and record
    /// EQ; 1 without them): the core sees the tone at `|P(f)|` times its
    /// level, and its harmonic `k` leaves through `P⁻¹(k f)`.
    eq_1: f64,
    eq_3: f64,
    /// The playback response on the whole output at `f` and `3f`.
    out_1: f64,
    out_3: f64,
    /// The short-wavelength saturation before the playback, and `f`.
    sw: Option<ShortWave>,
    freq: f64,
    cos1: Vec<f64>,
    sin1: Vec<f64>,
    cos3: Vec<f64>,
    sin3: Vec<f64>,
}

impl PeriodicProbe {
    fn new(
        ja: JaParams,
        hpf_b0: f64,
        hpf_a1: f64,
        freq_hz: f64,
        sample_rate: f64,
        h_bias: f64,
        eq: &Emphasis,
    ) -> Self {
        Self::with_gains(
            ja,
            hpf_b0,
            hpf_a1,
            freq_hz,
            sample_rate,
            h_bias,
            [eq.pre_gain(freq_hz), eq.pre_gain(3.0 * freq_hz)],
            [eq.out_gain(freq_hz), eq.out_gain(3.0 * freq_hz)],
            eq.sw,
        )
    }

    /// [`Self::new`] with the EQ into the core `pre`, the playback `out`
    /// at `f` and `3f` and the short-wavelength saturation given.
    #[allow(clippy::too_many_arguments)]
    fn with_gains(
        ja: JaParams,
        hpf_b0: f64,
        hpf_a1: f64,
        freq_hz: f64,
        sample_rate: f64,
        h_bias: f64,
        pre: [f64; 2],
        out: [f64; 2],
        sw: Option<ShortWave>,
    ) -> Self {
        let hpf_1 = hpf_response(hpf_b0, hpf_a1, freq_hz, sample_rate);
        let hpf_3 = hpf_response(hpf_b0, hpf_a1, 3.0 * freq_hz, sample_rate);
        let [eq_1, eq_3] = pre;
        let [out_1, out_3] = out;
        let period = sample_rate / freq_hz;
        let (cycles, n) = if period >= CAL_MIN_POINTS as f64 {
            (1usize, CAL_MIN_POINTS)
        } else {
            let cyc = (CAL_MIN_POINTS as f64 / period).ceil().max(1.0) as usize;
            let pts = (cyc as f64 * period).round().max(16.0) as usize;
            (cyc, pts)
        };
        let mut cos1 = Vec::with_capacity(n);
        let mut sin1 = Vec::with_capacity(n);
        let mut cos3 = Vec::with_capacity(n);
        let mut sin3 = Vec::with_capacity(n);
        let w1 = 2.0 * PI * cycles as f64 / n as f64;
        let w3 = 3.0 * w1;
        for i in 0..n {
            let (s1, c1) = (w1 * i as f64).sin_cos();
            let (s3, c3) = (w3 * i as f64).sin_cos();
            cos1.push(c1);
            sin1.push(s1);
            cos3.push(c3);
            sin3.push(s3);
        }
        Self {
            ja,
            hpf_1,
            hpf_3,
            h_bias,
            eq_1,
            eq_3,
            out_1,
            out_3,
            sw,
            freq: freq_hz,
            cos1,
            sin1,
            cos3,
            sin3,
        }
    }

    /// Run one full periodic orbit of the field `h_b + amp_h cos` starting
    /// from `(h = h_b + amp_h * cos1[0], m = m0)` and return the ending
    /// magnetization `Psi(m0)`.
    fn orbit_end(&self, h_b: f64, amp_h: f64, m0: f64, m_star: f64) -> f64 {
        let n = self.cos1.len();
        let mut h_prev = h_b + amp_h * self.cos1[0];
        let mut m = m0;
        for i in 1..=n {
            let h = h_b + amp_h * self.cos1[i % n];
            m = self.ja.step_rk4(h_prev, h, m, m_star);
            h_prev = h;
        }
        m
    }

    /// Find the steady-state periodic initial magnetization `m0 = Psi(m0)`
    /// for the field `h_b + amp_h cos` via Aitken/secant acceleration
    /// (typically 3–5 orbits even at tiny `amp_h`), starting near the rest
    /// point `(m_b, χ_b)`.
    fn steady_m0(&self, h_b: f64, amp_h: f64, m_b: f64, chi_b: f64, m_star: f64) -> f64 {
        let mut m0 = (m_b + chi_b * amp_h).clamp(-m_star, m_star);
        let mut m1 = self.orbit_end(h_b, amp_h, m0, m_star);
        let mut f0 = m1 - m0;
        for _ in 0..12 {
            let tol = 1e-13 * m1.abs().max(1e-12);
            if f0.abs() <= tol {
                return m1;
            }
            let m2 = self.orbit_end(h_b, amp_h, m1, m_star);
            let f1 = m2 - m1;
            let denom = f1 - f0;
            if denom.abs() <= 1e-20 {
                return m2;
            }
            let cand = (m1 - f1 * (m1 - m0) / denom).clamp(-m_star, m_star);
            let m_cand = self.orbit_end(h_b, amp_h, cand, m_star);
            let f_cand = m_cand - cand;
            if f_cand.abs() < f1.abs() {
                m0 = cand;
                m1 = m_cand;
                f0 = f_cand;
            } else {
                m0 = m1;
                m1 = m2;
                f0 = f1;
            }
        }
        m1
    }

    /// Steady-state H3 in dBc for a sine of peak amplitude `level ∈ (0, 1]`,
    /// input field drive `drive > 0`, and wet mix `amount ∈ (0, 1]`.
    fn h3_dbc(&self, drive: f64, level: f64, amount: f64) -> f64 {
        if drive <= 0.0 || level <= 0.0 || amount <= 0.0 {
            return f64::NEG_INFINITY;
        }
        let (y1_mag, y3_mag) = self.tone(drive, level, amount);
        if y1_mag <= 0.0 || y3_mag <= 0.0 {
            return f64::NEG_INFINITY;
        }
        lin_to_db(y3_mag / y1_mag)
    }

    /// The steady output's fundamental relative to the input's (1 for
    /// small signals: the residual has no linear part).
    fn fundamental_gain(&self, drive: f64, level: f64) -> f64 {
        self.tone(drive, level, 1.0).0 / (level * self.out_1)
    }

    /// `(|H1|, |H3|)` of the steady output for the sine `level`.
    fn tone(&self, drive: f64, level: f64, amount: f64) -> (f64, f64) {
        let h_b = self.h_bias;
        let (m_b, chi_b) = rest_point(self.ja, h_b);
        // The tone at the core's input (after `P`).
        let z_amp = level * self.eq_1;
        let amp_h = drive * z_amp;
        let m_star = saturation_fixed_point(h_b.abs() + amp_h);
        let m0 = self.steady_m0(h_b, amp_h, m_b, chi_b, m_star);
        let inv_chi_g = 1.0 / (chi_b * drive);

        let n = self.cos1.len();
        let mut h_prev = h_b + amp_h * self.cos1[0];
        let mut m = m0;
        let mut d1_re = 0.0;
        let mut d1_im = 0.0;
        let mut d3_re = 0.0;
        let mut d3_im = 0.0;
        for i in 0..n {
            let c1 = self.cos1[i];
            let s1 = self.sin1[i];
            let c3 = self.cos3[i];
            let s3 = self.sin3[i];
            if i > 0 {
                let h = h_b + amp_h * c1;
                m = self.ja.step_rk4(h_prev, h, m, m_star);
                h_prev = h;
            }
            let z = z_amp * c1;
            let d = (m - m_b) * inv_chi_g - z;
            d1_re += d * c1;
            d1_im -= d * s1;
            d3_re += d * c3;
            d3_im -= d * s3;
        }
        let norm = 2.0 / n as f64;
        let d1 = Complex64::new(d1_re * norm, d1_im * norm);
        let d3 = Complex64::new(d3_re * norm, d3_im * norm);

        // In the core input's phase: the input tone is `level` there up to
        // `P(f)`'s phase, and `P⁻¹(f)` times that phase is `1/|P(f)|`.
        let mut y1 = Complex64::new(level, 0.0) + self.hpf_1 * (d1 * (amount / self.eq_1));
        let mut y3 = self.hpf_3 * (d3 * (amount / self.eq_3));
        // The short-wavelength saturation, steady at the fundamental's
        // level (on the fundamental and H3 alike).
        if let Some(sw) = &self.sw {
            let u = sw.level_at(self.freq, y1.norm());
            y1 *= sw.steady_at(self.freq, self.freq, u, amount);
            y3 *= sw.steady_at(3.0 * self.freq, self.freq, u, amount);
        }
        (self.out_1 * y1.norm(), self.out_3 * y3.norm())
    }
}

/// Solve dimensionless input field drive `g > 0` so a 0 dBFS sine at
/// `calibration_hz` (at `amount = 1.0`) produces `target_h3_db` dBc of H3 at
/// `output_rate`. A calibration frequency above [`CAL_MAX_PROBE`] of the rate
/// is probed there (the loop is rate independent, so only the DC blocker and
/// the EQ, both flat up there, tell the two apart).
fn solve_drive(
    ja: JaParams,
    hpf_b0: f64,
    hpf_a1: f64,
    config: &HysteresisConfig,
    eq: &Emphasis,
    output_rate: f64,
) -> Result<f64, HysteresisError> {
    let target_h3_db = config.target_h3_db;
    let probe_hz = config.calibration_hz.min(CAL_MAX_PROBE * output_rate);
    // Symmetric: the field offset goes on after (see `Calibrated`).
    let probe = PeriodicProbe::new(ja, hpf_b0, hpf_a1, probe_hz, output_rate, 0.0, eq);
    let target_lin = db_to_lin(target_h3_db);

    // Combine the cubic Langevin estimate (|H3/H1| ≈ g² / 60) and the linear
    // Rayleigh hysteresis estimate (|H3/H1| ≈ (4 / 15π) ((1 - c) / (c k̃)) g).
    let g_lan = (60.0 * target_lin).sqrt();
    let g_ray = if ja.c < 1.0 {
        (15.0 * PI / 4.0) * (ja.c / ((1.0 - ja.c) * ja.inv_k)) * target_lin
    } else {
        f64::INFINITY
    };
    let g0 = g_lan.min(g_ray).clamp(1e-8, 100.0);

    let mut lo = g0 * 0.25;
    let mut h_lo = probe.h3_dbc(lo, 1.0, 1.0);
    for _ in 0..48 {
        if h_lo <= target_h3_db {
            break;
        }
        lo *= 0.25;
        h_lo = probe.h3_dbc(lo, 1.0, 1.0);
    }
    if h_lo > target_h3_db {
        return Err(HysteresisError::Uncalibratable(format!(
            "could not bracket lower bound for {target_h3_db:.2} dBc"
        )));
    }

    let mut hi = g0 * 2.0;
    let mut prev_h = h_lo;
    let mut reached = false;
    for _ in 0..48 {
        let h_hi = probe.h3_dbc(hi, 1.0, 1.0);
        if h_hi >= target_h3_db {
            reached = true;
            break;
        }
        if hi > 1e4 || (h_hi <= prev_h && hi > 10.0) {
            return Err(HysteresisError::Uncalibratable(format!(
                "target {target_h3_db:.2} dBc exceeds maximum achievable H3 (~{:.2} dBc)",
                prev_h.max(h_hi)
            )));
        }
        prev_h = h_hi;
        hi *= 2.0;
    }
    if !reached {
        return Err(HysteresisError::Uncalibratable(format!(
            "target {target_h3_db:.2} dBc could not be bracketed"
        )));
    }

    let (mut l_lo, mut l_hi) = (lo.ln(), hi.ln());
    for _ in 0..52 {
        let l_mid = 0.5 * (l_lo + l_hi);
        let h_mid = probe.h3_dbc(l_mid.exp(), 1.0, 1.0);
        if h_mid < target_h3_db {
            l_lo = l_mid;
        } else {
            l_hi = l_mid;
        }
    }
    let drive = (0.5 * (l_lo + l_hi)).exp();
    let achieved = probe.h3_dbc(drive, 1.0, 1.0);
    if !drive.is_finite() || drive <= 0.0 || (achieved - target_h3_db).abs() > 1e-2 {
        return Err(HysteresisError::Uncalibratable(format!(
            "solver converged to {achieved:.4} dBc for target {target_h3_db:.4} dBc"
        )));
    }
    Ok(drive)
}

/// Certified per-sample bound of the distortion residual
/// `d[n] = m[n] / (χ₀ g) − x_c[n]` over all inputs `|x_c[n]| <= 1`.
fn certified_residual_bound(ja: JaParams, drive: f64, m_star: f64) -> f64 {
    if drive <= 0.0 {
        return 0.0;
    }
    let chi0_g = ja.chi0 * drive;
    let u_max = m_star / chi0_g;
    let l_g = langevin_and_deriv(drive).0;
    let d_an =
        (1.0 - (ja.c * l_g) / chi0_g).max(0.0) + (ja.c * ALPHA_TILDE * m_star) / (3.0 * chi0_g);
    (u_max + 1.0).min(d_an + (1.0 - ja.c) * u_max)
}

/// The core's operating point, shared by the runtime, the residual probe and
/// the bounds: field `h = drive · z + h_bias` for the core input `z`,
/// magnetization stored relative to `m_bias`, residual
/// `(m − m_b) · inv_chi_g − z`.
#[derive(Clone, Copy, Debug)]
struct Operating {
    ja: JaParams,
    drive: f64,
    h_bias: f64,
    m_bias: f64,
    inv_chi_g: f64,
    m_star: f64,
}

impl Operating {
    /// Magnetization (relative to `m_b`) after the field moves from core
    /// input `z0` to `z1`, from relative magnetization `m`.
    fn step(&self, z0: f64, z1: f64, m: f64) -> f64 {
        let h0 = self.drive * z0 + self.h_bias;
        let h1 = self.drive * z1 + self.h_bias;
        self.ja.step_rk4(h0, h1, m + self.m_bias, self.m_star) - self.m_bias
    }

    fn residual(&self, z: f64, m: f64) -> f64 {
        m * self.inv_chi_g - z
    }
}

/// The largest residual `|d|` the core reaches over
/// core inputs within `±z_max` on a set of probing paths: the first
/// magnetization curve from rest to `z_max`, three turns of the major loop
/// (triangle `±z_max`), and from 16 states spread over the last turn,
/// single jumps (one sample, as the runtime takes them) and reversal ramps
/// to `{±z_max, ±z_max/2, 0}`, each followed by a jump and a ramp to
/// `{±z_max, 0}`. Ramps move in steps well inside one RK4 step and are
/// watched all along. Not a proof: the runtime clamps at [`PROBE_MARGIN`]
/// times what this reaches (where that is below the analytic bound), so
/// the bound holds by construction and the probe only decides whether real
/// signals could ever touch the clamp (tested: never).
fn residual_probe(op: &Operating, z_max: f64) -> f64 {
    if op.drive <= 0.0 {
        return 0.0;
    }
    let dz = 0.25 * op.ja.max_step_dh / op.drive;
    let mut p = 0.0_f64;
    let note = |p: &mut f64, z: f64, m: f64| *p = p.max(op.residual(z, m).abs());
    // Ramp `(z, m)` to `to`, watching every step; `keep` collects states.
    let ramp =
        |p: &mut f64, (z, m): (f64, f64), to: f64, mut keep: Option<&mut Vec<(f64, f64)>>| {
            let n = ((to - z).abs() / dz).ceil().max(1.0) as usize;
            let every = (n / (PROBE_STATES / 2)).max(1);
            let (mut z_now, mut m_now) = (z, m);
            for i in 1..=n {
                let next = if i == n {
                    to
                } else {
                    z + (to - z) * (i as f64 / n as f64)
                };
                m_now = op.step(z_now, next, m_now);
                z_now = next;
                note(p, z_now, m_now);
                if let Some(k) = keep.as_deref_mut()
                    && i % every == 0
                {
                    k.push((z_now, m_now));
                }
            }
            (z_now, m_now)
        };
    let jump = |p: &mut f64, (z, m): (f64, f64), to: f64| {
        let m = op.step(z, to, m);
        note(p, to, m);
        (to, m)
    };
    let mut at = ramp(&mut p, (0.0, 0.0), z_max, None);
    let mut states: Vec<(f64, f64)> = Vec::with_capacity(PROBE_STATES + 2);
    for turn in 0..3 {
        let keep = turn == 2;
        at = ramp(&mut p, at, -z_max, keep.then_some(&mut states));
        at = ramp(&mut p, at, z_max, keep.then_some(&mut states));
    }
    let levels = [-z_max, -0.5 * z_max, 0.0, 0.5 * z_max, z_max];
    let ends = [-z_max, 0.0, z_max];
    for &state in &states {
        for &t1 in &levels {
            for first in [jump(&mut p, state, t1), ramp(&mut p, state, t1, None)] {
                // A minor loop's reversal, then out to the ends.
                for &t2 in &levels {
                    let second = ramp(&mut p, first, t2, None);
                    for &t3 in &ends {
                        jump(&mut p, second, t3);
                        ramp(&mut p, second, t3, None);
                    }
                }
            }
        }
    }
    p
}

/// H3 at a tape's maximum output level (MOL): 3 %.
const MOL_H3_DB: f64 = -30.46;
/// Rate the formulation is fitted at (the loop is rate independent; this
/// only places the DC blocker and the filters).
const FIT_RATE: f64 = 192_000.0;
/// The formulation fit's 10 kHz level sweep: from and step, dB re the
/// probe's unit level.
const FIT_SWEEP_DB: (f64, f64) = (-24.0, 0.25);
/// How far above MOL the sweep runs, dB: the SOL is the most a 10 kHz tone
/// plays back below this.
const FIT_ABOVE_MOL_DB: f64 = 8.0;
/// The ceilings the fit searches, Hz per ips.
const FIT_F0: (f64, f64) = (1.0, 1e5);

/// The short-wavelength ceiling `f_0` (Hz per ips; [`ShortWave`]) of `m`'s
/// formulation for the loop `ja` (without the bias's width): datasheets give
/// the 1 kHz MOL (3 % H3) and the 10 kHz SOL (the most a 10 kHz tone plays
/// back, the peak of its level sweep), here at 15 ips IEC (datasheets quote
/// 15 ips NAB, 2.5 dB less gap; [`audivane_protocol::TAPE_FORMULATIONS`]
/// holds them converted), and the core's field at MOL (its level unit:
/// the detector's levels are relative to MOL). Cached by loop and gap.
fn formulation_f0(ja: JaParams, m: &TapeMachine) -> (f64, f64) {
    use std::collections::HashMap;
    use std::sync::Mutex;
    type Fits = HashMap<[u64; 4], (f64, f64)>;
    static CACHE: Mutex<Option<Fits>> = Mutex::new(None);
    let key = [
        ja.inv_k.to_bits(),
        ja.c.to_bits(),
        ja.max_step_dh.to_bits(),
        m.sol_gap_db.to_bits(),
    ];
    if let Some(v) = CACHE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .and_then(|c| c.get(&key))
    {
        return *v;
    }
    let f0 = fit_formulation(ja, m.sol_gap_db);
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let c = cache.get_or_insert_with(HashMap::new);
    if c.len() > 256 {
        c.clear();
    }
    c.insert(key, f0);
    f0
}

/// [`formulation_f0`] uncached. The datasheet's machine (15 ips IEC,
/// aligned, no bump or gap): MOL where the steady 1 kHz tone's H3 reaches
/// 3 % (the short-wavelength loss is under 0.01 dB there), and the 10 kHz
/// level sweep in closed form: the core is rate independent and the
/// treble reaches it at its reproduced level, so its 10 kHz output is the
/// 1 kHz one's, then the loss steady at that level. `f_0` (the sweep's peak
/// falls with it) solved by bisection for the peak `gap` dB under MOL.
fn fit_formulation(ja: JaParams, sol_gap_db: f64) -> (f64, f64) {
    let datasheet = TapeMachine {
        enabled: true,
        speed_ips: 15.0,
        eq: audivane_protocol::TapeEq::Iec,
        sol_gap_db,
        bias_db: 0.0,
        head_bump_db: 0.0,
        head_bump_hz: None,
        gap_um: 0.0,
    };
    let (b0, a1) = design_dc_blocker(FIT_RATE);
    let probe =
        PeriodicProbe::with_gains(ja, b0, a1, 1_000.0, FIT_RATE, 0.0, [1.0; 2], [1.0; 2], None);
    let Some(a_mol) = mol_level(&probe) else {
        return (FIT_F0.1, 1.0);
    };
    let target = probe.tone(1.0, a_mol, 1.0).0 * db_to_lin(-sol_gap_db);
    // The sweep from well below MOL to FIT_ABOVE_MOL_DB over it (the range
    // of a datasheet's sweep): its largest output, which grows with `f0` at
    // every level (parabolic between the grid's points around it).
    let (from, step) = FIT_SWEEP_DB;
    let top_db = lin_to_db(a_mol) + FIT_ABOVE_MOL_DB;
    let core: Vec<f64> = (0..=((top_db - from) / step).ceil() as usize)
        .map(|k| {
            probe
                .tone(1.0, db_to_lin((from + step * k as f64).min(top_db)), 1.0)
                .0
        })
        .collect();
    let peak = |f0: f64| -> f64 {
        let Some(sw) = ShortWave::new(&datasheet, f0, FIT_RATE).map(|s| s.scaled(1.0 / a_mol))
        else {
            return f64::INFINITY;
        };
        let out: Vec<f64> = core
            .iter()
            .map(|&c| lin_to_db(c * sw.steady(10_000.0, c, 1.0).norm()))
            .collect();
        let (k, &top) = out
            .iter()
            .enumerate()
            .max_by(|a, b| a.1.total_cmp(b.1))
            .unwrap_or((0, &f64::NEG_INFINITY));
        if k == 0 || k + 1 >= out.len() {
            return top;
        }
        let (l, r) = (out[k - 1], out[k + 1]);
        let den = l - 2.0 * top + r;
        if den >= 0.0 {
            return top;
        }
        top - 0.125 * (r - l).powi(2) / den
    };
    let target = lin_to_db(target);
    let (mut lo, mut hi) = (FIT_F0.0.ln(), FIT_F0.1.ln());
    if peak(hi.exp()) < target {
        return (FIT_F0.1, a_mol);
    }
    if peak(lo.exp()) > target {
        return (FIT_F0.0, a_mol);
    }
    for _ in 0..50 {
        let mid = 0.5 * (lo + hi);
        if peak(mid.exp()) < target {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    ((0.5 * (lo + hi)).exp(), a_mol)
}

/// The level at which `probe`'s H3 reaches [`MOL_H3_DB`] (field per unit
/// level 1): `None` if it never does.
fn mol_level(probe: &PeriodicProbe) -> Option<f64> {
    let h3 = |a: f64| probe.h3_dbc(1.0, a, 1.0);
    // Bracket MOL from below (H3 rises with level up to there).
    let mut hi = 1e-3_f64;
    while h3(hi) < MOL_H3_DB {
        hi *= 2.0;
        if hi > 1e4 {
            return None;
        }
    }
    let mut lo = hi * 0.5;
    while h3(lo) > MOL_H3_DB {
        lo *= 0.5;
        if lo < 1e-9 {
            return None;
        }
    }
    let (mut lo, mut hi) = (lo.ln(), hi.ln());
    for _ in 0..30 {
        let mid = 0.5 * (lo + hi);
        if h3(mid.exp()) < MOL_H3_DB {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    Some((0.5 * (lo + hi)).exp())
}

/// A layer calibrated and checked at one rate, before the probes.
struct Calibrated {
    /// The loop as it runs (its width moved by the record bias).
    ja: JaParams,
    hpf_b0: f64,
    hpf_a1: f64,
    eq: Emphasis,
    drive: f64,
    h_bias: f64,
    m_bias: f64,
    chi_b: f64,
    /// Bound of the core's input: 1, or the EQ's and interpolator's gain.
    z_max: f64,
    m_star: f64,
}

impl Calibrated {
    /// Validate `config`, solve the drive on the symmetric core (the H3
    /// target holds without the offset, at the standard bias), add the
    /// field offset and the bias's loop width, and refuse what the runtime
    /// could not run well: a full-scale jump needing more than
    /// [`MAX_SUBSTEPS`] stretched steps, or a layer that expands.
    fn new(config: &HysteresisConfig, rate: f64) -> Result<Self, HysteresisError> {
        Self::new_scaled(config, rate, 1.0).map(|(c, _)| c)
    }

    /// [`Self::new`] with the solved drive times `scale` (at most what the
    /// loop runs stably: the scale used is returned). The expansion check
    /// runs at the solved drive. A scaled layer is the harmonics stage's
    /// drive follow at the top of its range ([`crate::harmonics::follow`]).
    fn new_scaled(
        config: &HysteresisConfig,
        rate: f64,
        scale: f64,
    ) -> Result<(Self, f64), HysteresisError> {
        if !rate.is_finite() || rate <= 0.0 {
            return Err(HysteresisError::InvalidSampleRate);
        }
        validate_config(config)?;
        let ja_cal = JaParams::from_config(config);
        let (hpf_b0, hpf_a1) = design_dc_blocker(rate);
        // The formulation's treble saturation: its 10 kHz SOL the
        // datasheet's gap below its 1 kHz MOL ([`formulation_f0`]).
        let fit = config.machine.map(|m| formulation_f0(ja_cal, &m));
        let mut eq = Emphasis::new(config, rate, fit.map(|f| f.0));
        // Its detector in units of MOL (the drive over the field there):
        // solved without it, then again with it (it moves 1 kHz a little
        // at low speeds).
        let sw = eq.sw.take();
        let mut solved = solve_drive(ja_cal, hpf_b0, hpf_a1, config, &eq, rate)?;
        if let (Some(sw), Some((_, a_mol))) = (sw, fit) {
            eq.sw = Some(sw.scaled(solved / a_mol));
            solved = solve_drive(ja_cal, hpf_b0, hpf_a1, config, &eq, rate)?;
            eq.sw = Some(sw.scaled(solved / a_mol));
        }
        let ja = match config.machine {
            Some(m) if m.bias_db != 0.0 => JaParams::from_config(&HysteresisConfig {
                width: biased_width(config.width, m.bias_db),
                ..config.clone()
            }),
            _ => ja_cal,
        };
        let (z_max, jump) = (eq.z_max, eq.jump);
        // The hottest drive a full-scale jump still integrates stably.
        let hottest = STEP_STRETCH * MAX_SUBSTEPS as f64 * ja.max_step_dh / jump;
        let scale = if scale > 1.0 && solved > 0.0 {
            scale.min((hottest / solved).max(1.0))
        } else {
            scale
        };
        let drive = solved * scale;
        let h_bias = config.asymmetry * ASYMMETRY_FIELD;
        let (m_bias, chi_b) = rest_point(ja, h_bias);
        let m_star = saturation_fixed_point(drive * z_max + h_bias.abs());
        let steps = drive * jump / ja.max_step_dh;
        if steps > STEP_STRETCH * MAX_SUBSTEPS as f64 {
            return Err(HysteresisError::InvalidParameter(format!(
                "too hot for the loop: a full-scale jump needs {steps:.0} integration steps (at most {:.0}); lower target_h3_db or the bass EQ boost, or raise saturation",
                STEP_STRETCH * MAX_SUBSTEPS as f64
            )));
        }
        if h_bias != 0.0 {
            // At the standard alignment: an under-biased (wider) loop's gain
            // does grow with level, as real under-biased tape's does.
            let probe_hz = config.calibration_hz.min(CAL_MAX_PROBE * rate);
            let probe = PeriodicProbe::new(ja_cal, hpf_b0, hpf_a1, probe_hz, rate, h_bias, &eq);
            for level_db in EXPANSION_LEVELS_DB {
                let gain = lin_to_db(probe.fundamental_gain(solved, db_to_lin(level_db)));
                if !gain.is_finite() || gain > MAX_EXPANSION_DB {
                    return Err(HysteresisError::InvalidParameter(format!(
                        "asymmetry {} makes the loop expand ({gain:+.1} dB at {level_db} dBFS); lower it or target_h3_db",
                        config.asymmetry
                    )));
                }
            }
        }
        Ok((
            Self {
                ja,
                hpf_b0,
                hpf_a1,
                eq,
                drive,
                h_bias,
                m_bias,
                chi_b,
                z_max,
                m_star,
            },
            scale,
        ))
    }

    fn operating(&self) -> Operating {
        Operating {
            ja: self.ja,
            drive: self.drive,
            h_bias: self.h_bias,
            m_bias: self.m_bias,
            inv_chi_g: 1.0 / (self.chi_b * self.drive),
            m_star: self.m_star,
        }
    }

    /// The core with no clamps yet (for the probes).
    fn core_unprobed(&self, amount: f64) -> HysteresisCore {
        HysteresisCore {
            ja: self.ja,
            drive: self.drive,
            m_star: self.m_star,
            inv_chi0_g: 1.0 / (self.chi_b * self.drive),
            inv_drive: 1.0 / self.drive,
            amount,
            hpf_b0: self.hpf_b0,
            hpf_a1: self.hpf_a1,
            d_max: f64::INFINITY,
            y_max: f64::INFINITY,
            q_max: f64::INFINITY,
            #[cfg(test)]
            d_analytic: f64::INFINITY,
            #[cfg(test)]
            d_probe: 0.0,
            h_bias: self.h_bias,
            m_bias: self.m_bias,
            eq: self.eq.bass,
            rec: self.eq.rec,
            sw: self.eq.sw,
            play: self.eq.play,
            os: self.eq.os.clone(),
            drive_scale: 1.0,
            max_input: STEP_STRETCH * MAX_SUBSTEPS as f64 * self.ja.max_step_dh
                / (self.drive * self.eq.jump),
            series_input: false,
        }
    }
}

/// The largest `|p|` and `|x_d + p|` over inputs within full scale of
/// `core`'s path in its linear limit (no residual: the playback's gap loss,
/// bias and head bump on the music): the L1 norms of its impulse response
/// at the core's own rate, which is what a linear path's worst case is
/// (exact, so without [`WORST_CASE_MARGIN`]). Run for 32 time constants of
/// the slowest playback pole past the latency, then the tail past that
/// bounded by the last sample's size over `1 − r` (`r` that pole's radius).
fn linear_path_l1(core: &HysteresisCore) -> (f64, f64) {
    let mut st = ChannelState::default();
    let tau: f64 = core.play.map_or(0.0, |pb| {
        pb.sections[..pb.n]
            .iter()
            .map(crate::biquad::Coeffs::decay_frames)
            .fold(0.0, f64::max)
    });
    let tau = if tau.is_finite() { tau } else { 0.0 };
    let n = core.latency() + core.os.gap_delay + 2 + (32.0 * tau).ceil() as usize;
    let (mut y, mut q, mut last) = (0.0_f64, 0.0_f64, 0.0_f64);
    for i in 0..n {
        let (p, xd) = core.back(&mut st, 0.0, if i == 0 { 1.0 } else { 0.0 }, 0.0);
        y += p.abs();
        q += (xd + p).abs();
        last = p.abs();
    }
    let tail = if tau > 0.0 {
        last / (1.0 - (-1.0 / tau).exp())
    } else {
        0.0
    };
    ((y + tail) * (1.0 + 1e-9), (q + tail) * (1.0 + 1e-9))
}

/// The largest `|p|` and `|x_c + WORST_CASE_MARGIN · p|` of a layer's whole
/// path (EQ, core, residual clamp, blocker, inverse EQ, amount) on probe
/// signals at `rate`: from rest, full-scale sines from 20 Hz to 20 kHz (and
/// at −6 dBFS in the bass), full-scale squares, held steps between the
/// extremes and random ramps, jumps and holds; and the path's worst case:
/// held at an extreme, a jump part or all of the way to the other, a jump
/// or a ramp over up to 6 ms part or all of the way back, and a jump back
/// (the inverse EQ's overshoot after a saturated swing, and the blocker's
/// estimate left behind by a quick minor loop; a random search over that
/// family, repeated swings included, finds no more). Not a proof: the
/// runtime clamps at these, which makes the bound hold by construction; the
/// probe only decides whether real signals could ever touch the clamps
/// (tested: never).
fn path_probe(core: &HysteresisCore, rate: f64) -> (f64, f64) {
    use crate::harmonics_sim::par_map;
    /// The worst `|p|`, `|x_d + margin p|` and `|x_d + p|` of a run.
    #[derive(Clone, Copy, Default)]
    struct Worst(f64, f64, f64);
    impl Worst {
        fn max(self, o: Self) -> Self {
            Self(self.0.max(o.0), self.1.max(o.1), self.2.max(o.2))
        }
    }
    // Runs `x` from `st`. The path answers the input `latency` samples back.
    let run = |st: &mut ChannelState, x: &mut dyn Iterator<Item = f64>| -> Worst {
        let mut w = Worst::default();
        for xc in x {
            let (p, xd) = core.tick_parts(st, xc);
            w = w.max(Worst(
                p.abs(),
                (xd + WORST_CASE_MARGIN * p).abs(),
                (xd + p).abs(),
            ));
        }
        w
    };
    // Every independent run on its own core (each a few hundred thousand
    // oversampled steps at 44.1 kHz).
    let threads = usize::MAX;
    let rest = ChannelState::default;
    let n = (0.12 * rate) as usize;
    let w = |f: f64| 2.0 * PI * f / rate;
    /// One run from rest.
    #[derive(Clone, Copy)]
    enum Run {
        Sine(f64, f64),
        Square(f64),
        Hold,
        Random,
    }
    let mut runs: Vec<Run> = [
        20.0, 31.5, 40.0, 63.0, 100.0, 160.0, 250.0, 500.0, 1e3, 2e3, 5e3, 1e4, 2e4,
    ]
    .into_iter()
    .filter(|&f| f < 0.45 * rate)
    .map(|f| Run::Sine(f, 1.0))
    .collect();
    runs.extend([20.0, 40.0, 100.0].map(|f| Run::Sine(f, 0.5)));
    runs.extend([20.0, 40.0, 100.0, 1e3].map(Run::Square));
    runs.extend([Run::Hold, Run::Random]);
    let hold = n / 2;
    let mut worst = par_map(&runs, threads, |&r| match r {
        Run::Sine(f, a) => run(
            &mut rest(),
            &mut (0..n).map(|i| a * (w(f) * i as f64).sin()),
        ),
        Run::Square(f) => run(
            &mut rest(),
            &mut (0..n).map(|i| (w(f) * i as f64).sin().signum()),
        ),
        Run::Hold => run(
            &mut rest(),
            &mut std::iter::repeat_n(1.0, hold)
                .chain(std::iter::repeat_n(-1.0, hold))
                .chain(std::iter::repeat_n(1.0, hold))
                .chain(std::iter::repeat_n(0.0, hold)),
        ),
        Run::Random => {
            let mut seed: u64 = 0x7A9E_5EED;
            let mut rnd = move || {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                (seed >> 11) as f64 / (1u64 << 53) as f64
            };
            let mut x = Vec::with_capacity(4 * n);
            let mut at = 0.0_f64;
            while x.len() < 4 * n {
                let to = if rnd() < 0.3 {
                    (rnd() - 0.5).signum()
                } else {
                    2.0 * rnd() - 1.0
                };
                let len = 1 + (rnd() * 0.005 * rate) as usize;
                match (rnd() * 3.0) as u32 {
                    0 => x.extend((1..=len).map(|i| at + (to - at) * i as f64 / len as f64)),
                    1 => x.push(to),
                    _ => x.extend(std::iter::repeat_n(to, len)),
                }
                at = to;
            }
            run(&mut rest(), &mut x.into_iter())
        }
    })
    .into_iter()
    .fold(Worst::default(), Worst::max);

    // The path's worst case: held at an extreme `x0` (the blocker adapted),
    // a jump a fraction `out` of the way to the other, a jump or a ramp of
    // `len` samples a fraction `back` of the way back, and a jump back (the
    // inverse EQ's overshoot after a saturated swing, the blocker's
    // estimate left behind by a quick minor loop). A grid, then a finer one
    // around its worst.
    let ms = |t: f64| (t * 1e-3 * rate).round() as usize;
    for x0 in [-1.0, 1.0] {
        // On the major loop: from the other extreme.
        let mut held = rest();
        worst = worst.max(run(
            &mut held,
            &mut std::iter::repeat_n(-x0, ms(30.0)).chain(std::iter::repeat_n(x0, ms(400.0))),
        ));
        let held = &held;
        let swing = |&(out, back, len): &(f64, f64, usize)| -> Worst {
            let a = x0 - 2.0 * x0 * out;
            let b = a + (x0 - a) * back;
            run(
                &mut held.clone(),
                &mut std::iter::once(a)
                    .chain((1..=len).map(|i| a + (b - a) * i as f64 / len as f64))
                    .chain(std::iter::once(b))
                    .chain(std::iter::repeat_n(x0, ms(1.5).max(1))),
            )
        };
        let mut grid = Vec::new();
        for out in [0.2, 0.4, 0.6, 0.8, 1.0] {
            for back in (1..=10).map(|k| 0.1 * f64::from(k)) {
                for len in [0.0, 1.0, 2.0, 3.0, 4.0, 6.0].map(ms) {
                    grid.push((out, back, len));
                }
            }
        }
        let done = par_map(&grid, threads, swing);
        // The first largest `|x_d + p|`, as a sequential search finds.
        let mut best = (f64::NEG_INFINITY, grid[0]);
        for (&point, &v) in grid.iter().zip(&done) {
            if v.2 > best.0 {
                best = (v.2, point);
            }
            worst = worst.max(v);
        }
        let (_, (out0, back0, len0)) = best;
        let mut fine = Vec::new();
        for d_out in [-0.1, -0.05, 0.0, 0.05, 0.1] {
            for d_back in [-0.05, -0.025, 0.0, 0.025, 0.05] {
                for d_len in [-1.0, -0.5, 0.0, 0.5, 1.0] {
                    let out = (out0 + d_out).clamp(0.05, 1.0);
                    let back = (back0 + d_back).clamp(0.025, 1.0);
                    let len = (len0 as f64 + d_len * 1e-3 * rate).max(0.0) as usize;
                    fine.push((out, back, len));
                }
            }
        }
        worst = par_map(&fine, threads, swing)
            .into_iter()
            .fold(worst, Worst::max);
    }
    (worst.0, worst.1)
}

/// Per-channel processing state, relative to the core's rest point (all
/// zero at rest, so silence stays exactly zero with a field offset too).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ChannelState {
    /// Previous field relative to the offset, `g · z[n-1]` (at the core's
    /// rate).
    h_prev: f64,
    /// Magnetization relative to the rest point, `m[n-1] − m_b`.
    m: f64,
    /// Previous distortion residual `d[n-1]` for the Direct Form I DC blocker.
    dc_x1: f64,
    /// Previous DC blocker output `d_hp[n-1]`.
    dc_y1: f64,
    /// The bass EQ pair's states (unused without one).
    pre: TiltState,
    post: TiltState,
    /// The record EQ's section and its inverse.
    rec: [f64; 1],
    inv: [f64; 1],
    /// The short-wavelength saturation.
    sw: ShortWaveState,
    /// The playback sections.
    play: [[f64; 2]; 4],
    /// The interpolator's input, the decimator's input and the music's
    /// input (double-written rings, [`ring_push`]).
    up: [f64; 2 * UP_MAX],
    up_pos: usize,
    down: [f64; 2 * DOWN_MAX],
    down_pos: usize,
    x: [f64; 2 * ALIGN_MAX],
    x_pos: usize,
    /// The playback gap's input ring and running sum.
    gap: GapState,
    /// The drive follow's makeup gains of the last `align` samples (a
    /// plain ring; `makeup_len` of them written since rest).
    makeup: [f64; ALIGN_MAX],
    makeup_pos: usize,
    makeup_len: usize,
}

impl Default for ChannelState {
    fn default() -> Self {
        Self {
            h_prev: 0.0,
            m: 0.0,
            dc_x1: 0.0,
            dc_y1: 0.0,
            pre: TiltState::default(),
            post: TiltState::default(),
            rec: [0.0; 1],
            inv: [0.0; 1],
            sw: ShortWaveState::default(),
            play: [[0.0; 2]; 4],
            up: [0.0; 2 * UP_MAX],
            up_pos: 0,
            down: [0.0; 2 * DOWN_MAX],
            down_pos: 0,
            x: [0.0; 2 * ALIGN_MAX],
            x_pos: 0,
            gap: GapState::default(),
            makeup: [0.0; ALIGN_MAX],
            makeup_pos: 0,
            makeup_len: 0,
        }
    }
}

/// `v`, or 0 below [`FLUSH_BELOW`].
#[inline(always)]
fn flushed(v: f64) -> f64 {
    if v.abs() < FLUSH_BELOW { 0.0 } else { v }
}

/// A biquad's state, zero once both lie below [`FLUSH_BELOW`] (only a
/// subnormal alone before that). Its two states nearly cancel near a
/// low-frequency pole pair: flushing one alone at a zero crossing breaks
/// that and keeps the section ringing near the threshold for good.
#[inline(always)]
fn flushed_pair(s: [f64; 2]) -> [f64; 2] {
    if s[0].abs() < FLUSH_BELOW && s[1].abs() < FLUSH_BELOW {
        [0.0; 2]
    } else {
        s.map(|v| if v.abs() < f64::MIN_POSITIVE { 0.0 } else { v })
    }
}

/// The distortion path of a tape hysteresis layer as
/// [`crate::harmonics::Harmonics`] runs it, without the direct path or
/// output scale: the core input `z = U(P x_c)` (`P` the bass pair and the
/// record EQ, `U` the interpolator to the core's rate), the residual
/// `clamp((m − m_b)/(χ_b g) − z)` decimated (`D`), its DC blocker, the
/// inverse EQ and `amount`, plus the music, through the short-wavelength
/// saturation `S`, the gap loss `G` and the playback response `H`, less the
/// input `latency` samples back: `p = H G S(x_a + amount · P⁻¹ HPF(D(d))) −
/// x_d`. Without a
/// machine and below 705.6 kHz only the oversampling is added; without
/// either it is the old `amount · P⁻¹ HPF(d)`.
#[derive(Clone, Debug)]
pub(crate) struct HysteresisCore {
    ja: JaParams,
    drive: f64,
    m_star: f64,
    /// `1 / (χ_b g)` and `1 / g`.
    inv_chi0_g: f64,
    inv_drive: f64,
    amount: f64,
    hpf_b0: f64,
    hpf_a1: f64,
    /// The residual's clamp.
    d_max: f64,
    /// The path's clamps and bounds: `|p| <= Y`, `|x_d + p| <= Q`.
    y_max: f64,
    q_max: f64,
    /// The analytic residual bound and the probed largest residual (for
    /// tests).
    #[cfg(test)]
    d_analytic: f64,
    #[cfg(test)]
    d_probe: f64,
    /// The field offset `h_b` (in the Langevin knee's units) and the rest
    /// magnetization `m_b`.
    h_bias: f64,
    m_bias: f64,
    eq: Option<BassEq>,
    rec: Option<RecordEq>,
    sw: Option<ShortWave>,
    play: Option<Playback>,
    os: Oversampler,
    /// The solved drive's scale this core runs at (1 but for the drive
    /// follow's top, [`Self::try_new_scaled`]).
    pub(crate) drive_scale: f64,
    /// External input amplitude the installed drive can integrate within
    /// its existing RK4 step budget, including the record EQ and upsampler.
    max_input: f64,
    series_input: bool,
}

impl HysteresisCore {
    /// No distortion (an inactive layer).
    #[cfg(test)]
    fn off(ja: JaParams, hpf_b0: f64, hpf_a1: f64) -> Self {
        Self {
            ja,
            drive: 0.0,
            m_star: 0.0,
            inv_chi0_g: 0.0,
            inv_drive: 0.0,
            amount: 0.0,
            hpf_b0,
            hpf_a1,
            d_max: 0.0,
            y_max: 0.0,
            q_max: 1.0,
            d_analytic: 0.0,
            d_probe: 0.0,
            h_bias: 0.0,
            m_bias: 0.0,
            eq: None,
            rec: None,
            sw: None,
            play: None,
            os: Oversampler::identity(48_000.0),
            drive_scale: 1.0,
            max_input: 1.0,
            series_input: false,
        }
    }

    /// Calibrate a hysteresis layer at `output_rate` (validated; off the audio
    /// thread). Always validates and solves the drive at `amount = 1`, even
    /// when `config.amount == 0`, so unreachable targets fail at build time.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn try_new(
        config: &HysteresisConfig,
        output_rate: f64,
    ) -> Result<Self, HysteresisError> {
        Self::try_new_scaled(config, output_rate, 1.0).map(|(c, _)| c)
    }

    /// [`Self::try_new`] with the solved drive times `scale`, capped where
    /// the loop stops integrating stably; returns the scale used. Probed at
    /// that drive, so its bound holds for every input within full scale
    /// there (and, through a gain `r <= 1` in front and `1/r` after with
    /// the path held to the same bound, at every drive below it).
    pub(crate) fn try_new_scaled(
        config: &HysteresisConfig,
        output_rate: f64,
        scale: f64,
    ) -> Result<(Self, f64), HysteresisError> {
        let (cal, scale) = Calibrated::new_scaled(config, output_rate, scale)?;
        let mut core = cal.core_unprobed(config.amount);
        let op = cal.operating();
        // The residual: its analytic bound, tightened by the probe.
        let d_an = if cal.h_bias == 0.0 {
            // The field `g z` with `|z| <= Z` is `(g Z)(z / Z)`: the bound
            // at drive `g Z`, times `Z`.
            certified_residual_bound(cal.ja, cal.drive * cal.z_max, cal.m_star) * cal.z_max
        } else {
            // `|m − m_b| <= m* + |m_b|`.
            (cal.m_star + cal.m_bias.abs()) * op.inv_chi_g + cal.z_max
        };
        let d_probe = residual_probe(&op, cal.z_max);
        core.d_max = d_an.min(PROBE_MARGIN * d_probe);
        #[cfg(test)]
        {
            core.d_analytic = d_an;
            core.d_probe = d_probe;
        }
        // The path: probed through the whole layer (EQ, blocker, inverse) at
        // up to PATH_PROBE_MAX_RATE.
        let probe_rate = output_rate.min(PATH_PROBE_MAX_RATE);
        // The machine's playback response carries the music too, and a hot
        // core's saturation takes some of its overshoot away (a full-scale
        // 20 Hz square through the head bump's fall reaches less at the
        // drive follow's top than nearly linear, at low volume): the linear
        // limit's exact bound as well, the L1 norms of its impulse response
        // at the output rate (on its own thread while the probe runs).
        let linear = || -> Result<(f64, f64), HysteresisError> {
            if cal.eq.play.is_none() && !cal.eq.os.has_gap() {
                return Ok((0.0, 0.0));
            }
            Ok(linear_path_l1(&core))
        };
        let probe = || -> Result<(f64, f64), HysteresisError> {
            if probe_rate == output_rate {
                return Ok(path_probe(&core, probe_rate));
            }
            let mut at = Calibrated::new_scaled(config, probe_rate, scale)?
                .0
                .core_unprobed(config.amount);
            at.d_max = core.d_max;
            Ok(path_probe(&at, probe_rate))
        };
        let (probed, lin) = std::thread::scope(|s| {
            let lin = s.spawn(linear);
            let probed = probe();
            (
                probed,
                lin.join()
                    .unwrap_or_else(|panic| std::panic::resume_unwind(panic)),
            )
        });
        let ((p_max, xp_max), (y_lin, q_lin)) = (probed?, lin?);
        // Or, where tighter, the path's certified bound from the residual's
        // clamp: the blocker's estimate is a convex mix of past residuals,
        // so `|HPF(D(d))| <= 2 b0 ‖D‖₁ D`, and the inverse EQ adds its
        // `‖p⁻¹‖₁` (without a playback response or gap loss: they carry
        // the music too, so the probe alone bounds them).
        let y_an = if cal.eq.play.is_none() && !cal.eq.os.has_gap() {
            let post =
                cal.eq.bass.map_or(1.0, |e| e.post_l1) * cal.eq.rec.map_or(1.0, |r| r.post_l1);
            config.amount * post * cal.eq.os.down_l1 * 2.0 * cal.hpf_b0 * core.d_max
        } else {
            f64::INFINITY
        };
        core.y_max = (PROBE_MARGIN * p_max).max(y_lin).min(y_an);
        core.q_max = xp_max.max(q_lin).max(1.0);
        core.drive_scale = scale;
        Ok((core, scale))
    }

    /// Validate `config` and calibrate it at `output_rate` without the
    /// probes (what the daemon checks at every engine rate).
    pub(crate) fn check(
        config: &HysteresisConfig,
        output_rate: f64,
    ) -> Result<(), HysteresisError> {
        Calibrated::new(config, output_rate).map(drop)
    }

    /// The layer's contribution to the stage bound. The runtime holds the
    /// path within `|p| <= Y` and `|x_c + p| <= Q` (both probed through the
    /// whole layer with margin, and enforced for every input), so
    ///
    /// ```text
    /// θ = 0:  p = 0 · x + p,          |p| <= Y
    /// θ = 1:  p = −x + (x + p),       |x + p| <= Q
    /// ```
    ///
    /// both hold at every sample, and so does the segment between them: a
    /// [`Split::Between`] `{0, Y, 1, Q}`. Alone in the stage the bound is
    /// `min(Q, 1 + Y) = Q`.
    pub(crate) fn split(&self) -> Split {
        if self.drive <= 0.0 || self.amount <= 0.0 {
            return Split::Fixed {
                linear: 0.0,
                delayed: 0.0,
                residual: 0.0,
            };
        }
        Split::Between {
            g0: 0.0,
            r0: self.y_max,
            g1: 1.0,
            r1: self.q_max,
        }
    }

    /// Samples from its input to the path's answer ([`Self::tick`]): the
    /// oversampling's and the gap loss's linear-phase filters.
    pub(crate) fn latency(&self) -> usize {
        self.os.latency
    }

    /// Keep the existing guards and accept the series input only where
    /// every field step still fits the calibrated integration budget.
    pub(crate) fn enable_series_input(&mut self, edge: f64) -> Option<f64> {
        self.series_input = self.max_input >= (1.0 + edge) * (1.0 + 1e-9);
        self.series_growth()
    }

    pub(crate) fn series_growth(&self) -> Option<f64> {
        self.series_input.then_some(0.0)
    }

    /// Mean RK4 substeps per core sample over the harmonics readout's
    /// tones simulated at `rate` (1: one step per sample; big jumps take
    /// `ceil(|Δh| / max_step_dh)`), as the readout cost in tape layers: the
    /// oversampling's steps and its filters (counted as steps of about the
    /// same cost) over those of a layer that never substeps, so a tape layer
    /// at any rate counts about 1 and the plan stays the one it had before
    /// the oversampling (it costs 4 to 16 times as much: the readout takes
    /// that much longer, rather than losing points). A sine `A cos(wn)` (at
    /// the core: `|P(f)| A`) jumps `|Δh| = 2 g |P(f)| A sin(w/2) |sin φ|`
    /// per core sample at an even spread of phases `φ`.
    pub(crate) fn readout_substeps(&self, rate: f64) -> f64 {
        use crate::harmonics::{READOUT_FREQS_HZ, READOUT_LEVELS_DBFS, READOUT_SWEEP_FREQS_HZ};
        if self.drive <= 0.0 || rate.is_nan() || rate <= 0.0 {
            return 1.0;
        }
        const PHASES: usize = 256;
        // One RK4 step is about 100 multiply-adds.
        let r = self.os.factor as f64;
        let filters = (self.os.up.len() + self.os.down.len()) as f64 / 100.0;
        let core_rate = rate * r;
        let tone = |freq: f64, level_db: f64| -> f64 {
            let eq = self.eq.map_or(1.0, |e| e.gain(freq, rate))
                * self.rec.map_or(1.0, |e| e.gain(freq));
            let jump = 2.0
                * self.drive
                * eq
                * crate::db_to_lin(level_db)
                * (std::f64::consts::PI * freq / core_rate).sin().abs();
            (0..PHASES)
                .map(|i| {
                    let phi = std::f64::consts::PI * (i as f64 + 0.5) / PHASES as f64;
                    (jump * phi.sin() / self.ja.max_step_dh).ceil().max(1.0)
                })
                .sum::<f64>()
                / PHASES as f64
        };
        let mut sum = 0.0;
        let mut tones = 0usize;
        for &level in &READOUT_LEVELS_DBFS {
            for &freq in READOUT_SWEEP_FREQS_HZ.iter().chain(&READOUT_FREQS_HZ) {
                sum += tone(freq, level);
                tones += 1;
            }
        }
        for &freq in &READOUT_FREQS_HZ {
            for step in -20..=0 {
                sum += tone(freq, 2.0 * f64::from(step));
                tones += 1;
            }
        }
        let filters = if self.os.is_identity() { 0.0 } else { filters };
        (r * sum / tones as f64 + filters) / (r + filters)
    }

    /// The residual clamped to `|d| <= D`.
    #[inline(always)]
    fn clamp_residual(&self, d: f64) -> f64 {
        // `max`/`min`, not `clamp`: never a panic on the audio thread.
        d.max(-self.d_max).min(self.d_max)
    }

    /// The layer's path `p` at clamped input `xc` held to `|p| <= Y` and
    /// `|xc + p| <= Q` (`Q >= 1 >= |xc|`, so the range holds 0).
    #[inline(always)]
    fn clamp_path(&self, p: f64, xc: f64) -> f64 {
        p.max((-self.q_max - xc).max(-self.y_max))
            .min((self.q_max - xc).min(self.y_max))
    }

    /// The 5 Hz Direct Form I DC blocker on the residual `d` (previous input
    /// `x1`, output `y1`).
    #[inline(always)]
    fn dc_block(&self, d: f64, x1: f64, y1: f64) -> f64 {
        self.hpf_b0 * (d - x1) - self.hpf_a1 * y1
    }

    /// The core input `P x_c` at the output rate (bass pair, record EQ).
    #[inline(always)]
    fn front(&self, st: &mut ChannelState, xc: f64) -> f64 {
        let mut z = xc;
        if let Some(eq) = &self.eq {
            z = eq.pre.tick(&mut st.pre, z);
            st.pre.flush();
        }
        if let Some(r) = &self.rec {
            for (f, s) in r.pre.iter().zip(&mut st.rec) {
                z = f.tick(s, z);
            }
            st.rec = st.rec.map(flushed);
        }
        z
    }

    /// The clamped residual after the core moves to input `z` (at the
    /// core's rate).
    #[inline(always)]
    fn core_step(&self, st: &mut ChannelState, z: f64) -> f64 {
        let h = self.drive * z;
        let (m, mean) = self.ja.step_rk4_mean(
            st.h_prev + self.h_bias,
            h + self.h_bias,
            st.m + self.m_bias,
            self.m_star,
        );
        self.finish_step(st, h, m - self.m_bias, mean - self.m_bias)
    }

    /// Store the core's new state; the clamped residual of the step's mean
    /// against the input's mean (a linear ramp: the ends' mean), so it
    /// keeps no linear part. It answers half a core sample late; the
    /// decimator's half-sample delay is one short to make up for it.
    #[inline(always)]
    fn finish_step(&self, st: &mut ChannelState, h: f64, m: f64, mean: f64) -> f64 {
        let z_mean = 0.5 * (st.h_prev + h) * self.inv_drive;
        st.h_prev = flushed(h);
        st.m = flushed(m);
        // Distortion-only residual against the core's own input, clamped to
        // its bound.
        self.clamp_residual(mean * self.inv_chi0_g - z_mean)
    }

    /// The decimated residual: the core over this output sample's core
    /// samples (one, without oversampling), the decimator's answer.
    #[inline(always)]
    fn residual(&self, st: &mut ChannelState, z: f64) -> f64 {
        let os = &self.os;
        if os.factor == 1 {
            let d = self.core_step(st, z);
            if os.is_identity() {
                return d;
            }
            let n = os.down.len();
            ring_push(&mut st.down, &mut st.down_pos, n, d);
            return dot(&os.down, ring_window(&st.down, st.down_pos, n));
        }
        let k = os.up_taps;
        let n = os.down.len();
        ring_push(&mut st.up, &mut st.up_pos, k, z);
        let mut out = 0.0;
        for ph in 0..os.factor {
            let zs = dot(
                &os.up[ph * k..(ph + 1) * k],
                ring_window(&st.up, st.up_pos, k),
            );
            let d = self.core_step(st, zs);
            ring_push(&mut st.down, &mut st.down_pos, n, d);
            if ph == 0 {
                // Centred on this output sample, `latency` back.
                out = dot(&os.down, ring_window(&st.down, st.down_pos, n));
            }
        }
        out
    }

    /// [`Self::residual`] for two channels, their cores in lockstep.
    #[inline(always)]
    fn residual_pair(&self, st: [&mut ChannelState; 2], z: [f64; 2]) -> [f64; 2] {
        let [s0, s1] = st;
        let os = &self.os;
        let step = |s0: &mut ChannelState, s1: &mut ChannelState, z0: f64, z1: f64| {
            let h = [self.drive * z0, self.drive * z1];
            let [(m0, a0), (m1, a1)] = self.ja.step_rk4_pair_mean(
                [s0.h_prev + self.h_bias, s1.h_prev + self.h_bias],
                [h[0] + self.h_bias, h[1] + self.h_bias],
                [s0.m + self.m_bias, s1.m + self.m_bias],
                self.m_star,
            );
            [
                self.finish_step(s0, h[0], m0 - self.m_bias, a0 - self.m_bias),
                self.finish_step(s1, h[1], m1 - self.m_bias, a1 - self.m_bias),
            ]
        };
        if os.factor == 1 {
            let d = step(s0, s1, z[0], z[1]);
            if os.is_identity() {
                return d;
            }
            let n = os.down.len();
            let mut out = [0.0; 2];
            for (s, (d, o)) in [s0, s1].into_iter().zip(d.into_iter().zip(&mut out)) {
                ring_push(&mut s.down, &mut s.down_pos, n, d);
                *o = dot(&os.down, ring_window(&s.down, s.down_pos, n));
            }
            return out;
        }
        let k = os.up_taps;
        let n = os.down.len();
        ring_push(&mut s0.up, &mut s0.up_pos, k, z[0]);
        ring_push(&mut s1.up, &mut s1.up_pos, k, z[1]);
        let mut out = [0.0; 2];
        for ph in 0..os.factor {
            let c = &os.up[ph * k..(ph + 1) * k];
            let z0 = dot(c, ring_window(&s0.up, s0.up_pos, k));
            let z1 = dot(c, ring_window(&s1.up, s1.up_pos, k));
            let [d0, d1] = step(s0, s1, z0, z1);
            ring_push(&mut s0.down, &mut s0.down_pos, n, d0);
            ring_push(&mut s1.down, &mut s1.down_pos, n, d1);
            if ph == 0 {
                out = [
                    dot(&os.down, ring_window(&s0.down, s0.down_pos, n)),
                    dot(&os.down, ring_window(&s1.down, s1.down_pos, n)),
                ];
            }
        }
        out
    }

    /// The path from the decimated residual `dd` and the input `xc` (now):
    /// `(p, x_d)`, `x_d` the input `latency` samples back, `p` clamped
    /// against it. The short-wavelength saturation senses its level at
    /// `det` times what it plays (0: off, the linear limit).
    #[inline(always)]
    fn back(&self, st: &mut ChannelState, dd: f64, xc: f64, det: f64) -> (f64, f64) {
        // The 5 Hz Direct Form I DC blocker on the residual (the direct
        // path stays unfiltered).
        let mut d_hp = self.dc_block(dd, st.dc_x1, st.dc_y1);
        st.dc_x1 = flushed(dd);
        if d_hp.abs() < FLUSH_BELOW && st.dc_y1.abs() < FLUSH_BELOW {
            d_hp = 0.0;
            st.dc_y1 = 0.0;
        } else {
            st.dc_y1 = d_hp;
        }
        let mut y = match &self.eq {
            Some(eq) => {
                let y = eq.post.tick(&mut st.post, d_hp);
                st.post.flush();
                y
            }
            None => d_hp,
        };
        if let Some(r) = &self.rec {
            for (f, s) in r.post.iter().zip(&mut st.inv).rev() {
                y = f.tick(s, y);
            }
            st.inv = st.inv.map(flushed);
        }
        let e = self.amount * y;
        // The music the residual lines up with (`align` back) and the input
        // the output answers (`latency` back); then the playback head, on
        // both: its gap loss, its bias and head bump.
        let os = &self.os;
        let (xa, xd) = if os.latency == 0 {
            (xc, xc)
        } else {
            let len = os.latency + 1;
            ring_push(&mut st.x, &mut st.x_pos, len, xc);
            let win = ring_window(&st.x, st.x_pos, len);
            (win[len - 1 - os.align], win[0])
        };
        let mut w = xa + e;
        if let Some(sw) = &self.sw {
            w = sw.tick(&mut st.sw, w, det, self.amount);
        }
        let mut w = os.gap_tick(&mut st.gap, w);
        if let Some(pb) = &self.play {
            for (c, s) in pb.sections[..pb.n].iter().zip(&mut st.play) {
                w = biquad_tick(c, s, w);
                *s = flushed_pair(*s);
            }
        }
        // The playback filters and subtraction both use the extended dry
        // input at their existing taps. Certify the correction against the
        // bank's nominal part, so the delayed unity over still bounds the
        // rest of the output even when the tape's filters carry overload.
        (self.clamp_path(w - xd, xd.clamp(-1.0, 1.0)), xd)
    }

    /// One sample: the path for the clamped input `xc ∈ [-1, 1]` now, and
    /// the input it answers ([`Self::latency`] samples back).
    #[inline(always)]
    pub(crate) fn tick_parts(&self, st: &mut ChannelState, xc: f64) -> (f64, f64) {
        let z = self.front(st, xc);
        let dd = self.residual(st, z);
        self.back(st, dd, xc, 1.0)
    }

    /// One sample of the path (it answers the input [`Self::latency`]
    /// samples back).
    #[inline(always)]
    pub(crate) fn tick(&self, st: &mut ChannelState, xc: f64) -> f64 {
        self.tick_parts(st, xc).0
    }

    /// [`Self::tick`] with the core driven at `gin · xc` and its residual
    /// made up by `gout` (the drive follow): the makeup gain is the one the
    /// residual's own input had ([`Oversampler::align`] samples back), and
    /// the music and the playback response stay at the stage's own input,
    /// so a volume change never scales what the playback filters hold.
    #[inline(always)]
    pub(crate) fn tick_held(&self, st: &mut ChannelState, xc: f64, gin: f64, gout: f64) -> f64 {
        let z = self.front(st, gin * xc);
        let dd = self.residual(st, z);
        let g = self.makeup(st, gout);
        self.back(st, dd * g, xc, gin * self.drive_scale).0
    }

    /// `gout` [`Oversampler::align`] samples back.
    #[inline(always)]
    fn makeup(&self, st: &mut ChannelState, gout: f64) -> f64 {
        let l = self.os.align;
        if l == 0 {
            return gout;
        }
        let old = if st.makeup_len < l {
            // Not filled since rest: the current gain.
            st.makeup_len += 1;
            gout
        } else {
            st.makeup[st.makeup_pos]
        };
        st.makeup[st.makeup_pos] = gout;
        st.makeup_pos = if st.makeup_pos + 1 >= l {
            0
        } else {
            st.makeup_pos + 1
        };
        old
    }

    /// Two-lane lockstep evaluation of [`Self::tick`] for two independent
    /// channels, bit-for-bit identical per lane to [`Self::tick`].
    #[inline(always)]
    pub(crate) fn tick_pair(
        &self,
        st0: &mut ChannelState,
        st1: &mut ChannelState,
        xc0: f64,
        xc1: f64,
    ) -> (f64, f64) {
        let z0 = self.front(st0, xc0);
        let z1 = self.front(st1, xc1);
        let [d0, d1] = self.residual_pair([&mut *st0, &mut *st1], [z0, z1]);
        (
            self.back(st0, d0, xc0, 1.0).0,
            self.back(st1, d1, xc1, 1.0).0,
        )
    }

    /// [`Self::tick_held`] for two channels in lockstep.
    #[inline(always)]
    pub(crate) fn tick_pair_held(
        &self,
        st: [&mut ChannelState; 2],
        xc: [f64; 2],
        gin: f64,
        gout: f64,
    ) -> (f64, f64) {
        let [st0, st1] = st;
        let z0 = self.front(st0, gin * xc[0]);
        let z1 = self.front(st1, gin * xc[1]);
        let [d0, d1] = self.residual_pair([&mut *st0, &mut *st1], [z0, z1]);
        let g0 = self.makeup(st0, gout);
        let g1 = self.makeup(st1, gout);
        (
            self.back(st0, d0 * g0, xc[0], gin * self.drive_scale).0,
            self.back(st1, d1 * g1, xc[1], gin * self.drive_scale).0,
        )
    }
}

fn validate_config(config: &HysteresisConfig) -> Result<(), HysteresisError> {
    if let Some(m) = &config.machine {
        m.validate().map_err(HysteresisError::InvalidParameter)?;
    }
    if !config.saturation.is_finite() || !(0.0..=1.0).contains(&config.saturation) {
        return Err(HysteresisError::InvalidParameter(format!(
            "saturation must be in 0..=1 (got {})",
            config.saturation
        )));
    }
    if !config.width.is_finite() || !(0.0..=1.0).contains(&config.width) {
        return Err(HysteresisError::InvalidParameter(format!(
            "width must be in 0..=1 (got {})",
            config.width
        )));
    }
    if !config.amount.is_finite() || !(0.0..=1.0).contains(&config.amount) {
        return Err(HysteresisError::InvalidParameter(format!(
            "amount must be in 0..=1 (got {})",
            config.amount
        )));
    }
    if !config.target_h3_db.is_finite()
        || !(HYSTERESIS_MIN_H3_DB..=HYSTERESIS_MAX_H3_DB).contains(&config.target_h3_db)
    {
        return Err(HysteresisError::InvalidParameter(format!(
            "target_h3_db must be in {HYSTERESIS_MIN_H3_DB}..={HYSTERESIS_MAX_H3_DB} dBc (got {})",
            config.target_h3_db
        )));
    }
    if !config.calibration_hz.is_finite()
        || !(HYSTERESIS_MIN_CALIBRATION_HZ..=HYSTERESIS_MAX_CALIBRATION_HZ)
            .contains(&config.calibration_hz)
    {
        return Err(HysteresisError::InvalidParameter(format!(
            "calibration_hz must be in {HYSTERESIS_MIN_CALIBRATION_HZ}..={HYSTERESIS_MAX_CALIBRATION_HZ} Hz (got {})",
            config.calibration_hz
        )));
    }
    if !config.asymmetry.is_finite() || config.asymmetry.abs() > HYSTERESIS_MAX_ASYMMETRY {
        return Err(HysteresisError::InvalidParameter(format!(
            "asymmetry must be in -{HYSTERESIS_MAX_ASYMMETRY}..={HYSTERESIS_MAX_ASYMMETRY} (got {})",
            config.asymmetry
        )));
    }
    if let Some((hz, db)) = config.bass_eq {
        if !hz.is_finite() || !(HYSTERESIS_MIN_EQ_HZ..=HYSTERESIS_MAX_EQ_HZ).contains(&hz) {
            return Err(HysteresisError::InvalidParameter(format!(
                "bass_eq.hz must be in {HYSTERESIS_MIN_EQ_HZ}..={HYSTERESIS_MAX_EQ_HZ} Hz (got {hz})"
            )));
        }
        if !db.is_finite() || !(0.0..=HYSTERESIS_MAX_EQ_DB).contains(&db) {
            return Err(HysteresisError::InvalidParameter(format!(
                "bass_eq.db must be in 0..={HYSTERESIS_MAX_EQ_DB} dB (got {db})"
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::tests_support::Lone;
    use super::*;

    #[cfg(feature = "qualification")]
    const ALL_RATES: [f64; 6] = [
        44_100.0, 48_000.0, 96_000.0, 192_000.0, 384_000.0, 768_000.0,
    ];

    struct Measured {
        /// `[DC, H1, H2, H3, H4, H5]` linear amplitudes.
        amp: [f64; 6],
        /// The largest magnitude after the settling time.
        peak: f64,
    }

    impl Measured {
        fn dbc(&self, k: usize) -> f64 {
            lin_to_db(self.amp[k] / self.amp[1])
        }
    }

    /// Worst-case inputs at a low and a high rate for every kind of curve:
    /// nothing scales the output, and it stays within the stage's bound.
    /// One thread per rate and config.
    #[test]
    fn output_stays_within_full_scale_for_worst_case_inputs() {
        let configs = [
            HysteresisConfig {
                saturation: 0.5,
                width: 0.0,
                amount: 1.0,
                target_h3_db: -20.0,
                ..Default::default()
            },
            HysteresisConfig {
                saturation: 0.0,
                width: 0.5,
                amount: 1.0,
                target_h3_db: -25.0,
                ..Default::default()
            },
            HysteresisConfig {
                saturation: 0.5,
                width: 0.5,
                amount: 1.0,
                target_h3_db: -15.0,
                ..Default::default()
            },
            HysteresisConfig {
                saturation: 1.0,
                width: 1.0,
                amount: 1.0,
                target_h3_db: -15.0,
                ..Default::default()
            },
            HysteresisConfig {
                saturation: 0.5,
                width: 1.0,
                amount: 0.5,
                target_h3_db: -30.0,
                ..Default::default()
            },
        ];

        let jobs: Vec<(f64, &HysteresisConfig)> = [44_100.0, 192_000.0]
            .into_iter()
            .flat_map(|rate| configs.iter().map(move |cfg| (rate, cfg)))
            .collect();
        std::thread::scope(|scope| {
            for &(rate, cfg) in &jobs {
                scope.spawn(move || {
                    // Nothing scales the output: it stays within the bound.
                    let b = db_to_lin(Lone::try_new(cfg, rate, 1).unwrap().peak_gain_db());
                    // 1. Full-scale sines across 20 Hz–20 kHz.
                    for f in [20.0, 1_000.0, 20_000.0] {
                        let m = measure_sine(cfg, rate, f, 1.0, 0.15);
                        assert!(
                            m.peak <= b,
                            "rate={rate} {cfg:?} sine {f} Hz peak {} > {b}",
                            m.peak
                        );
                    }

                    // 2. Settled steps (+1 -> -1, -1 -> +1, 0 -> +1).
                    let settle_n = (rate * 0.25) as usize;
                    for (from, to) in [(1.0, -1.0), (-1.0, 1.0), (0.0, 1.0), (0.0, -1.0)] {
                        let mut st = Lone::try_new(cfg, rate, 1).unwrap();
                        let mut buf = vec![from; settle_n];
                        buf.extend(std::iter::repeat_n(to, 2048));
                        st.process(&mut [&mut buf]);
                        let peak = buf.iter().fold(0.0_f64, |m, x| m.max(x.abs()));
                        assert!(
                            peak <= b,
                            "rate={rate} {cfg:?} step {from}->{to} peak {peak} > {b}"
                        );
                    }

                    // 3. Alternating Nyquist pulses (+/-1).
                    {
                        let mut st = Lone::try_new(cfg, rate, 1).unwrap();
                        let mut buf: Vec<f64> = (0..4096)
                            .map(|i| if i % 2 == 0 { 1.0 } else { -1.0 })
                            .collect();
                        st.process(&mut [&mut buf]);
                        let peak = buf.iter().fold(0.0_f64, |m, x| m.max(x.abs()));
                        assert!(
                            peak <= b,
                            "rate={rate} {cfg:?} Nyquist pulses peak {peak} > {b}"
                        );
                    }

                    // 4. Low-frequency full-scale square waves.
                    for f_sq in [20.0, 100.0] {
                        let mut st = Lone::try_new(cfg, rate, 1).unwrap();
                        let period = (rate / f_sq).round() as usize;
                        let half = period / 2;
                        let mut buf: Vec<f64> = (0..(rate * 0.25) as usize)
                            .map(|i| if (i % period) < half { 1.0 } else { -1.0 })
                            .collect();
                        st.process(&mut [&mut buf]);
                        let peak = buf.iter().fold(0.0_f64, |m, x| m.max(x.abs()));
                        assert!(
                            peak <= b,
                            "rate={rate} {cfg:?} square {f_sq} Hz peak {peak} > {b}"
                        );
                    }

                    // 5. Adversarial AC-dithered DC ratchet -> opposite held DC -> opposite ratchet.
                    {
                        let mut st = Lone::try_new(cfg, rate, 1).unwrap();
                        let mut buf = Vec::with_capacity(settle_n + 4500);
                        for i in 0..4000 {
                            buf.push(if i % 2 == 0 { -1.0 } else { -0.8 });
                        }
                        buf.extend(std::iter::repeat_n(1.0, settle_n));
                        for i in 0..500 {
                            buf.push(if i % 2 == 0 { 1.0 } else { 0.0 });
                        }
                        st.process(&mut [&mut buf]);
                        let peak = buf.iter().fold(0.0_f64, |m, x| m.max(x.abs()));
                        assert!(
                            peak <= b,
                            "rate={rate} {cfg:?} adversarial ratchet peak {peak} > {b}"
                        );
                    }
                });
            }
        });
    }

    /// Measure a coherent sine at `target_hz` at peak amplitude `amp` after
    /// `settle_s` seconds of settling, processing in varying odd block sizes.
    fn measure_sine(
        cfg: &HysteresisConfig,
        rate: f64,
        target_hz: f64,
        amp: f64,
        settle_s: f64,
    ) -> Measured {
        let mut stage = Lone::try_new(cfg, rate, 1).unwrap();
        let settle = (rate * settle_s).ceil() as usize;
        let cycles = (target_hz * 0.25).round().max(8.0) as usize;
        let n = ((cycles as f64) * rate / target_hz).round() as usize;
        let f = cycles as f64 * rate / n as f64;
        let mut buf: Vec<f64> = (0..settle + n)
            .map(|i| amp * (2.0 * PI * f * i as f64 / rate).cos())
            .collect();
        let mut i = 0;
        let mut b = 1;
        while i < buf.len() {
            let e = (i + b).min(buf.len());
            stage.process(&mut [&mut buf[i..e]]);
            i = e;
            b = b % 1021 + 31;
        }
        let tail = &buf[settle..];
        let peak = tail.iter().fold(0.0_f64, |m, x| m.max(x.abs()));
        let mut out = [0.0; 6];
        out[0] = tail.iter().sum::<f64>().abs() / n as f64;
        for (k, slot) in out.iter_mut().enumerate().skip(1) {
            let bin = cycles * k;
            if bin * 2 < n {
                let w = 2.0 * PI * bin as f64 / n as f64;
                let (mut re, mut im) = (0.0, 0.0);
                for (idx, &s) in tail.iter().enumerate() {
                    let (sin_a, cos_a) = (w * idx as f64).sin_cos();
                    re += s * cos_a;
                    im -= s * sin_a;
                }
                *slot = 2.0 * re.hypot(im) / n as f64;
            }
        }
        Measured { amp: out, peak }
    }

    #[test]
    fn langevin_accuracy_and_continuity() {
        // Check exact values, derivative by central difference, and continuity
        // across both thresholds (3.0 Padé -> exp and 20.0 exp -> asymptotic),
        // plus huge inputs.
        assert_eq!(langevin_and_deriv(0.0), (0.0, 1.0 / 3.0));
        for &q in &[
            1e-12, 1e-6, 1e-3, 0.1, 0.5, 1.0, 2.5, 2.99, 3.0, 3.01, 5.0, 19.99, 20.0, 20.01, 1e4,
            1e12,
        ] {
            let (l_pos, lp_pos) = langevin_and_deriv(q);
            let (l_neg, lp_neg) = langevin_and_deriv(-q);
            assert!(l_pos.is_finite() && lp_pos.is_finite());
            assert!((l_pos + l_neg).abs() < 1e-15, "odd symmetry at q={q}");
            assert!((lp_pos - lp_neg).abs() < 1e-15, "even symmetry at q={q}");
            assert!((0.0..=1.0).contains(&l_pos));
            assert!((0.0..=1.0 / 3.0 + 1e-15).contains(&lp_pos));
            if (1e-4..=100.0).contains(&q) {
                let eps = q * 1e-6;
                let fd =
                    (langevin_and_deriv(q + eps).0 - langevin_and_deriv(q - eps).0) / (2.0 * eps);
                assert!(
                    (lp_pos - fd).abs() < 1e-8 * lp_pos.max(1e-12),
                    "deriv mismatch at q={q}: {lp_pos} vs {fd}"
                );
            }
        }
    }

    #[test]
    fn calibration_h3_matches_target_within_0_1_db() {
        let cases = [
            (44_100.0, 0.5, 0.5, 1_000.0, -40.0),
            (48_000.0, 0.5, 0.5, 1_000.0, -30.0),
            (48_000.0, 0.0, 0.5, 400.0, -35.0),
            (48_000.0, 1.0, 0.5, 400.0, -35.0),
            (48_000.0, 0.5, 0.0, 1_000.0, -40.0),
            (48_000.0, 0.5, 1.0, 1_000.0, -25.0),
            (96_000.0, 0.5, 0.5, 1_000.0, -20.0),
            (192_000.0, 0.5, 0.5, 400.0, -50.0),
            (384_000.0, 0.5, 0.5, 1_000.0, -40.0),
            (768_000.0, 0.5, 0.5, 1_000.0, -40.0),
        ];
        for (rate, saturation, width, calibration_hz, target_h3_db) in cases {
            let cfg = HysteresisConfig {
                enabled: true,
                saturation,
                width,
                amount: 1.0,
                target_h3_db,
                calibration_hz,
                asymmetry: 0.0,
                bass_eq: None,
                machine: None,
            };
            let m = measure_sine(&cfg, rate, calibration_hz, 1.0, 0.5);
            let h3 = m.dbc(3);
            assert!(
                (h3 - target_h3_db).abs() < 0.1,
                "rate={rate} sat={saturation} width={width} cal={calibration_hz} target={target_h3_db}: got H3={h3:.4} dBc"
            );
            // Symmetric magnetic loop: even harmonics and DC stay at noise floor.
            assert!(
                m.dbc(2) < -100.0,
                "unexpected H2={:.2} dBc for {cfg:?}",
                m.dbc(2)
            );
            assert!(
                m.dbc(4) < -100.0,
                "unexpected H4={:.2} dBc for {cfg:?}",
                m.dbc(4)
            );
            assert!(m.amp[0] < 1e-6, "unexpected DC={:e} for {cfg:?}", m.amp[0]);
        }
    }

    #[test]
    fn stable_and_finite_at_native_and_highest_rates_with_extreme_inputs() {
        assert_finite_with_extreme_input(&[48_000.0, 768_000.0]);
    }

    #[cfg(feature = "qualification")]
    #[test]
    fn qualification_stable_and_finite_across_all_rates_and_extreme_inputs() {
        assert_finite_with_extreme_input(&ALL_RATES);
    }

    fn assert_finite_with_extreme_input(rates: &[f64]) {
        let cfg = HysteresisConfig {
            saturation: 1.0,
            width: 1.0,
            amount: 1.0,
            target_h3_db: -15.0,
            calibration_hz: 1_000.0,
            asymmetry: 0.0,
            bass_eq: None,
            machine: None,
            enabled: true,
        };
        for &rate in rates {
            let mut st = Lone::try_new(&cfg, rate, 2).unwrap();
            let mut l = vec![0.0; 2048];
            let mut r = vec![0.0; 2048];
            for i in 0..2048 {
                l[i] = match i % 7 {
                    0 => 1.0,
                    1 => -1.0,
                    2 => f64::NAN,
                    3 => f64::INFINITY,
                    4 => f64::NEG_INFINITY,
                    5 => 2.5,
                    _ => -2.5,
                };
                r[i] = if (i / 16) % 2 == 0 { 1.0 } else { -1.0 };
            }
            st.process(&mut [&mut l, &mut r]);
            assert!(
                l.iter().all(|x| x.is_finite()),
                "non-finite output at {rate} Hz"
            );
            assert!(
                r.iter().all(|x| x.is_finite() && x.abs() <= 1.0),
                "out-of-bound square output at {rate} Hz"
            );
        }
    }

    #[test]
    fn non_finite_input_maps_to_zero_without_poisoning_state() {
        let cfg = HysteresisConfig::default();
        let mut st = Lone::try_new(&cfg, 48_000.0, 1).unwrap();
        let mut fresh = st.clone();
        let mut a: Vec<f64> = (0..512).map(|i| (i as f64 * 0.05).sin() * 0.8).collect();
        let mut b = a.clone();
        a[7] = f64::NAN;
        a[9] = f64::NEG_INFINITY;
        a[11] = f64::INFINITY;
        b[7] = 0.0;
        b[9] = 0.0;
        b[11] = 0.0;
        st.process(&mut [&mut a]);
        fresh.process(&mut [&mut b]);
        assert!(a.iter().all(|x| x.is_finite()));
        assert_eq!(a, b);
    }

    #[test]
    fn silence_after_impulse_decays_to_exact_zero_with_no_subnormals() {
        for rate in [48_000.0, 768_000.0] {
            let mut st = Lone::try_new(&HysteresisConfig::default(), rate, 1).unwrap();
            let mut buf = vec![0.0; 8192];
            buf[0] = 1.0;
            // 3 seconds is > 90 time constants of the 5 Hz DC blocker
            // (exp(-90) < 1e-39 < FLUSH_BELOW).
            let blocks = ((rate * 3.0) / 8192.0).ceil() as usize;
            for blk in 0..blocks {
                if blk > 0 {
                    buf.fill(0.0);
                }
                st.process(&mut [&mut buf[..]]);
                let ch = st.core_state(0);
                for v in [ch.h_prev, ch.m, ch.dc_x1, ch.dc_y1, buf[8191]] {
                    assert!(!v.is_subnormal(), "subnormal {v:e} at {rate} Hz blk={blk}");
                }
            }
            // Output has settled to exact 0.0 despite any magnetic remanence in `m`.
            assert_eq!(buf[8191], 0.0, "output did not settle to 0 at {rate} Hz");
            assert_eq!(st.core_state(0).dc_y1, 0.0);
        }
    }

    #[test]
    fn disabled_or_zero_amount_is_passthrough() {
        for cfg in [
            HysteresisConfig {
                enabled: false,
                ..Default::default()
            },
            HysteresisConfig {
                amount: 0.0,
                ..Default::default()
            },
        ] {
            let mut st = Lone::try_new(&cfg, 48_000.0, 1).unwrap();
            assert_eq!(st.peak_gain_db(), 0.0);
            assert_eq!(st.small_signal_gain_db(), 0.0);
            assert_eq!(Lone::loudness_change_db(&cfg).unwrap(), 0.0);
            let orig = vec![0.1, -0.7, 1.3];
            let mut buf = orig.clone();
            st.process(&mut [&mut buf]);
            assert_eq!(buf, orig);
        }
    }
}

#[cfg(test)]
mod tape_tests {
    //! The bass EQ pair, the field offset and the runtime clamps (residual
    //! `D`, path `Y` and `Q`; real signals never touch them), across the
    //! tape presets and corners of the parameter space.
    use super::tests_support::Lone;
    use super::*;

    const OFFSET_AND_EQ: &str = "wide loop, offset -0.5, EQ 200 Hz 8 dB";

    /// The tape presets and generic corners of the parameter space, with
    /// and without the bass EQ and the field offset.
    pub(super) fn configs() -> Vec<(String, HysteresisConfig)> {
        let mut out: Vec<(String, HysteresisConfig)> =
            ["tape_master", "tape_studio", "tape_vintage"]
                .iter()
                .map(|id| {
                    let p = audivane_protocol::harmonics_preset(id).unwrap();
                    let audivane_protocol::HarmonicsLayer::Hysteresis(l) = &p.layer else {
                        panic!("{id} is a tape preset")
                    };
                    (id.to_string(), HysteresisConfig::from(l))
                })
                .collect();
        let plain = |saturation, width, target_h3_db, asymmetry, bass_eq| HysteresisConfig {
            saturation,
            width,
            target_h3_db,
            asymmetry,
            bass_eq,
            ..Default::default()
        };
        out.extend([
            (
                "symmetric master".into(),
                HysteresisConfig {
                    asymmetry: 0.0,
                    bass_eq: None,
                    ..out[0].1.clone()
                },
            ),
            (
                OFFSET_AND_EQ.into(),
                plain(0.1, 0.5, -15.0, -0.5, Some((200.0, 8.0))),
            ),
            (
                "widest loop, EQ 50 Hz 12 dB".into(),
                plain(1.0, 1.0, -15.0, 0.0, Some((50.0, 12.0))),
            ),
            (
                "no loop, offset 1".into(),
                plain(0.0, 0.0, -20.0, 1.0, None),
            ),
        ]);
        out
    }

    #[test]
    fn bound_holds_on_hold_and_jump_paths_with_offset_and_eq() {
        let (name, cfg) = configs()
            .into_iter()
            .find(|(name, _)| name == OFFSET_AND_EQ)
            .expect("offset and EQ corner");
        assert_hold_and_jump_bounds(&name, &cfg, 44_100.0, &[1.0], &[-1.0], &[20.0]);
    }

    #[cfg(feature = "qualification")]
    #[test]
    fn qualification_hold_and_jump_bounds_across_tape_configs() {
        for (name, cfg) in configs() {
            for rate in [44_100.0, 192_000.0] {
                assert_hold_and_jump_bounds(
                    &name,
                    &cfg,
                    rate,
                    &[0.3, 0.7, 1.0],
                    &[-1.0, 0.0, 1.0],
                    &[20.0, 40.0, 100.0],
                );
            }
        }
    }

    fn assert_hold_and_jump_bounds(
        name: &str,
        cfg: &HysteresisConfig,
        rate: f64,
        plateaus: &[f64],
        targets: &[f64],
        frequencies: &[f64],
    ) {
        let mut st = Lone::try_new(cfg, rate, 1).unwrap();
        let bound = db_to_lin(st.peak_gain_db());
        // The ascending branch reaches the plateau, then holds for many bass
        // EQ time constants before jumping to its opposite rail.
        let ramp = (0.01 * rate) as usize;
        let hold = (0.1 * rate) as usize;
        for &x_star in plateaus {
            for &to in targets {
                st.reset();
                let mut buf: Vec<f64> = (0..ramp)
                    .map(|i| -1.0 + (1.0 + x_star) * i as f64 / ramp as f64)
                    .collect();
                buf.extend(std::iter::repeat_n(x_star, hold));
                buf.extend(std::iter::repeat_n(to, 2048));
                st.process(&mut [&mut buf]);
                assert!(
                    buf.iter().all(|v| v.is_finite() && v.abs() <= bound),
                    "{name} {rate}: ramp to {x_star}, hold, jump to {to}"
                );
            }
        }
        // Full-scale squares through the EQ'd bass put more stress on the
        // bound than sines do.
        for &hz in frequencies {
            let n = (0.2 * rate) as usize;
            st.reset();
            let mut buf: Vec<f64> = (0..n)
                .map(|i| (2.0 * PI * hz * i as f64 / rate).sin().signum())
                .collect();
            st.process(&mut [&mut buf]);
            assert!(
                buf.iter().all(|v| v.is_finite() && v.abs() <= bound),
                "{name} {rate}: {hz} Hz square"
            );
        }
    }
}

#[cfg(test)]
mod tests_support {
    use super::*;
    use crate::Stage;
    use crate::harmonics::{Harmonics, HarmonicsAnalysisConfig, HarmonicsError};
    use audivane_protocol::{HarmonicsLayer, HysteresisBassEq};

    /// The harmonics config with `cfg` as its only layer.
    pub(super) fn lone_config(cfg: &HysteresisConfig) -> HarmonicsAnalysisConfig {
        HarmonicsAnalysisConfig {
            enabled: true,
            layers: vec![HarmonicsLayer::Hysteresis(HysteresisLayer {
                enabled: cfg.enabled,
                preset: None,
                saturation: cfg.saturation,
                width: cfg.width,
                amount: cfg.amount,
                target_h3_db: cfg.target_h3_db,
                calibration_hz: cfg.calibration_hz,
                bass_eq: cfg.bass_eq.map(|(hz, db)| HysteresisBassEq {
                    enabled: true,
                    hz,
                    db,
                }),
                asymmetry: (cfg.asymmetry != 0.0).then_some(cfg.asymmetry),
                machine: cfg.machine,
            })],
            ..Default::default()
        }
    }

    /// A lone tape layer of `cfg` in the harmonics stage (as the layer
    /// ships), with its core for the core's own numbers.
    #[derive(Clone)]
    #[allow(dead_code)]
    pub(super) struct Lone {
        stage: Harmonics,
        pub(super) core: HysteresisCore,
        active: bool,
        rate: f64,
        state: Vec<ChannelState>,
    }

    impl Lone {
        pub(super) fn try_new(
            cfg: &HysteresisConfig,
            rate: f64,
            channels: usize,
        ) -> Result<Self, HarmonicsError> {
            let stage = Harmonics::try_analysis(&lone_config(cfg), rate, channels)?;
            let active = cfg.is_active();
            let core = if active {
                HysteresisCore::try_new(cfg, rate).map_err(|e| HarmonicsError::Hysteresis(0, e))?
            } else {
                let (b0, a1) = design_dc_blocker(rate);
                HysteresisCore::off(JaParams::from_config(cfg), b0, a1)
            };
            Ok(Self {
                stage,
                core,
                active,
                rate,
                state: vec![ChannelState::default(); channels],
            })
        }

        pub(super) fn process(&mut self, chans: &mut [&mut [f64]]) {
            self.stage.process(chans);
        }

        pub(super) fn reset(&mut self) {
            self.stage.reset();
        }

        pub(super) fn core_state(&self, channel: usize) -> &ChannelState {
            &self.state[channel]
        }

        pub(super) fn peak_gain_db(&self) -> f64 {
            self.stage.peak_gain_db()
        }

        pub(super) fn small_signal_gain_db(&self) -> f64 {
            self.stage.small_signal_gain_db()
        }

        pub(super) fn loudness_change_db(cfg: &HysteresisConfig) -> Result<f64, HarmonicsError> {
            Harmonics::analysis_loudness_change_db(&lone_config(cfg))
        }
    }
}

#[cfg(test)]
mod machine_tests {
    //! The tape machine against its physics: the playback gap at every
    //! rate, the drive follow's makeup, and the formulation's datasheet
    //! figures.
    use super::*;
    use std::f64::consts::TAU;

    /// A machine at `ips` with `gap_um`, flat otherwise.
    fn machine(ips: f64, gap_um: f64) -> TapeMachine {
        TapeMachine {
            speed_ips: ips,
            eq: if ips == 30.0 {
                audivane_protocol::TapeEq::Aes
            } else {
                audivane_protocol::TapeEq::Iec
            },
            gap_um,
            ..TapeMachine::default()
        }
    }

    fn preset(id: &str) -> HysteresisConfig {
        let p = audivane_protocol::harmonics_preset(id).unwrap();
        let audivane_protocol::HarmonicsLayer::Hysteresis(l) = &p.layer else {
            panic!("{id} is a tape preset")
        };
        HysteresisConfig::from(l)
    }

    #[test]
    fn tape_series_edge_follows_the_model_through_overload() {
        let rate = 48_000.0;
        let edge = 0.125;
        let core = HysteresisCore::try_new(&preset("tape_master"), rate).unwrap();
        let mut extended = core.clone();
        assert_eq!(extended.enable_series_input(edge), Some(0.0));
        // The same calibrated Jiles-Atherton machine with the numerical
        // guards widened to expose its reference response above 0 dBFS.
        let mut reference = core;
        reference.m_star = 1.0;
        reference.d_max = f64::INFINITY;
        reference.y_max = f64::INFINITY;
        reference.q_max = f64::INFINITY;
        for hz in [40.0, 1_000.0, 10_000.0] {
            let mut actual = ChannelState::default();
            let mut expected = ChannelState::default();
            let mut err = 0.0_f64;
            for i in 0..12_000 {
                let x = if i < 9_600 {
                    (1.0 + edge) * (TAU * hz * i as f64 / rate).sin()
                } else {
                    0.0
                };
                let p = extended.tick(&mut actual, x);
                let q = reference.tick(&mut expected, x);
                err = err.max((p - q).abs());
            }
            assert!(err < 1e-8, "{hz} Hz: guard changed the response by {err}");
        }
    }

    /// Amplitude of the `f` Hz component of `y` (least squares over the
    /// whole of it).
    fn amplitude(y: &[f64], f: f64, rate: f64) -> f64 {
        let w = 2.0 * PI * f / rate;
        let (mut cc, mut ss, mut cs, mut yc, mut ys) = (0.0, 0.0, 0.0, 0.0, 0.0);
        for (i, &v) in y.iter().enumerate() {
            let (s, c) = (w * i as f64).sin_cos();
            cc += c * c;
            ss += s * s;
            cs += c * s;
            yc += v * c;
            ys += v * s;
        }
        let det = cc * ss - cs * cs;
        let a = (yc * ss - ys * cs) / det;
        let b = (ys * cc - yc * cs) / det;
        a.hypot(b)
    }

    /// The layer's small-signal gain at `f` (a -60 dBFS tone through the
    /// whole path, its output `x_d + p`).
    fn small_signal_gain(core: &HysteresisCore, f: f64, rate: f64) -> f64 {
        let amp = 1e-3;
        let settle = core.latency() + (0.01 * rate) as usize;
        let n = (0.02 * rate) as usize;
        let mut st = ChannelState::default();
        let mut out = Vec::with_capacity(n);
        for i in 0..settle + n {
            let x = amp * (2.0 * PI * f * i as f64 / rate).sin();
            let (p, xd) = core.tick_parts(&mut st, x);
            if i >= settle {
                out.push(xd + p);
            }
        }
        amplitude(&out, f, rate) / amp
    }

    #[test]
    fn the_playback_gap_loss_holds_at_every_rate() {
        // 3.75 ips, 10 um: the first null at 9.525 kHz, the aperture 4.6
        // samples at 44.1 kHz and 81 at 768 kHz.
        let (ips, gap) = (3.75, 10.0);
        let cfg = HysteresisConfig {
            machine: Some(machine(ips, gap)),
            ..preset("tape_slow")
        };
        let null = ips * 0.0254 / (gap * 1e-6);
        for rate in [44_100.0, 96_000.0, 192_000.0, 384_000.0, 768_000.0] {
            let core = HysteresisCore::try_new(&cfg, rate).unwrap();
            let depth = lin_to_db(small_signal_gain(&core, null, rate));
            assert!(
                depth < -35.0,
                "{rate}: the null at {null:.0} Hz is only {depth:.1} dB"
            );
            // The main lobe closely; the second lobe (15 dB down) loosely.
            for (f, tol) in [
                (1_000.0, 0.15),
                (4_000.0, 0.15),
                (7_000.0, 0.15),
                (12_000.0, 1.5),
                (16_000.0, 3.0),
            ] {
                let x = PI * gap * 1e-6 * f / (ips * 0.0254);
                let want = lin_to_db((x.sin() / x).abs());
                let got = lin_to_db(small_signal_gain(&core, f, rate));
                assert!(
                    (got - want).abs() < tol,
                    "{rate}: {f} Hz {got:.2} dB, the gap gives {want:.2}"
                );
            }
        }
    }

    #[test]
    fn a_volume_drop_does_not_lift_the_playback_tail() {
        // tape_slow after the pot: -40 dBFS 20 Hz, then silence with the
        // volume 80 dB down (the core driven 80 dB softer, its residual made
        // up by 80 dB). The playback's head-bump high-pass still rings: its
        // tail is the same as held at unity (it was lifted by the makeup).
        // The core's own memory (its remanence relaxing once the tone stops)
        // is made up with the residual, so the whole layer's tail is only
        // bounded.
        let rate = 96_000.0;
        let tail = |cfg: &HysteresisConfig, drop: f64| {
            let core = HysteresisCore::try_new(cfg, rate).unwrap();
            let mut st = ChannelState::default();
            let on = (0.5 * rate) as usize;
            let mut peak = 0.0_f64;
            for i in 0..on + (0.15 * rate) as usize {
                let (x, g) = if i < on {
                    (0.01 * (2.0 * PI * 20.0 * i as f64 / rate).sin(), 1.0)
                } else {
                    (0.0, drop)
                };
                let y = core.tick_held(&mut st, x, g, 1.0 / g);
                if i >= on + (0.1 * rate) as usize {
                    peak = peak.max(y.abs());
                }
            }
            lin_to_db(peak)
        };
        let playback = HysteresisConfig {
            amount: 0.0,
            ..preset("tape_slow")
        };
        let (held, dropped) = (tail(&playback, 1.0), tail(&playback, 1e-4));
        assert!(
            held > -120.0 && (dropped - held).abs() < 0.1,
            "the playback's tail 100-150 ms after the drop peaks at {dropped:.1} dBFS against {held:.1} held"
        );
        let whole = tail(&preset("tape_slow"), 1e-4);
        assert!(
            whole < -50.0,
            "the layer's tail after the drop: {whole:.1} dBFS"
        );
    }

    /// Steady output of `core` at `f`, level `db`: `(fundamental dB, H3
    /// dBc)`.
    fn tone(core: &HysteresisCore, f: f64, db: f64, rate: f64) -> (f64, f64) {
        let amp = db_to_lin(db);
        let settle = (0.05 * rate) as usize;
        let n = (rate / f * (0.02 * f).round()) as usize;
        let mut st = ChannelState::default();
        let mut out = Vec::with_capacity(n);
        for i in 0..settle + n {
            let x = amp * (2.0 * PI * f * i as f64 / rate).sin();
            let (p, xd) = core.tick_parts(&mut st, x);
            if i >= settle {
                out.push(xd + p);
            }
        }
        let h1 = amplitude(&out, f, rate);
        (
            lin_to_db(h1),
            lin_to_db(amplitude(&out, 3.0 * f, rate) / h1),
        )
    }

    #[test]
    fn a_tape_tail_settles_to_exact_zero() {
        // Loud noise, then silence: every tape preset's output reaches
        // exact zero once its slowest pole has decayed (about 2 s; 4 s with
        // the 3.75 ips bump's 3 Hz high-pass), with no floor: neither the
        // gap's running sum nor the playback sections' flush may hold one.
        let cases: Vec<(&str, f64)> = ["tape_master", "tape_studio", "tape_vintage", "tape_slow"]
            .iter()
            .flat_map(|&id| [(id, 44_100.0), (id, 96_000.0)])
            .collect();
        let tails = crate::harmonics_sim::par_map(&cases, usize::MAX, |&(id, rate)| {
            let core = HysteresisCore::try_new(&preset(id), rate).unwrap();
            let mut st = ChannelState::default();
            let mut r: u64 = 12_345;
            let (loud, quiet) = ((0.25 * rate) as usize, (8.0 * rate) as usize);
            let mut last = 0;
            for i in 0..loud + quiet {
                let x = if i < loud {
                    r = r
                        .wrapping_mul(6_364_136_223_846_793_005)
                        .wrapping_add(1_442_695_040_888_963_407);
                    ((r >> 11) as f64 / (1u64 << 53) as f64 - 0.5) * 1.6
                } else {
                    0.0
                };
                let y = core.tick(&mut st, x);
                if y != 0.0 {
                    last = i;
                }
            }
            (last.saturating_sub(loud)) as f64 / rate
        });
        for (&(id, rate), tail) in cases.iter().zip(tails) {
            assert!(tail < 5.0, "{id} at {rate}: the tail lasts {tail:.2} s");
        }
    }

    /// How far a level sweep's 10 kHz peak (SOL) sits under the 1 kHz MOL
    /// (3 % H3), dB, on `core` driven so both lie inside full scale.
    fn sol_gap(core: &HysteresisCore, rate: f64) -> f64 {
        let (mut lo, mut hi) = (-40.0, 0.0);
        for _ in 0..30 {
            let mid = 0.5 * (lo + hi);
            if tone(core, 1_000.0, mid, rate).1 < MOL_H3_DB {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        let mol = tone(core, 1_000.0, 0.5 * (lo + hi), rate).0;
        let mut peak = f64::NEG_INFINITY;
        for k in 0..=160 {
            let y = tone(core, 10_000.0, -40.0 + 0.25 * f64::from(k), rate).0;
            if y < peak {
                break;
            }
            peak = y;
        }
        mol - peak
    }

    #[test]
    fn the_formulation_meets_its_datasheet_mol_and_sol() {
        // Level sweeps of steady tones through the layer as it runs, on an
        // aligned machine without bump or gap, driven so MOL sits about
        // 11 dB under full scale: at 15 ips IEC the fit's gap; the
        // mastering formulation at 15 and 7.5 ips NAB as its datasheet has
        // it (MOL 12.5 / 10 dB, SOL 10.5 / 0.5 dB re 320 nWb/m), studio
        // tape's (12 / 7.5 and 12 / 1), and mastering at 30 ips AES. The
        // fit's single tone sits about half a dB off the running layer (the
        // core's harmonics lift the frequency the loss's band follows).
        use audivane_protocol::TapeEq::{Aes, Iec, Nab};
        let rate = 96_000.0;
        let cases = [
            ("tape_master", 4.5, 15.0, Iec, 4.5, 0.75),
            ("tape_studio", 2.5, 15.0, Iec, 2.5, 0.75),
            ("tape_vintage", -2.0, 15.0, Iec, -2.0, 0.75),
            ("tape_master", 4.5, 15.0, Nab, 2.0, 1.0),
            // 7.5 ips mastering: about 1.5 dB less gap than its sheet.
            ("tape_master", 4.5, 7.5, Nab, 9.5, 2.0),
            ("tape_studio", 2.5, 15.0, Nab, 0.0, 1.0),
            ("tape_studio", 2.5, 7.5, Nab, 6.5, 1.0),
            // 30 ips AES peaks a little over MOL, about 2 dB short of its
            // datasheet (a known limitation: less saturation, not more).
            ("tape_master", 4.5, 30.0, Aes, 1.5, 2.5),
        ];
        let got = crate::harmonics_sim::par_map(&cases, usize::MAX, |&(id, gap, ips, eq, _, _)| {
            let cfg = HysteresisConfig {
                target_h3_db: -16.0,
                asymmetry: 0.0,
                bass_eq: None,
                machine: Some(TapeMachine {
                    speed_ips: ips,
                    eq,
                    sol_gap_db: gap,
                    head_bump_db: 0.0,
                    gap_um: 0.0,
                    bias_db: 0.0,
                    ..TapeMachine::default()
                }),
                ..preset(id)
            };
            sol_gap(&HysteresisCore::try_new(&cfg, rate).unwrap(), rate)
        });
        for (&(id, gap, ips, eq, want, tol), got) in cases.iter().zip(got) {
            assert!(
                (got - want).abs() < tol,
                "{id} loop, gap {gap} at {ips} ips {eq:?}: SOL {got:.2} dB under MOL, the datasheet {want}"
            );
        }
    }

    #[test]
    fn the_treble_compresses_as_real_tape_does() {
        // At 44.1 and 96 kHz: mastering tape's 10 kHz at MOL compresses
        // about 4.5 to 5 dB (its manufacturer's 15 ips sweep, at IEC), and
        // driven to 3 % H3 at 1 kHz the measured decks' 4 kHz H3 (7.5 ips
        // -33.7 dBc, 3.75 ips -30.4), H3 about flat with frequency.
        let rates = [44_100.0, 96_000.0];
        let comp = crate::harmonics_sim::par_map(&rates, usize::MAX, |&rate| {
            let core = HysteresisCore::try_new(&preset("tape_master"), rate).unwrap();
            tone(&core, 10_000.0, -20.0, rate).0 + 20.0 - tone(&core, 10_000.0, 0.0, rate).0
        });
        for (rate, c) in rates.iter().zip(comp) {
            assert!(
                (3.5..=6.0).contains(&c),
                "{rate}: tape_master's 10 kHz compresses {c:.2} dB at MOL"
            );
        }
        // The measured decks (Aalto: 7.5 ips Maxell, 3.75 ips Scotch) driven
        // to 3 % H3 at 1 kHz, a full-scale tone against -20 dBFS: 1 and
        // 2 kHz within 1.5 dB of theirs, 4 and 6.3 kHz in their measured
        // range (3 to 10 dB, a dB either side), the loss rising with
        // frequency; H3 at 4 kHz near the 1 kHz level (the deck's 4 kHz
        // figure carries its EQ and the study's 1.5 dB error bar).
        let decks = [
            ("tape_vintage", 44_100.0, [0.2, 1.4, 3.0, 3.1], -33.7),
            ("tape_vintage", 96_000.0, [0.2, 1.4, 3.0, 3.1], -33.7),
            ("tape_slow", 44_100.0, [0.8, 1.4, 4.9, 10.0], -30.4),
            ("tape_slow", 96_000.0, [0.8, 1.4, 4.9, 10.0], -30.4),
        ];
        let freqs = [1_000.0, 2_000.0, 4_000.0, 6_300.0];
        let got = crate::harmonics_sim::par_map(&decks, usize::MAX, |&(id, rate, _, _)| {
            let cfg = HysteresisConfig {
                target_h3_db: MOL_H3_DB,
                ..preset(id)
            };
            let core = HysteresisCore::try_new(&cfg, rate).unwrap();
            let comp =
                freqs.map(|f| tone(&core, f, -20.0, rate).0 + 20.0 - tone(&core, f, 0.0, rate).0);
            let h3 = (
                tone(&core, 4_000.0, 0.0, rate).1,
                tone(&core, 1_000.0, 0.0, rate).1,
            );
            (comp, h3)
        });
        for (&(id, rate, deck, deck_h3), (comp, (h4k, h1k))) in decks.iter().zip(got) {
            let what = format!("{id} at {rate}: {comp:.2?} dB at {freqs:?} Hz, the deck {deck:?}");
            assert!((0..2).all(|i| (comp[i] - deck[i]).abs() <= 1.5), "{what}");
            assert!((2..4).all(|i| (2.0..=11.0).contains(&comp[i])), "{what}");
            assert!(
                comp[0] < comp[1] && comp[1] < comp[2] && comp[2] < comp[3] + 0.5,
                "{what}"
            );
            assert!(
                (h4k - deck_h3).abs() < 3.5 && (h4k - h1k).abs() < 2.0,
                "{id} at {rate}: 4 kHz H3 {h4k:.1} dBc (1 kHz {h1k:.1}), the deck's {deck_h3}"
            );
        }
    }

    #[test]
    fn a_loud_treble_tone_leaves_the_mids() {
        // Self-erasure is per wavelength: a -2 dBFS 10 kHz tone takes at
        // most about a dB from a -14 dBFS tone at 1 or 2 kHz (the core's
        // own share included), at 15, 7.5 and 3.75 ips.
        let cases: Vec<(&str, f64)> = ["tape_master", "tape_vintage", "tape_slow"]
            .iter()
            .flat_map(|&id| [(id, 1_000.0), (id, 2_000.0)])
            .collect();
        let rate = 96_000.0;
        let dips = crate::harmonics_sim::par_map(&cases, usize::MAX, |&(id, f)| {
            let core = HysteresisCore::try_new(&preset(id), rate).unwrap();
            let run = |loud: f64| {
                let mut st = ChannelState::default();
                let n = (0.3 * rate) as usize;
                let out: Vec<f64> = (0..n)
                    .map(|i| {
                        let t = i as f64 / rate;
                        let x =
                            0.2 * (2.0 * PI * f * t).sin() + loud * (2.0 * PI * 10_000.0 * t).sin();
                        let (p, xd) = core.tick_parts(&mut st, x);
                        xd + p
                    })
                    .collect();
                amplitude(&out[n / 3..], f, rate)
            };
            lin_to_db(run(0.79) / run(0.0))
        });
        for (&(id, f), dip) in cases.iter().zip(dips) {
            assert!(
                dip > -1.0,
                "{id}: a loud 10 kHz takes {dip:.2} dB from {f} Hz"
            );
        }
    }
}
