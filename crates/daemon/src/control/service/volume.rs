//! Volume level state, the guarded volume revision and volume replies.

use super::helpers::*;
use super::*;

impl Service {
    /// The outputs whose cards get a hardware slider: the master, then
    /// the followers.
    fn hardware_outputs(&self) -> Vec<String> {
        let cfg = self.config();
        std::iter::once(cfg.device.clone())
            .chain(cfg.outputs.followers.iter().map(|f| f.device.clone()))
            .collect()
    }

    /// `get_hardware_volume`: each DAC's level, read now.
    pub(super) fn get_hardware_volume(&self) -> Result<Value, RpcError> {
        to_value(&self.hw_volume.get_all(&self.hardware_outputs()))
    }

    /// `set_hardware_volume`: write one DAC's level (coalesced with the
    /// calls around it) and read it back. Takes no config or mutation
    /// lock: nothing is stored.
    pub(super) fn set_hardware_volume(
        &self,
        device: &str,
        level_db: f64,
    ) -> Result<Value, RpcError> {
        if !level_db.is_finite() {
            return Err(RpcError {
                code: RpcError::INVALID_PARAMS,
                message: "level_db must be a number of dB".into(),
            });
        }
        match self
            .hw_volume
            .set(&self.hardware_outputs(), device, level_db)
        {
            Ok(v) => to_value(&v),
            Err(e) => Err(RpcError {
                code: if e == crate::control::hardware_volume::MixerError::NotAnOutput {
                    RpcError::INVALID_PARAMS
                } else {
                    RpcError::BAD_STATE
                },
                message: crate::control::hardware_volume::reason(device, &e),
            }),
        }
    }

    /// `set_volume` (`guard: None`) and `set_volume_guarded` (`guard:
    /// Some((if_instance, if_revision))`, compare-and-set).
    /// Absent level fields keep their current value.
    pub(super) fn set_volume(
        &self,
        volume_db: Option<f64>,
        balance_db: Option<f64>,
        muted: Option<bool>,
        guard: Option<(String, u64)>,
    ) -> Result<Value, RpcError> {
        // Every level change holds the mutation lock: the check and
        // the write below see the same revision.
        let _mutation = self.lock_mutation();
        if let Some((want, _)) = &guard
            && *want != self.instance
        {
            return Err(RpcError {
                code: RpcError::STALE_INSTANCE,
                message: format!(
                    "this volume change was made for engine instance {want:?}, which has \
                             since restarted; read the current volume and try again"
                ),
            });
        }
        if let Some(&(_, want)) = guard.as_ref() {
            let now = self.level_state().1;
            if want != now {
                return Err(RpcError {
                    code: RpcError::STALE_REVISION,
                    message: format!(
                        "the volume changed since revision {want} (now {now}); read \
                                 the current volume and try again"
                    ),
                });
            }
        }
        // Nothing to change (a guarded write without level fields): the
        // current level, with no side effects (a desktop ramp goes on, the
        // engine and the config generation are not touched).
        if volume_db.is_none() && balance_db.is_none() && muted.is_none() {
            let cfg = self.config();
            let (applied, revision) = self.level_state();
            return to_value(&self.volume_status(&cfg, applied, revision));
        }
        // Our own control is never slowed down by the guard, but it
        // never exceeds the ceiling either.
        self.lock_sink_guard().cancel();
        let ceiling = volume_guard::ceiling_db(&self.config().volume);
        // Out of the protocol range stays an error (validation).
        let volume_db = volume_db.map(|volume_db| {
            if volume_db > ceiling + EPS_DB && volume_db <= audivane_protocol::ipc::VOLUME_MAX_DB {
                self.volume_log.record(
                    VolumeSource::Control,
                    volume_db,
                    ceiling,
                    BlockReason::Capped,
                );
                ceiling
            } else {
                volume_db
            }
        });
        let cfg = self.edit_locked(
            |cfg| {
                cfg.volume = VolumeConfig {
                    volume_db: volume_db.unwrap_or(cfg.volume.volume_db),
                    balance_db: balance_db.unwrap_or(cfg.volume.balance_db),
                    muted: muted.unwrap_or(cfg.volume.muted),
                    ..cfg.volume
                };
            },
            None,
        )?;
        let (applied, revision) = self.level_state();
        to_value(&self.volume_status(&cfg, applied, revision))
    }

    /// `applied`: the engine's volume, read together with `revision` (see
    /// [`Service::level_state`]).
    pub(super) fn volume_status(
        &self,
        cfg: &EngineConfig,
        applied: Option<VolumeStatus>,
        revision: u64,
    ) -> VolumeStatus {
        let mut status = applied.unwrap_or_else(|| VolumeStatus::from_config(&cfg.volume));
        (status.blocked, status.last_blocked) = self.volume_log.snapshot();
        status.instance = Some(self.instance.clone());
        status.revision = Some(revision);
        // The clip tick is the selected side's: a blind test hides it.
        if self.ab_blind_active(cfg) {
            status.amp_clip_db = None;
        }
        status
    }

    /// Bump the level revision when `cfg`'s level state differs from the
    /// last one noted, and end a blind test when `cfg` has no A/B. Called
    /// with the config lock held, right after a commit.
    pub(super) fn note_levels(&self, cfg: &EngineConfig) {
        if cfg.ab.is_none() {
            self.ab_blind
                .store(false, std::sync::atomic::Ordering::Relaxed);
        }
        let mut l = self.levels.lock().unwrap_or_else(|e| e.into_inner());
        let now = levels_of(cfg);
        if now != l.levels {
            l.levels = now;
            l.revision += 1;
        }
    }

    /// The engine's applied volume and the [`VolumeStatus::revision`] that
    /// goes with it. See [`Service::level_state_locked`].
    pub(super) fn level_state(&self) -> (Option<VolumeStatus>, u64) {
        let config = self.lock_config();
        self.level_state_locked(&config)
    }

    /// The revision counts changes of the configured level (bumped at each
    /// commit, [`Service::note_levels`]) and of the level the engine reports as
    /// applied, which can move on its own (a staged hardware raise landing, a
    /// mixer readback on start-up or a reopen). The applied level is read here
    /// under the same locks the guarded write checks with, and a change of it
    /// bumps the revision first: one revision always goes with one applied
    /// level, so a write computed from an interim status is refused. Called
    /// with the config lock held.
    pub(super) fn level_state_locked(&self, _config: &EngineConfig) -> (Option<VolumeStatus>, u64) {
        let mut l = self.levels.lock().unwrap_or_else(|e| e.into_inner());
        let (applied, generation) = self.engine.volume_state();
        if generation != l.applied_generation {
            l.applied_generation = generation;
            l.revision += 1;
        }
        (applied, l.revision)
    }
}
