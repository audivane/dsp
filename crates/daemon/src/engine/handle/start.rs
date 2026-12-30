//! Starting the engine: validate the config and IRs, reserve and open the
//! device, build the builder, then start the driver and the reaper.
use super::*;
use crate::engine::waiting::StartFailure;

impl RealEngine {
    /// Start the engine with `cfg`: validate config/IRs, reserve and open the
    /// ALSA device, register the PipeWire sinks, and start the RT threads.
    /// Returns once both PipeWire sinks are registered.
    pub fn start(cfg: &EngineConfig) -> Result<Arc<RealEngine>, EngineError> {
        Self::start_with_recovery(cfg).map_err(|failure| failure.error)
    }

    /// Start the engine and retain any failed profile file for
    /// the daemon's waiting watcher.
    pub fn start_with_recovery(cfg: &EngineConfig) -> Result<Arc<RealEngine>, StartFailure> {
        // Measure the CPU for the upsampler admission check meanwhile.
        crate::control::cpu_budget::warm();
        // The saved tunable cascades' gates, on workers, before the masks
        // and the builder read them.
        crate::control::config::preflight(&crate::control::config::tunable_lists(cfg));
        let mut startup = Startup::new(cfg)?;
        startup.start_varispeed(cfg);
        startup.build_builder(cfg);
        startup.spawn_driver(cfg)?;
        startup.spawn_reaper()?;
        Ok(Arc::new(startup.into_engine(cfg)))
    }
}

/// What start-up has built so far, gathered so [`RealEngine::start`] reads
/// as the order of its phases. A piece a later phase takes over is `Option`
/// (taken once).
struct Startup {
    /// The IR cache the builder takes.
    ir_cache: Option<IrCache>,
    init_rate: u32,
    desired_ratio: RateRatio,
    /// The rings' ends the RT threads do not take.
    cmd_tx: Option<rtrb::Producer<RtDspCmd>>,
    swap_tx: Option<rtrb::Producer<PendingSwap>>,
    recycle_rx: Option<rtrb::Consumer<ActiveChain>>,
    vs_recycle_rx: Option<rtrb::Consumer<Box<audivane_dsp_core::time::varispeed::Varispeed>>>,
    stretch_recycle_rx: Option<rtrb::Consumer<Box<audivane_dsp_core::time::tempo::TempoStretch>>>,
    /// What the control plane reads, and the workers behind it.
    mirror: Arc<SharedMirror>,
    meters: Arc<MeterBank>,
    spectrum: Option<SpectrumWorker>,
    harmonics_live: Option<harmonics_live::HarmonicsLiveWorker>,
    ab_side_atomic: Arc<AtomicU8>,
    measure_slot: Arc<measure::MeasureSlot>,
    /// The RT processor, and the handles the builder and the handle keep.
    processor: Option<DaemonProcessor>,
    varispeed_applied: Arc<varispeed::VarispeedApplied>,
    shared_volume: Option<Arc<SharedVolume>>,
    dac_bits: Option<Arc<AtomicU32>>,
    swap_state: Option<Arc<AtomicU64>>,
    chain_generation: Arc<AtomicU64>,
    fractional_rungs: Arc<AtomicU32>,
    has_pending_swap: Arc<AtomicBool>,
    vs_host: Option<varispeed::VarispeedHost>,
    tee: Option<tee::TeeHost>,
    stems: Option<crate::engine::stems::StemsHost>,
    /// The non-RT side, then the driver and the reaper.
    builder: Option<Arc<Mutex<BuilderState>>>,
    waker_slot: Option<Arc<OnceLock<DriverWaker>>>,
    driver: Option<PlatformDriver>,
    sink_requests: Option<std::sync::mpsc::Receiver<SinkVolumeRequest>>,
    reaper_stop: Option<Arc<AtomicBool>>,
    measure_retired: Option<Arc<Mutex<Vec<Arc<measure::MeasureJob>>>>>,
    reaper_thread: Option<JoinHandle<()>>,
}

