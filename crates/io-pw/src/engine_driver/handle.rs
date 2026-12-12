//! The owned driver handle: start-up, snapshots and shutdown.

use super::pw::r#loop::run_pw_loop;
use super::*;
use crate::clock::EventFd;
use crate::error::{PwError, Result};
use crate::sink_volume::SinkVolumeRequest;
use audivane_io_core::varispeed::sched::RING_ALLOC_FRAMES;
use audivane_protocol::RateRatio;
use audivane_protocol::ipc::{EngineState, SinkChoice};
use pipewire as pw;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Owned handle to the dual-sink PipeWire + ALSA RT engine driver.
pub struct EngineDriverHandle {
    pub(crate) shared: Arc<SharedEngineState>,
    pub(crate) cmd_efd: Arc<EventFd>,
    pub(crate) ctrl_efd: Arc<EventFd>,
    pub(crate) ctrl_req_tx: Mutex<mpsc::Sender<CtrlReq>>,
    pub(crate) lifecycle_lock: Mutex<()>,
    pub(crate) pw_tx: Mutex<pw::channel::Sender<PwMsg>>,
    pub(crate) alsa_thread: Mutex<Option<JoinHandle<()>>>,
    pub(crate) ctrl_thread: Mutex<Option<JoinHandle<()>>>,
    pub(crate) pw_thread: Mutex<Option<JoinHandle<()>>>,
}

