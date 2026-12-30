//! Engine status, capabilities and stream meters.

use super::*;

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum EngineState {
    /// Device released or never acquired.
    Idle,
    /// Device open, graph driven, no stream playing.
    Ready,
    Playing,
    /// Reopening the device for a new rate.
    Switching,
    Error,
}

/// Owner connection to the Windows virtual audio driver.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct WindowsEndpointStatus {
    pub attached: bool,
    /// Most recent connection failure, if any, during this engine's lifetime.
    pub last_error: Option<String>,
    /// Whether the Audivane driver is installed and running. Engines that
    /// predate this field read as `installed`.
    #[serde(default)]
    pub driver: WindowsDriverState,
    /// The player outputs ("Audivane DSP", "Audivane Direct") are up.
    #[serde(default)]
    pub player_outputs: bool,
    /// The sources with audio now. One is heard; the others are muted
    /// until it stops (first come, first served) or the user plays one of
    /// them instead ([`Call::PlayWindowsInput`]).
    #[serde(default)]
    pub inputs: Vec<WindowsInput>,
    /// Extra outputs (followers) play in this engine, in either
    /// installation mode. Absent on engines that predate them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub followers_supported: Option<bool>,
    /// The source rates each input route plays on the main DAC. Absent
    /// until the DAC was probed, and again after the probe is dropped (a
    /// device, output pair, format or failed open): unknown, not none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub rates: Option<WindowsRates>,
}

/// The source rates, Hz ascending, that each Windows input route plays on
/// the main DAC: the rates whose open ladder lands on a rate the probed
/// device plays, with the DSP chain or the engine bypass resampler built
/// for that pair. An empty list means nothing plays on that route. The
/// configured allowed rates are not a limit here.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct WindowsRates {
    /// "DSP (Audivane)" in Windows: an exclusive client or the shared
    /// mix, through 384 kHz.
    pub windows_dsp: Vec<u32>,
    /// "Direct (Audivane)" in Windows, through 384 kHz. Converted by the
    /// engine where `rate.bypass_resampler` is `engine`, else native only.
    pub windows_direct: Vec<u32>,
    /// The player output "Audivane DSP", through 768 kHz.
    pub player_dsp: Vec<u32>,
    /// The player output "Audivane Direct", through 768 kHz. Native rates
    /// only: a player picks another rate itself.
    pub player_direct: Vec<u32>,
}

/// A source of audio on Windows.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct WindowsInput {
    /// `dsp` or `direct`.
    pub sink: SinkChoice,
    pub source: WindowsInputSource,
    /// This source plays; the others are muted.
    pub heard: bool,
}

/// Where a Windows input comes from.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum WindowsInputSource {
    /// The Windows outputs "DSP (Audivane)" and "Direct (Audivane)".
    Windows,
    /// The player outputs "Audivane DSP" and "Audivane Direct".
    Player,
}

/// The Audivane virtual audio driver, from setup's record
/// (`HKLM\SOFTWARE\Audivane\DriverSetup`) and the engine's attach result.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum WindowsDriverState {
    /// Running: the engine can own the Windows endpoints.
    #[default]
    Installed,
    /// Setup installed the limited version (no driver). Windows outputs,
    /// routing and endpoint volume are unavailable.
    NotInstalled,
    /// Setup installed the driver, but Windows does not run it now.
    NotLoaded { reason: String },
    /// A driver install, update or removal finishes after a restart.
    Pending,
}

/// Stage overlap on the output route currently playing.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct StageOverlapStatus {
    pub state: StageOverlapState,
    /// Requested span, in source frames. 0 means off.
    pub requested_frames: u32,
    /// Extra delay of the chain playing now, in output frames. This delay
    /// already contributes to the chain delay and total latency.
    pub delay_out_frames: u32,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum StageOverlapState {
    /// The request is off and no extra delay is applied.
    Off,
    /// Requested, but the running route has no overlap delay.
    Unavailable,
    /// Stage overlap is applying delay on the running route.
    Active,
}

/// Rate-specific interpretation of an enabled tilt stage (`tilt` and
/// `tilt_high`): the first enabled section's start, the last one's effective
/// end. This describes the requested chain at the current graph rate, even
/// while idle.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct TiltStatus {
    pub sample_rate: u32,
    pub effective_start_hz: f64,
    pub effective_end_hz: f64,
    pub clamp_note: Option<String>,
    /// An unusable effective band or pivot, or a design that fails at this
    /// rate. A chain build returns this error; the bounds alone do not imply
    /// that a filter is running.
    pub error: Option<String>,
}

/// A Harmonics side's output calibration for the load in use: the system's
/// level against Harmonics off on small signals, measured in the background
/// with the listener's load when the system, the load or the rate changes,
/// and taken back out as a live gain at the end of the path (ramped, no
/// rebuild).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct LoadCalibrationStatus {
    /// The requested path's correction, dB (minus the level measured;
    /// 0 while pending or if the measurement failed).
    pub load_calibration_db: f64,
    /// The measurement for the requested path has not landed yet.
    pub load_calibration_pending: bool,
}

