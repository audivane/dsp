//! Minimum-phase twin of a linear-phase FIR (offline, off the real-time path).
//!
//! # Contract
//!
//! [`minimum_phase`] returns an FIR of the **same length** `N` whose magnitude
//! response equals the input's and whose zeros all lie inside or on the unit
//! circle: every zero outside is reflected to `1 / conj(z)`, the zeros *on*
//! the circle (the stopband nulls of a linear-phase low-pass) stay there. It
//! never returns a design that failed its checks: it returns a
//! [`MinimumPhaseError`] instead, and the caller rejects the design.
//!
//! Every returned kernel has been checked, on an FFT grid of at least `8 N`
//! points, against the input (`A = beta / 0.1102 + 8.7` dB, the Kaiser
//! stopband specification, and `edge` from [`Contract`]):
//!
//! * `| |H_min| - |H_lin| | <= 1e-4 dB` wherever `|H_lin| >= -1 dB`
//!   ([`PASSBAND_TOLERANCE_DB`]) and `<= 0.01 dB` wherever `|H_lin| >= -100
//!   dB` ([`UPPER_TOLERANCE_DB`]);
//! * from `edge` up, `| |H_min| - |H_lin| |` is at least 25 dB under `A`
//!   ([`STOPBAND_ERROR_MARGIN_DB`]). An error that size moves any level at or
//!   above `-(A + 5)` dB by at most 0.83 dB;
//! * minimum phase. Up to [`ROOT_MAX_TAPS`] taps the zeros of the returned
//!   f64 kernel are computed, and every zero outside the unit circle must be
//!   a pseudozero of it to within `delta = 64 u N` (`u = 2^-53`,
//!   [`zero_tolerance`]): along the radial segment from it to the circle,
//!   `|B(zeta)| <= delta sum |b_k| |zeta|^-k`, i.e. changing every coefficient
//!   by at most `delta` relatively (a few ulps) moves it onto the circle
//!   (Mosier; Trefethen and Toh). That is as tight as an f64 kernel allows.
//!   Longer kernels are checked by the cepstral unwrapping and, in the tests,
//!   by winding counts on `|z| = e^{0.25/N}`.
//!
//! # Method
//!
//! Up to [`ROOT_MAX_TAPS`] taps, the `N - 1` zeros are found (Aberth-Ehrlich
//! from Newton-polygon starts, then polished by Newton-Aberth steps with the
//! polynomial in double-double, so each ends within a few ulps of an exact
//! zero even where it is ill-conditioned) and the ones outside the circle are
//! reflected exactly in the frequency domain, each an all-pass factor
//! `(conj(z) - e^-jw) / (1 - z e^-jw)`, on a `16 N`-point grid. What lands
//! past `N` taps measures the root error ([`MinimumPhase::tail`]).
//!
//! Longer kernels use a radially scaled complex cepstrum, where the reflection
//! is linear. `ln|H|` on the unit circle is singular for these kernels (zeros
//! *on* the circle), so it is evaluated on `|z| = rho = e^{R/N}` just outside,
//! in the annulus where `H` has no zero; the radius is adaptive
//! ([`contour_radii`], `R` from 1 to 2), the first whose result passes the
//! unwrap and magnitude checks being returned. Odd-length real zero pairs next
//! to `z = -1` sit closer to the circle than the contour and are reflected
//! exactly first (`reflect_nyquist_real_zeros`). Short kernels break the
//! contour's no-zero-inside assumption, so roots build them; the switch at
//! [`ROOT_MAX_TAPS`] leaves a margin over the largest length where the contour
//! failed. FFT length `L = next_power_of_two(8 N)`: at the 4,194,304-tap limit
//! a 33,554,432-point real FFT, about 6 s and 1.5 GiB for one radius.
//!
//! # Limits
//!
//! Above [`MAX_MINIMUM_PHASE_BETA`] the stopband (> 190 dB) approaches the
//! f64 floor of long kernels and the tolerances fail at the largest lengths.
//! Below [`MIN_MINIMUM_PHASE_BETA`] the zero geometry above does not hold. The
//! daemon rejects both.

