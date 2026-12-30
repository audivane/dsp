//! Stem playback: settings, models and status.
//!
//! One shared stage on the DSP sink separates the source into stems with a
//! user-supplied (bring your own) model and remixes them with per-stem gain,
//! mute, stereo controls, EQ and dynamics. See the "Stems" section of `docs/control-plane.md`.

use super::*;
use crate::{Band, CrossfeedMode, StereoWidthShape};
use std::collections::BTreeMap;

/// Lowest per-stem gain, dB (mute is separate): low enough for a guide
/// level under the rest of the mix.
pub const STEMS_GAIN_MIN_DB: f64 = -24.0;
/// Highest per-stem gain, dB.
pub const STEMS_GAIN_MAX_DB: f64 = 6.0;
/// Most EQ bands per stem.
pub const STEMS_EQ_MAX_BANDS: usize = 4;
/// Largest EQ band gain either way, dB.
pub const STEMS_EQ_MAX_GAIN_DB: f64 = 12.0;
/// Pan range: `-1` hard left, `1` hard right.
pub const STEMS_PAN_MIN: f64 = -1.0;
pub const STEMS_PAN_MAX: f64 = 1.0;
/// Compressor threshold range, dBFS.
pub const STEMS_DYN_THRESHOLD_MIN_DB: f64 = -60.0;
pub const STEMS_DYN_THRESHOLD_MAX_DB: f64 = 0.0;
/// Compressor ratio range (`1` compresses nothing).
pub const STEMS_DYN_RATIO_MIN: f64 = 1.0;
pub const STEMS_DYN_RATIO_MAX: f64 = 20.0;
/// Attack range, ms.
pub const STEMS_DYN_ATTACK_MIN_MS: f64 = 0.1;
pub const STEMS_DYN_ATTACK_MAX_MS: f64 = 200.0;
/// Release range, ms.
pub const STEMS_DYN_RELEASE_MIN_MS: f64 = 5.0;
pub const STEMS_DYN_RELEASE_MAX_MS: f64 = 2000.0;
/// Widest knee, dB.
pub const STEMS_DYN_KNEE_MAX_DB: f64 = 24.0;
/// Most makeup gain, dB.
pub const STEMS_DYN_MAKEUP_MAX_DB: f64 = 24.0;
/// The manifest schema the importer writes.
pub const STEMS_MANIFEST_SCHEMA: &str = "audivane-stems-model-v1";

/// A stem, from the fixed vocabulary models declare their outputs in.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum StemName {
    Drums,
    Bass,
    Vocals,
    Guitar,
    Piano,
    Other,
}

impl StemName {
    pub const ALL: [StemName; 6] = [
        StemName::Drums,
        StemName::Bass,
        StemName::Vocals,
        StemName::Guitar,
        StemName::Piano,
        StemName::Other,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            StemName::Drums => "drums",
            StemName::Bass => "bass",
            StemName::Vocals => "vocals",
            StemName::Guitar => "guitar",
            StemName::Piano => "piano",
            StemName::Other => "other",
        }
    }

    pub fn parse(s: &str) -> Option<StemName> {
        StemName::ALL.into_iter().find(|n| n.as_str() == s)
    }
}

/// How the native engine computes (`StemsConfig.precision`). Models the
/// native engine does not recognise run on tract, always Full.
#[derive(Serialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum StemsPrecision {
    /// Efficient for recognized ONNX models and Full for native tensor bundles.
    /// The runtime guard can split specialists or grant another quantum.
    #[default]
    Auto,
    /// Reference quality (32-bit weights), more CPU.
    Full,
    /// 8-bit weights: about three times less CPU, tiny differences.
    Efficient,
}

impl<'de> Deserialize<'de> for StemsPrecision {
    /// Unknown values read as `auto` (a setting from a newer version).
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        Ok(match s.as_str() {
            "full" => StemsPrecision::Full,
            "efficient" => StemsPrecision::Efficient,
            _ => StemsPrecision::Auto,
        })
    }
}

/// The runtime of the stage's first stage.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum StemsEngineKind {
    /// Audivane's own engine for the bundled architecture.
    Native,
    /// The reference runtime (tract), for any checked model.
    #[default]
    Tract,
}

/// What runs the separation now.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct StemsEngineInfo {
    pub kind: StemsEngineKind,
    /// `full` or `efficient` (never `auto`; tract is always `full`).
    pub precision: StemsPrecision,
    /// Threads the separation runs on.
    pub threads: u32,
    /// Why it is not what the setting asks for, or why the native engine
    /// is not used, if so.
    #[serde(default)]
    pub reason: Option<String>,
}

