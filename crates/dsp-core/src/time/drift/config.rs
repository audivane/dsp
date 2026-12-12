//! The drift loop's constants, its error type and one update's correction.

use super::EPS_MAX;

/// The loop's constants. Bandwidths are crossover frequencies of the open
/// loop, Hz.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LoopConfig {
    /// Bandwidth at the start (and the most after a skip).
    pub acquire_hz: f64,
    /// Bandwidth once the gear has finished.
    pub track_hz: f64,
    /// Gear rate: `d ln b / dt = −2π k b`.
    pub gear_k: f64,
    /// Bandwidth after a skip, if lower than the current one: a skip is a
    /// phase jump, the rate state is still good.
    pub reacquire_hz: f64,
    /// Crossover over the PI zero.
    pub zero_ratio: f64,
    /// Low-pass corner over the crossover.
    pub pole_ratio: f64,
    /// Low-pass poles, 1 to [`MAX_POLES`](super::MAX_POLES).
    pub poles: usize,
    /// The loop's own delay (the device buffer plus a period): the
    /// bandwidth is held to `max_delay_phase / (2π delay)`.
    pub max_delay_phase: f64,
    /// ε is clamped to ±this.
    pub eps_max: f64,
    /// An error beyond this much playback time (seconds of source at the
    /// loop's rate: frames are `seconds × rate`) is skipped, not slewed...
    pub skip_s: f64,
    /// ...and beyond this much while unlocked (muted: a skip is free).
    pub acquire_skip_s: f64,
    /// Both thresholds are at least this many times the measured noise
    /// (the mean absolute deviation of the error from its filtered value).
    pub skip_noise_ratio: f64,
    /// A skip needs this many readings in a row beyond the threshold, and
    /// skips by their mean.
    pub skip_readings: usize,
    /// The outlier gate: once the gear has started, a reading
    /// further than this from the filtered error (seconds, as the skips) is
    /// replaced by the filtered error, at most [`Self::gate_readings`] in a
    /// row (the next goes in as it is, so a real phase jump still skips).
    /// 0: no gate.
    pub gate_s: f64,
    pub gate_readings: usize,
    /// Locked once the filtered error stays within this much playback time
    /// (seconds)...
    pub lock_error_s: f64,
    /// ...for this many seconds, with the bandwidth down to `lock_hz`.
    pub lock_s: f64,
    pub lock_hz: f64,
    /// Unlocked when the filtered error leaves this much (seconds).
    pub unlock_error_s: f64,
    /// The placement floor (seconds): a placed follower is heard once its
    /// error is within this with confidence, and muted when it leaves it.
    pub place_error_s: f64,
    /// Readings a placement needs, at least.
    pub place_readings: usize,
    /// The confidence: the estimate's standard errors added to its
    /// distance from the follower's position (the readings come in pairs
    /// sharing a master reading, so this counts each about twice).
    pub place_sigmas: f64,
    /// The least reading noise a placement assumes (seconds, a standard
    /// deviation): quantised readings can agree exactly.
    pub place_noise_s: f64,
}

impl Default for LoopConfig {
    /// The constants the simulation picked.
    fn default() -> Self {
        Self {
            acquire_hz: 0.3,
            track_hz: 0.015,
            gear_k: 0.2,
            reacquire_hz: 0.3,
            zero_ratio: 4.0,
            pole_ratio: 24.0,
            poles: 12,
            max_delay_phase: 0.2,
            eps_max: EPS_MAX,
            // The frame thresholds at 48 kHz (256, 16, 0.5 and 8 frames), in
            // time, so 192 kHz gets four times as many.
            skip_s: 256.0 / 48_000.0,
            acquire_skip_s: 16.0 / 48_000.0,
            skip_noise_ratio: 8.0,
            skip_readings: 3,
            gate_s: 0.5e-3,
            gate_readings: 2,
            lock_error_s: 0.5 / 48_000.0,
            lock_s: 2.0,
            lock_hz: 0.1,
            unlock_error_s: 8.0 / 48_000.0,
            // 0.05 ms: 2.4 frames at 48 kHz, a couple of degrees at a
            // 100 Hz crossover.
            place_error_s: 0.05e-3,
            place_readings: 12,
            place_sigmas: 4.0,
            place_noise_s: 0.5 / 48_000.0,
        }
    }
}

/// Why a loop was not built.
#[derive(Clone, Debug, PartialEq)]
pub enum LoopError {
    /// A constant is out of range (named).
    Config(&'static str),
}

impl std::fmt::Display for LoopError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Config(what) => write!(f, "drift loop: bad {what}"),
        }
    }
}

impl std::error::Error for LoopError {}

/// What one loop update asks of the follower.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Correction {
    /// ε at the end of the coming period.
    pub eps: f64,
    /// dε/dt there, per second.
    pub eps_slope: f64,
    /// Whole source frames to skip before the coming period (negative:
    /// repeat). A skip unlocks the loop.
    pub skip: i64,
    /// The follower may be heard (it fades in when this turns true and out
    /// when it turns false).
    pub locked: bool,
}
