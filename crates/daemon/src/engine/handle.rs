//! The engine handle: the control-plane trait, varispeed status, the followers
//! and shutdown (start-up is in `start`).

mod start;

use super::*;

/// Seed the initial per-rate plan before the first chain is built at start-up.
/// Skips the CPU benchmark when DSP or the upsampler is off.
fn seed_rate_plan(cfg: &EngineConfig) -> crate::api::RatePlan {
    if !cfg.dsp_enabled
        || matches!(
            cfg.chain.upsampler.target,
            audivane_protocol::RateTarget::Off
        )
    {
        return crate::api::RatePlan::default();
    }
    crate::control::cpu_budget::plan_rates(
        Some(crate::control::cpu_budget::machine()),
        cfg,
        None,
        None,
        &[],
    )
    .0
}

pub struct RealEngine {
    builder: Arc<Mutex<BuilderState>>,
    /// Handed to the control plane once ([`Engine::take_sink_volume_requests`]).
    sink_requests: Mutex<Option<std::sync::mpsc::Receiver<SinkVolumeRequest>>>,
    mirror: Arc<SharedMirror>,
    meters: Arc<MeterBank>,
    spectrum: Mutex<Option<SpectrumWorker>>,
    harmonics_live: Mutex<Option<harmonics_live::HarmonicsLiveWorker>>,
    chain_generation: Arc<AtomicU64>,
    fractional_rungs: Arc<std::sync::atomic::AtomicU32>,
    driver: PlatformDriver,
    device_name: Mutex<String>,
    reaper_stop: Arc<AtomicBool>,
    reaper_paused: Arc<AtomicBool>,
    rt_drain_paused: Arc<AtomicBool>,
    reaper_thread: Mutex<Option<JoinHandle<()>>>,
    /// What the varispeed stage applies (the RT thread publishes it).
    varispeed_applied: Arc<varispeed::VarispeedApplied>,
    /// The master's measurement slot (`measure_play`).
    measure_slot: Arc<measure::MeasureSlot>,
    measure_revision: Arc<measure::Revision>,
    /// Old measurement jobs an audio thread had not handed back when their
    /// run ended: the reaper drops each once it has.
    measure_retired: Arc<Mutex<Vec<Arc<measure::MeasureJob>>>>,
}

/// Varispeed status for the control plane: the applied state, the driver's
/// scheduling, `rt_load_max`, and why the last stage build was refused.
#[derive(Clone, Debug, PartialEq)]
pub struct VarispeedStatus {
    pub applied: varispeed::VarispeedAppliedSnapshot,
    pub driver: audivane_io_core::varispeed_rt::VarispeedDriverSnapshot,
    pub rt_load_max: f64,
    pub error: Option<String>,
}

/// Turn the RT applied state, the driver's scheduler snapshot and the
/// host-accepted request into the protocol's
/// [`audivane_protocol::ipc::VarispeedStatus`].
///
/// `requested` and `enabled` come from the host-accepted request, so idle,
/// Direct, DSP-off and underfeed/overload holds never overwrite what the caller
/// asked for; `active`, `speed` and `target` come strictly from the RT-applied
/// state (`1.0` while inactive).
fn build_varispeed_status(
    applied: varispeed::VarispeedAppliedSnapshot,
    driver: audivane_io_core::varispeed_rt::VarispeedDriverSnapshot,
    host_enabled: bool,
    host_requested: f64,
    error: Option<String>,
) -> audivane_protocol::ipc::VarispeedStatus {
    use audivane_io_core::varispeed_rt::VarispeedHold;
    use audivane_io_core::varispeed_sched::{CapReason, HeldReason};
    use audivane_protocol::ipc::{
        VARISPEED_MAX_SPEED, VarispeedCapReason, VarispeedHeldReason, VarispeedOverloadHold,
        VarispeedStatus as WireVarispeedStatus,
    };

    let active = applied.active;
    let speed = if active { applied.speed } else { 1.0 };
    let target = if active { applied.target } else { 1.0 };
    let requested = if host_requested.is_finite() && host_requested > 0.0 {
        host_requested
    } else {
        1.0
    };
    let speed_limit = if active && applied.speed_limit > 0.0 {
        applied.speed_limit
    } else if driver.cap > 0.0 {
        driver.cap
    } else if applied.speed_limit > 0.0 {
        applied.speed_limit
    } else {
        VARISPEED_MAX_SPEED
    };
    let cap_reason = driver.cap_reason.map(|r| match r {
        CapReason::PeriodQuantum => VarispeedCapReason::PeriodQuantum,
        CapReason::QuantumTooSmall => VarispeedCapReason::QuantumTooSmall,
        CapReason::RingSize => VarispeedCapReason::RingSize,
    });
    let held = driver.held.map(|r| match r {
        HeldReason::Underfeed => VarispeedHeldReason::Underfeed,
    });
    let overload_hold = match driver.overload_hold {
        VarispeedHold::None => VarispeedOverloadHold::None,
        VarispeedHold::Budget => VarispeedOverloadHold::Budget,
        VarispeedHold::Unity => VarispeedOverloadHold::Unity,
        VarispeedHold::Off => VarispeedOverloadHold::Off,
    };
    WireVarispeedStatus {
        enabled: host_enabled,
        keep_pitch: false,
        active,
        speed,
        target,
        requested,
        speed_limit,
        cap_reason,
        ramping: active && applied.ramping,
        fading: active && applied.fading,
        latency_frames: if active { applied.latency_frames } else { 0.0 },
        latency_exact: !active || applied.latency_exact,
        held,
        overload_hold,
        underfeed_events: driver.underfeed_events,
        underfeed_frames: driver.underfeed_frames,
        short_cycles: driver.short_cycles,
        gap_fades: applied.gap_fades,
        error,
    }
}