impl Startup {
    /// Validate the config and IRs, then open the runtime: the ring
    /// buffers, the status mirror, the workers and the RT processor.
    fn new(cfg: &EngineConfig) -> Result<Self, StartFailure> {
        let mut ir_cache = IrCache::new();
        let init_rate = cfg.rate.default_rate.max(8_000);
        let conv_warnings =
            validate_engine_config(cfg, &mut ir_cache, init_rate).map_err(|error| {
                StartFailure {
                    error,
                    failed_profile: ir_cache.failed_profile.take(),
                }
            })?;

        let desired_ratio = desired_ratio_for(cfg, init_rate);
        let init_max_block = audivane_protocol::chain_max_block(cfg.quantum, init_rate);

        let (cmd_tx, cmd_rx) = rtrb::RingBuffer::<RtDspCmd>::new(64);
        let (swap_tx, swap_rx) = rtrb::RingBuffer::<PendingSwap>::new(64);
        let (recycle_tx, recycle_rx) = rtrb::RingBuffer::<ActiveChain>::new(64);
        let (vs_tx, vs_rx) = rtrb::RingBuffer::<varispeed::VarispeedRtCmd>::new(8);
        let (vs_recycle_tx, vs_recycle_rx) =
            rtrb::RingBuffer::<Box<audivane_dsp_core::time::varispeed::Varispeed>>::new(8);
        let (stretch_recycle_tx, stretch_recycle_rx) =
            rtrb::RingBuffer::<Box<audivane_dsp_core::time::tempo::TempoStretch>>::new(8);

        let mirror = Arc::new(SharedMirror::new(cfg));
        *mirror
            .conv_warnings
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = conv_warnings;
        let meters = MeterBank::new(DEFAULT_CHANNELS);
        let (spectrum_rt, spectrum_worker) = spectrum::SpectrumRt::create(DEFAULT_CHANNELS)
            .map_err(|e| {
                EngineError::new(
                    RpcError::INTERNAL,
                    format!("cannot start spectrum analyser: {e}"),
                )
            })?;

        let (live_rt, live_worker) = harmonics_live::create().map_err(|e| {
            EngineError::new(
                RpcError::INTERNAL,
                format!("cannot start the harmonics live view: {e}"),
            )
        })?;

        let ab_side_atomic = Arc::new(AtomicU8::new(0));
        let measure_slot = Arc::new(measure::MeasureSlot::default());
        let initial_volume = volume::target(&cfg.volume);
        let processor = DaemonProcessor::new(
            ActiveChain::Bypass,
            cfg.dsp_enabled,
            DEFAULT_CHANNELS,
            init_max_block,
            MAX_DSP_RATIO.max(audivane_io_core::driver::CARRY_MAX_FRAMES),
            init_rate,
            Arc::clone(&ab_side_atomic),
            Arc::clone(&meters),
            cmd_rx,
            swap_rx,
            recycle_tx,
        )
        .with_requested_swap_seq(Arc::clone(&mirror.requested_swap_seq))
        .with_spectrum(spectrum_rt)
        .with_harmonics_live(live_rt)
        .with_initial_volume(initial_volume)
        .with_varispeed(vs_rx, vs_recycle_tx, DEFAULT_CHANNELS)
        .with_stretch_recycle(stretch_recycle_tx)
        .with_measure(Arc::clone(&measure_slot), DEFAULT_CHANNELS);
        let varispeed_applied = processor.varispeed_applied();
        let shared_volume = processor.volume_handle();
        let dac_bits = processor.dac_bits_handle();
        let chain_generation = processor.active_generation_handle();
        let fractional_rungs = processor.fractional_rungs_handle();
        let swap_state = processor.swap_state_handle();
        let has_pending_swap = Arc::new(AtomicBool::new(false));

        let vs_host = varispeed::VarispeedHost::new(vs_tx, DEFAULT_CHANNELS);
        let (tee_host, tee_rt) = tee::TeeHost::pair(DEFAULT_CHANNELS);
        // The followers' level until the first apply: the master's planned one.
        tee_host.shared().master_level.store(initial_volume);
        let processor = processor.with_tee(tee_rt);
        // On wasm `current_exe()` is unsupported: the bundled model lives in
        // the OPFS data folder the host mounts, next to the user's imports.
        #[cfg(target_os = "wasi")]
        let stems_models = crate::engine::stems::Models {
            user: audivane_platform::paths::data_dir()
                .as_ref()
                .map(|d| d.join("stems")),
            bundled: Some(std::path::PathBuf::from("/data/stems-bundled")),
        };
        #[cfg(not(target_os = "wasi"))]
        let stems_models =
            crate::engine::stems::Models::discover(audivane_platform::paths::data_dir().as_deref());
        #[cfg(feature = "stems")]
        if let Some(dir) = &stems_models.bundled
            && !(cfg!(target_os = "wasi") && audivane_stems::bundled::is_absent_or_empty(dir))
        {
            let models = stems_models.clone();
            // Describe the bundled models now (this parses graphs), not
            // under the builder lock at the first status or list.
            let _ = std::thread::Builder::new()
                .name("stems-describe".into())
                .spawn(move || models.warm_bundled());
        }
        let (stems_host, stems_slot) =
            crate::engine::stems::StemsHost::pair(stems_models, init_rate);
        let processor = processor.with_stems(stems_slot);

        Ok(Self {
            ir_cache: Some(ir_cache),
            init_rate,
            desired_ratio,
            cmd_tx: Some(cmd_tx),
            swap_tx: Some(swap_tx),
            recycle_rx: Some(recycle_rx),
            vs_recycle_rx: Some(vs_recycle_rx),
            stretch_recycle_rx: Some(stretch_recycle_rx),
            mirror,
            meters,
            spectrum: Some(spectrum_worker),
            harmonics_live: Some(live_worker),
            ab_side_atomic,
            measure_slot,
            processor: Some(processor),
            varispeed_applied,
            shared_volume: Some(shared_volume),
            dac_bits: Some(dac_bits),
            swap_state: Some(swap_state),
            chain_generation,
            fractional_rungs,
            has_pending_swap,
            vs_host: Some(vs_host),
            tee: Some(tee_host),
            stems: Some(stems_host),
            // Filled by the phases below.
            builder: None,
            waker_slot: None,
            driver: None,
            sink_requests: None,
            reaper_stop: None,
            measure_retired: None,
            reaper_thread: None,
        })
    }

