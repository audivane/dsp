//! Stream levels shared by the graph watchers (PipeWire on Linux, the
//! Windows session watcher): the `set_stream_volume` plan, the level maths
//! the volume guard shares with it, and the request ticket between the
//! control plane and a watcher thread. Pure; nothing here touches an audio
//! API.

use crate::control::volume_guard::{stream_cap_db, user_stream_level};
use audivane_protocol::ipc::{
    RpcError, StreamVolume, StreamVolumeLimit, VOLUME_MIN_DB, VolumeGuard,
};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::{Duration, Instant};

/// One `set_stream_volume` request between the control plane and the
/// watcher thread. Whichever side claims it first decides: the watcher
/// runs it, or the caller gave up waiting. A request that timed out is
/// therefore never applied later.
#[derive(Debug, Default)]
pub(crate) struct Ticket(AtomicU8);

impl Ticket {
    const PENDING: u8 = 0;
    const RUNNING: u8 = 1;
    const ABANDONED: u8 = 2;

    /// The watcher: run it, unless the caller has given up.
    pub(crate) fn claim(&self) -> bool {
        self.0
            .compare_exchange(
                Self::PENDING,
                Self::RUNNING,
                Ordering::SeqCst,
                Ordering::SeqCst,
            )
            .is_ok()
    }

    /// The caller: give up, unless the watcher is already running it.
    pub(crate) fn abandon(&self) -> bool {
        self.0
            .compare_exchange(
                Self::PENDING,
                Self::ABANDONED,
                Ordering::SeqCst,
                Ordering::SeqCst,
            )
            .is_ok()
    }
}

/// How long `set_stream_volume` waits for the watcher thread.
pub(crate) const STREAM_VOLUME_TIMEOUT: Duration = Duration::from_secs(2);

/// A stream level as reported (`list_streams`, `set_stream_volume`): 0.01 dB
/// steps, so an `f32` round trip is no change.
pub(crate) fn report_db(db: f64) -> f64 {
    (db * 100.0).round() / 100.0 + 0.0
}

/// What `set_stream_volume` writes on a stream, and what it answers.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct StreamVolumePlan {
    /// New `channelVolumes`, when the level changes.
    pub(crate) channels: Option<Vec<f32>>,
    pub(crate) mute: Option<bool>,
    /// The level it plays at after the write, unrounded.
    pub(crate) applied_db: f64,
    /// The request, when the stream cap lowered it (logged as `capped`).
    pub(crate) capped_from: Option<f64>,
    pub(crate) reply: StreamVolume,
}

/// Plan a `set_stream_volume` request on a stream with these `channels`
/// and app `master` (pure; the watcher writes the result). The level is
/// written through `channelVolumes` like the guard's own writes: the app's
/// master stays, the balance is kept, and no channel goes above 100 %.
pub(crate) fn plan_stream_volume(
    guard: &VolumeGuard,
    node: u32,
    channels: Option<&[f32]>,
    master: Option<f32>,
    muted_now: bool,
    volume_db: Option<f64>,
    muted: Option<bool>,
) -> Result<StreamVolumePlan, RpcError> {
    let bad_state = |message: String| RpcError {
        code: RpcError::BAD_STATE,
        message,
    };
    let Some(channels) = channels.filter(|c| !c.is_empty()) else {
        return Err(bad_state(format!(
            "stream {node} has not reported its volume yet; try again in a moment"
        )));
    };
    let master_db = master.map_or(0.0, |m| {
        if m > 0.0 {
            20.0 * f64::from(m).log10()
        } else {
            VOLUME_MIN_DB
        }
    });
    let max_db = report_db(stream_cap_db(guard).min(master_db).max(VOLUME_MIN_DB));
    let current_db = played_db(channels, master).unwrap_or(VOLUME_MIN_DB);
    let mut plan = StreamVolumePlan {
        channels: None,
        mute: muted,
        applied_db: current_db,
        capped_from: None,
        reply: StreamVolume {
            node,
            volume_db: report_db(current_db),
            muted: muted.unwrap_or(muted_now),
            max_db,
            limited_by: None,
        },
    };
    let Some(requested) = volume_db else {
        return Ok(plan);
    };
    if master.is_some_and(|m| m <= 0.0) {
        return Err(bad_state(format!(
            "the app has turned stream {node}'s own volume down to 0; raise it in the app first"
        )));
    }
    let (target, capped) = user_stream_level(guard, requested);
    let scaled = guarded_channels(channels, master, target);
    let applied = played_db(&scaled, master).unwrap_or(VOLUME_MIN_DB);
    plan.reply.volume_db = report_db(applied);
    plan.reply.limited_by = if capped && applied >= target - 0.01 {
        Some(StreamVolumeLimit::StreamMax)
    } else if applied < requested - 0.01 {
        Some(StreamVolumeLimit::AppVolume)
    } else {
        None
    };
    plan.applied_db = applied;
    plan.capped_from = capped.then_some(requested);
    plan.channels = Some(scaled);
    Ok(plan)
}

