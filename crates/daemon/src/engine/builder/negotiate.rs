//! Answering a driver negotiation: the chain the device opens with, and the
//! fallback when it cannot be built.
use super::*;

impl BuilderState {
    /// The driver opened `device`. A rate reopen (or an acquire) of card A
    /// can finish after a config change moved the engine to card B (that
    /// change waits behind it in the driver's queue): writing the mixer now
    /// would touch B before it is reserved, and give A the digital gain
    /// planned for B. Such an open is superseded: nothing is written,
    /// built or taken, and the driver closes it without resuming.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn negotiated_on(
        &mut self,
        device: &str,
        key: Option<NegotiatedKey>,
        graph_rate: u32,
        actual_ratio: RateRatio,
        active_sink: SinkChoice,
        format: SampleFormat,
        mirror: &SharedMirror,
        ab_atomic: &AtomicU8,
        waker: Option<&DriverWaker>,
    ) -> NegotiatedChain {
        if device != self.cfg.device {
            log::info!(
                "engine: the open of {device} is superseded (the config is on {}); not taking it",
                self.cfg.device
            );
            return NegotiatedChain {
                generation: self.config_generation,
                superseded: true,
                ..NegotiatedChain::default()
            };
        }
        // Only an open the engine takes describes what is open now.
        if let Some(key) = key {
            self.negotiated_key = Some(key);
        }
        self.apply_negotiated(
            graph_rate,
            actual_ratio,
            active_sink,
            format,
            mirror,
            ab_atomic,
            waker,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn apply_negotiated(
        &mut self,
        graph_rate: u32,
        actual_ratio: RateRatio,
        active_sink: SinkChoice,
        format: SampleFormat,
        mirror: &SharedMirror,
        ab_atomic: &AtomicU8,
        waker: Option<&DriverWaker>,
    ) -> NegotiatedChain {
        // A new negotiation builds its own chain: an edit's request from
        // before it is void, and no crossfade carries an outgoing chain over
        // a reopen.
        self.negotiation_seq += 1;
        self.pending_resample = None;
        self.in_flight_cfgs.clear();
        let rate_changed = self.last_rate != graph_rate;
        let format_changed = self.out_format != Some(format);
        self.out_format = Some(format);
        self.dac_bits.store(format.bits(), Ordering::Relaxed);
        let cfg_stale =
            self.built_generation != self.config_generation || self.pending_publication.is_some();
        if self
            .pending_publication
            .as_ref()
            .is_some_and(|p| p.wait_load.is_some())
        {
            self.pending_publication = None;
            mirror.requested_swap_seq.store(0, Ordering::Release);
            mirror
                .load_calibration_held_generation
                .store(0, Ordering::Release);
        }
        self.last_rate = graph_rate;
        self.last_ratio = actual_ratio;
        // Varispeed: a stage for the rate the graph runs at now, built here
        // (off the RT thread) and queued before the driver resumes.
        let budget = crate::control::config::check_stage_budget_for(
            &self.cfg,
            None,
            Some(format),
            graph_rate,
            actual_ratio,
            self.varispeed.keep_pitch(),
        );
        if let Err(e) = self.varispeed.on_rate(graph_rate, budget) {
            log::warn!("varispeed: off at {graph_rate} Hz: {e}");
        }
        mirror.set_varispeed_error(self.varispeed.last_error.clone());
        // The chain is built for the format just negotiated: dither never
        // targets more bits than the DAC format carries.
        // The per-rate plan's upsampler at this rate, if any: an over-budget
        // rate never builds the requested one.
        let (substitute, planned) = {
            let plan = self.rate_plan.lock().unwrap_or_else(|e| e.into_inner());
            (
                plan.substitute(&self.cfg, graph_rate).cloned(),
                plan.apply(&self.cfg, graph_rate),
            )
        };
        if substitute.is_some() {
            log::info!(
                "{graph_rate} Hz: building the per-rate fallback upsampler in place of the \
                 requested one (over the CPU budget at this rate)"
            );
        }
        let cfg_clone = cap_dither_bits(&planned, Some(format));
        self.built_substitute = substitute;
        let cur_side = self.ab_side;
        let cfg_gen = self.config_generation;
        ab_atomic.store(side_to_u8(cur_side), Ordering::Release);

        // Every open/reopen/acquire and device change: the DAC's switch is
        // read for status (the engine never writes the mixer).
        self.opened(mirror, waker);
        let software_db = self.software_db;

        self.prewarm_bypass_designs(&cfg_clone);
        if plays_resample_only(&cfg_clone, Some(active_sink), actual_ratio) {
            return self.negotiated_resample_only(
                &cfg_clone,
                graph_rate,
                actual_ratio,
                mirror,
                waker,
            );
        }

        let build_ratio = if active_sink == SinkChoice::Direct {
            if !rate_changed && !format_changed && !cfg_stale && !self.last_built_resample {
                // Direct only temporarily holds ALSA at 1x and no config or rate
                // change occurred; keep the warm DSP chain untouched.
                return NegotiatedChain {
                    generation: cfg_gen,
                    ..NegotiatedChain::default()
                };
            }
            // Where a switch to the DSP sink would land, from what this open
            // found, as for an edit while Direct plays.
            warm_dsp_ratio(&cfg_clone, graph_rate, self.negotiated_key.as_ref())
        } else {
            actual_ratio
        };

        log::debug!(
            "engine on_negotiated: gen={cfg_gen} rate={graph_rate} actual_ratio={actual_ratio} build_ratio={build_ratio} sink={active_sink:?} cfg_stale={cfg_stale}"
        );

        let gate_seq = |swap_seq: u64| (active_sink != SinkChoice::Direct).then_some(swap_seq);

        // A landing without an edit (startup, a rate change) is never
        // refused nor held for timing: a floor-bound circuit too slow here
        // plays as set, and status warns once its timing says so.
        mirror
            .circuit_floor
            .note(&cfg_clone, build_ratio.output_rate(graph_rate), graph_rate);

        // Each Harmonics side calibrated for the load in use.
        let cal = self.load_calibration_for(&cfg_clone, graph_rate, build_ratio);
        match self.ir_cache.capture_convolution(|cache| {
            build_active_chain(&cfg_clone, cache, graph_rate, build_ratio, cur_side)
        }) {
            Ok(((mut chain, ab_gains, chain_effect), convolution)) => {
                self.built_convolution = Some(convolution);
                chain.set_load_calibration(cal);
                mirror.clear_chain_error();
                let has_effect = chain_effect || dsp_has_effect(&cfg_clone, software_db);
                let swap_seq = self.publish_built(
                    &cfg_clone,
                    chain,
                    build_ratio,
                    ab_gains,
                    has_effect,
                    false,
                    cfg_gen,
                    mirror,
                    waker,
                );
                NegotiatedChain {
                    required_chain_seq: gate_seq(swap_seq),
                    error: None,
                    fatal: false,
                    generation: cfg_gen,
                    superseded: false,
                    bypass_unbuildable: false,
                    bypass_pending: false,
                    bypass_epoch: 0,
                }
            }
            Err(e) => {
                self.built_convolution = None;
                let primary =
                    format!("failed to rebuild DSP chain for ({graph_rate} Hz {build_ratio}): {e}");
                log::error!("{primary}");
                // A chain the resume gate can never see must not strand
                // playback in `Switching` and must not silently let a stale
                // chain play. Rebuild the requested chain with the failing
                // stage disabled so the negotiated ratio is still covered;
                // the failure is reported in status and to acquire waiters.
                match build_fallback_chain(
                    &cfg_clone,
                    &mut self.ir_cache,
                    graph_rate,
                    build_ratio,
                    cur_side,
                ) {
                    Ok((mut chain, ab_gains, chain_effect, given_up)) => {
                        chain.set_load_calibration(cal);
                        let has_effect = chain_effect || dsp_has_effect(&cfg_clone, software_db);
                        let swap_seq = self.publish_built(
                            &cfg_clone,
                            chain,
                            build_ratio,
                            ab_gains,
                            has_effect,
                            false,
                            cfg_gen,
                            mirror,
                            waker,
                        );
                        let msg =
                            format!("{primary}; playing a fallback chain instead: {given_up}");
                        log::warn!("{msg}");
                        mirror.set_chain_error(msg.clone());
                        NegotiatedChain {
                            required_chain_seq: gate_seq(swap_seq),
                            error: Some(msg),
                            fatal: false,
                            generation: cfg_gen,
                            superseded: false,
                            bypass_unbuildable: false,
                            bypass_pending: false,
                            bypass_epoch: 0,
                        }
                    }
                    Err(fallback) => {
                        let msg = format!("{primary}; fallback chain also failed ({fallback})");
                        log::error!("{msg}");
                        mirror.set_chain_error(msg.clone());
                        NegotiatedChain {
                            required_chain_seq: None,
                            error: Some(msg),
                            fatal: true,
                            generation: cfg_gen,
                            superseded: false,
                            bypass_unbuildable: false,
                            bypass_pending: false,
                            bypass_epoch: 0,
                        }
                    }
                }
            }
        }
    }
}