/// The largest estimated contributor to one output's callback.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum CpuStage {
    Codec,
    Harmonics,
    Upsampling,
    RoomCorrection,
    Binaural,
    Output,
}

/// Advisory CPU projection for the chain playing at this output's landing.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct CpuProjection {
    /// Fraction of the callback deadline. Absent while Harmonics is being probed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub load: Option<f64>,
    pub dominant_stage: CpuStage,
    /// A High or Highest pin is playing and recent render load exceeded the budget.
    pub pinned_solver_overload: bool,
}

/// Windows' shared-mode mix format on the two Audivane render endpoints.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct WindowsSharedFormat {
    pub requested_rate: u32,
    pub dsp: WindowsSharedEndpointFormat,
    pub direct: WindowsSharedEndpointFormat,
}

/// Main PCM settings negotiated by ALSA, in frames at the output rate.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct AlsaBuffer {
    pub period_frames: u32,
    pub buffer_frames: u32,
}

/// The format Windows reported after the last check of this endpoint.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct WindowsSharedEndpointFormat {
    pub rate: Option<u32>,
    pub format: Option<String>,
    /// Windows changed a format that Audivane had already applied.
    pub overridden: bool,
    pub error: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct Status {
    /// The daemon can run the packaged AAC, MP3, MP2 and Vorbis workers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub codec_workers: Option<bool>,
    /// Latched fault of the live encoder or decoder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub codec_fault: Option<String>,
    /// Latched fault of the live Speaker Lab renderer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub speaker_fault: Option<String>,
    pub version: String,
    /// The reservation-based measurement API is available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub measure_run: Option<bool>,
    /// Scoped measurement playback enforces `expect.output_pairs`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub measure_output_pairs: Option<bool>,
    /// On Windows, the open main output's endpoint ID for `expect.output_pairs`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub measure_output_device: Option<String>,
    pub state: EngineState,
    pub device: String,
    /// Last error, if `state == Error` (or a recent recoverable one).
    pub error: Option<String>,
    /// Negotiated ALSA format, when open (`None` in `Error` after a failed
    /// open or switch).
    pub format: Option<SampleFormat>,
    /// Graph (source) rate.
    pub graph_rate: u32,
    /// DAC rate (graph_rate × ratio).
    pub output_rate: u32,
    /// Integer upsampling ratio; 0 while a rational ratio runs (see
    /// [`Self::rate_ratio`]).
    pub ratio: u32,
    /// DAC rate / graph rate, reduced (`{up: 160, down: 147}` for 44.1k →
    /// 48k, `{up: 1, down: 2}` for 192k → 96k).
    #[serde(default)]
    pub rate_ratio: crate::RateRatio,
    /// Graph quantum in frames at `graph_rate`. Uses the engine's
    /// estimate before the graph has negotiated a quantum.
    pub quantum: u32,
    /// Negotiated main buffer during Linux playback. The device can round
    /// both the requested period size and the buffer capacity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub alsa_buffer: Option<AlsaBuffer>,
    /// End-to-end added latency (DSP + buffers), ms: the ALSA output buffer
    /// delay plus [`Self::filter_latency_ms`], the varispeed stage and the
    /// multi-device alignment (`outputs.alignment_ms`).
    pub latency_ms: f64,
    /// The part of [`Self::latency_ms`] from the active chain (filter delay
    /// and any stage overlap buffering), ms. 0 on the Direct sink or with
    /// DSP off, where the chain is not in the path.
    #[serde(default)]
    pub filter_latency_ms: f64,
    /// Fractional bridges on the active DSP chain, sides A and B.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub fractional_bridges: Option<[Option<crate::design::FractionalBridge>; 2]>,
    /// Requested and applied stage overlap. Omitted by older daemons.
    #[serde(default)]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub stage_overlap: Option<StageOverlapStatus>,
    /// The convolution's own delay in the active chain, ms at the graph
    /// rate: the IRs' bulk delay as the engine runs them (where the largest
    /// one peaks, after resampling to the graph rate and combining) plus
    /// the convolver's partition block. The block is in
    /// [`Self::filter_latency_ms`]; the bulk delay is the IRs' own and is
    /// not. 0 without convolution, on the Direct sink or with DSP off.
    /// With a calibration bundle: the master's convolution only (each
    /// follower's latency is in `outputs`). The playing side's in A/B.
    #[serde(default)]
    pub conv_latency_ms: f64,
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub xruns: u64,
    /// DSP time per cycle / cycle period, 0..1.
    pub dsp_load: f64,
    /// Advisory CPU price for the active DSP landing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub cpu_projection: Option<CpuProjection>,
    /// Every lane of every custom Harmonics circuit heard (chain A, the A/B
    /// side selected, followers), once per device and channel, and whether
    /// it is muted by a numerical fault or a chain-local overload hold.
    /// `Call::HarmonicsCustomReset` clears both. Empty without a custom circuit.
    #[serde(default)]
    pub custom_circuit_faults: Vec<CustomCircuitLane>,
    /// The latest live custom circuit edit: a `set_harmonics` that changes
    /// only custom circuit values on a playing chain A (no A/B). It returns
    /// at once; the daemon admits the latest one off the locks (older ones
    /// pending are dropped), commits it to the config and swaps it into the
    /// playing lanes. Absent until the first one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub custom_circuit_edit: Option<CustomCircuitEdit>,
    pub dsp_enabled: bool,
    /// Enabled tilt stage in chain A (both sections of a two-section tilt),
    /// interpreted at graph_rate.
    #[serde(default)]
    pub eq_tilt: Option<TiltStatus>,
    /// Enabled tilt in chain B, when A/B is configured.
    #[serde(default)]
    pub eq_tilt_b: Option<TiltStatus>,
    /// Which sink currently feeds the DAC.
    pub active_sink: Option<SinkChoice>,
    pub passthrough: Passthrough,
    /// The playing source's integer bit depth, when one stream feeds the
    /// active sink and it is known (the player's MPRIS `native_bits`, or an
    /// integer stream format of at most 24 bits). Omitted when unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub source_bits: Option<u32>,
    pub ab: Option<AbStatus>,
    /// Each Harmonics side's output calibration for the load in use: chain
    /// A first, then chain B with A/B on (`null` for a side without an
    /// active Harmonics path, or with DSP off). Omitted by older daemons.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(
        feature = "ts",
        ts(as = "Option<Vec<Option<LoadCalibrationStatus>>>", optional)
    )]
    pub load_calibration: Vec<Option<LoadCalibrationStatus>>,
    /// Config generation of the edit waiting for its load calibration.
    /// While present, the previous path keeps playing. Omitted once the
    /// replacement is queued for handover.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional, type = "number"))]
    pub load_calibration_held_generation: Option<u64>,
    /// Active global preset, when chain A was saved to or loaded from one.
    #[serde(default)]
    pub preset: Option<PresetState>,
    /// Each page's active preset (pages without one are left out).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(feature = "ts", ts(as = "Option<Vec<PartPresetState>>", optional))]
    pub part_presets: Vec<PartPresetState>,
    #[serde(default)]
    pub volume: Option<VolumeStatus>,
    /// What the configured output device accepts, probed when it was opened;
    /// kept when the device turns out unusable (`rates` is empty then). `None`
    /// before the first open, or when the probe or the open failed.
    #[serde(default)]
    pub device_caps: Option<DeviceCapabilities>,
    /// Graph rates the engine offers PipeWire: `rate.allowed_rates` the device
    /// can play, directly or upsampled. Streams at other rates are resampled
    /// by PipeWire. Empty while no device is open.
    #[serde(default)]
    pub effective_rates: Vec<u32>,
    /// The rates Audivane Direct runs the graph at: the subset of
    /// [`Self::effective_rates`] the device plays natively, plus, with
    /// `rate.bypass_resampler: engine`, the rates the engine converts to a
    /// native one. A Direct stream at another rate moves the graph to one of
    /// them (PipeWire resamples, passthrough reports `resampled`). Empty while
    /// no device is open, or when no effective rate is native.
    #[serde(default)]
    pub direct_rates: Vec<u32>,
    /// Every engine graph rate ([`crate::ALLOWED_RATES`], allowed or not)
    /// the device plays with the current settings: natively, through the
    /// DSP chain's ratio ladder (decimation and fractional ratios
    /// included), or with the engine bypass resampler. A rate in
    /// `rate.allowed_rates` but not here is resampled by PipeWire on this
    /// device. Empty while no device is open, or without a probe.
    #[serde(default)]
    pub playable_rates: Vec<u32>,
    /// Rate used when idle / when following is off, after the same
    /// restriction (`rate.default_rate` when the device supports it).
    #[serde(default)]
    pub effective_default_rate: Option<u32>,
    /// Bit depth dither targets on chain A: `chain.output.bits` capped at the
    /// container width of [`Self::format`]. `None` while no device is open.
    #[serde(default)]
    pub dither_bits: Option<u32>,
    /// Bit depth dither targets on chain B: `ab.chain_b.output.bits` capped at
    /// the container width of [`Self::format`]. `None` when A/B is not
    /// configured or while no device is open.
    #[serde(default)]
    pub dither_bits_b: Option<u32>,
    /// The virtual DAC headroom applied now, dB (`>= 0`, after the volume
    /// gave back what it could), for clients without the `meters` topic; 0
    /// when none is held or the limiter, DSP or playback is off. Same value
    /// as `meters.limiter.headroom_db`.
    #[serde(default)]
    pub limiter_held_db: f64,
    /// The session's default output when it is not one of Audivane's sinks
    /// (its `node.description`): where a stream left unrouted plays in
    /// per-app routing. `None` in system-wide routing (the default is
    /// Audivane DSP) or when there is no other output.
    #[serde(default)]
    pub normal_output: Option<String>,
    /// Why routing does not work as configured, when it does not: on
    /// Windows, per-app routing or setting the default output can be
    /// missing (both use undocumented system interfaces); per-app mode
    /// then routes system-wide. `None` when routing works as set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub routing_note: Option<String>,
    /// Windows handles volume keys for the current default endpoint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub endpoint_volume_keys: Option<bool>,
    /// A limit of the current Direct input format, when applicable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub direct_note: Option<String>,
    /// The Windows virtual endpoint owner. Absent on other backends.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub windows_endpoints: Option<WindowsEndpointStatus>,
    /// Shared-mode format readback, available on Windows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub windows_shared_format: Option<WindowsSharedFormat>,
    /// The fallback in effect after a DSP overload (see [`OverloadReport`]);
    /// `None` when the engine runs the config as saved.
    #[serde(default)]
    pub overload: Option<OverloadReport>,
    /// Applied Class AB solver work cap on the DSP output.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub class_ab_work_cap: Option<ClassAbWorkCap>,
    /// A harmonics circuit at its minimum solver tier that this machine
    /// may not run in real time (`action: circuit_floor`): measured when a
    /// chain lands at startup or after a rate change, or seen as the hot
    /// stage of an overload. It keeps playing at the floor and nothing is
    /// switched; the message suggests its fitted Approximation. Separate
    /// from [`Self::overload`], which a fallback step can hold at the same
    /// time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub circuit_floor: Option<OverloadReport>,
    /// The requested upsampler at each source rate the engine would land
    /// (chain A's, with DSP on): its estimated load, and what runs instead
    /// where it is over budget or overloaded. Empty with DSP or the
    /// upsampler off, or before the CPU is measured.
    #[serde(default)]
    pub upsampler_rates: Vec<RateAdmission>,
    /// The [`Self::upsampler_rates`] row of the source rate playing now on
    /// the DSP chain, when it plays a fallback there instead of the
    /// requested upsampler; `None` otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub upsampler_fallback_now: Option<RateAdmission>,
    /// The engine bypass resampler ([`RatePolicy::bypass_resampler`]):
    /// whether it converts the rate now, or why not. `None` while no device
    /// is open.
    #[serde(default)]
    pub bypass_resampler: Option<BypassResamplerStatus>,
    /// Peak RT processing load per period over the last one to two seconds
    /// (share of one period; 1.0 = all of real time).
    #[serde(default)]
    pub rt_load_max: f64,
    /// Variable-speed stage state from the audio thread's applied state.
    /// `None` from daemons that predate varispeed.
    #[serde(default)]
    pub varispeed: Option<VarispeedStatus>,
    /// Stem playback stage state. `None` from daemons that predate stems.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stems: Option<StemsStatus>,
    /// The latest tuning scan ([`Call::DetectTuning`]); `None` before the
    /// first.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub tuning: Option<TuningStatus>,
    /// The engine's design and CPU limits on this machine. `None` from
    /// daemons that predate it.
    #[serde(default)]
    pub limits: Option<EngineLimits>,
    /// The configured output device is missing (unplugged, or absent at
    /// start-up): `state` is `error` and `error` says so, the sinks stay up
    /// into silence and the engine opens the device as soon as it is back (a
    /// device that keeps failing to open is retried).
    #[serde(default)]
    pub waiting_for_device: bool,
    /// A PipeWire client is waiting to reconnect.
    #[serde(default)]
    pub pipewire_reconnecting: bool,
    /// Multi-device: the master's alignment and each follower's state.
    #[serde(default)]
    pub outputs: OutputsStatus,
    /// Warnings about the convolution the engine validated last (each
    /// chain's rows): energy below the subsonic limit, and clipping risk
    /// with the limiter off. Empty without convolution.
    #[serde(default)]
    pub conv_warnings: Vec<ConvWarning>,
    /// The loaded room calibration (`None`: none).
    #[serde(default)]
    pub calibration: Option<CalibrationStatus>,
    /// Outputs held closed because identical DACs moved USB ports and the
    /// daemon cannot tell which is which: [`Call::AssignDevices`] settles
    /// it. Empty normally.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(feature = "ts", ts(as = "Option<Vec<UnresolvedDevice>>", optional))]
    pub unresolved_devices: Vec<UnresolvedDevice>,
}

