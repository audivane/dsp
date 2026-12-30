//! Where an upsampler kernel's cutoff goes and how long the kernel must be:
//! the [`CutoffMode::NyquistStop`] calibration, the Gaussian transition and
//! the band designs.

#[cfg(doc)]
use audivane_protocol::CutoffMode;
use audivane_protocol::{BandSpec, WindowKind};
use std::f64::consts::PI;

use crate::math::window::kaiser_beta_for_attenuation;

/// Smallest cutoff (fraction of the source Nyquist) a
/// [`CutoffMode::NyquistStop`] design may use. Below it the transition would
/// eat more than half the source band; such designs are rejected
/// ([`nyquist_stop_check`]).
pub const NYQUIST_STOP_MIN_CUTOFF: f64 = 0.5;

/// Kaiser beta range over which [`CutoffMode::NyquistStop`] is calibrated.
/// Below 5 (A < 54 dB) Kaiser's transition estimate falls apart for short
/// filters (up to 0.8 dB over the target at beta 2.75); above 24 the target
/// (> 226 dB) is under the f64 rounding floor of long kernels.
pub const NYQUIST_STOP_BETA_RANGE: (f64, f64) = (5.0, 24.0);

/// Growth of the safety factor with the relative transition width (short
/// filters, see [`nyquist_stop_cutoff`]).
const NYQUIST_STOP_SHORT_GAIN: f64 = 0.7;

/// Stopband attenuation targeted by a Kaiser window of `beta` (Kaiser's
/// formula inverted): the level [`CutoffMode::NyquistStop`] guarantees at and
/// above the source Nyquist, and the stopband the response summary checks.
pub fn kaiser_attenuation_db(beta: f64) -> f64 {
    beta / 0.1102 + 8.7
}

/// Safety factor on Kaiser's half transition width for long filters: the
/// upper envelope of the measured minimum, plus 0.02.
///
/// The measured minimum (linear phase,
/// dense peak search) is a sawtooth in beta between 1.00 and 1.284:
/// Kaiser's `A(beta)` is a straight-line fit to the true sidelobe level, and
/// each tooth starts where another sidelobe becomes the one that lands on
/// Nyquist. The fit overstates the attenuation more and more above beta 18,
/// so the teeth rise by ~0.024 per unit of beta; the envelope is
/// `max(1.19, 1.21 + 0.03 (beta - 20))`.
fn nyquist_stop_k(beta: f64) -> f64 {
    (1.21 + 0.03 * (beta - 20.0)).max(1.19)
}

/// Why a [`CutoffMode::NyquistStop`] design cannot keep its promise.
#[derive(Clone, Debug, PartialEq)]
pub enum NyquistStopError {
    /// Kaiser beta outside [`NYQUIST_STOP_BETA_RANGE`].
    Beta(f64),
    /// The kernel is shorter than the calibrated range for the ratio: the
    /// cutoff formula would need to go below [`NYQUIST_STOP_MIN_CUTOFF`] to
    /// promise the stopband at the source Nyquist. That is a limit of the
    /// calibration, not a proof that no shorter filter can reach it (1253
    /// taps, x32, beta 20 meets `-A` at cutoff 0.5, one tap under the limit).
    TooShort {
        taps: usize,
        min_taps: usize,
        ratio: usize,
    },
}

impl std::fmt::Display for NyquistStopError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (lo, hi) = NYQUIST_STOP_BETA_RANGE;
        match self {
            Self::Beta(beta) => write!(
                f,
                "stop at Nyquist needs a Kaiser beta between {lo} and {hi} (got {beta})"
            ),
            Self::TooShort {
                taps,
                min_taps,
                ratio,
            } => write!(
                f,
                "stop at Nyquist is only guaranteed from {min_taps} taps at x{ratio} with this beta \
                 (got {taps}): below that the calibrated cutoff formula cannot promise the stopband \
                 at the source Nyquist"
            ),
        }
    }
}

/// Relative cutoff shift per unit `k`: Kaiser's half transition width as a
/// fraction of the source Nyquist.
fn kaiser_half_width(taps: usize, ratio: f64, beta: f64) -> f64 {
    ratio * (kaiser_attenuation_db(beta) - 7.95).max(0.0) / (14.36 * (taps.max(2) - 1) as f64)
}

