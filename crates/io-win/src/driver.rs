//! The engine's handle on the Windows driver ([`DriverHandle`]): start-up,
//! snapshots, requests to the control thread, and shutdown.

use crate::control::{Control, CtrlMsg, ReleaseIntent};
use crate::endpoint::EndpointBackend;
use crate::rt::{Rt, RtCmd, RtEvent};
use crate::shared::Shared;
use crate::system::{CmdEvent, DacSystem};
use crate::tap::{TapWriter, WireTap};
use audivane_io_core::driver::{
    DriverBypassNotify, DriverHandle, DriverSinkVolume, DriverWake, EngineAudioProcessor,
    EngineDriverConfig, EngineDriverSnapshot, RatioNegotiator, ReleaseHook,
};
use audivane_io_core::lifecycle::BypassNote;
use audivane_io_core::sink_volume::{SinkVolumeRequest, SinkVolumeView};
use audivane_io_core::varispeed::rt::VarispeedHold;
use audivane_protocol::ipc::EngineState;
use audivane_protocol::scaled_quantum;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

/// Queue depth of the control thread's channel.
const CTRL_QUEUE: usize = 64;
/// Commands the audio thread can have pending, and events it can have
/// queued for the control thread.
const RT_QUEUE: usize = 64;
/// How long a start waits for the first open (a missing or failing device
/// does not fail the start: the driver waits for it).
const START_WAIT: Duration = Duration::from_secs(20);

/// The driver: an audio thread on the DAC's clock and a control thread.
pub struct Driver<S: DacSystem> {
    shared: Arc<Shared>,
    cmd_event: Arc<S::Event>,
    /// Wakes the control thread (set after every message to it).
    ctrl_event: Arc<S::Event>,
    tx: Mutex<SyncSender<CtrlMsg<S::Error>>>,
    lifecycle: Mutex<()>,
    rt_thread: Mutex<Option<JoinHandle<()>>>,
    ctrl_thread: Mutex<Option<JoinHandle<()>>>,
    /// Desktop volume commands and requests for the virtual endpoints.
    sink_volume: SinkVolumePort,
    _tap: Option<TapWriter>,
}

/// Wakes the audio thread ([`DriverWake`]).
pub struct Waker<E>(Arc<E>);

impl<E> Clone for Waker<E> {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

impl<E: CmdEvent> DriverWake for Waker<E> {
    fn wake_rt(&self) {
        self.0.set();
    }
}

/// Bypass designs and epochs for the control thread ([`DriverBypassNotify`]).
pub struct BypassNotifier<S: DacSystem> {
    tx: SyncSender<CtrlMsg<S::Error>>,
    wake: Arc<S::Event>,
}

impl<S: DacSystem> Clone for BypassNotifier<S> {
    fn clone(&self) -> Self {
        Self {
            tx: self.tx.clone(),
            wake: Arc::clone(&self.wake),
        }
    }
}

impl<S: DacSystem> DriverBypassNotify for BypassNotifier<S> {
    fn send(&self, note: BypassNote) {
        if self.tx.try_send(CtrlMsg::Bypass(note)).is_ok() {
            self.wake.set();
        }
    }
}

/// Volume commands and requests between the builder and endpoint worker.
#[derive(Clone)]
pub struct SinkVolumePort {
    endpoint_status: Arc<Mutex<Option<audivane_protocol::ipc::WindowsEndpointStatus>>>,
    pub(crate) view: Arc<Mutex<(bool, SinkVolumeView, u64)>>,
    pub(crate) requests: Arc<Mutex<Option<mpsc::Sender<SinkVolumeRequest>>>>,
    /// Which sources play and the user's choice ([`crate::composite`]).
    pub(crate) inputs: Arc<crate::composite::InputsPort>,
}

impl Default for SinkVolumePort {
    fn default() -> Self {
        Self {
            endpoint_status: Arc::default(),
            view: Arc::new(Mutex::new((false, SinkVolumeView::UNITY, 0))),
            requests: Arc::new(Mutex::new(None)),
            inputs: Arc::default(),
        }
    }
}

#[cfg(windows)]
impl SinkVolumePort {
    pub(crate) fn endpoint_connection(
        &self,
        attached: bool,
        error: Option<String>,
        driver: audivane_protocol::ipc::WindowsDriverState,
    ) {
        if let Ok(mut status) = self.endpoint_status.lock() {
            let status = status.get_or_insert_with(Default::default);
            status.attached = attached;
            status.driver = driver;
            if error.is_some() {
                status.last_error = error;
            }
        }
    }
}

impl DriverSinkVolume for SinkVolumePort {
    fn set(&self, follow: bool, view: SinkVolumeView) {
        if let Ok(mut current) = self.view.lock() {
            *current = (follow, view, current.2.wrapping_add(1));
        }
    }
}

impl<S: DacSystem> Driver<S> {
    #[cfg(test)]
    pub(crate) fn player_rates(&self) -> crate::endpoint::PublishedRates {
        self.shared.endpoint_rates.lock().unwrap().clone()
    }