/// The limits the daemon holds upsampler designs to on this machine. The design
/// workspace depends on the machine (a quarter of its RAM, 1.5..=4 GiB) and is
/// fixed for the daemon's lifetime.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct EngineLimits {
    /// Longest kernel at an integer ratio, output-rate taps.
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub max_kernel_taps: u64,
    /// Longest intermediate-phase design with `phase_mix` strictly between
    /// 0 and 1 (its kernel can grow to 4x the design length).
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub intermediate_max_taps: u64,
    /// The most memory designing one filter may take, bytes.
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub design_workspace_bytes: u64,
    /// The share of one core the upsampler may take: a client change
    /// above it is refused ("Too heavy for this CPU ...").
    pub cpu_share: f64,
}

/// Sample formats the device accepts at one rate.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct RateCapability {
    pub rate: u32,
    pub formats: Vec<FormatCapability>,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct FormatCapability {
    pub format: SampleFormat,
    /// Significant bits ALSA reports for this format at this rate (e.g. 24
    /// for a 24-in-32 S32 device), when the driver says.
    #[serde(default)]
    pub sbits: Option<u32>,
}

/// What an ALSA playback device accepts for the engine's channel count with
/// interleaved read/write access. Probed only at rates the engine could ask
/// for (allowed rates times upsampling ratios, then the x32/x64 rates), as
/// (rate, format) pairs: USB devices often tie formats to rates.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Default)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct DeviceCapabilities {
    pub device: String,
    /// Channel count the probe used: the one the engine opens the device
    /// at (the smallest it takes of at least 2, or more for
    /// `output_channels` reaching past them). The engine's two channels
    /// land on `output_channels` (default the first two), the others get
    /// exact zeros.
    pub channels: u32,
    /// Channel counts the device accepts at all.
    pub channels_min: u32,
    pub channels_max: u32,
    /// Ascending by rate; only rates with at least one usable format.
    pub rates: Vec<RateCapability>,
    /// Unfiltered rate range the device accepts (any channel count or
    /// format, also rates the engine never runs at). Equal for a fixed-rate
    /// device; 0 when unknown.
    #[serde(default)]
    pub rate_min: u32,
    #[serde(default)]
    pub rate_max: u32,
    /// Engine formats the device accepts at all (any channel count or rate).
    #[serde(default)]
    pub formats: Vec<SampleFormat>,
    /// Every channel count of at least the engine's that the device takes,
    /// ascending, each with its own usable (rate, format) pairs. `channels`
    /// and `rates` are one of them, picked for the output pair and the
    /// configured formats ([`Self::for_output`]). In-process only: not on
    /// the wire (a probe read back from JSON has none, and is its own view).
    #[serde(skip)]
    #[cfg_attr(feature = "ts", ts(skip))]
    pub modes: Vec<ChannelMode>,
}

