//! The log bins of a report and the tonal readings of an FFT frame.

use super::grid::{BINS_PER_OCTAVE, DB_FLOOR, F_MIN_HZ, spectrum_bin_centre_hz};

/// Equivalent noise bandwidth of a periodic Hann window, in FFT bins.
pub(crate) const HANN_ENBW: f64 = 1.5;

/// Integral of the unit hat function `max(0, 1 - |x|)` from -inf to `x`.
fn hat_cdf(x: f64) -> f64 {
    if x <= -1.0 {
        0.0
    } else if x < 0.0 {
        0.5 * (x + 1.0) * (x + 1.0)
    } else if x < 1.0 {
        1.0 - 0.5 * (1.0 - x) * (1.0 - x)
    } else {
        1.0
    }
}

/// How one log bin is read from one FFT resolution.
#[derive(Clone, Debug)]
pub(crate) struct LogBand {
    /// Index into the published log grid.
    pub(crate) index: usize,
    /// `(fft bin, weight)`: the integral over the band of the hat function
    /// centred on that FFT bin, in FFT-bin units. Summing `power * weight`
    /// integrates the linearly interpolated power density over the band, so
    /// bands narrower than one FFT bin still vary smoothly with frequency
    /// instead of repeating the same bin.
    pub(crate) weights: Vec<(usize, f64)>,
}

/// Log bin `index` spanning `lo_hz..hi_hz`, read from an FFT of `bin_hz`
/// per bin whose last bin is `max_bin`.
pub(crate) fn log_band(
    index: usize,
    lo_hz: f64,
    hi_hz: f64,
    bin_hz: f64,
    max_bin: usize,
) -> LogBand {
    let xa = lo_hz / bin_hz;
    let xb = (hi_hz / bin_hz).max(xa);
    let first = (xa.floor() as isize - 1).max(0) as usize;
    let last = ((xb.ceil() as usize) + 1).min(max_bin);
    let weights = (first..=last)
        .filter_map(|k| {
            let w = hat_cdf(xb - k as f64) - hat_cdf(xa - k as f64);
            (w > 0.0).then_some((k, w))
        })
        .collect();
    LogBand { index, weights }
}

/// The log bins `indices` for one FFT size at `rate`. `max_width_hz` keeps
/// only the bands narrower than that (used to give the long FFT only the
/// low band); `None` serves every one.
pub(super) fn log_bands(
    rate: u32,
    size: usize,
    indices: std::ops::Range<usize>,
    max_width_hz: Option<f64>,
) -> Vec<LogBand> {
    let nyquist = f64::from(rate) / 2.0;
    let bin_hz = f64::from(rate) / size as f64;
    let max_bin = size / 2;
    let half = 2.0_f64.powf(0.5 / f64::from(BINS_PER_OCTAVE));
    let mut out = Vec::new();
    for index in indices {
        let centre = spectrum_bin_centre_hz(index);
        let lo_hz = centre / half;
        let hi_hz = (centre * half).min(nyquist);
        if let Some(max_width_hz) = max_width_hz
            && hi_hz - lo_hz >= max_width_hz
        {
            continue;
        }
        out.push(log_band(index, lo_hz, hi_hz, bin_hz, max_bin));
    }
    out
}

/// The tonal readings of [`Resolution::find_tonal_peaks`](super::resolution::Resolution::find_tonal_peaks) from `power`
/// (`bin_hz` per bin) into `tonal`, one per band (`slot_of` maps a log-grid
/// index to its band).
pub(crate) fn tonal_peaks(
    power: &[f64],
    bin_hz: f64,
    slot_of: &[Option<usize>],
    tonal: &mut [f64],
) {
    tonal_peaks_in(power, 0..power.len(), bin_hz, slot_of, tonal);
}

/// [`tonal_peaks`] for the peaks at the FFT bins `bins` only (those that
/// can land in a band; the rest would be looked up and dropped).
pub(super) fn tonal_peaks_in(
    power: &[f64],
    bins: std::ops::Range<usize>,
    bin_hz: f64,
    slot_of: &[Option<usize>],
    tonal: &mut [f64],
) {
    tonal.fill(0.0);
    let steps = f64::from(BINS_PER_OCTAVE);
    for k in bins.start.max(1)..bins.end.min(power.len().saturating_sub(1)) {
        let Some((delta, level)) = interpolated_peak(power, k) else {
            continue;
        };
        if !is_coherent_tone(power, k, level) {
            continue;
        }
        let freq = (k as f64 + delta) * bin_hz;
        if freq <= 0.0 {
            continue;
        }
        let index = (steps * (freq / F_MIN_HZ).log2()).round();
        if index < 0.0 || index >= slot_of.len() as f64 {
            continue;
        }
        if let Some(slot) = slot_of[index as usize]
            && level > tonal[slot]
        {
            tonal[slot] = level;
        }
    }
}

