//! Applying a config: what it validates, builds and publishes, or why it
//! needs the device reopened.
use super::*;
use crate::engine::ir::ConvolutionSources;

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

/// What one edit decided before it touched any state: the facts its phases
/// share, and the chain a phase builds for the next one.
struct ApplyPlan {
    /// The rate the chain is built for.
    current_rate: u32,
    old_cfg: EngineConfig,
    /// The new config cannot play without reopening the device.
    force_reopen: bool,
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
        // The edit is accepted: commit it, in this order.
        let waker = self.apply_commit(cfg, &mut plan, mirror, driver)?;
        let applied = AppliedConfig {
            force_reopen: plan.force_reopen,
            master_generation: (!plan.volume_only).then_some(plan.next_gen),
        };
        if plan.volume_only {
            self.apply_volume_only(cfg, &mut plan, mirror, waker.as_ref());
            return Ok(applied);
        }
        // The chain, or the reopen that builds it.
        self.apply_publish(cfg, &mut plan, mirror, driver, waker.as_ref());
        // A stage the budget kept off may fit the edited chains.
        self.apply_varispeed_reinstall(cfg, &plan, mirror);
        // Status reports the guards' warnings of the config applied.
        *mirror
            .conv_warnings
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = plan.conv_warnings;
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
        let negotiated = !matches!(drv_state, EngineState::Idle | EngineState::Error)
            && self.out_format.is_some();
        let current_rate = if negotiated { self.last_rate } else { drv_rate }.max(8_000);
        let reload_calibration = kind == ApplyKind::CalibrationReload;
        if reload_calibration {
            self.ir_cache.refresh_convolution();
        }
        let conv_warnings = validate_engine_config(cfg, &mut self.ir_cache, current_rate)?;

        let old_cfg = self.cfg.clone();
        let snapshot = driver.map(|d| d.snapshot());
        // What the last open found, as it holds in this playback session
        // (the RT thread predicts from the same).
        // (Without a driver, what the builder recorded of the last open.)
        let open_key = match &snapshot {
            Some(d) => d.open_key.map(|k| k.in_session(d.playback_session)),
            None => self.negotiated_key,
        };
        // What the device runs at (the DSP chain's ratio without a driver).
        let running = match &snapshot {
            Some(d) if d.state != EngineState::Idle => d.ratio,
            _ => self.last_dsp_ratio,
        };
        let force_reopen = drv_state == EngineState::Error
            || diff_requires_reopen(
                &old_cfg,
                cfg,
                current_rate,
                open_key.as_ref(),
                running,
                drv_sink,
            );
        let next_side = if cfg.ab.is_none() {
            AbSide::A
        } else {
            self.ab_side
        };
        let prev_gen = self.config_generation;
        let next_gen = prev_gen.saturating_add(1);

