//! Filter and preset edits built off the service and builder locks.
//!
//! An edit is captured under the mutation lock, built with only the build
//! slot held, then rechecked and published under the mutation lock again.
//! Functions that need the mutation lock take its guard as a witness.
//!
//! Lock order: build slot, then mutation, then the short service locks and
//! the engine's builder lock inside calls. The build slot is held from
//! capture through the candidate's drop, so a queued edit starts from its
//! predecessor's result. The candidate is a local declared before the second
//! mutation guard: every exit releases the mutation lock first, then frees
//! the candidate, then releases the build slot.

use super::edits::{copy_levels, level_only_change};
use super::fallback::{RatePlanKey, RatePlanState};
use super::helpers::*;
use super::identity::LiveAdmission;
use super::preset_api::PresetChange;
use super::*;
use audivane_dsp_core::upsampling::cpu_bench::KernelRates;
use audivane_protocol::ipc::ConvWarning;

/// The mutation lock's guard, passed as proof the caller holds it.
type Mutation<'a> = MutexGuard<'a, ()>;

/// What a staged edit was built from: everything `recheck` compares against
/// and everything the commit publishes.
struct ChainEditCapture {
    /// Admission baseline: the config when the edit was captured.
    old: EngineConfig,
    /// The request to publish and persist (levels rebased at recheck).
    next: EngineConfig,
    /// Preset files the request depends on must still be current.
    preset_generation: Option<u64>,
    /// The overload-mapped `next` the candidate was staged with.
    effective: EngineConfig,
    /// `structural_revision` at capture.
    revision: u64,
    /// `overload_generation` at capture.
    overload: u64,
    /// The installed rate plan: its `plan` is the identity rechecked, its
    /// key and rows are reused when the requested key matches.
    kept_plan: RatePlanState,
    /// Output caps, follower caps and playing rate admission ran against.
    live: LiveAdmission,
    /// The requested rate-plan key (pricing inputs).
    plan_key: RatePlanKey,
}

/// Admission results read off the mutation lock.
struct Prepared {
    rates: Option<&'static KernelRates>,
    plan: RatePlanState,
}

enum Request {
    Targeted { preset_generation: Option<u64> },
    Replacement,
}

/// At completion the mutation lock is held and the latest levels are in
/// the config. Only a published edit has reached the engine.
#[derive(PartialEq)]
pub(super) enum Landing {
    Full,
    Published,
}

/// A replacement may also change the names of the active presets. Keep
/// all other whole-config changes on the serialized path by default.
fn filter_only(old: &EngineConfig, next: &EngineConfig) -> bool {
    if !next.dsp_enabled || (old.chain == next.chain && old.ab == next.ab) {
        return false;
    }
    let mut filters = old.clone();
    filters.chain.clone_from(&next.chain);
    filters.ab.clone_from(&next.ab);
    filters.active_preset.clone_from(&next.active_preset);
    filters
        .active_part_presets
        .clone_from(&next.active_part_presets);
    filters == *next
}

impl Service {
    pub(super) fn set_speaker(
        &self,
        mut speaker: Option<audivane_protocol::SpeakerConfig>,
    ) -> Result<(), RpcError> {
        let _slot = self.chain_edit.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(s) = &mut speaker {
            // Keep the trusted provenance for gains and bypass. The builder
            // checks the actual file against it before playback. Reselecting
            // or enabling a profile resolves the destination afresh.
            if let Some(old) = self.config().chain.speaker
                && ((!s.enabled && old.path == s.path)
                    || crate::engine::speaker::gain_edit(&old, s))
            {
                s.compensated = old.compensated;
            } else {
                crate::engine::speaker::resolve(s).map_err(invalid_params)?;
            }
        }
        let mutation = self.lock_mutation();
        if speaker.as_ref().is_some_and(|s| s.enabled) && self.config().chain.speaker == speaker {
            // An identical edit normally takes the levels-only shortcut.
            // Reselecting a file explicitly requests fresh coefficients and state.
            self.edit_locked_kind(|_| {}, None, ApplyKind::SpeakerReload, |_| {})?;
        } else {
            self.edit_chain_held(mutation, |cfg| {
                cfg.chain.speaker = speaker;
                Ok(None)
            })?;
        }
        Ok(())
    }

    /// A targeted filter edit can build off the service and builder locks.
    /// Take the build slot before reading the config so a waiting edit starts
    /// from the preceding edit's result.
    pub(super) fn edit_chain(
        &self,
        edit: impl FnOnce(&mut EngineConfig),
    ) -> Result<Vec<ConvWarning>, RpcError> {
        self.edit_chain_with_presets(|cfg| {
            edit(cfg);
            Ok(None)
        })
    }

