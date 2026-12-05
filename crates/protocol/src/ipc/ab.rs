//! A/B comparison settings and status.

use super::*;

// ---------------------------------------------------------------- A/B

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum AbSide {
    #[default]
    A,
    B,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct AbConfig {
    /// How side B is described: chain A plus a change, or a full chain.
    pub b: AbB,
    /// Free text naming B (`"Crossfeed off"`), set by the client.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub label: Option<String>,
    /// Chain B as the daemon materialised it from [`Self::b`] and chain A.
    /// Read-only: the daemon rebuilds it on every config edit and load, so
    /// a value sent in is overwritten.
    #[serde(default)]
    #[cfg_attr(feature = "ts", ts(as = "Option<ChainConfig>", optional))]
    pub chain_b: ChainConfig,
    #[serde(default)]
    pub level: LevelMatch,
    /// Cut applied equally to both sides after level matching, so B's own
    /// boosts do not clip (default `auto`).
    #[serde(default)]
    pub headroom: AbHeadroom,
    /// Side B's own room calibration on the master, in place of chain A's
    /// (`bundle_ab`); left out, B keeps A's calibration whatever `b` is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub calibration_b: Option<AbCalibration>,
}

impl AbConfig {
    /// A/B with `b` and default level matching and headroom. `chain_b` is
    /// materialised by the daemon.
    pub fn new(b: AbB) -> Self {
        Self {
            b,
            label: None,
            chain_b: ChainConfig::default(),
            level: LevelMatch::default(),
            headroom: AbHeadroom::default(),
            calibration_b: None,
        }
    }

    /// A/B with a full chain B, already materialised as `chain`.
    pub fn chain(chain: ChainConfig) -> Self {
        Self {
            chain_b: chain.clone(),
            ..Self::new(AbB::Chain(Box::new(chain)))
        }
    }
}

/// Side B of an A/B comparison.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum AbB {
    /// A JSON merge patch (RFC 7386) on chain A: B follows every later edit
    /// to A outside the patched fields. `upsampler.target`, `limiter` and
    /// `output` may not be patched; arrays are replaced whole.
    Patch(serde_json::Value),
    /// A full chain (a stored preset). Its own filter design is kept; the
    /// upsampler target, limiter and output follow chain A.
    Chain(Box<ChainConfig>),
}

/// Frequency weighting of the analytic level match.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum LevelWeighting {
    /// BS.1770 K-weighting, as LUFS (default).
    #[default]
    K,
    /// IEC 61672 A-weighting.
    A,
}

/// How B's level offset `o` (dB) is found. Whatever the mode, nothing is
/// boosted: the engine applies `gain_a = min(0, -o)` and
/// `gain_b = gain_a + o`.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum LevelMatch {
    /// Analytic offset from both chains' responses over a pink-noise
    /// reference (default, K-weighted).
    Analytic {
        #[serde(default)]
        weighting: LevelWeighting,
    },
    /// Fixed offset for B, in dB.
    Manual {
        offset_db: f64,
    },
    /// An offset measured on the music and locked by `ab_measure`: B's
    /// K-weighted loudness (BS.1770 gating on A's blocks) against A's,
    /// over `seconds` of gated audio. It never moves until replaced.
    Measured {
        offset_db: f64,
        seconds: f64,
    },
    Off,
}

impl Default for LevelMatch {
    fn default() -> Self {
        Self::Analytic {
            weighting: LevelWeighting::default(),
        }
    }
}

/// A/B's shared headroom.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Default)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum AbHeadroom {
    /// Learnt from the music playing, after the digital volume: each
    /// side's real peaks (the limiter's detector, per channel, in 0.5 dB
    /// steps, never decreasing within a stream), and the cut is what B
    /// needs beyond A's own peaks (A alone already plays them) with the
    /// limiter in `auto_headroom`, or the larger of the two sides' needs
    /// otherwise, less the volume's attenuation, from 0 to
    /// [`AB_HEADROOM_MAX_DB`] (default).
    /// A fresh stream starts at 0.
    #[default]
    Auto,
    /// A fixed cut, 0 to [`AB_HEADROOM_MAX_DB`] dB.
    Fixed { db: f64 },
}

/// Largest A/B shared headroom, in dB.
pub const AB_HEADROOM_MAX_DB: f64 = 12.0;

/// Range of `ab_measure`'s `max_seconds` (seconds of gated audio).
pub const AB_MEASURE_SECONDS: std::ops::RangeInclusive<f64> = 10.0..=300.0;
/// `ab_measure`'s `max_seconds` when the call gives none.
pub const AB_MEASURE_DEFAULT_SECONDS: f64 = 60.0;

/// A running measured level match (`ab_measure`).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Default)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct AbMeasuring {
    /// Seconds of audio measured so far: what passed A's gates (silence
    /// and quiet passages do not count, so a pause waits).
    pub seconds: f64,
    /// The running offset for B (dB), `None` until a block passes A's
    /// gates. It is not applied until it locks.
    pub offset_db: Option<f64>,
    /// The lock rule holds (enough seconds and a settled offset): it locks
    /// on the next tick.
    pub stable: bool,
    /// It locks at this many seconds at the latest.
    pub max_seconds: f64,
}

/// Overs counted to each side since the last `set_ab` or `ab_select`: an
/// over starts on a frame where the mix after volume exceeds the limiter
/// ceiling (full scale without a limiter), and counts to A and B in
/// proportion to the crossfade position at that frame.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Default)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct AbOvers {
    pub a: f64,
    pub b: f64,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct AbStatus {
    pub enabled: bool,
    /// The side playing; `None` while a blind test runs (`blind`).
    pub current: Option<AbSide>,
    /// A blind test runs (`ab_blind`): `current` is hidden and the overs
    /// read 0.
    #[serde(default)]
    pub blind: bool,
    /// B's level offset `o` (dB): B plus `o` is as loud as A.
    pub offset_db: f64,
    /// Gain applied to A (dB, <= 0), before the shared headroom.
    #[serde(default)]
    pub gain_a_db: f64,
    /// Gain applied to B (dB, <= 0), before the shared headroom;
    /// `gain_b_db - gain_a_db == offset_db`.
    #[serde(default)]
    pub gain_b_db: f64,
    /// Shared headroom cut now (dB, >= 0), the same on both sides: the
    /// fixed cut, or for `auto` the virtual DAC headroom the pair learnt
    /// from the music on either side (at a Harmonics side's Source point,
    /// at a plain side's end), after the volume gave back what it could.
    #[serde(default)]
    pub headroom_db: f64,
    /// The cut each side's predicted worst-case peak gain (sine worst case
    /// through its chain) would ask for at full volume (dB, >= 0).
    /// Diagnostics only: no mode applies it. `None` when not computed (a
    /// built pair with a fixed offset and a fixed headroom).
    #[serde(default)]
    pub headroom_bound_db: Option<f64>,
    #[serde(default)]
    pub overs: AbOvers,
    /// The level mode in force (`measured` once a measurement locked).
    #[serde(default)]
    pub level: LevelMatch,
    /// The measurement in progress, `None` when none runs.
    #[serde(default)]
    pub measuring: Option<AbMeasuring>,
    /// Why the last measurement ended without a lock (no match, the track
    /// or rate changed, the compared chains changed). Cleared when one
    /// starts or locks; `None` after a lock or a cancel.
    #[serde(default)]
    pub measure_error: Option<String>,
    /// Why analytic level matching could not be computed (then
    /// `offset_db` is 0). `None` when the offset is valid.
    #[serde(default)]
    pub error: Option<String>,
}