    /// The varispeed stage: only its kind is set, nothing is built until the
    /// device opens.
    fn start_varispeed(&mut self, cfg: &EngineConfig) {
        let init_rate = self.init_rate;
        let vs_host = self.vs_host.as_mut().expect("engine start: varispeed host");
        // Not enabled yet: only the kind is set, nothing is built.
        let _ = vs_host.set_keep_pitch(cfg.varispeed.keep_pitch, init_rate, Ok(()));
        if cfg.varispeed.enabled {
            let budget = crate::control::config::check_stage_budget_for(
                cfg,
                None,
                None,
                init_rate,
                self.desired_ratio,
                cfg.varispeed.keep_pitch,
            );
            if let Err(e) = vs_host.set_enabled(true, init_rate, budget) {
                log::warn!("varispeed: off at {init_rate} Hz: {e}");
            }
            self.mirror.set_varispeed_error(vs_host.last_error.clone());
        }
    }

    /// The builder: the config it starts from, its mixer and status handles,
    /// and the design callback that reports finished builds back to it.
    fn build_builder(&mut self, cfg: &EngineConfig) {
        let rate_plan = Arc::new(Mutex::new(seed_rate_plan(cfg)));
        let builder = Arc::new(Mutex::new(BuilderState {
            cfg: cfg.clone(),
            ir_cache: self.ir_cache.take().expect("engine start: IR cache"),
            built_convolution: None,
            ab_side: AbSide::A,
            incoming_ab_side: Arc::clone(&self.ab_side_atomic),
            ab_selects: self
                .processor
                .as_mut()
                .expect("engine start: processor")
                .bind_ab_selects(),
            ab_gains: None,
            landing: builder::NegotiatedLanding::new(self.init_rate, self.desired_ratio),
            out_format: None,
            output_request: 0,
            awaiting_output: false,
            publication: builder::Publication::new(
                self.desired_ratio,
                self.swap_tx.take().expect("engine start: swap ring"),
                self.swap_state.take().expect("engine start: swap state"),
                Arc::clone(&self.has_pending_swap),
            ),
            varispeed_applied: Arc::clone(&self.varispeed_applied),
            shared_volume: self
                .shared_volume
                .take()
                .expect("engine start: volume handle"),
            hardware_switch: crate::platform::devices::playback_switch,
            hardware_muted: false,
            amp_clip: super::super::amp_clip::AmpClipProber::new(Arc::clone(
                &self.mirror.amp_clips,
            )),
            load_cal: super::super::load_cal::LoadCalibrator::spawn(),
            load_requested: [None; 2],
            load_sent: [(0, None); 2],
            software_db: volume::target_db(&cfg.volume),
            dac_bits: self.dac_bits.take().expect("engine start: dac bits"),
            clock: Arc::new(Instant::now),
            sink_port: None,
            cmd_tx: self.cmd_tx.take().expect("engine start: command ring"),
            designer: bypass_design::BypassDesigner::new(bypass_chain_builder()),
            pending_resample: None,
            designing: None,
            bypass_notify: None,
            negotiation_seq: 0,
            design_epoch: 0,
            design_requests: Vec::new(),
            varispeed: self.vs_host.take().expect("engine start: varispeed host"),
            varispeed_speed: cfg.varispeed.speed,
            varispeed_requests: 0,
            varispeed_hold: Default::default(),
            varispeed_hold_seq: 0,
            tee: self.tee.take().expect("engine start: tee"),
            stems: {
                let mut host = self.stems.take().expect("engine start: stems");
                // The configured stage loads in the background; the device
                // takes it once it opens. No follower holds a worker yet:
                // they make room for its threads when they first sync.
                let cores = crate::platform::cpus();
                host.set_thread_budget(crate::engine::workers::stems_thread_budget(
                    cfg,
                    cores,
                    crate::engine::workers::master_worker_reservation(cfg, cores),
                    0,
                ));
                let _ = host.apply(&cfg.stems, cfg.quantum, false);
                host
            },
            followers: follower_host(Arc::clone(&rate_plan)),
            align: follower::AlignControl::default(),
            comp: follower::CompControl::default(),
            align_t0: Instant::now(),
            rate_plan,
            built_substitute: None,
            master_worker_panics_seen: super::super::workers::master_worker_panics(),
            master_panic_retry: super::super::workers::PanicRetry::default(),
        }));

        let waker_slot: Arc<OnceLock<DriverWaker>> = Arc::new(OnceLock::new());
        // A finished design: the driver hears of it (a pair that fell back
        // to PipeWire while it ran comes back), and an edit waiting for it
        // gets its chain.
        if let Ok(mut st) = builder.lock() {
            let weak = Arc::downgrade(&builder);
            let mirror_d = Arc::clone(&self.mirror);
            let waker_d = Arc::clone(&waker_slot);
            st.designer
                .set_on_done(Arc::new(move |key: &bypass_design::DesignKey, ok| {
                    if let Some(b) = weak.upgrade()
                        && let Ok(mut st) = b.lock()
                    {
                        st.designed(key, ok, &mirror_d, waker_d.get());
                    }
                }));
            // A load calibration landed: the playing chain takes it live.
            let weak = Arc::downgrade(&builder);
            let mirror_l = Arc::clone(&self.mirror);
            let waker_l = Arc::clone(&waker_slot);
            st.load_cal
                .share_status(Arc::clone(&self.mirror.load_calibration));
            st.load_cal.set_landed(Arc::new(move || {
                if let Some(b) = weak.upgrade()
                    && let Ok(mut st) = b.lock()
                {
                    st.load_calibrated(&mirror_l, waker_l.get());
                }
            }));
        }
        self.builder = Some(builder);
        self.waker_slot = Some(waker_slot);
    }