impl EngineDriverHandle {
    /// Start the dual-sink PipeWire + ALSA driver threads and wait until ALSA
    /// is opened and both PipeWire sink nodes + initial settings metadata are ready.
    ///
    /// `before_release` (see [`ReleaseHook`]) is installed before the first
    /// negotiation, so a start-up that fails after it still hands the card
    /// over.
    pub fn spawn<P: EngineAudioProcessor>(
        config: EngineDriverConfig,
        processor: P,
        on_negotiated: Option<RatioNegotiator>,
        before_release: Option<ReleaseHook>,
    ) -> Result<Self> {
        let channels = config.channels.max(1);
        let init_desired = config.desired_dsp(0);

        let shared = SharedEngineState::new(&config);
        #[cfg(feature = "pipewire-test-faults")]
        let shared = SharedEngineState {
            test_faults: super::test_faults::TestFaults::from_env(),
            ..shared
        };
        let shared = Arc::new(shared);
        *shared
            .before_release
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = before_release;
        let cmd_efd = Arc::new(EventFd::new()?);
        let data_efd = Arc::new(EventFd::new()?);
        let ctrl_efd = Arc::new(EventFd::new()?);

        // Step 1: Reserve card + open ALSA off-RT before starting RT thread.
        // A device that is not there (unplugged, a card that is not plugged
        // in) does not stop the start: the sinks come up and run on the
        // engine's own clock, and the control thread opens the device once
        // it appears. A device that is listed but fails to open starts the
        // same way and is retried: at boot a card shows in `/proc/asound`
        // before its control device can be opened (ENODEV), and a manual
        // restart must not be the only way out.
        let started = if shared.output_device_present(&config.device) {
            match startup_open(
                &config,
                init_desired,
                &shared,
                &ctrl_efd,
                on_negotiated.as_ref(),
            ) {
                Ok(started) => started,
                Err(e) => {
                    log::warn!(
                        "opening '{}' failed ({e}); starting without it and retrying",
                        config.device
                    );
                    let started = startup_missing(&config, init_desired, &shared)?;
                    shared.set_error(format!("{e} (retrying)"));
                    started
                }
            }
        } else {
            log::warn!(
                "output device '{}' not found; starting without it and waiting for it",
                config.device
            );
            startup_missing(&config, init_desired, &shared)?
        };
        let StartupDevice {
            reservation,
            caps,
            effective,
            bypass_held: init_bypass_held,
            desired: init_desired,
            rate: init_rate,
            quantum: init_q,
            ratio: actual_ratio,
            alsa: alsa_init,
            params: init_params,
            key: init_key,
            negotiated: init_negotiated,
        } = started;
        let missing = alsa_init.is_none();
        if let Some(key) = init_key {
            shared.set_open_key(key);
        }
        let alsa_fds = match &alsa_init {
            Some(a) => a.poll_descriptors()?,
            None => Vec::new(),
        };

        shared.format.store(
            format_to_u8(alsa_init.as_ref().map(|_| init_params.format)),
            Ordering::Release,
        );
        shared.graph_rate.store(init_rate, Ordering::Release);
        shared.output_rate.store(
            if missing { 0 } else { init_params.rate },
            Ordering::Release,
        );
        shared
            .ratio
            .store(actual_ratio.to_bits(), Ordering::Release);
        shared.quantum.store(
            actual_ratio
                .scale_to_input(init_params.period_frames)
                .max(32),
            Ordering::Release,
        );

        // Declared after the output and the reservation, so on an early
        // return it runs before they are dropped.
        let mut init_hand_over = InitHandOver::new(Arc::clone(&shared), config.device.clone());
        let mut init_waiters: Vec<mpsc::SyncSender<Result<()>>> = Vec::new();
        let (init_required_seq, init_hold_error) = match init_negotiated {
            Some(n) => apply_negotiated_chain(n, &shared, &mut init_waiters),
            None => (None, false),
        };

        // Step 2: Create lock-free audio rings (~16 * 1024 frames) and control rings.
        // Sized for varispeed's largest watermark schedule
        // (`RING_ALLOC_FRAMES`), once, before the thread turns real-time.
        let ring_samples = (RING_ALLOC_FRAMES * channels as usize).max(32 * 1024);
        let (dsp_prod, dsp_cons) = rtrb::RingBuffer::<f32>::new(ring_samples);
        let (direct_prod, direct_cons) = rtrb::RingBuffer::<f32>::new(ring_samples);
        let (ctrl_to_rt_tx, ctrl_to_rt_rx) = rtrb::RingBuffer::<RtControlCmd>::new(32);
        let (rt_to_ctrl_tx, rt_to_ctrl_rx) = rtrb::RingBuffer::<RtEvent>::new(32);

        // Step 3: Spawn PipeWire thread registering both sinks + metadata + registry listener.
        let (pw_tx, pw_rx) = pw::channel::channel::<PwMsg>();
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<SendRawStream>>(1);

        // PipeWire only ever sees the rates the device can play.
        let mut pw_cfg = config.clone();
        pw_cfg.rate_policy = effective.clone();
        let pw_shared = Arc::clone(&shared);
        let pw_cmd_efd = Arc::clone(&cmd_efd);
        let pw_data_efd = Arc::clone(&data_efd);
        let pw_ctrl_efd = Arc::clone(&ctrl_efd);
        let pw_thread = thread::Builder::new()
            .name("audivane-pw".to_string())
            .spawn(move || {
                run_pw_loop(
                    pw_cfg,
                    init_rate,
                    init_q,
                    pw_shared,
                    pw_cmd_efd,
                    pw_data_efd,
                    pw_ctrl_efd,
                    dsp_prod,
                    direct_prod,
                    pw_rx,
                    ready_tx,
                );
            })
            .map_err(|e| PwError::Init(format!("spawn audivane-pw failed: {e}")))?;

        let raw_driver_stream = match ready_rx.recv() {
            Ok(Ok(raw)) => raw,
            Ok(Err(e)) => {
                shared.stop.store(true, Ordering::Release);
                let _ = pw_tx.send(PwMsg::Stop);
                let _ = pw_thread.join();
                init_hand_over.run();
                drop(alsa_init);
                drop(reservation);
                return Err(e);
            }
            Err(e) => {
                shared.stop.store(true, Ordering::Release);
                let _ = pw_thread.join();
                init_hand_over.run();
                drop(alsa_init);
                drop(reservation);
                return Err(PwError::Init(format!("PipeWire startup failed: {e}")));
            }
        };

        // Wait briefly for PipeWire to assign node IDs to both streams.
        let id_deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < id_deadline {
            let d1 = shared.dsp_node_id.load(Ordering::Acquire);
            let d2 = shared.direct_node_id.load(Ordering::Acquire);
            if d1 != pw::constants::ID_ANY && d2 != pw::constants::ID_ANY {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }

        // Step 4: Spawn non-RT control thread.
        let (ctrl_req_tx, ctrl_req_rx) = mpsc::channel::<CtrlReq>();
        let ctrl_cfg = config.clone();
        let ctrl_shared = Arc::clone(&shared);
        let ctrl_cmd_efd = Arc::clone(&cmd_efd);
        let ctrl_ctrl_efd = Arc::clone(&ctrl_efd);
        let ctrl_pw_tx = pw_tx.clone();
        let ctrl_on_nego = on_negotiated.clone();
        let ctrl_thread = thread::Builder::new()
            .name("audivane-pw-ctrl".to_string())
            .spawn(move || {
                run_control_thread(
                    ctrl_cfg,
                    init_desired,
                    init_bypass_held,
                    channels as usize,
                    init_rate,
                    actual_ratio,
                    caps,
                    effective,
                    reservation,
                    missing,
                    ctrl_shared,
                    ctrl_cmd_efd,
                    ctrl_ctrl_efd,
                    ctrl_req_rx,
                    ctrl_to_rt_tx,
                    rt_to_ctrl_rx,
                    ctrl_pw_tx,
                    ctrl_on_nego,
                );
            })
            .map_err(|e| PwError::Init(format!("spawn audivane-pw-ctrl failed: {e}")))?;

        // Step 5: Spawn ALSA RT thread.
        let rt_shared = Arc::clone(&shared);
        let rt_cmd_efd = Arc::clone(&cmd_efd);
        let rt_data_efd = Arc::clone(&data_efd);
        let rt_ctrl_efd = Arc::clone(&ctrl_efd);
        let alsa_thread = thread::Builder::new()
            .name("audivane-alsa-rt".to_string())
            .spawn(move || {
                run_alsa_thread(
                    config,
                    init_rate,
                    actual_ratio,
                    init_desired,
                    init_key,
                    init_required_seq,
                    init_hold_error,
                    alsa_init.map(Box::new),
                    init_params,
                    alsa_fds,
                    raw_driver_stream,
                    rt_shared,
                    rt_cmd_efd,
                    rt_data_efd,
                    rt_ctrl_efd,
                    dsp_cons,
                    direct_cons,
                    ctrl_to_rt_rx,
                    rt_to_ctrl_tx,
                    processor,
                );
            })
            .map_err(|e| PwError::Init(format!("spawn audivane-alsa-rt failed: {e}")))?;
        init_hand_over.disarm();

        Ok(Self {
            shared,
            cmd_efd,
            ctrl_efd,
            ctrl_req_tx: Mutex::new(ctrl_req_tx),
            lifecycle_lock: Mutex::new(()),
            pw_tx: Mutex::new(pw_tx),
            alsa_thread: Mutex::new(Some(alsa_thread)),
            ctrl_thread: Mutex::new(Some(ctrl_thread)),
            pw_thread: Mutex::new(Some(pw_thread)),
        })
    }

    pub fn snapshot(&self) -> EngineDriverSnapshot {
        let error = self.shared.effective_error();
        let dsp_raw = self.shared.dsp_node_id.load(Ordering::Acquire);
        let direct_raw = self.shared.direct_node_id.load(Ordering::Acquire);
        EngineDriverSnapshot {
            state: self.shared.state(),
            error,
            format: format_from_u8(self.shared.format.load(Ordering::Acquire)),
            graph_rate: self.shared.graph_rate.load(Ordering::Acquire),
            output_rate: self.shared.output_rate.load(Ordering::Acquire),
            ratio: RateRatio::from_bits(self.shared.ratio.load(Ordering::Acquire)),
            quantum: self.shared.quantum.load(Ordering::Acquire),
            alsa_delay_frames: self.shared.alsa_delay_frames.load(Ordering::Relaxed),
            xruns: self.shared.xruns.load(Ordering::Relaxed),
            ring_underruns: self.shared.ring_underruns.load(Ordering::Relaxed),
            dsp_load: f64::from_bits(self.shared.dsp_load_bits.load(Ordering::Relaxed)),
            active_sink: sink_from_u8(self.shared.active_sink.load(Ordering::Acquire)),
            dsp_node: (dsp_raw != pw::constants::ID_ANY).then_some(dsp_raw),
            direct_node: (direct_raw != pw::constants::ID_ANY).then_some(direct_raw),
            frames_out: self.shared.frames_out.load(Ordering::Relaxed),
            dsp_latency_out_frames: self.shared.dsp_latency_out.load(Ordering::Relaxed) as usize,
            dsp_align_out_frames: self.shared.dsp_align_out.load(Ordering::Relaxed) as usize,
            dsp_conv_graph_frames: self.shared.dsp_conv_graph.load(Ordering::Relaxed) as usize,
            gaps: DriverGapCounters {
                direct_zero_periods: self.shared.direct_zero_periods.load(Ordering::Relaxed),
                direct_zero_frames: self.shared.direct_zero_frames.load(Ordering::Relaxed),
                dsp_zero_periods: self.shared.dsp_zero_periods.load(Ordering::Relaxed),
                dsp_zero_frames: self.shared.dsp_zero_frames.load(Ordering::Relaxed),
                ring_underruns: self.shared.ring_underruns.load(Ordering::Relaxed),
                direct_short_buffers: self.shared.direct_short_buffers.load(Ordering::Relaxed),
                dsp_short_buffers: self.shared.dsp_short_buffers.load(Ordering::Relaxed),
                direct_zero_buffers: self.shared.direct_zero_buffers.load(Ordering::Relaxed),
                dsp_zero_buffers: self.shared.dsp_zero_buffers.load(Ordering::Relaxed),
                direct_dropped_frames: self.shared.direct_dropped_frames.load(Ordering::Relaxed),
                dsp_dropped_frames: self.shared.dsp_dropped_frames.load(Ordering::Relaxed),
                direct_pushed_frames: self.shared.direct_pushed_frames.load(Ordering::Relaxed),
                dsp_pushed_frames: self.shared.dsp_pushed_frames.load(Ordering::Relaxed),
                direct_popped_frames: self.shared.direct_popped_frames.load(Ordering::Relaxed),
                dsp_popped_frames: self.shared.dsp_popped_frames.load(Ordering::Relaxed),
                direct_drained_prime: self.shared.direct_drained_prime.load(Ordering::Relaxed),
                dsp_drained_prime: self.shared.dsp_drained_prime.load(Ordering::Relaxed),
                direct_drained_idle: self.shared.direct_drained_idle.load(Ordering::Relaxed),
                dsp_drained_idle: self.shared.dsp_drained_idle.load(Ordering::Relaxed),
                direct_drained_unused: self.shared.direct_drained_unused.load(Ordering::Relaxed),
                dsp_drained_unused: self.shared.dsp_drained_unused.load(Ordering::Relaxed),
                reopens: self.shared.reopens.load(Ordering::Relaxed),
                resumes: self.shared.resumes.load(Ordering::Relaxed),
                rate_switches: self.shared.rate_switches.load(Ordering::Relaxed),
                fade_outs: self.shared.fade_outs.load(Ordering::Relaxed),
                fade_ins: self.shared.fade_ins.load(Ordering::Relaxed),
                idle_stops: self.shared.idle_stops.load(Ordering::Relaxed),
                drain_silence_periods: self.shared.drain_silence_periods.load(Ordering::Relaxed),
                prime_silence_periods: self.shared.prime_silence_periods.load(Ordering::Relaxed),
                carry_frames_out: self.shared.carry_frames_out.load(Ordering::Relaxed),
                stream_starts_direct: self.shared.stream_starts_direct.load(Ordering::Relaxed),
                stream_starts_dsp: self.shared.stream_starts_dsp.load(Ordering::Relaxed),
                stream_pauses_direct: self.shared.stream_pauses_direct.load(Ordering::Relaxed),
                stream_pauses_dsp: self.shared.stream_pauses_dsp.load(Ordering::Relaxed),
                // The count before its generation (published in that order).
                rt_overloads: self.shared.rt.demotions(),
                rt_signals: self.shared.rt.signals(),
                rt_failed_demotions: self.shared.rt.failed_demotions(),
                rt_overload_generation: self.shared.rt.demotion_generation(),
                rt_overload_hold_seq: self.shared.rt.demotion_hold_seq(),
                probes: self.shared.probes.load(Ordering::Acquire),
                rt_naps: self.shared.rt.naps(),
                rt_demoted: u64::from(self.shared.rt.demoted()),
                dsp_wanted: u64::from(self.shared.pick_sink() == Some(SinkChoice::Dsp)),
                xrun_events: self.shared.xrun_events.load(Ordering::Relaxed),
                processed_periods: self.shared.rt.periods(),
            },
            device_caps: self.shared.device_caps.lock().ok().and_then(|g| g.clone()),
            open_key: self.shared.open_key.lock().ok().and_then(|g| *g),
            playback_session: self.shared.playback_session.load(Ordering::Acquire),
            effective_policy: self
                .shared
                .effective_policy
                .lock()
                .ok()
                .and_then(|g| g.clone()),
            direct_rates: self
                .shared
                .direct_policy()
                .map(|p| p.allowed_rates)
                .unwrap_or_default(),
            playable_rates: self
                .shared
                .sink_policies()
                .map(|p| p.playable)
                .unwrap_or_default(),
            varispeed: self.shared.varispeed.snapshot(),
            rt_load_max: f64::from_bits(self.shared.rt_load_max_bits.load(Ordering::Relaxed)),
            waiting_for_device: self.shared.device_missing.load(Ordering::Acquire),
        }
    }

    /// Ask for varispeed `speed` with a ramp of at least `ramp_ms` (the
    /// stage's envelope decides the shortest). The RT thread takes it at
    /// its next DAC wakeup (the last command wins), clamps it to the cap the
    /// negotiated timing allows and releases an underfeed hold. It applies
    /// only while a stage runs (the processor installs and retires it);
    /// the request is kept for when one does.
    pub fn set_varispeed_speed(&self, speed: f64, ramp_ms: f64) {
        self.shared.varispeed_cmd.send(speed, ramp_ms);
        self.cmd_efd.signal();
    }

    /// The overload fallback's hold on varispeed (its budget and speed
    /// cap; `Off` is the control side's: it retires the stage). The RT
    /// thread applies it at the stage's next plan. Returns its sequence
    /// ([`audivane_io_core::varispeed::rt::VarispeedCommandSlot::set_hold`]), which the
    /// audio thread acknowledges once it applies it
    /// ([`audivane_io_core::varispeed::rt::VarispeedDriverSnapshot::hold_ack`]).
    pub fn set_varispeed_hold(&self, hold: audivane_io_core::varispeed::rt::VarispeedHold) -> u64 {
        let seq = self.shared.varispeed_cmd.set_hold(hold);
        self.cmd_efd.signal();
        seq
    }

    /// Volume changes made on our sinks from outside (desktop, media keys,
    /// `wpctl`) while the engine owns the sink volume. A new call replaces
    /// the previous receiver.
    pub fn sink_volume_requests(&self) -> mpsc::Receiver<SinkVolumeRequest> {
        self.shared.sink_volume.subscribe()
    }

    /// Audio already handed to ALSA or held in the DSP chain's filter delay
    /// but not yet heard, plus one period: the ALSA delay is sampled when
    /// the output thread wakes, before it writes the next period. `None`
    /// while nothing is open.
    pub fn output_latency_probe(&self) -> impl Fn() -> Option<Duration> + Send + Sync + 'static {
        let shared = Arc::clone(&self.shared);
        move || {
            let rate = shared.output_rate.load(Ordering::Relaxed);
            if rate == 0 || shared.state() == EngineState::Idle {
                return None;
            }
            let frames = shared.alsa_delay_frames.load(Ordering::Relaxed).max(0) as f64
                + shared.dsp_latency_out.load(Ordering::Relaxed) as f64;
            let graph_rate = shared.graph_rate.load(Ordering::Relaxed);
            let period = if graph_rate > 0 {
                f64::from(shared.quantum.load(Ordering::Relaxed)) / f64::from(graph_rate)
            } else {
                0.0
            };
            Some(Duration::from_secs_f64(frames / f64::from(rate) + period))
        }
    }

