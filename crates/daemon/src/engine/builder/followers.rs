//! The multi-device followers: their threads, the master's alignment and
//! compensation, and the chains they build.

use super::*;

/// Shared non-RT chain-building + status atomics accessed both by [`RealEngine`]
/// and by the [`RatioNegotiator`] callback on ALSA reopen.
impl BuilderState {
    /// The master moves to a device a follower plays: that follower stops
    /// first (its thread joins, closing its PCM), so the master's reopen
    /// finds the device free.
    pub(crate) fn release_follower_on(&mut self, device: &str) {
        if !self.followers.contains(device) {
            return;
        }
        log::info!("followers: {device} becomes the master; its follower stops");
        if let Err(e) = self.remove_follower(device) {
            log::warn!("followers: {device} not removed: {e}");
        }
    }

    pub(crate) fn remove_follower(&mut self, device: &str) -> Result<(), String> {
        let last = self.followers.len() == 1 && self.followers.contains(device);
        self.reconcile_alignment_shrink(self.alignment_time(), last);
        let removed = self.followers.remove(&mut self.tee, device);
        if self.followers.is_empty() {
            self.align.reset();
            self.comp.reset();
        }
        removed
    }

    /// Yield the PCMs while retaining the configured follower list.
    pub(crate) fn yield_follower_group(&mut self) {
        self.reconcile_alignment_shrink(self.alignment_time(), true);
        self.followers.yield_group(&mut self.tee);
        self.align.reset();
        self.comp.reset();
    }

    /// The followers the config lists run, with its controls.
    pub(crate) fn sync_followers(&mut self, outgoing: Option<&EngineConfig>) {
        // The stem stage's threads keep their cores from here on.
        let reservation =
            self.follower_master_reservation(outgoing) + self.stems.reserve_for_followers();
        let master = self.cfg.device.clone();
        let before = self.followers.devices();
        let changing_master = outgoing.is_some_and(|cfg| cfg.device != master);
        let configured = self.cfg.outputs.playing();
        let changing_followers = configured.len() != before.len()
            || configured.iter().any(|f| !before.contains(&f.device));
        let now_s = self.alignment_time();
        self.reconcile_alignment_shrink(now_s, changing_master || changing_followers);
        self.tee.begin_batch();
        let delay_reset = self.tee.delay_reset();
        self.followers
            .sync(&mut self.tee, &master, &self.cfg, reservation);
        if self.tee.delay_reset() != delay_reset || self.followers.is_empty() {
            self.align.reset();
            self.comp.reset();
        } else if changing_master {
            self.align.restart_restore();
        } else if self.followers.devices() != before {
            // Another set of followers has a different need.
            self.align.forget_need();
        }
        // Place a new follower with the source it needs before it opens.
        self.floor_alignment(now_s);
        self.tee.end_batch();
    }

    pub(crate) fn alignment_time(&self) -> f64 {
        (self.clock)()
            .saturating_duration_since(self.align_t0)
            .as_secs_f64()
    }

    pub(crate) fn invalidate_follower_need(&mut self) {
        self.reconcile_alignment_shrink(self.alignment_time(), true);
        self.align.forget_need();
    }

    /// Reconcile before changing the master key, resetting the tee, or
    /// using the follower slack to make another alignment decision.
    pub(crate) fn reconcile_alignment_shrink(&mut self, now_s: f64, cancel: bool) -> bool {
        let landed = self
            .tee
            .take_shrink(cancel)
            .is_some_and(|ms| self.align.landed(now_s, ms));
        if landed {
            // A device loss can race the tee's claim. Track the applied
            // delay and keep the cached value available for the reopen.
            if !self.followers.any_opening_or_lost() {
                self.followers.note_alignment(self.align.ms);
            }
            log::info!(
                "followers: alignment down to {} ms (in silence)",
                self.align.ms
            );
        }
        if cancel {
            self.align.pending = None;
        }
        landed
    }

    /// Cores a stem stage built now may use ([`workers::stems_thread_budget`]).
    pub(crate) fn stems_thread_budget(&mut self) -> usize {
        let cores = crate::platform::cpus();
        let master = self.follower_master_reservation(None);
        workers::stems_thread_budget(&self.cfg, cores, master, self.followers.worker_slots())
    }

