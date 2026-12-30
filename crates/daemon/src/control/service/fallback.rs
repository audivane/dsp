//! DSP overload fallback and the per-rate upsampler plan.

use super::helpers::*;
use super::*;

impl Service {
    pub(super) fn lock_overload(&self) -> MutexGuard<'_, crate::control::overload::Supervisor> {
        self.overload.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(super) fn lock_rate_plan(&self) -> MutexGuard<'_, RatePlanState> {
        self.rate_plan.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The source rate admission prices a change at: the one playing on
    /// the DSP chain, else the last one that played (`None`: the worst
    /// case).
    pub(super) fn playing_rate(&self) -> Option<u32> {
        let snap = self.engine.snapshot();
        if snap.state == EngineState::Playing
            && snap.active_sink != Some(SinkChoice::Direct)
            && snap.graph_rate != 0
        {
            return Some(snap.graph_rate);
        }
        Some(self.last_source_rate.load(Ordering::Relaxed)).filter(|&r| r != 0)
    }

    /// Make the per-rate plan for the request `requested` and give it to
    /// the engine when it changed (from the request, the device probe, the
    /// last upsampler that ran or the rates that overloaded). Returns
    /// whether it did. The engine builds with it from its next chain on.
    pub(super) fn sync_rate_plan(&self, requested: &EngineConfig) -> bool {
        // Before the CPU is measured, the design's own fallbacks only, made
        // again once it is (the key is kept only then).
        let rates = self.engine.cpu_rates();
        let key = self.rate_plan_key(requested, self.caps_for(requested));
        if rates.is_some() && self.lock_rate_plan().key.as_ref() == Some(&key) {
            return false;
        }
        let candidate = RatePlanState::build(requested, rates, key);
        if self.lock_rate_plan().plan != candidate.plan {
            self.engine.set_rate_plan(candidate.plan.clone());
        }
        self.commit_rate_plan(candidate)
    }

    pub(super) fn rate_plan_key(
        &self,
        requested: &EngineConfig,
        caps: Option<audivane_protocol::ipc::DeviceCapabilities>,
    ) -> RatePlanKey {
        let sup = self.lock_overload();
        RatePlanKey::of(
            requested,
            caps,
            sup.last_good_upsampler().cloned(),
            sup.tripped_rates(requested).to_vec(),
        )
    }

    /// Expose the rows only once the engine has accepted their plan.
    pub(super) fn commit_rate_plan(&self, candidate: RatePlanState) -> bool {
        let mut st = self.lock_rate_plan();
        let changed = st.plan != candidate.plan;
        let rows_changed = st.rows != candidate.rows;
        if rows_changed {
            for row in &candidate.rows {
                if let Some(f) = &row.fallback {
                    log::info!(
                        "per-rate plan: {} falls back ({:?}, {:?}{}): the request takes {:.0}% of \
                         a core there, the fallback {:.0}%",
                        crate::control::cpu_budget::khz(row.source_rate),
                        f.action,
                        f.cause,
                        f.reason
                            .as_ref()
                            .map_or(String::new(), |r| format!(": {r}")),
                        row.load * 100.0,
                        f.load * 100.0
                    );
                }
            }
        }
        *st = candidate;
        drop(st);
        if rows_changed {
            // Status carries the rows.
            self.overload_gen.fetch_add(1, Ordering::Relaxed);
        }
        changed
    }

    /// The tick's part of the per-rate plan: made again when what it
    /// depends on moved; when that changes the upsampler of the rate
    /// playing, the request is applied again so the engine rebuilds it
    /// (through the chain swap).
    pub(super) fn rate_plan_step(&self) {
        let requested = self.config();
        let before = self.lock_rate_plan().plan.clone();
        if !self.sync_rate_plan(&requested) {
            return;
        }
        let snap = self.engine.snapshot();
        let effective = self.lock_overload().plan(&requested);
        let after = self.lock_rate_plan().plan.clone();
        let rate = snap.graph_rate;
        if snap.state != EngineState::Idle
            && before.substitute(&effective, rate) != after.substitute(&effective, rate)
        {
            log::info!(
                "per-rate plan: the upsampler at {} changed; rebuilding the chain",
                crate::control::cpu_budget::khz(rate)
            );
            if let Err(e) = self.engine_apply(&requested, ApplyKind::Internal) {
                log::warn!(
                    "per-rate plan: the engine refused the rebuild: {}",
                    e.message
                );
            }
        }
    }

