//! Stored Harmonics devices and the directed connections between their jacks.

use super::*;
use crate::circuit::{
    CircuitSolverRate, LineLoad, OutputCoupling, PpSupply, SeInputNetwork, SupplyKind,
};
use std::collections::{HashMap, HashSet};

pub const HARMONICS_MAX_DEVICES: usize = 16;
pub const HARMONICS_MAX_FITTED_LAYERS: usize = 16;
pub const HARMONICS_LINE_PEAK_V: f64 = 2.0 * std::f64::consts::SQRT_2;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(deny_unknown_fields)]
pub struct HarmonicsConfig {
    #[serde(default = "yes")]
    pub enabled: bool,
    #[serde(default = "yes")]
    pub dc_block: bool,
    pub devices: Vec<HarmonicsDevice>,
    pub edges: Vec<HarmonicsEdge>,
    /// The master volume the stage is built at, dB (never serialized: the
    /// engine sets it on a copy, so the stage starts at the knob's level and
    /// a readout is taken there; absent: 0 dB, the knob fully up). Where
    /// the knob sits is [`Self::volume_position`].
    #[serde(skip)]
    #[cfg_attr(feature = "ts", ts(skip))]
    pub volume_db: Option<f64>,
    /// Where the master volume sits in the path (default: digital, before
    /// the virtual DAC).
    #[serde(default, skip_serializing_if = "HarmonicsVolumePosition::is_digital")]
    #[cfg_attr(feature = "ts", ts(as = "Option<HarmonicsVolumePosition>", optional))]
    pub volume_position: HarmonicsVolumePosition,
    /// Keeping the simulated amp out of clipping at the volume point
    /// (default off: the amp clips like the real circuit).
    #[serde(default, skip_serializing_if = "AmpProtection::is_off")]
    #[cfg_attr(feature = "ts", ts(as = "Option<AmpProtection>", optional))]
    pub amp_protection: AmpProtection,
    /// The amp's gain switch: extra gain at the volume point. Higher gain
    /// plays louder at the same knob position, and the amp clips earlier on
    /// the knob (a stock amp clips with a full-scale source at 0 dB on the
    /// knob at `unity`, at -3 dB at `plus3`, at -6 dB at `plus6`). Amp
    /// protection follows it.
    #[serde(default, skip_serializing_if = "AmpGain::is_unity")]
    #[cfg_attr(feature = "ts", ts(as = "Option<AmpGain>", optional))]
    pub amp_gain: AmpGain,
    /// Output compensation after the loaded path, in dB (±24, default 0).
    /// Leaves device drive, jack voltages and automatic load calibration alone.
    #[serde(default, skip_serializing_if = "is_zero")]
    #[cfg_attr(feature = "ts", ts(as = "Option<f64>", optional))]
    pub post_gain_db: f64,
    /// The system preset this config was loaded from (its id; the app sets
    /// it when it loads a system, and part edits keep it). The engine
    /// measures the output calibration for the load in use when this, the
    /// load or the rate changes, never on a part edit: a stock system is
    /// measured as it ships, any other as it first played.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub system: Option<String>,
}

/// Where the master volume sits in a Harmonics path
/// ([`HarmonicsConfig::volume_position`]). Recording devices (tape) play
/// before the Source and never follow it. Without Harmonics every position
/// is the chain's digital volume.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum HarmonicsVolumePosition {
    /// Clean digital attenuation before the virtual DAC (the Source point):
    /// the amp's drive follows the volume, and turning down leaves room
    /// for EQ and room-correction peaks.
    #[default]
    Digital,
    /// A passive pot right after the virtual DAC, before the first device
    /// (after the Recording slot): a real pot of `ohm` (default 100 kΩ)
    /// and `taper` (default log). Its output resistance at the knob's
    /// position works into the next device's input resistance and
    /// capacitance ([`HarmonicsPot`]).
    Pot {
        #[serde(
            default = "default_pot_ohm",
            skip_serializing_if = "is_default_pot_ohm"
        )]
        #[cfg_attr(feature = "ts", ts(as = "Option<f64>", optional))]
        ohm: f64,
        #[serde(default, skip_serializing_if = "HarmonicsPotTaper::is_log")]
        #[cfg_attr(feature = "ts", ts(as = "Option<HarmonicsPotTaper>", optional))]
        taper: HarmonicsPotTaper,
    },
    /// A gain device's own pot, at its input: `device` names the amplifier.
    /// The other devices' pots stay at their trims.
    Device { device: String },
    /// After the Harmonics path: the devices run at a fixed drive (their
    /// trims) and the volume turns down after the amp.
    AfterHarmonics,
}

impl HarmonicsVolumePosition {
    pub fn is_digital(&self) -> bool {
        *self == Self::Digital
    }

    /// The passive pot at its defaults.
    pub fn pot() -> Self {
        Self::Pot {
            ohm: HARMONICS_POT_OHM,
            taper: HarmonicsPotTaper::Log,
        }
    }

    /// The passive pot ([`Self::Pot`]), if the volume is one.
    pub fn passive_pot(&self) -> Option<HarmonicsPot> {
        match *self {
            Self::Pot { ohm, taper } => Some(HarmonicsPot { ohm, taper }),
            _ => None,
        }
    }
}

