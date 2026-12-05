//! The contract's magnitude check: the twin against the linear response on
//! one FFT grid.

use super::work::Work;
use super::{
    Check, Contract, MinimumPhaseError, PASSBAND_TOLERANCE_DB, UPPER_LEVEL_DB, UPPER_TOLERANCE_DB,
};

/// `|H|` on the `work.fft_len` grid, bins `0 ..= L/2`.
pub(super) fn unit_magnitudes(h: &[f64], w: &mut Work) -> Vec<f64> {
    w.time.fill(0.0);
    w.time[..h.len()].copy_from_slice(h);
    w.forward();
    w.spec.iter().map(|c| c.norm()).collect()
}

/// The contract's magnitude tolerances of `min` against `lin_mag`
/// ([`unit_magnitudes`] of the linear twin on the same grid).
pub(super) fn check_magnitude(
    lin_mag: &[f64],
    min: &[f64],
    contract: &Contract,
    w: &mut Work,
) -> Result<Check, MinimumPhaseError> {
    let taps = min.len();
    w.time.fill(0.0);
    w.time[..taps].copy_from_slice(min);
    w.forward();
    let reference = lin_mag[0].abs().max(f64::MIN_POSITIVE);
    let upper_level = 10.0_f64.powf(UPPER_LEVEL_DB / 20.0) * reference;
    let passband_level = 10.0_f64.powf(-1.0 / 20.0) * reference;
    let edge_bin = (contract.stopband_edge * w.fft_len as f64).ceil();
    let (mut passband, mut upper, mut stop_err) = (0.0_f64, 0.0_f64, 0.0_f64);
    for (k, (&a, c)) in lin_mag.iter().zip(&w.spec).enumerate() {
        let b = c.norm();
        if !b.is_finite() {
            return Err(MinimumPhaseError::BadInput);
        }
        if a >= upper_level {
            let d = (20.0 * (b / a).log10()).abs();
            upper = upper.max(d);
            if a >= passband_level {
                passband = passband.max(d);
            }
        }
        if k as f64 >= edge_bin {
            stop_err = stop_err.max((b - a).abs() / reference);
        }
    }
    let stop_db = 20.0 * stop_err.max(1.0e-300).log10();
    let fail = |what, value_db, bound_db| {
        Err(MinimumPhaseError::Magnitude {
            taps,
            what,
            value_db,
            bound_db,
        })
    };
    if passband.is_nan() || passband > PASSBAND_TOLERANCE_DB {
        return fail("in the passband", passband, PASSBAND_TOLERANCE_DB);
    }
    if upper.is_nan() || upper > UPPER_TOLERANCE_DB {
        return fail("above -100 dB", upper, UPPER_TOLERANCE_DB);
    }
    if stop_db.is_nan() || stop_db > contract.stopband_error_bound_db() {
        return fail(
            "in the stopband (absolute)",
            stop_db,
            contract.stopband_error_bound_db(),
        );
    }
    Ok(Check {
        passband_db: passband,
        upper_db: upper,
        stopband_error_db: stop_db,
        max_zero_radius: None,
        max_zero_excess: None,
    })
}
