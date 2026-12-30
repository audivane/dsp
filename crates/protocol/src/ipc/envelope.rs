//! Request, response, event and error envelopes.

use super::*;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct Request {
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub id: u64,
    #[serde(flatten)]
    pub call: Call,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(tag = "method", content = "params", rename_all = "snake_case")]
// `SetConfig` carries a whole config; requests are rare and short-lived, so
// boxing it would only complicate the wire type for no measurable gain.
#[allow(clippy::large_enum_variant)]
pub enum Call {
    /// → [`Status`]
    Status,
    /// → [`EngineConfig`]
    GetConfig,
    /// Replace the whole config (validated, persisted, applied). → `null`
    SetConfig(EngineConfig),
    /// Set or clear chain A's live codec stage. → `null`
    SetCodec(Option<crate::CodecConfig>),
    /// Set or clear the headphone crossfeed of chain A. → `null`
    SetCrossfeed(Option<CrossfeedConfig>),
    /// Set or clear the EQ of chain A. → `null`
    SetEq(Option<EqProfile>),
    /// Set chain A's convolution items. → `null`, or `{"notes": [..]}`
    /// with the convolution warnings ([`Status::conv_warnings`]) when there
    /// are any.
    SetConvolution(
        #[serde(deserialize_with = "crate::deserialize_conv_list")] Vec<ConvolutionConfig>,
    ),
    /// Set the convolution guards (`convolution_safety`: boost cap,
    /// subsonic limit). → `null`, or `{"notes": [..]}` as
    /// [`Self::SetConvolution`].
    SetConvolutionSafety(ConvolutionSafety),
    /// → `null`
    SetUpsampler(UpsamplerConfig),
    /// Set pitch shifting for chain A. → `null`
    SetPitch(PitchConfig),
    /// Select a local Speaker Lab export or clear the stage. → `null`
    SetSpeaker(Option<crate::SpeakerConfig>),
    /// Start a tuning scan of the playing source, or restart the one
    /// running: it listens to the source ahead of Stems and speed and
    /// reports in [`Status::tuning`]. Nothing is applied. → the new scan
    /// id (a number)
    DetectTuning,
    /// Set or clear the harmonic distortion stage of chain A. → `null`
    SetHarmonics(Option<HarmonicsConfig>),
    /// The built-in harmonics layer presets. → `Vec<HarmonicsPreset>`
    HarmonicsPresets,
    /// The built-in harmonics system presets (whole stages). →
    /// `Vec<HarmonicsSystem>`
    HarmonicsSystems,
    /// The built-in runtime circuit presets ([`crate::circuit`]). →
    /// `Vec<CircuitPreset>`
    HarmonicsCircuitPresets,
    /// The current fit source fingerprints by device ID for this wiring.
    HarmonicsFitSources { config: HarmonicsConfig },
    /// The input gain, dB, for this wired stock approximation to reach
    /// its curve's edge at full scale. Does not change the live wiring.
    HarmonicsStockCurveGain {
        config: HarmonicsConfig,
        device_id: String,
    },
    /// Start an offline fit of a device in this wiring. Returns a job ID.
    HarmonicsFitStart {
        config: HarmonicsConfig,
        device_id: String,
    },
    /// Observe a fit job. The result does not mutate the live wiring.
    HarmonicsFitPoll { job: String },
    /// Cancel a circuit fit when the editor leaves or no longer needs it.
    HarmonicsFitCancel { job: String },
    /// Install the fit if its source and previous approximation still match.
    HarmonicsFitApply { job: String },
    /// Import custom circuit deck text into a checked draft, off the
    /// control thread: parse, build and run the offline gate at the
    /// solver rate and double rate. Nothing in the live config changes.
    /// A newer import on the same connection stops this one, which then
    /// answers `SUPERSEDED`. →
    /// [`CustomCircuitDraft`]
    HarmonicsCustomImport {
        /// Request a v2 circuit with this drive policy.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "ts", ts(optional))]
        expert: Option<crate::CustomCircuitExpert>,
        /// Measure a fit-only draft on the larger offline solver. No live admission.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "ts", ts(optional))]
        quick_fit: Option<bool>,
        /// The deck (ASCII, at most 16 KiB, 256 lines of 256 bytes).
        text: String,
        /// The tier to admit at (default Standard). Custom circuits
        /// require Standard or higher.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "ts", ts(optional))]
        solver_rate: Option<crate::CircuitSolverRate>,
        /// The output rate the tier resolves against, Hz (default: the
        /// current output rate, else 48000).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "ts", ts(optional))]
        output_rate: Option<u32>,
        /// What `.out` drives (default: 100 kOhm for a line output, the
        /// default speaker archetype for a speaker output).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "ts", ts(optional))]
        load: Option<crate::LoadRef>,
    },
    /// Clear the latch of every playing custom circuit muted as unstable
    /// ([`crate::ipc::Status::custom_circuit_faults`]), with the config
    /// unchanged: each lane starts again from its settled rest on its next
    /// tick. → the number of devices that were latched (`u32`).
    HarmonicsCustomReset,
    /// Readouts of a harmonics config (default: chain A's; off when it has
    /// none) at the current output rate (else 96 kHz): level change, peak
    /// gain, and harmonics, THD and GedLee Gm at 0 and −18 dBFS (with
    /// `sweep`, also −40..=0 dBFS in 2 dB steps, and 20 Hz–20 kHz at 0 and
    /// −18 dBFS).
    /// Computed on the control thread, nothing changes. →
    /// [`HarmonicsReadout`]
    HarmonicsReadout {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "ts", ts(optional))]
        config: Option<HarmonicsConfig>,
        /// Only measure clip calibration, returning HarmonicsClipReadout.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        #[cfg_attr(feature = "ts", ts(as = "Option<bool>", optional))]
        clip_only: bool,
        /// Also read sines every 2 dB from -40 to 0 dBFS (`sweep`), and
        /// harmonics against frequency (`freq_sweep`).
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        #[cfg_attr(feature = "ts", ts(as = "Option<bool>", optional))]
        sweep: bool,
        /// With `sweep`: run the level sweeps (`sweep`, `under_load`) at
        /// this one tone, Hz (10..=20000; default 1 kHz and 40 Hz).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "ts", ts(optional))]
        sweep_freq_hz: Option<f64>,
        /// With `sweep`: run `freq_sweep` at this one level, dBFS
        /// (−120..=0; default 0 and −18 dBFS).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "ts", ts(optional))]
        sweep_level_dbfs: Option<f64>,
    },
    /// The distortion spectrum of a harmonics config (default: chain A's;
    /// off when it has none) for a sine at `freq_hz` (10 Hz to 0.45 × the
    /// rate; snapped to the analysis grid) and `level_dbfs` (−120..=0) at the
    /// current output rate (else 96 kHz): the tone runs through the stage in
    /// steady state, every harmonic and alias where it lands, relative to the
    /// fundamental out. `traces` picks what runs (empty: the whole stage);
    /// see [`HarmonicsSpectrumTrace`]. Computed on the control thread,
    /// nothing changes. → [`HarmonicsSpectrum`]; with `range_hz` (low, high
    /// Hz), each line's bins over that range from the cache instead (at most
    /// 8192, from its low end) → [`HarmonicsSpectrumBins`]
    HarmonicsSpectrum {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "ts", ts(optional))]
        config: Option<HarmonicsConfig>,
        freq_hz: f64,
        level_dbfs: f64,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        #[cfg_attr(
            feature = "ts",
            ts(as = "Option<Vec<HarmonicsSpectrumTrace>>", optional)
        )]
        traces: Vec<HarmonicsSpectrumTrace>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "ts", ts(optional))]
        range_hz: Option<[f64; 2]>,
    },
    /// The harmonics stage's live view: what the stage of the side playing
    /// does to the music now (the latest analysis frame; latest wins, cheap).
    /// Each call also keeps the analysis on for a few seconds
    /// ([`HARMONICS_LIVE_HOLD_MS`]): nothing is copied or analysed while
    /// nobody calls. → [`HarmonicsLive`]
    HarmonicsLive,
    /// Configure the shared post-volume limiter. → `null`
    SetLimiter(crate::LimiterConfig),
    /// Turn all DSP off/on without losing the settings. → `null`
    SetDspEnabled { enabled: bool },
    /// Set chain A's output format and dither (`chain.output`; chain B
    /// follows). → `null`
    SetOutput(crate::OutputConfig),
    /// Set the DAC sample formats to try, in order (`formats`). → `null`
    SetFormats(Vec<SampleFormat>),
    /// Feed PCM zeros to the owned DACs while idle (Linux). → `null`
    SetKeepDacAwake { enabled: bool },
    /// Set the browser output ring's lead mode (Live, Safe or render ahead)
    /// and reopen the ring at the new depth. Only the browser output driver
    /// (wasm) supports it. → `null`
    SetLeadMode(LeadMode),
    /// Set the rate policy (`rate`: allowed rates, default rate, following,
    /// conflicts). → `null`
    SetRate(RatePolicy),
    /// Set the output device (`device`; empty: the default playback
    /// device). → `null`
    SetDevice {
        device: String,
        /// Its output pair ([`EngineConfig::output_channels`]; `[0, 1]`:
        /// the first two). Left out: kept for the same device, the first
        /// two for another one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "ts", ts(optional))]
        output_channels: Option<OutputChannels>,
    },
    /// Configure chain B for A/B (None disables A/B).
    ///
    /// Chain B's `upsampler`, `limiter` and `output` always follow chain A; differing
    /// values are replaced (never rejected). → [`AbStatus`], plus an optional
    /// `"notes"` array of strings when chain B was realigned with chain A.
    SetAb(Option<AbConfig>),
    /// → [`AbStatus`]
    AbSelect {
        side: AbSide,
        #[serde(default = "default_fade")]
        crossfade_ms: f64,
    },
    /// Blind test mask (`{enabled}`, not persisted). While set,
    /// [`AbStatus::current`] is `None`, [`AbStatus::blind`] is true, the
    /// overs read 0, `ab_select` replies without the side and `ab_measure`
    /// cannot start. Cleared by `{enabled: false}`, `set_ab`, or A/B turning
    /// off. → [`AbStatus`]
    AbBlind { enabled: bool },
    /// Measured level matching ("Match to this track"). `{max_seconds}`
    /// ([`AB_MEASURE_SECONDS`]) starts measuring both sides while playback
    /// continues at the current offset; the offset locks into
    /// [`LevelMatch::Measured`] once it is stable or at `max_seconds` of
    /// gated audio. `{accept: true}` locks the running value now,
    /// `{cancel: true}` stops and keeps the current level. → [`AbStatus`]
    AbMeasure {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "ts", ts(optional))]
        max_seconds: Option<f64>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        #[cfg_attr(feature = "ts", ts(as = "Option<bool>", optional))]
        cancel: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        #[cfg_attr(feature = "ts", ts(as = "Option<bool>", optional))]
        accept: bool,
    },
    /// Set output volume, balance, and mute, unconditionally (the CLI).
    /// → [`VolumeStatus`]
    SetVolume {
        volume_db: f64,
        balance_db: f64,
        muted: bool,
    },
    /// Compare-and-set of volume, balance and mute: applies only on the daemon
    /// process `if_instance` names (else [`RpcError::STALE_INSTANCE`]) while the
    /// level state is at `if_revision` (else [`RpcError::STALE_REVISION`]).
    /// Only the fields present change, the rest keeping their value at the
    /// guarded revision, so a gesture writes only what it edits. A separate
    /// method, so an older daemon refuses it instead of applying it
    /// unconditionally. → [`VolumeStatus`]
    SetVolumeGuarded {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "ts", ts(optional))]
        volume_db: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "ts", ts(optional))]
        balance_db: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "ts", ts(optional))]
        muted: Option<bool>,
        if_instance: String,
        #[cfg_attr(feature = "ts", ts(type = "number"))]
        if_revision: u64,
    },
    /// Read the hardware level of each DAC Audivane plays on (the master,
    /// then the followers; outputs on one card share one entry) from its
    /// mixer. Linux; it works whether or not Audivane holds the DAC.
    /// → `HardwareVolume[]`
    GetHardwareVolume,
    /// Set one DAC's hardware level, dB: `device` is the master's or a
    /// follower's (any output on that card). Rounded down to a card step
    /// and clamped to the element's audible range (never its mute step),
    /// then read back. Calls for a card that arrive while a write to it
    /// runs wait, and only the newest of them is written. Nothing is
    /// stored; the card keeps the level. → [`HardwareVolume`]
    SetHardwareVolume {
        device: String,
        card_token: String,
        level_db: f64,
    },
    /// Move the DAC's hardware volume one audible step in this direction.
    /// Same output addressing and reply as `set_hardware_volume`.
    StepHardwareVolume {
        device: String,
        card_token: String,
        up: bool,
    },
    /// Enable, disable, or change the varispeed stage without rebuilding
    /// the DSP chain. Omitted fields keep their current configured value;
    /// explicit `null` values are rejected. → [`VarispeedStatus`]
    SetVarispeed {
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "deserialize_some"
        )]
        #[cfg_attr(feature = "ts", ts(optional))]
        enabled: Option<bool>,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "deserialize_some"
        )]
        #[cfg_attr(feature = "ts", ts(optional))]
        speed: Option<f64>,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "deserialize_some"
        )]
        #[cfg_attr(feature = "ts", ts(optional))]
        ramp_ms: Option<f64>,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "deserialize_some"
        )]
        #[cfg_attr(feature = "ts", ts(optional))]
        keep_pitch: Option<bool>,
    },
    /// Stem playback: enable, choose the model, layout and precision, or
    /// edit the mix live (no chain rebuild). Omitted fields keep their value;
    /// explicit `null` values are rejected. An empty `model` chooses none. `controls` replaces the listed
    /// stems' controls in `bank` (default: the layout's bank); `reset`
    /// first returns that bank to neutral. `residual` and `fallback` set
    /// those fields. `retry` loads again a stage that stopped (overloaded,
    /// an error, or a model held back after the engine stopped
    /// unexpectedly); without it such a stage stays off through mix edits
    /// (turning on, or another model, layout or precision, also loads
    /// again). Unknown fields (such as an older client's `practice`) are
    /// ignored. → [`StemsStatus`]
    SetStems {
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "deserialize_some"
        )]
        #[cfg_attr(feature = "ts", ts(optional))]
        enabled: Option<bool>,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "deserialize_some"
        )]
        #[cfg_attr(feature = "ts", ts(optional))]
        model: Option<String>,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "deserialize_some"
        )]
        #[cfg_attr(feature = "ts", ts(optional))]
        layout: Option<StemsLayout>,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "deserialize_some"
        )]
        #[cfg_attr(feature = "ts", ts(optional))]
        precision: Option<StemsPrecision>,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "deserialize_some"
        )]
        #[cfg_attr(feature = "ts", ts(optional))]
        bank: Option<StemsLayout>,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "deserialize_some"
        )]
        #[cfg_attr(feature = "ts", ts(optional))]
        controls: Option<std::collections::BTreeMap<StemName, StemControl>>,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "deserialize_some"
        )]
        #[cfg_attr(feature = "ts", ts(optional))]
        reset: Option<bool>,
        /// The residual's gain and mute (`StemsConfig.residual`).
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "deserialize_some"
        )]
        #[cfg_attr(feature = "ts", ts(optional))]
        residual: Option<StemControl>,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "deserialize_some"
        )]
        #[cfg_attr(feature = "ts", ts(optional))]
        fallback: Option<StemsFallback>,
        /// Load again a stage that stopped (the Retry button).
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        #[cfg_attr(feature = "ts", ts(as = "Option<bool>", optional))]
        retry: bool,
    },
    /// Installed stem models. → `Vec<`[`StemsModelInfo`]`>`
    ListStemsModels,
    /// Import a model from a folder (an Audivane stems package: ONNX graphs
    /// plus their JSON description). Only `.onnx` and `.json` files are
    /// read; nothing in the folder is executed. Runs in the background:
    /// progress and the result are in `Status.stems.import`. → `{"import": n}`
    ImportStemsModel { path: String },
    /// Remove an installed model. Refused while it is selected. → `null`
    RemoveStemsModel { id: String },
    /// The uploaded files in the box's uploads folder and what keeps each
    /// needed. Read-only, beyond a config snapshot. → [`UploadsList`]
    UploadsList,
    /// Remove one uploaded file or room bundle by its path in the uploads
    /// folder. Refused while live configuration references it or while a
    /// filter builds; presets need `ignore_presets`. → `null`
    UploadsRemove {
        path: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        #[cfg_attr(feature = "ts", ts(as = "Option<bool>", optional))]
        ignore_presets: bool,
    },
    /// Current limit and any CPU recommendation. → [`FollowerLimit`]
    GetFollowerLimit,
    /// Park excess followers in saved order. Returning slots stay muted. → [`FollowerLimit`]
    SetMaxFollowers { max_followers: u32 },
    /// Multi-device: add, edit or remove a follower (`outputs.followers`) live,
    /// without rebuilding the master. A new follower starts muted, following
    /// at the current main level unless overridden. A returning calibrated
    /// follower keeps its saved level and following choice. `remove: true`
    /// removes it. Omitted fields on existing followers are kept. → [`OutputsStatus`]
    SetFollower {
        device: String,
        /// Require this existing follower at exactly `device`, including
        /// for removal. A mismatch returns [`RpcError::STALE_REVISION`].
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "deserialize_some"
        )]
        #[cfg_attr(feature = "ts", ts(optional))]
        if_output_id: Option<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        #[cfg_attr(feature = "ts", ts(as = "Option<bool>", optional))]
        remove: bool,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "deserialize_some"
        )]
        #[cfg_attr(feature = "ts", ts(optional))]
        enabled: Option<bool>,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "deserialize_some"
        )]
        #[cfg_attr(feature = "ts", ts(optional))]
        trim_ms: Option<f64>,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "deserialize_some"
        )]
        #[cfg_attr(feature = "ts", ts(optional))]
        volume_db: Option<f64>,
        /// Its output pair ([`FollowerConfig::output_channels`]; `[0, 1]`:
        /// the first two).
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "deserialize_some"
        )]
        #[cfg_attr(feature = "ts", ts(optional))]
        output_channels: Option<OutputChannels>,
        /// Whether it follows the master's level
        /// ([`FollowerConfig::follow_volume`]).
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "deserialize_some"
        )]
        #[cfg_attr(feature = "ts", ts(optional))]
        follow_volume: Option<bool>,
        /// The follower's own chain: a JSON merge patch over chain A
        /// ([`FollowerConfig::chain_patch`]); `{}` clears it (chain A).
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "deserialize_patch_edit"
        )]
        #[cfg_attr(feature = "ts", ts(optional, type = "Record<string, unknown>"))]
        chain_patch: Option<serde_json::Value>,
        /// Its device period, ms ([`FollowerConfig::period_ms`]); `0`: the
        /// default again.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "deserialize_some"
        )]
        #[cfg_attr(feature = "ts", ts(optional))]
        period_ms: Option<f64>,
    },
    /// Follower EQ ownership and resolved profiles. → [`OutputEqState`]
    GetOutputEq,
    /// Edit one existing follower using a current [`OutputEqState`] revision.
    /// Supply a complete profile only for `own`. → [`OutputEqState`]
    SetOutputEq {
        output_id: String,
        revision: String,
        mode: OutputEqMode,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "deserialize_output_eq_profile"
        )]
        #[cfg_attr(feature = "ts", ts(optional))]
        profile: Option<EqProfile>,
    },
    /// → `Vec<StreamInfo>`
    ListStreams,
    /// Every preset: the global ones (`part: null`) and each page's own,
    /// sorted by part (globals first), then name. → `Vec<PresetInfo>`
    ListPresets,
    /// `part` picks a page's presets; absent = a global preset. → [`Preset`]
    GetPreset {
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "ts", ts(optional))]
        part: Option<PresetPart>,
    },
    /// Save chain A as a preset and make it active. With `part`, a page's
    /// preset holding that part only; without, a global preset holding
    /// `parts` (absent = every part). With `overwrite: false` an existing
    /// preset is refused. → [`PresetInfo`]
    SavePreset {
        name: String,
        #[serde(default)]
        overwrite: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "ts", ts(optional))]
        part: Option<PresetPart>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "ts", ts(optional))]
        parts: Option<Vec<PresetPart>>,
    },
    /// Validate a preset, apply the parts it holds to chain A (the others
    /// stay as they are) and make it active. → `null`
    LoadPreset {
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "ts", ts(optional))]
        part: Option<PresetPart>,
    },
    /// Reset one page's part of chain A to its defaults (the room
    /// calibration's convolution item stays) and clear that page's active
    /// preset name, so the next save names a new preset. → `null`
    BlankPreset { part: PresetPart },
    /// → `null`
    DeletePreset {
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "ts", ts(optional))]
        part: Option<PresetPart>,
    },
    /// → [`PresetInfo`]
    RenamePreset {
        from: String,
        to: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "ts", ts(optional))]
        part: Option<PresetPart>,
    },
    /// Parse Equalizer APO / AutoEQ text into a new EQ preset (`part: eq`;
    /// an existing name is replaced). Does not load it. → [`PresetInfo`]
    ImportApo { name: String, text: String },
    /// → `Vec<DeviceInfo>` (from `/proc/asound`; nothing is opened)
    ListDevices,
    /// Say which card each output is, when identical DACs moved USB ports
    /// and the daemon cannot tell them apart ([`Status::unresolved_devices`]):
    /// every assignment at once, so two outputs can swap. Each output's
    /// identity is taken again from the card it now names. → `null`
    AssignDevices { assignments: Vec<DeviceAssignment> },
    /// Move one stream (by PipeWire node id) or every stream of an app. → `null`
    Route {
        target: RouteTarget,
        sink: SinkChoice,
    },
    /// Set one app stream's level and/or mute by PipeWire node id, on a stream
    /// playing on one of our sinks. The level is capped by
    /// `volume.guard.stream_max_db` and becomes the level the guard holds;
    /// without either field it only reports the stream. → [`StreamVolume`]
    SetStreamVolume {
        node: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "ts", ts(optional))]
        volume_db: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "ts", ts(optional))]
        muted: Option<bool>,
    },
    /// → `null`
    SetRoutingMode(RoutingMode),
    /// → `Option<NowPlaying>`
    NowPlaying,
    /// Play a known signal through the Direct path and verify the bytes handed
    /// to ALSA. → [`SelfTestResult`]
    SelfTest,
    /// Start a measurement: play a WAV file straight to chosen output
    /// channels, other streams muted, the DACs kept awake. Returns once it
    /// is accepted (the file checked); [`Call::MeasureStatus`] follows it.
    /// → [`MeasureStatus`]
    MeasurePlay(MeasurePlayRequest),
    /// Stop the running measurement (the file fades out, the mute lifts).
    /// Without one, the last run's status. → [`MeasureStatus`]
    MeasureStop,
    /// The running (or last) measurement. → [`MeasureStatus`]
    MeasureStatus,
    /// Reserve, start, inspect or stop a specifically named run.
    /// → [`MeasureRunReply`]
    MeasureRun(MeasureRunRequest),
    /// Load a room-calibration bundle (a manifest of per-device filter
    /// matrices, gains and trims), replacing the loaded one: everything is
    /// checked first and applied as one config edit; on any error nothing
    /// changes. → [`CalibrationStatus`], its `warnings` including the load's
    /// notes and the convolution warnings
    BundleLoad { path: String },
    /// Remove the loaded calibration: exactly what it installed, the
    /// followers' trims and patches put back. → `null`
    BundleUnload,
    /// The loaded calibration. → `Option<CalibrationStatus>`
    BundleShow,
    /// A/B of calibrations on the master: side B is chain A with the
    /// bundle at `path` in place of the loaded one (`null`: without a
    /// calibration). → [`AbStatus`] (plus `notes`)
    BundleAb {
        #[serde(default)]
        path: Option<String>,
    },
    /// Set the level of one part of the loaded calibration: its item's
    /// gain, dB (`-60..=24`; `null`: back to the manifest's). `device`
    /// names a follower part; left out (or `"master"`), the master's. A
    /// chain edit: the boost cap counts it, and over it nothing changes.
    /// → [`CalibrationStatus`], its `warnings` including the convolution
    /// warnings
    BundleGain {
        #[serde(default)]
        device: Option<String>,
        gain_db: Option<f64>,
    },
    /// Switch the loaded room calibration on or off. Off, its items are
    /// placed disabled and each calibrated follower is muted (its own
    /// `enabled` is kept); on, they play again. One config edit: the
    /// convolution guards hold it, and on an error nothing changes. →
    /// [`CalibrationStatus`], its `warnings` including the convolution
    /// warnings
    BundleEnable { on: bool },
    /// The frequency response of a chain's convolution items, each alone
    /// and combined per output, from the IRs the engine plays (resampled to
    /// the current graph rate, else the default rate, every gain applied).
    /// `side: "b"` is A/B side B's chain; `device` a follower's own chain
    /// (its `chain_patch` applied); default chain A on the master. Read-only,
    /// off the mutation lock; cached per loaded IRs and rate. →
    /// [`ConvResponse`]
    ConvResponse {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "ts", ts(optional))]
        side: Option<AbSide>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "ts", ts(optional))]
        device: Option<String>,
    },
    /// Measure the response of the engine's own upsampler for a design.
    ///
    /// Defaults: chain A's upsampler config and the current graph rate (else
    /// 44100 Hz). Runs off the control/mutation lock; long kernels take a
    /// moment. → [`UpsamplerResponse`]
    UpsamplerResponse {
        #[serde(default)]
        config: Option<UpsamplerConfig>,
        #[serde(default)]
        source_rate: Option<u32>,
        /// Also evaluate this frequency window directly from the measured
        /// impulse (zoom). Reuses the cached measurement.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        window: Option<ResponseWindowRequest>,
        /// For a tunable cascade: measure this stage alone (0 = the input
        /// side), its own design as the whole list at `source_rate` uses
        /// it, at the rates it runs at (input `source_rate x 2^stage`,
        /// output twice that). The window then runs to that stage's
        /// output Nyquist. Left out: the whole list.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "ts", ts(optional))]
        stage: Option<u32>,
    },
    /// The filter design a catalogue preset (or `recommended`) expands
    /// to, with `based_on` set to the name: the starting point of "Edit as
    /// custom". → [`crate::StoredDesign`]
    ResolveDesign { preset: String },
    /// Check a design without designing its kernel (cheap enough to call as
    /// the user types): field bounds and, at each allowed source rate (or only
    /// `source_rate`), ratio rules and budgets. `target` defaults to chain A's;
    /// the output format, dither, A/B pipeline count and block size come from
    /// the config. Nothing changes. → [`DesignCheck`]
    CheckDesign {
        design: crate::StoredDesign,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "ts", ts(optional))]
        target: Option<crate::RateTarget>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "ts", ts(optional))]
        source_rate: Option<u32>,
    },
    /// Meters once (the same snapshot the `meters` event carries). → [`Meters`]
    Meters,
    /// Give the DAC back to WirePlumber (engine idles). → `null`
    ReleaseDevice,
    /// Take the DAC again. → `null`
    AcquireDevice,
    /// Windows: hear this active input instead of the one playing (see
    /// [`WindowsEndpointStatus::inputs`]). It keeps the DAC until it
    /// stops. An input with no audio now is ignored. → `null`
    PlayWindowsInput {
        sink: SinkChoice,
        source: WindowsInputSource,
    },
    /// Start receiving events on this connection. → `null`
    Subscribe { topics: Vec<Topic> },
    /// Stop the daemon. → `null`
    Shutdown,
}