    /// Start the driver with the negotiations and the release hook the
    /// builder answers, then give the builder what only the driver has.
    fn spawn_driver(&mut self, cfg: &EngineConfig) -> Result<(), EngineError> {
        let builder = Arc::clone(self.builder.as_ref().expect("engine start: builder"));
        let mirror = Arc::clone(&self.mirror);
        let ab_side_atomic = Arc::clone(&self.ab_side_atomic);
        let waker_slot = Arc::clone(self.waker_slot.as_ref().expect("engine start: waker"));
        let builder_cb = Arc::clone(&builder);
        let mirror_cb = Arc::clone(&mirror);
        let ab_atomic_cb = Arc::clone(&ab_side_atomic);
        let waker_cb = Arc::clone(&waker_slot);
        let on_negotiated: RatioNegotiator = Arc::new(
            move |output, graph_rate, actual_ratio, active_sink, format, key| {
                let Ok(mut st) = builder_cb.lock() else {
                    return NegotiatedChain {
                        required_chain_seq: None,
                        error: Some("engine builder lock poisoned".into()),
                        fatal: true,
                        generation: 0,
                        superseded: false,
                        bypass_unbuildable: false,
                        bypass_pending: false,
                        bypass_epoch: 0,
                    };
                };
                st.negotiated_on(
                    output,
                    *key,
                    graph_rate,
                    actual_ratio,
                    active_sink,
                    format,
                    &mirror_cb,
                    &ab_atomic_cb,
                    waker_cb.get(),
                )
            },
        );

        let on_release: audivane_io_core::driver::ReleaseHook = Arc::new({
            let builder = Arc::clone(&builder);
            move |kind, _| {
                use audivane_io_core::driver::ReleaseKind;
                match kind {
                    ReleaseKind::YieldGroup => {
                        if let Ok(mut st) = builder.lock() {
                            st.yield_follower_group();
                        }
                    }
                    ReleaseKind::RearmGroup => {
                        if let Ok(mut st) = builder.lock()
                            && st.followers.rearm()
                        {
                            st.sync_followers(None);
                        }
                    }
                    ReleaseKind::HandOver | ReleaseKind::Lost => {}
                }
            }
        });
        let drv_cfg = to_driver_config(cfg);
        let driver = PlatformDriver::spawn(
            drv_cfg,
            self.processor.take().expect("engine start: processor"),
            Some(on_negotiated),
            Some(on_release),
        )
        .map_err(|e| EngineError::new(RpcError::IO, format!("driver start failed: {e}")))?;
        driver.set_varispeed_speed(cfg.varispeed.speed, cfg.varispeed.ramp_ms);
        let _ = waker_slot.set(driver.waker());
        let sink_requests = driver.sink_volume_requests();
        if let Ok(mut st) = builder.lock() {
            st.sink_port = Some(driver.sink_volume_port());
            let notifier = driver.bypass_notifier();
            st.bypass_notify = Some(Arc::new(move |note| notifier.send(note)));
            let volume_db = mirror.volume_status().volume_db;
            st.reflect_sink_volume(volume_db);
            // The configured followers start with the master.
            st.sync_followers(None);
        }

        self.driver = Some(driver);
        self.sink_requests = Some(sink_requests);
        Ok(())
    }

