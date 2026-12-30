//! Output devices, followers and channel assignment.

use super::*;

/// A follower's trim range, ms (±).
pub const FOLLOWER_MAX_TRIM_MS: f64 = 50.0;
/// The master's speed cap while followers run: a follower plays
/// at `speed · (1 + ε)` with `|ε|` up to 0.2 %, within the stage's 2.0.
pub const FOLLOWED_MAX_SPEED: f64 = 1.996;
/// The most the master is delayed to align its followers, ms. A follower
/// that needs more plays late by the rest (`unaligned`).
pub const MAX_ALIGNMENT_MS: f64 = 120.0;

/// Current extra-output limit and an optional, advisory CPU estimate.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct FollowerLimit {
    pub max_followers: u32,
    /// A smaller prefix estimated to fit the available CPU, including zero.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub suggested_max_followers: Option<u32>,
}

/// Multi-device output: the engine's device (the master) plays as always;
/// each follower plays the same source on another DAC, in sync, with its
/// own instance of the master's chain. Off by default (no followers).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(default)]
pub struct OutputsConfig {
    /// Feed PCM zeros to the owned DACs after playback stops (Linux).
    pub keep_dac_awake: bool,
    /// How many saved followers may run, including muted slots.
    /// Zero keeps only the main output.
    pub max_followers: u32,
    /// All saved slots in priority order, including parked ones.
    pub followers: Vec<FollowerConfig>,
}

impl Default for OutputsConfig {
    fn default() -> Self {
        Self {
            keep_dac_awake: false,
            max_followers: 3,
            followers: Vec::new(),
        }
    }
}

impl OutputsConfig {
    /// Slots that can hold devices. An offline slot still takes its place.
    pub fn playing(&self) -> &[FollowerConfig] {
        &self.followers[..self.followers.len().min(self.max_followers as usize)]
    }

    pub fn playing_mut(&mut self) -> &mut [FollowerConfig] {
        let end = self.playing().len();
        &mut self.followers[..end]
    }

    /// Preserve every setting except audibility when a slot leaves the playing group.
    pub fn park_excess(&mut self) {
        let end = self.playing().len();
        for f in &mut self.followers[end..] {
            f.enabled = false;
        }
    }
}

/// One follower (`outputs.followers[]`).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct FollowerConfig {
    /// Opaque, daemon-issued identity of this slot. Stable through device
    /// renames and restarts, retired on removal. Omit for a new slot.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    #[cfg_attr(feature = "ts", ts(as = "Option<String>", optional))]
    pub output_id: String,
    /// ALSA device, e.g. `hw:CARD=USB,DEV=0`.
    pub device: String,
    /// The USB device `device` was when it was chosen, kept by the daemon
    /// (see [`EngineConfig::device_identity`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub identity: Option<DeviceIdentity>,
    /// Heard. Disabled slots within the limit keep playing in sync, muted.
    /// Parked slots are disabled and hold no device.
    #[serde(default = "yes")]
    pub enabled: bool,
    /// Its delay behind the master, ms (±[`FOLLOWER_MAX_TRIM_MS`]; negative
    /// plays it earlier): the DACs' own latencies, speaker distance
    /// (1 ms ≈ 34 cm).
    #[serde(default)]
    pub trim_ms: f64,
    /// Its own digital volume, dB (`-120..=0`), after the chain's own
    /// volume: with `follow_volume`, its level when the master was at
    /// `follow_ref_db`.
    #[serde(default)]
    pub volume_db: f64,
    /// The device channels its left and right play on (left out: the
    /// first two), as [`EngineConfig::output_channels`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub output_channels: Option<OutputChannels>,
    /// Master volume changes move it by as much (and the master's mute and
    /// balance reach it): it plays at `volume_db` plus the master's change
    /// since `follow_ref_db`, so its offset to the master stays what the
    /// user set. Off, it plays at `volume_db` alone. Defaults off in a
    /// config file. New manual additions through [`Call::SetFollower`]
    /// and followers installed by a calibration bundle start following.
    #[serde(default)]
    pub follow_volume: bool,
    /// With `follow_volume`: the master's volume (dB) when `volume_db` was
    /// set or following was turned on. The daemon keeps it; left out
    /// otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub follow_ref_db: Option<f64>,
    /// Its own chain: a JSON merge patch (RFC 7386) over chain A, applied
    /// as A/B side B's `patch` is and re-applied on every edit of chain A,
    /// so it follows A everywhere the patch does not reach (`None`: chain A
    /// as is). A machine setting: presets leave it alone.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_follower_patch"
    )]
    #[cfg_attr(feature = "ts", ts(optional, type = "Record<string, unknown>"))]
    pub chain_patch: Option<serde_json::Value>,
    /// The EQ object in `chain_patch` is a complete profile. Omitted
    /// fields stay absent instead of inheriting future edits to chain A.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[cfg_attr(feature = "ts", ts(as = "Option<bool>", optional))]
    pub replace_eq: bool,
    /// Its device period, ms, as the power of two of device frames nearest
    /// it (`None`: [`FOLLOWER_DEFAULT_PERIOD_MS`]), within
    /// [`FOLLOWER_PERIOD_MS_RANGE`] and what the device offers. A shorter
    /// period needs less source ahead of the master (a smaller alignment);
    /// a change reopens the follower.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub period_ms: Option<f64>,
}