/// One channel count's usable (rate, format) pairs
/// ([`DeviceCapabilities::modes`]).
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct ChannelMode {
    pub channels: u32,
    /// Ascending by rate; only rates with at least one usable format.
    pub rates: Vec<RateCapability>,
}

impl ChannelMode {
    /// Plays one of `formats` (empty: any) at some rate.
    pub fn plays_any(&self, formats: &[SampleFormat]) -> bool {
        self.rates.iter().any(|r| {
            r.formats
                .iter()
                .any(|f| formats.is_empty() || formats.contains(&f.format))
        })
    }
}

impl DeviceCapabilities {
    /// The view for an output pair that needs `min_channels` and the
    /// configured `formats` (in preference order; empty: any): `channels`
    /// and `rates` from the smallest mode of at least `min_channels` that
    /// plays one of `formats`, else the smallest mode that holds the pair
    /// (its rates, none of them in `formats`), else `min_channels` with no
    /// rates (the pair is past the device). A probe without modes is its
    /// own view. Narrowest first: a stereo device with the default pair
    /// keeps its 2-channel mode even when a wider one has more rates.
    pub fn for_output(&self, min_channels: u32, formats: &[SampleFormat]) -> Self {
        if self.modes.is_empty() {
            return self.clone();
        }
        let mut out = self.clone();
        let mut fits = self.modes.iter().filter(|m| m.channels >= min_channels);
        let pick = fits
            .clone()
            .find(|m| m.plays_any(formats))
            .or_else(|| fits.next());
        match pick {
            Some(m) => {
                out.channels = m.channels;
                out.rates = m.rates.clone();
            }
            None => {
                out.channels = min_channels;
                out.rates = Vec::new();
            }
        }
        out
    }

