//! Publishing chains to the RT thread: swap sequencing, deferral on a full
//! queue and the metadata that follows a published chain.
use super::*;
use crate::engine::load_cal::SideCal;

/// The longest a chain waits for varispeed's retirement before it is
/// published anyway (the overload fallback covers a brief overlap).
const VARISPEED_RETIRE_WAIT: Duration = Duration::from_secs(1);

struct PendingPublication {
    swap: PendingSwap,
    ab_gains: Option<AbGains>,
    has_effect: bool,
    ab_enabled: bool,
    /// A chain over budget with varispeed on waits for the stage's fade
    /// and retirement, bounded by this deadline.
    wait_varispeed_retire: Option<Instant>,
    wait_load: Option<Instant>,
}

pub(crate) struct Publication {
    /// Latest accepted edit.
    config_generation: u64,
    /// Latest config apply other than a live master level write.
    pub(super) structural_generation: u64,
    /// Config covered by a chain already queued for RT.
    built_generation: u64,
    next_swap_seq: u64,
    /// The latest build's ratio, including a deferred swap, or the ratio
    /// an edit left for a reopen. Later edits must match that landing.
    built_ratio: RateRatio,
    /// The callback period used to price the last DSP build.
    dsp_period_out: Option<u32>,
    built_resample: bool,
    /// Packed `(active_generation << 1) | u64::from(in_flight)` from RT.
    swap_state: Arc<AtomicU64>,
    /// Outgoing/intermediate configs paired with the generation replacing
    /// them, held until the swap state proves they're retired.
    in_flight_cfgs: Vec<(u64, EngineConfig)>,
    deferred: Option<PendingPublication>,
    has_pending_swap: Arc<AtomicBool>,
    swap_tx: rtrb::Producer<PendingSwap>,
}

impl Publication {
    pub(crate) fn new(
        ratio: RateRatio,
        swap_tx: rtrb::Producer<PendingSwap>,
        swap_state: Arc<AtomicU64>,
        has_pending_swap: Arc<AtomicBool>,
    ) -> Self {
        Self {
            config_generation: 0,
            structural_generation: 0,
            built_generation: 0,
            next_swap_seq: 0,
            built_ratio: ratio,
            dsp_period_out: None,
            built_resample: false,
            swap_state,
            in_flight_cfgs: Vec::new(),
            deferred: None,
            has_pending_swap,
            swap_tx,
        }
    }

    pub(crate) fn config_generation(&self) -> u64 {
        self.config_generation
    }

    pub(crate) fn built_generation(&self) -> u64 {
        self.built_generation
    }

    pub(super) fn accept_config(&mut self, generation: u64, mirror: &SharedMirror) {
        self.config_generation = generation;
        mirror
            .config_generation
            .store(generation, Ordering::Release);
    }

    pub(super) fn advance_unchanged_build(&mut self, prev_gen: u64, next_gen: u64) {
        if self.built_generation == prev_gen && !self.has_deferred_swap() {
            self.built_generation = next_gen;
        }
    }

    pub(super) fn build_is_stale(&self) -> bool {
        self.built_generation != self.config_generation || self.has_deferred_swap()
    }

    pub(crate) fn built_ratio(&self) -> RateRatio {
        self.built_ratio
    }

    pub(crate) fn built_resample(&self) -> bool {
        self.built_resample
    }

    pub(super) fn note_dsp_period(&mut self, period_out: Option<u32>) {
        self.dsp_period_out = period_out;
    }

    pub(super) fn dsp_period_out(&self) -> Option<u32> {
        self.dsp_period_out
    }

    pub(super) fn warm_chain_fits(&self, ratio: RateRatio, period_out: Option<u32>) -> bool {
        !self.built_resample
            && ratio == self.built_ratio
            && (period_out.is_none() || period_out == self.dsp_period_out)
    }

    pub(crate) fn has_deferred_swap(&self) -> bool {
        self.deferred.is_some()
    }

    pub(super) fn swaps_handed_off(&self) -> bool {
        !self.has_deferred_swap() && self.swap_tx.slots() == self.swap_tx.buffer().capacity()
    }