    /// Apply the requested `cfg` to the engine, as the overload fallback
    /// maps it (the request itself unless a fallback is in effect). The
    /// fallback state changes only once the engine accepted the config, so
    /// a refused edit leaves a fallback and its notice in place. Called
    /// under the mutation lock; `kind` says whether a user edit asks.
    pub(super) fn engine_apply(&self, cfg: &EngineConfig, kind: ApplyKind) -> Result<(), RpcError> {
        let effective = self.lock_overload().plan(cfg);
        let kept = self.lock_rate_plan().clone();
        self.sync_rate_plan(cfg);
        let applied = match kind {
            ApplyKind::Edit => self.engine.apply(&effective),
            ApplyKind::SpeakerReload => self.engine.apply_speaker_reload(&effective),
            ApplyKind::CalibrationReload => self.engine.apply_calibration_reload(&effective),
            ApplyKind::Internal => self.engine.apply_internal(&effective),
        };
        if let Err(e) = applied {
            // The engine keeps the config it runs: and the plan made for it.
            self.engine.set_rate_plan(kept.plan.clone());
            *self.lock_rate_plan() = kept;
            return Err(engine_error(e));
        }
        // The measurement tick is serialized with this edit. A refusal must
        // leave the outgoing pair and its measurement intact.
        self.cancel_replaced_ab_measure(cfg);
        self.commit_overload_request(cfg);
        Ok(())
    }

    pub(super) fn cancel_replaced_ab_measure(&self, cfg: &EngineConfig) {
        {
            let run = self.lock_ab_measure();
            if run
                .as_ref()
                .is_some_and(|r| Some(&r.pair) != measured_pair(cfg).as_ref())
            {
                drop(run);
                self.ab_measure_end(Some("cancelled: the compared chains changed".into()));
            }
        }
    }

    pub(super) fn commit_overload_request(&self, cfg: &EngineConfig) {
        let generation = self.engine.applied_generation();
        if self.lock_overload().commit_request(cfg, generation) {
            log::info!("overload fallback ended: the engine runs the requested setting again");
            self.overload_gen.fetch_add(1, Ordering::Relaxed);
        }
        self.sync_varispeed_hold();
    }

    /// Give the engine the fallback's hold on varispeed (idempotent); the
    /// supervisor judges nothing before the audio thread applies it.
    pub(super) fn sync_varispeed_hold(&self) {
        let hold = self.lock_overload().varispeed_hold();
        let seq = self.engine.set_varispeed_hold(hold);
        self.lock_overload().note_hold_seq(seq);
    }

    /// The overload fallback in effect, if any.
    pub fn overload_report(&self) -> Option<audivane_protocol::ipc::OverloadReport> {
        let dsp_enabled = self.lock_config().dsp_enabled;
        self.overload_report_at(&self.engine.snapshot(), dsp_enabled)
    }

    pub(super) fn overload_report_at(
        &self,
        snap: &crate::api::EngineSnapshot,
        dsp_enabled: bool,
    ) -> Option<audivane_protocol::ipc::OverloadReport> {
        self.lock_overload().report_at(
            dsp_enabled
                && snap.state == EngineState::Playing
                && snap.active_sink == Some(SinkChoice::Dsp),
            snap.graph_rate,
            snap.output_rate,
            snap.chain_generation,
        )
    }

    /// Bumped on every overload fallback change (a step, its landing, its
    /// end): the event pump's cue.
    pub fn overload_generation(&self) -> u64 {
        self.overload_gen.load(Ordering::Relaxed)
    }

    /// One overload check ([`crate::control::overload::TICK`]): sample the engine and
    /// apply a fallback step when the chain runs over real time. Serialized
    /// with config edits (the mutation lock), so a decision sees the request
    /// the engine runs; a step is committed only once the engine accepted its
    /// config, and a refused one moves on to the next the device can play.
    pub fn overload_tick(&self) {
        let _mutation = self.lock_mutation();
        self.overload_step();
        self.rate_plan_step();
        self.sync_varispeed_hold();
        self.ab_measure_step();
    }