    /// The modes an open needing `min_channels` may use, narrowest first
    /// (the view's own channel count and rates for a probe without modes).
    pub fn modes_for(&self, min_channels: u32) -> Vec<ChannelMode> {
        if self.modes.is_empty() {
            return vec![ChannelMode {
                channels: self.channels,
                rates: self.rates.clone(),
            }];
        }
        self.modes
            .iter()
            .filter(|m| m.channels >= min_channels)
            .cloned()
            .collect()
    }

    /// Rates with at least one supported format, ascending.
    pub fn supported_rates(&self) -> Vec<u32> {
        self.rates.iter().map(|r| r.rate).collect()
    }

    /// Formats supported at `rate` (empty when the rate is not supported).
    pub fn formats_at(&self, rate: u32) -> Vec<SampleFormat> {
        self.rates
            .iter()
            .find(|r| r.rate == rate)
            .map(|r| r.formats.iter().map(|f| f.format).collect())
            .unwrap_or_default()
    }

    pub fn supports(&self, rate: u32, format: SampleFormat) -> bool {
        self.rates
            .iter()
            .any(|r| r.rate == rate && r.formats.iter().any(|f| f.format == format))
    }

    pub fn supports_rate(&self, rate: u32) -> bool {
        self.rates
            .iter()
            .any(|r| r.rate == rate && !r.formats.is_empty())
    }