/// A real pot (a gain device's own, [`HarmonicsAmplifier::pot`], or the
/// passive one, [`HarmonicsVolumePosition::Pot`]): a resistor of `ohm`
/// whose wiper sits where its attenuation (the knob or a trim) puts it,
/// loaded by the next device's input resistance. Its output resistance
/// (the two halves in parallel with that load) works into the next
/// device's input capacitance (with a tube, its Miller capacitance) and an
/// interconnect's, so a pot part way down loses a little treble: most at
/// about -6 dB, none fully open. The level at a position is the
/// attenuation asked for (the wiper sits where the loaded divider gives
/// it); `taper` only maps that attenuation to the knob's rotation.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(deny_unknown_fields)]
pub struct HarmonicsPot {
    /// Track resistance, Ω (`HARMONICS_POT_OHM_RANGE`, default 100 kΩ).
    pub ohm: f64,
    #[serde(default, skip_serializing_if = "HarmonicsPotTaper::is_log")]
    #[cfg_attr(feature = "ts", ts(as = "Option<HarmonicsPotTaper>", optional))]
    pub taper: HarmonicsPotTaper,
}

impl Default for HarmonicsPot {
    fn default() -> Self {
        Self {
            ohm: HARMONICS_POT_OHM,
            taper: HarmonicsPotTaper::Log,
        }
    }
}

impl HarmonicsPot {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    fn validate(&self, field: &str) -> Result<(), String> {
        if !HARMONICS_POT_OHM_RANGE.contains(&self.ohm) {
            return Err(format!(
                "{field} must be between {} and {} ohms",
                HARMONICS_POT_OHM_RANGE.start(),
                HARMONICS_POT_OHM_RANGE.end()
            ));
        }
        Ok(())
    }

    /// The knob's rotation (0 to 1) at attenuation `db` (dB <= 0) on the
    /// unloaded track: a log pot is two straight segments (15 % of the
    /// track at half rotation, the common audio taper), a linear pot one.
    pub fn rotation(&self, db: f64) -> f64 {
        let fraction = 10f64.powf(db.min(0.0) / 20.0);
        match self.taper {
            HarmonicsPotTaper::Linear => fraction,
            HarmonicsPotTaper::Log => {
                if fraction <= LOG_TAPER_MID {
                    0.5 * fraction / LOG_TAPER_MID
                } else {
                    0.5 + 0.5 * (fraction - LOG_TAPER_MID) / (1.0 - LOG_TAPER_MID)
                }
            }
        }
    }
}

/// A log pot's track fraction at half rotation.
const LOG_TAPER_MID: f64 = 0.15;

/// The default pot track, Ω.
pub const HARMONICS_POT_OHM: f64 = 100_000.0;
/// The track resistances a pot may have, Ω.
pub const HARMONICS_POT_OHM_RANGE: std::ops::RangeInclusive<f64> = 1_000.0..=1_000_000.0;

fn default_pot_ohm() -> f64 {
    HARMONICS_POT_OHM
}

fn is_default_pot_ohm(ohm: &f64) -> bool {
    *ohm == HARMONICS_POT_OHM
}

/// How a pot's attenuation follows its rotation ([`HarmonicsPot`]).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum HarmonicsPotTaper {
    /// Audio (log) taper.
    #[default]
    Log,
    Linear,
}

impl HarmonicsPotTaper {
    pub fn is_log(&self) -> bool {
        *self == Self::Log
    }
}

/// Lowest pot trim on a gain device, dB ([`HarmonicsAmplifier::trim_db`]).
pub const HARMONICS_TRIM_MIN_DB: f64 = -60.0;
/// The range of a gain device's input gain, dB
/// ([`HarmonicsAmplifier::input_gain_db`]).
pub const HARMONICS_INPUT_GAIN_DB: std::ops::RangeInclusive<f64> = -60.0..=40.0;

/// An amp's gain switch ([`HarmonicsConfig::amp_gain`]).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum AmpGain {
    /// 0 dB.
    #[default]
    Unity,
    /// +3 dB.
    Plus3,
    /// +6 dB.
    Plus6,
}

impl AmpGain {
    pub fn is_unity(&self) -> bool {
        *self == Self::Unity
    }

    /// The gain, dB.
    pub fn db(&self) -> f64 {
        match self {
            Self::Unity => 0.0,
            Self::Plus3 => 3.0,
            Self::Plus6 => 6.0,
        }
    }
}

/// Amp protection at the volume point ([`HarmonicsConfig::amp_protection`]).
/// Its threshold is the knob level at which a full-scale source drives the
/// amp to its rails, found from the built circuit, less a margin.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum AmpProtection {
    /// The amp clips like the real circuit.
    #[default]
    Off,
    /// A clean look-ahead peak limiter before the amp, at the threshold
    /// (as powered speakers and pro amps with clip limiters do).
    #[serde(alias = "cap_volume")]
    Limiter,
}

