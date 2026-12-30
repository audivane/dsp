//! Config persistence lifecycle and the generation counters.

use super::*;

impl Service {
    /// A committed config write (under the mutation lock). It supersedes
    /// the live circuit edits queued before it, unless it is their own.
    pub(super) fn note_config_change(&self) {
        self.note_live_config_write();
        self.structural_revision.fetch_add(1, Ordering::Relaxed);
        self.note_level_change();
    }

    pub(super) fn note_level_change(&self) {
        self.config_gen.fetch_add(1, Ordering::Relaxed);
    }

    /// Generation counters for the IPC event pump (config/preset events).
    pub fn config_generation(&self) -> u64 {
        self.config_gen.load(Ordering::Relaxed)
    }

    pub fn presets_generation(&self) -> u64 {
        self.presets_gen.load(Ordering::Relaxed)
    }

    /// Queue `cfg` for the coalesced writer. Always `Ok`: persistence errors
    /// are asynchronous now and surface through [`Service::persist_error`].
    ///
    /// Callers must hold `self.mutation` so queued snapshots match commit order.
    pub(super) fn persist(&self, cfg: &EngineConfig) -> Result<(), RpcError> {
        if let Some(persister) = &self.persister {
            persister.mark(cfg);
        }
        Ok(())
    }

    /// Write any queued config change now (shutdown path).
    pub fn flush_persist(&self) -> Result<(), RpcError> {
        match &self.persister {
            Some(persister) => persister.flush().map_err(|err| RpcError {
                code: RpcError::IO,
                message: err.to_string(),
            }),
            None => Ok(()),
        }
    }

    /// Stop and join the config writer thread (after [`Service::flush_persist`]).
    pub fn stop_persist(&self) {
        if let Some(persister) = &self.persister {
            persister.stop();
        }
    }

    /// Last failed config write, if any.
    pub fn persist_error(&self) -> Option<String> {
        self.persister.as_ref().and_then(|p| p.last_error())
    }
}
