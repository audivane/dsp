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

mod calibration;
pub(crate) mod machine;

use self::ChannelState as HysteresisState;
use self::machine::{
    ALIGN_MAX, DOWN_MAX, GapState, Oversampler, Playback, RecordEq, ShortWave, ShortWaveState,
    UP_MAX, biquad_tick, ring_push, ring_window,
};
use super::{LayerKind, Split};
use crate::harmonics::ToneSpectrum;
use crate::harmonics::layer::tilt::{TiltFilter, TiltState};
#[cfg(test)]
use crate::math::db::{db_to_lin, lin_to_db};
pub use audivane_protocol::{
    HYSTERESIS_MAX_ASYMMETRY, HYSTERESIS_MAX_CALIBRATION_HZ, HYSTERESIS_MAX_EQ_DB,
    HYSTERESIS_MAX_EQ_HZ, HYSTERESIS_MAX_H3_DB, HYSTERESIS_MIN_CALIBRATION_HZ,
    HYSTERESIS_MIN_CLEAN_RATE_HZ, HYSTERESIS_MIN_EQ_HZ, HYSTERESIS_MIN_H3_DB,
};
use audivane_protocol::{HysteresisLayer, TapeMachine};
use std::f64::consts::PI;
use std::fmt;

/// Dimensionless mean-field inter-domain coupling `α̃ = α M_s / a`, matching
/// typical ferric oxide tape (~`5e-3`). Keeps `1 − α̃ χ_q > 0.97` unconditionally
/// across the full parameter range.
const ALPHA_TILDE: f64 = 5.0e-3;

/// State flush threshold (`2^-100`, about -602 dBFS, matching `eq/dc_block.rs`
/// and [`super::flux`]), preventing IEEE-754 subnormals during silence.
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

/// Most RK4 substeps one sample takes; a jump needing more takes this many
/// longer ones, at most [`STEP_STRETCH`] times the stable step (configs that
/// would need longer ones are refused).
const MAX_SUBSTEPS: usize = 128;
const STEP_STRETCH: f64 = 4.0;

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
    /// The tape machine (`None`: an ideal one; `crate::harmonics::layer::hysteresis::machine`).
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

/// The bass EQ pair: a 12 dB/oct low shelf `P` (unity at 1 kHz, the tilt
/// shelf of [`crate::harmonics::layer::tilt`]) in front of the core and its exact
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
    /// `|P(f)|`.
    fn gain(&self, freq: f64, rate: f64) -> f64 {
        self.pre.response(2.0 * PI * freq / rate).norm()
    }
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
                * crate::math::db::db_to_lin(level_db)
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
            return os.dot(&os.down, ring_window(&st.down, st.down_pos, n));
        }
        let k = os.up_taps;
        let n = os.down.len();
        ring_push(&mut st.up, &mut st.up_pos, k, z);
        let mut out = 0.0;
        for ph in 0..os.factor {
            let zs = os.dot(
                &os.up[ph * k..(ph + 1) * k],
                ring_window(&st.up, st.up_pos, k),
            );
            let d = self.core_step(st, zs);
            ring_push(&mut st.down, &mut st.down_pos, n, d);
            if ph == 0 {
                // Centred on this output sample, `latency` back.
                out = os.dot(&os.down, ring_window(&st.down, st.down_pos, n));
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
                *o = os.dot(&os.down, ring_window(&s.down, s.down_pos, n));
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
            let z0 = os.dot(c, ring_window(&s0.up, s0.up_pos, k));
            let z1 = os.dot(c, ring_window(&s1.up, s1.up_pos, k));
            let [d0, d1] = step(s0, s1, z0, z1);
            ring_push(&mut s0.down, &mut s0.down_pos, n, d0);
            ring_push(&mut s1.down, &mut s1.down_pos, n, d1);
            if ph == 0 {
                out = [
                    os.dot(&os.down, ring_window(&s0.down, s0.down_pos, n)),
                    os.dot(&os.down, ring_window(&s1.down, s1.down_pos, n)),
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

#[cfg(test)]
mod tests;
