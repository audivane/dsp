//! Measurement playback requests, routing and status.

use super::*;

/// Where a measurement plays the file ([`MeasurePlayRequest::chain`]).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum MeasureChain {
    /// After the chain: its stages are skipped; the device's volume and
    /// timing are kept (see `docs/control-plane.md`, "Measurement").
    #[default]
    Bypass,
    /// At the chain's input, through every stage (a verification run).
    Active,
}

/// One output channel a measurement plays on.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct MeasureRoute {
    /// The main device (`"master"`, or its configured name) or a
    /// follower's device.
    pub device: String,
    /// The engine's channel, from 0 (0 left, 1 right): it plays on the
    /// device channel the device's `output_channels` map it to (by
    /// default the same one).
    pub channel: u32,
}

fn default_true() -> bool {
    true
}

fn default_keepalive_db() -> Option<f64> {
    Some(-100.0)
}

fn default_lead_in_ms() -> f64 {
    2000.0
}

/// [`Call::MeasurePlay`]'s parameters.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct MeasurePlayRequest {
    /// A WAV file on the daemon's machine (16/24/32-bit integer or 32-bit
    /// float). One channel plays on every route; otherwise one channel per
    /// route, in order.
    pub file: String,
    pub routes: Vec<MeasureRoute>,
    #[serde(default)]
    pub chain: MeasureChain,
    /// Every other stream is silent while it plays (ramped).
    #[serde(default = "default_true")]
    pub mute_others: bool,
    /// Noise under the file on every routed channel (RMS, dBFS; `null`:
    /// none), from the lead-in to the file's end: keeps DACs that mute on
    /// digital silence awake. `active` plays it after the chain (where a
    /// low-pass chain cannot take it down), at that level.
    /// -140..=-60.
    #[serde(default = "default_keepalive_db")]
    pub keepalive_db: Option<f64>,
    /// The keepalive alone before the file, ms (1500..=10000).
    #[serde(default = "default_lead_in_ms")]
    pub lead_in_ms: f64,
}

/// Where a measurement is.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum MeasureState {
    /// None has run since the daemon started.
    #[default]
    Idle,
    /// Waiting for the engine to play and the followers to lock, loading
    /// and resampling the file.
    Preparing,
    /// The keepalive alone, before the file.
    LeadIn,
    Playing,
    /// The file has been handed to every device; waiting for it to leave
    /// the DACs before the mute lifts.
    Tail,
    /// Played to the end.
    Done,
    /// Stopped by `measure_stop`.
    Stopped,
    /// Ended early: see `error`.
    Error,
}

/// One device's part of a measurement, and its timing.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct MeasureDeviceTiming {
    pub device: String,
    /// `"master"` or `"follower"`.
    pub role: String,
    /// The routed channels, in route order.
    pub channels: Vec<u32>,
    /// The device's output rate, Hz.
    pub rate_hz: u32,
    /// The rate the file plays at where it is injected (the output rate
    /// for `bypass` on the main device, the graph rate otherwise), Hz.
    pub injection_rate_hz: u32,
    /// The file was resampled offline to `injection_rate_hz`.
    pub resampled: bool,
    /// From the injection point to the DAC: the processing in between
    /// (`chain_latency_frames`) plus the device queue (`queue_frames`),
    /// device frames and µs. 0 until the file starts.
    pub latency_frames: f64,
    pub latency_us: f64,
    pub chain_latency_frames: f64,
    pub queue_frames: f64,
    /// The engine's output frame (its count for this device) that carries
    /// the file's first frame; `null` until it is written.
    #[cfg_attr(feature = "ts", ts(type = "number | null"))]
    pub start_frame: Option<u64>,
    /// When that frame leaves the device queue (`CLOCK_MONOTONIC_RAW`,
    /// ns); `null` until the device has been read after it.
    #[cfg_attr(feature = "ts", ts(type = "number | null"))]
    pub start_time_ns: Option<u64>,
    /// File frames handed to this device's injection point so far (what
    /// the engine fed it, not what its DAC played: see `drained` and
    /// `continuity`).
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub frames_played: u64,
    /// Samples the measurement clamped at its ceiling (−1 dBFS) on this
    /// device: the file plus the keepalive (and a resampler's overshoot),
    /// or in `active` without a limiter the chain's whole output.
    #[serde(default)]
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub clamped_samples: u64,
    /// The device's DAC played the last frame the measurement touched.
    #[serde(default)]
    pub drained: bool,
    /// The playback continuity check, once the run ended: `null` before,
    /// or with too few DAC readings.
    #[serde(default)]
    pub continuity: Option<MeasureContinuity>,
}

/// A device's DAC position (frames written minus the queue, as ALSA
/// reports it) against `CLOCK_MONOTONIC_RAW` through a run, from its first
/// touched frame until it drained. A step in the timeline the host can see
/// (a lost or repeated USB packet the driver counts) shows as a jump; a
/// drop inside the DAC, after what the driver reports, does not. The fit
/// takes out the clocks' offset and a slow drift, and a lone reading off
/// its neighbours is a stray, not a step.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct MeasureContinuity {
    /// Readings fitted (at most one every 2 ms).
    pub readings: u32,
    /// The farthest reading from a slowly drifting clock (a quadratic
    /// through the readings, the strays left out), device frames and µs.
    pub max_residual_frames: f64,
    pub max_residual_us: f64,
    /// The largest step in the position: the difference between the
    /// medians of the 8 readings on either side, once the rate is taken
    /// out, device frames and µs (positive: the position ran ahead), and
    /// when, seconds from the file's first frame at the DAC (negative: in
    /// the lead-in).
    pub jump_frames: f64,
    pub jump_us: f64,
    pub jump_at_s: f64,
    /// The readings' timing jitter (a robust spread), µs: a step or a
    /// residual counts only well above it.
    #[serde(default)]
    pub jitter_us: f64,
    /// Readings off their neighbours (a late timestamp), left out.
    #[serde(default)]
    pub strays: u32,
    /// Readings the buffer had no room for (the check covers the run up
    /// to there).
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub dropped: u64,
}

/// A measurement's progress and timing ([`Call::MeasurePlay`],
/// [`Call::MeasureStatus`], [`Call::MeasureStop`]).
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct MeasureStatus {
    /// Counts runs since the daemon started (0: none).
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub run: u64,
    pub state: MeasureState,
    pub error: Option<String>,
    pub file: Option<String>,
    pub chain: Option<MeasureChain>,
    pub mute_others: bool,
    pub keepalive_db: Option<f64>,
    pub lead_in_ms: f64,
    /// The file's own rate, Hz, and length, frames and seconds.
    pub file_rate_hz: u32,
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub file_frames: u64,
    pub duration_s: f64,
    /// Seconds of the file every device has played.
    pub progress_s: f64,
    /// The graph rate it runs at, Hz.
    pub graph_rate_hz: u32,
    /// The source frame (the engine's count of graph frames) the file
    /// starts at on every device.
    #[cfg_attr(feature = "ts", ts(type = "number | null"))]
    pub source_frame: Option<u64>,
    pub devices: Vec<MeasureDeviceTiming>,
    /// What the engine did to play it (e.g. a resampling).
    pub notes: Vec<String>,
}