/// Which stems the stage plays.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum StemsLayout {
    /// Drums, bass, vocals and other.
    Four,
    /// Drums, bass, vocals, guitar, piano and other from a model that
    /// produces six stems directly or via a partition stage.
    #[default]
    Six,
}

impl StemsLayout {
    /// The stems this layout plays, in output order.
    pub fn stems(self) -> &'static [StemName] {
        match self {
            StemsLayout::Four => &[
                StemName::Drums,
                StemName::Bass,
                StemName::Vocals,
                StemName::Other,
            ],
            StemsLayout::Six => &[
                StemName::Drums,
                StemName::Bass,
                StemName::Vocals,
                StemName::Guitar,
                StemName::Piano,
                StemName::Other,
            ],
        }
    }
}

/// One stem's mix controls. The default is neutral (the stem plays as
/// separated, adding nothing to the delayed source).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct StemControl {
    /// Gain, dB (`-24..=6`).
    #[serde(default)]
    pub gain_db: f64,
    /// Muted (gain 0). Solo is a client shortcut that writes mutes.
    #[serde(default)]
    pub muted: bool,
    /// Up to four EQ bands (band gain `-12..=12` dB).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub eq: Vec<Band>,
    /// Width, pan and crossfeed, before the EQ (absent: unchanged).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub stereo: Option<StemStereo>,
    /// A compressor after the EQ, before the gain (absent: none).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub dynamics: Option<StemDynamics>,
}

impl StemControl {
    /// Plays unchanged: unity gain, not muted, no enabled band with an
    /// effect, neutral stereo controls and dynamics.
    pub fn is_neutral(&self) -> bool {
        self.gain_db == 0.0
            && !self.muted
            && self.eq.iter().all(|b| !b.enabled)
            && self.stereo.as_ref().is_none_or(StemStereo::is_neutral)
            && self.dynamics.as_ref().is_none_or(StemDynamics::is_neutral)
    }

    /// Neutral with nothing worth keeping: a bypassed compressor keeps its
    /// row so turning it back on restores its settings.
    pub fn is_unset(&self) -> bool {
        self.is_neutral() && self.dynamics.is_none()
    }
}

/// A stem's compressor: a stereo-linked peak detector (the louder channel
/// sets one gain for both), no lookahead, no automatic makeup. Runs after
/// the stem's EQ and before its gain.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct StemDynamics {
    /// Off keeps the settings and passes the stem unchanged.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Level where compression starts, dBFS (`-60..=0`).
    #[serde(default = "stem_dyn_threshold_default")]
    pub threshold_db: f64,
    /// Input dB over the threshold per output dB (`1..=20`).
    #[serde(default = "stem_dyn_ratio_default")]
    pub ratio: f64,
    /// Time constant of a rising gain reduction, ms (`0.1..=200`).
    #[serde(default = "stem_dyn_attack_default")]
    pub attack_ms: f64,
    /// Time constant of a falling gain reduction, ms (`5..=2000`).
    #[serde(default = "stem_dyn_release_default")]
    pub release_ms: f64,
    /// Soft knee width around the threshold, dB (`0..=24`, 0 hard).
    #[serde(default = "stem_dyn_knee_default")]
    pub knee_db: f64,
    /// Gain after the compressor, dB (`0..=24`).
    #[serde(default)]
    pub makeup_db: f64,
}

impl Default for StemDynamics {
    fn default() -> Self {
        StemDynamics {
            enabled: true,
            threshold_db: stem_dyn_threshold_default(),
            ratio: stem_dyn_ratio_default(),
            attack_ms: stem_dyn_attack_default(),
            release_ms: stem_dyn_release_default(),
            knee_db: stem_dyn_knee_default(),
            makeup_db: 0.0,
        }
    }
}

impl StemDynamics {
    /// Changes nothing: off, or ratio 1 without makeup.
    pub fn is_neutral(&self) -> bool {
        !self.enabled || (self.ratio == 1.0 && self.makeup_db == 0.0)
    }
}

fn stem_dyn_threshold_default() -> f64 {
    -18.0
}

fn stem_dyn_ratio_default() -> f64 {
    3.0
}

fn stem_dyn_attack_default() -> f64 {
    10.0
}

fn stem_dyn_release_default() -> f64 {
    150.0
}

fn stem_dyn_knee_default() -> f64 {
    6.0
}

/// A stem's crossfeed: the chain crossfeed's filter models (bs2b presets
/// and Linkwitz), off by default (a chain's own crossfeed default does not
/// apply here).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum StemCrossfeed {
    #[default]
    None,
    Bs2bDefault,
    Bs2bChuMoy,
    Bs2bJanMeier,
    Linkwitz,
}