/// Minimum ratio between an interpolated spectral peak and the median power in
/// the surrounding wing bins (`±3..=±8`, outside the Hann main lobe) to treat
/// the peak as a coherent sinusoid rather than a random noise maximum.
/// (+12 dB; for a pure Hann-windowed sine the ratio exceeds +30 dB.)
const TONAL_PROMINENCE_RATIO: f64 = 16.0;

pub(super) fn is_coherent_tone(power: &[f64], peak: usize, level: f64) -> bool {
    let mut wings = [0.0_f64; 12];
    let mut n = 0usize;
    if peak >= 4 {
        let lo = peak.saturating_sub(8).max(1);
        let hi = peak - 3;
        for &p in &power[lo..=hi] {
            wings[n] = p;
            n += 1;
        }
    }
    if peak + 3 < power.len() {
        let lo = peak + 3;
        let hi = (peak + 8).min(power.len() - 1);
        for &p in &power[lo..=hi] {
            wings[n] = p;
            n += 1;
        }
    }
    if n == 0 {
        return false;
    }
    wings[..n].sort_by(f64::total_cmp);
    let median_bg = if n.is_multiple_of(2) {
        0.5 * (wings[n / 2 - 1] + wings[n / 2])
    } else {
        wings[n / 2]
    };
    level >= TONAL_PROMINENCE_RATIO * median_bg
}

/// Band power of one log band from a power spectrum (0 dB = full-scale sine):
/// the linearly interpolated power density integrated over the band, divided by
/// the Hann equivalent noise bandwidth. That is the signal power inside the
/// band (a full-scale sine whose main lobe fits reads 0 dB, broadband noise
/// reads its power there), so it does not depend on the FFT size and the short
/// and long resolutions agree. Linear interpolation never exceeds the larger of
/// its two neighbours, so it cannot invent a peak.
pub(crate) fn band_power(power: &[f64], band: &LogBand) -> f64 {
    band.weights.iter().map(|&(k, w)| power[k] * w).sum::<f64>() / HANN_ENBW
}

/// Parabolic (log-power) interpolation around `peak`, but only when `peak` is a
/// genuine local maximum of the FFT power spectrum: the fitted vertex has to
/// stay inside ±0.5 FFT bins and its amplitude has to be plausible next to the
/// neighbours. A bin on the shoulder of a peak living outside the log bin is
/// not a local maximum; fitting it would invent a level far above the real
/// signal. Returns the vertex offset in bins and its power.
fn interpolated_peak(power: &[f64], peak: usize) -> Option<(f64, f64)> {
    if peak == 0 || peak + 1 >= power.len() {
        return None;
    }
    let p0 = power[peak - 1];
    let p1 = power[peak];
    let p2 = power[peak + 1];
    // A genuine local maximum, including the two equal central bins of a
    // tone exactly halfway between bins.
    let local_max = p1 >= p0 && p1 >= p2 && (p1 > p0 || p1 > p2);
    if !local_max {
        return None;
    }
    let p0 = p0.max(1.0e-30);
    let p1 = p1.max(1.0e-30);
    let p2 = p2.max(1.0e-30);
    let (l0, l1, l2) = (p0.ln(), p1.ln(), p2.ln());
    let den = l0 - 2.0 * l1 + l2;
    if den >= -1.0e-12 {
        return None;
    }
    let delta = 0.5 * (l0 - l2) / den;
    if !(-0.5..=0.5).contains(&delta) {
        return None;
    }
    let power = (l1 - 0.25 * (l0 - l2) * delta).exp();
    // A valid Hann main-lobe vertex is close to the sampled peak. Reject
    // wild extrapolation (e.g. from a nearly flat three-point fit).
    if !power.is_finite() || power > 4.0 * p1 {
        return None;
    }
    Some((delta, power))
}

pub(super) fn to_db(power: f64) -> f32 {
    let db = if power > 1.0e-30 {
        (10.0 * power.log10()).max(DB_FLOOR)
    } else {
        DB_FLOOR
    };
    ((db * 10.0).round() / 10.0) as f32
}