    /// Every format supported at some rate, in `S16, S24, S24_3, S32` order.
    pub fn all_formats(&self) -> Vec<SampleFormat> {
        [
            SampleFormat::S16,
            SampleFormat::S24,
            SampleFormat::S24_3,
            SampleFormat::S32,
        ]
        .into_iter()
        .filter(|f| {
            self.rates
                .iter()
                .any(|r| r.formats.iter().any(|c| c.format == *f))
        })
        .collect()
    }

    /// Whether the device takes the probed channel count at all.
    pub fn channels_ok(&self) -> bool {
        (self.channels_min..=self.channels_max).contains(&self.channels)
    }

    /// The device's own rate range, e.g. `32000 Hz` or `8000-96000 Hz`
    /// (`None` when unknown).
    pub fn native_rate_range(&self) -> Option<String> {
        match (self.rate_min, self.rate_max) {
            (0, 0) => None,
            (a, b) if a == b => Some(format!("{a} Hz")),
            (a, b) => Some(format!("{a}-{b} Hz")),
        }
    }

    fn channels_text(&self) -> String {
        if self.channels_min == self.channels_max {
            format!("channels {}", self.channels_min)
        } else {
            format!("channels {}-{}", self.channels_min, self.channels_max)
        }
    }

    /// What the device accepts regardless of the engine's channel count and
    /// rate list, e.g. `rate 32000 Hz; formats S16; channels 2`.
    pub fn native_summary(&self) -> String {
        let rates = match (self.rate_min, self.rate_max) {
            (0, 0) => "unknown rates".to_string(),
            (a, b) if a == b => format!("rate {a} Hz"),
            (a, b) => format!("rates {a}-{b} Hz"),
        };
        let formats: Vec<&str> = self.formats.iter().map(|f| f.name()).collect();
        let formats = if formats.is_empty() {
            "none of S16/S24/S24_3/S32".to_string()
        } else {
            formats.join(", ")
        };
        format!("{rates}; formats {formats}; {}", self.channels_text())
    }

    /// One-line summary for error messages, e.g.
    /// `rates 48000 Hz; formats S16; channels 2`: the usable (rate, format)
    /// pairs, or what the device accepts at all when none is usable.
    pub fn summary(&self) -> String {
        let rates = self.supported_rates();
        let formats = self.all_formats();
        if rates.is_empty() || formats.is_empty() {
            return self.native_summary();
        }
        let list: Vec<String> = rates.iter().map(u32::to_string).collect();
        let names: Vec<&str> = formats.iter().map(|f| f.name()).collect();
        format!(
            "rates {} Hz; formats {}; {}",
            list.join(", "),
            names.join(", "),
            self.channels_text()
        )
    }

    /// Why a device with no usable (rate, format) pair cannot be used:
    /// wrong channel count, only rates outside the engine's list, or no
    /// format the engine can write. `None` when something is usable.
    pub fn unusable_reason(&self) -> Option<String> {
        if !self.rates.is_empty() {
            return None;
        }
        let supports = self.native_summary();
        let device = &self.device;
        if !self.channels_ok() {
            let has = if self.channels_min == self.channels_max {
                self.channels_min.to_string()
            } else {
                format!("{}-{}", self.channels_min, self.channels_max)
            };
            if self.channels_max == 1 {
                return Some(format!(
                    "device '{device}' is mono (1 channel): the engine plays 2 channels and needs a device with at least 2 (device supports {supports})"
                ));
            }
            return Some(format!(
                "device '{device}' needs {} or more channels; device supports {has} (engine: channels {}; device: {supports})",
                self.channels, self.channels
            ));
        }
        if self.formats.is_empty() {
            return Some(format!(
                "device '{device}' takes none of the engine's sample formats S16/S24/S24_3/S32 (device supports {supports})"
            ));
        }
        Some(match self.native_rate_range() {
            Some(range) => format!(
                "device '{device}' supports {range} only, which the engine doesn't run at (device supports {supports})"
            ),
            None => format!(
                "device '{device}' supports none of the engine's sample rates (device supports {supports})"
            ),
        })
    }
}