    /// The driver's current state, readable from any thread (an RT
    /// `FatalError` shows here before the next config apply).
    pub fn state_probe(&self) -> impl Fn() -> EngineState + Send + Sync + 'static {
        let shared = Arc::clone(&self.shared);
        move || shared.state()
    }

    /// See [`ReleaseHook`]. Replaces an earlier hook.
    pub fn set_before_release(&self, hook: ReleaseHook) {
        *self
            .shared
            .before_release
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(hook);
    }

    /// A clonable handle for [`SinkVolumePort::set`], usable from any thread.
    pub fn sink_volume_port(&self) -> SinkVolumePort {
        SinkVolumePort {
            shared: Arc::clone(&self.shared.sink_volume),
            pw_tx: self.pw_tx.lock().ok().map(|tx| tx.clone()),
        }
    }

    /// Return a clonable [`DriverWaker`] for waking the ALSA RT thread from
    /// auxiliary threads such as the chain reaper.
    pub fn waker(&self) -> DriverWaker {
        DriverWaker {
            cmd_efd: Arc::clone(&self.cmd_efd),
        }
    }

    /// A [`BypassNotifier`] for the engine's bypass resampler designer.
    pub fn bypass_notifier(&self) -> BypassNotifier {
        let tx = match self.ctrl_req_tx.lock() {
            Ok(g) => g.clone(),
            Err(e) => e.into_inner().clone(),
        };
        BypassNotifier {
            tx,
            ctrl_efd: Arc::clone(&self.ctrl_efd),
        }
    }

    /// Wake the RT thread immediately so pending `poll_updates` (e.g. chain swap
    /// or self-test) runs even when idle (`Ready`).
    pub fn wake_rt(&self) {
        self.cmd_efd.signal();
    }

    /// Clear a recorded fallback-chain warning once a replacement chain built
    /// from `generation` (or newer) has been published. A stale success from an
    /// older generation leaves a newer warning intact.
    pub fn clear_chain_warning_through(&self, generation: u64) {
        self.shared.clear_chain_warning_through(generation);
    }

    /// Update runtime driver configuration (device, formats, desired DSP rate
    /// target, rate policy, quantum). Propagates the desired DSP configuration
    /// with a monotonic generation counter to the RT thread immediately.
    pub fn update_config(&self, config: EngineDriverConfig, force_reopen: bool) {
        if let Ok(tx) = self.ctrl_req_tx.lock() {
            let _ = tx.send(CtrlReq::UpdateConfig {
                config: Box::new(config),
                force_reopen,
            });
        }
        self.ctrl_efd.signal();
    }

    /// Release ALSA device + D-Bus `ReserveDevice1` reservation and move to `Idle`.
    /// Blocks until full control-side teardown (ALSA drop, PipeWire metadata
    /// restore + disconnect, and reservation release) has completed.
    pub fn release_device(&self) -> Result<()> {
        let _guard = self
            .lifecycle_lock
            .lock()
            .map_err(|_| PwError::Init("driver lifecycle lock poisoned".into()))?;
        let (reply_tx, reply_rx) = mpsc::sync_channel::<Result<()>>(1);
        self.shared.release_requested.store(true, Ordering::Release);
        {
            let tx = self
                .ctrl_req_tx
                .lock()
                .map_err(|_| PwError::Init("control request channel poisoned".into()))?;
            tx.send(CtrlReq::ReleaseDevice { reply_tx })
                .map_err(|_| PwError::Init("control thread has stopped".into()))?;
        }
        self.ctrl_efd.signal();
        self.cmd_efd.signal();

        match reply_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(res) => res,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                // The release can still complete (the engine's release hook
                // may wait for a chain build); it clears this error then.
                let msg = RELEASE_TIMEOUT_MSG.to_string();
                self.shared.set_error(msg.clone());
                Err(PwError::Init(msg))
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                let msg = "release_device aborted: control thread disconnected".to_string();
                self.shared.set_error(msg.clone());
                Err(PwError::Init(msg))
            }
        }
    }

    /// Re-acquire ALSA device + D-Bus `ReserveDevice1` and resume `Ready`.
    /// Serialized behind any pending release teardown and waits until the RT
    /// thread acknowledges `Resume` (or reports an error).
    pub fn acquire_device(&self) -> Result<()> {
        let _guard = self
            .lifecycle_lock
            .lock()
            .map_err(|_| PwError::Init("driver lifecycle lock poisoned".into()))?;
        let (reply_tx, reply_rx) = mpsc::sync_channel::<Result<()>>(1);
        {
            let tx = self
                .ctrl_req_tx
                .lock()
                .map_err(|_| PwError::Init("control request channel poisoned".into()))?;
            tx.send(CtrlReq::AcquireDevice { reply_tx })
                .map_err(|_| PwError::Init("control thread has stopped".into()))?;
        }
        self.ctrl_efd.signal();

        match reply_rx.recv_timeout(Duration::from_secs(8)) {
            Ok(res) => res,
            Err(mpsc::RecvTimeoutError::Timeout) => Err(PwError::Init(
                "acquire_device timed out waiting for driver resume".into(),
            )),
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(PwError::Init(
                "acquire_device aborted: control thread disconnected".into(),
            )),
        }
    }

    pub fn pipewire_reconnecting(&self) -> bool {
        self.shared.pipewire_reconnecting()
    }

    /// `true` once the ALSA thread has ended by itself: the device failed in a
    /// way that restarting the stream cannot fix (usually it was unplugged).
    /// The driver cannot play again; a new one has to be started.
    pub fn audio_thread_ended(&self) -> bool {
        !self.shared.stop.load(Ordering::Acquire)
            && self
                .alsa_thread
                .lock()
                .is_ok_and(|slot| slot.as_ref().is_some_and(JoinHandle::is_finished))
    }

    /// Gracefully stop all threads, close ALSA, release `ReserveDevice1`, and
    /// restore PipeWire metadata. Idempotent.
    pub fn stop(&self) {
        if self.shared.stop.swap(true, Ordering::SeqCst) {
            return;
        }
        self.cmd_efd.signal();
        self.ctrl_efd.signal();

        // Join ALSA RT thread first so `raw_driver_stream` is never used after
        // PipeWire streams are dropped on the PipeWire thread.
        if let Ok(mut slot) = self.alsa_thread.lock()
            && let Some(h) = slot.take()
        {
            let _ = h.join();
        }
        if let Ok(mut slot) = self.ctrl_thread.lock()
            && let Some(h) = slot.take()
        {
            let _ = h.join();
        }
        if let Ok(tx) = self.pw_tx.lock() {
            let _ = tx.send(PwMsg::Stop);
        }
        if let Ok(mut slot) = self.pw_thread.lock()
            && let Some(h) = slot.take()
        {
            let _ = h.join();
        }
    }
}

