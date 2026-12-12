//! Constants, errors and amplitude checks shared by the harmonics stage.

use super::{HarmonicsAnalysisConfig, harmonic_amplitudes};
use crate::math::db::db_to_lin;
use audivane_protocol::{
    ChebyshevLayer, HARMONICS_MAX_DB, HARMONICS_MAX_DRIVE_DB, HARMONICS_MAX_ORDER,
    HARMONICS_MIN_DB, HARMONICS_MIN_DRIVE_DB, HARMONICS_ORDERS, HARMONICS_READOUT_MAX_ORDER,
    HarmonicsLayer,
};
use std::fmt;

pub(crate) const DC_BLOCK_HZ: f64 = 5.0;
/// The DC blocker's state is flushed to zero below this (2^-100, about
/// -602 dB, as `crate::eq::dc_block` and `crate::harmonics::layer::flux`), so a decaying tail
/// never enters subnormals.
pub(super) const DC_FLUSH_BELOW: f64 = 7.888_609_052_210_118e-31;
/// Grid cells for the certified extremum search.
pub(super) const GRID: usize = 4096;
/// Samples per block when per-layer kinds run: the bank's output and the
/// clamped input of one block stay on the stack while each layer adds its
/// path.
pub(super) const CHUNK: usize = 128;

/// Polynomial degree, and the length of per-order tables indexed by `k`.
pub(crate) const DEG: usize = HARMONICS_MAX_ORDER;
pub(crate) const LEN: usize = DEG + 1;
/// Length of a readout tone's complex amplitudes `[DC, H1, …, H15]`
/// ([`HARMONICS_READOUT_MAX_ORDER`]): series cross terms and tape layers
/// reach past the curves' degree.
pub(crate) const READOUT_LEN: usize = HARMONICS_READOUT_MAX_ORDER + 1;
/// A readout tone's complex amplitudes, `[DC, H1, …, H15]`.
pub type ToneSpectrum = [crate::Complex64; READOUT_LEN];

/// A simulated readout tone: its complex amplitudes through order 15 and any
/// sampled-bin aliases above order 15 that land in the band
/// ([`crate::harmonics::layer::load::ExtraAlias`]).
#[derive(Clone, Debug)]
pub(crate) struct SimTone {
    pub(crate) h: ToneSpectrum,
    pub(crate) extra: Vec<crate::harmonics::layer::load::ExtraAlias>,
}

/// `T_k(0)`: 0 for odd `k`, `(−1)^(k/2)` for even `k`.
pub(crate) const T_AT_0: [f64; LEN] = [1.0, 0.0, -1.0, 0.0, 1.0, 0.0, -1.0, 0.0, 1.0, 0.0];
/// `T_k'(0)`: 0 for even `k`, `k (−1)^((k−1)/2)` for odd `k`.
pub(crate) const T_SLOPE_0: [f64; LEN] = [0.0, 1.0, 0.0, -3.0, 0.0, 5.0, 0.0, -7.0, 0.0, 9.0];

/// Why a [`crate::harmonics::Harmonics`] stage could not be built.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HarmonicsError {
    ZeroChannels,
    InvalidSampleRate,
    InvalidLevel(String),
    /// A flux layer (its index in `layers`) failed to build.
    Flux(usize, crate::harmonics::layer::flux::FluxError),
    /// A hysteresis layer (its index in `layers`) failed to build.
    Hysteresis(usize, crate::harmonics::layer::hysteresis::HysteresisError),
    /// A Chebyshev layer with sag or bias (its index) failed to build.
    Dynamics(usize, String),
    /// A layer (its index) could not be certified in series.
    Series(usize, String),
    /// The output stage could not be built (the message names its field).
    OutputStage(String),
    /// The circuit could not be built (the message names its field).
    Circuit(String),
}

impl fmt::Display for HarmonicsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ZeroChannels => write!(f, "harmonics requires at least 1 channel"),
            Self::InvalidSampleRate => write!(f, "harmonics requires a positive sample rate"),
            Self::InvalidLevel(msg) => write!(f, "harmonics: {msg}"),
            Self::Flux(i, e) => write!(f, "harmonics layer {i}: {e}"),
            Self::Hysteresis(i, e) => write!(f, "harmonics layer {i}: {e}"),
            Self::Dynamics(i, e) => write!(f, "harmonics layer {i}: {e}"),
            Self::Series(i, e) => write!(f, "harmonics layer {i}: {e}"),
            Self::OutputStage(e) => write!(f, "harmonics output_stage.{e}"),
            Self::Circuit(e) => write!(f, "harmonics circuit.{e}"),
        }
    }
}

impl std::error::Error for HarmonicsError {}

