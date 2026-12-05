//! Harmonic configuration: signs, layers and drive follow.

use super::*;

// ---------------------------------------------------------------- Harmonics

pub const HARMONICS_MIN_DB: f64 = -120.0;
pub const HARMONICS_MAX_DB: f64 = -20.0;
/// Highest harmonic order of the stage (orders run 2..=9).
pub const HARMONICS_MAX_ORDER: usize = 9;
/// Number of harmonic orders, H2..=H9 (index 0 is H2).
pub const HARMONICS_ORDERS: usize = HARMONICS_MAX_ORDER - 1;
/// Highest order the readouts report: series cross terms and tape layers
/// reach past [`HARMONICS_MAX_ORDER`].
pub const HARMONICS_READOUT_MAX_ORDER: usize = 15;
/// Number of orders in a readout, H2..=H15 (index 0 is H2).
pub const HARMONICS_READOUT_ORDERS: usize = HARMONICS_READOUT_MAX_ORDER - 1;

/// Lowest Chebyshev layer drive, dB (the operating point moved down the
/// curve; 0 dB is the preset's reference point).
pub const HARMONICS_MIN_DRIVE_DB: f64 = -40.0;
/// Highest Chebyshev layer drive, dB. At 0 dB a full-scale sine swings the
/// stage to its edge (the reference); above it the stage is driven past its
/// edge and clips the way its device does ([`HarmonicsClip`]): 24 dB is the
/// headroom of a stage turned well past its rated output.
pub const HARMONICS_MAX_DRIVE_DB: f64 = 24.0;
/// Highest drive the drive follow moves a layer to, dB: past its curve's
/// edge each layer clips the way its device does, so the follow takes it
/// as far as the drive range goes.
pub const HARMONICS_FOLLOW_MAX_DRIVE_DB: f64 = HARMONICS_MAX_DRIVE_DB;

/// Sign of one harmonic's Chebyshev term. For odd orders the effect
/// alternates: at low and moderate levels a negative H3 or H7 compresses
/// (soft saturation), a negative H5 or H9 expands. Flipping an even term's
/// sign flips which half-wave is flattened.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub enum HarmonicSign {
    #[serde(rename = "+")]
    Positive,
    #[serde(rename = "-")]
    Negative,
}

impl HarmonicSign {
    /// `1.0` or `-1.0`.
    pub fn factor(self) -> f64 {
        match self {
            Self::Positive => 1.0,
            Self::Negative => -1.0,
        }
    }
}

/// Default signs for H2..=H9: H3 negative (compressive), the others
/// positive.
pub const HARMONICS_DEFAULT_SIGNS: [HarmonicSign; HARMONICS_ORDERS] = {
    let mut s = [HarmonicSign::Positive; HARMONICS_ORDERS];
    s[1] = HarmonicSign::Negative;
    s
};

/// Lowest and highest reference volume of [`DriveFollow`], dB (the master
/// volume's range).
pub const DRIVE_FOLLOW_MIN_REFERENCE_DB: f64 = -120.0;
pub const DRIVE_FOLLOW_MAX_REFERENCE_DB: f64 = 0.0;

/// The harmonics stage's drive following the master volume, as an amp
/// after the volume control is driven harder when the volume goes up.
///
/// At master volume `reference_db` the layers run as configured; each dB of
/// effective master volume above or below moves the stage's operating point
/// by that dB, one offset shared by every layer that sits after the volume
/// (a Chebyshev layer's drive, a flux or tape layer's input level), each
/// within its own range: a Chebyshev layer up to
/// [`HARMONICS_FOLLOW_MAX_DRIVE_DB`] (past its curve's edge at 0 dB it clips
/// the way its device does, [`HarmonicsClip`]). The target H3 follows at
/// about 2 dB per dB within the flux range (-120..=-3 dBc) or tape range
/// (-120..=-10 dBc). A flux layer linked to the output stage models that
/// amp's output transformer. It
/// stops at the stage's clipping edge (where the first Chebyshev layer
/// reaches 0 dB), since it sees no more than the clipped stage delivers.
/// The wiring's volume device separates the devices that hold their
/// configured drive from the devices that follow the master volume.
/// The stage's small-signal gain stays at the reference as its distortion
/// changes.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct DriveFollow {
    /// The master volume at which the layers run as set, dB (-120..=0).
    pub reference_db: f64,
    /// The master volume the stage is built at (never serialized: the
    /// engine sets it on a copy so a readout is taken at the volume now;
    /// absent: the reference).
    #[serde(skip)]
    #[cfg_attr(feature = "ts", ts(skip))]
    pub volume_db: Option<f64>,
    /// The stage's clipping edge as an offset, dB (never serialized: the
    /// engine pins it from the whole config, so a series layer, a spectrum
    /// trace or a cache key built from part of the config keeps playback's;
    /// absent: derived from the config): where the first Chebyshev layer
    /// that follows reaches its curve's edge. A linked flux layer stops
    /// there.
    #[serde(skip)]
    #[cfg_attr(feature = "ts", ts(skip))]
    pub stage_cap_db: Option<f64>,
}