impl RealEngine {
    /// Enable or disable the varispeed stage at `speed` (0.5 to 2), ramping
    /// over at least `ramp_ms` (0 to 10 000; the envelope sets the shortest).
    /// Enabling builds a stage for the running graph rate (later rates get
    /// theirs at each negotiation) and is refused when the static budget does
    /// not allow it. The speed applies at the next DAC wakeup, within the cap
    /// the negotiated period and quantum sustain. Varispeed runs on the DSP
    /// sink with DSP on only; Direct and DSP off stay bit-perfect.
    ///
    /// With `keep_pitch` the stage is the key-locked stretch (tempo only):
    /// toggling while varispeed plays fades the stage out, starts the other
    /// kind and fades in (one gap, the new stage's delay), and followers
    /// re-sync. Refused where the stretch does not fit the static budget
    /// (176.4 kHz graph rates and above).
    #[doc(hidden)]
    pub fn set_varispeed(
        &self,
        cfg: audivane_protocol::ipc::VarispeedConfig,
    ) -> Result<(), EngineError> {
        {
            let mut st = self.builder.lock().map_err(|_| {
                EngineError::new(RpcError::INTERNAL, "engine builder lock poisoned")
            })?;
            let waker = self.driver.waker();
            st.set_varispeed_cfg(cfg, &self.mirror, Some(&waker))?;
        }
        self.driver.set_varispeed_speed(cfg.speed, cfg.ramp_ms);
        self.driver.waker().wake_rt();
        Ok(())
    }

    /// Varispeed's status ([`VarispeedStatus`]).
    #[doc(hidden)]
    pub fn varispeed_status(&self) -> VarispeedStatus {
        let snap = self.driver.snapshot();
        VarispeedStatus {
            applied: self.varispeed_applied.snapshot(),
            driver: snap.varispeed,
            rt_load_max: snap.rt_load_max,
            error: self
                .builder
                .lock()
                .ok()
                .and_then(|st| st.varispeed.last_error.clone()),
        }
    }

    /// Multi-device (internal; not in the protocol yet): play the master's
    /// source on `device` too, in sync, with its own chain built from the
    /// master's config. At most three, never the master's device.
    #[doc(hidden)]
    pub fn add_follower(
        &self,
        device: &str,
        opts: follower::FollowerOptions,
    ) -> Result<(), EngineError> {
        let mut st = self
            .builder
            .lock()
            .map_err(|_| EngineError::new(RpcError::INTERNAL, "engine builder lock poisoned"))?;
        let st = &mut *st;
        let master = st.cfg.device.clone();
        st.followers
            .add(&mut st.tee, device, &master, &st.cfg, opts)
            .map_err(|e| EngineError::new(RpcError::INVALID_PARAMS, e))
    }

    /// Stop the follower on `device` (and the master's alignment with the
    /// last one).
    #[doc(hidden)]
    pub fn remove_follower(&self, device: &str) -> Result<(), EngineError> {
        let mut st = self
            .builder
            .lock()
            .map_err(|_| EngineError::new(RpcError::INTERNAL, "engine builder lock poisoned"))?;
        let st = &mut *st;
        st.followers
            .remove(&mut st.tee, device)
            .map_err(|e| EngineError::new(RpcError::INTERNAL, e))?;
        if st.followers.is_empty() {
            st.align.reset();
        }
        Ok(())
    }