/// A follower's device period without [`FollowerConfig::period_ms`], ms.
pub const FOLLOWER_DEFAULT_PERIOD_MS: f64 = 5.0;
/// The periods [`FollowerConfig::period_ms`] takes, ms (shorter ones,
/// 2.7 ms in the simulation, are more than the drift loop places
/// cleanly).
pub const FOLLOWER_PERIOD_MS_RANGE: std::ops::RangeInclusive<f64> = 5.0..=50.0;

impl FollowerConfig {
    pub fn new(device: impl Into<String>) -> Self {
        Self {
            output_id: String::new(),
            device: device.into(),
            identity: None,
            enabled: true,
            trim_ms: 0.0,
            volume_db: 0.0,
            output_channels: None,
            follow_volume: false,
            follow_ref_db: None,
            chain_patch: None,
            replace_eq: false,
            period_ms: None,
        }
    }

    pub fn eq_mode(&self) -> OutputEqMode {
        match self.chain_patch.as_ref().and_then(|p| p.get("eq")) {
            None => OutputEqMode::Inherit,
            Some(serde_json::Value::Null) => OutputEqMode::Off,
            Some(_) if self.replace_eq => OutputEqMode::Own,
            Some(_) => OutputEqMode::Custom,
        }
    }
}

/// How a follower takes its EQ from chain A, independent of whether
/// their settings currently sound the same.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "lowercase")]
pub enum OutputEqMode {
    Inherit,
    Off,
    Own,
    /// Existing merge patch. Read only until explicitly converted or reset.
    Custom,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct OutputEqEntry {
    pub output_id: String,
    pub device: String,
    pub mode: OutputEqMode,
    /// Resolved profile, including any settings inherited from chain A.
    pub profile: Option<EqProfile>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct OutputEqState {
    /// Opaque structural revision scoped to this daemon instance.
    pub revision: String,
    pub followers: Vec<OutputEqEntry>,
}

/// The most device channels an output pair may name (channels `0..64`).
pub const MAX_DEVICE_CHANNELS: u32 = 64;

/// The device channels the engine's left and right play on, 0-based
/// (`[l, r]`; on the wire a two-number array). A device with more than two
/// channels opens at the smallest count it takes that holds both; its other
/// channels play exact zeros. `[0, 1]` is the default (stored as no
/// setting): a stereo device plays as it always did.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct OutputChannels(pub [u32; 2]);

impl OutputChannels {
    pub const DEFAULT: Self = Self([0, 1]);

    pub fn left(self) -> u32 {
        self.0[0]
    }

    pub fn right(self) -> u32 {
        self.0[1]
    }

    /// Fewest device channels that hold the pair.
    pub fn min_device_channels(self) -> u32 {
        self.left().max(self.right()) + 1
    }

    /// Why the pair is not one (the same channel twice, or past
    /// [`MAX_DEVICE_CHANNELS`]); `None` when it is.
    pub fn error(self) -> Option<String> {
        let [l, r] = self.0;
        if l == r {
            return Some(format!(
                "output_channels [{l}, {r}]: left and right need two different channels"
            ));
        }
        if l.max(r) >= MAX_DEVICE_CHANNELS {
            return Some(format!(
                "output_channels [{l}, {r}]: channels go from 0 to {}",
                MAX_DEVICE_CHANNELS - 1
            ));
        }
        None
    }

    /// Why the pair does not fit a device with `channels_max` channels
    /// (`None` when it does, or when the count is unknown: 0).
    pub fn fit_error(self, device: &str, channels_max: u32) -> Option<String> {
        if channels_max == 0 || self.min_device_channels() <= channels_max {
            return None;
        }
        let [l, r] = self.0;
        Some(format!(
            "output_channels [{l}, {r}]: device '{device}' has {channels_max} channels (0 to {})",
            channels_max - 1
        ))
    }

    /// `None` for the default pair (the stored form).
    pub fn normalized(pair: Option<Self>) -> Option<Self> {
        pair.filter(|p| *p != Self::DEFAULT)
    }
}

impl std::fmt::Display for OutputChannels {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.left(), self.right())
    }
}