/// "Is what reaches the DAC bit-identical to the source?"
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct Passthrough {
    pub intact: bool,
    /// Empty when intact. Machine-readable codes the UI maps to text.
    pub broken_because: Vec<PassthroughBreak>,
    /// Things the control plane could not verify (the path may well be
    /// bit-perfect). Never a reason to report `intact: false`.
    #[serde(default)]
    pub caveats: Vec<PassthroughCaveat>,
}

/// A piece of information missing from the passthrough verdict.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum PassthroughCaveat {
    /// The negotiated PipeWire format is a container width, not the source's
    /// precision: `pw-play` opens a 24-bit WAV as `S32LE`, and a float bus
    /// says nothing about the file behind it. We only know the source has
    /// more than 24 bits when the player reports it (MPRIS `native_bits`).
    UnknownSourcePrecision {
        /// Container name, e.g. `S32LE` or `F32LE`.
        format: String,
    },
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum PassthroughBreak {
    DspActive,
    Upsampling {
        ratio: u32,
    },
    /// The engine resamples by a non-integer ratio (rational upsampling or
    /// decimation) to reach the DAC rate.
    RateConversion {
        graph_rate: u32,
        output_rate: u32,
    },
    /// The variable-speed stage is active on the DSP path (unity included).
    /// `speed` is the applied speed from the audio thread.
    Varispeed {
        speed: f64,
    },
    /// Sink or stream software volume is not exactly 1.0, or muted.
    /// `volume` is linear; 0 when muted.
    Volume {
        node: u32,
        volume: f64,
    },
    /// More than one stream is mixed into the sink.
    Mixing {
        streams: u32,
    },
    /// The stream is resampled by PipeWire to the graph rate.
    Resampled {
        stream_rate: u32,
        graph_rate: u32,
    },
    /// The stream's channel layout is remixed.
    ChannelMix {
        stream_channels: u32,
        sink_channels: u32,
    },
    /// The source has more precision than the f32 graph carries exactly.
    /// Only reported when that precision is actually known (e.g. from MPRIS
    /// metadata); a wide container on its own is a [`PassthroughCaveat`].
    SourceOver24Bit,
    /// Output word length is shorter than the source (e.g. 24-bit into S16).
    Truncated {
        source_bits: u32,
        output_bits: u32,
    },
    NotPlaying,
    /// Streams are linked, but the output is not writing them (no format
    /// negotiated, a reopen in flight, an error): nothing reaches the DAC.
    NoOutput,
}

/// One lane of a playing custom Harmonics circuit
/// ([`Status::custom_circuit_faults`]).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct CustomCircuitLane {
    /// The amplifier's device ID in the Harmonics graph.
    pub device: String,
    /// The channel, from 0.
    pub channel: u32,
    /// Muted after a runaway, repeated fault or sustained playback overload.
    pub muted: bool,
    /// Why, when muted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub reason: Option<CustomCircuitMute>,
    /// The live edit revision the lane plays (0: the config it was built
    /// with; [`CustomCircuitEdit::applied`] once its swap is taken), the
    /// oldest across the chains playing the device.
    #[serde(default)]
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub revision: u64,
    /// A live edit's swap in progress on the lane.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub swap: Option<CustomCircuitSwap>,
}

/// How a live custom circuit edit reaches the playing lanes.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum CustomCircuitSwap {
    /// Both revisions play for about 15 ms, crossing (twice the cost).
    Crossfade,
    /// The playing revision fades out, then the new one fades in (about
    /// 10 ms; the advisory CPU budget had no room for both).
    Serial,
}

/// The latest live custom circuit edit ([`Status::custom_circuit_edit`]).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct CustomCircuitEdit {
    /// Live edits accepted since the daemon started: the latest one's
    /// revision. A `set_harmonics` call that returned has a revision at or
    /// below it.
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub requested: u64,
    /// The latest revision in the config and on its way to the lanes (0:
    /// none yet).
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub applied: u64,
    pub state: CustomCircuitEditState,
    /// With `refused`: the device the gate refused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub device: Option<String>,
    /// With `refused`: the gate's diagnostic ("Node g has no DC return.");
    /// with `rebuilt`: why the edit could not swap live.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub reason: Option<String>,
    /// With `applied`: how the lanes swap.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub swap: Option<CustomCircuitSwap>,
}

/// Where the latest live custom circuit edit is.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum CustomCircuitEditState {
    /// Being admitted (a second or so per landing rate on a new value);
    /// the last applied revision plays.
    Pending,
    /// In the config and posted to the playing lanes, which swap at their
    /// next block (`swap`, and each lane's `revision`).
    Applied,
    /// Applied by a chain rebuild instead (its ceiling rose above the
    /// playing chain's bound): `reason`.
    Rebuilt,
    /// Admission refused it: the last applied revision keeps playing and
    /// the config keeps it (`device`, `reason`).
    Refused,
    /// Another edit changed the circuit's wiring or the chain first: this
    /// one was dropped.
    Superseded,
}

