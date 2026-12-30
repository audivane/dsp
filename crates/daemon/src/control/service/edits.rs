//! Whole-config and single-edit commits: validate, apply, persist.

use super::chain_edit::Landing;
use super::helpers::*;
use super::preset_api::PresetChange;
use super::*;

struct ConfigEdit {
    identity: Option<(device_identity::Outcome, Vec<CardFacts>)>,
    note: Option<String>,
}

impl Service {
    /// Validate, apply, remember and queue a whole config.
    ///
    /// If the engine rejects it nothing changes. The disk write is coalesced
    /// (see [`Persister`]): a queued write failure is logged and reported in
    /// `Status.error`, never by failing this call (the reply may already be on
    /// the wire).
    pub(super) fn apply_config(&self, mut cfg: EngineConfig) -> Result<Value, RpcError> {
        // Snapshot the config's files (chain, A/B and the followers'
        // patches; the calibration is the daemon's own and keeps its
        // paths) before the edit builds from them. The tracker spans
        // the whole edit, whose build runs off the mutation lock, and
        // rollback re-checks references under that lock.
        let mut tracker = self.snapshot_tracker();
        if let Err(e) =
            crate::control::uploads::snapshot_config(&mut tracker, &mut cfg, &self.config())
        {
            self.rollback_snapshot(tracker);
            return Err(e);
        }
        match self.replace_filters(
            || self.prepare_config(cfg.clone()),
            |current, mut cfg, edit, landing| {
                if landing == Landing::Full {
                    if self.save_unused_limit(current, &cfg)? {
                        return self.conv_notes_reply();
                    }
                    config::validate(&cfg).map_err(invalid_params)?;
                    self.validate_live(current, &cfg)?;
                    self.adopt_sink_levels(current, &mut cfg);
                    config::normalize_config(&mut cfg);
                    self.engine_apply_identified(&cfg, edit.identity, ApplyKind::Edit)?;
                }
                if let Some(note) = edit.note {
                    log::info!("set_config: {note}");
                }
                self.remember_config(&cfg)?;
                // Read the warnings before the next writer can replace them.
                self.conv_notes_reply()
            },
        ) {
            Ok(ok) => Ok(ok),
            Err(e) => {
                self.rollback_snapshot(tracker);
                Err(e)
            }
        }
    }

    /// Resolve the daemon-owned fields before classifying the replacement.
    fn prepare_config(
        &self,
        mut cfg: EngineConfig,
    ) -> Result<(EngineConfig, EngineConfig, ConfigEdit), RpcError> {
        let current = self.config();
        // Ignore stale client levels. Volume settings (mode, ceiling,
        // sink policy and guard) still apply.
        copy_levels(&current, &mut cfg);
        // The room calibration is the daemon's (`bundle_load`,
        // `bundle_unload`): a whole config keeps it, its record following
        // what the config does to the calibrated followers.
        cfg.calibration = current.calibration.clone();
        // Windows: a follower named by friendly name is stored by its
        // endpoint id before IDs are carried, so a saved slot addressed by
        // name keeps its output ID.
        self.select_endpoints(&current, &mut cfg)?;
        // So are the outputs' identities: a device the client kept keeps
        // its identity, one it changed takes the new card's.
        crate::control::id::carry_outputs(&current.outputs.followers, &mut cfg.outputs.followers)
            .map_err(invalid_params)?;
        // After carrying IDs only new slots are unassigned. A replacement
        // can lower the limit or reorder existing slots, never insert extra
        // ones by pushing another device past the limit.
        if cfg.outputs.followers.len() > cfg.outputs.max_followers as usize
            && cfg.outputs.followers.iter().any(|f| f.output_id.is_empty())
        {
            return Err(follower::limit_reached(cfg.outputs.max_followers));
        }
        let cards = self.cards_if(device_identity::devices_changed(&current, &cfg));
        device_identity::carry(&current, &mut cfg, &cards);
        crate::control::calibration::follow_edits(&current, &mut cfg).map_err(invalid_params)?;
        protect_returning_followers(&current, &mut cfg)?;
        let identity = self.reconcile_edit(&current, &mut cfg, cards);
        // Only then normalize and validate: the ignored fields are not
        // checked, the ones that apply are. A side B the client sets must
        // apply to its chain A (normalizing would turn A/B off instead).
        if let Some(ab) = &cfg.ab {
            crate::control::ab_side::materialize(&cfg.chain, &ab.b).map_err(invalid_params)?;
        }
        let note = config::normalize_config(&mut cfg);
        Ok((current, cfg, ConfigEdit { identity, note }))
    }