impl DriveFollow {
    pub fn new(reference_db: f64) -> Self {
        Self {
            reference_db,
            volume_db: None,
            stage_cap_db: None,
        }
    }

    /// Check its range; `Err` names the field.
    pub fn validate(&self) -> Result<(), String> {
        let r = self.reference_db;
        if !r.is_finite()
            || !(DRIVE_FOLLOW_MIN_REFERENCE_DB..=DRIVE_FOLLOW_MAX_REFERENCE_DB).contains(&r)
        {
            return Err(format!(
                "drive_follows_volume.reference_db must be between {DRIVE_FOLLOW_MIN_REFERENCE_DB} and {DRIVE_FOLLOW_MAX_REFERENCE_DB} dB (got {r})"
            ));
        }
        if let Some(v) = self.volume_db
            && v.is_nan()
        {
            return Err("drive_follows_volume.volume_db must be a number".into());
        }
        Ok(())
    }

    /// The offset of the master volume `volume_db` from the reference, dB
    /// (0 when the volume is not finite: muted to silence, or unknown).
    pub fn offset_db(&self, volume_db: f64) -> f64 {
        if volume_db.is_finite() {
            volume_db - self.reference_db
        } else {
            0.0
        }
    }
}

/// One layer of the harmonics stage. Every parameter is editable; `preset`
/// names the preset it started from (compare with that preset's layer to
/// mark it modified, copy it back to reset).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(tag = "kind", rename_all = "snake_case")]
// A config value, built and compared off the audio thread: the Chebyshev
// layer's clip and crossover blocks inline keep the JSON shape plain.
#[allow(clippy::large_enum_variant)]
pub enum HarmonicsLayer {
    /// Signed Chebyshev terms H2..=H9 (a static curve).
    Chebyshev(ChebyshevLayer),
    /// Core saturation (transformer, tape): low-shelf boost, odd saturator,
    /// exact inverse shelf. H3 rises toward low frequencies and with level.
    Flux(FluxLayer),
    /// Tape magnetic hysteresis (Jiles-Atherton ODE): level-dependent loop
    /// saturation with pinning and remanence.
    Hysteresis(HysteresisLayer),
    /// Historical fixture for triode stages on one rectified B+ supply.
    #[doc(hidden)]
    #[cfg_attr(feature = "ts", ts(skip))]
    RectifiedSet(RectifiedSetLayer),
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
#[doc(hidden)]
pub struct RectifiedSetLayer {
    #[serde(default = "yes")]
    pub enabled: bool,
    pub model: crate::circuit::SeTriodeCircuit,
}

impl RectifiedSetLayer {
    pub fn validate(&self) -> Result<(), String> {
        if self.model.supply.kind == crate::circuit::SupplyKind::Regulated {
            return Err("model.supply.kind requires a rectifier".into());
        }
        self.model.validate().map_err(|e| format!("model.{e}"))
    }
}

impl HarmonicsLayer {
    pub fn enabled(&self) -> bool {
        match self {
            Self::Chebyshev(l) => l.enabled,
            Self::Flux(l) => l.enabled,
            Self::Hysteresis(l) => l.enabled,
            Self::RectifiedSet(l) => l.enabled,
        }
    }