/// Why a custom circuit lane is muted.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum CustomCircuitMute {
    /// The circuit left its bounds.
    Runaway,
    /// A second fault (no output for 128 solver ticks) within 100 ms.
    RepeatedFault,
    /// Sustained CPU overload on this playback chain. The circuit is held until reset or replaced.
    Overload,
    /// Another channel of the device latched; they mute together.
    OtherChannel,
}

/// Solver samples the harmonics circuits rendered, since daemon start.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct CircuitMeters {
    /// At the clip: a class AB output stage within 12 % of a rail, or its
    /// bounded overload estimate. Counted on every channel.
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub clipped: u64,
    /// Without a converged solve: a miss or a sample skipped with the solve
    /// budget spent. Near a rail it plays the bounded overload estimate,
    /// elsewhere the held sample or a short fade. Counted on every
    /// channel.
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub fallback: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct Meters {
    /// Post-volume limiter state; event count is cumulative since daemon start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub limiter: Option<crate::LimiterStatus>,
    /// Per channel, dBFS, since last report: the output just before the
    /// quantizer, after the master volume. On the DSP path this is the float
    /// signal, so it reads above 0 dBFS when the quantizer clips; on the
    /// Direct / bypass paths it is the integer output.
    pub peak_db: Vec<f64>,
    pub rms_db: Vec<f64>,
    /// Samples clipped since daemon start.
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub clipped: u64,
    /// Samples clipped since daemon start, per channel.
    #[serde(default)]
    #[cfg_attr(feature = "ts", ts(type = "Array<number>"))]
    pub clipped_ch: Vec<u64>,
    /// The harmonics circuits' own counts since daemon start; absent until
    /// a chain with a circuit played.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub circuit: Option<CircuitMeters>,
    /// Per channel, dBFS, chain input (before the EQ) since last report.
    #[serde(default)]
    pub input_peak_db: Vec<f64>,
    /// Per channel, dBFS, chain output before the master volume, same
    /// window. `chain_peak_db - input_peak_db` is the gain the chain (EQ,
    /// convolution, upsampler) adds at the peaks. Empty when no float signal
    /// went through the chain in this window (Direct / bypass / idle).
    #[serde(default)]
    pub chain_peak_db: Vec<f64>,
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub xruns: u64,
    pub dsp_load: f64,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct StreamInfo {
    /// PipeWire node id.
    pub node: u32,
    pub app_name: Option<String>,
    pub binary: Option<String>,
    pub media_name: Option<String>,
    pub rate: Option<u32>,
    pub channels: Option<u32>,
    /// e.g. "S24LE", "F32LE".
    pub format: Option<String>,
    /// Sink it is linked to, if one of ours.
    pub sink: Option<SinkChoice>,
    pub volume: Option<f64>,
    pub muted: bool,
    /// The level the stream plays at, in dB: its loudest channel volume
    /// times its own master volume (what `set_stream_volume` sets). Absent
    /// until the stream reports its volume, and from daemons that predate
    /// it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub volume_db: Option<f64>,
}

/// One stream's level after `set_stream_volume`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct StreamVolume {
    pub node: u32,
    /// The level the stream plays at now, in dB (loudest channel times the
    /// app's own master volume).
    pub volume_db: f64,
    pub muted: bool,
    /// The loudest this call can set the stream to now: the lower of
    /// `guard.stream_max_db` (0 dB without one) and the app's own volume
    /// (channel volumes never go above 100 %).
    pub max_db: f64,
    /// Why the level is below the request, when it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub limited_by: Option<StreamVolumeLimit>,
}

/// What kept a `set_stream_volume` level below the request.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum StreamVolumeLimit {
    /// `volume.guard.stream_max_db`.
    StreamMax,
    /// The app's own master volume (Audivane does not write it).
    AppVolume,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct NowPlaying {
    /// MPRIS bus name, e.g. `org.mpris.MediaPlayer2.example`.
    pub player: String,
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub status: String,
    /// Native file rate/bit depth if the player exposes it (non-standard
    /// MPRIS metadata keys; often absent).
    pub native_rate: Option<u32>,
    pub native_bits: Option<u32>,
    /// The player's `mpris:trackid`, when it gives one: tells apart tracks
    /// whose tags are the same (or missing).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub track_id: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct SelfTestResult {
    pub passed: bool,
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub frames: u64,
    pub rate: u32,
    pub format: Option<SampleFormat>,
    /// FNV-1a of the expected left-justified i32 samples.
    pub expected_hash: String,
    /// FNV-1a of what was handed to ALSA.
    pub actual_hash: String,
    pub detail: String,
}

/// The work cap of a Class AB amp running at its minimum solver rate.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub enum ClassAbWorkCap {
    #[default]
    Extended,
    Reduced,
}