    /// Read the preset and prepare its cache update under the same mutation
    /// guard as the config snapshot, after any preceding build has finished.
    pub(super) fn edit_chain_with_presets(
        &self,
        edit: impl FnOnce(&mut EngineConfig) -> Result<Option<PresetChange>, RpcError>,
    ) -> Result<Vec<ConvWarning>, RpcError> {
        let _build_slot = self.chain_edit.lock().unwrap_or_else(|e| e.into_inner());
        let mutation = self.lock_mutation();
        self.edit_chain_held(mutation, edit)
    }

    /// [`Self::edit_chain_with_presets`] for a caller that holds the build
    /// slot and passes its mutation guard.
    pub(super) fn edit_chain_held(
        &self,
        mutation: Mutation<'_>,
        edit: impl FnOnce(&mut EngineConfig) -> Result<Option<PresetChange>, RpcError>,
    ) -> Result<Vec<ConvWarning>, RpcError> {
        let old = self.config();
        let mut raw = old.clone();
        let preset = edit(&mut raw)?;
        let mut next = raw.clone();
        crate::control::calibration::follow_edits(&old, &mut next).map_err(invalid_params)?;
        let note = config::normalize_config(&mut next);
        let request = Request::Targeted {
            preset_generation: preset.as_ref().map(|p| p.generation),
        };
        self.run_chain_edit(mutation, old, next, request, |old, next, landing| {
            if landing == Landing::Full {
                copy_levels(&next, &mut raw);
                self.edit_locked(|cfg| *cfg = raw, preset)?;
            } else {
                if let Some(note) = note {
                    log::info!("{note}");
                }
                if let (Some(ab), Some(_)) = (&next.ab, &old.ab) {
                    for note in crate::control::ab_side::edit_notes(&ab.b, &old.chain, &next.chain)
                    {
                        log::info!("{note}");
                    }
                }
                self.remember_edit(&next, preset);
                self.apply_routing_locked(&next);
                self.note_config_change();
                self.persist(&next)?;
            }
            Ok(self.engine.conv_warnings())
        })
    }

    fn can_ramp_ab_offset(&self, old: &EngineConfig, next: &EngineConfig) -> bool {
        let (Some(before), Some(after)) = (&old.ab, &next.ab) else {
            return false;
        };
        if before.level == after.level {
            return false;
        }
        // Compare materialized pairs even when the starting config still
        // has B's original output or limiter. The builder checks its actual
        // running pair and the swap queue before allowing the shortcut.
        let mut baseline = old.clone();
        config::normalize_ab(&mut baseline);
        if crate::engine::ab_level_only_offset(&baseline, next).is_none() {
            return false;
        }
        let effective = self.lock_overload().plan(next);
        self.engine.can_ramp_ab_offset(&effective)
    }

    /// A fixed A/B ramp or an unrelated whole-config change can supersede
    /// an older build. If the slot is busy, classify under mutation alone.
    /// A waiting writer releases mutation before taking the slot and then
    /// prepares from the preceding writer's result. No build is replayed.
    pub(super) fn replace_filters<C, R>(
        &self,
        prepare: impl Fn() -> Result<(EngineConfig, EngineConfig, C), RpcError>,
        finish: impl FnOnce(&EngineConfig, EngineConfig, C, Landing) -> Result<R, RpcError>,
    ) -> Result<R, RpcError> {
        let mut slot = self.chain_edit.try_lock().ok();
        loop {
            let mutation = self.lock_mutation();
            let (old, next, context) = prepare()?;
            // A full config or explicit B patch can resend the profile path
            // with a gain edit. Only a reselection may change its destination.
            for (before, after) in std::iter::once((&old.chain, &next.chain)).chain(
                old.ab
                    .as_ref()
                    .zip(next.ab.as_ref())
                    .map(|(a, b)| (&a.chain_b, &b.chain_b)),
            ) {
                if let (Some(prev), Some(s)) = (&before.speaker, &after.speaker)
                    && s.enabled
                    && crate::engine::speaker::gain_edit(prev, s)
                    && prev.compensated != s.compensated
                {
                    return Err(invalid_params(
                        "Speaker Lab destination changed. Select the profile again.",
                    ));
                }
            }
            if !filter_only(&old, &next) || self.can_ramp_ab_offset(&old, &next) {
                return finish(&old, next, context, Landing::Full);
            }
            if slot.is_some() {
                return self.run_chain_edit(
                    mutation,
                    old,
                    next,
                    Request::Replacement,
                    |old, next, landing| finish(old, next, context, landing),
                );
            }
            drop(mutation);
            slot = Some(self.chain_edit.lock().unwrap_or_else(|e| e.into_inner()));
        }
    }

