//! Whole-config and single-edit commits: validate, apply, persist.

use super::helpers::*;
use super::*;

impl Service {
    // ------------------------------------------------------------ config

    /// Validate, apply, remember and queue a whole config.
    ///
    /// If the engine rejects it nothing changes. The disk write is coalesced
    /// (see [`Persister`]): a queued write failure is logged and reported in
    /// `Status.error`, never by failing this call (the reply may already be on
    /// the wire).
    pub(super) fn apply_config(&self, cfg: EngineConfig) -> Result<(), RpcError> {
        let _mutation = self.lock_mutation();
        let mut cfg = cfg;
        let current = self.config();
        // The level (volume, balance, mute) is set by `set_volume` only: a
        // whole config is usually a client's copy edited for something else,
        // and its level may be one that has changed since (or another
        // daemon's). The volume settings (mode, levels of the card, ceiling,
        // sink policy, guard) still apply.
        cfg.volume.volume_db = current.volume.volume_db;
        cfg.volume.balance_db = current.volume.balance_db;
        cfg.volume.muted = current.volume.muted;
        // The room calibration is the daemon's (`bundle_load`,
        // `bundle_unload`): a whole config keeps it, its record following
        // what the config does to the calibrated followers.
        cfg.calibration = current.calibration.clone();
        crate::control::calibration::follow_edits(&mut cfg);
        // So are the outputs' identities: a device the client kept keeps
        // its identity, one it changed takes the new card's.
        let cards = self.cards_if(device_identity::devices_changed(&current, &cfg));
        device_identity::carry(&current, &mut cfg, &cards);
        let identity = self.reconcile_edit(&current, &mut cfg, cards);
        // Only then normalize and validate: the ignored fields are not
        // checked, the ones that apply are. A side B the client sets must
        // apply to its chain A (normalizing would turn A/B off instead).
        if let Some(ab) = &cfg.ab {
            crate::control::ab_side::materialize(&cfg.chain, &ab.b).map_err(invalid_params)?;
        }
        if let Some(note) = config::normalize_config(&mut cfg) {
            log::info!("set_config: {note}");
        }
        config::validate(&cfg).map_err(invalid_params)?;
        self.validate_live(&current, &cfg)?;
        self.adopt_sink_levels(&current, &mut cfg);
        // Chain B is normalized by the caller; keep this a hard invariant.
        config::normalize_config(&mut cfg);
        self.engine_apply_identified(&cfg, identity, ApplyKind::Edit)?;
        // Presets the new config names but the cache lacks are read now,
        // outside the config lock.
        let cache = self
            .lock_presets()
            .clone()
            .refreshed(self.store.as_ref(), &cfg);
        {
            let mut guard = self.lock_config();
            *guard = cfg.clone();
            self.note_levels(&guard);
            *self.lock_presets() = cache;
        }
        *self.ab_current.lock().unwrap_or_else(|e| e.into_inner()) = AbSide::A;
        self.apply_routing_locked(&cfg);
        self.note_config_change();
        self.persist(&cfg)
    }

    /// Edit a clone of the config, validate it, apply it, queue it for disk,
    /// and make it the current config. A validation or engine failure leaves
    /// everything as it was.
    pub(super) fn edit<F>(&self, edit: F) -> Result<EngineConfig, RpcError>
    where
        F: FnOnce(&mut EngineConfig),
    {
        let _mutation = self.lock_mutation();
        self.edit_locked(edit, None)
    }

    pub(super) fn edit_locked<F>(
        &self,
        edit: F,
        preset_cache: Option<Preset>,
    ) -> Result<EngineConfig, RpcError>
    where
        F: FnOnce(&mut EngineConfig),
    {
        self.edit_locked_kind(edit, preset_cache, ApplyKind::Edit)
    }

    pub(super) fn edit_locked_kind<F>(
        &self,
        edit: F,
        preset_cache: Option<Preset>,
        kind: ApplyKind,
    ) -> Result<EngineConfig, RpcError>
    where
        F: FnOnce(&mut EngineConfig),
    {
        let old = self.config();
        let mut next = old.clone();
        edit(&mut next);
        crate::control::calibration::follow_edits(&mut next);
        let identity = if device_identity::outputs_changed(&old, &next) {
            let cards = self.cards_if(true);
            device_identity::fill(&old, &mut next, &cards);
            self.reconcile_edit(&old, &mut next, cards)
        } else {
            None
        };
        self.adopt_sink_levels(&old, &mut next);
        // Normalize before validating: chain B must follow A, never make a
        // chain A edit fail because chain B still has the old upsampler.
        if let Some(note) = config::normalize_config(&mut next) {
            log::info!("{note}");
        }
        if let (Some(ab), Some(_)) = (&next.ab, &old.ab) {
            for note in crate::control::ab_side::edit_notes(&ab.b, &old.chain, &next.chain) {
                log::info!("{note}");
            }
        }
        config::validate(&next).map_err(invalid_params)?;
        self.validate_live(&old, &next)?;
        self.engine_apply_identified(&next, identity, kind)?;
        {
            let mut guard = self.lock_config();
            *guard = next.clone();
            self.note_levels(&guard);
            if let Some(preset) = preset_cache {
                self.lock_presets().set(preset.part, Some(preset));
            }
        }
        // A level-only edit (a slew step, the desktop's volume keys) leaves
        // routing and the guard as they are: no graph round trip per step.
        if !level_only_change(&old, &next) {
            self.apply_routing_locked(&next);
        }
        self.note_config_change();
        self.persist(&next)?;
        Ok(next)
    }
}

/// True when `next` differs from `old` only in the volume level, balance or
/// mute.
pub(super) fn level_only_change(old: &EngineConfig, next: &EngineConfig) -> bool {
    let mut levels = old.clone();
    levels.volume.volume_db = next.volume.volume_db;
    levels.volume.balance_db = next.volume.balance_db;
    levels.volume.muted = next.volume.muted;
    levels == *next
}