    /// How much of the layer is applied, 0..=1 (flux layers have no amount:
    /// 1).
    pub fn amount(&self) -> f64 {
        match self {
            Self::Chebyshev(l) => l.amount,
            Self::Flux(_) | Self::RectifiedSet(_) => 1.0,
            Self::Hysteresis(l) => l.amount,
        }
    }

    /// The layer's amount, for the kinds that have one.
    pub fn amount_mut(&mut self) -> Option<&mut f64> {
        match self {
            Self::Chebyshev(l) => Some(&mut l.amount),
            Self::Flux(_) | Self::RectifiedSet(_) => None,
            Self::Hysteresis(l) => Some(&mut l.amount),
        }
    }

    /// The preset this layer started from.
    pub fn preset(&self) -> Option<&str> {
        match self {
            Self::Chebyshev(l) => l.preset.as_deref(),
            Self::Flux(l) => l.preset.as_deref(),
            Self::Hysteresis(l) => l.preset.as_deref(),
            Self::RectifiedSet(_) => None,
        }
    }

    /// The same layer with `enabled` and `preset` cleared (and a flat tilt,
    /// sag or bias at depth 0 dropped): its sound.
    pub fn params(&self) -> Self {
        let mut l = self.clone();
        match &mut l {
            Self::Chebyshev(c) => {
                c.enabled = true;
                c.preset = None;
                // A flat tilt sounds as no tilt.
                if c.tilt.as_ref().is_some_and(|t| t.is_flat()) {
                    c.tilt = None;
                }
                if let Some(t) = c.tilt.as_deref_mut() {
                    t.omit_silent_slopes();
                }
                // So do sag and bias at depth 0, and an off or symmetric load law.
                if c.sag.is_some_and(|s| {
                    !(s.is_on()
                        || c.shared_supply.is_some()
                            && s.screen.is_some_and(|screen| screen.depth_db > 0.0))
                }) {
                    c.sag = None;
                }
                if c.bias.is_some_and(|b| !b.is_on()) {
                    c.bias = None;
                }
                // A class-A crossover is none.
                if c.crossover.is_some_and(|x| !x.is_on()) {
                    c.crossover = None;
                }
                if let Some(law) = c.load_law {
                    if !law.is_on() {
                        c.load_law = None;
                    } else if law.low_exponent == Some(law.exponent) {
                        c.load_law = Some(HarmonicsLoadLaw {
                            low_exponent: None,
                            ..law
                        });
                    }
                }
            }
            Self::RectifiedSet(r) => r.enabled = true,
            Self::Flux(f) => {
                f.enabled = true;
                f.preset = None;
            }
            Self::Hysteresis(h) => {
                h.enabled = true;
                h.preset = None;
                // An EQ that is off and a zero offset sound as none.
                if h.bass_eq.is_some_and(|e| !e.is_on()) {
                    h.bass_eq = None;
                }
                if h.asymmetry == Some(0.0) {
                    h.asymmetry = None;
                }
                if h.machine.is_some_and(|m| !m.enabled) {
                    h.machine = None;
                }
            }
        }
        l
    }

    /// Whether the layer differs from the preset it names (`None`: no
    /// preset, or one this build does not know).
    pub fn is_modified(&self) -> Option<bool> {
        let preset = harmonics_preset(self.preset()?)?;
        Some(preset.layer.params() != self.params())
    }
}

#[cfg(test)]
mod rectified_set_tests {
    use super::*;
    use crate::circuit::{CircuitModel, circuit_preset};

    #[test]
    fn rectified_set_round_trips_only_its_physical_controls() {
        let CircuitModel::SeTriode(model) =
            circuit_preset("se_triode_tube_clc").unwrap().circuit.model
        else {
            unreachable!();
        };
        let layer = HarmonicsLayer::RectifiedSet(RectifiedSetLayer {
            enabled: true,
            model,
        });
        let value = serde_json::to_value(&layer).unwrap();
        assert_eq!(value["kind"], "rectified_set");
        for field in ["amount", "levels_db"] {
            assert!(value.get(field).is_none());
            let mut invalid = value.clone();
            invalid[field] = 0.5.into();
            assert!(serde_json::from_value::<HarmonicsLayer>(invalid).is_err());
        }
        assert_eq!(
            serde_json::from_value::<HarmonicsLayer>(value).unwrap(),
            layer
        );
    }
}
