//! The measurement's constants and small maths helpers.

use std::f64::consts::PI;

/// The stop fade of the file, ms.
pub const STOP_FADE_MS: f64 = 5.0;
/// The mute ramp of the other streams, ms.
pub const MUTE_RAMP_MS: f64 = 10.0;
/// The crossfade between what a routed channel carried and the
/// measurement, at both ends, ms.
pub const XFADE_MS: f64 = 10.0;
/// The highest sample a measurement sends a DAC, linear (−1 dBFS).
pub const CEILING: f64 = 0.891_250_938_133_745_6;
/// [`CEILING`] as a left-justified `i32`.
pub(super) const CEILING_I32: f64 = CEILING * 2_147_483_648.0;

/// Raised cosine of `t` in `[0, 1]`.
#[inline]
pub(super) fn rc(t: f64) -> f64 {
    0.5 - 0.5 * (PI * t.clamp(0.0, 1.0)).cos()
}

/// Clamp interleaved `i32` output at [`CEILING`]: how many samples were.
pub(super) fn clamp_i32(out: &mut [i32]) -> u64 {
    let c = CEILING_I32 as i32;
    let mut n = 0;
    for x in out {
        if *x > c || *x < -c {
            *x = (*x).clamp(-c, c);
            n += 1;
        }
    }
    n
}