    /// A follower's trim (ms, ±50), volume (dB) and whether it may be heard.
    #[doc(hidden)]
    pub fn set_follower(
        &self,
        device: &str,
        trim_ms: Option<f64>,
        volume_db: Option<f64>,
        enabled: Option<bool>,
    ) -> Result<(), EngineError> {
        let st = self
            .builder
            .lock()
            .map_err(|_| EngineError::new(RpcError::INTERNAL, "engine builder lock poisoned"))?;
        let c = st.followers.controls(device).ok_or_else(|| {
            EngineError::new(
                RpcError::INVALID_PARAMS,
                format!("{device}: not a follower"),
            )
        })?;
        if let Some(t) = trim_ms {
            if !t.is_finite() || t.abs() > follower::MAX_TRIM_MS {
                return Err(EngineError::new(
                    RpcError::INVALID_PARAMS,
                    format!("trim {t} ms outside ±{}", follower::MAX_TRIM_MS),
                ));
            }
            c.set_trim_ms(t);
        }
        if let Some(v) = volume_db {
            c.set_volume_db(v);
        }
        if let Some(e) = enabled {
            c.set_enabled(e);
        }
        Ok(())
    }

    /// Every follower's status, by device, and the master's alignment (ms).
    #[doc(hidden)]
    pub fn follower_status(&self) -> (Vec<(String, follower::FollowerSnapshot)>, f64) {
        match self.builder.lock() {
            Ok(st) => (st.followers.status(), st.align.ms),
            Err(_) => (Vec::new(), 0.0),
        }
    }

    fn apply_inner(
        &self,
        cfg: &EngineConfig,
        landing: Option<(u32, u32)>,
        kind: ApplyKind,
    ) -> Result<(), EngineError> {
        let mut st = self
            .builder
            .lock()
            .map_err(|_| EngineError::new(RpcError::INTERNAL, "engine builder lock poisoned"))?;
        let drv_snap = self.driver.snapshot();
        let ab_changed = st.cfg.ab != cfg.ab;
        let change = if kind == ApplyKind::CalibrationReload {
            Some(measure::RevisionChange::Bundle)
        } else {
            measure::RevisionChange::between(&st.cfg, cfg)
        };
        let previous = change.map(|_| self.measure_revision.begin());
        let applied = st.apply_config_at_landing(
            cfg,
            &self.mirror,
            drv_snap.state,
            drv_snap.graph_rate,
            drv_snap.active_sink,
            Some(&self.driver),
            landing,
            kind,
        );
        if let Some(previous) = previous
            && applied.is_err()
        {
            self.measure_revision.end(previous, None);
        }
        let applied = applied?;
        let force_reopen = applied.force_reopen;

        log::debug!(
            "engine apply: gen={} built_gen={} force_reopen={force_reopen} rate={} dsp_enabled={} target={:?}",
            st.config_generation,
            st.built_generation,
            drv_snap.graph_rate,
            cfg.dsp_enabled,
            cfg.chain.upsampler.target
        );

        if ab_changed {
            // A new comparison counts its overs from zero.
            self.meters.reset_ab_overs();
        }
        if let Ok(mut dev) = self.device_name.lock() {
            *dev = cfg.device.clone();
        }
        let drv_cfg = to_driver_config(cfg);
        self.driver.update_config(drv_cfg, force_reopen);
        // A reload that reuses the master leaves any earlier requirement in place.
        if kind == ApplyKind::CalibrationReload
            && let Some(generation) = applied.master_generation
        {
            self.measure_revision.require_main_generation(generation);
        }
        if let Some(previous) = previous {
            self.measure_revision.end(previous, change);
        }
        drop(st);
        Ok(())
    }

    /// Test hook: pause or resume dropping recycled chains off-RT.
    #[doc(hidden)]
    pub fn set_reaper_paused(&self, paused: bool) {
        self.reaper_paused.store(paused, Ordering::Release);
    }

    /// Test hook: pause or resume draining `swap_rx` on the ALSA RT thread.
    #[doc(hidden)]
    pub fn set_rt_drain_paused(&self, paused: bool) {
        self.rt_drain_paused.store(paused, Ordering::Release);
        if !paused {
            self.driver.wake_rt();
        }
    }
}

impl Engine for RealEngine {
    fn take_stage_load(&self, chain_swap_seq: u64) -> Option<crate::api::StageLoad> {
        self.meters.take_stage_load(chain_swap_seq)
    }

    fn class_ab_cap_feedback(
        &self,
        landing: crate::control::overload::class_ab::CapLanding,
    ) -> Option<crate::control::overload::class_ab::CapFeedback> {
        self.meters.class_ab_cap.feedback(landing)
    }

    fn class_ab_work_cap(
        &self,
        landing: crate::control::overload::class_ab::CapLanding,
    ) -> Option<audivane_protocol::ipc::ClassAbWorkCap> {
        self.meters.class_ab_cap.applied(landing)
    }

