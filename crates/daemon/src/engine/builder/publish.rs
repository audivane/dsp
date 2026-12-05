//! Publishing chains to the RT thread: swap sequencing, deferral on a full
//! queue and the metadata that follows a published chain.
use super::*;

impl BuilderState {
    pub(crate) fn alloc_swap_seq(&mut self) -> u64 {
        self.next_swap_seq = self.next_swap_seq.saturating_add(1);
        self.next_swap_seq
    }

    pub(crate) fn push_cmd(
        &mut self,
        cmd: RtDspCmd,
        driver: Option<&EngineDriverHandle>,
    ) -> Result<(), EngineError> {
        let mut pending = Some(cmd);
        let deadline = Instant::now() + Duration::from_millis(200);
        loop {
            let Some(c) = pending.take() else {
                return Ok(());
            };
            match self.cmd_tx.push(c) {
                Ok(()) => {
                    if let Some(d) = driver {
                        d.wake_rt();
                    }
                    return Ok(());
                }
                Err(rtrb::PushError::Full(returned)) => {
                    if Instant::now() >= deadline {
                        return Err(EngineError::new(
                            RpcError::INTERNAL,
                            "DSP command queue full",
                        ));
                    }
                    pending = Some(returned);
                    if let Some(d) = driver {
                        d.wake_rt();
                    }
                    thread::sleep(Duration::from_millis(1));
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn commit_published(
        &mut self,
        built_generation: u64,
        ab_gains: Option<AbGains>,
        has_effect: bool,
        ab_enabled: bool,
        mirror: &SharedMirror,
    ) {
        self.built_generation = built_generation;
        mirror
            .load_calibration_held_generation
            .store(0, Ordering::Release);
        self.ab_gains = ab_gains;
        mirror.dsp_has_effect.store(has_effect, Ordering::Release);
        // A/B selection is independent engine state (`self.ab_side`), never
        // publication metadata: a deferred publication must not restore the
        // side that happened to be selected when the chain was built.
        mirror.set_ab(ab_enabled, self.ab_side, self.shown_ab_gains(ab_gains));
    }

    /// Push `pub_item` into `swap_tx`: `built_generation` and mirror
    /// metadata advance only once the queue accepts the chain, else the swap
    /// waits in `pending_publication` for the reaper.
    ///
    /// The latest A/B selection is applied just before the push (and on each
    /// retry), so a selection made while the swap waits is not undone when it
    /// is installed.
    pub(crate) fn publish_or_defer(
        &mut self,
        mut pub_item: PendingPublication,
        mirror: &SharedMirror,
        waker: Option<&DriverWaker>,
    ) -> bool {
        if let Some(deadline) = pub_item.wait_load {
            if Instant::now() < deadline {
                self.pending_publication = Some(pub_item);
                return false;
            }
            // The path takes its own result if it lands after publication.
            pub_item.wait_load = None;
        }
        if let Some(deadline) = pub_item.wait_varispeed_retire
            && !self.varispeed_retired()
        {
            if Instant::now() < deadline {
                self.pending_publication = Some(pub_item);
                self.has_pending_swap.store(true, Ordering::Release);
                if let Some(w) = waker {
                    w.wake_rt();
                }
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
        match self.swap_tx.push(pub_item.swap) {
            Ok(()) => {
                self.commit_published(
                    pub_item.built_generation,
                    pub_item.ab_gains,
                    pub_item.has_effect,
                    pub_item.ab_enabled,
                    mirror,
                );
                self.pending_publication = None;
                self.has_pending_swap.store(false, Ordering::Release);
                if let Some(w) = waker {
                    w.wake_rt();
                }
                true
            }
            Err(rtrb::PushError::Full(returned)) => {
                self.pending_publication = Some(PendingPublication {
                    swap: returned,
                    ..pub_item
                });
                self.has_pending_swap.store(true, Ordering::Release);
                if let Some(w) = waker {
                    w.wake_rt();
                }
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
        let swap_seq = self.alloc_swap_seq();
        mirror.requested_swap_seq.store(swap_seq, Ordering::Release);
        // Every chain of the main output reaches the audio thread here.
        let mut chain = chain;
        workers::attach(&mut chain, cfg);
        self.pending_publication = None;
        self.has_pending_swap.store(false, Ordering::Release);
        // Recorded now, not when the RT queue accepts it: a deferred chain
        // is still the one the next edit must match.
        self.last_dsp_ratio = build_ratio;
        self.last_built_resample = chain.is_resample();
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
                built_generation: generation,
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

    /// Release a load hold at its deadline even if the worker is still busy.
    pub(crate) fn expire_load_hold(&mut self, mirror: &SharedMirror, waker: &DriverWaker) {
        if self
            .pending_publication
            .as_ref()
            .and_then(|p| p.wait_load)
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
        let Some(pub_item) = self.pending_publication.take() else {
            self.has_pending_swap.store(false, Ordering::Release);
            return false;
        };
        self.publish_or_defer(pub_item, mirror, waker)
    }
}
