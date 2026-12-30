//! The engine handle owns the driver, workers and shared control state.
//! Startup and status assembly are in `start` and `status`.

mod start;
mod status;

pub use status::VarispeedStatus;

use super::builder::ChainBuild;
use super::*;
use crate::api::{RatePlan, StagedChainEdit};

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

    /// Attach a follower within the configured limit. A device without
    /// saved controls remains muted until explicitly enabled.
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
        // Publish only after the thread starts or the attachment rolls back.
        st.tee.begin_batch();
        let added = st
            .followers
            .add(&mut st.tee, device, &master, &st.cfg, opts);
        st.tee.end_batch();
        added.map_err(|e| EngineError::new(RpcError::INVALID_PARAMS, e))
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
        st.remove_follower(device)
            .map_err(|e| EngineError::new(RpcError::INTERNAL, e))?;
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
        if kind == ApplyKind::Edit && st.apply_unused_follower_limit(cfg, &self.mirror) {
            return Ok(());
        }
        if st.cfg.device != cfg.device
            && st
                .followers
                .output_yielded(&cfg.device, cfg.device_identity.as_ref())
        {
            return Err(EngineError::new(
                RpcError::BAD_STATE,
                "Acquire the released output before selecting it as the main DAC",
            ));
        }
        let drv_snap = self.driver.snapshot();
        self.apply_with_measurement_guards(&mut st, cfg, kind, |st| {
            let applied = st.apply_config_at_landing(
                cfg,
                &self.mirror,
                drv_snap.state,
                drv_snap.graph_rate,
                drv_snap.active_sink,
                Some(&self.driver),
                landing,
                kind,
            )?;
            log::debug!(
                "engine apply: gen={} built_gen={} force_reopen={} rate={} dsp_enabled={} target={:?}",
                st.publication.config_generation(),
                st.publication.built_generation(),
                applied.force_reopen,
                drv_snap.graph_rate,
                cfg.dsp_enabled,
                cfg.chain.upsampler.target
            );
            if let Ok(mut dev) = self.device_name.lock() {
                *dev = cfg.device.clone();
            }
            let mut drv_cfg = to_driver_config(cfg);
            drv_cfg.output_request = st.output_request;
            self.driver.update_config(drv_cfg, applied.force_reopen);
            if kind == ApplyKind::CalibrationReload
                && let Some(generation) = applied.master_generation
            {
                self.measure_revision.require_main_generation(generation);
            }
            Ok(())
        })
    }

    fn apply_with_measurement_guards(
        &self,
        st: &mut BuilderState,
        cfg: &EngineConfig,
        kind: ApplyKind,
        apply: impl FnOnce(&mut BuilderState) -> Result<(), EngineError>,
    ) -> Result<(), EngineError> {
        let ab_changed = st.cfg.ab != cfg.ab;
        let change = if kind == ApplyKind::CalibrationReload {
            Some(measure::RevisionChange::Bundle)
        } else {
            measure::RevisionChange::between(&st.cfg, cfg)
        };
        let previous = change.map(|_| self.measure_revision.begin());
        let routing_edit = self.measure_revision.begin_output_pair_edit(cfg);
        let result = apply(st);
        if let Some(previous) = previous {
            self.measure_revision
                .end(previous, change.filter(|_| result.is_ok()));
        }
        if result.is_ok() {
            if ab_changed {
                self.meters.reset_ab_overs();
            }
            if let Some(edit) = routing_edit {
                edit.accept();
            }
        }
        result
    }
}

struct EngineChainEdit<'a> {
    engine: &'a RealEngine,
    build: ChainBuild,
    driver_config: Option<EngineDriverConfig>,
}

impl StagedChainEdit for EngineChainEdit<'_> {
    fn build(&mut self, rate_plan: &RatePlan) -> Result<bool, EngineError> {
        let built = self.build.build(rate_plan)?;
        if built {
            self.driver_config = Some(self.build.driver_config());
        }
        Ok(built)
    }

    fn check_fallback(&self) -> Result<(), EngineError> {
        let st =
            self.engine.builder.lock().map_err(|_| {
                EngineError::new(RpcError::INTERNAL, "engine builder lock poisoned")
            })?;
        self.build
            .check_snapshot(&st, &self.engine.driver.snapshot())
    }

    fn commit(&mut self, cfg: &EngineConfig, rate_plan: &RatePlan) -> Result<(), EngineError> {
        let engine = self.engine;
        let mut st = engine
            .builder
            .lock()
            .map_err(|_| EngineError::new(RpcError::INTERNAL, "engine builder lock poisoned"))?;
        self.build
            .check_commit(&mut st, cfg, &engine.driver.snapshot())?;
        engine.apply_with_measurement_guards(&mut st, cfg, ApplyKind::Edit, |st| {
            self.build
                .publish(st, cfg, rate_plan, &engine.mirror, Some(&engine.driver));
            let mut driver_config = self.driver_config.take().expect("built DSP driver config");
            driver_config.output_request = st.output_request;
            driver_config.sink_volume = (cfg.volume.sink_volume == SinkVolumePolicy::Follow)
                .then(|| sink_view(&cfg.volume, volume::target_db(&cfg.volume)));
            engine.driver.update_config(driver_config, false);
            Ok(())
        })
    }
}

