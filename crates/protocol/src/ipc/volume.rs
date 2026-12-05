//! Master volume, balance, guard and mute state.

use super::*;

// ---------------------------------------------------------------- volume

pub const VOLUME_MIN_DB: f64 = -120.0;
pub const VOLUME_MAX_DB: f64 = 0.0;
pub const BALANCE_MAX_DB: f64 = 24.0;

/// Fastest default rise for `guard: limit`, dB per second.
pub const GUARD_DEFAULT_RISE_DB_PER_S: f64 = 6.0;

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Default)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct VolumeConfig {
    #[serde(default)]
    pub volume_db: f64,
    #[serde(default)]
    pub balance_db: f64,
    #[serde(default)]
    pub muted: bool,
    /// Hard ceiling for the master volume, dB (`-120..=0`). No request from
    /// any path (IPC, desktop, config file) makes the engine exceed it.
    #[serde(default)]
    pub max_volume_db: Option<f64>,
    /// What a volume change on our PipeWire sinks (desktop slider, media
    /// keys, `wpctl`) does.
    #[serde(default)]
    pub sink_volume: SinkVolumePolicy,
    /// Protection against app streams (and the sink) suddenly getting louder.
    #[serde(default)]
    pub guard: VolumeGuard,
}

/// What a volume change on our PipeWire sinks does.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum SinkVolumePolicy {
    /// PipeWire scales the samples itself (`f32`, before the engine) and the
    /// engine does not know about it.
    #[default]
    Ignore,
    /// The `audivane_dsp` sink volume drives the engine volume; PipeWire
    /// passes the samples at unity, and the engine's volume is shown on the
    /// sink. `audivane_direct` is held at unity (its mute is the engine
    /// mute).
    Follow,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct VolumeGuard {
    #[serde(default)]
    pub mode: GuardMode,
    /// `limit`: fastest rise, dB per second; 0 lets a rise through at once
    /// (only the caps apply).
    #[serde(default = "default_rise")]
    pub max_rise_db_per_s: f64,
    /// `limit`: the loudest an app stream may be set to, dB (0 = 100 %).
    #[serde(default)]
    pub stream_max_db: Option<f64>,
}

fn default_rise() -> f64 {
    GUARD_DEFAULT_RISE_DB_PER_S
}

impl Default for VolumeGuard {
    fn default() -> Self {
        Self {
            mode: GuardMode::Off,
            max_rise_db_per_s: GUARD_DEFAULT_RISE_DB_PER_S,
            stream_max_db: None,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum GuardMode {
    #[default]
    Off,
    /// Volume changes of app streams on our sinks, and of the sink itself
    /// (`sink_volume: follow`), are reverted. A stream is held at the volume
    /// it settled at about a second after it appeared (or when the guard was
    /// turned on).
    Lock,
    /// Upward changes are capped (`stream_max_db` for streams,
    /// `max_volume_db` for the sink) and slewed at `max_rise_db_per_s`;
    /// downward changes pass at once.
    Limit,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct VolumeStatus {
    /// Effective master volume, the knob (after the ceiling), dB. Always
    /// software.
    pub volume_db: f64,
    pub balance_db: f64,
    pub muted: bool,
    pub min_db: f64,
    pub max_db: f64,
    /// The master DAC's own playback switch is off (an older Audivane
    /// may have left it so): nothing plays until it is turned on in the
    /// system mixer. Audivane never writes the DAC's mixer; it only reads
    /// the switch when it opens the DAC.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[cfg_attr(feature = "ts", ts(as = "Option<bool>", optional))]
    pub hardware_muted: bool,
    /// Gain applied digitally on the Direct path and at the end of a chain
    /// without Harmonics: the volume, dB (0 = unity).
    #[serde(default)]
    pub software_db: f64,
    /// The ceiling in force, if any.
    #[serde(default)]
    pub ceiling_db: Option<f64>,
    /// The master volume at which the playing chain's Harmonics amp starts
    /// to clip, dB: where a full-scale source reaches its clip with its Gain
    /// (see `HarmonicsReadout::amp_clip_db`), the selected side's with A/B
    /// on, its level gain counted (a side cut 3 dB at its volume point
    /// clips 3 dB higher), and moved up by the learned virtual DAC
    /// headroom: with the volume digital only when it sits in the top
    /// that-many dB of travel (where the knob cannot cover it), and always
    /// with the volume at a pot or a device's pot (where the headroom is a
    /// cut that stays). Informational: nothing stops
    /// the volume there. Left out without such an amp, with the volume
    /// after the Harmonics path, while it is measured (shortly after a
    /// chain change), at or above `max_db`, and during a blind test.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub amp_clip_db: Option<f64>,
    #[serde(default)]
    pub sink_volume: SinkVolumePolicy,
    #[serde(default)]
    pub guard: GuardMode,
    /// Volume changes the guard or ceiling blocked or reduced since start.
    #[serde(default)]
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub blocked: u64,
    /// The most recent of those.
    #[serde(default)]
    pub last_blocked: Option<BlockedVolumeChange>,
    /// This daemon process: 128 random bits in hex, new on every start.
    /// Daemons that predate it omit the field.
    #[serde(default)]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub instance: Option<String>,
    /// Increases on every change of the level state (`volume_db`,
    /// `balance_db`, `muted`, effective after the ceiling), from any source:
    /// one revision goes with one reported level. With `instance`, what `set_volume_guarded`'s
    /// `if_instance`/`if_revision` compare against. Daemons that predate it omit the field.
    #[serde(default)]
    #[cfg_attr(feature = "ts", ts(type = "number", optional))]
    pub revision: Option<u64>,
}

impl VolumeStatus {
    /// What `cfg` reports before the engine has applied anything: digital
    /// volume over the full range.
    pub fn from_config(cfg: &VolumeConfig) -> Self {
        let ceiling = cfg.max_volume_db;
        let volume_db = ceiling.map_or(cfg.volume_db, |c| cfg.volume_db.min(c));
        Self {
            volume_db,
            balance_db: cfg.balance_db,
            muted: cfg.muted,
            min_db: VOLUME_MIN_DB,
            max_db: ceiling.unwrap_or(VOLUME_MAX_DB),
            hardware_muted: false,
            software_db: volume_db,
            ceiling_db: ceiling,
            amp_clip_db: None,
            sink_volume: cfg.sink_volume,
            guard: cfg.guard.mode,
            blocked: 0,
            last_blocked: None,
            instance: None,
            revision: None,
        }
    }
}

/// A volume change that was reverted, capped or slowed down.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct BlockedVolumeChange {
    pub source: VolumeSource,
    /// What was asked for, dB.
    pub requested_db: f64,
    /// What was applied instead (immediately), dB.
    pub applied_db: f64,
    pub reason: BlockReason,
    /// Milliseconds since the Unix epoch.
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub at_ms: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum VolumeSource {
    /// The volume of one of our sinks (desktop slider, media keys, `wpctl`).
    Sink { sink: SinkChoice },
    /// An app stream feeding one of our sinks.
    Stream { node: u32, app: Option<String> },
    /// `set_volume` / `set_config`.
    Control,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum BlockReason {
    /// `guard: lock` reverted it.
    Locked,
    /// Above `max_volume_db` (sink, control) or `stream_max_db` (stream).
    Capped,
    /// `guard: limit` is raising it gradually.
    Slewed,
    /// `audivane_direct` stays at unity so it stays bit-perfect.
    DirectBitPerfect,
}