    fn follower_master_reservation(&mut self, outgoing: Option<&EngineConfig>) -> usize {
        self.publication.prune_in_flight();
        let cores = crate::platform::cpus();
        std::iter::once(&self.cfg)
            .chain(outgoing)
            .chain(self.publication.in_flight_configs())
            .map(|cfg| workers::master_worker_reservation(cfg, cores))
            .max()
            .unwrap_or(0)
    }

    fn master_lead_ms(&self, rate: u32) -> f64 {
        // A forced reopen clears the old device's key. Until the new open
        // and the tee agree, credit no queued audio from the outgoing PCM.
        if self.awaiting_output {
            return 0.0;
        }
        if let Some(key) = self.landing.key {
            if key.graph_rate != rate || self.landing.graph_rate != rate {
                return 0.0;
            }
            if let (Some(period), Some(buffer), Some(dac_rate)) = (
                key.period_out,
                key.buffer_out,
                self.landing.ratio.output_rate(rate),
            ) && period > 0
                && dac_rate > 0
            {
                // One period to wake, half a period for a late cycle. ALSA
                // can return a buffer containing a fractional last period.
                let frames = (f64::from(buffer) - 1.5 * f64::from(period)).max(0.0);
                return frames * 1e3 / f64::from(dac_rate);
            }
        }
        // Before the first open, estimate from the requested geometry.
        let quantum_ms = f64::from(audivane_protocol::scaled_quantum(self.cfg.quantum, rate)) * 1e3
            / f64::from(rate);
        follower::master_lead_ms(quantum_ms, self.cfg.alsa_periods)
    }

    /// Until the followers' need is measured, the alignment starts at what
    /// they are expected to need (`AlignControl::floor`): a fresh follower
    /// is placed with the source it needs, not grown into it while heard.
    pub(crate) fn floor_alignment(&mut self, now_s: f64) {
        if self.followers.is_empty() {
            return;
        }
        let rate = self.tee.shared().graph_rate.load(Ordering::Relaxed);
        let rate = if rate > 0 { rate } else { 48_000 };
        let lead = self.master_lead_ms(rate);
        let expected = self.followers.expected_need_ms(&self.cfg, rate, lead);
        self.followers.floor_lag(&self.cfg, rate, lead);
        if let Some(ms) = self.align.floor(now_s, expected) {
            log::info!("followers: alignment {ms} ms, what they are expected to need");
            if let Err(e) = self.tee.set_alignment_ms(ms) {
                log::warn!("followers: alignment {ms} ms not applied: {e}");
            }
        }
    }

    /// The reaper's tick: the master's alignment grows with what the
    /// followers need (when one ran out of source, capped at 120 ms); at
    /// the cap, a follower that needs more plays late by the rest.
    pub(crate) fn tick_followers(&mut self) {
        if !self.followers.is_empty() {
            let reservation =
                self.follower_master_reservation(None) + self.stems.reserved_for_followers();
            self.followers
                .reconcile_master_workers(&self.cfg, reservation);
        }
        // Retire in-flight lanes even after the last device was parked.
        self.followers.reap();
        if self.followers.is_empty() {
            return;
        }
        self.followers.recover_panicked_workers(&self.cfg);
        self.tee
            .set_command_lead_ms(self.followers.command_lead_ms());
        let now_s = self.alignment_time();
        let shrink_held = self.followers.any_opening_or_lost();
        let rejoined = self.followers.take_device_rejoins();
        self.reconcile_alignment_shrink(now_s, rejoined || shrink_held);
        if rejoined {
            self.align.restart_restore();
        }
        self.floor_alignment(now_s);
        let least = self.followers.least_slack_ms();
        let restored = self
            .align
            .restore(now_s, || self.followers.remembered_alignment());
        if let Some(ms) = restored.or_else(|| self.align.tick(now_s, least)) {
            if let Err(e) = self.tee.set_alignment_ms(ms) {
                log::warn!("followers: alignment {ms} ms not applied: {e}");
            }
            self.followers.note_alignment(ms);
        }
        let need = if shrink_held {
            None
        } else {
            self.followers.alignment_need_ms(self.align.ms)
        };
        self.align.note_need(now_s, need);
        let pending = self.align.pending;
        if let Some((ms, quiet)) = self
            .align
            .shrink(now_s, !shrink_held && !self.followers.any_late())
        {
            // A request can land while its replacement is being calculated.
            // Keep the old target for the acknowledgement until we claim it.
            self.align.pending = pending;
            let landed = self.reconcile_alignment_shrink(now_s, true);
            if quiet && !landed {
                log::info!(
                    "followers: need {:.1} ms; the alignment shrinks from {} to {ms} ms at the next silence",
                    self.align.need_ms,
                    self.align.ms
                );
                match self.tee.shrink_alignment_ms(ms) {
                    Ok(()) => self.align.pending = Some(ms),
                    Err(e) => log::warn!("followers: alignment shrink to {ms} ms not sent: {e}"),
                }
            }
        }
        let at_cap = self.align.settled_at_cap(now_s);
        self.followers.tick_lag(now_s, at_cap);
        self.followers.tick_clocks();
        // The chain compensation: the master waits for the longest
        // follower's chain (the followers pad to the master's).
        let shared = self.tee.shared();
        let master = shared.master_chain_graph.get();
        let rate = shared.graph_rate.load(Ordering::Relaxed).max(8_000);
        let need = self.followers.comp_need(master);
        if let Some(frames) = self.comp.tick(now_s, need, tee::max_comp_frames(rate)) {
            log::info!("followers: chain compensation {frames} frames at {rate} Hz");
            if let Err(e) = self.tee.set_comp_frames(frames) {
                log::warn!("followers: compensation {frames} frames not applied: {e}");
            }
        }
    }