impl StemCrossfeed {
    /// The chain crossfeed mode with the same filters.
    pub fn mode(self) -> CrossfeedMode {
        match self {
            StemCrossfeed::None => CrossfeedMode::None,
            StemCrossfeed::Bs2bDefault => CrossfeedMode::Bs2bDefault,
            StemCrossfeed::Bs2bChuMoy => CrossfeedMode::Bs2bChuMoy,
            StemCrossfeed::Bs2bJanMeier => CrossfeedMode::Bs2bJanMeier,
            StemCrossfeed::Linkwitz => CrossfeedMode::Linkwitz,
        }
    }
}

/// One stem's stereo controls, in order: crossfeed, width, pan. The
/// default changes nothing.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct StemStereo {
    /// Side (L − R) gain, `0..=2` (`STEREO_WIDTH_MIN..=STEREO_WIDTH_MAX`):
    /// 0 is mono, 1 unchanged, 2 twice as wide. The centre is never
    /// changed by it.
    #[serde(default = "stem_width_default")]
    pub width: f64,
    /// Where the width acts (default `flat`).
    #[serde(default)]
    pub width_shape: StereoWidthShape,
    /// Corner of the `above_bass` shape, Hz (200..=2000).
    #[serde(default = "stem_width_corner_default")]
    pub width_corner_hz: f64,
    /// Balance, `-1..=1` (hard left to hard right, 0 centred): the other
    /// side falls off with a constant-power law (+3 dB on the near side
    /// at the end).
    #[serde(default)]
    pub pan: f64,
    #[serde(default)]
    pub crossfeed: StemCrossfeed,
}

impl Default for StemStereo {
    fn default() -> Self {
        StemStereo {
            width: stem_width_default(),
            width_shape: StereoWidthShape::default(),
            width_corner_hz: stem_width_corner_default(),
            pan: 0.0,
            crossfeed: StemCrossfeed::None,
        }
    }
}

impl StemStereo {
    /// Changes nothing: width 1, centred, no crossfeed.
    pub fn is_neutral(&self) -> bool {
        self.width == 1.0 && self.pan == 0.0 && self.crossfeed == StemCrossfeed::None
    }
}

fn stem_width_default() -> f64 {
    1.0
}

fn stem_width_corner_default() -> f64 {
    700.0
}

// Existing stem settings without a layout used the four-stem bank.
fn legacy_layout() -> StemsLayout {
    StemsLayout::Four
}

/// Global stem playback settings (`EngineConfig.stems`). Not part of chain
/// presets or per-output settings. Off by default.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct StemsConfig {
    /// Whether the stage runs (DSP sink with DSP on).
    #[serde(default)]
    pub enabled: bool,
    /// The installed model's ID (`list_stems_models`). Kept when the model
    /// is missing or broken; the stage then stays off with an error.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default = "legacy_layout")]
    pub layout: StemsLayout,
    /// How the native engine computes (models on tract run Full).
    #[serde(default)]
    pub precision: StemsPrecision,
    /// The four-stem mix, by stem name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub four: BTreeMap<StemName, StemControl>,
    /// The six-stem mix, by stem name ("other" there is the remainder after
    /// guitar and piano, so the banks are separate).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub six: BTreeMap<StemName, StemControl>,
    /// The residual: the delayed source minus the sum of the stems (what no
    /// stem carries, such as content above the model's band and separation
    /// error). Gain and mute only; absent plays it unchanged. Muting it with
    /// the other stems leaves only the selected stems.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub residual: Option<StemControl>,
    /// What plays while the stems are missing (late or warming up):
    /// the delayed source or silence.
    #[serde(default)]
    pub fallback: StemsFallback,
}

/// What plays while the stems are missing.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum StemsFallback {
    /// The delayed source, unchanged.
    #[default]
    Dry,
    /// Silence, so muted material never comes back.
    Silence,
}

impl StemsConfig {
    /// Missing stems play silence (`fallback`).
    pub fn silent_fallback(&self) -> bool {
        self.fallback == StemsFallback::Silence
    }

    /// The mix bank of `layout`.
    pub fn bank(&self, layout: StemsLayout) -> &BTreeMap<StemName, StemControl> {
        match layout {
            StemsLayout::Four => &self.four,
            StemsLayout::Six => &self.six,
        }
    }