impl Drop for EngineDriverHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

impl audivane_io_core::driver::DriverHandle for EngineDriverHandle {
    type Error = PwError;
    type Waker = DriverWaker;
    type BypassNotifier = BypassNotifier;
    type SinkVolumePort = SinkVolumePort;

    fn spawn<P: EngineAudioProcessor>(
        config: EngineDriverConfig,
        processor: P,
        on_negotiated: Option<RatioNegotiator>,
        before_release: Option<ReleaseHook>,
    ) -> Result<Self> {
        EngineDriverHandle::spawn(config, processor, on_negotiated, before_release)
    }
    fn snapshot(&self) -> EngineDriverSnapshot {
        EngineDriverHandle::snapshot(self)
    }
    fn update_config(&self, config: EngineDriverConfig, force_reopen: bool) {
        EngineDriverHandle::update_config(self, config, force_reopen)
    }
    fn release_device(&self) -> Result<()> {
        EngineDriverHandle::release_device(self)
    }
    fn acquire_device(&self) -> Result<()> {
        EngineDriverHandle::acquire_device(self)
    }
    fn set_varispeed_speed(&self, speed: f64, ramp_ms: f64) {
        EngineDriverHandle::set_varispeed_speed(self, speed, ramp_ms)
    }
    fn set_varispeed_hold(&self, hold: audivane_io_core::varispeed::rt::VarispeedHold) -> u64 {
        EngineDriverHandle::set_varispeed_hold(self, hold)
    }
    fn sink_volume_requests(&self) -> mpsc::Receiver<SinkVolumeRequest> {
        EngineDriverHandle::sink_volume_requests(self)
    }
    fn sink_volume_port(&self) -> SinkVolumePort {
        EngineDriverHandle::sink_volume_port(self)
    }
    fn waker(&self) -> DriverWaker {
        EngineDriverHandle::waker(self)
    }
    fn bypass_notifier(&self) -> BypassNotifier {
        EngineDriverHandle::bypass_notifier(self)
    }
    fn wake_rt(&self) {
        EngineDriverHandle::wake_rt(self)
    }
    fn output_latency_probe(&self) -> impl Fn() -> Option<Duration> + Send + Sync + 'static {
        EngineDriverHandle::output_latency_probe(self)
    }
    fn state_probe(&self) -> impl Fn() -> EngineState + Send + Sync + 'static {
        EngineDriverHandle::state_probe(self)
    }
    fn set_before_release(&self, hook: ReleaseHook) {
        EngineDriverHandle::set_before_release(self, hook)
    }
    fn clear_chain_warning_through(&self, generation: u64) {
        EngineDriverHandle::clear_chain_warning_through(self, generation)
    }
    fn audio_thread_ended(&self) -> bool {
        EngineDriverHandle::audio_thread_ended(self)
    }
    fn stop(&self) {
        EngineDriverHandle::stop(self)
    }
}