    /// The multi-device status, in config order.
    pub(crate) fn outputs_status(&self) -> OutputsStatus {
        let playing = self.cfg.outputs.playing().len();
        let followers = self
            .cfg
            .outputs
            .followers
            .iter()
            .enumerate()
            .map(|(index, f)| {
                let own = f.chain_patch.as_ref().and_then(|_| {
                    let chain = crate::control::follower_chain::chain(&self.cfg, f, index).ok()?;
                    let fields = crate::control::ab_side::differing_fields(&self.cfg.chain, &chain);
                    Some((fields, chain))
                });
                if index >= playing {
                    // Keep the saved path but never expose a previous session's readings.
                    let mut parked = follower::view(f, None, 0.0, None, own, true);
                    parked.state = audivane_protocol::ipc::FollowerState::Parked;
                    parked.enabled = false;
                    parked.level_db = None;
                    return parked;
                }
                let lag = self.followers.controls(&f.device).map(|c| c.lag_ms());
                let snap = self.followers.snapshot(&f.device);
                let mut v = follower::view(
                    f,
                    snap.as_ref(),
                    lag.unwrap_or(0.0),
                    self.followers.failure(&f.device),
                    own,
                    follower::muted_by_calibration(&self.cfg, &f.device),
                );
                v.need_ms = snap
                    .as_ref()
                    .and_then(|s| follower::need_ms_of(s, self.align.ms))
                    .filter(|n| n.is_finite())
                    .map(|n| (n * 10.0).round() / 10.0);
                v
            })
            .collect();
        let none = self.followers.is_empty();
        OutputsStatus {
            alignment_ms: if none { 0.0 } else { self.align.ms },
            alignment_need_ms: (!none && self.align.need_ms.is_finite())
                .then(|| (self.align.need_ms * 10.0).round() / 10.0),
            alignment_shrink_ms: self.align.pending.filter(|_| !none),
            master: self.master_latency(),
            followers,
            settling: self.settling(),
        }
    }

    /// Why the multi-device alignment may still move (`None`: settled, or
    /// no follower runs): a follower opening or locking, the master's
    /// alignment or compensation moving.
    pub(crate) fn settling(&self) -> Option<String> {
        if self.followers.is_empty() {
            return None;
        }
        if let Some((device, what)) = self.followers.first_unsettled() {
            return Some(format!("follower {device} is {what}"));
        }
        let now = (self.clock)().saturating_duration_since(self.align_t0);
        if let Some(why) = self
            .align
            .settling(now.as_secs_f64(), self.followers.least_slack_ms())
        {
            return Some(why);
        }
        let shared = self.tee.shared();
        let rate = shared.graph_rate.load(Ordering::Relaxed).max(8_000);
        let need = self.followers.comp_need(shared.master_chain_graph.get());
        self.comp
            .settling(need, tee::max_comp_frames(rate))
            .then(|| "the master's chain compensation is moving".to_string())
    }

