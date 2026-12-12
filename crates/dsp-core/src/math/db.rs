//! Decibel conversions for amplitude ratios and power ratios.

/// Convert dB to linear amplitude.
#[inline]
pub fn db_to_lin(db: f64) -> f64 {
    10f64.powf(db / 20.0)
}

/// Convert linear amplitude to dB.
#[inline]
pub fn lin_to_db(lin: f64) -> f64 {
    magnitude_to_db(lin.abs())
}

/// Convert a nonnegative magnitude to dB.
#[inline]
pub(crate) fn magnitude_to_db(magnitude: f64) -> f64 {
    20.0 * magnitude.log10()
}

/// Convert a power ratio to dB, using the floor for non-finite results.
pub(crate) fn power_to_db(p: f64, floor: f64) -> f64 {
    let d = 10.0 * p.log10();
    if d.is_finite() { d.max(floor) } else { floor }
}
