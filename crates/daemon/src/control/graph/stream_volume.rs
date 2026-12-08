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
        if !self.send(Command::SetStreamVolume {
            node,
            volume_db,
            muted,
            reply,
            ticket: Arc::clone(&ticket),
        }) {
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

pub(crate) use crate::control::stream_level::*;
