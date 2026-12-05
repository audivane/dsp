//! The session default sink as it was before takeover, kept on disk so a
//! crash can be repaired, and the journal that guards the restore file.

use super::*;

/// The session default sink, as it was before this daemon took it over.
///
/// Both `default` metadata keys are kept independently: WirePlumber's effective
/// default (`default.audio.sink`) is *not* the user's configured preference
/// (`default.configured.audio.sink`), and restoring one over the other destroys
/// that preference. Raw JSON values are stored so an absent key is restored
/// absent, not as an empty default.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub(super) struct DefaultSnapshot {
    /// Sink names this daemon wrote. A key is only restored while it still
    /// points at one of them; a user's later choice is never overwritten.
    pub(super) written: Vec<String>,
    /// Raw `default.audio.sink` value, `None` when the key was absent.
    pub(super) effective: Option<String>,
    /// Raw `default.configured.audio.sink` value, `None` when absent.
    pub(super) configured: Option<String>,
}

pub(super) const EFFECTIVE_KEY: &str = "default.audio.sink";
pub(super) const CONFIGURED_KEY: &str = "default.configured.audio.sink";

/// Atomically persist `snap` (temp file in the same directory, fsync, rename).
pub(super) fn save_snapshot(path: &Path, snap: &DefaultSnapshot) -> std::io::Result<()> {
    let json = serde_json::to_vec_pretty(snap)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "default-sink-restore.json".into());
    let tmp = path.with_file_name(format!(".{name}.tmp.{}", std::process::id()));
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)?;
    file.write_all(&json)?;
    file.write_all(b"\n")?;
    file.sync_all()?;
    drop(file);
    match fs::rename(&tmp, path) {
        Ok(()) => {}
        Err(err) => {
            let _ = fs::remove_file(&tmp);
            return Err(err);
        }
    }
    if let Some(parent) = path.parent()
        && let Ok(dir) = fs::File::open(parent)
    {
        let _ = dir.sync_all();
    }
    Ok(())
}

pub(super) fn load_snapshot(path: &Path) -> Option<DefaultSnapshot> {
    let text = fs::read_to_string(path).ok()?;
    match serde_json::from_str::<DefaultSnapshot>(&text) {
        Ok(snapshot) => Some(snapshot),
        Err(err) => {
            log::warn!("ignoring unreadable {}: {err}", path.display());
            None
        }
    }
}

pub(super) fn remove_snapshot(path: &Path) {
    match fs::remove_file(path) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => log::warn!("cannot remove {}: {err}", path.display()),
    }
}

/// Tracks the default-sink restore journal across async PipeWire `core.sync`
/// acknowledgements so the on-disk file is never removed before PipeWire
/// confirms the restore writes, and is preserved on disconnect/error/timeout.
#[derive(Debug)]
pub(super) struct RestoreJournalTracker<S> {
    journal_gen: u64,
    pending_syncs: Vec<(S, u64, Option<PathBuf>)>,
    quit_seq: Option<S>,
    disconnected: bool,
}

impl<S> Default for RestoreJournalTracker<S> {
    fn default() -> Self {
        Self {
            journal_gen: 0,
            pending_syncs: Vec::new(),
            quit_seq: None,
            disconnected: false,
        }
    }
}

impl<S: Copy + Eq> RestoreJournalTracker<S> {
    pub(super) fn note_snapshot_saved(&mut self) -> u64 {
        self.journal_gen = self.journal_gen.saturating_add(1);
        self.journal_gen
    }

    pub(super) fn finish_restore<F>(&mut self, path: Option<&Path>, touched: bool, sync_fn: F)
    where
        F: FnOnce() -> Result<S, ()>,
    {
        if !touched {
            if let Some(p) = path
                && !self
                    .pending_syncs
                    .iter()
                    .any(|(_, sync_gen, _)| *sync_gen == self.journal_gen)
            {
                remove_snapshot(p);
            }
            return;
        }
        if self.disconnected {
            // Preserve journal on disk when PipeWire is disconnected/errored.
            return;
        }
        match sync_fn() {
            Ok(seq) => {
                self.pending_syncs
                    .push((seq, self.journal_gen, path.map(Path::to_path_buf)));
            }
            Err(()) => {
                // PipeWire rejected core.sync; preserve the journal on disk so
                // the next daemon start recovers it.
                if let Some(p) = path {
                    log::warn!(
                        "core.sync failed after requesting default-sink restore; keeping {}",
                        p.display()
                    );
                }
            }
        }
    }

    /// Handle a `PW_ID_CORE` `done` event. Deletes the journal only if its
    /// generation still matches `self.journal_gen` and no disconnect occurred.
    /// Returns `true` when `Command::Quit` was waiting on this `seq`.
    pub(super) fn on_sync_done(&mut self, seq: S) -> bool {
        let mut remaining = Vec::with_capacity(self.pending_syncs.len());
        for (pending_seq, sync_gen, path_opt) in self.pending_syncs.drain(..) {
            if pending_seq == seq {
                if !self.disconnected
                    && sync_gen == self.journal_gen
                    && let Some(path) = path_opt
                {
                    remove_snapshot(&path);
                }
            } else {
                remaining.push((pending_seq, sync_gen, path_opt));
            }
        }
        self.pending_syncs = remaining;

        if self.quit_seq == Some(seq) {
            self.quit_seq = None;
            true
        } else {
            false
        }
    }

    pub(super) fn on_core_error(&mut self) {
        self.disconnected = true;
        self.quit_seq = None;
        // Preserve any un-acknowledged restore journals on disk.
    }

    /// Begin waiting for the latest pending restore sync during `Quit`.
    /// Returns `true` if `main_loop` should remain running until `done` or timeout.
    pub(super) fn begin_quit_wait(&mut self) -> bool {
        if self.disconnected {
            return false;
        }
        if let Some((seq, _, _)) = self.pending_syncs.last() {
            self.quit_seq = Some(*seq);
            true
        } else {
            false
        }
    }

    pub(super) fn is_waiting_for_quit(&self) -> bool {
        self.quit_seq.is_some() && !self.disconnected
    }

    /// Called when the bounded `Quit` fallback timer expires before `core.done`.
    /// Preserves the un-acknowledged journal on disk.
    pub(super) fn on_quit_timeout(&mut self) -> bool {
        if self.quit_seq.take().is_some() {
            log::warn!(
                "timed out waiting for PipeWire sync after default-sink restore; \
                 preserving restore journal"
            );
            true
        } else {
            false
        }
    }
}

/// Crash-safety file for the session default (see `Graph::enter_system_default`).
pub fn default_restore_path() -> Option<PathBuf> {
    std::env::var_os("XDG_RUNTIME_DIR").map(|dir| {
        PathBuf::from(dir)
            .join("audivane-dsp")
            .join("default-sink-restore.json")
    })
}

pub(super) fn parse_default_name(value: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(value).ok()?;
    value
        .get("name")
        .and_then(|v| v.as_str())
        .map(str::to_string)
}
