//! The stream volume guard: settles new streams, steps guarded rises, and
//! writes the guarded levels.

use super::stream_volume::{guarded_channels, guarded_level_db, level_for_guard, played_db};
use super::*;

/// How long a stream must stay unchanged before its user-set level is
/// logged at info (the end of a drag).
const STREAM_LOG_SETTLE: Duration = Duration::from_millis(500);

/// The last `set_stream_volume` line per stream, logged at info once no
/// newer set came for [`STREAM_LOG_SETTLE`].
#[derive(Debug, Default)]
pub(super) struct SettledLog {
    pending: HashMap<u32, (Instant, String)>,
}

impl SettledLog {
    pub(super) fn note(&mut self, node: u32, line: String, now: Instant) {
        self.pending.insert(node, (now, line));
    }

    /// The lines that settled by `now`, oldest first; they are forgotten.
    fn due(&mut self, now: Instant) -> Vec<String> {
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

impl Graph {
    // -------------------------------------------------------- volume guard

    /// A stream linked to one of our sinks.
    pub(super) fn on_our_sink(&self, id: u32) -> bool {
        self.links
            .values()
            .any(|(out, inp)| *out == id && self.sink_choice(*inp).is_some())
    }

    pub(super) fn guard_stream(&mut self, id: u32) {
        if self.volume_guard.mode == GuardMode::Off {
            return;
        }
        let Some(node) = self.nodes.get(&id) else {
            return;
        };
        if !node.is_stream() || !self.on_our_sink(id) {
            return;
        }
        let Some(volume_db) = self.guard_input_db(id) else {
            return;
        };
        let guard = self.volume_guard;
        let now = Instant::now();
        let appeared = node.appeared.unwrap_or(now);
        if let Some(write) = self
            .stream_guards
            .observe(&guard, id, volume_db, appeared, now)
        {
            self.write_stream_volume(write);
        }
    }

    /// The level the guard observes for a stream (see [`level_for_guard`]).
    fn guard_input_db(&self, id: u32) -> Option<f64> {
        let node = self.nodes.get(&id)?;
        let level = guarded_level_db(node.channel_volumes.as_ref()?, node.master_volume);
        level_for_guard(self.stream_guards.knows(id), level)
    }

    /// Streams already on our sinks are held at their level from now on.
    pub(super) fn seed_stream_guards(&mut self) {
        if self.volume_guard.mode == GuardMode::Off {
            return;
        }
        let now = Instant::now();
        let ids: Vec<u32> = self
            .nodes
            .iter()
            .filter(|(id, n)| n.is_stream() && self.on_our_sink(**id))
            .map(|(id, _)| *id)
            .collect();
        let guard = self.volume_guard;
        for id in ids {
            if let Some(db) = self.guard_input_db(id) {
                let appeared = self.nodes.get(&id).and_then(|n| n.appeared).unwrap_or(now);
                if let Some(write) = self.stream_guards.seed(&guard, id, db, appeared, now) {
                    self.write_stream_volume(write);
                }
            }
        }
    }

    pub(super) fn guard_tick(&mut self) {
        for line in self.stream_log.due(Instant::now()) {
            log::info!("{line}");
        }
        if self.volume_guard.mode == GuardMode::Off {
            return;
        }
        let guard = self.volume_guard;
        for write in self.stream_guards.tick(&guard, Instant::now()) {
            self.write_stream_volume(write);
        }
    }

    /// PipeWire is removing this node (its proxy was removed, or it went
    /// into an error state): no more writes to it are reported as done.
    pub(super) fn mark_gone(&mut self, id: u32) {
        if let Some(node) = self.nodes.get_mut(&id) {
            node.gone = true;
        }
        self.stream_guards.remove(id);
    }

    /// Scale a stream so its loudest channel plays at `write.volume_db`.
    fn write_stream_volume(&mut self, write: StreamWrite) {
        let Some(node) = self.nodes.get_mut(&write.node) else {
            return;
        };
        let Some(channels) = node.channel_volumes.clone() else {
            return;
        };
        // A write held back while the app then set its master to 0.
        if guarded_level_db(&channels, node.master_volume).is_none() {
            return;
        }
        let scaled = guarded_channels(&channels, node.master_volume, write.volume_db);
        let bytes = audivane_io_pw::sink_volume::stream_volume_pod(&scaled);
        let (Some(proxy), Some(pod)) = (node.node.as_ref(), Pod::from_bytes(&bytes)) else {
            return;
        };
        proxy.set_param(ParamType::Props, 0, pod);
        let level = played_db(&scaled, node.master_volume).unwrap_or(VOLUME_MIN_DB);
        node.volume = scaled.iter().copied().map(f64::from).reduce(f64::max);
        node.channel_volumes = Some(scaled);
        self.stream_guards.wrote(write.node, level, Instant::now());
        let Some(node) = self.nodes.get(&write.node) else {
            return;
        };
        if let (Some(reason), Some(log)) = (write.reason, &self.volume_log) {
            log.record(
                VolumeSource::Stream {
                    node: write.node,
                    app: node.app_name.clone().or_else(|| node.binary.clone()),
                },
                write.requested_db,
                write.volume_db,
                reason,
            );
        }
        // The level shown follows the write at once; the echo is then no
        // change.
        self.publish();
    }
}