mod cepstrum;
mod check;
mod intermediate;
mod roots;
mod work;

pub use intermediate::intermediate_phase;
pub use roots::{zero_tolerance, zeros};

use cepstrum::{by_cepstrum, reflect_nyquist_real_zeros, scaled_cepstrum};
use roots::by_roots;
use work::Work;

/// Contour radius in units of 1/N: the cepstrum is evaluated on
/// `|z| = e^{RADIUS_TAPS / N}`.
pub const RADIUS_TAPS: f64 = 2.0;

/// FFT length per kernel tap (rounded up to a power of two).
pub const FFT_LEN_PER_TAP: usize = 8;

/// Longest kernel designed (and checked) by polynomial rooting; longer ones
/// use the scaled cepstrum.
pub const ROOT_MAX_TAPS: usize = 1024;
/// Smallest Kaiser beta whose minimum-phase design is supported. Below it an
/// even-length kernel has a real zero pair around `z = -1` within about 2/N
/// of the unit circle, which the contour at [`RADIUS_TAPS`] cannot separate.
pub const MIN_MINIMUM_PHASE_BETA: f64 = 2.0;

/// Largest Kaiser beta whose minimum-phase design meets the contract at every
/// supported length (A = 190.2 dB; see the module docs, "Limits").
pub const MAX_MINIMUM_PHASE_BETA: f64 = 20.0;

/// Largest `| |H_min| - |H_lin| |` in dB where `|H_lin| >= -1 dB`.
pub const PASSBAND_TOLERANCE_DB: f64 = 1.0e-4;

/// Largest `| |H_min| - |H_lin| |` in dB where `|H_lin| >=`
/// [`UPPER_LEVEL_DB`].
pub const UPPER_TOLERANCE_DB: f64 = 0.01;

/// Level (dB re the DC gain) down to which [`UPPER_TOLERANCE_DB`] applies.
pub const UPPER_LEVEL_DB: f64 = -100.0;

/// From the stopband edge up, the absolute magnitude error stays this far
/// under the Kaiser stopband specification `A`.
pub const STOPBAND_ERROR_MARGIN_DB: f64 = 25.0;

/// Longest intermediate-phase kernel, relative to its linear twin. The
/// blended response is not finite: it rings on both sides of the linear and
/// minimum-phase supports. Cut where it meets the contract it needs about 1.2
/// to 2.2 times the linear length over the supported betas and lengths.
pub const INTERMEDIATE_MAX_GROWTH: f64 = 4.0;
/// From this length up the contour radius 1.5/N is tried first: radius 2/N
/// amplifies the f64 rounding of the cepstral solution by `e^2`, which at the
/// largest lengths and low ratios lifts the stopband error over its bound.
pub const LONG_CONTOUR_TAPS: usize = 1 << 19;

/// Contour radii (units of 1/N) tried in order until one passes the checks.
pub fn contour_radii(n: usize) -> &'static [f64] {
    if n >= LONG_CONTOUR_TAPS {
        &[1.5, RADIUS_TAPS, 1.0, 1.25]
    } else {
        &[RADIUS_TAPS, 1.5, 1.0]
    }
}
/// What the twin is checked against.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Contract {
    /// Kaiser beta of the linear design (sets `A`).
    pub kaiser_beta: f64,
    /// Where the absolute stopband error bound starts, in cycles per sample
    /// (`0.5` or more: nowhere).
    pub stopband_edge: f64,
}

impl Contract {
    /// Kaiser stopband specification `A = beta / 0.1102 + 8.7` dB.
    pub fn attenuation_db(&self) -> f64 {
        self.kaiser_beta / 0.1102 + 8.7
    }

    /// Bound on the absolute stopband error, dB re the DC gain.
    pub fn stopband_error_bound_db(&self) -> f64 {
        -(self.attenuation_db() + STOPBAND_ERROR_MARGIN_DB)
    }
}