fn default_fade() -> f64 {
    10.0
}

/// Deserialize a present field as `Some(T)`, rejecting explicit `null` while
/// letting `#[serde(default)]` yield `None` when the key is omitted.
pub(super) fn deserialize_some<'de, T, D>(deserializer: D) -> Result<Option<T>, D::Error>
where
    T: Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    T::deserialize(deserializer).map(Some)
}

/// EqProfile accepts sparse legacy files. An output edit must send the
/// full linked layer so a merge patch cannot silently reset that layer.
fn deserialize_output_eq_profile<'de, D>(deserializer: D) -> Result<Option<EqProfile>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    for key in ["name", "version", "preamp_db", "linked_enabled", "bands"] {
        if value.get(key).is_none() {
            return Err(serde::de::Error::missing_field(key));
        }
    }
    serde_json::from_value(value)
        .map(Some)
        .map_err(serde::de::Error::custom)
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct Response {
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub id: u64,
    #[serde(flatten)]
    pub result: Outcome,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Ok(serde_json::Value),
    Error(RpcError),
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct RpcError {
    pub code: i32,
    pub message: String,
}

impl RpcError {
    pub const PARSE: i32 = -32700;
    pub const INVALID_REQUEST: i32 = -32600;
    pub const INVALID_PARAMS: i32 = -32602;
    pub const INTERNAL: i32 = -32603;
    /// The engine cannot do this in its current state (e.g. device released).
    pub const BAD_STATE: i32 = 1;
    /// Device/ALSA/PipeWire failure.
    pub const IO: i32 = 2;
    /// `set_volume_guarded`'s `if_instance` names another daemon process:
    /// the change was made against a daemon that has since restarted.
    pub const STALE_INSTANCE: i32 = 3;
    /// A guarded mutation's revision or follower binding changed since
    /// the client read it.
    pub const STALE_REVISION: i32 = 4;
    /// A slow read-only call (`harmonics_readout`, `harmonics_spectrum`,
    /// `upsampler_response`)
    /// was still queued when a newer call of the same method arrived on the
    /// same connection: it is answered with this instead of being computed.
    pub const SUPERSEDED: i32 = 5;
}

/// Server push, only after `subscribe`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(tag = "event", content = "data", rename_all = "snake_case")]
// `Config` carries a whole `EngineConfig`; event values are short-lived and
// serialized immediately, so a box would only complicate the wire type.
#[allow(clippy::large_enum_variant)]
pub enum Event {
    Meters(Meters),
    Status(Status),
    Streams(Vec<StreamInfo>),
    NowPlaying(Option<NowPlaying>),
    /// The whole config, after any change from any client (or a file load).
    Config(EngineConfig),
    /// The preset list, after a create/delete/rename/import/save.
    Presets(Vec<PresetInfo>),
    /// A live spectrum frame, only while someone subscribes to
    /// [`Topic::Spectrum`].
    Spectrum(Spectrum),
    /// The DSP chain needed more CPU than real time and the engine fell
    /// back to a lighter one (one event per fallback step), sent to
    /// [`Topic::Status`] subscribers. [`Status::overload`] carries it while
    /// the fallback is in effect.
    Overload(OverloadReport),
    /// The playback device list (as `list_devices` returns it), after a
    /// sound card came or went, or the configured device changed.
    Devices(Vec<DeviceInfo>),
}

/// What the engine did about a DSP overload.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum OverloadAction {
    /// Varispeed's processing budget pinned at half the period, whatever
    /// the load measures (its speed range narrows to what that sustains).
    VarispeedBudget,
    /// Varispeed held at 1× (the requested speed is kept).
    VarispeedUnity,
    /// Varispeed switched off (the request is kept); it stays off while a
    /// later step runs.
    VarispeedOff,
    /// Turned A/B off, keeping chain A (the first step of the chain while
    /// A/B is on; the later steps keep it off).
    AbOff,
    /// Reduced an Auto Circuit solver rate while keeping the DAC rate.
    CircuitSolverRate,
    /// Went back to the last upsampler setting that ran without overload
    /// in this daemon run.
    Reverted,
    /// Turned the upsampler off.
    UpsamplerOff,
    /// Kept the output rate with the engine bypass resampler's design (the
    /// device plays neither a rate at x1 nor one the bypass resampler
    /// converts to).
    LightUpsampler,
    /// Played the bypass path (DSP off; through the engine bypass
    /// resampler where the device lacks the rate).
    Bypass,
    /// Raised the browser output ring's lead (Live to Safe, or Safe to
    /// render ahead) before shedding DSP stages. Wasm output only.
    RaiseLead,
    /// Nothing lighter is left (already bypassing).
    None,
    /// A circuit already at its minimum solver tier was over budget. It
    /// keeps running there and nothing was switched; its fitted
    /// Approximation runs much lighter ([`OverloadReport::message`] names
    /// it). The report stays until the Harmonics config or the output rate
    /// changes.
    CircuitFloor,
    /// Recommended at the same target, at one source rate: the per-rate
    /// plan's fallback where the requested design does not build
    /// ([`RateFallbackCause::Design`]); never an overload step.
    Recommended,
}