impl Engine for RealEngine {
    #[cfg(target_os = "wasi")]
    fn set_lead_mode(&self, mode: audivane_protocol::ipc::LeadMode) -> Result<(), EngineError> {
        audivane_io_web::set_lead_mode(crate::api::io_web_lead(mode));
        let mut st = self
            .builder
            .lock()
            .map_err(|_| EngineError::new(RpcError::INTERNAL, "engine builder lock poisoned"))?;
        // A fresh output request supersedes any open in flight and forces
        // the driver through its close/reopen path; the new ring reads the
        // lead mode set above.
        st.output_request = st.output_request.wrapping_add(1);
        st.awaiting_output = true;
        st.landing.key = None;
        let mut drv_cfg = to_driver_config(&st.cfg);
        drv_cfg.output_request = st.output_request;
        self.driver.update_config(drv_cfg, true);
        Ok(())
    }

    fn take_stage_load(&self, chain_swap_seq: u64) -> Option<crate::api::StageLoad> {
        self.meters.take_stage_load(chain_swap_seq)
    }

    fn custom_hold_token(&self) -> u64 {
        self.meters.custom_hold.token()
    }

    fn hold_custom_overload(&self, token: u64) {
        self.meters.custom_hold.request(token);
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
    ) -> Result<Vec<audivane_dsp_core::convolution::matrix::LoadedConv>, EngineError> {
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

    fn apply_levels(&self, cfg: &EngineConfig) -> Result<(), EngineError> {
        let mut st = self
            .builder
            .lock()
            .map_err(|_| EngineError::new(RpcError::INTERNAL, "engine builder lock poisoned"))?;
        st.apply_levels(cfg, &self.mirror, Some(&self.driver.waker()));
        Ok(())
    }

    fn apply_live_custom(&self, cfg: &EngineConfig) -> Result<bool, EngineError> {
        let mut st = self
            .builder
            .lock()
            .map_err(|_| EngineError::new(RpcError::INTERNAL, "engine builder lock poisoned"))?;
        Ok(st.apply_live_custom(cfg, &self.mirror))
    }

    fn can_ramp_ab_offset(&self, cfg: &EngineConfig) -> bool {
        self.builder
            .lock()
            .is_ok_and(|st| st.can_ramp_ab_offset(cfg))
    }

    fn stage_chain_edit(
        &self,
        cfg: &EngineConfig,
    ) -> Result<Option<Box<dyn StagedChainEdit + '_>>, EngineError> {
        let st = self
            .builder
            .lock()
            .map_err(|_| EngineError::new(RpcError::INTERNAL, "engine builder lock poisoned"))?;
        Ok(
            ChainBuild::capture(&st, cfg, &self.driver.snapshot()).map(|build| {
                Box::new(EngineChainEdit {
                    engine: self,
                    build,
                    driver_config: None,
                }) as Box<dyn StagedChainEdit>
            }),
        )
    }

    fn apply(&self, cfg: &EngineConfig) -> Result<(), EngineError> {
        self.apply_inner(cfg, None, ApplyKind::Edit)
    }