    /// Start with `eps` as the endpoints.
    pub fn spawn_with<P: EngineAudioProcessor>(
        config: EngineDriverConfig,
        processor: P,
        on_negotiated: Option<RatioNegotiator>,
        before_release: Option<ReleaseHook>,
        mut eps: S::Endpoints,
    ) -> Result<Self, String> {
        let channels = config.channels.max(1) as usize;
        let rate = config.rate_policy.default_rate.max(8_000);
        S::set_idle_rate(rate);
        let shared = Arc::new(Shared::new(scaled_quantum(config.quantum, rate), rate));
        if let Ok(mut g) = shared.before_release.lock() {
            *g = before_release;
        }
        let cmd_event = Arc::new(S::event()?);
        let ctrl_event = Arc::new(S::event()?);
        let (tx, rx) = mpsc::sync_channel::<CtrlMsg<S::Error>>(CTRL_QUEUE);
        let (cmd_tx, cmd_rx) = rtrb::RingBuffer::<RtCmd>::new(RT_QUEUE);
        let (ev_tx, ev_rx) = rtrb::RingBuffer::<RtEvent<S::Error>>::new(RT_QUEUE);
        let (tap, tap_writer) = match WireTap::from_env() {
            Some((t, w)) => (Some(t), Some(w)),
            None => (None, None),
        };
        let desired = config.desired_dsp(0);
        shared.direct_native_only.store(
            eps.direct_native_only(),
            std::sync::atomic::Ordering::Release,
        );
        let rates = Arc::clone(&shared);
        eps.set_rate_source(Arc::new(move || {
            rates
                .endpoint_rates
                .lock()
                .map(|g| g.clone())
                .unwrap_or_default()
        }));
        let sink_volume = SinkVolumePort {
            inputs: Arc::clone(&shared.inputs),
            ..SinkVolumePort::default()
        };
        eps.set_volume_port(sink_volume.clone());

        // Built on its thread: the DAC and the timer it holds stay there.
        let (rt_shared, rt_event, rt_wake) = (
            Arc::clone(&shared),
            Arc::clone(&cmd_event),
            Arc::clone(&ctrl_event),
        );
        let rt_thread = std::thread::Builder::new()
            .name("audivane-win-rt".into())
            .spawn(move || {
                Rt::<S, P>::new(
                    rt_shared, rt_event, cmd_rx, ev_tx, rt_wake, processor, eps, tap, channels,
                    desired, rate,
                )
                .run()
            })
            .map_err(|e| format!("spawn audio thread failed: {e}"))?;

        let (started_tx, started_rx) = mpsc::sync_channel::<()>(1);
        let ctrl = Control::<S>::new(
            config,
            Arc::clone(&shared),
            rx,
            ev_rx,
            Arc::clone(&ctrl_event),
            cmd_tx,
            Arc::clone(&cmd_event),
            on_negotiated,
            desired,
            started_tx,
        );
        let ctrl_thread = match std::thread::Builder::new()
            .name("audivane-win-ctrl".into())
            .spawn(move || ctrl.run())
        {
            Ok(t) => t,
            Err(e) => {
                shared.stop.store(true, Ordering::Release);
                cmd_event.set();
                let _ = rt_thread.join();
                return Err(format!("spawn control thread failed: {e}"));
            }
        };
        let driver = Self {
            shared,
            cmd_event,
            ctrl_event,
            tx: Mutex::new(tx),
            lifecycle: Mutex::new(()),
            rt_thread: Mutex::new(Some(rt_thread)),
            ctrl_thread: Mutex::new(Some(ctrl_thread)),
            sink_volume,
            _tap: tap_writer,
        };
        if started_rx.recv_timeout(START_WAIT).is_err() {
            log::warn!("the first open did not finish in time; going on without it");
        }
        Ok(driver)
    }

