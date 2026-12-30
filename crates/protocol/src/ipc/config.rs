//! Whole-engine configuration and calibration state.

use super::*;

/// Everything the daemon persists (`$XDG_CONFIG_HOME/audivane-dsp/config.json`).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct EngineConfig {
    /// ALSA device, e.g. `hw:Loopback,0,0` or `hw:CARD=USB,DEV=0`.
    pub device: String,
    /// The USB device `device` was when it was chosen (USB cards only). Set
    /// by the daemon: at start-up and on every hotplug the daemon finds it
    /// again and renames `device` when ALSA named the cards in another
    /// order. A client's value is ignored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub device_identity: Option<DeviceIdentity>,
    /// The device channels (0-based) the engine's left and right play on,
    /// for a device with more than two ([`OutputChannels`]). Left out: the
    /// first two. Set with `device` (a new device starts from the first
    /// two again).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub output_channels: Option<OutputChannels>,
    /// Preferred output formats in order; the first the device accepts wins.
    #[serde(default = "default_formats")]
    pub formats: Vec<SampleFormat>,
    #[serde(default = "yes")]
    pub dsp_enabled: bool,
    /// Machine-local opt-in, independent of any preset's Expert request.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[cfg_attr(feature = "ts", ts(as = "Option<bool>", optional))]
    pub custom_circuit_expert: bool,
    /// Chain A (the normal chain).
    #[serde(default)]
    pub chain: ChainConfig,
    /// Name of the global preset chain A was last saved to or loaded from.
    #[serde(default)]
    pub active_preset: Option<String>,
    /// Each page's preset its part was last saved to or loaded from.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    #[cfg_attr(
        feature = "ts",
        ts(
            as = "Option<std::collections::BTreeMap<PresetPart, String>>",
            optional
        )
    )]
    pub active_part_presets: std::collections::BTreeMap<PresetPart, String>,
    #[serde(default)]
    pub ab: Option<AbConfig>,
    #[serde(default)]
    pub rate: RatePolicy,
    /// Target buffer duration in 48 kHz frames. At the graph rate the
    /// engine requests the nearest power of two in frames. Larger = more
    /// efficient long filters, more latency.
    #[serde(default = "legacy_quantum")]
    pub quantum: u32,
    /// Main ALSA output queue depth. Two periods prioritize latency, three
    /// allow more scheduling margin. Independent of extra output buffers.
    #[serde(default = "default_alsa_periods")]
    #[cfg_attr(feature = "ts", ts(as = "Option<u32>", optional))]
    pub alsa_periods: u32,
    #[serde(default)]
    pub routing: RoutingMode,
    #[serde(default)]
    pub volume: VolumeConfig,
    /// Variable-speed playback stage (before the chains; one stage feeds
    /// both A/B sides).
    #[serde(default)]
    pub varispeed: VarispeedConfig,
    /// Stem playback: one shared separation and remix before the chains
    /// (off by default; not part of presets).
    #[serde(default, skip_serializing_if = "is_default_stems")]
    pub stems: StemsConfig,
    /// What the music does while the output device is gone (unplugged).
    #[serde(default)]
    pub device_lost: DeviceLostAction,
    /// Multi-device output: followers on other DACs (none by default).
    #[serde(default)]
    pub outputs: OutputsConfig,
    /// Original upsampler for follower inheritance during a master-only fallback.
    #[serde(skip)]
    #[cfg_attr(feature = "ts", ts(skip))]
    pub follower_upsampler: Option<UpsamplerConfig>,
    /// Playback landing whose timing evidence justified the reduced solver.
    #[serde(skip)]
    #[cfg_attr(feature = "ts", ts(skip))]
    pub auto_solver_landing: Option<(u32, u32)>,
    /// Run the per-channel stages after crossfeed (EQ, convolution,
    /// upsampler, harmonics) on one thread per channel: the audio thread
    /// and a worker at its priority. Output is bit for bit the same either
    /// way; off runs everything on the audio thread. It applies to the
    /// main DSP chain and to enabled followers when a worker is available.
    #[serde(default = "yes")]
    pub channel_workers: bool,
    /// Main stereo DSP stage overlap, in source frames. 0 disables the
    /// extra buffering. Applied delay and availability are in `Status`.
    #[serde(default, skip_serializing_if = "stage_overlap_off")]
    #[cfg_attr(feature = "ts", ts(as = "Option<u32>", optional))]
    pub stage_overlap_frames: u32,
    /// Room-correction guards on the convolution (this machine's, not part
    /// of presets). Left out of the file at its defaults.
    #[serde(default, skip_serializing_if = "ConvolutionSafety::is_default")]
    #[cfg_attr(feature = "ts", ts(as = "Option<ConvolutionSafety>", optional))]
    pub convolution_safety: ConvolutionSafety,
    /// The room calibration a bundle installed (`bundle_load`), with what
    /// it replaced. Set by the daemon; left out without one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub calibration: Option<CalibrationConfig>,
}