impl AmpProtection {
    pub fn is_off(&self) -> bool {
        *self == Self::Off
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum HarmonicsJackLevel {
    Line,
    Speaker,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(deny_unknown_fields)]
pub struct HarmonicsInputJack {
    pub level: HarmonicsJackLevel,
    pub id: String,
    pub impedance: LoadRef,
    /// Input voltage at the fitted curve's reference point.
    pub nominal_peak_v: f64,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(deny_unknown_fields)]
pub struct HarmonicsOutputJack {
    pub id: String,
    pub level: HarmonicsJackLevel,
    /// Fitted Thevenin output impedance. A circuit derives its own from its parts.
    pub impedance_ohm: f64,
    /// Fitted open-circuit voltage at its reference point. The final jack
    /// also sets the voltage represented by a full-scale output sample.
    pub nominal_peak_v: f64,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum HarmonicsModelKind {
    Circuit,
    Approximation,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct HarmonicsDevice {
    pub id: String,
    pub channels: HarmonicsChannelSpan,
    pub inputs: Vec<HarmonicsInputJack>,
    pub outputs: Vec<HarmonicsOutputJack>,
    #[serde(flatten)]
    #[cfg_attr(feature = "ts", ts(flatten))]
    pub kind: HarmonicsDeviceKind,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(deny_unknown_fields)]
pub struct HarmonicsChannelSpan {
    pub first: u32,
    pub count: u32,
}

impl HarmonicsChannelSpan {
    pub const STEREO: Self = Self { first: 0, count: 2 };

    fn end(self) -> Option<u32> {
        self.first.checked_add(self.count)
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(deny_unknown_fields)]
pub struct HarmonicsJackRef {
    pub device: String,
    pub jack: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(deny_unknown_fields)]
pub struct HarmonicsEdge {
    pub from: HarmonicsJackRef,
    pub to: HarmonicsJackRef,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub series_ohm: Option<f64>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum HarmonicsDeviceKind {
    Source,
    Amplifier(Box<HarmonicsAmplifier>),
    LoadBox {
        pad_db: f64,
    },
    Load {
        sections: Vec<HarmonicsLoadSection>,
    },
    Crossover {
        mode: HarmonicsCrossoverMode,
        bands: Vec<HarmonicsCrossoverBand>,
    },
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(deny_unknown_fields)]
pub struct HarmonicsAmplifier {
    /// Fresh identity when a custom deck or standalone Quick fit replaces this
    /// device, even for identical wiring. Part edits retain the revision.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub import_revision: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub preset: Option<String>,
    /// The device's own pot at its input, as a fixed trim, dB
    /// (`HARMONICS_TRIM_MIN_DB..=0`; 0: fully open, the default). The
    /// master volume replaces it on the device the volume sits at
    /// ([`HarmonicsVolumePosition::Device`]). Recording devices have none.
    #[serde(default, skip_serializing_if = "is_zero")]
    #[cfg_attr(feature = "ts", ts(as = "Option<f64>", optional))]
    pub trim_db: f64,
    /// The device's input sensitivity as a fixed gain at its input, after
    /// its trim, dB (default 0). Stock systems set it so a full-scale Source
    /// drives the amp to its clip at 0 dB on the knob (Gain 0 dB): the
    /// Source stays at line level ([`HARMONICS_LINE_PEAK_V`]) everywhere.
    #[serde(default, skip_serializing_if = "is_zero")]
    #[cfg_attr(feature = "ts", ts(as = "Option<f64>", optional))]
    pub input_gain_db: f64,
    /// The device's own pot (its trim, or the volume on the device the
    /// volume sits at): a real pot ([`HarmonicsPot`], default 100 kΩ log).
    #[serde(default, skip_serializing_if = "HarmonicsPot::is_default")]
    #[cfg_attr(feature = "ts", ts(as = "Option<HarmonicsPot>", optional))]
    pub pot: HarmonicsPot,
    pub active_model: HarmonicsModelKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub circuit: Option<Box<HarmonicsCircuitModel>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub approximation: Option<HarmonicsApproximation>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(deny_unknown_fields)]
pub struct HarmonicsLoadSection {
    pub input: String,
    pub transfer: HarmonicsSectionTransfer,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(deny_unknown_fields)]
pub struct HarmonicsCrossoverBand {
    pub output: String,
    pub transfer: HarmonicsSectionTransfer,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum HarmonicsCrossoverMode {
    Passive,
    Active,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum HarmonicsSectionTransfer {
    Flat,
    Response { points: Vec<HarmonicsTransferPoint> },
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(deny_unknown_fields)]
pub struct HarmonicsTransferPoint {
    pub hz: f64,
    pub gain_db: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub phase_deg: Option<f64>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(deny_unknown_fields)]
pub struct HarmonicsCircuitModel {
    pub model: CircuitModel,
    #[serde(default, skip_serializing_if = "CircuitSolverRate::omit_from_config")]
    #[cfg_attr(feature = "ts", ts(as = "Option<CircuitSolverRate>", optional))]
    pub solver_rate: CircuitSolverRate,
    /// Parts for the SET input when solver-coupled to a line circuit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub input_network: Option<SeInputNetwork>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(deny_unknown_fields)]
pub struct HarmonicsApproximation {
    pub layers: Vec<HarmonicsLayer>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub output_network: Option<HarmonicsOutputNetwork>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub pp_supply: Option<PpSupply>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub circuit_fit: Option<HarmonicsFitCalibration>,
    /// The device's input gain while this approximation plays, dB
    /// ([`HARMONICS_INPUT_GAIN_DB`]; `None`: the device's own,
    /// [`HarmonicsAmplifier::input_gain_db`]). Picking a stock approximation
    /// sets it so a full-scale Source reaches the curve's edge, and the
    /// device's own gain stays the circuit's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub input_gain_db: Option<f64>,
    /// The circuit's sub-sonic high-pass at the device input (coupling
    /// capacitors, a DC servo, and a transformer's low corner where the
    /// output network has none), measured from the circuit. `None`: not
    /// measured, nothing filtered (a fit made before it existed).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub input_high_pass: Option<HarmonicsInputHighPass>,
}

/// Fewest and most hertz of an input high-pass corner
/// ([`HarmonicsInputHighPass::corners_hz`]).
pub const HARMONICS_INPUT_HIGH_PASS_HZ: std::ops::RangeInclusive<f64> = 0.01..=50.0;
/// The lowest corner a measurement places, Hz: where the Approximation
/// already rolls off as much as its circuit, a section here still keeps DC
/// from its layers within seconds and changes 1 Hz by under 0.01 dB. A fit
/// from before measured corners existed loads with it.
pub const HARMONICS_INPUT_HIGH_PASS_FLOOR_HZ: f64 = 0.05;
/// Most first-order sections of an input high-pass.
pub const HARMONICS_INPUT_HIGH_PASS_SECTIONS: usize = 4;

/// A cascade of first-order high-pass sections at an Approximation's input:
/// each `s / (s + 2π f_c)`, so DC is blocked exactly and the music above
/// the corners passes at unity. Empty: measured, and the circuit passes DC.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(deny_unknown_fields)]
pub struct HarmonicsInputHighPass {
    /// Each section's corner, Hz ([`HARMONICS_INPUT_HIGH_PASS_HZ`], at most
    /// [`HARMONICS_INPUT_HIGH_PASS_SECTIONS`]).
    pub corners_hz: Vec<f64>,
}

impl HarmonicsInputHighPass {
    pub fn validate(&self) -> Result<(), String> {
        if self.corners_hz.len() > HARMONICS_INPUT_HIGH_PASS_SECTIONS {
            return Err(format!(
                "corners_hz holds at most {HARMONICS_INPUT_HIGH_PASS_SECTIONS} corners"
            ));
        }
        for &hz in &self.corners_hz {
            if !(hz.is_finite() && HARMONICS_INPUT_HIGH_PASS_HZ.contains(&hz)) {
                return Err(format!(
                    "corners_hz must be between {} and {} Hz (got {hz})",
                    HARMONICS_INPUT_HIGH_PASS_HZ.start(),
                    HARMONICS_INPUT_HIGH_PASS_HZ.end()
                ));
            }
        }
        Ok(())
    }
}

/// Calibration of the fitted path and the source of its parameters.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(deny_unknown_fields)]
pub struct HarmonicsFitCalibration {
    /// Versioned fingerprint of the circuit, jack references and termination used for the fit.
    pub source_hash: String,
    /// Display name of the measured circuit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub circuit_name: Option<String>,
    /// Display name of the effective termination during the fit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub load_name: Option<String>,
    /// Whether a transformer core was tried and the selection outcome.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub core_note: Option<String>,
    /// The fitted parameters were edited after measurement.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[cfg_attr(feature = "ts", ts(as = "Option<bool>", optional))]
    pub edited: bool,
    /// Signed voltage gain correction relative to the jack references and fitted divider.
    pub gain: f64,
    /// Measured midband source resistance. This belongs to the fitted model.
    pub source_ohm: f64,
    /// Descriptions of the targets this fit missed.
    pub limitations: Vec<String>,
    /// Accuracy at the reference levels, recorded by the circuit fitter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub accuracy: Option<HarmonicsFitAccuracy>,
    /// The fit meets the 1 kHz targets through nominal jack level (0 dBFS),
    /// ending sooner if measured clip or full wired input reach comes first.
    #[serde(
        default,
        alias = "across_volume",
        skip_serializing_if = "std::ops::Not::not"
    )]
    #[cfg_attr(feature = "ts", ts(as = "Option<bool>", optional))]
    pub across_volume_clean: bool,
    /// The fit meets the same targets from the clean endpoint through full
    /// wired input reach. Absent if the clean range already reaches that top.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub across_volume_overdrive: Option<bool>,
}

/// Minimum span checked below the top of the wired input reach, in dB
/// ([`HarmonicsFitCalibration::across_volume_clean`]).
pub const HARMONICS_FIT_VOLUME_RANGE_DB: f64 = -30.0;

/// Worst H2 to H5 errors at 1 kHz, -6 and 0 dBFS, for circuit harmonics at or
/// above -60 dBc. Errors are absent when no settled harmonics qualify.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(deny_unknown_fields)]
pub struct HarmonicsFitAccuracy {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub magnitude_db: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub phase_deg: Option<f64>,
    /// Both reference levels settled in both renderers.
    pub settled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub reason: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(deny_unknown_fields)]
pub struct HarmonicsOutputNetwork {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub preset: Option<String>,
    pub nominal_ohm: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub low_hz: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub feedback: Option<OutputFeedback>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub high: Option<OutputResonance>,
}

impl HarmonicsApproximation {
    pub fn source_ohm(&self, output: &HarmonicsOutputJack) -> f64 {
        self.circuit_fit
            .as_ref()
            .map_or(output.impedance_ohm, |fit| fit.source_ohm)
    }
}

impl HarmonicsOutputNetwork {
    pub fn from_stage(stage: &OutputStage) -> Self {
        Self {
            preset: stage.preset.clone(),
            nominal_ohm: stage.nominal_ohm,
            low_hz: stage.low_hz,
            feedback: stage.feedback,
            high: stage.high,
        }
    }

    pub fn terminated(&self, source_ohm: f64, load: LoadRef) -> OutputStage {
        OutputStage {
            enabled: true,
            preset: self.preset.clone(),
            source_ohm,
            nominal_ohm: self.nominal_ohm,
            low_hz: self.low_hz,
            feedback: self.feedback,
            high: self.high,
            load: Some(load),
        }
    }
}

impl HarmonicsDevice {
    /// Channels loading each fitted supply, even when the source circuit
    /// is inactive. Approximation-only devices retain their original span.
    pub fn fitted_supply_channels(&self) -> usize {
        if let HarmonicsDeviceKind::Amplifier(amp) = &self.kind
            && let Some(circuit) = &amp.circuit
            && match &circuit.model {
                CircuitModel::PpPentode(c) => c.dual_mono,
                CircuitModel::SeTriode(c) => c.dual_mono,
                _ => false,
            }
        {
            return 1;
        }
        self.channels.count as usize
    }

    pub fn active_circuit(&self) -> Option<&HarmonicsCircuitModel> {
        let HarmonicsDeviceKind::Amplifier(amp) = &self.kind else {
            return None;
        };
        (amp.active_model == HarmonicsModelKind::Circuit)
            .then_some(amp.circuit.as_deref())
            .flatten()
    }

    pub fn active_approximation(&self) -> Option<&HarmonicsApproximation> {
        let HarmonicsDeviceKind::Amplifier(amp) = &self.kind else {
            return None;
        };
        (amp.active_model == HarmonicsModelKind::Approximation)
            .then_some(amp.approximation.as_ref())
            .flatten()
    }

    /// A recording device (tape): an approximation with a hysteresis layer
    /// and no circuit. It is part of the record, so it plays before the
    /// Source (the virtual DAC) at a fixed level and never follows the
    /// volume, wherever the volume sits.
    pub fn is_recording(&self) -> bool {
        let HarmonicsDeviceKind::Amplifier(amp) = &self.kind else {
            return false;
        };
        amp.circuit.is_none()
            && amp.approximation.as_ref().is_some_and(|fit| {
                fit.layers
                    .iter()
                    .any(|layer| matches!(layer, HarmonicsLayer::Hysteresis(_)))
            })
    }

    /// The device's own pot trim, dB (0 on anything but an amplifier).
    pub fn trim_db(&self) -> f64 {
        match &self.kind {
            HarmonicsDeviceKind::Amplifier(amp) => amp.trim_db,
            _ => 0.0,
        }
    }

    /// The device's own pot (an amplifier's; `None` on anything else).
    pub fn pot(&self) -> Option<HarmonicsPot> {
        match &self.kind {
            HarmonicsDeviceKind::Amplifier(amp) => Some(amp.pot),
            _ => None,
        }
    }

    /// The device's input gain (its sensitivity) with its active model, dB
    /// (0 on anything but an amplifier).
    pub fn input_gain_db(&self) -> f64 {
        match &self.kind {
            HarmonicsDeviceKind::Amplifier(amp) => amp.input_gain_db_for(amp.active_model),
            _ => 0.0,
        }
    }

    pub fn with_circuit(
        id: impl Into<String>,
        circuit: HarmonicsCircuitModel,
        output_peak_v: f64,
    ) -> Self {
        let mut device = Self::fitted_line(id, Vec::new());
        if let Some(level) = circuit.output_level() {
            device.outputs[0].level = level;
        }
        device.outputs[0].nominal_peak_v = output_peak_v;
        let HarmonicsDeviceKind::Amplifier(amp) = &mut device.kind else {
            unreachable!()
        };
        amp.active_model = HarmonicsModelKind::Circuit;
        amp.approximation = None;
        amp.circuit = Some(Box::new(circuit));
        device
    }

    pub fn fitted_line(id: impl Into<String>, layers: Vec<HarmonicsLayer>) -> Self {
        Self {
            id: id.into(),
            channels: HarmonicsChannelSpan::STEREO,
            inputs: vec![HarmonicsInputJack::line()],
            outputs: vec![HarmonicsOutputJack::line()],
            kind: HarmonicsDeviceKind::Amplifier(Box::new(HarmonicsAmplifier {
                preset: None,
                import_revision: None,
                trim_db: 0.0,
                input_gain_db: 0.0,
                pot: HarmonicsPot::default(),
                active_model: HarmonicsModelKind::Approximation,
                circuit: None,
                approximation: Some(HarmonicsApproximation {
                    layers,
                    output_network: None,
                    pp_supply: None,
                    circuit_fit: None,
                    input_gain_db: None,
                    input_high_pass: None,
                }),
            })),
        }
    }
}

impl HarmonicsInputJack {
    pub fn line() -> Self {
        Self {
            id: "in".into(),
            level: HarmonicsJackLevel::Line,
            impedance: LoadRef::Resistor { ohm: 100_000.0 },
            nominal_peak_v: HARMONICS_LINE_PEAK_V,
        }
    }
}

impl HarmonicsOutputJack {
    pub fn line() -> Self {
        Self {
            id: "out".into(),
            level: HarmonicsJackLevel::Line,
            impedance_ohm: 0.0,
            nominal_peak_v: HARMONICS_LINE_PEAK_V,
        }
    }
}

impl HarmonicsCircuitModel {
    /// The output jack level the topology fixes; `None` for a custom
    /// circuit, whose `.out` level is the jack's own.
    pub fn output_level(&self) -> Option<HarmonicsJackLevel> {
        Some(match &self.model {
            CircuitModel::Custom(_) => return None,
            CircuitModel::LineStage(line) if matches!(line.load, LineLoad::Resistor { .. }) => {
                HarmonicsJackLevel::Line
            }
            _ => HarmonicsJackLevel::Speaker,
        })
    }

    pub(crate) fn validate(&self) -> Result<(), String> {
        self.model.validate().map_err(|e| format!("model.{e}"))?;
        if let Some(network) = self.input_network {
            if !matches!(&self.model, CircuitModel::SeTriode(_)) {
                return Err("input_network requires a SET circuit".into());
            }
            network
                .validate()
                .map_err(|e| format!("input_network.{e}"))?;
        }
        Ok(())
    }

    pub fn can_couple_to(&self, power: &Self) -> bool {
        matches!(&self.model, CircuitModel::LineStage(line)
            if line.supply.kind == SupplyKind::Regulated
                && line.follower.is_none()
                && matches!(line.load, LineLoad::Resistor { .. }))
            && match &power.model {
                CircuitModel::SeTriode(set) => set.supply.kind == SupplyKind::Regulated,
                CircuitModel::MosfetFollower(amp) => {
                    amp.supply.regulated && amp.output_coupling == OutputCoupling::Servo
                }
                _ => false,
            }
    }
}

impl HarmonicsConfig {
    pub fn blank() -> Self {
        Self::linear(
            Vec::new(),
            HarmonicsInputJack::line(),
            HARMONICS_LINE_PEAK_V,
        )
    }

    /// Construct the supported linear graph without storing its traversal order.
    pub fn linear(
        mut devices: Vec<HarmonicsDevice>,
        load: HarmonicsInputJack,
        source_peak_v: f64,
    ) -> Self {
        let channels = HarmonicsChannelSpan::STEREO;
        let mut source = HarmonicsOutputJack::line();
        source.nominal_peak_v = source_peak_v;
        devices.insert(
            0,
            HarmonicsDevice {
                id: "source".into(),
                channels,
                inputs: Vec::new(),
                outputs: vec![source],
                kind: HarmonicsDeviceKind::Source,
            },
        );
        devices.push(HarmonicsDevice {
            id: "load".into(),
            channels,
            kind: HarmonicsDeviceKind::Load {
                sections: vec![HarmonicsLoadSection {
                    input: load.id.clone(),
                    transfer: HarmonicsSectionTransfer::Flat,
                }],
            },
            inputs: vec![load],
            outputs: Vec::new(),
        });
        let edges = devices
            .windows(2)
            .map(|pair| HarmonicsEdge {
                from: HarmonicsJackRef {
                    device: pair[0].id.clone(),
                    jack: pair[0].outputs[0].id.clone(),
                },
                to: HarmonicsJackRef {
                    device: pair[1].id.clone(),
                    jack: pair[1].inputs[0].id.clone(),
                },
                series_ohm: None,
            })
            .collect();
        Self {
            enabled: true,
            dc_block: true,
            devices,
            edges,
            volume_db: None,
            volume_position: HarmonicsVolumePosition::Digital,
            amp_protection: AmpProtection::Off,
            amp_gain: AmpGain::Unity,
            post_gain_db: 0.0,
            system: None,
        }
    }

    pub fn from_preset(id: &str) -> Option<Self> {
        let layer = harmonics_preset(id)?.to_layer();
        Some(Self::linear(
            vec![HarmonicsDevice::fitted_line("fit", vec![layer])],
            HarmonicsInputJack::line(),
            HARMONICS_LINE_PEAK_V,
        ))
    }

    pub fn is_active(&self) -> bool {
        self.enabled
    }

    /// The master volume sits inside the path (every position but
    /// [`HarmonicsVolumePosition::AfterHarmonics`]).
    pub fn volume_inside(&self) -> bool {
        self.volume_position != HarmonicsVolumePosition::AfterHarmonics
    }

    pub fn active_circuits(
        &self,
    ) -> impl DoubleEndedIterator<Item = (usize, &HarmonicsCircuitModel)> {
        self.devices.iter().enumerate().filter_map(|(i, device)| {
            device
                .active_circuit()
                .filter(|_| self.enabled)
                .map(|model| (i, model))
        })
    }

    pub fn active_circuit(&self) -> Option<&HarmonicsCircuitModel> {
        self.active_circuits().next_back().map(|(_, model)| model)
    }

    pub fn active_circuits_mut(&mut self) -> impl Iterator<Item = &mut HarmonicsCircuitModel> {
        let enabled = self.enabled;
        self.devices
            .iter_mut()
            .filter_map(move |device| match &mut device.kind {
                HarmonicsDeviceKind::Amplifier(amp)
                    if enabled && amp.active_model == HarmonicsModelKind::Circuit =>
                {
                    amp.circuit.as_deref_mut()
                }
                _ => None,
            })
    }

    /// Validate device parts, jack references and electrical compatibility.
    /// The engine separately checks whether it can execute the graph.
    pub fn validate(&self) -> Result<(), String> {
        if self.devices.len() > HARMONICS_MAX_DEVICES {
            return Err(format!(
                "devices holds at most {HARMONICS_MAX_DEVICES} boxes"
            ));
        }
        if self.edges.len() > 4 * HARMONICS_MAX_DEVICES {
            return Err("too many Harmonics edges".into());
        }
        if !(-24.0..=24.0).contains(&self.post_gain_db) {
            return Err("post_gain_db must be between -24 and 24".into());
        }
        if let Some(v) = self.volume_db
            && v.is_nan()
        {
            return Err("volume_db must be a number".into());
        }
        if let Some(pot) = self.volume_position.passive_pot() {
            pot.validate("volume_position.ohm")?;
        }
        if let HarmonicsVolumePosition::Device { device } = &self.volume_position {
            match self.devices.iter().find(|d| d.id == *device) {
                Some(d)
                    if matches!(d.kind, HarmonicsDeviceKind::Amplifier(_)) && !d.is_recording() => {
                }
                _ => {
                    return Err(format!(
                        "volume_position.device {device:?} must name a gain device (an amplifier that is not a recording device)"
                    ));
                }
            }
        }
        let mut devices = HashMap::new();
        for (i, device) in self.devices.iter().enumerate() {
            identifier(&device.id).map_err(|e| format!("devices[{i}].id: {e}"))?;
            if devices.insert(device.id.as_str(), device).is_some() {
                return Err(format!("duplicate device ID {:?}", device.id));
            }
            device
                .validate()
                .map_err(|e| format!("devices[{i}] ({:?}): {e}", device.id))?;
        }
        let mut seen = HashSet::new();
        for (i, edge) in self.edges.iter().enumerate() {
            let (from, to) = (
                devices
                    .get(edge.from.device.as_str())
                    .ok_or_else(|| format!("edges[{i}].from: unknown device"))?,
                devices
                    .get(edge.to.device.as_str())
                    .ok_or_else(|| format!("edges[{i}].to: unknown device"))?,
            );
            let output = from
                .outputs
                .iter()
                .find(|jack| jack.id == edge.from.jack)
                .ok_or_else(|| format!("edges[{i}].from: unknown output jack"))?;
            let input = to
                .inputs
                .iter()
                .find(|jack| jack.id == edge.to.jack)
                .ok_or_else(|| format!("edges[{i}].to: unknown input jack"))?;
            if input.level != output.level {
                return Err(format!(
                    "edges[{i}]: incompatible jack levels. Use a load box between speaker output and line input"
                ));
            }
            if from.channels.first >= to.channels.end().unwrap()
                || to.channels.first >= from.channels.end().unwrap()
            {
                return Err(format!("edges[{i}]: channel spans do not overlap"));
            }
            if from.id == to.id || !seen.insert((&edge.from, &edge.to)) {
                return Err(format!("edges[{i}]: self-connection or duplicate edge"));
            }
            impedance("series_ohm", edge.series_ohm.unwrap_or(0.0), 0.0, 1e6)
                .map_err(|e| format!("edges[{i}].{e}"))?;
            // Recording devices (tape) are part of the record: only the
            // Recording slot, right after the Source (or another recording
            // device), before any other device.
            if to.is_recording()
                && !(matches!(from.kind, HarmonicsDeviceKind::Source) || from.is_recording())
            {
                return Err(format!(
                    "device {:?} is a recording device: it can only sit right after the Source (the Recording slot), before any other device",
                    to.id
                ));
            }
        }
        Ok(())
    }
}

impl Default for HarmonicsConfig {
    fn default() -> Self {
        Self::from_preset("se_triode_high_mu").expect("built-in layer preset")
    }
}

impl HarmonicsDevice {
    fn validate(&self) -> Result<(), String> {
        use HarmonicsDeviceKind::*;
        use HarmonicsJackLevel::{Line, Speaker};
        if self.channels.count == 0 || self.channels.end().is_none_or(|end| end > 32) {
            return Err("channels must cover at least one channel within 0..32".into());
        }
        if self.inputs.len() > 16 || self.outputs.len() > 16 {
            return Err("a device may have at most 16 inputs and 16 outputs".into());
        }
        jack_ids(self.inputs.iter().map(|jack| jack.id.as_str()))?;
        jack_ids(self.outputs.iter().map(|jack| jack.id.as_str()))?;
        for jack in &self.inputs {
            jack.impedance.validate()?;
            if jack.level == Line
                && !matches!(jack.impedance, LoadRef::Resistor { ohm } if (50.0..=1e6).contains(&ohm))
            {
                return Err(
                    "line inputs require a resistive impedance between 50 and 1000000 ohms".into(),
                );
            }
            voltage("inputs.nominal_peak_v", jack.nominal_peak_v)?;
        }
        for jack in &self.outputs {
            impedance("outputs.impedance_ohm", jack.impedance_ohm, 0.0, 1e6)?;
            voltage("outputs.nominal_peak_v", jack.nominal_peak_v)?;
        }
        let valid_ports = match (&self.kind, self.inputs.as_slice(), self.outputs.as_slice()) {
            (Source, [], outputs) => {
                !outputs.is_empty() && outputs.iter().all(|jack| jack.level == Line)
            }
            (LoadBox { pad_db }, [input], [output]) => {
                impedance("pad_db", *pad_db, 0.0, 120.0)?;
                input.level == Speaker && output.level == Line
            }
            (Amplifier(amp), [input], [output]) => {
                if input.level != Line {
                    return Err("an amplifier requires a line input".into());
                }
                if !(HARMONICS_TRIM_MIN_DB..=0.0).contains(&amp.trim_db) {
                    return Err(format!(
                        "trim_db must be between {HARMONICS_TRIM_MIN_DB} and 0 dB"
                    ));
                }
                let fit_gain = amp.approximation.as_ref().and_then(|fit| fit.input_gain_db);
                if (amp.trim_db != 0.0 || amp.input_gain_db != 0.0 || fit_gain.is_some())
                    && self.is_recording()
                {
                    return Err("a recording device has no trim or input gain".into());
                }
                amp.pot.validate("pot.ohm")?;
                for (field, gain) in [
                    ("input_gain_db", Some(amp.input_gain_db)),
                    ("approximation.input_gain_db", fit_gain),
                ] {
                    if gain.is_some_and(|gain| !HARMONICS_INPUT_GAIN_DB.contains(&gain)) {
                        return Err(format!(
                            "{field} must be between {} and {} dB",
                            HARMONICS_INPUT_GAIN_DB.start(),
                            HARMONICS_INPUT_GAIN_DB.end()
                        ));
                    }
                }
                amp.validate(output)?;
                true
            }
            (Load { sections }, inputs, []) => {
                if inputs.is_empty() || sections.len() != inputs.len() {
                    return Err("a load needs exactly one section per input".into());
                }
                jack_ids(sections.iter().map(|section| section.input.as_str()))?;
                for section in sections {
                    if !inputs.iter().any(|jack| jack.id == section.input) {
                        return Err("load section names an unknown input jack".into());
                    }
                    section.transfer.validate()?;
                }
                true
            }
            (Crossover { mode, bands }, [input], outputs) => {
                let level = match mode {
                    HarmonicsCrossoverMode::Active => Line,
                    HarmonicsCrossoverMode::Passive => Speaker,
                };
                if input.level != level || bands.len() != outputs.len() || outputs.len() < 2 {
                    return Err("a crossover needs one input and one output per band at its operating level".into());
                }
                jack_ids(bands.iter().map(|band| band.output.as_str()))?;
                for band in bands {
                    if !outputs
                        .iter()
                        .any(|jack| jack.id == band.output && jack.level == level)
                    {
                        return Err("crossover band needs a matching output jack".into());
                    }
                    band.transfer.validate()?;
                }
                true
            }
            _ => false,
        };
        valid_ports
            .then_some(())
            .ok_or_else(|| "ports do not match the device kind".into())
    }
}

impl HarmonicsAmplifier {
    /// The input gain while `model` plays, dB: an approximation's own
    /// ([`HarmonicsApproximation::input_gain_db`]) or the device's.
    pub fn input_gain_db_for(&self, model: HarmonicsModelKind) -> f64 {
        match model {
            HarmonicsModelKind::Approximation => self
                .approximation
                .as_ref()
                .and_then(|fit| fit.input_gain_db)
                .unwrap_or(self.input_gain_db),
            HarmonicsModelKind::Circuit => self.input_gain_db,
        }
    }

    fn validate(&self, output: &HarmonicsOutputJack) -> Result<(), String> {
        let present = match self.active_model {
            HarmonicsModelKind::Circuit => self.circuit.is_some(),
            HarmonicsModelKind::Approximation => self.approximation.is_some(),
        };
        if !present {
            return Err("active_model has no implementation".into());
        }
        if let Some(circuit) = &self.circuit {
            if circuit
                .output_level()
                .is_some_and(|level| level != output.level)
            {
                return Err(
                    "circuit topology does not support the specified output jack level".into(),
                );
            }
            circuit.validate().map_err(|e| format!("circuit.{e}"))?;
        }
        if let Some(approx) = &self.approximation {
            if approx.layers.len() > HARMONICS_MAX_FITTED_LAYERS {
                return Err(format!(
                    "approximation.layers holds at most {HARMONICS_MAX_FITTED_LAYERS} curves"
                ));
            }
            if (output.level == HarmonicsJackLevel::Speaker) != approx.output_network.is_some() {
                return Err("a speaker approximation requires one output network and a line approximation has none".into());
            }
            for layer in &approx.layers {
                match layer {
                    HarmonicsLayer::RectifiedSet(_) => {
                        return Err("a SET circuit must be a circuit implementation".into());
                    }
                    HarmonicsLayer::Flux(flux)
                        if flux.follow_output.is_some() && approx.output_network.is_none() =>
                    {
                        return Err(
                            "a linked transformer core requires its own output network".into()
                        );
                    }
                    _ => {}
                }
            }
            if let Some(fit) = &approx.circuit_fit {
                if !(0.001..=251.2).contains(&fit.gain.abs()) {
                    return Err("approximation.circuit_fit.gain has an invalid magnitude".into());
                }
                impedance(
                    "approximation.circuit_fit.source_ohm",
                    fit.source_ohm,
                    0.0,
                    1e6,
                )?;
            }
            if let Some(high_pass) = &approx.input_high_pass {
                high_pass
                    .validate()
                    .map_err(|e| format!("approximation.input_high_pass.{e}"))?;
            }
            if let Some(network) = &approx.output_network {
                network
                    .terminated(
                        approx.source_ohm(output),
                        LoadRef::Resistor {
                            ohm: network.nominal_ohm,
                        },
                    )
                    .validate()
                    .map_err(|e| format!("approximation.output_network.{e}"))?;
            }
            if approx.pp_supply.is_some()
                && (approx.output_network.is_none()
                    || approx
                        .layers
                        .iter()
                        .filter(|layer| matches!(layer, HarmonicsLayer::Chebyshev(_)))
                        .count()
                        != 1)
            {
                return Err("approximation.pp_supply needs one fitted power curve with a speaker output network".into());
            }
        }
        Ok(())
    }
}

impl HarmonicsSectionTransfer {
    fn validate(&self) -> Result<(), String> {
        let Self::Response { points } = self else {
            return Ok(());
        };
        if !(3..=2_000).contains(&points.len()) {
            return Err("section response requires 3 to 2000 points".into());
        }
        let mut last = 0.0;
        for point in points {
            impedance("transfer.hz", point.hz, 1.0, 200_000.0)?;
            impedance("transfer.gain_db", point.gain_db, -200.0, 100.0)?;
            if let Some(phase) = point.phase_deg {
                impedance("transfer.phase_deg", phase, -360.0, 360.0)?;
            }
            if point.hz <= last {
                return Err("section response frequencies must be strictly increasing".into());
            }
            last = point.hz;
        }
        Ok(())
    }
}

fn jack_ids<'a>(ids: impl Iterator<Item = &'a str>) -> Result<(), String> {
    let mut seen = HashSet::new();
    for id in ids {
        identifier(id)?;
        if !seen.insert(id) {
            return Err(format!("duplicate jack ID {id:?}"));
        }
    }
    Ok(())
}

fn identifier(id: &str) -> Result<(), String> {
    if !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        Ok(())
    } else {
        Err("ID must be 1 to 64 ASCII letters, digits, underscores or hyphens".into())
    }
}

fn impedance(field: &str, value: f64, min: f64, max: f64) -> Result<(), String> {
    if (min..=max).contains(&value) {
        Ok(())
    } else {
        Err(format!(
            "{field} must be between {min} and {max} (got {value})"
        ))
    }
}

fn voltage(field: &str, value: f64) -> Result<(), String> {
    impedance(field, value, 0.01, 1_000.0)
}

fn is_zero(v: &f64) -> bool {
    *v == 0.0
}
