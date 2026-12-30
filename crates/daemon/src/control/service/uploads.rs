//! `uploads_list` and `uploads_remove`: the engine decides what an uploaded
//! file is used by and removes it under the build slot and mutation locks.

use super::helpers::*;
use super::*;
use crate::control::presets::PresetStore;
use crate::control::uploads::{self, CheckedTarget};
use audivane_platform::identity::canonical_dir;
use audivane_protocol::ipc::UploadUseKind;
use std::path::PathBuf;

impl Service {
    pub(super) fn snapshot_tracker(&self) -> uploads::SnapshotTracker {
        uploads::SnapshotTracker::shared(self.uploads_root().to_owned(), self.reservations.clone())
    }

    /// Remove the files `tracker` created that nothing references any
    /// more, under the mutation lock (the caller holds no lock), so a
    /// file another call committed meanwhile is kept.
    pub(super) fn rollback_snapshot(&self, tracker: uploads::SnapshotTracker) {
        let _mutation = self.lock_mutation();
        self.rollback_snapshot_locked(tracker);
    }

    /// [`Self::rollback_snapshot`] for a caller already holding the
    /// mutation lock.
    pub(super) fn rollback_snapshot_locked(&self, mut tracker: uploads::SnapshotTracker) {
        let cfg = self.config();
        let refs = self.upload_refs(&cfg);
        let paths: Vec<PathBuf> = refs.into_iter().map(|(p, _)| p).collect();
        tracker.rollback(&paths);
    }

    fn upload_refs(&self, cfg: &EngineConfig) -> Vec<(PathBuf, audivane_protocol::ipc::UploadUse)> {
        let mut refs = uploads::referenced_files(cfg);
        if let Some(store) = &self.store {
            let presets = PresetStore::alongside(store);
            refs.extend(uploads::preset_files(&presets));
        }
        refs
    }

    /// [`Call::UploadsList`]: read-only, beyond a config snapshot.
    pub(super) fn uploads_list(&self) -> Result<Value, RpcError> {
        let cfg = self.config();
        let refs = self.upload_refs(&cfg);
        let list = uploads::list_uploads(self.uploads_root(), &refs)?;
        to_value(&list)
    }

    /// [`Call::UploadsRemove`]: refuse while a build holds the slot, check
    /// the path and current uses under the mutation lock, rename the target
    /// to a hidden `.removing-*` name, release both locks, then delete it.
    pub(super) fn uploads_remove(
        &self,
        path: &str,
        ignore_presets: bool,
    ) -> Result<Value, RpcError> {
        let slot = match self.chain_edit.try_lock() {
            Ok(guard) => guard,
            Err(std::sync::TryLockError::WouldBlock) => return Err(uploads::busy()),
            Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
        };
        let mutation = self.lock_mutation();
        let target = match uploads::check_removal_path(self.uploads_root(), path)? {
            CheckedTarget::AlreadyRemoved => return Err(uploads::already_removed()),
            CheckedTarget::Target { path, .. } => path,
        };
        let reservations = self.reservations.lock().unwrap_or_else(|e| e.into_inner());
        if reservations.contains_key(&canonical_dir(&target)) {
            return Err(uploads::busy());
        }
        let cfg = self.config();
        let refs = self.upload_refs(&cfg);
        let files = uploads::target_files(&target);
        let uses = uploads::uses_for_files(&files, &refs);
        let blocked = uses
            .iter()
            .any(|u| u.kind != UploadUseKind::Preset || !ignore_presets);
        if blocked {
            return Err(uploads::in_use(&uses));
        }
        let root = canonical_dir(self.uploads_root());
        let dest = root.join(format!(".removing-{}", super::super::id::fresh()));
        rename_retrying(&target, &dest)?;
        drop(reservations);
        drop(mutation);
        drop(slot);
        if let Err(e) = uploads::remove_any(&dest) {
            log::warn!("cannot delete {}: {e}", dest.display());
        }
        uploads::clean_removing(&root);
        Ok(Value::Null)
    }
}

/// Rename the target aside. On Windows a scanner or indexer can hold a
/// fresh file open for a moment: retry for up to a second, then answer
/// busy so the user can try again.
fn rename_retrying(target: &std::path::Path, dest: &std::path::Path) -> Result<(), RpcError> {
    let io = |e: std::io::Error| RpcError {
        code: RpcError::IO,
        message: e.to_string(),
    };
    #[cfg(windows)]
    {
        // ERROR_ACCESS_DENIED and ERROR_SHARING_VIOLATION.
        let held = |e: &std::io::Error| matches!(e.raw_os_error(), Some(5 | 32));
        for _ in 0..10 {
            match std::fs::rename(target, dest) {
                Err(e) if held(&e) => std::thread::sleep(std::time::Duration::from_millis(100)),
                other => return other.map_err(io),
            }
        }
        match std::fs::rename(target, dest) {
            Err(e) if held(&e) => Err(uploads::busy()),
            other => other.map_err(io),
        }
    }
    #[cfg(not(windows))]
    std::fs::rename(target, dest).map_err(io)
}