    pub(crate) fn pending_swap_handle(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.has_pending_swap)
    }

    fn alloc_swap_seq(&mut self) -> u64 {
        self.next_swap_seq = self.next_swap_seq.saturating_add(1);
        self.next_swap_seq
    }

    #[cfg(test)]
    pub(crate) fn last_swap_seq(&self) -> u64 {
        self.next_swap_seq
    }

    pub(super) fn load_deadline(&self) -> Option<Instant> {
        self.deferred.as_ref().and_then(|p| p.wait_load)
    }

    fn defer_for_retry(&mut self, publication: PendingPublication, waker: Option<&DriverWaker>) {
        self.deferred = Some(publication);
        self.has_pending_swap.store(true, Ordering::Release);
        if let Some(w) = waker {
            w.wake_rt();
        }
    }

    fn discard_pending(&mut self, mirror: &SharedMirror) {
        self.deferred = None;
        mirror.requested_swap_seq.store(0, Ordering::Release);
        mirror
            .load_calibration_held_generation
            .store(0, Ordering::Release);
    }

    /// A reopen carries no outgoing crossfade.
    pub(super) fn begin_negotiation(&mut self) {
        self.in_flight_cfgs.clear();
    }

    /// A load-held swap from the previous landing is void on a reopen.
    pub(super) fn cancel_load_hold(&mut self, mirror: &SharedMirror) {
        if self.load_deadline().is_some() {
            self.discard_pending(mirror);
        }
    }

    pub(super) fn in_flight_configs(&self) -> impl Iterator<Item = &EngineConfig> {
        self.in_flight_cfgs.iter().map(|(_, cfg)| cfg)
    }

    /// Drop in-flight chain records that the RT processor's atomic swap state
    /// proves are completely promoted past and no longer crossfading.
    pub(super) fn prune_in_flight(&mut self) {
        let word = self.swap_state.load(Ordering::Acquire);
        let active_gen = word >> 1;
        let rt_in_flight = (word & 1) != 0;
        let any_pending = rt_in_flight || self.has_deferred_swap();
        self.in_flight_cfgs.retain(|(replaced_by, _)| {
            if any_pending {
                // While a swap is warming/crossfading/held at `active_gen`,
                // the chain replaced BY `active_gen` may still be `fading_old`
                // and chains replaced by `> active_gen` may still be active or
                // warming.
                *replaced_by >= active_gen
            } else {
                *replaced_by > active_gen
            }
        });
    }

    pub(crate) fn record_in_flight(&mut self, swap_gen: u64, prev_cfg: EngineConfig) {
        self.prune_in_flight();
        // The previous edit's chain never reached the RT thread: this one
        // supersedes it, so it can never run and needs no record. The chains
        // it was replacing still run until this swap completes.
        if let Some(p) = &self.deferred {
            let superseded = p.swap.generation;
            for (replaced_by, _) in &mut self.in_flight_cfgs {
                if *replaced_by == superseded {
                    *replaced_by = swap_gen;
                }
            }
            return;
        }
        self.in_flight_cfgs.push((swap_gen, prev_cfg));
    }
}

impl BuilderState {
    pub(crate) fn push_cmd(
        &mut self,
        cmd: RtDspCmd,
        driver: Option<&PlatformDriver>,
    ) -> Result<(), EngineError> {
        self.push_cmd_with(cmd, driver, || {})
    }

    /// Run the producer's bookkeeping only once the command cannot be
    /// refused, before either the side or the command is visible to RT.
    pub(in crate::engine) fn push_cmd_with(
        &mut self,
        cmd: RtDspCmd,
        driver: Option<&PlatformDriver>,
        before_publish: impl FnOnce(),
    ) -> Result<(), EngineError> {
        let deadline = Instant::now() + Duration::from_millis(200);
        loop {
            if let Ok(slot) = self.cmd_tx.write_chunk_uninit(1) {
                before_publish();
                // Reserve first so a refused select changes nothing. Publish
                // its side before the command can be drained or a queued
                // chain installed with the previous selection.
                if let RtDspCmd::AbSelect { side, .. } = &cmd {
                    self.ab_selects.sent();
                    self.ab_side = *side;
                    self.incoming_ab_side
                        .store(side_to_u8(*side), Ordering::Release);
                }
                slot.fill_from_iter([cmd]);
                if let Some(d) = driver {
                    d.wake_rt();
                }
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(EngineError::new(
                    RpcError::INTERNAL,
                    "DSP command queue full",
                ));
            }
            if let Some(d) = driver {
                d.wake_rt();
            }
            thread::sleep(Duration::from_millis(1));
        }
    }

