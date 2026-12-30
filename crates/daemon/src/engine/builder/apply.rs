//! Applying a config: what it validates, builds and publishes, or why it
//! needs the device reopened.
use super::*;
use crate::engine::follower::host::build::FollowerBuilds;
use crate::engine::ir::ConvolutionSources;

mod staged;
pub(in crate::engine) use staged::ChainBuild;

impl BuilderState {
    /// Apply a stems config: the stage builds, swaps, updates or retires
    /// off this lock's caller (`engine::stems`). `retry`: load again a
    /// model that failed, that the runtime guard turned off or that the
    /// crash marker held back.
    pub(crate) fn set_stems_cfg(
        &mut self,
        stems: audivane_protocol::ipc::StemsConfig,
        retry: bool,
        waker: Option<&DriverWaker>,
    ) {
        self.apply_stems(Some(&stems), retry, waker);
        self.cfg.stems = stems;
    }

    /// Refresh the budget on every edit, even if the stage needs no update.
    fn apply_stems(
        &mut self,
        update: Option<&audivane_protocol::ipc::StemsConfig>,
        retry: bool,
        waker: Option<&DriverWaker>,
    ) {
        let budget = self.stems_thread_budget();
        self.stems.set_thread_budget(budget);
        if let Some(stems) = update
            && self.stems.apply(stems, self.cfg.quantum, retry)
            && let Some(w) = waker
        {
            w.wake_rt();
        }
    }

    fn next_ab_side(&self, cfg: &EngineConfig) -> AbSide {
        if self.cfg.ab.is_some() && cfg.ab.is_some() {
            self.ab_side
        } else {
            AbSide::A
        }
    }

    fn master_baseline(&self, cfg: &EngineConfig) -> EngineConfig {
        let mut old = self.cfg.clone();
        old.volume = cfg.volume;
        old.varispeed = cfg.varispeed;
        // The stem stage is ahead of the chains: its edits never rebuild
        // them.
        old.stems = cfg.stems.clone();
        // The followers are their own threads: the master is untouched.
        old.outputs = cfg.outputs.clone();
        // Routing only reaches the graph watcher: no chain depends on it.
        old.routing = cfg.routing.clone();
        old
    }

    pub(in crate::engine) fn can_ramp_ab_offset(&self, cfg: &EngineConfig) -> bool {
        matches!((&self.cfg.ab, &cfg.ab), (Some(old), Some(next)) if old.level != next.level)
            && self.ramp_offset(&self.master_baseline(cfg), cfg).is_some()
    }

    fn ramp_offset(&self, baseline: &EngineConfig, cfg: &EngineConfig) -> Option<f64> {
        ab_level_only_offset(baseline, cfg).filter(|_| self.publication.swaps_handed_off())
    }

    pub(crate) fn apply_levels(
        &mut self,
        cfg: &EngineConfig,
        mirror: &SharedMirror,
        waker: Option<&DriverWaker>,
    ) {
        self.cfg.volume.volume_db = cfg.volume.volume_db;
        self.cfg.volume.balance_db = cfg.volume.balance_db;
        self.cfg.volume.muted = cfg.volume.muted;
        self.advance_unchanged_config(mirror);
        self.publish_volume(mirror, waker);
    }

    /// Take `cfg` whose chain A harmonics differ from the applied ones only
    /// in custom circuit values, which the playing lanes swap live: the
    /// built chains stand as they are (no rebuild). False, with nothing
    /// taken, when anything else differs, when a chain built from the
    /// older values may still land (a pending resample, a deferred swap,
    /// a build behind the config, followers, which keep their own copy of
    /// the chain), or when a playing stage of an edited device was not
    /// posted the new values: the caller rebuilds.
    pub(crate) fn apply_live_custom(&mut self, cfg: &EngineConfig, mirror: &SharedMirror) -> bool {
        use audivane_dsp_core::harmonics::circuit::custom::play::live;
        let mut baseline = self.cfg.clone();
        baseline.chain.harmonics.clone_from(&cfg.chain.harmonics);
        let edits = match (&self.cfg.chain.harmonics, &cfg.chain.harmonics) {
            (Some(old), Some(new)) => audivane_dsp_core::harmonics::custom_live_edits(old, new),
            _ => None,
        };
        let Some(edits) = edits else {
            return false;
        };
        let building = self.pending_resample.is_some()
            || self.publication.build_is_stale()
            || !self.followers.is_empty();
        if building
            || baseline != *cfg
            || edits
                .iter()
                .any(|(device, deck)| live::lagging(device, deck))
        {
            return false;
        }
        self.cfg.chain.harmonics.clone_from(&cfg.chain.harmonics);
        self.advance_unchanged_config(mirror);
        true
    }

