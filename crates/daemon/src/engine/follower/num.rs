//! Bit casts and the frame unit the source positions count in.

use audivane_dsp_core::time::drift::FRAME;

/// `x` source frames in 64.64.
pub(super) fn fixed(x: f64) -> i128 {
    (x * FRAME as f64).round() as i128
}

pub(super) fn bits(x: f64) -> u64 {
    x.to_bits()
}

pub(super) fn unbits(x: u64) -> f64 {
    f64::from_bits(x)
}