/// Check a Chebyshev layer's parameters (levels, drive, amount, tilt);
/// messages name the parameter (`levels_db[5] (H7) must be …`).
pub(crate) fn check_chebyshev(layer: &ChebyshevLayer) -> Result<(), String> {
    for (i, level) in layer.levels_db.iter().enumerate() {
        if let Some(db) = *level
            && (!db.is_finite() || !(HARMONICS_MIN_DB..=HARMONICS_MAX_DB).contains(&db))
        {
            return Err(format!(
                "levels_db[{i}] (H{}) must be between {HARMONICS_MIN_DB} and {HARMONICS_MAX_DB} dB (got {db})",
                i + 2
            ));
        }
    }
    let d = layer.drive_db;
    if !d.is_finite() || !(HARMONICS_MIN_DRIVE_DB..=HARMONICS_MAX_DRIVE_DB).contains(&d) {
        return Err(format!(
            "drive_db must be between {HARMONICS_MIN_DRIVE_DB} and {HARMONICS_MAX_DRIVE_DB} dB (got {d})"
        ));
    }
    if !layer.amount.is_finite() || !(0.0..=1.0).contains(&layer.amount) {
        return Err(format!(
            "amount must be between 0 and 1 (got {})",
            layer.amount
        ));
    }
    if let Some(t) = &layer.tilt {
        t.validate()?;
    }
    if let Some(sag) = &layer.sag {
        sag.validate()?;
    }
    if let Some(link) = &layer.shared_supply {
        link.validate()?;
    }
    if let Some(bias) = &layer.bias {
        bias.validate()?;
    }
    if let Some(law) = &layer.load_law {
        law.validate()?;
    }
    if let Some(clip) = &layer.clip {
        clip.validate()?;
    }
    if let Some(x) = &layer.crossover {
        x.validate()?;
    }
    Ok(())
}

/// Signed Chebyshev amplitudes `[a2, …, a9]` of one layer as the stage
/// applies it: the levels with their signs (and `invert_even`), read at the
/// drive, times the amount. Drive `d < 1` moves a full-scale sine to level
/// `d` on the curve and renormalises its fundamental to 1, so the result is
/// the curve's harmonics at level `d` relative to its fundamental there
/// (exact: [`harmonic_amplitudes`]). Validates the layer.
pub fn layer_amplitudes(layer: &ChebyshevLayer) -> Result<[f64; HARMONICS_ORDERS], HarmonicsError> {
    check_chebyshev(layer).map_err(HarmonicsError::InvalidLevel)?;
    let signs = layer.effective_signs();
    let mut a = [0.0; HARMONICS_ORDERS];
    for (i, (level, sign)) in layer.levels_db.iter().zip(signs).enumerate() {
        if let Some(db) = *level {
            a[i] = sign.factor() * db_to_lin(db);
        }
    }
    // Above 0 dB the curve clips past its edge (`crate::harmonics::layer::clip`):
    // its levels are its small-signal view, the reference's.
    let drive = layer.drive_db.min(0.0);
    if drive < 0.0 {
        let d = db_to_lin(drive);
        let h = harmonic_amplitudes(a, d);
        // Opposite-sign high odd orders can cancel the fundamental at some
        // drive; dividing by it would give huge or non-finite terms.
        if h[1].is_nan() || h[1].abs() < MIN_DRIVEN_FUNDAMENTAL * d {
            return Err(HarmonicsError::InvalidLevel(format!(
                "drive_db {drive}: these levels cancel the fundamental at this drive"
            )));
        }
        for (i, ak) in a.iter_mut().enumerate() {
            *ak = h[i + 2] / h[1];
        }
    }
    Ok(a.map(|ak| ak * layer.amount))
}

/// Signed Chebyshev amplitudes `[a2, …, a9]` of the stage's bank: the sum
/// of its enabled static Chebyshev layers ([`layer_amplitudes`]; layers
/// with sag or bias run on their own); 0 = no term.
pub fn amplitudes(
    config: &HarmonicsAnalysisConfig,
) -> Result<[f64; HARMONICS_ORDERS], HarmonicsError> {
    let mut sum = [0.0; HARMONICS_ORDERS];
    for layer in config.active_layers() {
        if let HarmonicsLayer::Chebyshev(l) = layer
            && in_bank(l, config)
        {
            for (s, a) in sum.iter_mut().zip(layer_amplitudes(l)?) {
                *s += a;
            }
        }
    }
    Ok(sum)
}

/// Whether a Chebyshev layer of `config` merges into the bank: no sag or
/// bias, not following the load, not driven past its edge (each of those
/// runs on its own, `crate::harmonics::layer`). A layer that crosses over inside
/// its edge stays in it, its crossover error added on its own
/// (`crate::harmonics::layer::clip`).
pub(crate) fn in_bank(l: &ChebyshevLayer, config: &HarmonicsAnalysisConfig) -> bool {
    !l.is_dynamic()
        && !crate::harmonics::layer::load::applies(l, config)
        && !(l.amount > 0.0 && l.drive_db > 0.0)
}

/// The largest input magnitude the stage takes (+120 dBFS): beyond it the
/// input is held there.
pub(super) const INPUT_LIMIT: f64 = 1e6;

/// Smallest fundamental a driven Chebyshev layer may keep, relative to its
/// input level; below it the levels cancel the fundamental.
pub(crate) const MIN_DRIVEN_FUNDAMENTAL: f64 = 1e-3;
