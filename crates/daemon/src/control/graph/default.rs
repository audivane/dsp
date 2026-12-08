//! The session default sink: taken over in system-wide mode, kept pointed at
//! our sink, and restored when we leave or exit.

use super::snapshot::{
    CONFIGURED_KEY, DefaultSnapshot, EFFECTIVE_KEY, parse_default_name, save_snapshot,
};
use super::*;

impl Graph {
    // -------------------------------------------------------- default sink

    /// Write one `default` key from a raw JSON value (`None` deletes it) and
    /// keep the tracked facts in step without waiting for the echo.
    fn write_raw_default(&mut self, key: &str, raw: Option<String>) {
        let Some(meta) = self.meta.as_ref() else {
            log::warn!("cannot write {key}: the `default` metadata is not available");
            return;
        };
        match &raw {
            Some(value) => meta.set_property(0, key, Some("Spa:String:JSON"), Some(value)),
            None => meta.set_property(0, key, None, None),
        };
        let name = raw.as_deref().and_then(parse_default_name);
        match key {
            EFFECTIVE_KEY => {
                self.default_sink = name;
                self.default_sink_raw = raw;
            }
            CONFIGURED_KEY => {
                self.configured_sink = name;
                self.configured_sink_raw = raw;
            }
            _ => return,
        }
        self.publish();
    }

    /// Point both default keys at `name`, the way system-wide routing wants
    /// WirePlumber to see it.
    fn write_default(&mut self, name: &str) {
        let value = serde_json::json!({ "name": name }).to_string();
        self.write_raw_default(EFFECTIVE_KEY, Some(value.clone()));
        self.write_raw_default(CONFIGURED_KEY, Some(value));
    }

    /// Snapshot both keys exactly as they are now, persist the snapshot for
    /// crash recovery, and then make our sink the default.
    pub(super) fn enter_system_default(&mut self) {
        self.system_default = true;
        if !self.defaults_known || self.meta.is_none() {
            // The metadata (or its contents) have not arrived yet: writing now
            // could overwrite a value we have not seen. The supervisor retries.
            log::debug!("system-wide routing: waiting for the `default` metadata contents");
            return;
        }
        // A previous run may have crashed after taking the default; put that
        // right before snapshotting again (otherwise the snapshot would be
        // taken from our own sink).
        self.recover_defaults();
        if self.prev_defaults.is_none() {
            let snapshot = DefaultSnapshot {
                written: vec![self.opts.dsp_sink_name.clone()],
                effective: self.default_sink_raw.clone(),
                configured: self.configured_sink_raw.clone(),
            };
            // Advance the journal generation before persisting so any older
            // in-flight restore `core.sync` cannot remove this newer snapshot.
            self.journal.note_snapshot_saved();
            // Persist *before* changing anything: a crash after this point can
            // be repaired on the next start.
            if let Some(path) = &self.opts.restore_path {
                match save_snapshot(path, &snapshot) {
                    Ok(()) => log::debug!("saved the previous default sink to {}", path.display()),
                    Err(err) => log::warn!(
                        "cannot persist the previous default sink to {}: {err} \
                         (a crash will not be repaired)",
                        path.display()
                    ),
                }
            }
            self.prev_defaults = Some(snapshot);
        }
        let name = self.opts.dsp_sink_name.clone();
        log::info!(
            "system-wide routing: default sink -> {name} (was effective {}, preferred {})",
            display_name(self.default_sink.as_deref()),
            display_name(self.configured_sink.as_deref())
        );
        self.write_default(&name);
    }