    /// The master's chain latency, compensation and alignment, as its
    /// blocks are mapped (zeros without followers).
    pub(crate) fn master_latency(&self) -> audivane_protocol::ipc::PathLatency {
        let shared = self.tee.shared();
        let chain = shared.master_chain_graph.get();
        if self.followers.is_empty() || !chain.is_finite() {
            return audivane_protocol::ipc::PathLatency::default();
        }
        let graph = shared.graph_rate.load(Ordering::Relaxed);
        let ratio = self.publication.built_ratio();
        let out = |g: f64| g * ratio.as_f64();
        let comp = shared.comp_frames.load(Ordering::Relaxed) as f64;
        let align = (self.align.ms * 1e-3 * f64::from(graph)).round();
        audivane_protocol::ipc::PathLatency::from_frames(
            ratio.output_rate(graph).unwrap_or(graph),
            out(chain).round(),
            out(comp),
            out(align),
        )
    }
}

/// Build at the follower's landing. Price the candidate first, then price
/// the realized chain again. Both prices assume inline playback.
#[allow(clippy::too_many_arguments)]
pub(in crate::engine) fn follower_chain(
    rate_plan: &Mutex<crate::api::RatePlan>,
    requested: &EngineConfig,
    graph_rate: u32,
    ratio: RateRatio,
    format: SampleFormat,
    period: u32,
    worker: Option<&workers::FollowerWorker>,
    measured: Option<&audivane_dsp_core::upsampling::cpu_bench::KernelRates>,
) -> Result<follower::BuiltFollowerChain, follower::ChainBuildError> {
    use crate::control::cpu_budget as cpu;
    use follower::ChainBuildError;

    let mut own = cap_dither_bits(requested, Some(format));
    own.ab = None;
    own.channel_workers = false;
    let floor;
    let rates = if let Some(rates) = measured {
        rates
    } else {
        floor = audivane_dsp_core::upsampling::cpu_bench::KernelRates::floor();
        &floor
    };
    let planned = rate_plan
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .substitute(requested, graph_rate)
        .cloned();
    // A measured follower first uses the design or substitute selected
    // for its own inline landing. The shared master plan comes after it.
    let local = match measured {
        Some(rates) => cpu::played_at(Some(rates), &own, None, graph_rate, ratio)
            .chain
            .upsampler
            .clone(),
        None => own.chain.upsampler.clone(),
    };
    let candidates = std::iter::once(local).chain(planned).chain(
        cpu::fallback_upsamplers(&own.chain.upsampler)
            .into_iter()
            .map(|(_, up)| up),
    );
    let mut tried = Vec::new();
    let mut ir_cache = IrCache::new();
    let mut refusal = None;
    for up in candidates {
        if tried.contains(&up) {
            continue;
        }
        tried.push(up.clone());
        own.chain.upsampler = up;

        // On a cold integer landing the floor can rule a candidate out
        // before we build it. Fractional routes keep their realized check.
        if own.dsp_enabled
            && (measured.is_some() || ratio.is_integer())
            && let Ok(worst) =
                cpu::follower_landing_cost(rates, &own, graph_rate, ratio, None, Some(period))
            && worst.binding_load() > cpu::RT_BUDGET
        {
            refusal = Some(cpu::refusal(rates, &worst));
            continue;
        }

        let (mut chain, convolution) = match ir_cache.capture_convolution(|cache| {
            chain_build::build_unpriced_follower_chain(&own, cache, graph_rate, ratio)
        }) {
            Ok(built) => built,
            Err(chain_build::ActiveChainError::Landing(e)) => {
                refusal = Some(e.message);
                continue;
            }
            Err(chain_build::ActiveChainError::Other(e)) => {
                return Err(ChainBuildError::Other(e.message));
            }
        };
        if !matches!(chain, ActiveChain::Bypass) {
            let callbacks = chain.upsampler_callbacks();
            let worst = match cpu::follower_landing_cost(
                rates,
                &own,
                graph_rate,
                ratio,
                Some(&callbacks),
                Some(period),
            ) {
                Ok(worst) => worst,
                Err(reason) => {
                    refusal = Some(reason);
                    continue;
                }
            };
            if worst.binding_load() > cpu::RT_BUDGET {
                refusal = Some(cpu::refusal(rates, &worst));
                continue;
            }
            chain_build::set_callback_estimate(
                &mut chain,
                &own,
                graph_rate,
                ratio,
                Some(period),
                &worst,
                true,
            );
            if let (Some(worker), ActiveChain::Single(c)) = (worker, &mut chain) {
                worker.attach(c);
            }
        }
        return Ok(follower::BuiltFollowerChain { chain, convolution });
    }
    Err(follower::ChainBuildError::Landing(refusal.unwrap_or_else(
        || format!("the follower chain exceeds callback admission at {graph_rate} Hz ({ratio})"),
    )))
}