    fn commit_published(
        &mut self,
        generation: u64,
        ab_gains: Option<AbGains>,
        has_effect: bool,
        ab_enabled: bool,
        mirror: &SharedMirror,
    ) {
        self.publication.built_generation = generation;
        mirror
            .load_calibration_held_generation
            .store(0, Ordering::Release);
        self.ab_gains = ab_gains;
        mirror.dsp_has_effect.store(has_effect, Ordering::Release);
        // A/B selection is independent engine state. Apply the latest side
        // even if the selection changed after this chain was built.
        mirror.set_ab(ab_enabled, self.ab_side, self.shown_ab_gains(ab_gains));
    }

    /// Leave the master chain to the next open or to a pending bypass design.
    pub(super) fn await_rebuild(
        &mut self,
        cfg: &EngineConfig,
        ratio: RateRatio,
        side: AbSide,
        mirror: &SharedMirror,
    ) {
        self.built_convolution = None;
        self.publication.discard_pending(mirror);
        self.publication
            .has_pending_swap
            .store(false, Ordering::Release);
        // Until the chain is built, status estimates its gains from the config.
        self.ab_gains = None;
        self.publication.built_ratio = ratio;
        mirror
            .dsp_has_effect
            .store(dsp_has_effect(cfg, self.software_db), Ordering::Release);
        mirror.ab_unavailable.store(false, Ordering::Release);
        mirror.set_ab(cfg.ab.is_some(), side, None);
    }

    /// Push the chain to RT. The queue must accept it before its generation
    /// and mirror status advance. A deferred chain waits for calibration,
    /// varispeed retirement or queue space.
    ///
    /// The latest A/B selection is applied just before the push (and on each
    /// retry), so a selection made while the swap waits is not undone when it
    /// is installed.
    fn publish_or_defer(
        &mut self,
        mut pub_item: PendingPublication,
        mirror: &SharedMirror,
        waker: Option<&DriverWaker>,
    ) -> bool {
        if let Some(deadline) = pub_item.wait_load {
            if Instant::now() < deadline {
                self.publication.deferred = Some(pub_item);
                return false;
            }
            // The path takes its own result if it lands after publication.
            pub_item.wait_load = None;
        }
        if let Some(deadline) = pub_item.wait_varispeed_retire
            && !self.varispeed_retired()
        {
            if Instant::now() < deadline {
                self.publication.defer_for_retry(pub_item, waker);
                return false;
            }
            log::warn!(
                "varispeed: the stage did not retire within {} ms; the new chain plays anyway",
                VARISPEED_RETIRE_WAIT.as_millis()
            );
        }
        // Retired (or waited out): a retry on a full queue does not wait again.
        pub_item.wait_varispeed_retire = None;
        pub_item.swap.chain.apply_ab_side(self.ab_side);
        let generation = pub_item.swap.generation;
        // Keep the requested side for the next pair, but report the
        // single chain that actually made it onto the queue.
        let ab_unavailable =
            pub_item.ab_enabled && matches!(pub_item.swap.chain, ActiveChain::Single(_));
        match self.publication.swap_tx.push(pub_item.swap) {
            Ok(()) => {
                mirror
                    .ab_unavailable
                    .store(ab_unavailable, Ordering::Release);
                self.commit_published(
                    generation,
                    pub_item.ab_gains,
                    pub_item.has_effect,
                    pub_item.ab_enabled,
                    mirror,
                );
                self.publication.deferred = None;
                self.publication
                    .has_pending_swap
                    .store(false, Ordering::Release);
                if let Some(w) = waker {
                    w.wake_rt();
                }
                true
            }
            Err(rtrb::PushError::Full(returned)) => {
                self.publication.defer_for_retry(
                    PendingPublication {
                        swap: returned,
                        ..pub_item
                    },
                    waker,
                );
                false
            }
        }
    }