    fn apply_speaker_reload(&self, cfg: &EngineConfig) -> Result<(), EngineError> {
        self.apply_inner(cfg, None, ApplyKind::SpeakerReload)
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

    fn take_ab_hops(&self, out: &mut Vec<(u64, audivane_dsp_core::level::ab_measure::AbHop)>) {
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
        let result = st.push_cmd_with(
            RtDspCmd::AbSelect { side, crossfade_ms },
            Some(&self.driver),
            // The pair restarts its counts on select. Reset the meter
            // before the processor can report the first block's overs.
            || self.meters.reset_ab_overs(),
        );
        if let Some(previous) = previous {
            self.measure_revision.end(
                previous,
                result.is_ok().then_some(measure::RevisionChange::Selection),
            );
        }
        result?;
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
        Ok(ab_status(side, gains.unwrap_or_default()))
    }

    fn windows_endpoint_status(&self) -> Option<audivane_protocol::ipc::WindowsEndpointStatus> {
        self.driver.windows_endpoint_status()
    }

    fn play_windows_input(
        &self,
        sink: audivane_protocol::ipc::SinkChoice,
        source: audivane_protocol::ipc::WindowsInputSource,
    ) {
        self.driver.play_windows_input(sink, source);
    }

    fn direct_precision_limited(&self) -> bool {
        self.driver.direct_precision_limited()
    }

    fn snapshot(&self) -> EngineSnapshot {
        self.status_snapshot()
    }

    fn meters(&self) -> Meters {
        let drv = self.driver.snapshot();
        self.meters.read_and_reset(drv.xruns, drv.dsp_load)
    }

    fn limiter_held_db(&self) -> f64 {
        self.meters.limiter_held_db()
    }

    fn codec_fault(&self) -> Option<String> {
        self.meters.codec_fault().map(str::to_owned)
    }

    fn speaker_fault(&self) -> Option<String> {
        self.meters.speaker_fault().map(str::to_owned)
    }

    fn stage_overlap_delay_out_frames(&self) -> u32 {
        self.meters.stage_overlap_delay()
    }

    fn cpu_projection(&self, swap_seq: u64) -> Option<audivane_protocol::ipc::CpuProjection> {
        self.meters.cpu_projection.read(swap_seq)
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

    fn detect_tuning(&self) -> Result<u64, EngineError> {
        self.spectrum
            .lock()
            .ok()
            .and_then(|slot| slot.as_ref().map(SpectrumWorker::detect_tuning))
            .ok_or_else(|| {
                EngineError::new(RpcError::BAD_STATE, "the analysis thread is not running")
            })
    }

    fn tuning_status(&self) -> Option<audivane_protocol::ipc::TuningStatus> {
        self.spectrum
            .lock()
            .ok()
            .and_then(|slot| slot.as_ref().and_then(SpectrumWorker::tuning_status))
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

    fn cpu_rates(&self) -> Option<&'static audivane_dsp_core::upsampling::cpu_bench::KernelRates> {
        Some(crate::control::cpu_budget::machine())
    }

    fn applied_generation(&self) -> u64 {
        self.mirror.config_generation.load(Ordering::Acquire)
    }

    fn set_rate_plan(&self, plan: crate::api::RatePlan) {
        if let Ok(mut st) = self.builder.lock() {
            st.install_rate_plan(&plan);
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
        let (rate, ratio) = (st.landing.graph_rate, st.landing.ratio);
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

    fn set_stems(
        &self,
        cfg: audivane_protocol::ipc::StemsConfig,
        retry: bool,
    ) -> Result<(), EngineError> {
        let mut st = self
            .builder
            .lock()
            .map_err(|_| EngineError::new(RpcError::INTERNAL, "engine builder lock poisoned"))?;
        let waker = self.driver.waker();
        st.set_stems_cfg(cfg, retry, Some(&waker));
        Ok(())
    }

    #[cfg(feature = "stems")]
    fn stems_status(&self) -> Option<audivane_protocol::ipc::StemsStatus> {
        self.builder.lock().ok().map(|st| st.stems.status())
    }

    #[cfg(feature = "stems")]
    fn stems_models(&self) -> Option<audivane_stems::catalog::Models> {
        self.builder.lock().ok().map(|st| st.stems.models().clone())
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

    fn open_endpoint_id(&self) -> Option<Arc<str>> {
        self.driver.open_endpoint_id()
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
                if let Some(pairs) = &job.output_pairs
                    && let Err(message) = pairs.check_config(&st.cfg, job.master_device.as_deref())
                {
                    job.set_fault(measure::MeasureFault::OutputPair);
                    return Err(EngineError::new(RpcError::STALE_REVISION, message));
                }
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
                        pending_main_swap: st.publication.pending_swap_handle(),
                        calibration: job.expect_calibration.is_some(),
                    });
                }
                st.followers
                    .post_measurement(&job)
                    .map_err(|e| EngineError::new(RpcError::IO, e))?;
                self.measure_revision.track_output_pairs(Some(&job));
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
                self.measure_revision.track_output_pairs(None);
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
            st.reconcile_alignment_shrink(st.alignment_time(), true);
            st.followers.stop_all(&mut st.tee);
            // A clean stop: the stems crash marker goes.
            st.stems.shutdown();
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
        // The reaper is joined, so an older snapshot cannot race this one.
        let clock_save = self
            .builder
            .lock()
            .ok()
            .and_then(|mut st| st.followers.take_clock_save(true));
        if let Some(save) = clock_save
            && !save.write()
            && let Ok(mut st) = self.builder.lock()
        {
            st.followers.retry_clock_save();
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