    pub fn bank_mut(&mut self, layout: StemsLayout) -> &mut BTreeMap<StemName, StemControl> {
        match layout {
            StemsLayout::Four => &mut self.four,
            StemsLayout::Six => &mut self.six,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum StemsState {
    /// Disabled: no stage, no delay, bit-exact.
    #[default]
    Off,
    /// The model loads off the audio thread.
    Loading,
    /// The stage plays the delayed source (or silence, `silent_fallback`)
    /// while the separation warms up.
    Warming,
    /// The remix plays.
    Active,
    /// The separation fell behind: the delayed source plays unchanged (or
    /// silence, `silent_fallback`) until it recovers.
    Fallback,
    /// The separation kept falling behind after every step of the runtime
    /// guard: the stage is off (`error` says why) until the next
    /// `set_stems` with `retry` (or another model, layout or precision).
    Overloaded,
    /// The model could not be used, stopped, returned invalid output or
    /// was loading or playing when the engine last stopped unexpectedly
    /// (`error` says which); the stage is off until the next `set_stems`.
    Error,
    /// Enabled but nothing reaches it (Direct, DSP off, a source that is
    /// not stereo or a rate it does not support).
    Idle,
}

/// A model import in progress or finished (`import_stems_model`).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case", tag = "state")]
pub enum StemsImport {
    /// Checking and copying (`step` says which part).
    Running {
        /// This import's number (per daemon instance, from 1).
        #[cfg_attr(feature = "ts", ts(type = "number"))]
        n: u64,
        step: String,
    },
    /// Imported as `id`.
    Done {
        #[cfg_attr(feature = "ts", ts(type = "number"))]
        n: u64,
        id: String,
    },
    Failed {
        #[cfg_attr(feature = "ts", ts(type = "number"))]
        n: u64,
        error: String,
    },
}

/// Stem stage status.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct StemsStatus {
    pub enabled: bool,
    pub state: StemsState,
    #[serde(default)]
    pub model: Option<String>,
    pub layout: StemsLayout,
    /// The stage's delay `D`, ms (0 while off): one quantum, the model's
    /// lag and a short guard, plus one more quantum after the runtime
    /// guard's last step. It counts in `Status.latency_ms`, not in
    /// `filter_latency_ms`.
    pub latency_ms: f64,
    /// The worker's deadline per quantum, ms.
    pub deadline_ms: f64,
    /// What the runtime guard changed after sustained misses (precision,
    /// threads, one more quantum of delay), if anything.
    #[serde(default)]
    pub adjusted: Option<String>,
    /// What runs the separation (absent while none runs).
    #[serde(default)]
    pub engine: Option<StemsEngineInfo>,
    /// Blocks the stems were late for (the remix faded out), since enable.
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub misses: u64,
    /// Time spent playing the delayed source unchanged after misses, ms.
    pub fallback_ms: f64,
    /// Separation restarts (stream starts, gaps, resets, model changes).
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub resets: u64,
    /// Worker time per model hop, ms (p99 and max over recent hops).
    pub hop_ms_p99: f64,
    pub hop_ms_max: f64,
    /// Worker CPU time per second of audio (1.0 = one core).
    pub cpu_share: f64,
    /// Peak of the stage output since the last status, dBFS.
    pub peak_db: f64,
    /// Missing stems play silence now (`StemsConfig.fallback`).
    #[serde(default)]
    pub silent_fallback: bool,
    /// The largest gain reduction of each stem with active dynamics since
    /// the last status, dB (0 or more; stems without dynamics omitted).
    #[serde(default)]
    pub gain_reduction_db: BTreeMap<StemName, f64>,
    /// Why the stage is off, idle or stopped, if it is.
    #[serde(default)]
    pub error: Option<String>,
    /// The latest model import, if any since the daemon started.
    #[serde(default)]
    pub import: Option<StemsImport>,
}

/// An installed or bundled model (`list_stems_models`).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct StemsModelInfo {
    pub id: String,
    pub name: String,
    /// Licence and origin text from the model, shown before use.
    pub notice: String,
    /// Layouts the model can play directly or through a partition stage.
    pub layouts: Vec<StemsLayout>,
    /// ONNX "split" or "combined", or "r45" or "r48" for a native tensor bundle.
    pub stage1: String,
    /// The model's own delay at its rate, frames.
    pub alignment: u32,
    pub sample_rate: u32,
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub bytes: u64,
    /// Shipped with the app (read-only: it cannot be removed).
    #[serde(default)]
    pub bundled: bool,
    /// Why the model cannot be used (a changed or missing file), if so.
    #[serde(default)]
    pub error: Option<String>,
}

fn default_true() -> bool {
    true
}