/// Unclamped [`CutoffMode::NyquistStop`] cutoff (see [`nyquist_stop_cutoff`]).
fn nyquist_stop_raw(taps: usize, ratio: usize, beta: f64) -> f64 {
    let y = nyquist_stop_k(beta) * kaiser_half_width(taps, ratio as f64, beta);
    1.0 - y * (1.0 + NYQUIST_STOP_SHORT_GAIN * y)
}

/// Largest `k * X` with `k X (1 + g k X) <= 1 - NYQUIST_STOP_MIN_CUTOFF`.
fn nyquist_stop_max_y() -> f64 {
    let g = NYQUIST_STOP_SHORT_GAIN;
    let t = 1.0 - NYQUIST_STOP_MIN_CUTOFF;
    ((1.0 + 4.0 * g * t).sqrt() - 1.0) / (2.0 * g)
}

/// Fewest taps for which [`CutoffMode::NyquistStop`] is feasible at `ratio`
/// and `beta`. Returns `None` outside [`NYQUIST_STOP_BETA_RANGE`] and
/// `Some(1)` at ratios of one or less with a valid beta.
pub fn nyquist_stop_min_taps(ratio: usize, beta: f64) -> Option<usize> {
    let (lo, hi) = NYQUIST_STOP_BETA_RANGE;
    if !(lo..=hi).contains(&beta) {
        return None;
    }
    if ratio <= 1 {
        return Some(1);
    }
    let need = nyquist_stop_k(beta) * (ratio as f64) * (kaiser_attenuation_db(beta) - 7.95)
        / (14.36 * nyquist_stop_max_y());
    let mut taps = (need.floor() as usize + 1).max(2);
    while taps > 2 && nyquist_stop_raw(taps - 1, ratio, beta) >= NYQUIST_STOP_MIN_CUTOFF {
        taps -= 1;
    }
    while nyquist_stop_raw(taps, ratio, beta) < NYQUIST_STOP_MIN_CUTOFF {
        taps += 1;
    }
    Some(taps)
}

/// The [`CutoffMode::NyquistStop`] cutoff, or why the design is infeasible.
pub fn nyquist_stop_check(taps: usize, ratio: usize, beta: f64) -> Result<f64, NyquistStopError> {
    if ratio <= 1 {
        return Ok(1.0);
    }
    let (lo, hi) = NYQUIST_STOP_BETA_RANGE;
    if !(lo..=hi).contains(&beta) {
        return Err(NyquistStopError::Beta(beta));
    }
    let cutoff = nyquist_stop_raw(taps, ratio, beta);
    if taps < 2 || cutoff < NYQUIST_STOP_MIN_CUTOFF {
        return Err(NyquistStopError::TooShort {
            taps,
            min_taps: nyquist_stop_min_taps(ratio, beta).unwrap_or(usize::MAX),
            ratio,
        });
    }
    Ok(cutoff.min(1.0))
}

/// Cutoff fraction (of the source Nyquist) that puts the Kaiser stopband
/// edge at the source Nyquist, so every frequency from the source Nyquist to
/// the output Nyquist is at or below `-A` dB, `A = kaiser_attenuation_db`.
///
/// Kaiser's transition-width estimate for an `N`-tap window at output rate
/// `f_out` is `df = (A - 7.95) / (14.36 (N - 1)) * f_out`. Moving the cutoff
/// `k df / 2` below the source Nyquist `f_out / (2 ratio)` gives the relative
/// shift `y = k X`, `X = ratio (A - 7.95) / (14.36 (N - 1))`. Kaiser's
/// estimate is empirical, so `k` is calibrated against the actual designs:
/// `nyquist_stop_k` for long filters, and a growth with the shift itself for
/// short ones (where the band edges at `+-f_c` start to interact):
///
/// `cutoff = 1 - y (1 + 0.7 y)`, `y = k(beta) X`.
///
/// The 0.7 bounds the measured short-filter excess over the whole feasible
/// domain (cutoff >= 0.5, taps from the feasibility edge up, ratios 2..=32),
/// verified with dense peak searches over the whole range from the source to
/// the output Nyquist (worst peak 0.150 dB
/// under `-A`).
///
/// Designs outside the calibrated domain (see [`nyquist_stop_check`]) are
/// rejected by the daemon; here they clamp to [`NYQUIST_STOP_MIN_CUTOFF`],
/// which keeps a usable passband but not the attenuation promise.
pub fn nyquist_stop_cutoff(taps: usize, ratio: usize, kaiser_beta: f64) -> f64 {
    if ratio <= 1 {
        return 1.0;
    }
    if taps <= 1 {
        return NYQUIST_STOP_MIN_CUTOFF;
    }
    let beta = kaiser_beta.clamp(NYQUIST_STOP_BETA_RANGE.0, NYQUIST_STOP_BETA_RANGE.1);
    nyquist_stop_raw(taps, ratio, beta).clamp(NYQUIST_STOP_MIN_CUTOFF, 1.0)
}

