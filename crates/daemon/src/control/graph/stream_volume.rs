//! Stream levels: `set_stream_volume` from the caller's wait to the write,
//! and the level maths it and the guard share.

use super::*;

impl GraphWatcher {
    /// Set one app stream's level and/or mute (`set_stream_volume`) and
    /// wait for the watcher's answer.
    pub fn set_stream_volume(
        &self,
        node: u32,
        volume_db: Option<f64>,
        muted: Option<bool>,
    ) -> Result<StreamVolume, RpcError> {
        let stopped = || RpcError {
            code: RpcError::BAD_STATE,
            message: "the PipeWire graph watcher has stopped; cannot set stream volumes".into(),
        };
        if !self.is_running() {
            return Err(stopped());
        }
        let (reply, answer) = mpsc::channel();
        let ticket = Arc::new(Ticket::default());
        if self
            .tx
            .send(Command::SetStreamVolume {
                node,
                volume_db,
                muted,
                reply,
                ticket: Arc::clone(&ticket),
            })
            .is_err()
        {
            return Err(stopped());
        }
        match answer.recv_timeout(STREAM_VOLUME_TIMEOUT) {
            Ok(result) => result,
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(stopped()),
            Err(mpsc::RecvTimeoutError::Timeout) if ticket.abandon() => Err(RpcError {
                code: RpcError::IO,
                message: "the PipeWire graph watcher did not answer in time; nothing was changed"
                    .into(),
            }),
            // The watcher took it just now: its answer is a moment away.
            Err(mpsc::RecvTimeoutError::Timeout) => {
                answer.recv().unwrap_or_else(|_| Err(stopped()))
            }
        }
    }
}

impl Graph {
    /// `set_stream_volume`: write one stream's level and/or mute and make
    /// the level the guard's own (see [`StreamGuards::adopt`]).
    pub(super) fn set_stream_volume(
        &mut self,
        id: u32,
        volume_db: Option<f64>,
        muted: Option<bool>,
    ) -> Result<StreamVolume, RpcError> {
        stream_volume_target(id, self.nodes.get(&id), self.on_our_sink(id))?;
        let Some(node) = self.nodes.get(&id) else {
            unreachable!("checked above");
        };
        let app = node.app_name.clone().or_else(|| node.binary.clone());
        let guard = self.volume_guard;
        let plan = plan_stream_volume(
            &guard,
            id,
            node.channel_volumes.as_deref(),
            node.master_volume,
            node.muted,
            volume_db,
            muted,
        )?;
        if plan.channels.is_none() && plan.mute.is_none() {
            return Ok(plan.reply);
        }
        let bytes =
            audivane_io_pw::sink_volume::stream_props_pod(plan.channels.as_deref(), plan.mute);
        let now = Instant::now();
        let Some(node) = self.nodes.get_mut(&id) else {
            unreachable!("looked up above");
        };
        let (Some(proxy), Some(pod)) = (node.node.as_ref(), Pod::from_bytes(&bytes)) else {
            return Err(RpcError {
                code: RpcError::IO,
                message: format!("cannot write the volume of stream {id}"),
            });
        };
        proxy.set_param(ParamType::Props, 0, pod);
        // Keep the facts in step without waiting for PipeWire's echo.
        if let Some(channels) = plan.channels {
            node.volume = channels.iter().copied().map(f64::from).reduce(f64::max);
            node.channel_volumes = Some(channels);
        }
        if let Some(mute) = plan.mute {
            node.muted = mute;
        }
        let appeared = node.appeared.unwrap_or(now);
        if volume_db.is_some() {
            self.stream_guards
                .adopt(&guard, id, plan.applied_db, appeared, now);
            if let (Some(requested), Some(log)) = (plan.capped_from, &self.volume_log) {
                log.record(
                    VolumeSource::Stream {
                        node: id,
                        app: app.clone(),
                    },
                    requested,
                    plan.applied_db,
                    BlockReason::Capped,
                );
            }
        }
        // A drag sets a stream many times a second: each set is logged at
        // debug, and the level it settles at once at info.
        let line = format!(
            "stream {id} ({}): set to {:.2} dB{}",
            app.as_deref().unwrap_or("unknown app"),
            plan.reply.volume_db,
            match plan.mute {
                Some(true) => ", muted",
                Some(false) => ", unmuted",
                None => "",
            }
        );
        log::debug!("{line}");
        self.stream_log.note(id, line, now);
        self.publish();
        Ok(plan.reply)
    }
}

