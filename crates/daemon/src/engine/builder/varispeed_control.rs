//! Varispeed control from the host side, and the in-flight chain records the
//! static budget is checked against.
use super::*;

impl BuilderState {
    /// True when the RT thread has finished retiring any varispeed stage and
    /// no host install/retirement is still waiting for queue space.
    pub(crate) fn varispeed_retired(&self) -> bool {
        let applied = self.varispeed_applied.snapshot();
        applied.phase == 0 && applied.stage_rate == 0 && !self.varispeed.pending()
    }

    /// Drop in-flight chain records that the RT processor's atomic swap state
    /// proves are completely promoted past and no longer crossfading.
    pub(crate) fn prune_in_flight(&mut self) {
        let word = self.swap_state.load(Ordering::Acquire);
        let active_gen = word >> 1;
        let rt_in_flight = (word & 1) != 0;
        let any_pending = rt_in_flight || self.pending_publication.is_some();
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
        if let Some(p) = &self.pending_publication {
            let superseded = p.built_generation;
            for (replaced_by, _) in &mut self.in_flight_cfgs {
                if *replaced_by == superseded {
                    *replaced_by = swap_gen;
                }
            }
            return;
        }
        self.in_flight_cfgs.push((swap_gen, prev_cfg));
    }

    /// Check varispeed's static budget for `cfg` alongside `extra_outgoing`
    /// and every chain still running or crossfading on the RT thread.
    pub(crate) fn check_varispeed_budget_in_flight(
        &mut self,
        cfg: &EngineConfig,
        extra_outgoing: Option<&EngineConfig>,
        graph_rate: u32,
        ratio: RateRatio,
    ) -> Result<(), String> {
        let keep_pitch = self.varispeed.keep_pitch();
        self.check_stage_budget_in_flight(cfg, extra_outgoing, graph_rate, ratio, keep_pitch)
    }

    /// [`Self::check_varispeed_budget_in_flight`] for the stage kind
    /// `keep_pitch` asks for.
    pub(crate) fn check_stage_budget_in_flight(
        &mut self,
        cfg: &EngineConfig,
        extra_outgoing: Option<&EngineConfig>,
        graph_rate: u32,
        ratio: RateRatio,
        keep_pitch: bool,
    ) -> Result<(), String> {
        self.prune_in_flight();
        crate::control::config::check_stage_budget_for(
            cfg,
            extra_outgoing,
            self.out_format,
            graph_rate,
            ratio,
            keep_pitch,
        )?;
        for (_, prev) in &self.in_flight_cfgs {
            crate::control::config::check_stage_budget_for(
                cfg,
                Some(prev),
                self.out_format,
                graph_rate,
                ratio,
                keep_pitch,
            )?;
        }
        Ok(())
    }

    /// Hand the host varispeed's request and its stage kind: Keep pitch
    /// first when enabling (a running stage is replaced by the other kind
    /// under a fade, prime and fade), last when disabling (nothing is
    /// built for a stage on its way out). The budget is the caller's.
    pub(crate) fn apply_varispeed_host(
        &mut self,
        enabled: bool,
        keep_pitch: bool,
        rate: u32,
    ) -> Result<(), String> {
        let vs = &mut self.varispeed;
        let (first, second) = if enabled {
            let kp = vs.set_keep_pitch(keep_pitch, rate, Ok(()));
            (kp, vs.set_enabled(true, rate, Ok(())))
        } else {
            let en = vs.set_enabled(false, rate, Ok(()));
            (en, vs.set_keep_pitch(keep_pitch, rate, Ok(())))
        };
        // A full queue is kept pending for the reaper: the other error wins.
        match (first, second) {
            (Err(e), _) if e != varispeed::VarispeedHost::QUEUE_FULL_ERR => Err(e),
            (_, Err(e)) => Err(e),
            (r, Ok(())) => r,
        }
    }

    /// Live varispeed control without rebuilding the DSP chains. Bounds and the
    /// static budget (including every chain still playing or crossfading) are
    /// checked before the host or RT stage is touched, so a rejected request
    /// never retires an accepted stage. RT queue backpressure is deferred to the
    /// reaper (`reconcile_varispeed`), as in `apply_config`.
    #[cfg(test)]
    pub(crate) fn set_varispeed(
        &mut self,
        enabled: bool,
        speed: f64,
        ramp_ms: f64,
        mirror: &SharedMirror,
        waker: Option<&DriverWaker>,
    ) -> Result<(), EngineError> {
        let keep_pitch = self.varispeed.keep_pitch();
        self.set_varispeed_cfg(
            audivane_protocol::ipc::VarispeedConfig {
                enabled,
                speed,
                ramp_ms,
                keep_pitch,
            },
            mirror,
            waker,
        )
    }

    /// [`Self::set_varispeed`] with Keep pitch: the stage kind
    /// `vs_cfg.keep_pitch` asks for must fit the static budget at the
    /// running rate while varispeed is on (the stretch does not at 176.4
    /// kHz and above), or nothing changes.
    pub(crate) fn set_varispeed_cfg(
        &mut self,
        vs_cfg: audivane_protocol::ipc::VarispeedConfig,
        mirror: &SharedMirror,
        waker: Option<&DriverWaker>,
    ) -> Result<(), EngineError> {
        let audivane_protocol::ipc::VarispeedConfig {
            enabled,
            speed,
            keep_pitch,
            ..
        } = vs_cfg;
        crate::control::config::validate_varispeed(&vs_cfg)
            .map_err(|e| EngineError::new(RpcError::INVALID_PARAMS, e))?;
        let (rate, ratio) = (self.last_rate, self.last_ratio);
        if enabled {
            let cfg_now = self.cfg.clone();
            self.check_stage_budget_in_flight(&cfg_now, None, rate, ratio, keep_pitch)
                .map_err(|e| EngineError::new(RpcError::INVALID_PARAMS, e))?;
        }
        let res = self.apply_varispeed_host(enabled, keep_pitch, rate);
        mirror.set_varispeed_error(self.varispeed.last_error.clone());
        mirror.set_varispeed_keep_pitch(self.varispeed.keep_pitch());
        match res {
            Ok(()) => {}
            Err(e) if e == varispeed::VarispeedHost::QUEUE_FULL_ERR => {
                // `VarispeedHost` kept the install/retirement pending for the
                // reaper; accept the request so config/status stay consistent
                // with what reconciliation will deliver.
                log::debug!("varispeed: RT queue full, deferred to reaper: {e}");
                if let Some(w) = waker {
                    w.wake_rt();
                }
            }
            Err(e) => return Err(EngineError::new(RpcError::INVALID_PARAMS, e)),
        }
        self.cfg.varispeed = vs_cfg;
        self.varispeed_speed = speed;
        self.varispeed_requests += 1;
        mirror.set_varispeed_request(enabled, speed);
        Ok(())
    }

    /// The reaper's tick: varispeed work the RT queue refused (a full
    /// queue) goes out again until it is taken.
    pub(crate) fn reconcile_varispeed(&mut self, mirror: &SharedMirror) {
        if !self.varispeed.pending() {
            return;
        }
        let cfg_now = self.cfg.clone();
        let (rate, ratio) = (self.last_rate, self.last_ratio);
        let budget = self.check_varispeed_budget_in_flight(&cfg_now, None, rate, ratio);
        if let Err(e) = self.varispeed.reconcile(rate, budget) {
            log::debug!("varispeed: queued work not taken yet: {e}");
        }
        mirror.set_varispeed_error(self.varispeed.last_error.clone());
    }
}