/// Safety factor on the Gaussian window's analytic half transition.
const GAUSSIAN_HALF_WIDTH_K: f64 = 1.02;

/// Distance from the cutoff to where a Gaussian-windowed sinc of `taps`
/// taps reaches `-a_db` dB (stopband side; the passband side is symmetric),
/// as a fraction of the source Nyquist.
///
/// A Gaussian-windowed sinc is the ideal low-pass convolved with a Gaussian
/// of standard deviation `sigma_f = 1 / (2 pi sigma)` cycles per sample
/// (`sigma` the window's, in taps), so its transition is
/// `erfc((f - f_c) / (sqrt 2 sigma_f)) / 2`, which falls to `delta =
/// 10^{-A/20}` at `f - f_c = sqrt 2 sigma_f erfcinv(2 delta)`. The window's
/// truncation sits [`crate::math::window::GAUSSIAN_EDGE_MARGIN_DB`] under `-A`.
/// Times `GAUSSIAN_HALF_WIDTH_K`.
pub fn gaussian_half_width(taps: usize, ratio: usize, a_db: f64) -> f64 {
    gaussian_half_width_exact(taps, ratio as f64, a_db)
}

fn gaussian_half_width_exact(taps: usize, ratio: f64, a_db: f64) -> f64 {
    let sigma = crate::math::window::gaussian_sigma(taps.max(2), a_db);
    let delta = 10.0_f64.powf(-a_db / 20.0);
    let x_cycles =
        std::f64::consts::SQRT_2 * crate::math::window::erfc_inv(2.0 * delta) / (2.0 * PI * sigma);
    GAUSSIAN_HALF_WIDTH_K * x_cycles * 2.0 * ratio
}

/// Calibrated half transition (fraction of the source Nyquist) of `window`:
/// the distance from the cutoff to the stopband edge at `-A`, `A =
/// kaiser_attenuation_db(beta)`, and from the passband edge to the cutoff.
///
/// Tukey has no calibrated transition: it uses Kaiser's formula, and the
/// daemon only accepts it in fraction mode with linear phase.
pub fn half_transition(window: WindowKind, taps: usize, ratio: usize, beta: f64) -> f64 {
    half_transition_exact(window, taps, ratio as f64, beta)
}

pub(crate) fn half_transition_exact(window: WindowKind, taps: usize, ratio: f64, beta: f64) -> f64 {
    match window {
        WindowKind::Kaiser | WindowKind::Tukey => {
            let y = nyquist_stop_k(beta) * kaiser_half_width(taps, ratio, beta);
            y * (1.0 + NYQUIST_STOP_SHORT_GAIN * y)
        }
        WindowKind::Gaussian => gaussian_half_width_exact(taps, ratio, kaiser_attenuation_db(beta)),
    }
}

/// [`nyquist_stop_cutoff`] for any window (Kaiser: the same function).
pub fn nyquist_stop_cutoff_for(window: WindowKind, taps: usize, ratio: usize, beta: f64) -> f64 {
    match window {
        WindowKind::Kaiser | WindowKind::Tukey => nyquist_stop_cutoff(taps, ratio, beta),
        WindowKind::Gaussian => {
            if ratio <= 1 {
                return 1.0;
            }
            let beta = beta.clamp(NYQUIST_STOP_BETA_RANGE.0, NYQUIST_STOP_BETA_RANGE.1);
            (1.0 - half_transition(window, taps, ratio, beta)).clamp(NYQUIST_STOP_MIN_CUTOFF, 1.0)
        }
    }
}

/// Largest probe length [`min_taps_for_half_width`] tests before giving up:
/// `1 << 40` on 64-bit, unchanged from the original cap, and `1 << 30` on
/// 32-bit targets where a shift of 40 does not fit.
const PROBE_CAP: usize = match 1usize.checked_shl(if usize::BITS >= 64 { 40 } else { 30 }) {
    Some(cap) => cap,
    None => usize::MAX,
};