    fn send(&self, m: CtrlMsg<S::Error>) -> Result<(), String> {
        let tx = self
            .tx
            .lock()
            .map_err(|_| "control channel poisoned".to_string())?
            .clone();
        tx.send(m)
            .map_err(|_| "the control thread has stopped".to_string())?;
        self.ctrl_event.set();
        Ok(())
    }

    fn request(
        &self,
        make: impl FnOnce(SyncSender<Result<(), String>>) -> CtrlMsg<S::Error>,
        timeout: Duration,
        what: &str,
    ) -> Result<(), String> {
        let _guard = self
            .lifecycle
            .lock()
            .map_err(|_| "driver lifecycle lock poisoned".to_string())?;
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        self.send(make(reply_tx))?;
        match reply_rx.recv_timeout(timeout) {
            Ok(r) => r,
            Err(mpsc::RecvTimeoutError::Timeout) => Err(format!("{what} timed out")),
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                Err(format!("{what} aborted: the control thread stopped"))
            }
        }
    }

    /// Longest wakeup-to-release time of one period in the current or last
    /// stream, ns.
    pub fn max_cycle_ns(&self) -> u64 {
        self.shared.max_cycle_ns.load(Ordering::Relaxed)
    }

    /// Stream events the DAC missed since start (waits that timed out
    /// while it ran steadily).
    pub fn missed_events(&self) -> u64 {
        self.shared.missed_events.load(Ordering::Relaxed)
    }
}

impl<S: DacSystem> Drop for Driver<S> {
    fn drop(&mut self) {
        DriverHandle::stop(self);
    }
}

impl<S: DacSystem> DriverHandle for Driver<S> {
    type Error = String;
    type Waker = Waker<S::Event>;
    type BypassNotifier = BypassNotifier<S>;
    type SinkVolumePort = SinkVolumePort;

    fn spawn<P: EngineAudioProcessor>(
        config: EngineDriverConfig,
        processor: P,
        on_negotiated: Option<RatioNegotiator>,
        before_release: Option<ReleaseHook>,
    ) -> Result<Self, String> {
        let eps = S::endpoints(config.channels.max(1))?;
        Self::spawn_with(config, processor, on_negotiated, before_release, eps)
    }

    fn windows_endpoint_status(&self) -> Option<audivane_protocol::ipc::WindowsEndpointStatus> {
        use audivane_protocol::ipc::{WindowsInput, WindowsInputSource};
        let mut status = self.sink_volume.endpoint_status.lock().ok()?.clone()?;
        let inputs = &self.sink_volume.inputs;
        status.player_outputs = inputs.player_outputs();
        status.inputs = inputs
            .inputs()
            .map(|(slot, player, heard)| WindowsInput {
                sink: crate::endpoint::sink_of(slot),
                source: if player {
                    WindowsInputSource::Player
                } else {
                    WindowsInputSource::Windows
                },
                heard,
            })
            .collect();
        // This engine runs followers in both installation modes, whatever
        // the probe says.
        status.followers_supported = Some(true);
        status.rates = self
            .shared
            .endpoint_rates
            .lock()
            .ok()
            .and_then(|g| g.status());
        Some(status)
    }

    fn play_windows_input(
        &self,
        sink: audivane_protocol::ipc::SinkChoice,
        source: audivane_protocol::ipc::WindowsInputSource,
    ) {
        let player = source == audivane_protocol::ipc::WindowsInputSource::Player;
        let src = crate::composite::InputsPort::source(crate::endpoint::ep_of(sink), player);
        self.sink_volume.inputs.request(src);
        self.cmd_event.set();
    }

    fn direct_precision_limited(&self) -> bool {
        self.shared.direct_pcm32.load(Ordering::Relaxed)
    }

    fn snapshot(&self) -> EngineDriverSnapshot {
        self.shared.snapshot()
    }

    fn open_endpoint_id(&self) -> Option<Arc<str>> {
        self.shared.open_endpoint_id.lock().ok()?.clone()
    }

    fn update_config(&self, config: EngineDriverConfig, force_reopen: bool) {
        let _ = self.send(CtrlMsg::Update {
            config: Box::new(config),
            force: force_reopen,
        });
    }