/// A device's latency from its chain's input to its output, and the delay
/// that aligns it with the other devices (`status.outputs`).
///
/// Device frames at its output rate, and µs. `chain` is its filters'
/// (convolution, upsampler, limiter look-ahead); `compensation` the delay
/// added so every device's chain path is as long as the longest (the
/// master's in its alignment delay, a follower's after its chain);
/// `alignment` the master's alignment delay beyond that (0 on a
/// follower); `total` the three together.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Default)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct PathLatency {
    /// Its output rate (0 while closed).
    pub rate_hz: u32,
    pub chain_frames: f64,
    pub chain_us: f64,
    pub compensation_frames: f64,
    pub compensation_us: f64,
    pub alignment_frames: f64,
    pub alignment_us: f64,
    pub total_frames: f64,
    pub total_us: f64,
}

impl PathLatency {
    /// From the parts in frames at `rate_hz`.
    pub fn from_frames(rate_hz: u32, chain: f64, compensation: f64, alignment: f64) -> Self {
        let us = |f: f64| {
            if rate_hz == 0 {
                0.0
            } else {
                f / f64::from(rate_hz) * 1e6
            }
        };
        let total = chain + compensation + alignment;
        Self {
            rate_hz,
            chain_frames: chain,
            chain_us: us(chain),
            compensation_frames: compensation,
            compensation_us: us(compensation),
            alignment_frames: alignment,
            alignment_us: us(alignment),
            total_frames: total,
            total_us: us(total),
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum FollowerState {
    /// Not running (the engine is stopped, or it could not start: see
    /// `error`).
    #[default]
    Off,
    /// Saved beyond the configured limit. Its device stays closed.
    Parked,
    /// Opening its device or building its chain.
    Opening,
    /// Playing, not in sync yet: muted.
    Locking,
    /// In sync and heard.
    Locked,
    /// In sync, not heard: disabled, or the master plays Direct or with
    /// DSP off.
    Muted,
    /// In sync and heard, but later than the master by `offset_ms`: its
    /// path needs more than the master's [`MAX_ALIGNMENT_MS`] of alignment.
    /// A smaller period on the follower brings it back.
    Unaligned,
    /// Its device is gone or failed; it reopens when the device is back.
    Lost,
}

/// One follower's status (`status.outputs.followers[]`).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct FollowerStatus {
    pub device: String,
    pub enabled: bool,
    pub trim_ms: f64,
    pub volume_db: f64,
    /// [`FollowerConfig::follow_volume`] (absent from daemons that predate
    /// it: they never follow).
    #[serde(default)]
    pub follow_volume: bool,
    /// The level it plays at now, dB: `volume_db`, plus the master's change
    /// since `follow_ref_db` when it follows (at most 0 dB). Absent from
    /// daemons that predate it (read `volume_db` there).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub level_db: Option<f64>,
    pub state: FollowerState,
    /// How much later than the master (plus its trim) it plays, ms: 0 when
    /// aligned, more when `unaligned`.
    pub offset_ms: f64,
    /// Its clock against the master's, ppm (the drift loop's estimate).
    pub ppm: f64,
    /// The loop's filtered phase error, source frames.
    pub phase_error_frames: f64,
    /// The loop's bandwidth, Hz (it narrows as it locks).
    pub bandwidth_hz: f64,
    /// Phase jumps the loop corrected by skipping frames.
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub skips: u64,
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub xruns: u64,
    /// Its own path, ms: from taking a source frame to playing it.
    pub latency_ms: f64,
    /// The rate and period its device opened at (0 while closed).
    pub device_rate: u32,
    pub period: u32,
    /// Solver rate of a confirmed Auto fallback on this output.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub auto_solver_rate_hz: Option<u32>,
    /// Advisory CPU price for this output's active DSP landing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub cpu_projection: Option<CpuProjection>,
    /// Applied Class AB solver work cap on this output.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub class_ab_work_cap: Option<super::ClassAbWorkCap>,
    /// Every engine rate ([`crate::ALLOWED_RATES`]) its device
    /// plays with its chain's ratio ladder, from the probe it made when it
    /// opened (a probe made by an open that then failed counts too), and
    /// recomputed on every edit of its chain, not only on an open. Empty
    /// before a probe, and while a switched-off calibration bundle mutes it
    /// (it plays nothing then, so it greys none of the master's rates). A
    /// follower must run at the master's rate, so a rate missing here is one
    /// it cannot follow at while enabled.
    #[serde(default)]
    pub playable_rates: Vec<u32>,
    /// Its configured period ([`FollowerConfig::period_ms`]; `None`: the
    /// default).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub period_ms: Option<f64>,
    /// What it needs of the master's alignment, ms: the alignment less the
    /// least source it had ahead at its worst since its last change
    /// (negative: it needs none, by that much). `None` until measured, and
    /// while the master does not play.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub need_ms: Option<f64>,
    /// Its output pair (`None`: the first two).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub output_channels: Option<OutputChannels>,
    /// The channel count its device opened at, and the most it takes (0
    /// while closed or unknown).
    #[serde(default)]
    pub device_channels: u32,
    #[serde(default)]
    pub device_channels_max: u32,
    #[serde(default)]
    pub error: Option<String>,
    /// The chain fields where its own chain differs from chain A (top
    /// level: `convolution`, `eq`, `upsampler`, ...); empty when it plays
    /// chain A.
    #[serde(default)]
    pub own_chain: Vec<String>,
    /// Its effective chain (chain A with its `chain_patch`), with a patch
    /// only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub chain: Option<Box<ChainConfig>>,
    /// Its chain's latency and compensation, as it plays (zeros while
    /// closed).
    #[serde(default)]
    pub latency: PathLatency,
}

/// Multi-device status (`status.outputs`).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct OutputsStatus {
    /// The master's added delay that aligns the followers, ms (0 without
    /// followers, at most [`MAX_ALIGNMENT_MS`]). The chain compensation
    /// (`master.compensation_us`) comes on top.
    pub alignment_ms: f64,
    /// What the followers need of it, ms (the most of their `need_ms`),
    /// kept through a pause: the alignment comes down to it plus 3 ms.
    /// `None` until measured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub alignment_need_ms: Option<f64>,
    /// The alignment it shrinks to at the next silence (a pause, a gap
    /// between tracks, a new stream), ms; `None`: none waits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub alignment_shrink_ms: Option<f64>,
    /// The master's chain latency, compensation and alignment, as it
    /// plays (zeros without followers).
    #[serde(default)]
    pub master: PathLatency,
    /// Every configured follower, in config order.
    pub followers: Vec<FollowerStatus>,
    /// Why the devices' alignment may still move (`None`: settled): a
    /// follower opening or locking, the master's alignment or chain
    /// compensation changed in the last few seconds or about to. A
    /// measurement waits for it to settle.
    #[serde(default)]
    pub settling: Option<String>,
}

impl OutputsStatus {
    /// What `cfg` reports before the engine runs its followers.
    pub fn from_config(cfg: &OutputsConfig) -> Self {
        let playing = cfg.playing().len();
        Self {
            alignment_ms: 0.0,
            alignment_need_ms: None,
            alignment_shrink_ms: None,
            master: PathLatency::default(),
            followers: cfg
                .followers
                .iter()
                .enumerate()
                .map(|(i, f)| FollowerStatus {
                    device: f.device.clone(),
                    enabled: i < playing && f.enabled,
                    trim_ms: f.trim_ms,
                    volume_db: f.volume_db,
                    follow_volume: f.follow_volume,
                    level_db: None,
                    state: if i < playing {
                        FollowerState::Off
                    } else {
                        FollowerState::Parked
                    },
                    offset_ms: 0.0,
                    ppm: 0.0,
                    phase_error_frames: 0.0,
                    bandwidth_hz: 0.0,
                    skips: 0,
                    xruns: 0,
                    latency_ms: 0.0,
                    device_rate: 0,
                    period: 0,
                    auto_solver_rate_hz: None,
                    cpu_projection: None,
                    class_ab_work_cap: None,
                    playable_rates: Vec::new(),
                    period_ms: f.period_ms,
                    need_ms: None,
                    output_channels: f.output_channels,
                    device_channels: 0,
                    device_channels_max: 0,
                    error: None,
                    own_chain: Vec::new(),
                    chain: None,
                    latency: PathLatency::default(),
                })
                .collect(),
            settling: None,
        }
    }
}

fn deserialize_follower_patch<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<serde_json::Value>, D::Error> {
    let patch = deserialize_chain_patch(deserializer)?;
    // A retired-only override must keep following the main chain. An
    // edit request uses a different decoder so {} can still clear it.
    Ok((!patch.is_null() && !patch.as_object().is_some_and(|o| o.is_empty())).then_some(patch))
}