/// Fewest taps (at least 2) whose half transition fits in `w` (fraction of
/// the source Nyquist), by doubling and bisection: `half_transition` falls
/// with the length.
fn min_taps_for_half_width(window: WindowKind, ratio: f64, beta: f64, w: f64) -> usize {
    let fits = |taps: usize| half_transition_exact(window, taps, ratio, beta) <= w;
    if fits(2) {
        return 2;
    }
    let mut hi = 4usize;
    while !fits(hi) {
        if hi >= PROBE_CAP {
            return usize::MAX;
        }
        let Some(next) = hi.checked_mul(2) else {
            return usize::MAX;
        };
        hi = next;
    }
    let mut lo = hi / 2;
    while hi - lo > 1 {
        let mid = lo + (hi - lo) / 2;
        if fits(mid) {
            hi = mid;
        } else {
            lo = mid;
        }
    }
    hi
}

/// [`nyquist_stop_min_taps`] for any window.
pub fn nyquist_stop_min_taps_for(window: WindowKind, ratio: usize, beta: f64) -> Option<usize> {
    if window == WindowKind::Kaiser {
        return nyquist_stop_min_taps(ratio, beta);
    }
    let (lo, hi) = NYQUIST_STOP_BETA_RANGE;
    if !(lo..=hi).contains(&beta) {
        return None;
    }
    if ratio <= 1 {
        return Some(1);
    }
    Some(min_taps_for_half_width(
        window,
        ratio as f64,
        beta,
        1.0 - NYQUIST_STOP_MIN_CUTOFF,
    ))
}

/// [`nyquist_stop_check`] for any window.
pub fn nyquist_stop_check_for(
    window: WindowKind,
    taps: usize,
    ratio: usize,
    beta: f64,
) -> Result<f64, NyquistStopError> {
    if window == WindowKind::Kaiser || ratio <= 1 {
        return nyquist_stop_check(taps, ratio, beta);
    }
    let (lo, hi) = NYQUIST_STOP_BETA_RANGE;
    if !(lo..=hi).contains(&beta) {
        return Err(NyquistStopError::Beta(beta));
    }
    let cutoff = 1.0 - half_transition(window, taps, ratio, beta);
    if taps < 2 || cutoff < NYQUIST_STOP_MIN_CUTOFF {
        return Err(NyquistStopError::TooShort {
            taps,
            min_taps: nyquist_stop_min_taps_for(window, ratio, beta).unwrap_or(usize::MAX),
            ratio,
        });
    }
    Ok(cutoff.min(1.0))
}

/// Attenuation range of [`CutoffMode::Band`] designs (dB): the Kaiser beta
/// range over which the transition-width calibration of
/// [`nyquist_stop_cutoff`] holds ([`NYQUIST_STOP_BETA_RANGE`], 54.1 to
/// 226.5 dB), rounded inwards.
pub const BAND_ATTENUATION_RANGE_DB: (f64, f64) = (55.0, 225.0);

/// Smallest passband end of a [`CutoffMode::Band`] design given as a
/// fraction of the source Nyquist. An absolute passband end resolved at a
/// high source rate may sit lower, as long as the half transition stays in
/// the calibrated domain (at most 0.5).
pub const BAND_MIN_PASSBAND_END: f64 = 0.5;

/// Extra depth (dB) a band-length design ([`band_length_design_for`])
/// takes under a passband end of [`BAND_MIN_PASSBAND_END`] (only a resolved
/// passband end in Hz gets there). The transition is then wide enough that
/// a Kaiser design's passband ripples more than its stopband's relative
/// error, by up to 2.67 times at the widest; 10 dB (3.16 times) covers the
/// whole range.
pub const BAND_WIDE_PASSBAND_MARGIN_DB: f64 = 10.0;

/// Largest half transition a band-length design keeps under a 0.5
/// passband end when [`BAND_WIDE_PASSBAND_MARGIN_DB`] does not fit under
/// the depth limit (above 215 dB): the passband end is raised to the
/// stopband start minus twice this (at most 1.0), so the kernel is longer
/// and the passband still flat to (past) the requested end.
pub const BAND_WIDE_CAPPED_HALF_WIDTH: f64 = 0.2;

