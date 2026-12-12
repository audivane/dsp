//! Construction of an edited DSP chain for an already open output.

use super::*;
use crate::api::RatePlan;
use audivane_io_core::driver::EngineDriverSnapshot;

#[derive(PartialEq)]
struct Landing {
    negotiation: u64,
    output_request: u64,
    format: SampleFormat,
    key: NegotiatedKey,
    driver_key: Option<NegotiatedKey>,
    driver_session: u64,
    driver_state: EngineState,
    sink: Option<SinkChoice>,
    graph_rate: u32,
    ratio: RateRatio,
    hold_seq: u64,
    rt_overloads: u64,
    rt_overload_generation: u64,
}

impl Landing {
    fn capture(st: &BuilderState, driver: &EngineDriverSnapshot) -> Option<Self> {
        let format = st.out_format?;
        let key = st.landing.key?;
        let graph_rate = st.landing.graph_rate;
        let ratio = st.landing.ratio;
        if st.awaiting_output
            || !matches!(driver.state, EngineState::Ready | EngineState::Playing)
            || driver.active_sink == Some(SinkChoice::Direct)
            || driver.waiting_for_device
            || driver.graph_rate != graph_rate
            || driver.output_rate != ratio.output_rate(graph_rate)?
            || driver.ratio != ratio
            || driver.format != Some(format)
            || st.publication.built_ratio() != ratio
            || st.publication.built_resample()
        {
            return None;
        }
        Some(Self {
            negotiation: st.negotiation_seq,
            output_request: st.output_request,
            format,
            key,
            driver_key: driver.open_key,
            driver_session: driver.playback_session,
            driver_state: driver.state,
            sink: driver.active_sink,
            graph_rate,
            ratio,
            hold_seq: st.varispeed_hold_seq,
            rt_overloads: driver.gaps.rt_overloads,
            rt_overload_generation: driver.gaps.rt_overload_generation,
        })
    }
}

pub(in crate::engine) struct ChainBuild {
    cfg: EngineConfig,
    revision: u64,
    landing: Landing,
    old_plan: RatePlan,
    old_substitute: Option<UpsamplerConfig>,
    cache: IrCache,
    plan: ApplyPlan,
}

impl ChainBuild {
    pub(in crate::engine) fn capture(
        st: &BuilderState,
        cfg: &EngineConfig,
        driver: &EngineDriverSnapshot,
    ) -> Option<Self> {
        if !st.cfg.dsp_enabled || !cfg.dsp_enabled || st.cfg.varispeed != cfg.varispeed {
            return None;
        }
        let landing = Landing::capture(st, driver)?;
        if st.can_ramp_ab_offset(cfg) {
            return None;
        }
        let current_rate = landing.graph_rate;
        let target_ratio = landing.ratio;
        let plan = ApplyPlan {
            current_rate,
            period_out: landing.key.period_out,
            old_cfg: st.cfg.clone(),
            force_reopen: false,
            defer_build: false,
            next_side: st.next_ab_side(cfg),
            prev_gen: 0,
            next_gen: 0,
            resample_kept: false,
            target_ratio,
            running: target_ratio,
            volume_only: false,
            reload_calibration: false,
            master_ir_changed: false,
            level_offset: None,
            wanted_key: None,
            resample_key: None,
            resample_design: None,
            built: None,
            varispeed_changed: false,
            negotiated: true,
            playing_dsp: driver.state == EngineState::Playing
                && landing.sink == Some(SinkChoice::Dsp),
            conv_warnings: Vec::new(),
            follower_builds: Some(st.followers.capture_builds(cfg)),
            hold_ended: false,
        };
        Some(Self {
            cfg: cfg.clone(),
            revision: st.publication.structural_generation,
            landing,
            old_plan: st
                .rate_plan
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone(),
            old_substitute: st.built_substitute.clone(),
            cache: st.ir_cache.for_edit(),
            plan,
        })
    }

