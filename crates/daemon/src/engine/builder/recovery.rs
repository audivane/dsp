//! Automatic chain rebuilds after a channel or stage-overlap worker panics.
//!
//! A panicked lane poisons its chain (the audio thread plays silence for it
//! from then on). The panic counters in the chain worker pools are read here,
//! off the audio thread, on the reaper's tick: the master chain and the
//! affected follower chain are rebuilt through the ordinary build and swap
//! paths. Repeated panics on the rebuilt chain stop after
//! [`workers::PANIC_REBUILD_LIMIT`] rebuilds unless the chain played for
//! [`workers::PANIC_REBUILD_WINDOW`] without another panic, and are reported
//! in status and the log.

use super::*;

impl BuilderState {
    /// Check the worker panic counters off the audio thread and rebuild any
    /// poisoned chain. Called from the reaper thread with the builder lock
    /// held.
    pub(in crate::engine) fn recover_worker_panics(
        &mut self,
        mirror: &SharedMirror,
        waker: Option<&DriverWaker>,
    ) {
        self.recover_master_worker_panics(mirror, waker);
    }

    /// Rebuild the master chain when its worker pools caught a new lane
    /// panic.
    fn recover_master_worker_panics(&mut self, mirror: &SharedMirror, waker: Option<&DriverWaker>) {
        let panics = workers::master_worker_panics();
        let new = panics.wrapping_sub(self.master_worker_panics_seen);
        if new == 0 {
            return;
        }
        self.master_worker_panics_seen = panics;
        // A deferred publication is already the replacement chain waiting
        // on its load calibration or varispeed retirement. Rebuilding now
        // would drop it and bypass those holds.
        if self.publication.has_deferred_swap() {
            log::info!(
                "channel workers: {new} lane run(s) panicked; the pending chain will replace it"
            );
            return;
        }
        if self.master_panic_retry.stopped() {
            let msg = master_panic_stopped_message();
            log::error!("{msg}");
            mirror.set_chain_error(msg);
            return;
        }
        // A master chain only uses workers with DSP on and channel workers
        // enabled; a resample-only chain never attaches them.
        if !self.cfg.dsp_enabled
            || !self.cfg.channel_workers
            || self.awaiting_output
            || self.publication.built_resample()
        {
            return;
        }
        let Some(format) = self.out_format else {
            return;
        };
        log::warn!("channel workers: {new} lane run(s) panicked; rebuilding the master chain");
        if !self.master_panic_retry.allow(Instant::now()) {
            let msg = master_panic_stopped_message();
            log::error!("{msg}");
            mirror.set_chain_error(msg);
            return;
        }
        match self.rebuild_master_chain_after_panic(format, mirror, waker) {
            Ok(()) => log::info!("channel workers: master chain rebuilt after a worker panic"),
            Err(e) => {
                let msg = format!(
                    "channel worker panicked; cannot rebuild the master chain: {}",
                    e.message
                );
                log::error!("{msg}");
                mirror.set_chain_error(msg);
            }
        }
    }

    /// Build the current master config at the running landing and queue it
    /// like any other chain rebuild.
    fn rebuild_master_chain_after_panic(
        &mut self,
        format: SampleFormat,
        mirror: &SharedMirror,
        waker: Option<&DriverWaker>,
    ) -> Result<(), EngineError> {
        let graph_rate = self.landing.graph_rate.max(8_000);
        let build_ratio = self.publication.built_ratio();
        let period_out = self.publication.dsp_period_out();
        let cfg = self.cfg.clone();
        let planned = self
            .rate_plan
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .apply(&cfg, graph_rate);
        let built_cfg = cap_dither_bits(&planned, Some(format));
        let side = self.ab_side;
        let cal = self.load_calibration_for(&built_cfg, graph_rate, build_ratio);
        let full = self.ir_cache.capture_convolution(|cache| {
            chain_build::build_active_chain_for_period(
                &built_cfg,
                cache,
                graph_rate,
                build_ratio,
                side,
                period_out,
            )
        });
        let mut fallback_error = None;
        let ((mut chain, ab_gains, effect), convolution) = match full {
            Ok(((chain, ab_gains, effect), convolution)) => {
                ((chain, ab_gains, effect), convolution)
            }
            Err(e) => {
                let primary = format!(
                    "failed to rebuild DSP chain for ({graph_rate} Hz {build_ratio}): {}",
                    e.message
                );
                log::error!("{primary}");
                match self.ir_cache.capture_convolution(|cache| {
                    build_fallback_chain(
                        &built_cfg,
                        cache,
                        graph_rate,
                        build_ratio,
                        side,
                        period_out,
                    )
                }) {
                    Ok(((chain, ab_gains, effect, given_up), convolution)) => {
                        fallback_error = Some(format!(
                            "{primary}; playing a fallback chain instead: {given_up}"
                        ));
                        ((chain, ab_gains, effect), convolution)
                    }
                    Err(fallback) => {
                        return Err(EngineError::new(
                            RpcError::INVALID_PARAMS,
                            format!(
                                "{primary}; fallback chain also failed ({})",
                                fallback.message
                            ),
                        ));
                    }
                }
            }
        };
        self.built_convolution = Some(convolution);
        self.publication.note_dsp_period(period_out);
        chain.set_load_calibration(cal);
        if let Some(msg) = &fallback_error {
            log::warn!("{msg}");
            mirror.set_chain_error(msg.clone());
        } else {
            mirror.clear_chain_error();
        }
        let has_effect = effect || dsp_has_effect(&built_cfg, self.software_db);
        let generation = self.publication.config_generation();
        self.publish_built(
            &built_cfg,
            chain,
            build_ratio,
            ab_gains,
            has_effect,
            true,
            generation,
            mirror,
            waker,
        );
        Ok(())
    }
}

fn master_panic_stopped_message() -> String {
    format!(
        "channel worker panicked repeatedly; stopped rebuilding the master chain after {} \
         attempts (needs {} s of playback without a panic)",
        workers::PANIC_REBUILD_LIMIT,
        workers::PANIC_REBUILD_WINDOW.as_secs()
    )
}