    /// [`Self::overload_tick`]'s sample and step, under the mutation lock.
    pub(super) fn overload_step(&self) {
        let snap = self.engine.snapshot();
        let requested = self.config();
        // The probed device the request plays on, as a fingerprint.
        let device = snap
            .device_caps
            .as_ref()
            .filter(|c| c.device == requested.device)
            .map_or(0, |c| {
                use std::hash::{Hash, Hasher};
                let mut h = std::collections::hash_map::DefaultHasher::new();
                format!("{c:?}").hash(&mut h);
                h.finish().max(1)
            });
        let cap_landing = crate::control::overload::class_ab::CapLanding::main(
            snap.chain_swap_seq,
            snap.graph_rate,
            snap.output_rate,
        );
        // Read the target on both sides of the timing. A replacement can
        // invalidate a sample, never charge an old period to the new deck.
        let target = self.engine.custom_hold_token();
        let stage_load = self.engine.take_stage_load(snap.chain_swap_seq);
        let sample = crate::control::overload::Sample {
            running: snap.state == EngineState::Playing
                && snap.active_sink != Some(SinkChoice::Direct),
            error: snap.state == EngineState::Error,
            switching: snap.state == EngineState::Switching,
            wanted: snap.gaps.dsp_wanted != 0,
            load: snap.dsp_load,
            stage_load,
            custom_hold_token: if target != 0 && target == self.engine.custom_hold_token() {
                target
            } else {
                0
            },
            class_ab_cap: self.engine.class_ab_cap_feedback(cap_landing),
            xrun_events: snap.gaps.xrun_events,
            periods: snap.gaps.processed_periods,
            rt_overloads: snap.gaps.rt_overloads,
            rt_signals: snap.gaps.rt_signals,
            rt_failed_demotions: snap.gaps.rt_failed_demotions,
            output_rate: snap.output_rate,
            ratio: snap.ratio,
            rt_overload_generation: snap.gaps.rt_overload_generation,
            rt_overload_hold_seq: snap.gaps.rt_overload_hold_seq,
            chain_generation: snap.chain_generation,
            chain_swap_seq: snap.chain_swap_seq,
            device,
            probes: snap.gaps.probes,
            varispeed: self.engine.varispeed_request(),
            substituted: false,
            source_rate: snap.graph_rate,
            #[cfg(target_os = "wasi")]
            lead: crate::api::protocol_lead(audivane_io_web::lead_mode()),
        };
        if sample.running && !requested.outputs.playing().is_empty() {
            self.engine.govern_follower_solver_rates(sample.source_rate);
        }
        let mut sample = sample;
        let effective = self.lock_overload().plan(&requested);
        sample.substituted = self
            .lock_rate_plan()
            .plan
            .substitute(&effective, sample.source_rate)
            .is_some();
        if sample.running && sample.source_rate != 0 {
            self.last_source_rate
                .store(sample.source_rate, Ordering::Relaxed);
        }
        let caps = snap.device_caps;
        let plays = |c: &EngineConfig| {
            crate::control::overload::Landing::of(
                c,
                &crate::engine::predicted_landings(c, caps.as_ref()),
            )
        };
        if self
            .lock_overload()
            .clear_stale_floor_notice(&requested, cap_landing)
        {
            self.overload_gen.fetch_add(1, Ordering::Relaxed);
        }
        let mut step = self.lock_overload().observe(sample, &requested, &plays);
        loop {
            match step {
                crate::control::overload::Step::Nothing => return,
                crate::control::overload::Step::Exhausted { log } => {
                    log::warn!("{log}");
                    return;
                }
                crate::control::overload::Step::CircuitFloor { log } => {
                    log::warn!("{log}");
                    self.overload_gen.fetch_add(1, Ordering::Relaxed);
                    return;
                }
                crate::control::overload::Step::HoldCustom { token } => {
                    self.engine.hold_custom_overload(token);
                    self.overload_gen.fetch_add(1, Ordering::Relaxed);
                    return;
                }
                crate::control::overload::Step::ClassAbWorkCap { landing, mode } => {
                    self.engine.set_class_ab_work_cap(landing, mode);
                    log::info!(
                        "Class AB work cap requested at {} Hz: {mode:?}",
                        sample.output_rate
                    );
                    return;
                }
                crate::control::overload::Step::Confirmed => {
                    log::info!("overload fallback runs on the audio thread now");
                    self.overload_gen.fetch_add(1, Ordering::Relaxed);
                    return;
                }
                crate::control::overload::Step::Ended => {
                    log::info!("overload fallback ended: a new varispeed setting replaces it");
                    self.overload_gen.fetch_add(1, Ordering::Relaxed);
                    return;
                }
                crate::control::overload::Step::End
                | crate::control::overload::Step::RateLeft { .. } => {
                    // The fallback no longer plays on the device, or
                    // playback left the rate it was made for: the request,
                    // if the engine takes it (with the per-rate plan, which
                    // now counts a rate left as over budget).
                    let left = matches!(step, crate::control::overload::Step::RateLeft { .. });
                    if left {
                        self.sync_rate_plan(&requested);
                    }
                    match self.engine.apply_internal(&requested) {
                        Ok(()) => {
                            let generation = self.engine.applied_generation();
                            self.lock_overload().end(&requested, generation);
                            if let crate::control::overload::Step::RateLeft { from, to } = step {
                                log::info!(
                                    "overload fallback ended: playback moved from {} to {}, \
                                     where the request runs",
                                    crate::control::cpu_budget::khz(from),
                                    crate::control::cpu_budget::khz(to)
                                );
                            } else {
                                log::info!(
                                    "overload fallback ended: returned to the requested setting"
                                );
                            }
                            self.overload_gen.fetch_add(1, Ordering::Relaxed);
                        }
                        Err(err) => {
                            // Asked again later, logged once in a row.
                            if self.lock_overload().end_refused() {
                                log::error!(
                                    "the requested setting was refused by the engine ({}); \
                                     keeping the fallback and trying again",
                                    err.message
                                );
                            } else {
                                log::debug!("the requested setting refused again: {}", err.message);
                            }
                        }
                    }
                    return;
                }
                #[cfg(target_os = "wasi")]
                crate::control::overload::Step::Try(t) if t.lead_mode().is_some() => {
                    let mode = t
                        .lead_mode()
                        .unwrap_or(audivane_protocol::ipc::LeadMode::Live);
                    match self.engine.set_lead_mode(mode) {
                        Ok(()) => {
                            let generation = self.engine.applied_generation();
                            let (log, _) = self.lock_overload().commit(t, &requested, generation);
                            log::warn!("{log}");
                            self.overload_gen.fetch_add(1, Ordering::Relaxed);
                            return;
                        }
                        Err(err) => {
                            log::error!(
                                "overload fallback step refused by the engine ({}); trying the \
                                 next one",
                                err.message
                            );
                            step = self.lock_overload().rejected(t, &requested, &plays);
                            continue;
                        }
                    }
                }
                crate::control::overload::Step::Try(t) if t.varispeed_hold().is_some() => {
                    // A varispeed step leaves the config alone: the hold
                    // goes to the engine, and the step's attempt is the
                    // chain that runs (its generation) once the audio
                    // thread applies the hold (its sequence).
                    let seq = self
                        .engine
                        .set_varispeed_hold(t.varispeed_hold().unwrap_or_default());
                    let mut sup = self.lock_overload();
                    let generation = sup.expected_generation();
                    let (log, _) = sup.commit_varispeed(t, &requested, generation, seq);
                    drop(sup);
                    log::warn!("{log}");
                    self.overload_gen.fetch_add(1, Ordering::Relaxed);
                    return;
                }
                crate::control::overload::Step::Try(t) => {
                    // The supervisor is not held while the engine builds.
                    let effective = self.lock_overload().config_for(&t, &requested);
                    if let Some((source, output)) = t.same_dac_rate()
                        && !crate::engine::predicted_landings(&effective, caps.as_ref()).is_ok_and(
                            |landings| {
                                landings.iter().any(|&(rate, ratio)| {
                                    rate == source && ratio.output_rate(rate) == Some(output)
                                })
                            },
                        )
                    {
                        step = self.lock_overload().rejected(t, &requested, &plays);
                        continue;
                    }
                    let result = match t.same_dac_rate() {
                        Some((source, output)) => {
                            self.engine.apply_at_dac_rate(&effective, source, output)
                        }
                        None => self.engine.apply_internal(&effective),
                    };
                    match result {
                        Ok(()) => {
                            let generation = self.engine.applied_generation();
                            let (log, _) = self.lock_overload().commit(t, &requested, generation);
                            log::warn!("{log}");
                            if effective.ab.is_none() && self.lock_ab_measure().is_some() {
                                self.ab_measure_end(Some(
                                    "cancelled: A/B turned off by overload fallback".into(),
                                ));
                            }
                            self.overload_gen.fetch_add(1, Ordering::Relaxed);
                            return;
                        }
                        Err(err)
                            if t.same_dac_rate().is_some() && err.code == RpcError::BAD_STATE =>
                        {
                            // The observed landing vanished before the build.
                            // Rejudge the new landing from fresh timing.
                            log::debug!("overload fallback deferred: {}", err.message);
                            return;
                        }
                        Err(err) => {
                            log::error!(
                                "overload fallback step refused by the engine ({}); trying the \
                                 next one",
                                err.message
                            );
                            step = self.lock_overload().rejected(t, &requested, &plays);
                        }
                    }
                }
            }
        }
    }
}

