//! The run's limits, the peak checks over them and its buffer sizing.

use crate::api::EngineError;
use crate::engine::measure::READING_INTERVAL_NS;
use audivane_protocol::ipc::{MeasureChain, RpcError};
use std::time::Duration;

use super::continuity::READINGS_AFTER_S;

/// The highest file peak accepted in `active`, dBFS.
pub const MAX_PEAK_DBFS: f64 = -1.0;
/// The highest file peak accepted in `bypass`, dBFS: no limiter, and room
/// for a follower's live resampler (its overshoot on a step) and the
/// keepalive under the ceiling (`engine::measure::CEILING`, −1 dBFS).
pub const MAX_PEAK_BYPASS_DBFS: f64 = -3.0;

/// The highest file peak accepted for `chain`, dBFS.
pub fn max_peak_dbfs(chain: MeasureChain) -> f64 {
    match chain {
        MeasureChain::Bypass => MAX_PEAK_BYPASS_DBFS,
        MeasureChain::Active => MAX_PEAK_DBFS,
    }
}
/// The keepalive's range, dBFS RMS.
pub const KEEPALIVE_DB: (f64, f64) = (-140.0, -60.0);
/// The lead-in's range, ms.
pub const LEAD_IN_MS: (f64, f64) = (1500.0, 10_000.0);
/// The longest file, seconds.
pub const MAX_SECONDS: f64 = 600.0;
/// The most samples the buffers of one run may hold (all devices).
pub const MAX_SAMPLES: usize = 64 << 20;
/// How long the audio thread may take to arm once the job is posted.
pub(super) const ARM_TIMEOUT: Duration = Duration::from_secs(3);
/// Time a device may go without progress while it should play.
pub(super) const STALL_TIMEOUT: Duration = Duration::from_secs(2);
/// After the injection's end: each device's processing and queue, and
/// this margin, before the run gives up waiting for a device to drain.
pub(super) const DRAIN_MARGIN: Duration = Duration::from_secs(2);
/// How long the master's mute ramp may take after the release.
pub(super) const RELEASE_TIMEOUT: Duration = Duration::from_secs(1);
/// How long the run waits for the audio threads to hand an old job back
/// before it leaves it to the engine's reaper.
pub(super) const RETIRE_WAIT: Duration = Duration::from_secs(2);

/// Room for a device's readings over a run: the lead-in, the file and the
/// time after it, one per [`READING_INTERVAL_NS`].
pub(super) fn readings_capacity(lead_in_ms: f64, duration_s: f64) -> usize {
    let secs = lead_in_ms * 1e-3 + duration_s + READINGS_AFTER_S;
    (secs * 1e9 / READING_INTERVAL_NS as f64).ceil() as usize + 64
}

pub(super) fn peak_dbfs(x: &[f64]) -> f64 {
    let p = x.iter().fold(0.0f64, |m, v| m.max(v.abs()));
    if p > 0.0 {
        20.0 * p.log10()
    } else {
        f64::NEG_INFINITY
    }
}

/// The samples a run's buffers hold: `frames` file frames at `file_rate`,
/// resampled to each device's (injection rate, routes).
pub(super) fn projected_samples(
    frames: usize,
    file_rate: u32,
    devices: impl Iterator<Item = (u32, usize)>,
) -> u128 {
    devices
        .map(|(rate, routes)| {
            let f = (frames as u128 * u128::from(rate)).div_ceil(u128::from(file_rate.max(1))) + 1;
            f * routes as u128
        })
        .sum()
}

pub(super) fn invalid(msg: impl Into<String>) -> EngineError {
    EngineError::new(RpcError::INVALID_PARAMS, msg)
}

pub(super) fn bad_state(msg: impl Into<String>) -> EngineError {
    EngineError::new(RpcError::BAD_STATE, msg)
}