/// The room calibration a bundle installed ([`Call::BundleLoad`]): what it
/// put where (the items with absolute IR paths) and what unloading puts
/// back.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct CalibrationConfig {
    /// The manifest, absolute.
    pub path: std::path::PathBuf,
    pub label: String,
    pub design_rate_hz: u32,
    /// Whether the calibration plays (`bundle_enable`). Left out when on.
    #[serde(default = "yes", skip_serializing_if = "skipped_when_on")]
    #[cfg_attr(feature = "ts", ts(as = "Option<bool>", optional))]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub notes: Option<String>,
    /// The master's part: chain A's item tagged `calibration`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub master: Option<ConvolutionConfig>,
    /// The master part's gain in the manifest, once `bundle_gain` moved
    /// its item's (left out: the item's gain is the manifest's).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub master_manifest_gain_db: Option<f64>,
    #[serde(default)]
    pub followers: Vec<CalibrationFollower>,
}

/// A follower's part of a room calibration.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct CalibrationFollower {
    pub device: String,
    /// Original manifest endpoint, even if ALSA has renamed the device.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub manifest_device: Option<String>,
    /// Its chain patch's whole `convolution` while the calibration is on.
    pub item: ConvolutionConfig,
    /// The trim the bundle set.
    pub trim_ms: f64,
    /// The part's gain in the manifest, once `bundle_gain` moved its
    /// item's (left out: the item's gain is the manifest's).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub manifest_gain_db: Option<f64>,
    pub restore: CalibrationRestore,
    /// Saved while this part has no follower slot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub removed: Option<CalibrationRemoved>,
    /// Remember level and main-volume following on later rejoins.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[cfg_attr(feature = "ts", ts(as = "Option<bool>", optional))]
    pub follow_on_rejoin: bool,
}

/// What identifies a removed calibration part and restores its level settings.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct CalibrationRemoved {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub identity: Option<DeviceIdentity>,
    /// The follower volume if the bundle originally added the slot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub volume_db: Option<f64>,
    // Older removal records have no explicit follow choice.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub follow_volume: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub follow_ref_db: Option<f64>,
}

/// What unloading a calibration puts back on a follower.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct CalibrationRestore {
    /// The bundle added the follower: unloading removes it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[cfg_attr(feature = "ts", ts(as = "Option<bool>", optional))]
    pub added: bool,
    pub trim_ms: f64,
    /// Its chain patch's `convolution` before (`None`: the key was absent).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional, type = "unknown"))]
    pub convolution: Option<serde_json::Value>,
}

/// Side B's own room calibration in an A/B ([`AbConfig::calibration_b`]).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct AbCalibration {
    /// The bundle (`None`: side B plays without a calibration).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub path: Option<std::path::PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub label: Option<String>,
    /// Its master part, in place of chain A's calibration item on side B.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub master: Option<ConvolutionConfig>,
}

