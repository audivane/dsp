//! Harmonic distortion layers, presets and their validation.

use super::*;

mod bias;
mod clip;
mod config;
mod flux;
mod load;
mod presets;
mod tilt;
mod wiring;

pub use bias::*;
pub use clip::*;
pub use config::*;
pub use flux::*;
pub use load::*;
pub use presets::*;
pub use tilt::*;
pub use wiring::*;

/// Check one envelope's time constants; `Err` names the field.
fn check_envelope(name: &str, attack_ms: f64, release_ms: f64) -> Result<(), String> {
    for (field, ms) in [("attack_ms", attack_ms), ("release_ms", release_ms)] {
        if !ms.is_finite() || !(HARMONICS_ENVELOPE_MIN_MS..=HARMONICS_ENVELOPE_MAX_MS).contains(&ms)
        {
            return Err(format!(
                "{name}.{field} must be between {HARMONICS_ENVELOPE_MIN_MS} and {HARMONICS_ENVELOPE_MAX_MS} ms (got {ms})"
            ));
        }
    }
    Ok(())
}

fn default_harmonic_signs() -> [HarmonicSign; HARMONICS_ORDERS] {
    HARMONICS_DEFAULT_SIGNS
}

fn one() -> f64 {
    1.0
}