    /// Restore each key independently, and only while it still points at a
    /// sink this daemon wrote. Keeps any on-disk restore journal until PipeWire
    /// confirms via `core.sync` that the metadata writes were processed.
    pub(super) fn restore_defaults(&mut self) {
        let Some(snapshot) = self.prev_defaults.clone() else {
            return;
        };
        if !self.defaults_known || self.meta.is_none() {
            // Keep the snapshot (and the file) for the next start instead of
            // pretending the default was restored.
            log::warn!(
                "cannot restore the previous default sink now: the `default` metadata is \
                 not available; it will be restored on the next start"
            );
            return;
        }
        let ours = |name: Option<&str>| {
            name.is_some_and(|name| snapshot.written.iter().any(|written| written == name))
        };
        let mut touched = false;
        if ours(self.default_sink.as_deref()) {
            log::info!(
                "restoring default.audio.sink -> {}",
                display_name(
                    snapshot
                        .effective
                        .as_deref()
                        .and_then(parse_default_name)
                        .as_deref()
                )
            );
            self.write_raw_default(EFFECTIVE_KEY, snapshot.effective.clone());
            touched = true;
        } else {
            log::info!(
                "leaving default.audio.sink alone (now {}, not ours)",
                display_name(self.default_sink.as_deref())
            );
        }
        if ours(self.configured_sink.as_deref()) {
            log::info!(
                "restoring default.configured.audio.sink -> {}",
                display_name(
                    snapshot
                        .configured
                        .as_deref()
                        .and_then(parse_default_name)
                        .as_deref()
                )
            );
            self.write_raw_default(CONFIGURED_KEY, snapshot.configured.clone());
            touched = true;
        } else {
            log::info!(
                "leaving default.configured.audio.sink alone (now {}, not ours)",
                display_name(self.configured_sink.as_deref())
            );
        }
        self.prev_defaults = None;
        let path = self.opts.restore_path.clone();
        let core = self.core.clone();
        self.journal.finish_restore(path.as_deref(), touched, || {
            core.as_ref()
                .ok_or(())
                .and_then(|c| c.sync(0).map_err(|_| ()))
        });
    }

    pub(super) fn on_core_sync_done(&mut self, seq: spa::utils::result::AsyncSeq) -> bool {
        if self.default_metadata_sync == Some(seq) {
            self.default_metadata_sync = None;
            self.defaults_known = true;
            self.recover_defaults();
            // A switch to Apps (or a release) that arrived before this
            // sync deferred its restore and kept the snapshot: finish it.
            if !self.system_default && self.prev_defaults.is_some() {
                self.restore_defaults();
            }
        }
        self.journal.on_sync_done(seq)
    }

    /// Repair a session default left behind by a previous run that died before
    /// restoring it. Runs once, when the metadata contents are known. Keeps the
    /// journal on disk until PipeWire confirms the restore sync (if writes were
    /// issued).
    pub(super) fn recover_defaults(&mut self) {
        let Some((path, snapshot)) = self.pending_recovery.clone() else {
            return;
        };
        if !self.defaults_known || self.meta.is_none() {
            return;
        }
        let ours = |name: Option<&str>| {
            name.is_some_and(|name| snapshot.written.iter().any(|written| written == name))
        };
        let mut touched = false;
        if ours(self.default_sink.as_deref()) {
            log::info!("recovering the session default sink left over from an earlier run");
            self.write_raw_default(EFFECTIVE_KEY, snapshot.effective.clone());
            touched = true;
        }
        if ours(self.configured_sink.as_deref()) {
            self.write_raw_default(CONFIGURED_KEY, snapshot.configured.clone());
            touched = true;
        }
        if !touched {
            log::debug!(
                "discarding {}: neither default key points at our sink",
                path.display()
            );
        }
        let core = self.core.clone();
        self.journal.finish_restore(Some(&path), touched, || {
            core.as_ref()
                .ok_or(())
                .and_then(|c| c.sync(0).map_err(|_| ()))
        });
        self.pending_recovery = None;
    }

    /// Whether our DSP sink is in the graph right now.
    pub(super) fn dsp_sink_present(&self) -> bool {
        self.nodes
            .values()
            .any(|node| node.choice == Some(SinkChoice::Dsp))
    }

    pub(super) fn set_system_default(&mut self, enabled: bool) {
        if !enabled && !self.system_default && self.prev_defaults.is_none() {
            // Nothing to restore: never clobber the session default.
            return;
        }
        if enabled {
            if self.dsp_sink_present() {
                self.enter_system_default();
            } else {
                // No sink to point at yet (the engine waits for its device):
                // the supervisor takes the default once it appears.
                self.system_default = true;
            }
        } else {
            self.system_default = false;
            self.restore_defaults();
        }
    }
}

fn display_name(name: Option<&str>) -> &str {
    name.unwrap_or("(unset)")
}