/// The loaded room calibration (`Status.calibration`, [`Call::BundleShow`]).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct CalibrationStatus {
    /// Opaque revision for measurement expectations, scoped to this daemon.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub calibration_revision: Option<String>,
    pub label: String,
    pub path: String,
    pub design_rate_hz: u32,
    /// Shared lead silence removed from the bundle's IRs, ms.
    #[serde(default)]
    pub removed_lead_ms: f64,
    /// Whether the calibration plays (`bundle_enable`).
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub notes: Option<String>,
    /// The master first, then the followers in the bundle's order.
    pub devices: Vec<CalibrationDeviceStatus>,
    /// The rates now: the graph rate against the design rate, devices at
    /// different DAC rates.
    #[serde(default)]
    pub warnings: Vec<String>,
}

/// One device's part of the loaded calibration.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct CalibrationDeviceStatus {
    /// `master` or `follower`.
    pub role: String,
    pub device: String,
    /// Matrix entries (filters) in its part.
    pub entries: u32,
    /// Its item's gain as it plays now (`bundle_gain`).
    pub gain_db: f64,
    /// The manifest's gain for the part (what a reset goes back to).
    pub manifest_gain_db: f64,
    /// A follower's trim as it is now (the bundle's unless edited since);
    /// 0 on the master.
    pub trim_ms: f64,
    /// Its part plays: `false` when the follower was removed since.
    pub installed: bool,
}

/// The most a chain's convolution may boost by default, dB.
pub const DEFAULT_CONV_MAX_BOOST_DB: f64 = 12.0;
/// [`ConvolutionSafety::max_boost_db`]'s range, dB.
pub const CONV_MAX_BOOST_RANGE_DB: (f64, f64) = (0.0, 24.0);
/// The most a measured binaural crossfeed may boost by default, dB.
pub const DEFAULT_BINAURAL_MAX_BOOST_DB: f64 = 20.0;
/// [`ConvolutionSafety::binaural_max_boost_db`]'s range, dB.
pub const BINAURAL_MAX_BOOST_RANGE_DB: (f64, f64) = (0.0, 30.0);
/// The subsonic limit by default, Hz.
pub const DEFAULT_CONV_SUBSONIC_HZ: f64 = 20.0;
/// [`ConvolutionSafety::subsonic_hz`]'s range, Hz.
pub const CONV_SUBSONIC_RANGE_HZ: (f64, f64) = (5.0, 60.0);

/// Room-correction guards on each chain's combined convolution, per output
/// row (a filter matrix output sums its entries).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(default)]
pub struct ConvolutionSafety {
    /// The most a row may boost (its certified sine worst-case gain), dB
    /// (0..=24, default 12). A chain over it is refused.
    pub max_boost_db: f64,
    /// The most a measured binaural crossfeed's rows may boost, dB
    /// (0..=30, default 20). An uncompensated HRTF carries the ear's own
    /// 2.3 to 2.5 kHz resonance, which a room filter does not, so its rows
    /// sit higher than the room cap allows; a set over this is refused.
    pub binaural_max_boost_db: f64,
    /// Warn when a row has more than 0.1 dB of gain below this frequency, Hz
    /// (5..=60, default 20): a sub's driver has limited excursion there.
    pub subsonic_hz: f64,
}

impl Default for ConvolutionSafety {
    fn default() -> Self {
        Self {
            max_boost_db: DEFAULT_CONV_MAX_BOOST_DB,
            binaural_max_boost_db: DEFAULT_BINAURAL_MAX_BOOST_DB,
            subsonic_hz: DEFAULT_CONV_SUBSONIC_HZ,
        }
    }
}

impl ConvolutionSafety {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    pub fn validate(&self) -> Result<(), String> {
        let (lo, hi) = CONV_MAX_BOOST_RANGE_DB;
        if !self.max_boost_db.is_finite() || !(lo..=hi).contains(&self.max_boost_db) {
            return Err(format!(
                "convolution_safety.max_boost_db must be in {lo}..={hi}"
            ));
        }
        let (lo, hi) = BINAURAL_MAX_BOOST_RANGE_DB;
        if !self.binaural_max_boost_db.is_finite()
            || !(lo..=hi).contains(&self.binaural_max_boost_db)
        {
            return Err(format!(
                "convolution_safety.binaural_max_boost_db must be in {lo}..={hi}"
            ));
        }
        let (lo, hi) = CONV_SUBSONIC_RANGE_HZ;
        if !self.subsonic_hz.is_finite() || !(lo..=hi).contains(&self.subsonic_hz) {
            return Err(format!(
                "convolution_safety.subsonic_hz must be in {lo}..={hi}"
            ));
        }
        Ok(())
    }
}

