//! The tube dynamics layer's configuration: limits, errors and validation.

use crate::harmonics::{HarmonicsError, layer_amplitudes};
use crate::math::db::db_to_lin;
use audivane_protocol::{
    ChebyshevLayer, HARMONICS_BIAS_MAX_DEPTH, HARMONICS_ENVELOPE_MAX_MS, HARMONICS_ENVELOPE_MIN_MS,
    HARMONICS_ORDERS, HARMONICS_SAG_MAX_DB, HarmonicsBias, HarmonicsBiasKind, HarmonicsSag,
    HarmonicsTilt,
};
use std::fmt;

/// Largest sag depth, dB of drive at a full envelope.
pub const SAG_MAX_DEPTH_DB: f64 = HARMONICS_SAG_MAX_DB;

/// Largest bias shift, fraction of full scale (either sign).
pub const BIAS_MAX_DEPTH: f64 = HARMONICS_BIAS_MAX_DEPTH;

/// Envelope time constants, ms.
pub const ENVELOPE_MIN_MS: f64 = HARMONICS_ENVELOPE_MIN_MS;

pub const ENVELOPE_MAX_MS: f64 = HARMONICS_ENVELOPE_MAX_MS;

/// Largest `|a_k|` accepted (a −0 dB term; layers stay far below).
const MAX_AMPLITUDE: f64 = 1.0;

/// Why a [`super::TubeDynamics`] stage or core could not be built.
#[derive(Clone, Debug, PartialEq)]
pub enum TubeDynamicsError {
    ZeroChannels,
    InvalidSampleRate,
    InvalidParameter(String),
    /// The Chebyshev layer it was built from is invalid.
    Layer(HarmonicsError),
}

impl fmt::Display for TubeDynamicsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ZeroChannels => write!(f, "tube dynamics requires at least 1 channel"),
            Self::InvalidSampleRate => write!(f, "tube dynamics requires a positive sample rate"),
            Self::InvalidParameter(msg) => write!(f, "tube dynamics: {msg}"),
            Self::Layer(e) => write!(f, "tube dynamics: {e}"),
        }
    }
}

impl std::error::Error for TubeDynamicsError {}

/// Supply sag: the rail falls by up to `depth_db` (times the screen's
/// `screen_db`) as the envelope of the grid swing rises to 1.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SagConfig {
    /// Rail drop at a full envelope, dB (0 = off), up to
    /// [`SAG_MAX_DEPTH_DB`].
    pub depth_db: f64,
    pub attack_ms: f64,
    pub release_ms: f64,
    /// A pentode's screen supply: its drop at a full envelope of the
    /// squared grid swing, dB (0 = none), and its time constants.
    pub screen_db: f64,
    pub screen_attack_ms: f64,
    pub screen_release_ms: f64,
}

impl Default for SagConfig {
    fn default() -> Self {
        Self {
            depth_db: 1.0,
            attack_ms: 20.0,
            release_ms: 200.0,
            screen_db: 0.0,
            screen_attack_ms: 47.0,
            screen_release_ms: 47.0,
        }
    }
}

/// Bias shift: moves the operating point to `depth × envelope` (cathode
/// bias) or with the rail (fixed bias).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BiasConfig {
    /// Operating point at full shift, fraction of full scale (0 = off;
    /// the sign picks the side), up to ±[`BIAS_MAX_DEPTH`].
    pub depth: f64,
    pub attack_ms: f64,
    pub release_ms: f64,
    /// Fixed bias: the point moves with the sag (module docs), not with an
    /// envelope of the drive.
    pub fixed: bool,
    /// A balanced push-pull pair: the common shift keeps the output odd
    /// (module docs, "Push-pull").
    pub push_pull: bool,
}

impl Default for BiasConfig {
    fn default() -> Self {
        Self {
            depth: 0.1,
            attack_ms: 300.0,
            release_ms: 2_000.0,
            fixed: false,
            push_pull: false,
        }
    }
}

impl From<HarmonicsSag> for SagConfig {
    /// Its rail and screen drops as applied (0 when regulated).
    fn from(s: HarmonicsSag) -> Self {
        let screen = s.screen.unwrap_or_default();
        Self {
            depth_db: s.rail_db(),
            attack_ms: s.attack_ms,
            release_ms: s.release_ms,
            screen_db: s.screen_db(),
            screen_attack_ms: screen.attack_ms,
            screen_release_ms: screen.release_ms,
        }
    }
}

impl From<HarmonicsBias> for BiasConfig {
    fn from(b: HarmonicsBias) -> Self {
        Self {
            depth: b.depth,
            attack_ms: b.attack_ms,
            release_ms: b.release_ms,
            fixed: b.bias_kind() == HarmonicsBiasKind::Fixed,
            push_pull: b.push_pull(),
        }
    }
}

/// A Chebyshev curve with sag and bias shift.
#[derive(Clone, Debug, PartialEq)]
pub struct TubeDynamicsConfig {
    pub enabled: bool,
    /// Signed `[a2, …, a9]` as [`layer_amplitudes`] gives them (drive and
    /// amount applied).
    pub amplitudes: [f64; HARMONICS_ORDERS],
    /// The 5 Hz DC blocker on the even part (as the harmonics stage).
    pub dc_block: bool,
    pub sag: SagConfig,
    pub bias: BiasConfig,
    /// The layer's tilt (`None` or flat: every order unfiltered).
    pub tilt: Option<HarmonicsTilt>,
    /// The grid swing a full-scale input gives, as a fraction of the
    /// curve's full swing (the layer's drive, linear; in `(0, 1]`): the
    /// envelopes follow `drive × |x|`, the effective grid swing.
    pub drive: f64,
    /// Where the curve ends, in input units (at least 1; the layer's
    /// `1/drive`): a sagging rail drives it past there, up to
    /// [`super::PAST_EDGE_DB`] beyond (`super::process::past_edge`).
    pub edge: f64,
}