/// Whether an edit from `a` to `b` changes what the followers need of the
/// master's alignment: either path (the chains, master buffering, the master's
/// device) or a follower's own (its device, period, chain, output pair).
pub(crate) fn follower_paths_differ(a: &EngineConfig, b: &EngineConfig) -> bool {
    let own = |c: &EngineConfig| {
        c.outputs
            .playing()
            .iter()
            .map(|f| {
                (
                    f.device.clone(),
                    f.period_ms.map(f64::to_bits),
                    f.chain_patch.clone(),
                    f.replace_eq,
                    f.output_channels,
                )
            })
            .collect::<Vec<_>>()
    };
    a.chain != b.chain
        || a.quantum != b.quantum
        || a.alsa_periods != b.alsa_periods
        || a.device != b.device
        || own(a) != own(b)
}

/// The followers' host: their chains are built as the master's, for the
/// follower's device (its ratio and format), chain A only, respecting the
/// shared per-rate `RatePlan`.
pub(crate) fn follower_host(rate_plan: Arc<Mutex<crate::api::RatePlan>>) -> follower::FollowerHost {
    let build: follower::ChainBuilder = Arc::new(
        move |cfg, graph_rate, ratio, format, period, worker, measured| {
            follower_chain(
                &rate_plan, cfg, graph_rate, ratio, format, period, worker, measured,
            )
        },
    );
    let host = follower::FollowerHost::with_ladder(
        build,
        Arc::new(follower_ratio_for),
        Arc::new(crate::engine::landing::follower_ladder_for),
    );
    // (Unit tests keep the pairs' clocks in memory, off the user's state.)
    if cfg!(test) {
        return host;
    }
    match clocks::default_path() {
        Some(path) => host.with_clock_store(clocks::ClockStore::open(path)),
        None => host,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preparing_follower_lanes_does_not_wait_for_the_worker() {
        use audivane_dsp_core::chain::workers::LanePool;
        use std::sync::Condvar;

        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let pool = LanePool::spawn(1, {
            let gate = Arc::clone(&gate);
            move |_| {
                let (ready, wake) = &*gate;
                let _result = wake
                    .wait_timeout_while(ready.lock().unwrap(), Duration::from_secs(5), |ready| {
                        !*ready
                    })
                    .unwrap();
            }
        })
        .unwrap();
        let worker = workers::FollowerWorker::with_test_pool(Arc::clone(&pool));
        let mut cfg = EngineConfig {
            dsp_enabled: true,
            ..Default::default()
        };
        cfg.chain.eq = Some(audivane_protocol::EqProfile {
            preamp_db: -1.0,
            ..Default::default()
        });
        let plan = Mutex::new(crate::api::RatePlan::default());
        let build = || {
            follower_chain(
                &plan,
                &cfg,
                48_000,
                RateRatio::ONE,
                SampleFormat::S32,
                256,
                Some(&worker),
                None,
            )
            .unwrap()
        };

        let before = build();
        assert!(!pool.is_started());
        assert!(matches!(&before.chain, ActiveChain::Single(chain) if chain.uses_workers()));

        *gate.0.lock().unwrap() = true;
        gate.1.notify_one();
        assert!(pool.wait_started(Duration::from_secs(2)));
        let after = build();
        assert!(matches!(&after.chain, ActiveChain::Single(chain) if chain.uses_workers()));
    }

    #[test]
    fn a_measured_follower_prefers_its_local_substitute_over_the_shared_plan() {
        use crate::control::{config, cpu_budget as cpu};
        use audivane_dsp_core::upsampling::cpu_bench::KernelRates;
        use audivane_protocol::RateTarget;

        let mut cfg = EngineConfig {
            dsp_enabled: true,
            ..Default::default()
        };
        let graph = 44_100;
        let ratio = RateRatio::from_rates(graph, 48_000);
        cfg.chain.upsampler = config::tests::equiripple_1279(RateTarget::Rate(48_000));
        assert!(config::chain_a_builds_at(&cfg, graph, ratio).is_err());

        let rates = KernelRates::floor();
        let local = config::recommended_upsampler(&cfg.chain.upsampler);
        let shared = cpu::fallback_upsamplers(&cfg.chain.upsampler)
            .pop()
            .unwrap()
            .1;
        let mut with_candidate = cfg.clone();
        let price = |cfg: &EngineConfig| {
            cpu::follower_landing_cost(&rates, cfg, graph, ratio, None, None)
                .unwrap()
                .load
        };
        with_candidate.chain.upsampler = local.clone();
        let local_load = price(&with_candidate);
        with_candidate.chain.upsampler = shared.clone();
        assert!(price(&with_candidate) < local_load && local_load <= cpu::RT_BUDGET);

        let build = |plan, cfg: &EngineConfig| {
            let built = follower_chain(
                &plan,
                cfg,
                graph,
                ratio,
                SampleFormat::S32,
                ratio.scale_to_output(256),
                None,
                Some(&rates),
            )
            .expect("an admissible one-lane follower");
            let ActiveChain::Single(chain) = built.chain else {
                panic!("expected DSP chain");
            };
            assert!(chain.swap_load() <= cpu::RT_BUDGET);
            chain.config().upsampler.clone()
        };
        // Both candidates also fit when priced using their realized callbacks.
        assert_eq!(build(Mutex::default(), &with_candidate), shared);
        with_candidate.chain.upsampler = local.clone();
        assert_eq!(build(Mutex::default(), &with_candidate), local);

        let plan = Mutex::new(crate::api::RatePlan {
            made_for: Some((cfg.chain.upsampler.clone(), cfg.chain.output)),
            rates: vec![(graph, shared)],
        });
        assert_eq!(build(plan, &cfg), local);
    }

    #[test]
    fn cold_follower_inline_uses_the_floor_for_integer_landings() {
        use crate::control::cpu_budget as cpu;
        use audivane_dsp_core::upsampling::cpu_bench::KernelRates;
        use audivane_dsp_core::upsampling::resample::ManualConfig;
        use audivane_protocol::RateTarget;

        let mut cfg = EngineConfig {
            dsp_enabled: true,
            ..Default::default()
        };
        cfg.chain.upsampler = ManualConfig {
            target: RateTarget::Ratio(64),
            taps: 8 << 20,
            ..Default::default()
        }
        .into_upsampler_config()
        .unwrap();
        let floor = KernelRates::floor();
        let ratio = RateRatio::integer(64);
        let requested =
            cpu::follower_landing_cost(&floor, &cfg, 44_100, ratio, None, None).unwrap();
        assert!(requested.load > cpu::RT_BUDGET);
        let plan = Mutex::new(crate::api::RatePlan::default());
        let built = follower_chain(
            &plan,
            &cfg,
            44_100,
            ratio,
            SampleFormat::S32,
            ratio.scale_to_output(256),
            None,
            None,
        )
        .expect("an admissible lighter filter");
        let ActiveChain::Single(chain) = &built.chain else {
            panic!("expected DSP chain");
        };
        assert_ne!(chain.config().upsampler, cfg.chain.upsampler);
        assert!(chain.swap_load() <= cpu::RT_BUDGET);

        let pool = audivane_dsp_core::chain::workers::LanePool::spawn(1, |_| ()).unwrap();
        assert!(pool.wait_started(std::time::Duration::from_secs(2)));
        let worker = workers::FollowerWorker::with_test_pool(pool);
        for ready in [true, false, true] {
            worker.set_test_realtime(ready);
            let built = follower_chain(
                &plan,
                &cfg,
                44_100,
                ratio,
                SampleFormat::S32,
                ratio.scale_to_output(256),
                Some(&worker),
                None,
            )
            .expect("the same inline-priced landing with a worker");
            let ActiveChain::Single(with_worker) = &built.chain else {
                panic!("expected DSP chain");
            };
            assert_eq!(with_worker.config(), chain.config());
            assert_eq!(with_worker.swap_load(), chain.swap_load());
        }
    }
}