/// Loudest channel times the master `volume`, dB.
pub(crate) fn played_db(channels: &[f32], master: Option<f32>) -> Option<f64> {
    let master = f64::from(master.unwrap_or(1.0).max(0.0));
    let loudest = channels.iter().copied().map(f64::from).reduce(f64::max)? * master;
    Some(if loudest > 0.0 {
        (20.0 * loudest.log10()).max(VOLUME_MIN_DB)
    } else {
        VOLUME_MIN_DB
    })
}

/// The `channelVolumes` that play the loudest channel at `target_db` with
/// the app's own master `volume` left as it is (so its slider does not
/// jump), keeping the balance. Only a master of 0 (nothing to scale) is
/// replaced, by 1: then the second value is `Some(1.0)` and the raw
/// channels are scaled, so the balance still survives.
pub(crate) fn guarded_channels(channels: &[f32], master: Option<f32>, target_db: f64) -> Vec<f32> {
    // Callers skip a master of 0 (see `guarded_level_db`).
    let master = f64::from(master.unwrap_or(1.0)).max(f64::MIN_POSITIVE);
    let target = 10f64.powf(target_db / 20.0);
    let loudest = channels.iter().copied().map(f64::from).fold(0.0, f64::max);
    // Never above 1.0 (unity) on any channel: making up for a turned-down
    // app master with channel gain would jump when the app restores it,
    // and PipeWire clamps at its max-volume anyway. Needing more means the
    // stream stays quieter than decided (the guard sees that level next).
    let (base, k) = if loudest > 0.0 {
        (loudest, (target / (loudest * master)).min(1.0 / loudest))
    } else {
        (1.0, (target / master).min(1.0))
    };
    if loudest > 0.0 {
        channels
            .iter()
            .map(|&v| (f64::from(v) * k) as f32)
            .collect()
    } else {
        vec![(base * k) as f32; channels.len()]
    }
}

/// The level the guard judges a stream by, or `None` when it leaves the stream
/// alone. A master `volume` of 0 is the app's own silence in every mode (lock
/// does not hold it up, limit does not count it as a level to rise from): a
/// stream the guard does not know yet is judged from silence (slewed under
/// limit, blocked under lock), and one it knows keeps the level last accepted.
pub(crate) fn level_for_guard(known: bool, level: Option<f64>) -> Option<f64> {
    match level {
        Some(db) => Some(db),
        None if !known => Some(VOLUME_MIN_DB),
        None => None,
    }
}

pub(crate) fn guarded_level_db(channels: &[f32], master: Option<f32>) -> Option<f64> {
    if master.is_some_and(|m| m <= 0.0) {
        return None;
    }
    played_db(channels, master)
}

/// How long a stream must stay unchanged before its user-set level is
/// logged at info (the end of a drag).
const STREAM_LOG_SETTLE: Duration = Duration::from_millis(500);

/// The last `set_stream_volume` line per stream, logged at info once no
/// newer set came for [`STREAM_LOG_SETTLE`].
#[derive(Debug, Default)]
pub(crate) struct SettledLog {
    pending: HashMap<u32, (Instant, String)>,
}

impl SettledLog {
    pub(crate) fn note(&mut self, node: u32, line: String, now: Instant) {
        self.pending.insert(node, (now, line));
    }

    /// The lines that settled by `now`, oldest first; they are forgotten.
    pub(crate) fn due(&mut self, now: Instant) -> Vec<String> {
        let mut due: Vec<(Instant, String)> = Vec::new();
        self.pending.retain(|_, (at, line)| {
            if now.saturating_duration_since(*at) >= STREAM_LOG_SETTLE {
                due.push((*at, std::mem::take(line)));
                false
            } else {
                true
            }
        });
        due.sort_by_key(|(at, _)| *at);
        due.into_iter().map(|(_, line)| line).collect()
    }
}