    fn release_device(&self) -> Result<(), String> {
        let intent = ReleaseIntent::new(&self.shared.reopen_inhibit);
        self.request(
            |reply| CtrlMsg::Release(reply, intent),
            Duration::from_secs(5),
            "release_device",
        )
    }

    fn acquire_device(&self) -> Result<(), String> {
        self.request(CtrlMsg::Acquire, Duration::from_secs(15), "acquire_device")
    }

    /// Ask for varispeed `speed` with a ramp of at least `ramp_ms`. The
    /// audio thread takes it at its next period (the last command wins)
    /// and clamps it to the cap; it applies while a stage runs.
    fn set_varispeed_speed(&self, speed: f64, ramp_ms: f64) {
        self.shared.varispeed_cmd.send(speed, ramp_ms);
        self.cmd_event.set();
    }

    /// The overload fallback's hold on varispeed. Returns its sequence,
    /// which the audio thread acknowledges once it applies it.
    fn set_varispeed_hold(&self, hold: VarispeedHold) -> u64 {
        let seq = self.shared.varispeed_cmd.set_hold(hold);
        self.cmd_event.set();
        seq
    }

    fn sink_volume_requests(&self) -> mpsc::Receiver<SinkVolumeRequest> {
        let (tx, rx) = mpsc::channel();
        if let Ok(mut g) = self.sink_volume.requests.lock() {
            *g = Some(tx);
        }
        rx
    }

    fn sink_volume_port(&self) -> SinkVolumePort {
        self.sink_volume.clone()
    }

    fn waker(&self) -> Self::Waker {
        Waker(Arc::clone(&self.cmd_event))
    }

    fn bypass_notifier(&self) -> Self::BypassNotifier {
        let tx = match self.tx.lock() {
            Ok(g) => g.clone(),
            Err(e) => e.into_inner().clone(),
        };
        BypassNotifier {
            tx,
            wake: Arc::clone(&self.ctrl_event),
        }
    }

    fn wake_rt(&self) {
        self.cmd_event.set();
    }

    fn output_latency_probe(&self) -> impl Fn() -> Option<Duration> + Send + Sync + 'static {
        let shared = Arc::clone(&self.shared);
        move || {
            let rate = shared.output_rate.load(Ordering::Relaxed);
            if rate == 0 || shared.state() == EngineState::Idle {
                return None;
            }
            let frames = shared.delay_frames.load(Ordering::Relaxed).max(0) as f64
                + shared.latency_out.load(Ordering::Relaxed) as f64;
            let graph_rate = shared.graph_rate.load(Ordering::Relaxed);
            let period = if graph_rate > 0 {
                f64::from(shared.quantum.load(Ordering::Relaxed)) / f64::from(graph_rate)
            } else {
                0.0
            };
            Some(Duration::from_secs_f64(frames / f64::from(rate) + period))
        }
    }

    fn state_probe(&self) -> impl Fn() -> EngineState + Send + Sync + 'static {
        let shared = Arc::clone(&self.shared);
        move || shared.state()
    }

    fn set_before_release(&self, hook: ReleaseHook) {
        if let Ok(mut g) = self.shared.before_release.lock() {
            *g = Some(hook);
        }
    }

    fn clear_chain_warning_through(&self, generation: u64) {
        self.shared.clear_chain_warning_through(generation);
    }

    fn audio_thread_ended(&self) -> bool {
        !self.shared.stop.load(Ordering::Acquire)
            && self
                .rt_thread
                .lock()
                .is_ok_and(|slot| slot.as_ref().is_some_and(JoinHandle::is_finished))
    }

    fn stop(&self) {
        if self.shared.stop.load(Ordering::Acquire) {
            return;
        }
        self.shared.reopen_inhibit.fetch_add(1, Ordering::AcqRel);
        // The control thread closes the device (on the audio thread, which
        // owns it) and runs the release hook, then the audio thread ends.
        let _ = self.send(CtrlMsg::Stop);
        if let Ok(mut slot) = self.ctrl_thread.lock()
            && let Some(h) = slot.take()
        {
            let _ = h.join();
        }
        self.shared.stop.store(true, Ordering::SeqCst);
        self.cmd_event.set();
        if let Ok(mut slot) = self.rt_thread.lock()
            && let Some(h) = slot.take()
        {
            let _ = h.join();
        }
    }
}