/// A DSP overload and the fallback the engine applied. The saved config is
/// unchanged: the requested setting stays in `get_config`; the engine runs
/// the fallback until the upsampler (or, after a bypass, any chain
/// setting) is changed or the daemon restarts. Published once the engine
/// accepted the fallback config; `applied` turns true (with another
/// `overload` event) once the audio thread runs it (a step that needs a
/// device reopen lands later).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct OverloadReport {
    /// The stage the step acts on: `"varispeed"` (its budget pinned, its
    /// speed capped at 1×, or the stage retired), `"upsampler"`,
    /// `"output"` (the browser output lead raised), or `"chain"` when it
    /// ran without one.
    pub stage: String,
    /// Output rate when it happened, Hz.
    pub output_rate: u32,
    /// Measured DSP load over the last second (1.0 = all of real time).
    pub load: f64,
    pub action: OverloadAction,
    /// The Circuit fallback's solver rate, Hz. Check `applied` before
    /// displaying it as the rate in use.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub solver_rate_hz: Option<u32>,
    /// Plain text for the UI.
    pub message: String,
    /// Counts fallback steps since the daemon started.
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub episode: u64,
    /// The audio thread runs the fallback (false: accepted, still landing).
    #[serde(default)]
    pub applied: bool,
    /// The source (graph) rate it was made for, Hz; 0 when unknown. The
    /// fallback is per rate: it ends when playback moves to another source
    /// rate, and that rate is then priced as over budget
    /// ([`RateFallbackCause::Overload`] in [`Status::upsampler_rates`]).
    #[serde(default)]
    pub source_rate: u32,
}