        // Direct or DSP off away from x1 plays the engine bypass
        // resampler's chain: an edit rebuilds it only when what it depends
        // on changed (the output section, DSP on or off).
        let resample_only = !force_reopen
            && snapshot
                .as_ref()
                .is_none_or(|d| d.state != EngineState::Idle)
            && plays_resample_only(cfg, drv_sink, running);
        let resample_kept = resample_only
            && self.last_built_resample
            && crate::control::config::bypass_output(old_cfg.chain.output)
                == crate::control::config::bypass_output(cfg.chain.output)
            && old_cfg.dsp_enabled == cfg.dsp_enabled;
        let target_ratio = if force_reopen {
            desired_ratio_for(cfg, current_rate)
        } else if resample_only {
            running
        } else if drv_sink == Some(SinkChoice::Direct) {
            warm_dsp_ratio(cfg, current_rate, open_key.as_ref())
        } else {
            self.last_dsp_ratio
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
            if force_reopen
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
        let mut old_without_volume = old_cfg.clone();
        old_without_volume.volume = cfg.volume;
        old_without_volume.varispeed = cfg.varispeed;
        // The followers are their own threads: the master is untouched.
        old_without_volume.outputs = cfg.outputs.clone();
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
        let volume_only = !master_ir_changed
            && !force_reopen
            && !plan_moved
            && (old_without_volume == *cfg || resample_kept);
        // Only A/B's level changes, to a fixed offset: the running pair takes it
        // through a 50 ms ramp instead of a rebuild, whose cold stages would be
        // heard. The audio thread applies it to every pair it holds; a chain not
        // handed to it yet (still queued or deferred) would miss it, so that case
        // rebuilds.
        let level_offset = (!master_ir_changed && !force_reopen && !volume_only)
            .then(|| ab_level_only_offset(&old_without_volume, cfg))
            .flatten()
            .filter(|_| {
                self.pending_publication.is_none()
                    && self.swap_tx.slots() == self.swap_tx.buffer().capacity()
            });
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
        let mut plan = ApplyPlan {
            current_rate,
            old_cfg,
            force_reopen,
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
        if !plan.volume_only && (plan.force_reopen || plan.resample_key.is_some()) {
            let landing = cfg.dsp_enabled.then(dsp_ratio);
            estimate_ab_gains(cfg, current_rate, landing, &mut self.ir_cache)?;
        }
        plan.built = self.apply_build(cfg, &plan, substitute)?;
        let circuit_edited = plan.old_cfg.chain.harmonics != cfg.chain.harmonics
            || plan.old_cfg.ab.as_ref().map(|ab| &ab.chain_b.harmonics)
                != cfg.ab.as_ref().map(|ab| &ab.chain_b.harmonics);
        if cfg.dsp_enabled && plan.built.is_none() && (!plan.volume_only || circuit_edited) {
            let ratio = dsp_ratio();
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
        plan: &ApplyPlan,
        substitute: Option<UpsamplerConfig>,
    ) -> Result<Option<BuiltEdit>, EngineError> {
        let built = if let Some(key) = &plan.resample_key {
            let chain = match &plan.resample_design {
                Some(bypass_design::Design::Ready) => self.designer.take(key),
                _ => None,
            };
            chain.map(|chain| BuiltEdit {
                chain,
                ab_gains: None,
                effect: chain_has_effect(cfg),
                convolution: None,
            })
        } else if !plan.volume_only && !plan.force_reopen {
            let planned = self
                .rate_plan
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .apply(cfg, plan.current_rate);
            let built_cfg = cap_dither_bits(&planned, self.out_format);
            let ((chain, ab_gains, effect), convolution) =
                self.ir_cache.capture_convolution(|cache| {
                    build_active_chain(
                        &built_cfg,
                        cache,
                        plan.current_rate,
                        plan.target_ratio,
                        plan.next_side,
                    )
                })?;
            self.built_substitute = substitute;
            Some(BuiltEdit {
                chain,
                ab_gains,
                effect,
                convolution: Some(convolution),
            })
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

        // The edit is accepted (every check that refuses it is above): a
        // follower playing the new device stops before the reopen.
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
        self.config_generation = plan.next_gen;
        mirror
            .config_generation
            .store(plan.next_gen, Ordering::Release);
        let paths_changed = plan.master_ir_changed || follower_paths_differ(&self.cfg, cfg);
        self.cfg = cfg.clone();
        self.tee.master_config_changed(&self.cfg);
        let follower_ir_changed = self
            .followers
            .config_changed(&self.cfg, plan.reload_calibration);
        if paths_changed || follower_ir_changed {
            // What the followers needed of the alignment was for the old paths.
            self.align.forget_need();
        }
        self.sync_followers(Some(&plan.old_cfg));
        mirror
            .output_bits
            .store(cfg.chain.output.bits, Ordering::Release);
        mirror.set_bypass_config(cfg);
        self.ab_side = plan.next_side;

        let waker = driver.map(PlatformDriver::waker);
        self.sync_volume(mirror, waker.as_ref());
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
        if self.built_generation == plan.prev_gen && self.pending_publication.is_none() {
            self.built_generation = plan.next_gen;
        }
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
            self.record_in_flight(plan.next_gen, plan.old_cfg.clone());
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
            // Drop any stale pre-reopen pending chain; `on_negotiated` will build
            // and publish the exact chain once ALSA reopens.
            self.built_convolution = None;
            self.pending_publication = None;
            mirror.requested_swap_seq.store(0, Ordering::Release);
            mirror
                .load_calibration_held_generation
                .store(0, Ordering::Release);
            self.has_pending_swap.store(false, Ordering::Release);
            // The pair is built on the reopen; until then status estimates
            // its gains from the config.
            let ab_gains = None;
            self.ab_gains = ab_gains;
            self.last_dsp_ratio = plan.target_ratio;
            mirror
                .dsp_has_effect
                .store(dsp_has_effect(cfg, self.software_db), Ordering::Release);
            mirror.set_ab(cfg.ab.is_some(), plan.next_side, ab_gains);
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