    /// The caller owns the build slot. Finish the RPC under mutation on
    /// both paths, including when the engine declines after pricing.
    fn run_chain_edit<R>(
        &self,
        mutation: Mutation<'_>,
        old: EngineConfig,
        next: EngineConfig,
        request: Request,
        finish: impl FnOnce(&EngineConfig, EngineConfig, Landing) -> Result<R, RpcError>,
    ) -> Result<R, RpcError> {
        if device_identity::outputs_changed(&old, &next) || level_only_change(&old, &next) {
            return finish(&old, next, Landing::Full);
        }
        let effective = self.lock_overload().plan(&next);
        let Some(mut candidate) = self
            .engine
            .stage_chain_edit(&effective)
            .map_err(engine_error)?
        else {
            return finish(&old, next, Landing::Full);
        };
        let preset_generation = match request {
            Request::Targeted { preset_generation } => preset_generation,
            Request::Replacement => (next.active_preset.is_some()
                || !next.active_part_presets.is_empty())
            .then(|| self.presets_generation()),
        };
        let live = self.live_admission(&next);
        let plan_key = self.rate_plan_key(&next, live.caps.clone());
        let mut cap = Box::new(ChainEditCapture {
            old,
            next,
            preset_generation,
            effective,
            revision: self.structural_revision.load(Ordering::Relaxed),
            overload: self.overload_generation(),
            kept_plan: self.lock_rate_plan().clone(),
            live,
            plan_key,
        });
        drop(mutation);
        let prepared = cap.prepare(self)?;
        let built = candidate.build(&prepared.plan.plan).map_err(engine_error)?;

        // Released before candidate destruction on every exit, even refusal.
        let mutation = self.lock_mutation();
        cap.recheck(self, &mutation)?;
        if !built && matches!(request, Request::Targeted { .. }) {
            // A targeted reopen is repriced on the current landing as before.
            return finish(&cap.old, cap.next, Landing::Full);
        }
        let effective = cap.recheck_landing(self, &mutation, &prepared)?;
        if !built {
            candidate.check_fallback().map_err(engine_error)?;
            return finish(&cap.old, cap.next, Landing::Full);
        }
        candidate
            .commit(&effective, &prepared.plan.plan)
            .map_err(engine_error)?;
        self.cancel_replaced_ab_measure(&cap.next);
        self.commit_rate_plan(prepared.plan);
        self.commit_overload_request(&cap.next);
        finish(&cap.old, cap.next, Landing::Published)
    }
}

impl ChainEditCapture {
    /// Validate and pick the rate plan. Runs off the mutation lock: the CPU
    /// rate lookup can start the benchmark.
    fn prepare(&self, svc: &Service) -> Result<Prepared, RpcError> {
        config::validate(&self.next).map_err(invalid_params)?;
        let rates = svc.engine.cpu_rates();
        self.live.validate(rates, &self.old, &self.next)?;
        let plan = if rates.is_some() && self.kept_plan.key.as_ref() == Some(&self.plan_key) {
            self.kept_plan.clone()
        } else {
            RatePlanState::build(&self.next, rates, self.plan_key.clone())
        };
        Ok(Prepared { rates, plan })
    }

    /// A declined build must not overwrite a newer edit either. Rebase
    /// levels only, and reject changed admission inputs without replay.
    fn recheck(&mut self, svc: &Service, _mutation: &Mutation<'_>) -> Result<(), RpcError> {
        if svc.structural_revision.load(Ordering::Relaxed) != self.revision
            || self
                .preset_generation
                .is_some_and(|generation| generation != svc.presets_generation())
            || svc.overload_generation() != self.overload
            || svc.lock_rate_plan().plan != self.kept_plan.plan
        {
            return Err(stale_chain_edit());
        }
        copy_levels(&svc.config(), &mut self.next);
        Ok(())
    }

    fn recheck_landing(
        &self,
        svc: &Service,
        _mutation: &Mutation<'_>,
        prepared: &Prepared,
    ) -> Result<EngineConfig, RpcError> {
        let now_live = svc.live_admission(&self.next);
        if self.live != now_live
            || svc.rate_plan_key(&self.next, now_live.caps) != self.plan_key
            || svc.engine.cpu_rates() != prepared.rates
        {
            return Err(stale_chain_edit());
        }
        let now_effective = svc.lock_overload().plan(&self.next);
        if !level_only_change(&self.effective, &now_effective) {
            return Err(stale_chain_edit());
        }
        Ok(now_effective)
    }
}

fn stale_chain_edit() -> RpcError {
    RpcError {
        code: RpcError::STALE_REVISION,
        message:
            "the DSP configuration or playback changed during the filter build; retry the edit"
                .into(),
    }
}