    /// Changing unused capacity cannot affect a running or pending chain.
    /// In particular, do not retry failed opens or touch a pending shrink.
    pub(in crate::engine) fn apply_unused_follower_limit(
        &mut self,
        cfg: &EngineConfig,
        mirror: &SharedMirror,
    ) -> bool {
        if self.cfg.outputs.max_followers == cfg.outputs.max_followers
            || self.cfg.outputs.playing().len() != cfg.outputs.playing().len()
        {
            return false;
        }
        let mut baseline = self.cfg.clone();
        baseline.outputs.max_followers = cfg.outputs.max_followers;
        if baseline != *cfg {
            return false;
        }
        self.cfg.outputs.max_followers = cfg.outputs.max_followers;
        self.advance_unchanged_config(mirror);
        self.publication.structural_generation = self.publication.config_generation();
        true
    }

    fn advance_unchanged_config(&mut self, mirror: &SharedMirror) {
        let was = self.publication.config_generation();
        let generation = was.saturating_add(1);
        if let Some(pending) = &mut self.pending_resample
            && pending.generation == was
        {
            pending.generation = generation;
        }
        self.publication.accept_config(generation, mirror);
        self.publication.advance_unchanged_build(was, generation);
    }

    pub(crate) fn install_rate_plan(&mut self, plan: &crate::api::RatePlan) {
        let old = {
            let mut guard = self.rate_plan.lock().unwrap_or_else(|e| e.into_inner());
            if *guard == *plan {
                return;
            }
            std::mem::replace(&mut *guard, plan.clone())
        };
        self.followers.rebuild_for_rate_plan(&self.cfg, &old, plan);
    }
}

#[derive(Debug)]
pub(crate) struct AppliedConfig {
    pub(crate) force_reopen: bool,
    /// Minimum playing generation for an edit that replaces the master chain.
    pub(crate) master_generation: Option<u64>,
}

struct BuiltEdit {
    chain: ActiveChain,
    ab_gains: Option<AbGains>,
    effect: bool,
    convolution: Option<ConvolutionSources>,
}

impl BuiltEdit {
    fn dsp(
        cfg: &EngineConfig,
        cache: &mut IrCache,
        format: Option<SampleFormat>,
        plan: &ApplyPlan,
    ) -> Result<Self, EngineError> {
        if cfg.dsp_enabled
            && let Some(rate) = plan.target_ratio.output_rate(plan.current_rate)
        {
            super::super::validation::validate_saved_circuit_edits(&plan.old_cfg, cfg, rate)
                .map_err(|e| EngineError::new(RpcError::INVALID_PARAMS, e))?;
        }
        let built_cfg = cap_dither_bits(cfg, format);
        let ((chain, ab_gains, effect), convolution) = cache.capture_convolution(|cache| {
            chain_build::build_active_chain_for_period(
                &built_cfg,
                cache,
                plan.current_rate,
                plan.target_ratio,
                plan.next_side,
                plan.period_out,
            )
        })?;
        Ok(Self {
            chain,
            ab_gains,
            effect,
            convolution: Some(convolution),
        })
    }
}

/// What one edit decided before it touched any state: the facts its phases
/// share, and the chain a phase builds for the next one.
struct ApplyPlan {
    /// The rate the chain is built for.
    current_rate: u32,
    period_out: Option<u32>,
    old_cfg: EngineConfig,
    /// The new config cannot play without reopening the device.
    force_reopen: bool,
    /// This edit's chain has to wait for an open already pending or requested here.
    defer_build: bool,
    next_side: AbSide,
    prev_gen: u64,
    next_gen: u64,
    /// The resample-only chain already running stays.
    resample_kept: bool,
    target_ratio: RateRatio,
    /// What the device runs at (the DSP chain's ratio without a driver).
    running: RateRatio,
    /// Only the volume, the levels and what follows them changed: no chain
    /// is built and no generation is published.
    volume_only: bool,
    reload_calibration: bool,
    master_ir_changed: bool,
    /// A/B's level alone changed, to this fixed offset (ramped, no rebuild).
    level_offset: Option<f64>,
    wanted_key: Option<bypass_design::DesignKey>,
    resample_key: Option<bypass_design::DesignKey>,
    resample_design: Option<bypass_design::Design>,
    /// The chain this edit builds now, when it builds one.
    built: Option<BuiltEdit>,
    varispeed_changed: bool,
    negotiated: bool,
    playing_dsp: bool,
    conv_warnings: Vec<audivane_protocol::ipc::ConvWarning>,
    follower_builds: Option<FollowerBuilds>,
    /// A resample request this edit made obsolete ended its hold.
    hold_ended: bool,
}