    fn set_class_ab_work_cap(
        &self,
        landing: crate::control::overload::class_ab::CapLanding,
        mode: audivane_protocol::ipc::ClassAbWorkCap,
    ) {
        self.meters.class_ab_cap.request(landing, mode);
    }

    fn govern_follower_solver_rates(&self, graph_rate: u32) {
        if let Ok(mut st) = self.builder.lock() {
            st.followers.govern_solver_rates(graph_rate);
        }
    }

    fn load_conv(
        &self,
        convs: &[audivane_protocol::ConvolutionConfig],
        rate: u32,
    ) -> Result<Vec<audivane_dsp_core::matrix::LoadedConv>, EngineError> {
        let mut st = self
            .builder
            .lock()
            .map_err(|_| EngineError::new(RpcError::INTERNAL, "engine builder lock poisoned"))?;
        load_conv_items(convs, &mut st.ir_cache, rate)
    }

    fn conv_warnings(&self) -> Vec<audivane_protocol::ipc::ConvWarning> {
        self.mirror
            .conv_warnings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn circuit_floor_warning(&self) -> Option<audivane_protocol::ipc::OverloadReport> {
        self.mirror.circuit_floor.report()
    }

    fn take_sink_volume_requests(&self) -> Option<std::sync::mpsc::Receiver<SinkVolumeRequest>> {
        self.sink_requests.lock().ok()?.take()
    }

    fn volume_state(&self) -> (Option<VolumeStatus>, u64) {
        let (mut status, generation) = self.mirror.volume_state();
        // The learned virtual DAC headroom moves the clip point up.
        let h = self.meters.limiter_learned_db();
        let gives_back = self
            .mirror
            .amp_clips
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .gives_back;
        status.amp_clip_db = status
            .amp_clip_db
            .and_then(|clip| super::amp_clip::clip_marker(clip, h, gives_back, status.max_db));
        (Some(status), generation)
    }

    fn load_level_db(&self, config: &audivane_protocol::HarmonicsConfig) -> Option<f64> {
        self.builder.lock().ok()?.load_cal.level_of(config)
    }

    fn refresh_sink_volume(&self) {
        let volume_db = self.mirror.volume_status().volume_db;
        if let Ok(st) = self.builder.lock() {
            st.reflect_sink_volume(volume_db);
        }
    }

    fn apply(&self, cfg: &EngineConfig) -> Result<(), EngineError> {
        self.apply_inner(cfg, None, ApplyKind::Edit)
    }

    fn apply_calibration_reload(&self, cfg: &EngineConfig) -> Result<(), EngineError> {
        self.apply_inner(cfg, None, ApplyKind::CalibrationReload)
    }

    fn apply_internal(&self, cfg: &EngineConfig) -> Result<(), EngineError> {
        self.apply_inner(cfg, None, ApplyKind::Internal)
    }

    fn apply_at_dac_rate(
        &self,
        cfg: &EngineConfig,
        source: u32,
        output: u32,
    ) -> Result<(), EngineError> {
        self.apply_inner(cfg, Some((source, output)), ApplyKind::Internal)
    }

    fn ab_measure_pair(&self) -> (Option<u64>, Option<u64>) {
        let requested = self.mirror.requested_swap_seq.load(Ordering::Acquire);
        let audible = self.meters.ab_audible_swap_seq.load(Ordering::Acquire);
        (
            (requested != 0).then_some(requested),
            (audible != 0).then_some(audible),
        )
    }

    fn set_ab_measure(&self, epoch: u32) {
        self.meters.set_ab_measure_epoch(epoch);
    }

    fn take_ab_hops(&self, out: &mut Vec<(u64, audivane_dsp_core::ab_measure::AbHop)>) {
        self.meters.take_ab_hops(out);
    }

    fn ab_select(&self, side: AbSide, crossfade_ms: f64) -> Result<AbStatus, EngineError> {
        if !crossfade_ms.is_finite() || crossfade_ms < 0.0 {
            return Err(EngineError::new(
                RpcError::INVALID_PARAMS,
                "crossfade_ms must be finite and >= 0",
            ));
        }

        let mut st = self
            .builder
            .lock()
            .map_err(|_| EngineError::new(RpcError::INTERNAL, "engine builder lock poisoned"))?;
        if st.cfg.ab.is_none() {
            return Err(EngineError::new(
                RpcError::BAD_STATE,
                "A/B is not configured",
            ));
        }
        let previous = (st.ab_side != side).then(|| self.measure_revision.begin());
        st.ab_side = side;
        // The offset as the pair applies it (with the sides' calibrations).
        let gains = if self
            .mirror
            .load_calibration_held_generation
            .load(Ordering::Acquire)
            != 0
        {
            self.mirror
                .ab_side
                .store(side_to_u8(side), Ordering::Release);
            *self
                .mirror
                .ab_gains
                .lock()
                .unwrap_or_else(|e| e.into_inner())
        } else {
            let gains = st.shown_ab_gains(st.ab_gains);
            self.mirror.set_ab(true, side, gains);
            gains
        };
        // The pair restarts its own counts on the select.
        self.meters.reset_ab_overs();
        let result = st.push_cmd(
            RtDspCmd::AbSelect { side, crossfade_ms },
            Some(&self.driver),
        );
        if let Some(previous) = previous {
            self.measure_revision
                .end(previous, Some(measure::RevisionChange::Selection));
        }
        result?;

        Ok(ab_status(side, gains.unwrap_or_default()))
    }

    fn windows_endpoint_status(&self) -> Option<audivane_protocol::ipc::WindowsEndpointStatus> {
        self.driver.windows_endpoint_status()
    }

    fn direct_precision_limited(&self) -> bool {
        self.driver.direct_precision_limited()
    }

    fn snapshot(&self) -> EngineSnapshot {
        let drv = self.driver.snapshot();
        let device = self
            .device_name
            .lock()
            .map(|d| d.clone())
            .unwrap_or_default();

        // The convolution runs at the graph rate: its delay counts there.
        let conv_latency_ms = if drv.state != EngineState::Idle && drv.graph_rate > 0 {
            drv.dsp_conv_graph_frames as f64 * 1000.0 / f64::from(drv.graph_rate)
        } else {
            0.0
        };
        let (latency_ms, filter_latency_ms) =
            if drv.state != EngineState::Idle && drv.output_rate > 0 {
                let ms_per_frame = 1000.0 / (drv.output_rate as f64);
                // The multi-device alignment is in the total, not filter
                // delay.
                let dsp = drv.dsp_latency_out_frames as f64;
                let filter = drv
                    .dsp_latency_out_frames
                    .saturating_sub(drv.dsp_align_out_frames) as f64;
                let total_out_frames = (drv.alsa_delay_frames.max(0) as f64) + dsp;
                (total_out_frames * ms_per_frame, filter * ms_per_frame)
            } else {
                (0.0, 0.0)
            };

        // The digital volume part changes samples on every path (Direct and
        // bypass included), so it breaks bit-perfect output everywhere.
        let digital = self.mirror.digital_gain.load(Ordering::Acquire);
        let bypass_resampler = self.mirror.bypass_status(
            drv.state,
            drv.format.is_some(),
            drv.active_sink,
            drv.ratio,
            self.meters.bypass_muted(),
        );
        let vs_applied = self.varispeed_applied.snapshot();
        let dsp_active = dsp_active(
            drv.state,
            digital,
            bypass_resampler.as_ref().is_some_and(|b| b.active),
            drv.active_sink,
            self.mirror.dsp_has_effect.load(Ordering::Acquire) || vs_applied.active,
        );
        let (vs_enabled, vs_requested) = self.mirror.varispeed_request();
        let mut varispeed = build_varispeed_status(
            vs_applied,
            drv.varispeed,
            vs_enabled,
            vs_requested,
            self.mirror.varispeed_error(),
        );
        varispeed.keep_pitch = self.mirror.varispeed_keep_pitch.load(Ordering::Acquire);
        let varispeed = Some(varispeed);
        let held_generation = self
            .mirror
            .load_calibration_held_generation
            .load(Ordering::Acquire);
        let fractional_rungs = self.fractional_rungs.load(Ordering::Acquire);
        let fractional_bridges = if dsp_active && drv.active_sink == Some(SinkChoice::Dsp) {
            [fractional_rungs & 0xff, fractional_rungs >> 8].map(|rung| {
                audivane_dsp_core::design::fractional::Bridge::new(drv.graph_rate, drv.ratio, rung)
                    .map(|bridge| bridge.wire())
            })
        } else {
            [None; 2]
        };
        EngineSnapshot {
            fractional_bridges,
            state: drv.state,
            device,
            error: drv
                .error
                .clone()
                .or_else(|| self.mirror.chain_error())
                .or_else(|| bypass_muted_error(&self.meters, &drv)),
            format: drv.format,
            graph_rate: drv.graph_rate,
            output_rate: drv.output_rate,
            ratio: drv.ratio,
            quantum: drv.quantum,
            latency_ms,
            filter_latency_ms,
            conv_latency_ms,
            xruns: drv.xruns,
            dsp_load: drv.dsp_load,
            dsp_active,
            active_sink: drv.active_sink,
            ab: self.mirror.ab_status().map(|mut ab| {
                let [a, b] = self.meters.ab_overs();
                ab.overs = audivane_protocol::ipc::AbOvers { a, b };
                // The pair's live headroom (`auto` learns it as it plays).
                if let Some(db) = self.meters.ab_headroom_db() {
                    ab.headroom_db = db;
                }
                ab
            }),
            load_calibration: *self
                .mirror
                .load_calibration
                .lock()
                .unwrap_or_else(|e| e.into_inner()),
            load_calibration_held_generation: (held_generation != 0).then_some(held_generation),
            volume: Some(self.mirror.volume_status()),
            dsp_node: drv.dsp_node,
            direct_node: drv.direct_node,
            frames_out: drv.frames_out,
            chain_swap_seq: self.meters.chain_swap_seq.load(Ordering::Acquire),
            chain_generation: self.chain_generation.load(Ordering::Acquire),
            gaps: drv.gaps,
            dither_bits: drv.format.map(|f| {
                effective_dither_bits(self.mirror.output_bits.load(Ordering::Acquire), Some(f))
            }),
            effective_rates: drv
                .effective_policy
                .as_ref()
                .map(|p| p.allowed_rates.clone())
                .unwrap_or_default(),
            effective_default_rate: drv.effective_policy.as_ref().map(|p| p.default_rate),
            direct_rates: drv.direct_rates,
            playable_rates: drv.playable_rates,
            device_caps: drv.device_caps,
            bypass_resampler,
            rt_load_max: drv.rt_load_max,
            varispeed,
            waiting_for_device: drv.waiting_for_device,
        }
    }

    fn meters(&self) -> Meters {
        let drv = self.driver.snapshot();
        self.meters.read_and_reset(drv.xruns, drv.dsp_load)
    }

    fn limiter_held_db(&self) -> f64 {
        self.meters.limiter_held_db()
    }

    fn stage_overlap_delay_out_frames(&self) -> u32 {
        self.meters.stage_overlap_delay()
    }

    fn spectrum(&self) -> Option<Spectrum> {
        self.spectrum
            .lock()
            .ok()
            .and_then(|slot| slot.as_ref().and_then(SpectrumWorker::latest))
    }

    fn spectrum_generation(&self) -> u64 {
        self.spectrum
            .lock()
            .ok()
            .and_then(|slot| slot.as_ref().map(SpectrumWorker::generation))
            .unwrap_or(0)
    }

    fn harmonics_live(&self) -> Option<audivane_protocol::ipc::HarmonicsLive> {
        self.harmonics_live
            .lock()
            .ok()
            .and_then(|slot| slot.as_ref().map(harmonics_live::HarmonicsLiveWorker::poll))
    }

    fn harmonics_live_suspend(&self) {
        if let Ok(slot) = self.harmonics_live.lock()
            && let Some(worker) = slot.as_ref()
        {
            worker.suspend();
        }
    }

    fn set_spectrum_enabled(&self, enabled: bool) {
        if let Ok(slot) = self.spectrum.lock()
            && let Some(spectrum) = slot.as_ref()
        {
            spectrum.set_enabled(enabled);
        }
    }

    fn selftest(&self) -> Result<SelfTestResult, EngineError> {
        let drv = self.driver.snapshot();
        if matches!(drv.state, EngineState::Idle | EngineState::Error) {
            return Err(EngineError::new(
                RpcError::BAD_STATE,
                format!("cannot run self-test while engine is {:?}", drv.state),
            ));
        }

        // Build deterministic 24-bit stereo test vector (1024 frames = 2048 samples).
        const TEST_FRAMES: usize = 1024;
        let total_samples = TEST_FRAMES * DEFAULT_CHANNELS;
        let mut expected_i32 = Vec::with_capacity(total_samples);
        let mask = if drv.format == Some(SampleFormat::S16) {
            !0xffff_i32
        } else {
            !0_i32
        };

        let mut rng: u64 = 0x517c_c1b7_2722_0a95;
        for _ in 0..total_samples {
            rng = rng
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            let s24 = ((rng >> 40) as i32) - (1 << 23);
            let left = s24 << 8;
            expected_i32.push(left);
        }

        let mut input_f32 = vec![0.0_f32; total_samples];
        i32_to_f32(&expected_i32, &mut input_f32);
        for s in &mut expected_i32 {
            *s &= mask;
        }
        let expected_u64 = hash_i32(&expected_i32);

        let job = SelfTestJob::new(input_f32, drv.format);
        {
            let mut st = self.builder.lock().map_err(|_| {
                EngineError::new(RpcError::INTERNAL, "engine builder lock poisoned")
            })?;
            st.push_cmd(RtDspCmd::RunSelfTest(Arc::clone(&job)), Some(&self.driver))?;
        }

        let deadline = Instant::now() + Duration::from_secs(2);
        while !job.done.load(Ordering::Acquire) {
            if Instant::now() >= deadline {
                return Err(EngineError::new(
                    RpcError::IO,
                    "self-test timed out waiting for RT thread",
                ));
            }
            self.driver.wake_rt();
            thread::sleep(Duration::from_millis(2));
        }

        let actual_u64 = job.actual_hash.load(Ordering::Acquire);
        let frames = job.actual_frames.load(Ordering::Acquire);
        let passed = actual_u64 == expected_u64 && frames == TEST_FRAMES as u64;
        let expected_hash = format!("{expected_u64:016x}");
        let actual_hash = format!("{actual_u64:016x}");
        let detail = if passed {
            format!(
                "{frames} stereo frames verified bit-exact at {} Hz ({:?})",
                drv.graph_rate, drv.format
            )
        } else {
            format!(
                "hash mismatch (expected {expected_hash}, got {actual_hash}) for {frames} frames"
            )
        };

        Ok(SelfTestResult {
            passed,
            frames,
            rate: drv.graph_rate,
            format: drv.format,
            expected_hash,
            actual_hash,
            detail,
        })
    }

    fn release_device(&self) -> Result<(), EngineError> {
        self.driver
            .release_device()
            .map_err(|e| EngineError::new(RpcError::IO, format!("release_device failed: {e}")))
        // The driver's release hook lowered the hardware before handing
        // the device over.
    }

    fn acquire_device(&self) -> Result<(), EngineError> {
        self.driver
            .acquire_device()
            .map_err(|e| EngineError::new(RpcError::IO, format!("acquire_device failed: {e}")))
    }

    fn follower_device_caps(
        &self,
        device: &str,
    ) -> Option<Arc<audivane_protocol::ipc::DeviceCapabilities>> {
        self.builder.lock().ok()?.followers.device_caps(device)
    }

    fn cpu_rates(&self) -> Option<&'static audivane_dsp_core::cpu_bench::KernelRates> {
        Some(crate::control::cpu_budget::machine())
    }