/// [`Service::rate_plan`]: the plan the engine holds and its status rows.
#[derive(Clone, Debug, Default)]
pub(super) struct RatePlanState {
    pub(super) key: Option<RatePlanKey>,
    pub(super) plan: crate::api::RatePlan,
    pub(super) rows: Vec<audivane_protocol::ipc::RateAdmission>,
}

impl RatePlanState {
    pub(super) fn build(
        cfg: &EngineConfig,
        rates: Option<&audivane_dsp_core::upsampling::cpu_bench::KernelRates>,
        key: RatePlanKey,
    ) -> Self {
        let (plan, rows) = crate::control::cpu_budget::plan_rates(
            rates,
            cfg,
            key.caps.as_ref(),
            key.last_good.as_ref(),
            &key.tripped,
        );
        Self {
            key: rates.is_some().then_some(key),
            plan,
            rows,
        }
    }
}

/// What the per-rate plan is made from: the parts of the request it prices,
/// the device probe, the last upsampler that ran and the rates that
/// overloaded.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct RatePlanKey {
    pub(super) dsp_enabled: bool,
    pub(super) upsampler: UpsamplerConfig,
    pub(super) output: audivane_protocol::OutputConfig,
    pub(super) ab: Option<ChainConfig>,
    /// Chain A's convolution and, with a filter matrix enabled (it runs on
    /// the audio thread with the EQ before it,
    /// [`crate::control::cpu_budget::room_convolution_load`]), its EQ: both price into the
    /// plan.
    pub(super) convolution: Vec<audivane_protocol::ConvolutionConfig>,
    pub(super) speaker: bool,
    // B is already keyed by its materialized chain. A needs its own
    // cost class even when the same stage is active on B.
    pub(super) codec: Option<audivane_protocol::LiveCodec>,
    pub(super) matrix_eq: Option<audivane_protocol::EqProfile>,
    pub(super) rate: audivane_protocol::ipc::RatePolicy,
    pub(super) quantum: u32,
    pub(super) device: String,
    pub(super) formats: Vec<audivane_protocol::SampleFormat>,
    pub(super) lanes: usize,
    pub(super) caps: Option<audivane_protocol::ipc::DeviceCapabilities>,
    pub(super) last_good: Option<UpsamplerConfig>,
    pub(super) tripped: Vec<u32>,
}

