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
        if let Err(e) = self.followers.remove(&mut self.tee, device) {
            log::warn!("followers: {device} not removed: {e}");
        }
        if self.followers.is_empty() {
            self.align.reset();
            self.comp.reset();
        }
    }

    /// The followers the config lists run, with its controls.
    pub(crate) fn sync_followers(&mut self) {
        let master = self.cfg.device.clone();
        let before = self.followers.devices();
        self.followers.sync(&mut self.tee, &master, &self.cfg);
        if self.followers.devices() != before {
            // Another set of followers: what the last one needed is not
            // what this one needs.
            self.align.forget_need();
        }
        // (Before a new follower opens: it is placed with what it needs.)
        let now = (self.clock)().saturating_duration_since(self.align_t0);
        self.floor_alignment(now.as_secs_f64());
        if self.followers.is_empty() {
            self.align.reset();
            self.comp.reset();
        }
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
        let quantum_ms = f64::from(audivane_protocol::scaled_quantum(self.cfg.quantum, rate)) * 1e3
            / f64::from(rate);
        let lead = follower::master_lead_ms(quantum_ms, DEFAULT_BUFFER_PERIODS);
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
        if self.followers.is_empty() {
            return;
        }
        self.followers.reap();
        self.tee
            .set_command_lead_ms(self.followers.command_lead_ms());
        let now = (self.clock)().saturating_duration_since(self.align_t0);
        self.floor_alignment(now.as_secs_f64());
        let least = self.followers.least_slack_ms();
        // A master that played with these followers before starts at the
        // alignment it had (no second of starved followers after a
        // restart); then it grows as usual.
        let restored = self
            .followers
            .remembered_alignment()
            .and_then(|ms| self.align.start_at(now.as_secs_f64(), ms));
        if let Some(ms) = restored.or_else(|| self.align.tick(now.as_secs_f64(), least)) {
            if let Err(e) = self.tee.set_alignment_ms(ms) {
                log::warn!("followers: alignment {ms} ms not applied: {e}");
            }
            self.followers.note_alignment(ms);
        }
        // A shrink that waited for silence landed; what the followers need
        // now; a shrink to it (applied by the RT side at the next silence,
        // a pause or a new stream: never heard).
        let now_s = now.as_secs_f64();
        if self.align.landed(now_s, self.tee.applied_alignment_ms()) {
            log::info!(
                "followers: alignment down to {} ms (in silence)",
                self.align.ms
            );
        }
        self.align
            .note_need(now_s, self.followers.alignment_need_ms(self.align.ms));
        match self.align.shrink(now_s, !self.followers.any_late()) {
            Some((ms, true)) => {
                log::info!(
                    "followers: need {:.1} ms; the alignment shrinks from {} to {ms} ms at the next silence",
                    self.align.need_ms,
                    self.align.ms
                );
                if let Err(e) = self.tee.shrink_alignment_ms(ms) {
                    log::warn!("followers: alignment shrink to {ms} ms not sent: {e}");
                }
            }
            Some((ms, false)) => {
                if let Err(e) = self.tee.set_alignment_ms(ms) {
                    log::warn!("followers: alignment {ms} ms not applied: {e}");
                }
            }
            None => {}
        }
        let at_cap = self.align.settled_at_cap(now.as_secs_f64());
        self.followers.tick_lag(now.as_secs_f64(), at_cap);
        self.followers.tick_clocks();
        // The chain compensation: the master waits for the longest
        // follower's chain (the followers pad to the master's).
        let shared = self.tee.shared();
        let master = shared.master_chain_graph.get();
        let rate = shared.graph_rate.load(Ordering::Relaxed).max(8_000);
        let need = self.followers.comp_need(master);
        if let Some(frames) = self
            .comp
            .tick(now.as_secs_f64(), need, tee::max_comp_frames(rate))
        {
            log::info!("followers: chain compensation {frames} frames at {rate} Hz");
            if let Err(e) = self.tee.set_comp_frames(frames) {
                log::warn!("followers: compensation {frames} frames not applied: {e}");
            }
        }
    }

    /// The multi-device status, in config order.
    pub(crate) fn outputs_status(&self) -> OutputsStatus {
        let running = self.followers.status();
        let followers = self
            .cfg
            .outputs
            .followers
            .iter()
            .map(|f| {
                let lag = self.followers.controls(&f.device).map(|c| c.lag_ms());
                let snap = running.iter().find(|(d, _)| *d == f.device).map(|(_, s)| s);
                let own = f.chain_patch.as_ref().map(|_| {
                    let own = crate::control::follower_chain::config(&self.cfg, f);
                    (
                        crate::control::ab_side::differing_fields(&self.cfg.chain, &own.chain),
                        own.chain,
                    )
                });
                let mut v = follower::view(
                    f,
                    snap,
                    lag.unwrap_or(0.0),
                    self.followers.failure(&f.device),
                    own,
                    follower::muted_by_calibration(&self.cfg, &f.device),
                );
                v.need_ms = snap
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
        let ratio = self.last_dsp_ratio;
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

/// A follower's chain for its device (its ratio and format), chain A only:
/// the master's per-rate plan at `graph_rate`, and where chain A's custom
/// design does not build at the ratio this device opened at, its
/// substitute there ([`crate::control::cpu_budget::played_at`], the same
/// choice made at this ratio), so a follower never retries a build that
/// cannot succeed.
pub(crate) fn follower_chain(
    rate_plan: &Mutex<crate::api::RatePlan>,
    cfg: &EngineConfig,
    graph_rate: u32,
    ratio: RateRatio,
    format: SampleFormat,
) -> Result<ActiveChain, String> {
    let mut ir_cache = IrCache::new();
    let planned = {
        let plan = rate_plan.lock().unwrap_or_else(|e| e.into_inner());
        plan.apply(cfg, graph_rate).into_owned()
    };
    let planned = crate::control::cpu_budget::played_at(
        crate::control::cpu_budget::measured(),
        &planned,
        None,
        graph_rate,
        ratio,
    )
    .into_owned();
    let mut cfg = cap_dither_bits(&planned, Some(format));
    cfg.ab = None;
    // Its IRs are loaded fresh for each build (a reopen, a rate change):
    // the guards run on them again.
    build_active_chain_guarded(&cfg, &mut ir_cache, graph_rate, ratio, AbSide::A, true)
        .map(|(chain, _, _)| chain)
        .map_err(|e| e.message)
}

/// Whether an edit from `a` to `b` changes what the followers need of the
/// master's alignment: either path (the chains, the quantum, the master's
/// device) or a follower's own (its device, period, chain, output pair).
pub(crate) fn follower_paths_differ(a: &EngineConfig, b: &EngineConfig) -> bool {
    let own = |c: &EngineConfig| {
        c.outputs
            .followers
            .iter()
            .map(|f| {
                (
                    f.device.clone(),
                    f.period_ms.map(f64::to_bits),
                    f.chain_patch.clone(),
                    f.output_channels,
                )
            })
            .collect::<Vec<_>>()
    };
    a.chain != b.chain || a.quantum != b.quantum || a.device != b.device || own(a) != own(b)
}

/// The followers' host: their chains are built as the master's, for the
/// follower's device (its ratio and format), chain A only, respecting the
/// shared per-rate `RatePlan`.
pub(crate) fn follower_host(rate_plan: Arc<Mutex<crate::api::RatePlan>>) -> follower::FollowerHost {
    let build: follower::ChainBuilder = Arc::new(move |cfg, graph_rate, ratio, format| {
        follower_chain(&rate_plan, cfg, graph_rate, ratio, format)
    });
    let host = follower::FollowerHost::new(build, Arc::new(follower_ratio_for));
    // (Unit tests keep the pairs' clocks in memory, off the user's state.)
    if cfg!(test) {
        return host;
    }
    match clocks::default_path() {
        Some(path) => host.with_clock_store(clocks::ClockStore::open(path)),
        None => host,
    }
}