    pub(in crate::engine) fn build(&mut self, rate_plan: &RatePlan) -> Result<bool, EngineError> {
        let landing = &self.landing;
        let key = landing.key.in_session(landing.driver_session);
        let cfg = &self.cfg;
        if diff_requires_reopen(
            &self.plan.old_cfg,
            cfg,
            landing.graph_rate,
            Some(&key),
            landing.ratio,
            landing.sink,
            false,
        ) || (self.plan.old_cfg == *cfg
            && rate_plan.substitute(cfg, landing.graph_rate) == self.old_substitute.as_ref())
        {
            return Ok(false);
        }
        self.plan.conv_warnings = validate_engine_config(cfg, &mut self.cache, landing.graph_rate)?;
        if let Some(rate) = landing.ratio.output_rate(landing.graph_rate) {
            super::super::super::floor::admit_edit(&self.plan.old_cfg, Some(rate), cfg, rate)
                .map_err(|e| EngineError::new(RpcError::INVALID_PARAMS, e))?;
        }
        if follower_paths_differ(&self.plan.old_cfg, cfg)
            && let Some(builds) = &self.plan.follower_builds
        {
            builds
                .validate_fixed_circuits()
                .map_err(|e| EngineError::new(RpcError::INVALID_PARAMS, e))?;
        }

        #[cfg(test)]
        build_pause::pause();
        let planned = rate_plan.apply(cfg, landing.graph_rate);
        self.plan.built = Some(BuiltEdit::dsp(
            &planned,
            &mut self.cache,
            Some(landing.format),
            &self.plan,
        )?);
        if let Some(builds) = &mut self.plan.follower_builds {
            builds.build(&self.old_plan, rate_plan);
        }
        Ok(true)
    }

    pub(in crate::engine) fn driver_config(&self) -> EngineDriverConfig {
        to_driver_config(&self.cfg)
    }

    pub(in crate::engine) fn check_snapshot(
        &self,
        st: &BuilderState,
        driver: &EngineDriverSnapshot,
    ) -> Result<(), EngineError> {
        if st.publication.structural_generation != self.revision
            || st.cfg.varispeed != self.plan.old_cfg.varispeed
            || Landing::capture(st, driver).as_ref() != Some(&self.landing)
            || *st.rate_plan.lock().unwrap_or_else(|e| e.into_inner()) != self.old_plan
            || self
                .plan
                .follower_builds
                .as_ref()
                .is_some_and(|builds| !st.followers.builds_still_fit(builds))
        {
            return Err(EngineError::new(
                RpcError::STALE_REVISION,
                "the DSP configuration or playback changed during the filter build; retry the edit",
            ));
        }
        Ok(())
    }

    pub(in crate::engine) fn check_commit(
        &mut self,
        st: &mut BuilderState,
        cfg: &EngineConfig,
        driver: &EngineDriverSnapshot,
    ) -> Result<(), EngineError> {
        self.check_snapshot(st, driver)?;
        self.plan.old_cfg = st.cfg.clone();
        self.plan.prev_gen = st.publication.config_generation();
        self.plan.next_gen = self.plan.prev_gen.saturating_add(1);
        self.plan.next_side = st.next_ab_side(cfg);
        st.apply_check_budget(cfg, &self.plan)
    }

    pub(in crate::engine) fn publish(
        &mut self,
        st: &mut BuilderState,
        cfg: &EngineConfig,
        rate_plan: &RatePlan,
        mirror: &SharedMirror,
        driver: Option<&PlatformDriver>,
    ) {
        let built = self.plan.built.as_mut().expect("built DSP chain");
        built
            .chain
            .set_harmonics_master_volume(volume::target_db(&cfg.volume));
        // A same-landing edit neither toggles DSP nor sends a separate A/B
        // offset command. From here the existing swap path handles all queue
        // backpressure, prices the actual handoff, and syncs the live controls.
        // The followers already built against this plan. Apply their
        // slots once, with the new master config.
        *st.rate_plan.lock().unwrap_or_else(|e| e.into_inner()) = rate_plan.clone();
        st.built_substitute = rate_plan.substitute(cfg, self.landing.graph_rate).cloned();
        std::mem::swap(&mut st.ir_cache, &mut self.cache);
        st.apply_accepted(cfg, &mut self.plan, mirror, driver)
            .expect("same-landing publication has no fallible RT commands");
    }
}

#[cfg(test)]
pub(in crate::engine) mod build_pause {
    use std::{cell::RefCell, sync::mpsc, time::Duration};

    thread_local! {
        static GATE: RefCell<Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>> =
            const { RefCell::new(None) };
    }

    pub(in crate::engine) fn install(ready: mpsc::Sender<()>, release: mpsc::Receiver<()>) {
        GATE.with_borrow_mut(|gate| *gate = Some((ready, release)));
    }

    pub(super) fn pause() {
        if let Some((ready, release)) = GATE.with_borrow_mut(Option::take) {
            ready.send(()).unwrap();
            release.recv_timeout(Duration::from_secs(15)).unwrap();
        }
    }
}