impl RatePlanKey {
    pub(super) fn of(
        cfg: &EngineConfig,
        caps: Option<audivane_protocol::ipc::DeviceCapabilities>,
        last_good: Option<UpsamplerConfig>,
        tripped: Vec<u32>,
    ) -> Self {
        Self {
            dsp_enabled: cfg.dsp_enabled,
            upsampler: cfg.chain.upsampler.clone(),
            output: cfg.chain.output,
            ab: cfg.ab.as_ref().map(|ab| ab.chain_b.clone()),
            convolution: cfg.chain.convolution.clone(),
            speaker: crate::engine::speaker::active(&cfg.chain),
            codec: cfg.chain.codec.filter(|c| c.enabled).map(|c| c.kind),
            matrix_eq: cfg
                .chain
                .convolution
                .iter()
                .any(|c| c.enabled && c.matrix.is_some())
                .then(|| cfg.chain.eq.clone())
                .flatten(),
            rate: cfg.rate.clone(),
            quantum: cfg.quantum,
            device: cfg.device.clone(),
            formats: cfg.formats.clone(),
            lanes: crate::control::cpu_budget::lanes(cfg),
            caps,
            last_good,
            tripped,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use audivane_protocol::{CodecConfig, LiveCodec, ipc::AbConfig};

    #[test]
    fn reprices_a_when_b_keeps_the_same_active_codec() {
        let key = |cfg: &EngineConfig| RatePlanKey::of(cfg, None, None, vec![]);
        let mut cfg = EngineConfig::default();
        cfg.chain.codec = Some(CodecConfig {
            enabled: true,
            kind: LiveCodec::Opus,
            kbps: 128,
        });
        cfg.ab = Some(AbConfig::chain(cfg.chain.clone()));
        let opus_pair = key(&cfg);
        cfg.chain.codec.as_mut().unwrap().kind = LiveCodec::Lc3;
        assert_ne!(key(&cfg), opus_pair);
        cfg.chain.codec = None;
        assert_ne!(key(&cfg), opus_pair);
    }
}