/// Largest stopband start of a [`CutoffMode::Band`] design (fraction of the
/// source Nyquist). Past 1.0 images of the top of the band leak through.
pub const BAND_MAX_STOPBAND_START: f64 = 1.5;

/// Why a [`CutoffMode::Band`] specification cannot be designed.
#[derive(Clone, Debug, PartialEq)]
pub enum BandError {
    /// An edge is out of range or the passband ends at or after the
    /// stopband start.
    Edges {
        passband_end: f64,
        stopband_start: f64,
    },
    /// An absolute passband end (Hz), which needs the source rate to
    /// become a fraction of the Nyquist: the design paths resolve it
    /// ([`crate::upsampling::design::band_passband_end`]) before the band is designed.
    Hertz(f64),
    /// Attenuation outside [`BAND_ATTENUATION_RANGE_DB`].
    Attenuation(f64),
    Automatic(String),
    Length,
}

impl std::fmt::Display for BandError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Length => write!(f, "band transition needs an unrepresentable kernel length"),
            Self::Automatic(reason) => write!(f, "automatic taps: {reason}"),
            Self::Hertz(hz) => write!(
                f,
                "the passband end ({hz} Hz) is a frequency, not a fraction of the Nyquist: it is \
                 resolved at the source rate before the band is designed"
            ),
            Self::Edges {
                passband_end,
                stopband_start,
            } => write!(
                f,
                "band edges need {BAND_MIN_PASSBAND_END} <= passband end ({passband_end}) <= 1 \
                 and passband end < stopband start ({stopband_start}) <= \
                 {BAND_MAX_STOPBAND_START} (fractions of the source Nyquist)"
            ),
            Self::Attenuation(a) => {
                let (lo, hi) = BAND_ATTENUATION_RANGE_DB;
                write!(
                    f,
                    "band attenuation must be between {lo} and {hi} dB (got {a})"
                )
            }
        }
    }
}

/// Taps, Kaiser beta and cutoff of a [`CutoffMode::Band`] design at `ratio`.
///
/// Beta comes from the attenuation (Kaiser's formula), the
/// cutoff sits midway between the edges, and the length is the shortest whose
/// calibrated half transition `y (1 + 0.7 y)` ([`nyquist_stop_cutoff`]) fits
/// in half the gap between the edges. A windowed sinc's transition is
/// symmetric about the cutoff, so the same margin that puts the stopband
/// edge at or under `-A` dB keeps the passband edge within the same relative
/// error of 0 dB. The length grows with the ratio, so the kernel lasts the
/// same time at every ratio.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BandDesign {
    pub taps: usize,
    pub kaiser_beta: f64,
    pub cutoff: f64,
}

/// The Kaiser [`band_length_design_for`].
pub fn band_design(spec: &BandSpec, ratio: usize) -> Result<BandDesign, BandError> {
    band_length_design_for(WindowKind::Kaiser, spec, ratio)
}

/// The design of a band length ([`band_design_for`]), kept to the band's
/// promise in its passband under a 0.5 passband end: designed
/// [`BAND_WIDE_PASSBAND_MARGIN_DB`] deeper, or, where that would pass the
/// top of [`BAND_ATTENUATION_RANGE_DB`] (above 215 dB), at the top with its
/// transition narrowed to [`BAND_WIDE_CAPPED_HALF_WIDTH`]. From 0.5 up it
/// is [`band_design_for`] itself. An automatic length measures both bands
/// and takes [`band_design_for`] as its estimate.
pub fn band_length_design_for(
    window: WindowKind,
    spec: &BandSpec,
    ratio: usize,
) -> Result<BandDesign, BandError> {
    band_length_design_exact(window, spec, ratio as f64)
}

pub(crate) fn band_length_design_exact(
    window: WindowKind,
    spec: &BandSpec,
    ratio: f64,
) -> Result<BandDesign, BandError> {
    // The band as given is validated (edges and depth) first.
    let plain = band_design_exact(window, spec, ratio)?;
    if spec.passband_end >= BAND_MIN_PASSBAND_END {
        return Ok(plain);
    }
    let hi = BAND_ATTENUATION_RANGE_DB.1;
    let deeper = spec.attenuation_db + BAND_WIDE_PASSBAND_MARGIN_DB;
    let wide = if deeper <= hi {
        BandSpec {
            attenuation_db: deeper,
            ..*spec
        }
    } else {
        BandSpec {
            attenuation_db: hi,
            // At most the Nyquist (a stopband start above 1.4 keeps a
            // little more than the capped half width).
            passband_end: spec
                .passband_end
                .max((spec.stopband_start - 2.0 * BAND_WIDE_CAPPED_HALF_WIDTH).min(1.0)),
            ..*spec
        }
    };
    band_design_exact(window, &wide, ratio)
}