    fn applied_generation(&self) -> u64 {
        self.mirror.config_generation.load(Ordering::Acquire)
    }

    fn set_rate_plan(&self, plan: crate::api::RatePlan) {
        if let Ok(mut st) = self.builder.lock() {
            let old = {
                let mut guard = st.rate_plan.lock().unwrap_or_else(|e| e.into_inner());
                std::mem::replace(&mut *guard, plan.clone())
            };
            let cfg = st.cfg.clone();
            st.followers.rebuild_for_rate_plan(&cfg, &old, &plan);
        }
    }

    fn set_varispeed_hold(&self, hold: crate::api::VarispeedHold) -> u64 {
        let Ok(mut st) = self.builder.lock() else {
            log::warn!("varispeed: builder lock poisoned, overload hold not applied");
            return 0;
        };
        // The same hold again: done, unless its install or retirement is
        // still waiting for room in the RT queue (sent again here, and by
        // the reaper).
        if st.varispeed_hold == hold && !st.varispeed.pending() {
            return st.varispeed_hold_seq;
        }
        st.varispeed_hold = hold;
        st.varispeed_hold_seq = self.driver.set_varispeed_hold(hold);
        let (rate, ratio) = (st.last_rate, st.last_ratio);
        let cfg_now = st.cfg.clone();
        let budget = st.check_varispeed_budget_in_flight(&cfg_now, None, rate, ratio);
        let off = hold == crate::api::VarispeedHold::Off;
        if let Err(e) = st.varispeed.set_held_off(off, rate, budget) {
            log::warn!("varispeed: overload hold {}: {e}", hold.as_str());
        }
        self.mirror
            .set_varispeed_error(st.varispeed.last_error.clone());
        st.varispeed_hold_seq
    }