/// How the twin was made.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Method {
    /// Polynomial roots, exact reflection, zeros of the result checked.
    Roots,
    /// Radially scaled complex cepstrum.
    Cepstrum,
}

/// Measured agreement of the twin with its contract.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Check {
    /// Largest `| |H_min| - |H_lin| |` in dB where `|H_lin| >= -1 dB`.
    pub passband_db: f64,
    /// The same where `|H_lin| >= -100 dB`.
    pub upper_db: f64,
    /// Largest absolute magnitude error from the stopband edge up, dB re the
    /// DC gain.
    pub stopband_error_db: f64,
    /// Root path: the largest zero radius of the returned kernel.
    pub max_zero_radius: Option<f64>,
    /// Root path: over the zeros outside the unit circle, the largest
    /// relative coefficient perturbation that moves one onto the circle, in
    /// units of [`zero_tolerance`] (at most 1).
    pub max_zero_excess: Option<f64>,
}

/// Result of [`minimum_phase`].
#[derive(Clone, Debug)]
pub struct MinimumPhase {
    /// The minimum-phase kernel, same length as the input.
    pub kernel: Vec<f64>,
    pub method: Method,
    /// FFT length used.
    pub fft_len: usize,
    /// Cepstrum: `alpha * N`, how far outside the unit circle (in units of
    /// 1/N) the cepstrum was evaluated. Roots: 0.
    pub radius_taps: f64,
    /// Cepstrum: largest unwrapped phase step between adjacent bins
    /// (radians). Roots: 0.
    pub max_phase_step: f64,
    /// Number of zeros reflected.
    pub reflected_zeros: usize,
    /// Energy past `N` taps relative to the kept taps (rms): truncation,
    /// aliasing and root-error residue.
    pub tail: f64,
    /// Cepstrum: bins at the f64 noise floor that were floored and
    /// phase-interpolated.
    pub floored_bins: usize,
    /// Always `true` for a result of [`minimum_phase`];
    /// [`minimum_phase_with`] sets it `false` when its checks fail.
    pub exact: bool,
    /// The contract check (`None` from [`minimum_phase_with`]).
    pub check: Option<Check>,
}

/// Why no minimum-phase twin was returned.
#[derive(Clone, Debug, PartialEq)]
pub enum MinimumPhaseError {
    /// The kernel has non-finite or all-zero coefficients.
    BadInput,
    /// The root finder did not converge.
    Roots { taps: usize },
    /// The cepstral phase could not be unwrapped unambiguously.
    Unwrap {
        taps: usize,
        max_phase_step: f64,
        residue: f64,
    },
    /// The root reflection left a residue past `N` taps.
    Residue { taps: usize, tail: f64 },
    /// A zero of the result is outside the unit circle by more than a
    /// relative coefficient change of `tolerance` can explain.
    ZeroOutside {
        taps: usize,
        radius: f64,
        tolerance: f64,
    },
    /// An intermediate-phase response does not fit in
    /// [`INTERMEDIATE_MAX_GROWTH`] times the linear twin's length.
    TooLong { taps: usize, needed: usize },
    /// The magnitude does not match within the contract.
    Magnitude {
        taps: usize,
        what: &'static str,
        value_db: f64,
        bound_db: f64,
    },
}

