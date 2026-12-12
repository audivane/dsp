use super::super::backend::SessionBackend;
use super::{State, Stream};
use crate::control::stream_level::{
    guarded_channels, guarded_level_db, level_for_guard, plan_stream_volume, played_db,
};
use crate::control::volume_guard::StreamWrite;
use audivane_protocol::ipc::{
    BlockReason, GuardMode, RpcError, StreamVolume, VOLUME_MIN_DB, VolumeSource,
};
use std::time::Instant;

impl<B: SessionBackend> State<B> {
    pub(super) fn set_stream_volume(
        &mut self,
        node: u32,
        volume_db: Option<f64>,
        muted: Option<bool>,
    ) -> Result<StreamVolume, RpcError> {
        let Some(stream) = self.streams().into_iter().find(|s| s.node == node) else {
            return Err(RpcError {
                code: RpcError::INVALID_PARAMS,
                message: format!("no stream with node id {node} (see `avdsp ctl streams`)"),
            });
        };
        if self.choice_of(&stream.endpoint).is_none() {
            return Err(RpcError {
                code: RpcError::BAD_STATE,
                message: format!(
                    "stream {node} ({}) is not playing on an Audivane output; only streams on \
                     Audivane DSP or Audivane Direct can be set here (move it with `avdsp ctl \
                     route`)",
                    stream.label()
                ),
            });
        }
        let guard = self.volume_guard;
        let level = stream.level.map(|l| [l]);
        let plan = plan_stream_volume(
            &guard,
            node,
            level.as_ref().map(|l| &l[..]),
            None,
            stream.muted,
            volume_db,
            muted,
        )?;
        if plan.channels.is_none() && plan.mute.is_none() {
            return Ok(plan.reply);
        }
        let new_level = plan.channels.as_ref().and_then(|c| c.first().copied());
        self.write_sessions(&stream, new_level, plan.mute)
            .map_err(|err| RpcError {
                code: RpcError::IO,
                message: format!("cannot set the volume of stream {node}: {err}"),
            })?;
        let now = Instant::now();
        if volume_db.is_some() {
            let appeared = self.appeared.get(&node).copied().unwrap_or(now);
            self.stream_guards
                .adopt(&guard, node, plan.applied_db, appeared, now);
            if let (Some(requested), Some(log)) = (plan.capped_from, &self.volume_log) {
                log.record(
                    VolumeSource::Stream {
                        node,
                        app: stream.app().map(str::to_string),
                    },
                    requested,
                    plan.applied_db,
                    BlockReason::Capped,
                );
            }
        }
        let line = format!(
            "stream {node} ({}): set to {:.2} dB{}",
            stream.label(),
            plan.reply.volume_db,
            match plan.mute {
                Some(true) => ", muted",
                Some(false) => ", unmuted",
                None => "",
            }
        );
        log::debug!("{line}");
        self.stream_log.note(node, line, now);
        self.publish();
        Ok(plan.reply)
    }

    /// Set every session of `stream` on its endpoint, and keep the facts in
    /// step without waiting for the notification.
    fn write_sessions(
        &mut self,
        stream: &Stream,
        level: Option<f32>,
        muted: Option<bool>,
    ) -> Result<(), String> {
        for key in &stream.keys {
            self.backend.set_session_volume(key, level, muted)?;
            if let Some(session) = self.sessions.iter_mut().find(|s| &s.key == key) {
                if let Some(level) = level {
                    session.volume = Some(level);
                }
                if let Some(muted) = muted {
                    session.muted = muted;
                }
            }
        }
        Ok(())
    }

    pub(in crate::control::sessions) fn guarding(&self) -> bool {
        self.volume_guard.mode != GuardMode::Off
    }

    /// Streams on our endpoints with a known level: (stream, guard input).
    fn guarded(&self) -> Vec<(Stream, f64)> {
        self.streams()
            .into_iter()
            .filter(|s| self.choice_of(&s.endpoint).is_some())
            .filter_map(|s| {
                let level = guarded_level_db(&[s.level?], None);
                let db = level_for_guard(self.stream_guards.knows(s.node), level)?;
                Some((s, db))
            })
            .collect()
    }

    pub(super) fn guard_streams(&mut self) {
        if !self.guarding() {
            return;
        }
        let guard = self.volume_guard;
        let now = Instant::now();
        for (stream, db) in self.guarded() {
            let appeared = self.appeared.get(&stream.node).copied().unwrap_or(now);
            if let Some(write) = self
                .stream_guards
                .observe(&guard, stream.node, db, appeared, now)
            {
                self.write_stream_volume(write);
            }
        }
    }

    pub(super) fn seed_guards(&mut self) {
        if !self.guarding() {
            return;
        }
        let guard = self.volume_guard;
        let now = Instant::now();
        for (stream, db) in self.guarded() {
            let appeared = self.appeared.get(&stream.node).copied().unwrap_or(now);
            if let Some(write) = self
                .stream_guards
                .seed(&guard, stream.node, db, appeared, now)
            {
                self.write_stream_volume(write);
            }
        }
    }

    pub(in crate::control::sessions) fn guard_tick(&mut self) {
        for line in self.stream_log.due(Instant::now()) {
            log::info!("{line}");
        }
        if !self.guarding() {
            return;
        }
        let guard = self.volume_guard;
        for write in self.stream_guards.tick(&guard, Instant::now()) {
            self.write_stream_volume(write);
        }
    }

    fn write_stream_volume(&mut self, write: StreamWrite) {
        let Some(stream) = self.streams().into_iter().find(|s| s.node == write.node) else {
            return;
        };
        let Some(level) = stream.level else {
            return;
        };
        let scaled = guarded_channels(&[level], None, write.volume_db);
        let Some(&new_level) = scaled.first() else {
            return;
        };
        if let Err(err) = self.write_sessions(&stream, Some(new_level), None) {
            log::warn!("cannot hold the volume of stream {}: {err}", write.node);
            return;
        }
        let played = played_db(&scaled, None).unwrap_or(VOLUME_MIN_DB);
        self.stream_guards.wrote(write.node, played, Instant::now());
        if let (Some(reason), Some(log)) = (write.reason, &self.volume_log) {
            log.record(
                VolumeSource::Stream {
                    node: write.node,
                    app: stream.app().map(str::to_string),
                },
                write.requested_db,
                write.volume_db,
                reason,
            );
        }
        self.publish();
    }
}