/// What a convolution warning is about.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum ConvWarningKind {
    /// More than 0 dB of gain below the subsonic limit.
    Subsonic,
    /// The limiter is off and the convolution boosts above unity: loud
    /// passages can clip.
    ClipRisk,
    /// A measured binaural crossfeed's ears are more than 3 dB apart
    /// (A-weighted): the image is off centre. More than 10 dB is refused.
    Balance,
}

/// One output row's convolution warning ([`Status::conv_warnings`]).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct ConvWarning {
    /// The chain (B only with A/B).
    pub side: AbSide,
    /// A follower's own chain (`outputs.followers[].chain_patch`): its
    /// device; absent for the main output's chains.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub device: Option<String>,
    /// The output channel (0 = L, 1 = R; 0 for a `balance` warning, which
    /// is about the two ears rather than one output).
    pub output: u32,
    pub kind: ConvWarningKind,
    /// `subsonic`: the largest gain below the limit; `clip_risk`: the
    /// row's peak gain; `balance`: how much louder the left ear is, dB.
    pub gain_db: f64,
    /// `subsonic`: where that gain is, Hz.
    #[serde(default)]
    pub freq_hz: Option<f64>,
    /// `subsonic`: the limit (`convolution_safety.subsonic_hz`), Hz.
    #[serde(default)]
    pub limit_hz: Option<f64>,
    /// A one-line description, e.g. "The convolution: below 20 Hz, +4.2 dB
    /// on L".
    pub message: String,
}

/// What the music does while the configured output device is gone
/// (unplugged, or missing at start-up). Audivane's sinks stay up either
/// way, on the engine's own clock, so streams never move to another output;
/// playback goes back to the device, faded in, once it returns.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum DeviceLostAction {
    /// Pause the players that are playing (MPRIS) when the device goes.
    /// They are not resumed when it returns. A player without MPRIS keeps
    /// playing into silence.
    #[default]
    Pause,
    /// Keep playing: the sinks discard the audio and players keep
    /// progressing as usual.
    KeepPlaying,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            device: String::new(),
            device_identity: None,
            output_channels: None,
            formats: default_formats(),
            dsp_enabled: true,
            custom_circuit_expert: false,
            chain: ChainConfig::default(),
            active_preset: None,
            active_part_presets: Default::default(),
            ab: None,
            rate: RatePolicy::default(),
            quantum: DEFAULT_QUANTUM,
            alsa_periods: DEFAULT_ALSA_PERIODS,
            routing: RoutingMode::default(),
            volume: VolumeConfig::default(),
            varispeed: VarispeedConfig::default(),
            stems: StemsConfig::default(),
            device_lost: DeviceLostAction::default(),
            outputs: OutputsConfig::default(),
            follower_upsampler: None,
            auto_solver_landing: None,
            channel_workers: true,
            stage_overlap_frames: 0,
            convolution_safety: ConvolutionSafety::default(),
            calibration: None,
        }
    }
}

pub const MIN_STAGE_OVERLAP_FRAMES: u32 = 64;
pub const MAX_STAGE_OVERLAP_FRAMES: u32 = 8192;

fn stage_overlap_off(frames: &u32) -> bool {
    *frames == 0
}

fn default_formats() -> Vec<SampleFormat> {
    vec![
        SampleFormat::S32,
        SampleFormat::S24,
        SampleFormat::S24_3,
        SampleFormat::S16,
    ]
}
/// Minimum PipeWire graph quantum accepted by control validation and the engine.
pub const MIN_QUANTUM: u32 = 32;
/// Maximum PipeWire graph quantum accepted by control validation and the engine.
pub const MAX_QUANTUM: u32 = 8192;