/// [`band_design`] for any window. The Gaussian window's length comes from
/// its analytic transition ([`gaussian_half_width`]).
pub fn band_design_for(
    window: WindowKind,
    spec: &BandSpec,
    ratio: usize,
) -> Result<BandDesign, BandError> {
    band_design_exact(window, spec, ratio as f64)
}

fn band_design_exact(
    window: WindowKind,
    spec: &BandSpec,
    ratio: f64,
) -> Result<BandDesign, BandError> {
    let (pe, se, a) = (spec.passband_end, spec.stopband_start, spec.attenuation_db);
    if let Some(hz) = spec.passband_end_hz {
        return Err(BandError::Hertz(hz));
    }
    // A passband end under `BAND_MIN_PASSBAND_END` only comes from an
    // absolute one resolved at a high source rate (the field bounds keep a
    // fraction at or above it); the length stays calibrated while the half
    // transition is at most 0.5.
    if !(pe.is_finite() && se.is_finite())
        || pe <= 0.0
        || (pe < BAND_MIN_PASSBAND_END && se - pe > 1.0)
        || pe > 1.0
        || se <= pe
        || se > BAND_MAX_STOPBAND_START
    {
        return Err(BandError::Edges {
            passband_end: pe,
            stopband_start: se,
        });
    }
    let (lo, hi) = BAND_ATTENUATION_RANGE_DB;
    if !(a.is_finite() && (lo..=hi).contains(&a)) {
        return Err(BandError::Attenuation(a));
    }
    let beta = kaiser_beta_for_attenuation(a);
    let cutoff = 0.5 * (pe + se);
    if ratio <= 1.0 {
        return Ok(BandDesign {
            taps: 1,
            kaiser_beta: beta,
            cutoff,
        });
    }
    let w = 0.5 * (se - pe);
    if window == WindowKind::Gaussian {
        return Ok(BandDesign {
            taps: min_taps_for_half_width(window, ratio, beta, w),
            kaiser_beta: beta,
            cutoff,
        });
    }
    // Largest y with y (1 + g y) <= half gap.
    let g = NYQUIST_STOP_SHORT_GAIN;
    let y_max = ((1.0 + 4.0 * g * w).sqrt() - 1.0) / (2.0 * g);
    let fits = |taps: usize| {
        let y = nyquist_stop_k(beta) * kaiser_half_width(taps, ratio, beta);
        y * (1.0 + g * y) <= w
    };
    let need =
        nyquist_stop_k(beta) * ratio * (kaiser_attenuation_db(beta) - 7.95) / (14.36 * y_max);
    if !need.is_finite() || need >= (usize::MAX - 1) as f64 {
        return Err(BandError::Length);
    }
    let mut taps = (need.ceil() as usize + 1).max(2);
    while taps > 2 && fits(taps - 1) {
        taps -= 1;
    }
    while !fits(taps) {
        taps += 1;
    }
    Ok(BandDesign {
        taps,
        kaiser_beta: beta,
        cutoff,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_cap_is_width_safe_and_stops_at_the_boundary() {
        let expected = if usize::BITS >= 64 { 1 << 40 } else { 1 << 30 };
        assert_eq!(PROBE_CAP, expected);
        // No half transition fits a negative width: the doubling probe must
        // reach the cap and give up there instead of shifting or wrapping.
        for window in [WindowKind::Kaiser, WindowKind::Gaussian] {
            assert_eq!(
                min_taps_for_half_width(window, 1.0, 14.0, -1.0),
                usize::MAX,
                "{window:?}"
            );
        }
        // Below the cap, the probe still bisects to a finite length.
        let taps = min_taps_for_half_width(WindowKind::Kaiser, 1.0, 14.0, 0.1);
        assert!(taps > 2 && taps < PROBE_CAP, "{taps}");
        assert!(half_transition_exact(WindowKind::Kaiser, taps, 1.0, 14.0) <= 0.1);
    }
}