    /// Queue a freshly built chain for the RT thread, superseding any older
    /// deferred publication first. Returns the swap sequence allocated for it.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn publish_built(
        &mut self,
        cfg: &EngineConfig,
        chain: ActiveChain,
        build_ratio: RateRatio,
        ab_gains: Option<AbGains>,
        has_effect: bool,
        crossfade: bool,
        generation: u64,
        mirror: &SharedMirror,
        waker: Option<&DriverWaker>,
    ) -> u64 {
        self.publish_built_gated(
            cfg,
            chain,
            build_ratio,
            ab_gains,
            has_effect,
            crossfade,
            generation,
            false,
            None,
            mirror,
            waker,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn publish_built_gated(
        &mut self,
        cfg: &EngineConfig,
        chain: ActiveChain,
        build_ratio: RateRatio,
        ab_gains: Option<AbGains>,
        has_effect: bool,
        crossfade: bool,
        generation: u64,
        wait_varispeed_retire: bool,
        wait_load: Option<Instant>,
        mirror: &SharedMirror,
        waker: Option<&DriverWaker>,
    ) -> u64 {
        // Supersede any rise as soon as the edit is accepted, even if
        // publishing its replacement must wait for calibration.
        let swap_seq = self.publication.alloc_swap_seq();
        mirror.requested_swap_seq.store(swap_seq, Ordering::Release);
        // Every chain of the main output reaches the audio thread here.
        let mut chain = chain;
        // A warm-up or crossfade can render before the processor's steady
        // hold target exists. Latch a failed attachment before handing off.
        if !workers::attach(&mut chain, cfg)
            && crate::control::config::expert::on_main(cfg)
            && let ActiveChain::Single(c) = &chain
        {
            c.hold_custom_overload(c.custom_hold_token());
        }
        self.publication.deferred = None;
        self.publication
            .has_pending_swap
            .store(false, Ordering::Release);
        // Recorded now, not when the RT queue accepts it: a deferred chain
        // is still the one the next edit must match.
        self.publication.built_ratio = build_ratio;
        self.publication.built_resample = chain.is_resample();
        let held = if wait_load.is_some() { generation } else { 0 };
        mirror
            .load_calibration_held_generation
            .store(held, Ordering::Release);
        let _ = self.publish_or_defer(
            PendingPublication {
                swap: PendingSwap {
                    chain,
                    crossfade,
                    generation,
                    swap_seq,
                },
                ab_gains,
                has_effect,
                ab_enabled: cfg.ab.is_some(),
                wait_varispeed_retire: wait_varispeed_retire
                    .then(|| Instant::now() + VARISPEED_RETIRE_WAIT),
                wait_load,
            },
            mirror,
            waker,
        );
        swap_seq
    }

    /// Feed results to the held chain before it enters the swap queue.
    pub(super) fn calibrate_held_swap(
        &mut self,
        cals: &[Option<SideCal>; 2],
        mirror: &SharedMirror,
        waker: Option<&DriverWaker>,
    ) {
        if let Some(p) = &mut self.publication.deferred
            && p.wait_load.is_some()
        {
            for c in cals.iter().flatten().filter(|c| !c.pending) {
                p.swap
                    .chain
                    .land_load_calibration(c.info.key, c.info.required_db);
            }
            if cals.iter().flatten().all(|c| !c.pending) {
                p.wait_load = None;
                self.flush_pending_swap(mirror, waker);
            }
        }
    }

    /// Release a load hold at its deadline even if the worker is still busy.
    pub(crate) fn expire_load_hold(&mut self, mirror: &SharedMirror, waker: &DriverWaker) {
        if self
            .publication
            .load_deadline()
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            self.flush_pending_swap(mirror, Some(waker));
        }
    }

    /// Retry pushing any deferred chain swap into `swap_tx`.
    pub(crate) fn flush_pending_swap(
        &mut self,
        mirror: &SharedMirror,
        waker: Option<&DriverWaker>,
    ) -> bool {
        let Some(pub_item) = self.publication.deferred.take() else {
            self.publication
                .has_pending_swap
                .store(false, Ordering::Release);
            return false;
        };
        self.publish_or_defer(pub_item, mirror, waker)
    }
}