fn is_default_stems(s: &StemsConfig) -> bool {
    *s == StemsConfig::default()
}

/// Fresh engine defaults. Preserve the old duration for saved partial configs.
pub const DEFAULT_QUANTUM: u32 = 256;
pub const DEFAULT_ALSA_PERIODS: u32 = 3;

fn default_alsa_periods() -> u32 {
    DEFAULT_ALSA_PERIODS
}

fn legacy_quantum() -> u32 {
    1024
}
/// `skip_serializing_if`: a flag that is on at its default (`true`) stays
/// out of the JSON.
fn skipped_when_on(v: &bool) -> bool {
    *v
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct RatePolicy {
    /// Switch the graph (and DAC) to the playing stream's native rate.
    #[serde(default = "yes")]
    pub follow_source: bool,
    /// Graph rates the engine may run at (source rates, before upsampling).
    #[serde(default = "default_rates")]
    pub allowed_rates: Vec<u32>,
    /// Rate used when idle or when following is off.
    #[serde(default = "default_rate")]
    pub default_rate: u32,
    /// What to do when apps playing into the DSP sink at the same time want
    /// different rates. Only used while `follow_source` is on.
    #[serde(default)]
    pub conflict: RateConflict,
    /// Who converts the rate for Direct and DSP off when the DAC does not
    /// play the graph rate natively.
    #[serde(default)]
    pub bypass_resampler: BypassResampler,
}

impl Default for RatePolicy {
    fn default() -> Self {
        Self {
            follow_source: true,
            allowed_rates: default_rates(),
            default_rate: default_rate(),
            conflict: RateConflict::default(),
            bypass_resampler: BypassResampler::default(),
        }
    }
}

/// Who converts the rate for Direct and DSP off (the bit-perfect paths)
/// when the DAC does not play the graph rate natively. A rate the DAC plays
/// natively always stays x1 and bit-perfect.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum BypassResampler {
    /// The graph stays at the source rate and the engine converts it to the
    /// native rate PipeWire would have picked (a fixed L/M, the recommended
    /// filter design). Falls back to `pipewire` for a rate it cannot build.
    #[default]
    Engine,
    /// PipeWire moves the graph to a native rate and resamples the stream.
    Pipewire,
}

/// The engine leg of [`BypassResampler`] in status.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct BypassResamplerStatus {
    pub mode: BypassResampler,
    /// The engine converts the rate right now (Direct or DSP off, at a
    /// ratio other than x1).
    pub active: bool,
    /// Why the engine leg is not active although `mode` is `engine` and the
    /// path is Direct or DSP off away from a native rate (the PipeWire
    /// fallback), or why it is waiting.
    #[serde(default)]
    pub reason: Option<String>,
}

/// How the engine picks the graph rate when apps playing into the DSP sink
/// disagree. The Direct (bit-perfect) sink always decides on its own.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum RateConflict {
    /// Keep the current rate while any app still plays at it; otherwise
    /// follow the app that started playing first. The others are resampled.
    #[default]
    KeepCurrent,
    /// Use the highest native rate among the apps playing.
    Highest,
    /// Use `default_rate` while the apps disagree (one app is still followed).
    DefaultRate,
}

fn default_rates() -> Vec<u32> {
    vec![44_100, 48_000, 88_200, 96_000, 176_400, 192_000]
}
fn default_rate() -> u32 {
    48_000
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum RoutingMode {
    /// Make "Audivane DSP" the default sink; everything plays through it.
    #[default]
    System,
    /// Leave the default sink alone; only matching apps are moved to us.
    Apps { rules: Vec<AppRule> },
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct AppRule {
    /// Matches `application.name` or `application.process.binary`
    /// (case-insensitive, exact).
    pub app: String,
    pub sink: SinkChoice,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum SinkChoice {
    /// "Audivane DSP": full chain.
    Dsp,
    /// "Audivane Direct": bit-exact, no DSP.
    Direct,
    /// Whatever the session default is (unroute).
    Default,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum RouteTarget {
    Node(u32),
    App(String),
}