    /// An unused increase or decrease has no live effects. Keep the normal
    /// persistence and revision ordering without disturbing audio or routing.
    fn save_unused_limit(&self, old: &EngineConfig, next: &EngineConfig) -> Result<bool, RpcError> {
        if old.outputs.max_followers == next.outputs.max_followers
            || old.outputs.playing().len() != next.outputs.playing().len()
        {
            return Ok(false);
        }
        let mut limit_only = old.clone();
        limit_only.outputs.max_followers = next.outputs.max_followers;
        if limit_only != *next {
            return Ok(false);
        }
        self.lock_config().outputs.max_followers = next.outputs.max_followers;
        self.note_config_change();
        self.persist(next)?;
        Ok(true)
    }

    fn remember_config(&self, cfg: &EngineConfig) -> Result<(), RpcError> {
        // Presets the new config names but the cache lacks are read now,
        // outside the config lock.
        let cache = self
            .lock_presets()
            .clone()
            .refreshed(self.store.as_ref(), cfg);
        {
            let mut guard = self.lock_config();
            self.replace_config_locked(&mut guard, cfg);
            *self.lock_presets() = cache;
        }
        self.apply_routing_locked(cfg);
        self.note_config_change();
        self.persist(cfg)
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
        preset_cache: Option<PresetChange>,
    ) -> Result<EngineConfig, RpcError>
    where
        F: FnOnce(&mut EngineConfig),
    {
        self.edit_locked_kind(edit, preset_cache, ApplyKind::Edit, |_| {})
    }

    pub(super) fn edit_locked_kind<F, G>(
        &self,
        edit: F,
        preset_cache: Option<PresetChange>,
        kind: ApplyKind,
        after_calibration: G,
    ) -> Result<EngineConfig, RpcError>
    where
        F: FnOnce(&mut EngineConfig),
        G: FnOnce(&mut EngineConfig),
    {
        let old = self.config();
        let mut next = old.clone();
        edit(&mut next);
        if self.save_unused_limit(&old, &next)? {
            return Ok(next);
        }
        self.select_endpoints(&old, &mut next)?;
        let outputs_changed = device_identity::outputs_changed(&old, &next);
        let cards = self.cards_if(outputs_changed);
        if outputs_changed {
            device_identity::fill(&old, &mut next, &cards);
        }
        crate::control::calibration::follow_edits(&old, &mut next).map_err(invalid_params)?;
        after_calibration(&mut next);
        let identity = self.reconcile_edit(&old, &mut next, cards);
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
        self.remember_edit(&next, preset_cache);
        // A level-only edit (a slew step, the desktop's volume keys) leaves
        // routing and the guard as they are: no graph round trip per step.
        if !level_only_change(&old, &next) {
            self.apply_routing_locked(&next);
        }
        self.note_config_change();
        self.persist(&next)?;
        Ok(next)
    }

    pub(super) fn remember_edit(&self, next: &EngineConfig, preset_cache: Option<PresetChange>) {
        let mut guard = self.lock_config();
        self.replace_config_locked(&mut guard, next);
        if let Some(preset) = preset_cache {
            preset.commit(&mut self.lock_presets());
        }
    }

    fn replace_config_locked(&self, current: &mut EngineConfig, next: &EngineConfig) {
        // A selection made during a build survives while the pair survives.
        if current.ab.is_some() != next.ab.is_some() {
            *self.ab_current.lock().unwrap_or_else(|e| e.into_inner()) = AbSide::A;
        }
        current.clone_from(next);
        self.note_levels(current);
    }
}

/// A whole-config client can submit stale enabled flags, omit IDs or
/// reorder slots. A slot entering the playing prefix needs a separate
/// enable after it returns, even when a standby calibration rejoins.
fn protect_returning_followers(
    old: &EngineConfig,
    next: &mut EngineConfig,
) -> Result<(), RpcError> {
    let parked = &old.outputs.followers[old.outputs.playing().len()..];
    let playing = next.outputs.playing().len();
    for (i, f) in next.outputs.followers.iter_mut().enumerate() {
        if parked.iter().any(|p| p.output_id == f.output_id) {
            if i >= playing && f.enabled {
                return Err(follower::parked(&f.device));
            }
            f.enabled = false;
        } else if f.output_id.is_empty()
            && next.calibration.as_ref().is_some_and(|cal| {
                cal.followers
                    .iter()
                    .any(|p| p.removed.is_none() && p.device == f.device)
            })
        {
            f.enabled = false;
        }
    }
    Ok(())
}

/// True when `next` differs from `old` only in the volume level, balance or
/// mute.
pub(super) fn level_only_change(old: &EngineConfig, next: &EngineConfig) -> bool {
    let mut levels = old.clone();
    copy_levels(next, &mut levels);
    levels == *next
}

pub(super) fn copy_levels(from: &EngineConfig, to: &mut EngineConfig) {
    to.volume.volume_db = from.volume.volume_db;
    to.volume.balance_db = from.volume.balance_db;
    to.volume.muted = from.volume.muted;
}