    fn set_varispeed(
        &self,
        cfg: audivane_protocol::ipc::VarispeedConfig,
    ) -> Result<(), EngineError> {
        RealEngine::set_varispeed(self, cfg)
    }

    fn varispeed_request(&self) -> crate::api::VarispeedRequest {
        let driver = self.driver.snapshot().varispeed;
        let applied = self.varispeed_applied.snapshot();
        let Ok(st) = self.builder.lock() else {
            return crate::api::VarispeedRequest::default();
        };
        let retired = applied.phase == 0 && applied.stage_rate == 0 && !st.varispeed.pending();
        let hold_ack = varispeed_hold_ack(
            st.varispeed_hold,
            st.varispeed_hold_seq,
            driver.hold_ack,
            retired,
        );
        crate::api::VarispeedRequest {
            wanted: st.varispeed.requested(),
            running: applied.active,
            speed: st.varispeed_speed,
            budget: driver.proc_budget,
            requests: st.varispeed_requests,
            hold_ack,
        }
    }

    #[cfg(target_os = "linux")]
    fn pipewire_reconnecting(&self) -> bool {
        self.driver.pipewire_reconnecting()
    }

    fn needs_restart(&self) -> bool {
        self.driver.audio_thread_ended()
    }

    fn outputs(&self) -> Option<OutputsStatus> {
        self.builder.lock().ok().map(|st| st.outputs_status())
    }