impl BuilderState {
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn apply_config(
        &mut self,
        cfg: &EngineConfig,
        mirror: &SharedMirror,
        drv_state: EngineState,
        drv_rate: u32,
        drv_sink: Option<SinkChoice>,
        driver: Option<&PlatformDriver>,
    ) -> Result<bool, EngineError> {
        self.apply_config_at_landing(
            cfg,
            mirror,
            drv_state,
            drv_rate,
            drv_sink,
            driver,
            None,
            ApplyKind::Edit,
        )
        .map(|applied| applied.force_reopen)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn apply_config_at_landing(
        &mut self,
        cfg: &EngineConfig,
        mirror: &SharedMirror,
        drv_state: EngineState,
        drv_rate: u32,
        drv_sink: Option<SinkChoice>,
        driver: Option<&PlatformDriver>,
        landing: Option<(u32, u32)>,
        kind: ApplyKind,
    ) -> Result<AppliedConfig, EngineError> {
        // What this edit is, and the chain it builds for it if it builds
        // one (every check that refuses it is here).
        let mut plan =
            self.apply_plan(cfg, drv_state, drv_rate, drv_sink, driver, landing, kind)?;
        self.apply_accepted(cfg, &mut plan, mirror, driver)
    }

    fn apply_accepted(
        &mut self,
        cfg: &EngineConfig,
        plan: &mut ApplyPlan,
        mirror: &SharedMirror,
        driver: Option<&PlatformDriver>,
    ) -> Result<AppliedConfig, EngineError> {
        let waker = self.apply_commit(cfg, plan, mirror, driver)?;
        let applied = AppliedConfig {
            force_reopen: plan.force_reopen,
            master_generation: (!plan.volume_only).then_some(plan.next_gen),
        };
        if plan.volume_only {
            self.apply_volume_only(cfg, plan, mirror, waker.as_ref());
            return Ok(applied);
        }
        // The chain, or the reopen that builds it.
        self.apply_publish(cfg, plan, mirror, driver, waker.as_ref());
        // A stage the budget kept off may fit the edited chains.
        self.apply_varispeed_reinstall(cfg, plan, mirror);
        // Status reports the guards' warnings of the config applied.
        *mirror
            .conv_warnings
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = std::mem::take(&mut plan.conv_warnings);
        // A circuit too slow here that this did not refuse plays, warned of.
        mirror.circuit_floor.note(
            cfg,
            plan.target_ratio.output_rate(plan.current_rate),
            plan.current_rate,
        );
        Ok(applied)
    }

    /// Validate the edit, derive what it means for the running engine, check
    /// it against the budgets, and pre-build the chain it needs.
    #[allow(clippy::too_many_arguments)]
    fn apply_plan(
        &mut self,
        cfg: &EngineConfig,
        drv_state: EngineState,
        drv_rate: u32,
        drv_sink: Option<SinkChoice>,
        driver: Option<&PlatformDriver>,
        landing: Option<(u32, u32)>,
        kind: ApplyKind,
    ) -> Result<ApplyPlan, EngineError> {
        // Build for the input rate the device was opened (negotiated) for,
        // not the graph rate observed now: during a rate change they differ
        // until the reopen, which rebuilds for the new rate anyway.
        let negotiated = !self.awaiting_output
            && !matches!(drv_state, EngineState::Idle | EngineState::Error)
            && self.out_format.is_some();
        let current_rate = if negotiated {
            self.landing.graph_rate
        } else {
            drv_rate
        }
        .max(8_000);
        let reload_calibration = kind == ApplyKind::CalibrationReload;
        #[cfg(not(target_family = "wasm"))]
        if kind == ApplyKind::SpeakerReload {
            self.ir_cache.speakers = Default::default();
        }
        if reload_calibration {
            self.ir_cache.refresh_convolution();
        }
        let conv_warnings = validate_engine_config(cfg, &mut self.ir_cache, current_rate)?;

        let old_cfg = self.cfg.clone();
        let snapshot = driver.map(|d| d.snapshot());
        // The builder accepts the key before the driver publishes that open.
        // Use those same facts, holding refusals only in their playback session.
        let open_key = self.landing.key.map(|key| {
            snapshot
                .as_ref()
                .map_or(key, |d| key.in_session(d.playback_session))
        });
        // What the device runs at (the DSP chain's ratio without a driver).
        let running = match &snapshot {
            Some(d) if d.state != EngineState::Idle => d.ratio,
            _ => self.publication.built_ratio(),
        };
        let force_reopen = drv_state == EngineState::Error
            || diff_requires_reopen(
                &old_cfg,
                cfg,
                current_rate,
                open_key.as_ref(),
                running,
                drv_sink,
                cfg!(target_os = "linux")
                    && cfg.outputs.keep_dac_awake
                    && drv_state == EngineState::Ready
                    && cfg.rate.allowed_rates.contains(&current_rate),
            );
        // Direct can stay at a native x1 rate where no 48 kHz stage
        // may be kept warm. Build it on the next DSP negotiation instead.
        let defer_build = force_reopen
            || self.awaiting_output
            || (drv_sink == Some(SinkChoice::Direct)
                && running.is_unity()
                && current_rate != 48_000
                && cfg.dsp_enabled
                && (speaker::any_active(cfg) || codec::any_active(cfg)));
        let next_side = self.next_ab_side(cfg);
        let prev_gen = self.publication.config_generation();
        let next_gen = prev_gen.saturating_add(1);

        // Direct or DSP off away from x1 plays the engine bypass
        // resampler's chain: an edit rebuilds it only when what it depends
        // on changed (the output section, DSP on or off).
        let resample_only = !defer_build
            && snapshot
                .as_ref()
                .is_none_or(|d| d.state != EngineState::Idle)
            && plays_resample_only(cfg, drv_sink, running);
        let resample_kept = resample_only
            && self.publication.built_resample()
            && crate::control::config::bypass_output(old_cfg.chain.output)
                == crate::control::config::bypass_output(cfg.chain.output)
            && old_cfg.dsp_enabled == cfg.dsp_enabled;
        let target_ratio = if defer_build {
            desired_ratio_for(cfg, current_rate)
        } else if resample_only {
            running
        } else if drv_sink == Some(SinkChoice::Direct) {
            warm_dsp_ratio(cfg, current_rate, open_key.as_ref())
        } else {
            self.publication.built_ratio()
        };

        if let Some((source, output)) = landing {
            if current_rate != source
                || !snapshot.as_ref().is_some_and(|d| {
                    d.state == EngineState::Playing
                        && d.active_sink == Some(SinkChoice::Dsp)
                        && d.graph_rate == source
                        && d.output_rate == output
                })
            {
                return Err(EngineError::new(
                    RpcError::BAD_STATE,
                    "playback left the observed DAC landing",
                ));
            }
            if defer_build
                || resample_only
                || target_ratio.output_rate(current_rate) != Some(output)
            {
                return Err(EngineError::new(
                    RpcError::INVALID_PARAMS,
                    "the fallback would change the playing DAC landing",
                ));
            }
        }

        let varispeed_changed = old_cfg.varispeed != cfg.varispeed;
        let mut old_without_volume = self.master_baseline(cfg);
        if reload_calibration {
            // Bundle bookkeeping can change without changing the DSP inputs.
            old_without_volume.calibration = cfg.calibration.clone();
        }
        // The per-rate plan's upsampler at this rate: a chain built with
        // another one is rebuilt.
        let substitute = self
            .rate_plan
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .substitute(cfg, current_rate)
            .cloned();
        let plan_moved = !resample_only && substitute != self.built_substitute;
        let master_has_ir = cfg.chain.convolution.iter().any(|item| item.enabled)
            || cfg
                .ab
                .as_ref()
                .is_some_and(|ab| ab.chain_b.convolution.iter().any(|item| item.enabled));
        let master_ir_changed = reload_calibration
            && cfg.dsp_enabled
            && master_has_ir
            && !resample_only
            && self
                .built_convolution
                .as_ref()
                .is_none_or(|built| !built.matches(&mut self.ir_cache));
        let volume_only = kind != ApplyKind::SpeakerReload
            && !master_ir_changed
            && !force_reopen
            && !plan_moved
            && (old_without_volume == *cfg || resample_kept);
        // Only A/B's level changes, to a fixed offset: the running pair takes it
        // through a 50 ms ramp instead of a rebuild, whose cold stages would be
        // heard. The audio thread applies it to every pair it holds; a chain not
        // handed to it yet (still queued or deferred) would miss it, so that case
        // rebuilds.
        let level_offset = (kind != ApplyKind::SpeakerReload
            && !master_ir_changed
            && !defer_build
            && !volume_only)
            .then(|| self.ramp_offset(&old_without_volume, cfg))
            .flatten();
        let volume_only = volume_only || level_offset.is_some();

        // The resample-only chain an edit needs is built now when its
        // design is ready; otherwise the design runs off this lock and the
        // previous chain keeps playing until it is done
        // ([`Self::commit_designed`]).
        let wanted_key = resample_only.then(|| bypass_design::DesignKey {
            output: crate::control::config::bypass_output(
                cap_dither_bits(cfg, self.out_format).chain.output,
            ),
            quantum: cfg.quantum,
            input: current_rate,
            ratio: target_ratio,
        });
        let resample_key = if volume_only {
            None
        } else {
            wanted_key.clone()
        };
        let resample_design = resample_key.as_ref().map(|k| self.designer.status_now(k));
        // The builder records the PCM geometry as it accepts the open. It
        // can precede the same update in the driver snapshot. Ready and
        // Direct can both keep a PCM that the new DSP chain will use.
        let mut plan = ApplyPlan {
            current_rate,
            period_out: if negotiated && !defer_build {
                self.landing.period_for(current_rate, target_ratio)
            } else {
                None
            },
            old_cfg,
            force_reopen,
            defer_build,
            next_side,
            prev_gen,
            next_gen,
            resample_kept,
            target_ratio,
            running,
            volume_only,
            reload_calibration,
            master_ir_changed,
            level_offset,
            wanted_key,
            resample_key,
            resample_design,
            built: None,
            varispeed_changed,
            negotiated,
            playing_dsp: drv_state == EngineState::Playing && drv_sink == Some(SinkChoice::Dsp),
            conv_warnings,
            follower_builds: None,
            hold_ended: false,
        };
        self.apply_check_budget(cfg, &plan)?;
        // Only an edit that brings in a floor-bound circuit too slow here
        // (or moves one to another tier or output rate) is refused; an
        // internal rebuild, or an edit that leaves it as it plays, keeps
        // or raises the warning instead.
        if kind != ApplyKind::Internal
            && !plan.volume_only
            && let Some(rate) = plan.target_ratio.output_rate(plan.current_rate)
        {
            super::super::floor::admit_edit(
                &plan.old_cfg,
                plan.running.output_rate(plan.current_rate),
                cfg,
                rate,
            )
            .map_err(|e| EngineError::new(RpcError::INVALID_PARAMS, e))?;
        }
        if plan.old_cfg.dsp_enabled != cfg.dsp_enabled || follower_paths_differ(&plan.old_cfg, cfg)
        {
            self.followers
                .validate_fixed_circuits(cfg)
                .map_err(|e| EngineError::new(RpcError::INVALID_PARAMS, e))?;
        }
        // A reopen or a Direct edit can defer the DSP build. Use the same
        // predicted landing for both preflights, including rate fallback.
        let key = open_key.as_ref().filter(|_| {
            plan.old_cfg.device == cfg.device
                && plan.old_cfg.output_channels == cfg.output_channels
                && plan.old_cfg.formats == cfg.formats
        });
        let dsp_ratio = || warm_dsp_ratio(cfg, current_rate, key);
        let preflight_dsp = !plan.volume_only && (plan.defer_build || plan.resample_key.is_some());
        if preflight_dsp {
            let landing = cfg.dsp_enabled.then(dsp_ratio);
            estimate_ab_gains(cfg, current_rate, landing, &mut self.ir_cache)?;
        }
        let circuit_edited = plan.old_cfg.chain.harmonics != cfg.chain.harmonics
            || plan.old_cfg.ab.as_ref().map(|ab| &ab.chain_b.harmonics)
                != cfg.ab.as_ref().map(|ab| &ab.chain_b.harmonics);
        // A ready bypass spare builds no DSP stages. Check the predicted
        // DSP landing before taking it, just as for a pending design.
        if cfg.dsp_enabled && (preflight_dsp || (plan.volume_only && circuit_edited)) {
            let ratio = dsp_ratio();
            if let Some(rate) = ratio.output_rate(current_rate) {
                super::super::validation::validate_saved_circuit_edits(&plan.old_cfg, cfg, rate)
                    .map_err(|e| EngineError::new(RpcError::INVALID_PARAMS, e))?;
            }
            let validate = |chain, side| {
                super::super::validation::validate_fixed_circuit_at(chain, current_rate, ratio)
                    .map_err(|e| {
                        EngineError::new(RpcError::INVALID_PARAMS, format!("chain {side}: {e}"))
                    })
            };
            validate(&cfg.chain, "A")?;
            if let Some(ab) = &cfg.ab {
                validate(&ab.chain_b, "B")?;
            }
        }
        plan.built = self.apply_build(cfg, &mut plan, substitute)?;
        Ok(plan)
    }

    /// Varispeed's static budget for the chains this edit builds (as the
    /// negotiated format builds them), with every outgoing or in-flight chain
    /// that may still run on RT: refused before anything is committed,
    /// while a stage stays built or is enabled by this edit. An edit that
    /// disables varispeed does not charge the incoming chain for it; if the
    /// incoming chain only fits without varispeed, its publish is held until
    /// RT finishes retiring the stage.
    fn apply_check_budget(
        &mut self,
        cfg: &EngineConfig,
        plan: &ApplyPlan,
    ) -> Result<(), EngineError> {
        let disabling_varispeed = plan.varispeed_changed && !cfg.varispeed.enabled;
        let check_vs_for_chain = !disabling_varispeed
            && self.varispeed.enabled()
            && self.varispeed.built_rate().is_some()
            && !plan.volume_only;
        let check_vs_for_enable = plan.varispeed_changed && cfg.varispeed.enabled;
        if check_vs_for_chain || check_vs_for_enable {
            let extra = (!plan.volume_only).then_some(&plan.old_cfg);
            self.check_stage_budget_in_flight(
                cfg,
                extra,
                plan.current_rate,
                plan.target_ratio,
                cfg.varispeed.keep_pitch,
            )
            .map_err(|e| EngineError::new(RpcError::INVALID_PARAMS, e))?;
        }
        Ok(())
    }

    /// Pre-build the chain the edit needs off-RT, before config or mixer
    /// state is committed, so a failing config leaves everything untouched.
    fn apply_build(
        &mut self,
        cfg: &EngineConfig,
        plan: &mut ApplyPlan,
        substitute: Option<UpsamplerConfig>,
    ) -> Result<Option<BuiltEdit>, EngineError> {
        let built = if let Some(key) = &plan.resample_key {
            let chain = match &plan.resample_design {
                Some(bypass_design::Design::Ready) => self.designer.take(key),
                _ => None,
            };
            // A ready spare is priced at the open's period like the one a
            // negotiation takes. One that cannot play there is handled as a
            // failed design: no hold, and the driver holds the pair back.
            let chain = match chain {
                Some(c) => match super::design::priced_bypass(cfg, key, c, plan.period_out) {
                    Ok(c) => Some(c),
                    Err(e) => {
                        plan.resample_design = Some(bypass_design::Design::Failed(e));
                        None
                    }
                },
                None => None,
            };
            chain.map(|chain| BuiltEdit {
                chain,
                ab_gains: None,
                effect: chain_has_effect(cfg),
                convolution: None,
            })
        } else if !plan.volume_only && !plan.defer_build {
            let planned = self
                .rate_plan
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .apply(cfg, plan.current_rate);
            let built = BuiltEdit::dsp(&planned, &mut self.ir_cache, self.out_format, plan)?;
            self.built_substitute = substitute;
            Some(built)
        } else {
            None
        };
        Ok(built)
    }

    /// Commit an accepted edit: the commands that go to RT first, the
    /// hand-over on a device change, the pending resample, the design
    /// epoch, the generation and the mirror. Returns the waker the next
    /// phases use.
    fn apply_commit(
        &mut self,
        cfg: &EngineConfig,
        plan: &mut ApplyPlan,
        mirror: &SharedMirror,
        driver: Option<&PlatformDriver>,
    ) -> Result<Option<DriverWaker>, EngineError> {
        self.apply_rt_commands(cfg, plan, driver)?;

        if plan.master_ir_changed || follower_paths_differ(&self.cfg, cfg) {
            self.invalidate_follower_need();
        }
        // All refusal points have passed. A follower on the new master
        // must stop before the reopen. Publish its removal together with
        // the rest of the group in the nested sync below.
        self.tee.begin_batch();
        if plan.old_cfg.device != cfg.device {
            self.release_follower_on(&cfg.device);
        }
        // A request still waiting carries over an edit that leaves what it
        // builds alone (a volume change); an edit that makes it obsolete ends
        // it, and with it the outgoing chain's hold unless something takes
        // over (below).
        if let Some(p) = self.pending_resample.as_mut() {
            if plan.wanted_key.as_ref() == Some(&p.key) {
                p.generation = plan.next_gen;
            } else {
                self.pending_resample = None;
                plan.hold_ended = true;
            }
        }
        // An edit of what the designs depend on: the driver's requests made
        // before it are void (it releases what it held for them, so the
        // next open asks for the new design), and queued builds for it are
        // dropped. An output edit the negotiated format caps to the same
        // section changes nothing.
        let output = crate::control::config::bypass_output(
            cap_dither_bits(cfg, self.out_format).chain.output,
        );
        let elsewhere = plan.old_cfg.device != cfg.device
            || plan.old_cfg.rate.bypass_resampler != cfg.rate.bypass_resampler;
        if elsewhere
            || crate::control::config::bypass_output(
                cap_dither_bits(&plan.old_cfg, self.out_format).chain.output,
            ) != output
            || plan.old_cfg.quantum != cfg.quantum
        {
            self.design_epoch += 1;
            self.design_requests.clear();
            let quantum = cfg.quantum;
            let fits = |k: &bypass_design::DesignKey| k.output == output && k.quantum == quantum;
            // A device or bypass mode change leaves nothing queued but what
            // this edit waits for: the next open asks again, and the new
            // device's builds ahead of time are queued anew.
            self.designer.invalidate(
                |k| (fits(k) && !elsewhere) || plan.resample_key.as_ref() == Some(k),
                fits,
            );
            if let Some(n) = &self.bypass_notify {
                n(audivane_io_core::lifecycle::BypassNote::Epoch(
                    self.design_epoch,
                ));
            }
        }
        if plan.force_reopen {
            self.output_request = plan.next_gen;
            self.awaiting_output = true;
            self.landing.key = None;
        }
        self.publication.accept_config(plan.next_gen, mirror);
        self.publication.structural_generation = plan.next_gen;
        self.cfg = cfg.clone();
        self.tee.master_config_changed(&self.cfg);
        let follower_ir_changed = self.followers.config_changed(
            &self.cfg,
            plan.reload_calibration,
            plan.follower_builds.as_mut(),
        );
        if follower_ir_changed {
            self.invalidate_follower_need();
        }
        self.sync_followers(Some(&plan.old_cfg));
        self.tee.end_batch();
        mirror
            .output_bits
            .store(cfg.chain.output.bits, Ordering::Release);
        mirror.output_bits_b.store(
            cfg.ab.as_ref().map_or(0, |ab| ab.chain_b.output.bits),
            Ordering::Release,
        );
        mirror.set_bypass_config(cfg);
        // Both full and staged edits have passed all refusal points. Publish
        // the side before any swap can reach prepare_incoming, even when
        // the output stays open and negotiation will not run again.
        if plan.old_cfg.ab.is_some() && cfg.ab.is_none() {
            self.ab_selects.retire_pair();
        }
        self.ab_side = plan.next_side;
        self.incoming_ab_side
            .store(side_to_u8(plan.next_side), Ordering::Release);

        let waker = driver.map(PlatformDriver::waker);
        self.publish_volume(mirror, waker.as_ref());
        let stems_changed = plan.old_cfg.stems != cfg.stems || plan.old_cfg.quantum != cfg.quantum;
        self.apply_stems(stems_changed.then_some(&cfg.stems), false, waker.as_ref());
        if plan.varispeed_changed {
            // Budget was already checked before committing when enabling.
            if let Err(e) = self.apply_varispeed_host(
                cfg.varispeed.enabled,
                cfg.varispeed.keep_pitch,
                plan.current_rate,
            ) {
                log::warn!("varispeed: {e}");
            }
            mirror.set_varispeed_error(self.varispeed.last_error.clone());
            mirror.set_varispeed_request(cfg.varispeed.enabled, cfg.varispeed.speed);
            mirror.set_varispeed_keep_pitch(self.varispeed.keep_pitch());
            self.varispeed_speed = cfg.varispeed.speed;
            self.varispeed_requests += 1;
            if let Some(d) = driver {
                d.set_varispeed_speed(cfg.varispeed.speed, cfg.varispeed.ramp_ms);
            }
        }

        Ok(waker)
    }

    /// The commands the edit sends to the RT thread, before anything else
    /// is committed.
    fn apply_rt_commands(
        &mut self,
        cfg: &EngineConfig,
        plan: &ApplyPlan,
        driver: Option<&PlatformDriver>,
    ) -> Result<(), EngineError> {
        // Always update `dsp_enabled` first so RT processor reflects toggle promptly.
        if plan.old_cfg.dsp_enabled != cfg.dsp_enabled {
            // At the same ratio (away from x1) the chain for the new mode is
            // on its way (the DSP chain, or the resample-only one unless its
            // design failed): the outgoing chain keeps playing until it
            // takes over.
            let incoming = if cfg.dsp_enabled {
                plan.built.is_some()
            } else {
                plan.resample_design
                    .as_ref()
                    .is_some_and(|d| !matches!(d, bypass_design::Design::Failed(_)))
            };
            let cmd = if incoming && !plan.running.is_unity() {
                RtDspCmd::SetDspEnabledHolding(cfg.dsp_enabled)
            } else {
                RtDspCmd::SetDspEnabled(cfg.dsp_enabled)
            };
            self.push_cmd(cmd, driver)?;
        }

        if let Some(offset_db) = plan.level_offset {
            self.push_cmd(RtDspCmd::AbLevel { offset_db }, driver)?;
        }
        Ok(())
    }

    /// Finish a volume-only edit: the levels, the status, and the hold that
    /// may end with it.
    fn apply_volume_only(
        &mut self,
        cfg: &EngineConfig,
        plan: &mut ApplyPlan,
        mirror: &SharedMirror,
        waker: Option<&DriverWaker>,
    ) {
        if let (Some(offset_db), Some(ab)) = (plan.level_offset, &cfg.ab) {
            self.ab_gains = self.ab_gains.map(|g| g.with_offset(offset_db, ab.headroom));
            mirror.set_ab(
                true,
                plan.next_side,
                self.shown_ab_gains_for(cfg, self.ab_gains),
            );
            // A non-zero fixed offset cuts even a passthrough pair.
            let had = mirror.dsp_has_effect.load(Ordering::Acquire);
            mirror.dsp_has_effect.store(
                had || dsp_has_effect(cfg, self.software_db),
                Ordering::Release,
            );
        }
        if plan.resample_kept {
            // The resample-only chain stays; what status says of the DSP
            // chain follows the config.
            mirror
                .dsp_has_effect
                .store(dsp_has_effect(cfg, self.software_db), Ordering::Release);
            mirror.set_ab(
                cfg.ab.is_some(),
                plan.next_side,
                self.shown_ab_gains_for(cfg, self.ab_gains),
            );
        }
        self.publication
            .advance_unchanged_build(plan.prev_gen, plan.next_gen);
        if plan.hold_ended && plan.old_cfg.dsp_enabled == cfg.dsp_enabled {
            self.end_bypass_hold(waker);
        }
        *mirror
            .conv_warnings
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = std::mem::take(&mut plan.conv_warnings);
    }

    /// Publish the chain this edit built, or park what the reopen will
    /// build, ending a hold nothing takes over from.
    fn apply_publish(
        &mut self,
        cfg: &EngineConfig,
        plan: &mut ApplyPlan,
        mirror: &SharedMirror,
        driver: Option<&PlatformDriver>,
        waker: Option<&DriverWaker>,
    ) {
        if let Some(BuiltEdit {
            mut chain,
            ab_gains,
            effect: chain_effect,
            convolution,
        }) = plan.built.take()
        {
            self.built_convolution = convolution;
            self.publication.note_dsp_period(plan.period_out);
            let can_hold =
                plan.playing_dsp && plan.old_cfg.dsp_enabled && plan.running == plan.target_ratio;
            let wait_load = self.prepare_load_edit(
                &mut chain,
                cfg,
                plan.current_rate,
                plan.target_ratio,
                can_hold,
            );
            let wait_vs_retire = !cfg.varispeed.enabled
                && !self.varispeed_retired()
                && self
                    .check_varispeed_budget_in_flight(
                        cfg,
                        Some(&plan.old_cfg),
                        plan.current_rate,
                        plan.target_ratio,
                    )
                    .is_err();
            self.publication
                .record_in_flight(plan.next_gen, plan.old_cfg.clone());
            self.master_panic_retry.reset();
            mirror.clear_chain_error();
            let has_effect = chain_effect || dsp_has_effect(cfg, self.software_db);
            let _ = self.publish_built_gated(
                cfg,
                chain,
                plan.target_ratio,
                ab_gains,
                has_effect,
                true,
                plan.next_gen,
                wait_vs_retire,
                wait_load,
                mirror,
                waker,
            );
            // The fresh chain supersedes whatever made the previous
            // negotiation fall back; drop the driver's stale warning without
            // touching a warning recorded by a newer generation.
            if let Some(d) = driver {
                d.clear_chain_warning_through(plan.next_gen);
            }
        } else {
            self.await_rebuild(cfg, plan.target_ratio, plan.next_side, mirror);
            if let (Some(key), Some(design)) =
                (plan.resample_key.take(), plan.resample_design.take())
            {
                match design {
                    bypass_design::Design::Failed(e) => {
                        self.bypass_failed(&key, &e, mirror);
                        plan.hold_ended = true;
                    }
                    _ => {
                        self.pending_resample = Some(PendingResample {
                            key,
                            generation: plan.next_gen,
                            negotiation: self.negotiation_seq,
                        });
                    }
                }
            }
            // Nothing takes over from the outgoing chain: silence until the
            // reopen, as a toggle with no chain on its way (a toggle in this
            // edit already set the hold right).
            if plan.hold_ended
                && self.pending_resample.is_none()
                && plan.old_cfg.dsp_enabled == cfg.dsp_enabled
            {
                self.end_bypass_hold(waker);
            }
        }
    }

    /// A stage the budget kept off at this rate may fit the edited chains
    /// (the outgoing one counted while the swap runs both): install it again.
    /// A reopen builds it at the negotiation.
    fn apply_varispeed_reinstall(
        &mut self,
        cfg: &EngineConfig,
        plan: &ApplyPlan,
        mirror: &SharedMirror,
    ) {
        if plan.negotiated
            && !plan.force_reopen
            && self.varispeed.enabled()
            && self.varispeed.built_rate().is_none()
        {
            let current_rate = plan.current_rate;
            let budget = crate::control::config::check_stage_budget_for(
                cfg,
                Some(&plan.old_cfg),
                self.out_format,
                current_rate,
                plan.target_ratio,
                self.varispeed.keep_pitch(),
            );
            if let Err(e) = self.varispeed.on_rate(current_rate, budget) {
                log::debug!("varispeed: still off at {current_rate} Hz: {e}");
            }
            mirror.set_varispeed_error(self.varispeed.last_error.clone());
        }
    }
}
