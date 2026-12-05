//! Varispeed playback settings and status.

use super::*;

// ---------------------------------------------------------------- varispeed

pub const VARISPEED_MIN_SPEED: f64 = 0.5;
pub const VARISPEED_MAX_SPEED: f64 = 2.0;
pub const VARISPEED_MAX_RAMP_MS: f64 = 10_000.0;
pub const VARISPEED_DEFAULT_RAMP_MS: f64 = 200.0;

/// Variable-speed playback stage (tempo and pitch together, as on a tape
/// machine). Sits in the processor before the chains so one stage feeds
/// both A/B sides. Off by default.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct VarispeedConfig {
    /// Whether the stage is enabled (runs on the DSP sink with DSP on).
    #[serde(default)]
    pub enabled: bool,
    /// Target playback speed (`0.5..=2.0`, 1.0 = normal).
    #[serde(default = "default_varispeed_speed")]
    pub speed: f64,
    /// Speed-change ramp duration in milliseconds (`0..=10000`, raised to
    /// the envelope's minimum when shorter; 0 means the minimum).
    #[serde(default = "default_varispeed_ramp_ms")]
    pub ramp_ms: f64,
    /// Keep pitch: the speed changes the tempo only, through a key-locked
    /// time stretch in the stage's place (about 135 ms of delay, refused
    /// where its cost does not fit the budget). Off: tempo and pitch
    /// together, as on a tape machine.
    #[serde(default)]
    pub keep_pitch: bool,
}

fn default_varispeed_speed() -> f64 {
    1.0
}

fn default_varispeed_ramp_ms() -> f64 {
    VARISPEED_DEFAULT_RAMP_MS
}

impl Default for VarispeedConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            speed: default_varispeed_speed(),
            ramp_ms: default_varispeed_ramp_ms(),
            keep_pitch: false,
        }
    }
}

/// Why the varispeed speed range is narrower than `0.5..=2.0`.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum VarispeedCapReason {
    /// The negotiated period, quantum and processing budget cap the top
    /// speed between 1.0 and 2.0.
    PeriodQuantum,
    /// The quantum is too small for the period to guarantee even unity at
    /// the cycle bound; the range stays capped at 1.0 (`0.5..=1.0`).
    QuantumTooSmall,
    /// The fixed ring allocation limits the top speed for an oversized
    /// period or quantum.
    RingSize,
}

/// Why the varispeed stage is held at unity (`1.0`).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum VarispeedHeldReason {
    /// Repeated underfeed events held the stage at unity until the next
    /// speed command.
    Underfeed,
}

/// What the RT overload fallback holds varispeed to, when active.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum VarispeedOverloadHold {
    /// Nothing held.
    #[default]
    None,
    /// Processing budget pinned at 0.5 of the period.
    Budget,
    /// Speed capped at 1.0 as well.
    Unity,
    /// Stage retired while the fallback runs.
    Off,
}

/// Variable-speed stage state, from the audio thread's applied state.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct VarispeedStatus {
    /// Varispeed is enabled (a stage is installed or on its way).
    pub enabled: bool,
    /// Keep pitch is on (the stage is the key-locked stretch; its delay is
    /// in `latency_frames`).
    #[serde(default)]
    pub keep_pitch: bool,
    /// The last block ran through the stage (DSP sink, DSP on, stage for
    /// the running rate). Enabled at unity (`1.0`) counts as active.
    pub active: bool,
    /// Applied speed at the next output (`1.0` while inactive).
    pub speed: f64,
    /// Speed the stage heads for (the request under `speed_limit`, or `1.0`
    /// while held).
    pub target: f64,
    /// Last requested speed (before capping or holds).
    pub requested: f64,
    /// Upper speed limit for the negotiated timing and overload hold, in
    /// `1.0..=2.0`.
    pub speed_limit: f64,
    /// Why `speed_limit` is below `2.0`, if it is.
    #[serde(default)]
    pub cap_reason: Option<VarispeedCapReason>,
    /// A speed ramp is in progress.
    pub ramping: bool,
    /// A cap-drop fade is in progress.
    pub fading: bool,
    /// Stage delay (including its 5 ms source look-ahead), nominal frames
    /// (`0` while inactive).
    pub latency_frames: f64,
    /// Whether `latency_frames` is exact (`false` during and right after a
    /// ramp, while it reports the constant-speed estimate).
    pub latency_exact: bool,
    /// Why the speed is held at unity, if it is.
    #[serde(default)]
    pub held: Option<VarispeedHeldReason>,
    /// Overload fallback hold on varispeed (`none`, `budget`, `unity`,
    /// `off`).
    #[serde(default)]
    pub overload_hold: VarispeedOverloadHold,
    /// Cumulative underfeed events (ring ran short of planned source
    /// frames).
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub underfeed_events: u64,
    /// Cumulative zero-padded underfeed frames.
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub underfeed_frames: u64,
    /// Cumulative graph cycles that delivered fewer frames than the quantum
    /// while the watermark schedule ran.
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub short_cycles: u64,
    /// Cumulative underfeed gaps faded over on the audio thread.
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub gap_fades: u64,
    /// Why the stage could not be built for the running rate (e.g. static
    /// budget exceeded after a rate change), if any.
    #[serde(default)]
    pub error: Option<String>,
}

impl VarispeedStatus {
    /// What `cfg` reports before the engine has published an applied
    /// snapshot (e.g. a mock or waiting engine).
    pub fn from_config(cfg: &VarispeedConfig) -> Self {
        Self {
            enabled: cfg.enabled,
            keep_pitch: cfg.keep_pitch,
            active: false,
            speed: 1.0,
            target: 1.0,
            requested: cfg.speed,
            speed_limit: VARISPEED_MAX_SPEED,
            cap_reason: None,
            ramping: false,
            fading: false,
            latency_frames: 0.0,
            latency_exact: true,
            held: None,
            overload_hold: VarispeedOverloadHold::None,
            underfeed_events: 0,
            underfeed_frames: 0,
            short_cycles: 0,
            gap_fades: 0,
            error: None,
        }
    }
}