    fn calibration_revision(&self) -> u64 {
        let _builder = self.builder.lock().unwrap_or_else(|e| e.into_inner());
        self.measure_revision.epoch()
    }

    fn calibration_status_revision(
        &self,
        cfg: &audivane_protocol::ipc::CalibrationConfig,
    ) -> Option<u64> {
        let st = self.builder.lock().ok()?;
        (st.cfg.calibration.as_ref() == Some(cfg)).then(|| self.measure_revision.epoch())
    }

    fn calibration_change_message(&self, expected: u64) -> &'static str {
        self.measure_revision.change_message(expected)
    }

    fn measure_post(&self, job: Option<Arc<measure::MeasureJob>>) -> Result<(), EngineError> {
        let st = self
            .builder
            .lock()
            .map_err(|_| EngineError::new(RpcError::INTERNAL, "engine builder lock poisoned"))?;
        match job {
            Some(job) => {
                if let Some(want) = job.expect_main.as_ref().or(job.master_device.as_ref()) {
                    let now = self
                        .device_name
                        .lock()
                        .map(|d| d.clone())
                        .unwrap_or_default();
                    if *want != now {
                        return Err(EngineError::new(
                            RpcError::STALE_REVISION,
                            format!("the main device changed ({want} to {now})"),
                        ));
                    }
                }
                let epoch = self.measure_revision.epoch();
                if let Some(expected) = job.expect_calibration {
                    if expected != epoch {
                        return Err(EngineError::new(
                            RpcError::STALE_REVISION,
                            self.measure_revision.change_message(expected),
                        ));
                    }
                    if st.cfg.calibration.as_ref().is_none_or(|c| !c.enabled)
                        || st.ab_side != AbSide::A
                    {
                        return Err(EngineError::new(
                            RpcError::STALE_REVISION,
                            "the loaded calibration is not selected and enabled",
                        ));
                    }
                }
                if job.expect_main.is_some() || job.expect_calibration.is_some() {
                    let _ = job.arm_guard.set(measure::ArmGuard {
                        epoch,
                        revision: Arc::clone(&self.measure_revision),
                        pending_main_swap: Arc::clone(&st.has_pending_swap),
                        calibration: job.expect_calibration.is_some(),
                    });
                }
                st.followers
                    .post_measurement(&job)
                    .map_err(|e| EngineError::new(RpcError::IO, e))?;
                let master = job
                    .devices
                    .iter()
                    .position(|d| d.follower.is_none())
                    .unwrap_or(measure::NO_DEVICE);
                // The master last: it arms and picks the start, which the
                // followers then find.
                self.measure_slot.post(Some((job, master)));
            }
            None => {
                self.measure_slot.post(None);
                for (device, _) in st.followers.status() {
                    if let Some(c) = st.followers.controls(&device) {
                        c.measure_slot().post(None);
                    }
                }
            }
        }
        drop(st);
        self.driver.wake_rt();
        Ok(())
    }

    fn measure_reclaim(&self) {
        self.measure_slot.reclaim();
        if let Ok(st) = self.builder.lock() {
            st.followers.reclaim_measure();
        }
    }

    fn measure_retire(&self, job: Arc<measure::MeasureJob>) {
        self.measure_retired
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(job);
    }

    fn shutdown(&self) {
        let mut load_cal = None;
        if let Ok(mut st) = self.builder.lock() {
            let st = &mut *st;
            st.followers.stop_all(&mut st.tee);
            // Stopped here, joined below without the builder lock its
            // landing callback takes.
            load_cal = st.load_cal.stop();
        }
        if let Some(worker) = load_cal {
            let _ = worker.join();
        }
        self.driver.stop();
        self.reaper_stop.store(true, Ordering::Release);
        if let Ok(mut slot) = self.reaper_thread.lock()
            && let Some(h) = slot.take()
        {
            let _ = h.join();
        }
        if let Ok(mut slot) = self.spectrum.lock()
            && let Some(mut spectrum) = slot.take()
        {
            spectrum.stop();
        }
        if let Ok(mut slot) = self.harmonics_live.lock()
            && let Some(mut live) = slot.take()
        {
            live.stop();
        }
    }
}

impl Drop for RealEngine {
    fn drop(&mut self) {
        self.shutdown();
    }
}