/// Where the requested upsampler runs at one source rate
/// ([`Status::upsampler_rates`]).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct RateAdmission {
    /// Source (graph) rate, Hz.
    pub source_rate: u32,
    /// The output rate the engine lands it at, Hz.
    pub output_rate: u32,
    /// The requested design's estimated load here: the fraction of one core
    /// on the busiest thread, A/B included, as the admission check prices it
    /// (compare with [`EngineLimits::cpu_share`]).
    pub load: f64,
    /// What runs here instead of the requested upsampler; absent when the
    /// requested one runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub fallback: Option<RateFallback>,
}

/// [`RateAdmission::fallback`]: the upsampler the engine builds at that source
/// rate, at the same output rate.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct RateFallback {
    /// [`OverloadAction::Reverted`] (the last upsampler setting that ran
    /// without overload), [`OverloadAction::LightUpsampler`] (the engine
    /// bypass resampler's design) or [`OverloadAction::Recommended`]
    /// (where the requested design does not build).
    pub action: OverloadAction,
    pub cause: RateFallbackCause,
    /// Its estimated load, as [`RateAdmission::load`].
    pub load: f64,
    /// Why, in a few plain words, for [`RateFallbackCause::Design`]: `too
    /// short here (needs about 1,600 taps)`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub reason: Option<String>,
}

/// Why a source rate falls back ([`RateFallback::cause`]).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum RateFallbackCause {
    /// The estimate is over [`EngineLimits::cpu_share`].
    Estimate,
    /// The requested design overloaded at this rate in this daemon run
    /// (the reactive fallback, [`Status::overload`]).
    Overload,
    /// The requested design cannot be built at this rate (too short, too
    /// long, over a design limit): a design that builds at some of its
    /// allowed rates is applied there, and plays Recommended at the others.
    Design,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum Topic {
    /// ~30 Hz.
    Meters,
    /// On change.
    Status,
    Streams,
    NowPlaying,
    /// The whole config, on change.
    Config,
    /// The preset list, on change.
    Presets,
    /// Live spectrum frames (~10-20 Hz, only computed while subscribed).
    Spectrum,
    /// The playback device list, on change (checked once a second).
    Devices,
}

// A present empty patch clears the follower override.
fn deserialize_patch_edit<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<serde_json::Value>, D::Error> {
    deserialize_chain_patch(deserializer).map(Some)
}