impl std::fmt::Display for MinimumPhaseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the minimum-phase filter could not be designed to tolerance: "
        )?;
        match self {
            Self::TooLong { taps, needed } => write!(
                f,
                "the intermediate-phase twin of {taps} taps needs {needed} taps, more than \
                 {INTERMEDIATE_MAX_GROWTH} times the linear length"
            ),
            Self::BadInput => write!(f, "the linear-phase kernel is zero or not finite"),
            Self::Roots { taps } => {
                write!(f, "the zeros of the {taps}-tap kernel did not converge")
            }
            Self::Unwrap {
                taps,
                max_phase_step,
                residue,
            } => write!(
                f,
                "the phase of the {taps}-tap kernel is ambiguous (step {max_phase_step:.3} rad, \
                 residue {residue:.3} rad)"
            ),
            Self::Residue { taps, tail } => {
                write!(f, "the {taps}-tap reflection left a residue of {tail:.2e}")
            }
            Self::ZeroOutside {
                taps,
                radius,
                tolerance,
            } => write!(
                f,
                "a zero of the {taps}-tap result is at radius {radius:.12}, outside the unit \
                 circle by more than a relative coefficient change of {tolerance:.1e}"
            ),
            Self::Magnitude {
                taps,
                what,
                value_db,
                bound_db,
            } => write!(
                f,
                "the {taps}-tap result misses its magnitude by {value_db:.3e} dB {what} \
                 (bound {bound_db:.3e} dB)"
            ),
        }
    }
}

impl std::error::Error for MinimumPhaseError {}

/// First contour `alpha` for an `n`-tap kernel on the cepstral path.
pub fn alpha_for(n: usize) -> f64 {
    contour_radii(n)[0] / n.max(1) as f64
}

/// Cepstral FFT length for an `n`-tap kernel: `next_power_of_two(8 n)`.
pub fn fft_len_for(n: usize) -> usize {
    n.saturating_mul(FFT_LEN_PER_TAP)
        .next_power_of_two()
        .max(64)
}
/// Minimum-phase twin of `h`, checked against `contract` (see the module
/// docs).
pub fn minimum_phase(h: &[f64], contract: &Contract) -> Result<MinimumPhase, MinimumPhaseError> {
    let n = h.len();
    if h.iter().any(|x| !x.is_finite()) || h.iter().all(|&x| x == 0.0) {
        return Err(MinimumPhaseError::BadInput);
    }
    if n <= 1 {
        return Ok(MinimumPhase {
            kernel: h.to_vec(),
            method: Method::Roots,
            fft_len: 0,
            radius_taps: 0.0,
            max_phase_step: 0.0,
            reflected_zeros: 0,
            tail: 0.0,
            floored_bins: 0,
            exact: true,
            check: None,
        });
    }
    if n <= ROOT_MAX_TAPS {
        by_roots(h, contract)
    } else {
        by_cepstrum(h, contract)
    }
}

/// The root method at any length (`O(N^2)` time; [`minimum_phase`] uses it
/// up to [`ROOT_MAX_TAPS`] taps), for tests and experiments.
pub fn minimum_phase_by_roots(
    h: &[f64],
    contract: &Contract,
) -> Result<MinimumPhase, MinimumPhaseError> {
    if h.iter().any(|x| !x.is_finite()) || h.iter().all(|&x| x == 0.0) {
        return Err(MinimumPhaseError::BadInput);
    }
    by_roots(h, contract)
}

/// Scaled cepstrum with an explicit FFT length and contour radius
/// (`radius_taps = alpha * N`) and no contract check, for experiments.
/// `exact` is `false` (and `kernel` the input) when the unwrap fails.
pub fn minimum_phase_with(h: &[f64], fft_len: usize, radius_taps: f64) -> MinimumPhase {
    let n = h.len();
    assert!(fft_len >= 2 * n && fft_len.is_multiple_of(2));
    let alpha = radius_taps / n as f64;
    let mut h = h.to_vec();
    let deflated = reflect_nyquist_real_zeros(&mut h, alpha.exp());
    let mut work = Work::new(fft_len);
    match scaled_cepstrum(&h, alpha, &mut work) {
        Ok(mut result) => {
            result.reflected_zeros += deflated;
            result
        }
        Err(_) => MinimumPhase {
            kernel: h,
            method: Method::Cepstrum,
            fft_len,
            radius_taps,
            max_phase_step: f64::NAN,
            reflected_zeros: 0,
            tail: f64::NAN,
            floored_bins: 0,
            exact: false,
            check: None,
        },
    }
}