/// Whether `set_stream_volume` may write node `id`: an app stream, linked
/// to one of our sinks, that PipeWire is not removing.
fn stream_volume_target(
    id: u32,
    node: Option<&Tracked>,
    on_our_sink: bool,
) -> Result<(), RpcError> {
    let Some(node) = node else {
        return Err(RpcError {
            code: RpcError::INVALID_PARAMS,
            message: format!("no stream with node id {id} (see `avdsp ctl streams`)"),
        });
    };
    if !node.is_stream() {
        return Err(RpcError {
            code: RpcError::INVALID_PARAMS,
            message: format!("node {id} is not an app playback stream"),
        });
    }
    let app = node.app_name.as_deref().or(node.binary.as_deref());
    if node.gone {
        return Err(RpcError {
            code: RpcError::BAD_STATE,
            message: format!(
                "stream {id} ({}) is going away; nothing was changed",
                app.unwrap_or("unknown app")
            ),
        });
    }
    if !on_our_sink {
        return Err(RpcError {
            code: RpcError::BAD_STATE,
            message: format!(
                "stream {id} ({}) is not playing on an Audivane sink; only streams on \
                 Audivane DSP or Audivane Direct can be set here (move it with `avdsp ctl \
                 route`)",
                app.unwrap_or("unknown app")
            ),
        });
    }
    Ok(())
}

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
    pub(super) fn claim(&self) -> bool {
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
    pub(super) fn abandon(&self) -> bool {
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
const STREAM_VOLUME_TIMEOUT: Duration = Duration::from_secs(2);

/// A stream level as reported (`list_streams`, `set_stream_volume`): 0.01 dB
/// steps, so an `f32` round trip is no change.
pub(super) fn report_db(db: f64) -> f64 {
    (db * 100.0).round() / 100.0 + 0.0
}

/// What `set_stream_volume` writes on a stream, and what it answers.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct StreamVolumePlan {
    /// New `channelVolumes`, when the level changes.
    pub(super) channels: Option<Vec<f32>>,
    pub(super) mute: Option<bool>,
    /// The level it plays at after the write, unrounded.
    pub(super) applied_db: f64,
    /// The request, when the stream cap lowered it (logged as `capped`).
    pub(super) capped_from: Option<f64>,
    pub(super) reply: StreamVolume,
}

/// Plan a `set_stream_volume` request on a stream with these `channels`
/// and app `master` (pure; the watcher writes the result). The level is
/// written through `channelVolumes` like the guard's own writes: the app's
/// master stays, the balance is kept, and no channel goes above 100 %.
pub(super) fn plan_stream_volume(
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
pub(super) fn played_db(channels: &[f32], master: Option<f32>) -> Option<f64> {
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
pub(super) fn guarded_channels(channels: &[f32], master: Option<f32>, target_db: f64) -> Vec<f32> {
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
pub(super) fn level_for_guard(known: bool, level: Option<f64>) -> Option<f64> {
    match level {
        Some(db) => Some(db),
        None if !known => Some(VOLUME_MIN_DB),
        None => None,
    }
}

pub(super) fn guarded_level_db(channels: &[f32], master: Option<f32>) -> Option<f64> {
    if master.is_some_and(|m| m <= 0.0) {
        return None;
    }
    played_db(channels, master)
}