impl Default for TubeDynamicsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            amplitudes: [0.0; HARMONICS_ORDERS],
            dc_block: true,
            sag: SagConfig::default(),
            bias: BiasConfig::default(),
            tilt: None,
            drive: 1.0,
            edge: 1.0,
        }
    }
}

impl TubeDynamicsConfig {
    /// The curve of a Chebyshev layer (its levels, signs, drive, amount and
    /// tilt) with `sag` and `bias`.
    pub fn from_layer(
        layer: &ChebyshevLayer,
        dc_block: bool,
        sag: SagConfig,
        bias: BiasConfig,
    ) -> Result<Self, TubeDynamicsError> {
        let drive = db_to_lin(layer.drive_db).min(1.0);
        Ok(Self {
            enabled: layer.enabled,
            amplitudes: layer_amplitudes(layer).map_err(TubeDynamicsError::Layer)?,
            dc_block,
            sag,
            bias,
            tilt: layer.tilt.as_deref().cloned(),
            drive,
            edge: 1.0 / drive,
        })
    }

    /// The curve of a Chebyshev layer with its own sag and bias (absent:
    /// depth 0), as the harmonics stage runs it: both depths times the
    /// layer's amount (sag `depth_db × amount` dB, bias `depth × amount`),
    /// as its terms are, so amount 0 is the dry signal and half the amount
    /// half the sag in dB.
    pub fn from_dynamic_layer(
        layer: &ChebyshevLayer,
        dc_block: bool,
    ) -> Result<Self, TubeDynamicsError> {
        let sag = layer.sag.map_or(
            SagConfig {
                depth_db: 0.0,
                ..SagConfig::default()
            },
            |s| {
                let c = SagConfig::from(s);
                SagConfig {
                    depth_db: c.depth_db * layer.amount,
                    screen_db: c.screen_db * layer.amount,
                    ..c
                }
            },
        );
        let bias = layer.bias.map_or(
            BiasConfig {
                depth: 0.0,
                ..BiasConfig::default()
            },
            |b| BiasConfig {
                depth: b.depth * layer.amount,
                ..BiasConfig::from(b)
            },
        );
        Self::from_layer(layer, dc_block, sag, bias)
    }

    pub(super) fn validate(&self) -> Result<(), TubeDynamicsError> {
        let bad = |msg: String| Err(TubeDynamicsError::InvalidParameter(msg));
        for (i, a) in self.amplitudes.iter().enumerate() {
            if !a.is_finite() || a.abs() > MAX_AMPLITUDE {
                return bad(format!("a{} must be finite and within ±1 (got {a})", i + 2));
            }
        }
        for (name, d) in [
            ("sag depth_db", self.sag.depth_db),
            ("sag screen_db", self.sag.screen_db),
        ] {
            if !d.is_finite() || !(0.0..=SAG_MAX_DEPTH_DB).contains(&d) {
                return bad(format!(
                    "{name} must be in 0..={SAG_MAX_DEPTH_DB} (got {d})"
                ));
            }
        }
        if !(self.drive > 0.0 && self.drive <= 1.0) {
            return bad(format!("drive must be in (0, 1] (got {})", self.drive));
        }
        if self.edge.is_nan() || self.edge < 1.0 {
            return bad(format!("edge must be at least 1 (got {})", self.edge));
        }

        let b = self.bias.depth;
        if !b.is_finite() || b.abs() > BIAS_MAX_DEPTH {
            return bad(format!(
                "bias depth must be within ±{BIAS_MAX_DEPTH} (got {b})"
            ));
        }
        if let Some(t) = &self.tilt {
            t.validate().map_err(TubeDynamicsError::InvalidParameter)?;
        }
        for (name, ms) in [
            ("sag attack_ms", self.sag.attack_ms),
            ("sag release_ms", self.sag.release_ms),
            ("sag screen_attack_ms", self.sag.screen_attack_ms),
            ("sag screen_release_ms", self.sag.screen_release_ms),
            ("bias attack_ms", self.bias.attack_ms),
            ("bias release_ms", self.bias.release_ms),
        ] {
            if !ms.is_finite() || !(ENVELOPE_MIN_MS..=ENVELOPE_MAX_MS).contains(&ms) {
                return bad(format!(
                    "{name} must be in {ENVELOPE_MIN_MS}..={ENVELOPE_MAX_MS} (got {ms})"
                ));
            }
        }
        Ok(())
    }

    /// Longest time constant of an envelope that is on, seconds (0: none).
    pub(super) fn longest_tau_s(&self) -> f64 {
        let mut t: f64 = 0.0;
        if self.sag.depth_db > 0.0 {
            t = t.max(self.sag.attack_ms).max(self.sag.release_ms);
        }
        if self.sag.screen_db > 0.0 {
            t = t
                .max(self.sag.screen_attack_ms)
                .max(self.sag.screen_release_ms);
        }
        if self.bias.depth != 0.0 {
            t = t.max(self.bias.attack_ms).max(self.bias.release_ms);
        }
        t * 1e-3
    }
}