    /// The reaper thread: drops what the RT threads hand back, ticks the
    /// followers, and flushes a pending swap.
    fn spawn_reaper(&mut self) -> Result<(), EngineError> {
        let reaper_stop = Arc::new(AtomicBool::new(false));
        let reaper_stop_flag = Arc::clone(&reaper_stop);
        let driver = self.driver.as_ref().expect("engine start: driver");
        let reaper_waker = driver.waker();
        let builder_reaper = Arc::clone(self.builder.as_ref().expect("engine start: builder"));
        let mirror_reaper = Arc::clone(&self.mirror);
        let has_pending_swap = Arc::clone(&self.has_pending_swap);
        let measure_retired: Arc<Mutex<Vec<Arc<measure::MeasureJob>>>> = Arc::default();
        let retired_reaper = Arc::clone(&measure_retired);
        let measure_slot_reaper = Arc::clone(&self.measure_slot);
        let mut recycle_rx = self
            .recycle_rx
            .take()
            .expect("engine start: chain recycles");
        let mut vs_recycle_rx = self
            .vs_recycle_rx
            .take()
            .expect("engine start: varispeed stage recycles");
        let mut stretch_recycle_rx = self
            .stretch_recycle_rx
            .take()
            .expect("engine start: stretch recycles");
        let reaper_thread = thread::Builder::new()
            .name("audivane-chain-reaper".to_string())
            .spawn(move || {
                while !reaper_stop_flag.load(Ordering::Acquire) {
                    let mut woke_rt = false;
                    let mut reaped = false;
                    while let Ok(old_chain) = recycle_rx.pop() {
                        drop(old_chain);
                        reaped = true;
                    }
                    while let Ok(old_stage) = vs_recycle_rx.pop() {
                        drop(old_stage);
                        reaped = true;
                    }
                    while let Ok(old_stage) = stretch_recycle_rx.pop() {
                        drop(old_stage);
                        reaped = true;
                    }
                    if reaped {
                        reaper_waker.wake_rt();
                        woke_rt = true;
                    }
                    let mut clock_save = None;
                    if let Ok(mut st) = builder_reaper.try_lock() {
                        st.expire_load_hold(&mirror_reaper, &reaper_waker);
                        st.reconcile_varispeed(&mirror_reaper);
                        if st.stems.tick() {
                            reaper_waker.wake_rt();
                            woke_rt = true;
                        }
                        let tee_reaped = st.tee.reap() != 0;
                        st.tick_followers();
                        st.recover_worker_panics(&mirror_reaper, Some(&reaper_waker));
                        // The tick can queue a delay change. Recycling can
                        // also unblock retirement after the last follower.
                        if tee_reaped || st.tee.has_pending_commands() {
                            reaper_waker.wake_rt();
                            woke_rt = true;
                        }
                        clock_save = st.followers.take_clock_save(false);
                        if let Ok(mut r) = retired_reaper.try_lock()
                            && !r.is_empty()
                        {
                            measure_slot_reaper.reclaim();
                            st.followers.reclaim_measure();
                            r.retain(|j| Arc::strong_count(j) > 1);
                        }
                    }
                    let pending_now = has_pending_swap.load(Ordering::Acquire);
                    if pending_now {
                        if let Ok(mut st) = builder_reaper.try_lock()
                            && st.flush_pending_swap(&mirror_reaper, Some(&reaper_waker))
                        {
                            woke_rt = true;
                        }
                        if !woke_rt {
                            reaper_waker.wake_rt();
                        }
                    }
                    if let Some(save) = clock_save
                        && !save.write()
                        && let Ok(mut st) = builder_reaper.lock()
                    {
                        st.followers.retry_clock_save();
                    }
                    thread::sleep(Duration::from_millis(if pending_now { 5 } else { 25 }));
                }
                while let Ok(old_chain) = recycle_rx.pop() {
                    drop(old_chain);
                }
                while let Ok(old_stage) = vs_recycle_rx.pop() {
                    drop(old_stage);
                }
                while let Ok(old_stage) = stretch_recycle_rx.pop() {
                    drop(old_stage);
                }
            })
            .map_err(|e| {
                driver.stop();
                EngineError::new(
                    RpcError::INTERNAL,
                    format!("spawn reaper thread failed: {e}"),
                )
            })?;
        self.reaper_stop = Some(reaper_stop);
        self.measure_retired = Some(measure_retired);
        self.reaper_thread = Some(reaper_thread);
        Ok(())
    }

    /// The handle over everything started.
    fn into_engine(self, cfg: &EngineConfig) -> RealEngine {
        RealEngine {
            sink_requests: Mutex::new(self.sink_requests),
            builder: self.builder.expect("engine start: builder"),
            mirror: self.mirror,
            meters: self.meters,
            spectrum: Mutex::new(self.spectrum),
            harmonics_live: Mutex::new(self.harmonics_live),
            chain_generation: self.chain_generation,
            fractional_rungs: self.fractional_rungs,
            driver: self.driver.expect("engine start: driver"),
            device_name: Mutex::new(cfg.device.clone()),
            reaper_stop: self.reaper_stop.expect("engine start: reaper stop"),
            varispeed_applied: self.varispeed_applied,
            reaper_thread: Mutex::new(self.reaper_thread),
            measure_slot: self.measure_slot,
            measure_revision: Arc::new(measure::Revision::default()),
            measure_retired: self.measure_retired.expect("engine start: measure retired"),
        }
    }
}
