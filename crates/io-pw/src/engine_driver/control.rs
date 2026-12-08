//! Control thread: device presence, lifecycle requests and the control
//! loop.

use super::*;
use crate::clock::EventFd;
use crate::error::{PwError, Result};
use crate::lifecycle::{DesiredDspConfig, DeviceBackend, DeviceLifecycle, ReopenGate};
use crate::varispeed_sched::RING_ALLOC_FRAMES;
use audivane_io_alsa::{AlsaOutput, DeviceReservation, alsa_lib_errors};
use audivane_protocol::RateRatio;
use audivane_protocol::ipc::{DeviceCapabilities, EngineState, RatePolicy, SinkChoice};
use pipewire as pw;
use std::collections::VecDeque;
use std::sync::atomic::Ordering;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

/// `AUDIVANE_TEST_UNPLUG=<file>`: while that file holds `1`, the configured
/// device counts as unplugged. It is reported missing, every open fails as
/// for a card that is not there, and the RT thread lets a running device go
/// as if it had disappeared. Lets a rig test unplug and replug without
/// touching the hardware.
pub(crate) fn test_unplug_file() -> Option<&'static std::path::Path> {
    static PATH: std::sync::OnceLock<Option<std::path::PathBuf>> = std::sync::OnceLock::new();
    PATH.get_or_init(|| {
        std::env::var_os("AUDIVANE_TEST_UNPLUG")
            .filter(|v| !v.is_empty())
            .map(std::path::PathBuf::from)
    })
    .as_deref()
}

pub(crate) const TEST_UNPLUGGED_MSG: &str = "No such device (AUDIVANE_TEST_UNPLUG)";

pub(crate) fn test_unplugged() -> bool {
    test_unplug_file()
        .and_then(|p| std::fs::read(p).ok())
        .is_some_and(|b| b.first() == Some(&b'1'))
}

/// Whether the output device `device` names is in the system now
/// ([`audivane_io_alsa::device_present`]; nothing is opened).
pub fn device_present(device: &str) -> bool {
    !test_unplugged() && audivane_io_alsa::device_present(device)
}

/// `status.error` while the engine waits for its device: "USB is not
/// connected." (the card name of a `hw:CARD=…` id, else the id).
pub fn waiting_text(device: &str) -> String {
    let name = device
        .split_once("CARD=")
        .map_or(device, |(_, rest)| rest.split(',').next().unwrap_or(rest));
    format!("{name} is not connected.")
}

/// How often the control thread looks for a missing device.
pub(crate) const DEVICE_POLL: Duration = Duration::from_millis(500);
/// Retries of a device that is there but fails to open after a loss:
/// first after this long, doubling up to [`DEVICE_RETRY_MAX`].
pub(crate) const DEVICE_RETRY_FIRST: Duration = Duration::from_secs(1);
pub(crate) const DEVICE_RETRY_MAX: Duration = Duration::from_secs(30);

/// The control thread's watch on the device it holds open: `/proc/asound`
/// every [`DEVICE_POLL`]. ALSA only reports an unplug to a device that
/// plays, so between tracks this is what notices it. The device counts as
/// gone only after this watch saw it there, so a name it cannot resolve
/// never takes a working device away.
#[derive(Debug)]
pub(crate) struct PresenceWatch {
    pub(crate) next: Instant,
    pub(crate) seen: bool,
}

impl PresenceWatch {
    pub(crate) fn new(now: Instant) -> Self {
        Self {
            next: now,
            seen: false,
        }
    }

    /// Forget what was seen (no output held, or a new one).
    pub(crate) fn reset(&mut self) {
        self.seen = false;
    }

    /// `Some(gone)` when a look is due at `now`; `present` is asked then.
    pub(crate) fn look(&mut self, now: Instant, present: impl FnOnce() -> bool) -> Option<bool> {
        if now < self.next {
            return None;
        }
        self.next = now + DEVICE_POLL;
        if present() {
            self.seen = true;
            Some(false)
        } else {
            Some(self.seen)
        }
    }
}

/// The engine stops waiting for its device: it was released on request,
/// or opened again. `lost` ends, and the status no longer says it waits.
pub(crate) fn end_waiting(shared: &SharedEngineState, lost: &mut Option<LostDevice>, device: &str) {
    *lost = None;
    shared.device_missing.store(false, Ordering::Release);
    shared.device_gone.store(false, Ordering::Release);
    shared.clear_error_if(&waiting_text(device));
}

/// The control thread's view of a lost device: it waits for the device to
/// appear (missing), or retries a present one that keeps failing.
#[derive(Debug)]
pub(crate) struct LostDevice {
    /// When to look (or retry) next.
    pub(crate) next: Instant,
    /// The wait before the next retry of a present device.
    pub(crate) backoff: Duration,
    /// Whether it was there at the last look.
    pub(crate) present: bool,
}

impl LostDevice {
    pub(crate) fn new(present: bool, now: Instant) -> Self {
        Self {
            next: now
                + if present {
                    DEVICE_RETRY_FIRST
                } else {
                    DEVICE_POLL
                },
            backoff: DEVICE_RETRY_FIRST,
            present,
        }
    }

    /// A look at `now`: `true` when an open is due (the device appeared,
    /// or a present one's retry time came).
    pub(crate) fn due(&mut self, present: bool, now: Instant) -> bool {
        if now < self.next {
            return false;
        }
        let appeared = present && !self.present;
        let retry = present && self.present;
        self.present = present;
        if appeared {
            self.backoff = DEVICE_RETRY_FIRST;
            self.next = now + self.backoff;
            true
        } else if retry {
            self.backoff = (self.backoff * 2).min(DEVICE_RETRY_MAX);
            self.next = now + self.backoff;
            true
        } else {
            self.next = now + DEVICE_POLL;
            false
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct TestStallConfig {
    pub(crate) stall_ms: u64,
    pub(crate) after_frames_out: u64,
}

impl TestStallConfig {
    pub(crate) fn from_env(rate: u32, ratio: RateRatio) -> Option<Self> {
        let stall_ms: u64 = std::env::var("AUDIVANE_TEST_STALL_MS").ok()?.parse().ok()?;
        if stall_ms == 0 {
            return None;
        }
        let after_ms: u64 = std::env::var("AUDIVANE_TEST_STALL_AFTER_MS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(1000);
        let out_rate = u64::from(ratio.output_rate(rate).unwrap_or(rate));
        Some(Self {
            stall_ms,
            after_frames_out: (out_rate * after_ms) / 1000,
        })
    }
}
/// What the PipeWire thread last heard of the rate policies
/// ([`PwMsg::ApplyRatePolicy`]).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SentRatePolicies {
    pub(crate) published: RatePolicy,
    pub(crate) sinks: Option<crate::rate_caps::RatePolicies>,
}

impl SentRatePolicies {
    /// Whether the policies must be sent again: the published rates
    /// changed, or either sink's own policy did. The rate arbiter maps each
    /// sink's clients through that sink's policy, so a change there must
    /// reach it even when the published union stays the same (turning DSP
    /// off at 44.1 kHz on a 48 kHz-only DAC adds 44.1 kHz to the DSP sink's
    /// rates, which Direct had already published).
    pub(crate) fn due(
        &self,
        published: &RatePolicy,
        sinks: &Option<crate::rate_caps::RatePolicies>,
    ) -> bool {
        self.published != *published || self.sinks != *sinks
    }

    pub(crate) fn note(
        &mut self,
        published: RatePolicy,
        sinks: Option<crate::rate_caps::RatePolicies>,
    ) {
        self.published = published;
        self.sinks = sinks;
    }
}

struct PendingPipeWireStream {
    reply: mpsc::Receiver<Result<SendRawStream>>,
    dsp_cons: rtrb::Consumer<f32>,
    direct_cons: rtrb::Consumer<f32>,
}

struct PipeWireRecovery {
    backoff: crate::reconnect::RetryBackoff,
    pending: Option<PendingPipeWireStream>,
}

/// The control thread's state: its loop's locals gathered on one struct,
/// each phase of the loop a method over them.
struct ControlThread {
    config: EngineDriverConfig,
    channels: usize,
    shared: Arc<SharedEngineState>,
    cmd_efd: Arc<EventFd>,
    ctrl_efd: Arc<EventFd>,
    ctrl_req_rx: mpsc::Receiver<CtrlReq>,
    ctrl_to_rt_tx: rtrb::Producer<RtControlCmd>,
    rt_to_ctrl_rx: rtrb::Consumer<RtEvent>,
    pw_tx: pw::channel::Sender<PwMsg>,
    on_negotiated: Option<RatioNegotiator>,

    backend: RealDeviceBackend,
    /// Rate policy last sent to the PipeWire thread.
    published_policy: SentRatePolicies,
    logged_xruns: u64,
    repromote: crate::rt_overload::RepromoteGate,
    logged_alsa_lib: u64,
    lifecycle: DeviceLifecycle<RealDeviceBackend>,
    /// The device is gone (or keeps failing after it went): look for it and
    /// have the RT thread open it again. The graph meanwhile runs on the RT
    /// thread's own clock (`device_missing`).
    lost: Option<LostDevice>,
    presence: PresenceWatch,

    /// What start-up opened with (its fallback may hold a pair back).
    desired_dsp: DesiredDspConfig,
    /// The engine bypass resampler's pairs held back on this device (a
    /// chain that failed, until the device changes; a design still running,
    /// until it is done): they fall back to PipeWire.
    bypass_held: crate::lifecycle::BypassHeld,
    last_graph_rate: u32,
    last_ratio: RateRatio,
    last_quantum: u32,
    in_cap: usize,
    out_cap: usize,
    released_externally: bool,
    awaiting_release_teardown: bool,
    reopen_gate: ReopenGate,
    pending_rt_cmds: VecDeque<RtControlCmd>,
    pending_release_waiters: Vec<mpsc::SyncSender<Result<()>>>,
    pending_acquire_waiters: Vec<mpsc::SyncSender<Result<()>>>,
    /// An acquire whose open the engine refused as superseded (its config
    /// moved to another device meanwhile): redone with the queued config.
    reacquire_pending: bool,
    pipewire_recovery: Option<PipeWireRecovery>,
}

impl ControlThread {
    #[allow(clippy::too_many_arguments)]
    fn new(
        config: EngineDriverConfig,
        init_desired: DesiredDspConfig,
        init_bypass_held: crate::lifecycle::BypassHeld,
        channels: usize,
        init_rate: u32,
        init_actual_ratio: RateRatio,
        init_caps: Option<DeviceCapabilities>,
        init_effective: RatePolicy,
        init_reservation: Option<(u32, DeviceReservation)>,
        init_missing: bool,
        shared: Arc<SharedEngineState>,
        cmd_efd: Arc<EventFd>,
        ctrl_efd: Arc<EventFd>,
        ctrl_req_rx: mpsc::Receiver<CtrlReq>,
        ctrl_to_rt_tx: rtrb::Producer<RtControlCmd>,
        rt_to_ctrl_rx: rtrb::Consumer<RtEvent>,
        pw_tx: pw::channel::Sender<PwMsg>,
        on_negotiated: Option<RatioNegotiator>,
    ) -> Self {
        let backend = RealDeviceBackend {
            formats: config.formats.clone(),
            channels: channels as u32,
            buffer_periods: config.buffer_periods.max(2),
            ctrl_efd: Arc::clone(&ctrl_efd),
            shared: Arc::clone(&shared),
            config: config.clone(),
            probed_device: (!init_missing).then(|| config.device.clone()),
            caps: init_caps,
            probe_handle: None,
            effective: Some(init_effective.clone()),
            moves: None,
        };
        let published_policy = SentRatePolicies {
            published: init_effective,
            sinks: shared.sink_policies(),
        };
        let lifecycle = DeviceLifecycle::<RealDeviceBackend> {
            state: if init_missing {
                EngineState::Error
            } else {
                EngineState::Ready
            },
            last_error: None,
            reservation: init_reservation,
            active_device: (!init_missing).then(|| config.device.clone()),
            active_graph_rate: init_rate,
            active_ratio: init_actual_ratio,
            active_sink: SinkChoice::Dsp,
            output_held: !init_missing,
        };
        let lost = init_missing.then(|| LostDevice::new(false, Instant::now()));
        let presence = PresenceWatch::new(Instant::now());
        let last_quantum = scaled_quantum(config.quantum, init_rate);
        let base_in = (config.buffer_periods.max(2) * last_quantum).max(4096) as usize * channels;
        let out_cap = init_actual_ratio.max_frames_out(base_in);
        // The input buffers always hold a varispeed block's largest pull.
        let in_cap = base_in.max(VS_MAX_SRC_FRAMES * channels);
        Self {
            config,
            channels,
            shared,
            cmd_efd,
            ctrl_efd,
            ctrl_req_rx,
            ctrl_to_rt_tx,
            rt_to_ctrl_rx,
            pw_tx,
            on_negotiated,
            backend,
            published_policy,
            logged_xruns: 0,
            repromote: crate::rt_overload::RepromoteGate::default(),
            logged_alsa_lib: alsa_lib_errors(),
            lifecycle,
            lost,
            presence,
            desired_dsp: init_desired,
            bypass_held: init_bypass_held,
            last_graph_rate: init_rate,
            last_ratio: init_actual_ratio,
            last_quantum,
            in_cap,
            out_cap,
            released_externally: false,
            awaiting_release_teardown: false,
            reopen_gate: ReopenGate::new(),
            pending_rt_cmds: VecDeque::new(),
            pending_release_waiters: Vec::new(),
            pending_acquire_waiters: Vec::new(),
            reacquire_pending: false,
            pipewire_recovery: None,
        }
    }

    fn run(mut self) {
        while !self.shared.stop.load(Ordering::Acquire) {
            self.iteration();
        }
        self.finish();
    }

    /// One turn of the loop: its phases in the order the thread runs them.
    fn iteration(&mut self) {
        flush_pending_rt_cmds(
            &mut self.pending_rt_cmds,
            &mut self.ctrl_to_rt_tx,
            &self.cmd_efd,
        );

        // A reacquire opened the device again (`device_missing` cleared):
        // nothing to wait for.
        if self.lost.is_some() && !self.shared.device_missing.load(Ordering::Acquire) {
            self.lost = None;
        }
        self.watch_presence();
        self.retry_lost_device();

        // 1. Check ReserveDevice1 external release request.
        self.check_external_release();

        // 2. Drain requests from EngineDriverHandle (apply / release / acquire).
        self.drain_requests();

        // 3. Process RT events (NeedReopen / ReleasedIdle / Resumed / RecycleBuffers / FatalError).
        self.drain_rt_events();
        self.retry_pipewire();

        self.tick();
    }

    /// The device held open went away while nothing played.
    fn watch_presence(&mut self) {
        match self.lifecycle.active_device.as_deref() {
            Some(device)
                if self.lost.is_none()
                    && self.lifecycle.output_held
                    && !self.released_externally
                    && !self.awaiting_release_teardown =>
            {
                if let Some(gone) = self
                    .presence
                    .look(Instant::now(), || device_present(device))
                    && gone != self.shared.device_gone.load(Ordering::Acquire)
                {
                    if gone {
                        log::warn!("output device '{device}' disappeared");
                    }
                    self.shared.device_gone.store(gone, Ordering::Release);
                    self.cmd_efd.signal();
                }
            }
            _ => self.presence.reset(),
        }
    }

    /// A lost device: once it is there again (or a present one's retry
    /// is due), the RT thread opens it through the usual reopen.
    fn retry_lost_device(&mut self) {
        if let Some(l) = self.lost.as_mut()
            && !self.released_externally
            && !self.awaiting_release_teardown
        {
            let now = Instant::now();
            if now >= l.next {
                let present = device_present(&self.config.device);
                if l.due(present, now) {
                    log::info!(
                        "output device '{}' is there; opening it",
                        self.config.device
                    );
                    self.shared.device_retry.fetch_add(1, Ordering::AcqRel);
                    self.cmd_efd.signal();
                }
            }
        }
    }

    fn check_external_release(&mut self) {
        let ext_rel = self.shared.release_requested.load(Ordering::Acquire)
            || self.lifecycle.reservation_release_requested(&self.backend);
        if ext_rel && !self.released_externally && !self.awaiting_release_teardown {
            self.released_externally = true;
            self.awaiting_release_teardown = true;
            self.reopen_gate.ctrl_clear_for_release();
            log::info!("ReserveDevice1 release requested: suspending DAC and idling");
            self.shared.set_state(EngineState::Switching);
            push_or_queue_rt_cmd(
                &mut self.pending_rt_cmds,
                &mut self.ctrl_to_rt_tx,
                &self.cmd_efd,
                RtControlCmd::SuspendForRelease,
            );
        }
    }

    fn drain_requests(&mut self) {
        while let Ok(req) = self.ctrl_req_rx.try_recv() {
            match req {
                CtrlReq::UpdateConfig {
                    config,
                    force_reopen,
                } => self.on_update_config(config, force_reopen),
                CtrlReq::Bypass(note) => self.on_bypass(note),
                CtrlReq::ReleaseDevice { reply_tx } => self.on_release_device(reply_tx),
                CtrlReq::AcquireDevice { reply_tx } => self.on_acquire_device(reply_tx),
            }
        }
    }

    fn on_update_config(&mut self, new_cfg: Box<EngineDriverConfig>, force_reopen: bool) {
        let rate_policy_changed = self.config.rate_policy != new_cfg.rate_policy
            || self.config.quantum != new_cfg.quantum;
        if self.config.device != new_cfg.device {
            self.bypass_held = crate::lifecycle::BypassHeld::NONE;
        }
        // Another output pair or format list may pick another
        // channel count from the probe (it covers them all).
        let view_changed = self.config.output_channels != new_cfg.output_channels
            || self.config.formats != new_cfg.formats;
        self.config = *new_cfg;
        self.shared
            .quantum_48k
            .store(self.config.quantum, Ordering::Relaxed);
        // Only an edit that steers negotiation (or reopens
        // anyway) starts a new retry generation.
        self.desired_dsp = self.desired_dsp.next(
            self.config
                .desired_dsp(0)
                .keep_bypass(self.bypass_held.keep()),
            force_reopen,
        );
        let desired_gen = self.desired_dsp.generation;
        self.backend.formats = self.config.formats.clone();
        self.backend.channels = self.config.channels.max(1);
        self.backend.buffer_periods = self.config.buffer_periods.max(2);
        self.backend.config = self.config.clone();
        let same_device =
            self.backend.probed_device.as_deref() == Some(self.config.device.as_str());
        if view_changed
            && same_device
            && let Some(c) = self.backend.caps.take()
        {
            let c = self.config.caps_view(&c);
            self.shared.set_device_caps(Some(c.clone()));
            self.backend.caps = Some(c);
        }
        // Same device: restrict the new policy with the cached
        // probe right away. A new device is probed on reopen.
        let effective = match self.backend.refresh_effective(self.desired_dsp) {
            Some(Ok(p)) => {
                self.shared.set_effective_policy(Some(p.clone()));
                Some(p)
            }
            Some(Err(msg)) => {
                log::error!("{msg}");
                self.shared.clear_policies();
                self.shared.set_error(msg);
                None
            }
            None => None,
        };

        log::debug!(
            "ctrl UpdateConfig: desired_gen={desired_gen} force_reopen={force_reopen} target={:?} dsp_enabled={}",
            self.desired_dsp.rate_target,
            self.desired_dsp.dsp_enabled
        );

        push_or_queue_rt_cmd(
            &mut self.pending_rt_cmds,
            &mut self.ctrl_to_rt_tx,
            &self.cmd_efd,
            RtControlCmd::UpdateDesiredDsp(self.desired_dsp),
        );

        if let Some(eff) = effective
            && (rate_policy_changed
                || self
                    .published_policy
                    .due(&eff, &self.shared.sink_policies()))
        {
            self.published_policy
                .note(eff.clone(), self.shared.sink_policies());
            let _ = self.pw_tx.send(PwMsg::ApplyRatePolicy {
                policy: eff,
                last_rate: self.last_graph_rate,
            });
        }
        if !self.shared.pipewire_reconnecting() && std::mem::take(&mut self.reacquire_pending) {
            // The device change a superseded acquire waited for:
            // the new device is opened from scratch, no reopen.
            self.reacquire_pending = self.perform_acquire();
        } else {
            self.request_reopen(force_reopen);
        }
    }

    fn request_reopen(&mut self, force_reopen: bool) {
        if self.reopen_gate.ctrl_request_reopen(
            force_reopen,
            self.released_externally || self.awaiting_release_teardown,
            self.shared.state(),
        ) {
            self.shared.set_state(EngineState::Switching);
            self.shared.reopen_requested.store(true, Ordering::Release);
            self.cmd_efd.signal();
        }
    }

    fn on_bypass(&mut self, note: crate::lifecycle::BypassNote) {
        // A design that ran while its pair fell back to PipeWire
        // is done: the pair comes back (or stays out). Or an
        // edit made the designs obsolete: held pairs are
        // released (their new design is asked for when a client
        // moves the graph there again). Either way the arbiter
        // hears of it.
        if crate::lifecycle::bypass_note(
            &mut self.desired_dsp,
            &mut self.bypass_held,
            note,
            |keep| self.config.desired_dsp(0).keep_bypass(keep),
        ) {
            push_or_queue_rt_cmd(
                &mut self.pending_rt_cmds,
                &mut self.ctrl_to_rt_tx,
                &self.cmd_efd,
                RtControlCmd::UpdateDesiredDsp(self.desired_dsp),
            );
            if let Some(Ok(eff)) = self.backend.refresh_effective(self.desired_dsp) {
                self.shared.set_effective_policy(Some(eff.clone()));
                if self
                    .published_policy
                    .due(&eff, &self.shared.sink_policies())
                {
                    self.published_policy
                        .note(eff.clone(), self.shared.sink_policies());
                    let _ = self.pw_tx.send(PwMsg::ApplyRatePolicy {
                        policy: eff,
                        last_rate: self.last_graph_rate,
                    });
                }
            }
        }
    }

    fn on_release_device(&mut self, reply_tx: mpsc::SyncSender<Result<()>>) {
        if std::mem::take(&mut self.reacquire_pending) {
            finish_waiters(&mut self.pending_acquire_waiters, || {
                Err(PwError::Init("released during acquire".into()))
            });
        }
        if self.shared.state() == EngineState::Idle
            && !self.awaiting_release_teardown
            && self.lifecycle.reservation.is_none()
            && !self.lifecycle.output_held
        {
            let _ = reply_tx.send(Ok(()));
        } else {
            self.pending_release_waiters.push(reply_tx);
            if !self.awaiting_release_teardown {
                self.released_externally = true;
                self.awaiting_release_teardown = true;
                self.reopen_gate.ctrl_clear_for_release();
                self.shared.set_state(EngineState::Switching);
                push_or_queue_rt_cmd(
                    &mut self.pending_rt_cmds,
                    &mut self.ctrl_to_rt_tx,
                    &self.cmd_efd,
                    RtControlCmd::SuspendForRelease,
                );
            }
        }
    }

    fn on_acquire_device(&mut self, reply_tx: mpsc::SyncSender<Result<()>>) {
        if self.shared.pipewire_reconnecting() && !self.released_externally {
            let _ = reply_tx.send(Err(PwError::Init("Waiting for PipeWire".into())));
        } else if self.reacquire_pending {
            // Already acquiring (waiting for the device change).
            self.pending_acquire_waiters.push(reply_tx);
        } else if self.awaiting_release_teardown {
            // Release teardown is still in flight; queue acquire until
            // `ReleasedIdle` finishes full teardown.
            self.released_externally = false;
            self.pending_acquire_waiters.push(reply_tx);
        } else if matches!(self.shared.state(), EngineState::Idle | EngineState::Error) {
            self.released_externally = false;
            self.pending_acquire_waiters.push(reply_tx);
            self.reacquire_pending = self.perform_acquire();
        } else {
            let _ = reply_tx.send(Ok(()));
        }
    }

    fn drain_rt_events(&mut self) {
        while let Ok(ev) = self.rt_to_ctrl_rx.pop() {
            match ev {
                RtEvent::NeedReopen {
                    target_rate,
                    target_quantum,
                    target_sink,
                    old_alsa,
                    old_fds,
                    device_failed,
                } => self.on_need_reopen(
                    target_rate,
                    target_quantum,
                    target_sink,
                    old_alsa,
                    old_fds,
                    device_failed,
                ),
                RtEvent::ReleasedIdle { old_alsa, old_fds } => {
                    self.on_released_idle(old_alsa, old_fds)
                }
                RtEvent::Resumed => {
                    finish_waiters(&mut self.pending_acquire_waiters, || Ok(()));
                }
                RtEvent::PipeWireParked => {
                    if !self.released_externally {
                        self.pipewire_recovery
                            .get_or_insert_with(|| PipeWireRecovery {
                                backoff: crate::reconnect::RetryBackoff::new(Instant::now()),
                                pending: None,
                            });
                    }
                }
                RtEvent::RecycleBuffers {
                    old_fds,
                    old_dsp_cons,
                    old_direct_cons,
                    old_dsp_in,
                    old_direct_in,
                    old_out,
                } => {
                    drop(old_fds);
                    drop(old_dsp_cons);
                    drop(old_direct_cons);
                    drop(old_dsp_in);
                    drop(old_direct_in);
                    drop(old_out);
                }
                RtEvent::FatalError { msg } => self.on_fatal_error(msg),
            }
        }
    }

    fn retry_pipewire(&mut self) {
        if self.shared.stop.load(Ordering::Acquire)
            || self.released_externally
            || self.awaiting_release_teardown
        {
            return;
        }
        if !self.shared.pipewire_reconnecting() {
            self.pipewire_recovery = None;
            return;
        }
        let Some(recovery) = self.pipewire_recovery.as_mut() else {
            return;
        };
        let now = Instant::now();
        if let Some(pending) = recovery.pending.as_ref() {
            match pending.reply.try_recv() {
                Ok(Ok(stream)) => {
                    let pending = recovery
                        .pending
                        .take()
                        .expect("pending PipeWire connection");
                    self.pipewire_recovery = None;
                    push_or_queue_rt_cmd(
                        &mut self.pending_rt_cmds,
                        &mut self.ctrl_to_rt_tx,
                        &self.cmd_efd,
                        RtControlCmd::ReplacePipeWireStream {
                            stream,
                            dsp_cons: pending.dsp_cons,
                            direct_cons: pending.direct_cons,
                        },
                    );
                }
                Err(mpsc::TryRecvError::Empty) => {}
                Ok(Err(_)) | Err(mpsc::TryRecvError::Disconnected) => {
                    recovery.pending = None;
                    recovery.backoff.failed(now);
                }
            }
            return;
        }
        if !recovery.backoff.remaining(now).is_zero() {
            return;
        }
        let ring_samples = (RING_ALLOC_FRAMES * self.channels).max(32 * 1024);
        let (dsp_prod, dsp_cons) = rtrb::RingBuffer::new(ring_samples);
        let (direct_prod, direct_cons) = rtrb::RingBuffer::new(ring_samples);
        let (reply_tx, reply) = mpsc::sync_channel(1);
        let mut config = self.config.clone();
        if let Some(effective) = self.backend.effective.clone() {
            config.rate_policy = effective;
        }
        match self.pw_tx.send(PwMsg::Reconnect {
            config: Box::new(config),
            last_rate: self.last_graph_rate,
            dsp_prod,
            direct_prod,
            reply_tx,
        }) {
            Ok(()) => {
                recovery.pending = Some(PendingPipeWireStream {
                    reply,
                    dsp_cons,
                    direct_cons,
                })
            }
            Err(_) => recovery.backoff.failed(now),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn on_need_reopen(
        &mut self,
        target_rate: u32,
        target_quantum: u32,
        target_sink: SinkChoice,
        old_alsa: Option<Box<AlsaOutput>>,
        old_fds: Vec<libc::pollfd>,
        device_failed: bool,
    ) {
        drop(old_fds);
        if self.shared.stop.load(Ordering::Acquire)
            || self.released_externally
            || self.awaiting_release_teardown
        {
            if let Some(out) = old_alsa {
                self.backend.close_output(out);
            }
            self.lifecycle.output_held = false;
            return;
        }
        if device_failed {
            log::warn!(
                "output device '{}' stopped working; opening it again",
                self.config.device
            );
        }
        let awaiting_cfg = self.reopen_gate.ctrl_take_awaiting_cfg();
        // A rate-driven reopen can service the latest output edit too.
        self.shared.reopen_requested.store(false, Ordering::Release);

        let eff_rate = if awaiting_cfg && !self.config.rate_policy.follow_source {
            self.backend
                .effective
                .as_ref()
                .map_or(self.config.rate_policy.default_rate, |p| p.default_rate)
                .max(8_000)
        } else {
            target_rate
        };
        // On a rate change the graph can still carry the previous
        // latency fraction. Open for the new rate's nominal target.
        let q = if awaiting_cfg || eff_rate != self.last_graph_rate || target_quantum < 32 {
            scaled_quantum(self.config.quantum, eff_rate)
        } else {
            target_quantum
        };

        log::debug!(
            "ctrl NeedReopen: awaiting_cfg={awaiting_cfg} eff_rate={eff_rate} q={q} sink={target_sink:?} desired_gen={}",
            self.desired_dsp.generation
        );

        let mut opener = DeviceOpen {
            lifecycle: &mut self.lifecycle,
            backend: &mut self.backend,
            old: old_alsa,
            config: &self.config,
            shared: &self.shared,
            pw_tx: &self.pw_tx,
            published: &mut self.published_policy,
            on_negotiated: self.on_negotiated.as_ref(),
            graph_rate: eff_rate,
            quantum: q,
            sink: target_sink,
        };
        let base = |keep| self.config.desired_dsp(0).keep_bypass(keep);
        match crate::lifecycle::open_and_keep(
            &mut opener,
            &mut self.desired_dsp,
            &mut self.bypass_held,
            base,
        ) {
            Ok((opened, (negotiated, negotiated_key))) => {
                // The backend may have moved the graph to a rate
                // the (new) device can play.
                let eff_rate = opened.graph_rate;
                let q = opened.quantum;
                let new_alsa = opened.output;
                let actual_ratio = opened.actual_ratio;
                let new_params = new_alsa.params();
                let new_fds = new_alsa.poll_descriptors().unwrap_or_default();
                self.last_graph_rate = eff_rate;
                self.last_ratio = actual_ratio;
                self.last_quantum = q;

                self.shared
                    .format
                    .store(format_to_u8(Some(new_params.format)), Ordering::Release);
                self.shared.graph_rate.store(eff_rate, Ordering::Release);
                self.shared
                    .output_rate
                    .store(new_params.rate, Ordering::Release);
                self.shared
                    .ratio
                    .store(actual_ratio.to_bits(), Ordering::Release);
                self.shared.quantum.store(
                    actual_ratio
                        .scale_to_input(new_params.period_frames)
                        .max(32),
                    Ordering::Release,
                );
                self.shared.clear_error();
                self.shared.clear_chain_warning();

                // A new device (or a graph PipeWire left at a rate
                // the device cannot play): publish the restricted
                // rates and force the rate we opened at.
                if let Some(eff) = self.backend.effective.clone()
                    && (self
                        .published_policy
                        .due(&eff, &self.shared.sink_policies())
                        || eff_rate != target_rate)
                {
                    self.published_policy
                        .note(eff.clone(), self.shared.sink_policies());
                    let _ = self.pw_tx.send(PwMsg::ApplyRatePolicy {
                        policy: eff,
                        last_rate: eff_rate,
                    });
                }

                if negotiated.superseded {
                    // The engine moved to another device while
                    // this one reopened: never resume it. The
                    // queued config change reopens on the new
                    // device (no mixer was written here).
                    log::info!(
                        "reopen of '{}' superseded by a device change",
                        self.config.device
                    );
                    drop(new_fds);
                    self.backend.close_output(new_alsa);
                    self.lifecycle.output_held = false;
                    push_or_queue_rt_cmd(
                        &mut self.pending_rt_cmds,
                        &mut self.ctrl_to_rt_tx,
                        &self.cmd_efd,
                        RtControlCmd::ReopenAborted,
                    );
                    return;
                }
                let (required_chain_seq, hold_error) = apply_negotiated_chain(
                    negotiated,
                    &self.shared,
                    &mut self.pending_acquire_waiters,
                );

                let needed_in = (actual_ratio.scale_to_input(new_params.buffer_frames) + 2)
                    .max(4096) as usize
                    * self.channels;
                let (dsp_in_buf, direct_in_buf, out_buf) = maybe_grow_buffers(
                    needed_in,
                    actual_ratio,
                    &mut self.in_cap,
                    &mut self.out_cap,
                );

                let fade_in_frames = ((new_params.rate as usize) * FADE_MS) / 1000;
                self.shared.set_open_key(negotiated_key);
                if self.lost.is_some() {
                    log::info!(
                        "output device '{}' is back; playing on it",
                        self.config.device
                    );
                }
                end_waiting(&self.shared, &mut self.lost, &self.config.device);
                self.presence.reset();
                push_or_queue_rt_cmd(
                    &mut self.pending_rt_cmds,
                    &mut self.ctrl_to_rt_tx,
                    &self.cmd_efd,
                    RtControlCmd::Resume {
                        alsa: new_alsa,
                        alsa_fds: new_fds,
                        params: new_params,
                        graph_rate: eff_rate,
                        actual_ratio,
                        target_sink,
                        desired_dsp: self.desired_dsp,
                        negotiated_key,
                        required_chain_seq,
                        hold_error,
                        new_driver_stream: None,
                        new_dsp_cons: None,
                        new_direct_cons: None,
                        dsp_in_buf,
                        direct_in_buf,
                        out_buf,
                        fade_in_frames,
                    },
                );
            }
            Err(msg) => {
                run_release_hook(&self.shared, ReleaseKind::Lost, &self.config.device);
                self.backend.reprobe_after_failure(&self.config.device);
                self.shared.clear_negotiation(&self.config.device);
                // A device that went (or is not there) is
                // waited for, and one that failed and keeps
                // failing is retried; the sinks stay up on the
                // engine's own clock meanwhile.
                let present = device_present(&self.config.device);
                if device_failed || self.lost.is_some() || !present {
                    match self.lost.as_mut() {
                        Some(l) => l.present = present,
                        None => {
                            self.lost = Some(LostDevice::new(present, Instant::now()));
                        }
                    }
                    self.shared.device_missing.store(true, Ordering::Release);
                    if present {
                        log::warn!("Reopening '{}' failed: {msg}; retrying", self.config.device);
                        self.shared.set_error(format!("{msg} (retrying)"));
                    } else {
                        log::warn!(
                            "output device '{}' is gone; waiting for it",
                            self.config.device
                        );
                        self.shared.set_error(waiting_text(&self.config.device));
                    }
                } else {
                    log::error!("Reopening '{}' failed: {msg}", self.config.device);
                    self.shared.set_error(msg);
                }
                push_or_queue_rt_cmd(
                    &mut self.pending_rt_cmds,
                    &mut self.ctrl_to_rt_tx,
                    &self.cmd_efd,
                    RtControlCmd::ReopenAborted,
                );
            }
        }
    }

    fn on_released_idle(&mut self, old_alsa: Option<Box<AlsaOutput>>, old_fds: Vec<libc::pollfd>) {
        drop(old_fds);
        self.pipewire_recovery = None;
        self.shared.reopen_requested.store(false, Ordering::Release);
        // Released on request: no longer waiting for the device
        // (taking it back opens it from scratch).
        end_waiting(&self.shared, &mut self.lost, &self.config.device);
        // Re-probe on the next acquire: the device may have changed.
        self.backend.invalidate_caps();
        let (ack_tx, ack_rx) = mpsc::sync_channel::<Result<()>>(1);
        let should_acquire = complete_release_teardown(
            &mut self.backend,
            &mut self.lifecycle,
            &self.shared,
            old_alsa,
            &mut self.awaiting_release_teardown,
            self.released_externally,
            &mut self.pending_release_waiters,
            &mut self.pending_acquire_waiters,
            || {
                self.pw_tx
                    .send(PwMsg::DisconnectAndRestore { ack_tx })
                    .map_err(|_| {
                        PwError::Init("PipeWire loop channel closed during release teardown".into())
                    })?;
                match ack_rx.recv_timeout(Duration::from_secs(3)) {
                    Ok(res) => res,
                    Err(mpsc::RecvTimeoutError::Timeout) => Err(PwError::Init(
                        "Timed out waiting for PipeWire release teardown acknowledgement".into(),
                    )),
                    Err(mpsc::RecvTimeoutError::Disconnected) => Err(PwError::Init(
                        "PipeWire loop disconnected before acknowledging release teardown".into(),
                    )),
                }
            },
        );

        if self.shared.state() == EngineState::Idle {
            let loss = self.shared.pipewire_loss.load(Ordering::Acquire);
            self.shared.pipewire_ready.store(loss, Ordering::Release);
        }
        if should_acquire {
            self.reacquire_pending = self.perform_acquire();
        }
    }

    fn on_fatal_error(&mut self, msg: &'static str) {
        log::error!("audio thread stopped on '{}': {msg}", self.config.device);
        self.shared.set_error(msg);
        finish_waiters(&mut self.pending_acquire_waiters, || {
            Err(PwError::Init(msg.to_string()))
        });
        finish_waiters(&mut self.pending_release_waiters, || {
            Err(PwError::Init(msg.to_string()))
        });
    }

    /// Open the device from scratch (an acquire, or the acquire a
    /// superseded one waited for), and hand it to the RT thread. Returns
    /// whether the engine refused the open as superseded.
    fn perform_acquire(&mut self) -> bool {
        self.shared.clear_error();
        self.shared.clear_chain_warning();
        self.shared
            .release_requested
            .store(false, Ordering::Release);
        self.shared.set_state(EngineState::Switching);

        let active_sink = sink_from_u8(self.shared.active_sink.load(Ordering::Acquire))
            .unwrap_or(SinkChoice::Dsp);
        let q = scaled_quantum(self.config.quantum, self.last_graph_rate);
        let mut opener = DeviceOpen {
            lifecycle: &mut self.lifecycle,
            backend: &mut self.backend,
            old: None,
            config: &self.config,
            shared: &self.shared,
            pw_tx: &self.pw_tx,
            published: &mut self.published_policy,
            on_negotiated: self.on_negotiated.as_ref(),
            graph_rate: self.last_graph_rate,
            quantum: q,
            sink: active_sink,
        };
        // The control loop keeps the config the open ran with (a
        // fallback's, with the pair held back) before anything resumes.
        let base = |keep| self.config.desired_dsp(0).keep_bypass(keep);
        let (opened, negotiated, negotiated_key) = match crate::lifecycle::open_and_keep(
            &mut opener,
            &mut self.desired_dsp,
            &mut self.bypass_held,
            base,
        ) {
            Ok((o, (n, k))) => (o, n, k),
            Err(msg) => {
                run_release_hook(&self.shared, ReleaseKind::Lost, &self.config.device);
                self.backend.reprobe_after_failure(&self.config.device);
                self.shared.clear_negotiation(&self.config.device);
                self.shared.set_error(msg.clone());
                finish_waiters(&mut self.pending_acquire_waiters, || {
                    Err(PwError::Init(msg.clone()))
                });
                return false;
            }
        };

        let alsa = opened.output;
        let actual_ratio = opened.actual_ratio;
        let last_graph_rate = opened.graph_rate;
        let q = opened.quantum;
        self.last_graph_rate = last_graph_rate;
        let params = alsa.params();
        let fds = alsa.poll_descriptors().unwrap_or_default();
        self.last_ratio = actual_ratio;
        self.last_quantum = q;
        self.shared
            .format
            .store(format_to_u8(Some(params.format)), Ordering::Release);
        self.shared
            .graph_rate
            .store(last_graph_rate, Ordering::Release);
        self.shared
            .output_rate
            .store(params.rate, Ordering::Release);
        self.shared
            .ratio
            .store(actual_ratio.to_bits(), Ordering::Release);
        self.shared.quantum.store(
            actual_ratio.scale_to_input(params.period_frames).max(32),
            Ordering::Release,
        );

        if negotiated.superseded {
            // The engine moved to another device while this one opened;
            // its config change is queued: acquire again with it.
            log::info!(
                "acquire of '{}' superseded by a device change; acquiring again",
                self.config.device
            );
            run_release_hook(&self.shared, ReleaseKind::HandOver, &self.config.device);
            self.backend.close_output(alsa);
            self.lifecycle.output_held = false;
            self.lifecycle.release_reservation(&mut self.backend);
            self.lifecycle.active_device = None;
            self.lifecycle.state = EngineState::Idle;
            self.shared.set_state(EngineState::Idle);
            return true;
        }
        let (required_chain_seq, hold_error) =
            apply_negotiated_chain(negotiated, &self.shared, &mut self.pending_acquire_waiters);
        let needed_in = (actual_ratio.scale_to_input(params.buffer_frames) + 2).max(4096) as usize
            * self.channels;
        let (dsp_in_buf, direct_in_buf, out_buf) =
            maybe_grow_buffers(needed_in, actual_ratio, &mut self.in_cap, &mut self.out_cap);

        let ring_samples = (RING_ALLOC_FRAMES * self.channels).max(32 * 1024);
        let (dsp_prod, dsp_cons) = rtrb::RingBuffer::<f32>::new(ring_samples);
        let (direct_prod, direct_cons) = rtrb::RingBuffer::<f32>::new(ring_samples);
        let (reply_tx, reply_rx) = mpsc::sync_channel::<Result<SendRawStream>>(1);
        // The new session publishes the device-restricted rates.
        let mut pw_config = self.config.clone();
        if let Some(eff) = self.backend.effective.clone() {
            pw_config.rate_policy = eff;
        }
        self.published_policy
            .note(pw_config.rate_policy.clone(), self.shared.sink_policies());
        let _ = self.pw_tx.send(PwMsg::Reconnect {
            config: Box::new(pw_config),
            last_rate: last_graph_rate,
            dsp_prod,
            direct_prod,
            reply_tx,
        });
        let new_raw = match reply_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(raw)) => raw,
            Ok(Err(e)) => {
                // Negotiation already told the engine it holds the DAC.
                run_release_hook(&self.shared, ReleaseKind::HandOver, &self.config.device);
                self.backend.close_output(alsa);
                self.lifecycle.output_held = false;
                self.lifecycle.release_reservation(&mut self.backend);
                self.lifecycle.active_device = None;
                self.lifecycle.state = EngineState::Error;
                let msg = format!("PipeWire reconnect failed: {e}");
                self.shared.set_error(msg.clone());
                finish_waiters(&mut self.pending_acquire_waiters, || {
                    Err(PwError::Init(msg.clone()))
                });
                return false;
            }
            Err(e) => {
                run_release_hook(&self.shared, ReleaseKind::HandOver, &self.config.device);
                self.backend.close_output(alsa);
                self.lifecycle.output_held = false;
                self.lifecycle.release_reservation(&mut self.backend);
                self.lifecycle.active_device = None;
                self.lifecycle.state = EngineState::Error;
                let msg = format!("PipeWire reconnect timed out: {e}");
                self.shared.set_error(msg.clone());
                finish_waiters(&mut self.pending_acquire_waiters, || {
                    Err(PwError::Init(msg.clone()))
                });
                return false;
            }
        };

        let fade_in_frames = ((params.rate as usize) * FADE_MS) / 1000;
        self.shared.set_open_key(negotiated_key);
        // Opened again: not waiting for it any more (the control loop ends
        // its `lost` watch on seeing this).
        self.shared.device_missing.store(false, Ordering::Release);
        self.shared.device_gone.store(false, Ordering::Release);
        self.shared
            .clear_error_if(&waiting_text(&self.config.device));
        push_or_queue_rt_cmd(
            &mut self.pending_rt_cmds,
            &mut self.ctrl_to_rt_tx,
            &self.cmd_efd,
            RtControlCmd::Resume {
                alsa,
                alsa_fds: fds,
                params,
                graph_rate: last_graph_rate,
                actual_ratio,
                target_sink: active_sink,
                desired_dsp: self.desired_dsp,
                negotiated_key,
                required_chain_seq,
                hold_error,
                new_driver_stream: Some(new_raw),
                new_dsp_cons: Some(dsp_cons),
                new_direct_cons: Some(direct_cons),
                dsp_in_buf,
                direct_in_buf,
                out_buf,
                fade_in_frames,
            },
        );
        false
    }

    /// Housekeeping between turns: underruns, the RT promotion, alsa-lib's
    /// own errors, then wait for the next command.
    fn tick(&mut self) {
        let _ = (self.last_ratio, self.last_quantum);
        log_new_xruns(&self.shared, &mut self.logged_xruns);
        self.repromote.tick(
            &self.shared.rt,
            self.config.rt_priority,
            f64::from_bits(self.shared.dsp_load_bits.load(Ordering::Relaxed)),
            self.shared.xruns.load(Ordering::Relaxed),
        );
        log_new_alsa_lib_errors(alsa_lib_errors(), &mut self.logged_alsa_lib);

        let mut pfd = [libc::pollfd {
            fd: self.ctrl_efd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        }];
        unsafe {
            libc::poll(pfd.as_mut_ptr(), 1, 50);
        }
        self.ctrl_efd.drain();
    }

    /// Stopping: answer everyone still waiting and give the reservation back.
    fn finish(&mut self) {
        finish_waiters(&mut self.pending_release_waiters, || {
            Err(PwError::Init("driver stopping".into()))
        });
        finish_waiters(&mut self.pending_acquire_waiters, || {
            Err(PwError::Init("driver stopping".into()))
        });
        self.pending_rt_cmds.clear();

        while let Ok(ev) = self.rt_to_ctrl_rx.pop() {
            match ev {
                RtEvent::NeedReopen { old_alsa, .. } | RtEvent::ReleasedIdle { old_alsa, .. } => {
                    if let Some(out) = old_alsa {
                        self.backend.close_output(out);
                    }
                }
                _ => {}
            }
        }
        release_on_stop(&mut self.backend, &mut self.lifecycle, &self.shared);
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn run_control_thread(
    config: EngineDriverConfig,
    init_desired: DesiredDspConfig,
    init_bypass_held: crate::lifecycle::BypassHeld,
    channels: usize,
    init_rate: u32,
    init_actual_ratio: RateRatio,
    init_caps: Option<DeviceCapabilities>,
    init_effective: RatePolicy,
    init_reservation: Option<(u32, DeviceReservation)>,
    init_missing: bool,
    shared: Arc<SharedEngineState>,
    cmd_efd: Arc<EventFd>,
    ctrl_efd: Arc<EventFd>,
    ctrl_req_rx: mpsc::Receiver<CtrlReq>,
    ctrl_to_rt_tx: rtrb::Producer<RtControlCmd>,
    rt_to_ctrl_rx: rtrb::Consumer<RtEvent>,
    pw_tx: pw::channel::Sender<PwMsg>,
    on_negotiated: Option<RatioNegotiator>,
) {
    ControlThread::new(
        config,
        init_desired,
        init_bypass_held,
        channels,
        init_rate,
        init_actual_ratio,
        init_caps,
        init_effective,
        init_reservation,
        init_missing,
        shared,
        cmd_efd,
        ctrl_efd,
        ctrl_req_rx,
        ctrl_to_rt_tx,
        rt_to_ctrl_rx,
        pw_tx,
        on_negotiated,
    )
    .run();
}

/// Stopping: playback has stopped (the output thread is joined) and the
/// reservation is still ours, so the engine gets the same hand-over as on a
/// release, before the reservation goes.
pub(crate) fn release_on_stop<B: DeviceBackend>(
    backend: &mut B,
    lifecycle: &mut DeviceLifecycle<B>,
    shared: &SharedEngineState,
) {
    if (lifecycle.reservation.is_some() || lifecycle.output_held)
        && let Some(device) = lifecycle.active_device.clone()
    {
        run_release_hook(shared, ReleaseKind::HandOver, &device);
    }
    lifecycle.release_reservation(backend);
}

pub(crate) type GrowthBuffers = (Option<Vec<f32>>, Option<Vec<f32>>, Option<Vec<i32>>);

pub(crate) fn maybe_grow_buffers(
    needed_in: usize,
    actual_ratio: RateRatio,
    in_cap: &mut usize,
    out_cap: &mut usize,
) -> GrowthBuffers {
    // `needed_in` counts samples of whole frames; one extra output frame per
    // channel covers the rounding of a rational ratio.
    let needed_out = actual_ratio.max_frames_out(needed_in) + 64;
    let (dsp_in, direct_in) = if needed_in > *in_cap {
        *in_cap = needed_in;
        (Some(vec![0.0f32; *in_cap]), Some(vec![0.0f32; *in_cap]))
    } else {
        (None, None)
    };
    let out = if needed_out > *out_cap {
        *out_cap = needed_out;
        Some(vec![0i32; *out_cap])
    } else {
        None
    };
    (dsp_in, direct_in, out)
}

#[cfg(test)]
mod pipewire_recovery_tests {
    use super::*;

    fn parked_control(
        config: &EngineDriverConfig,
    ) -> (
        ControlThread,
        rtrb::Consumer<RtControlCmd>,
        pw::channel::Receiver<PwMsg>,
    ) {
        let shared = Arc::new(SharedEngineState::new(config));
        let cmd_efd = Arc::new(EventFd::new().unwrap());
        let ctrl_efd = Arc::new(EventFd::new().unwrap());
        let (_req_tx, req_rx) = mpsc::channel();
        let (rt_cmds, read_cmds) = rtrb::RingBuffer::new(8);
        let (mut rt_events, read_events) = rtrb::RingBuffer::new(8);
        let (pw_tx, pw_rx) = pw::channel::channel();
        let mut control = ControlThread::new(
            config.clone(),
            config.desired_dsp(0),
            crate::lifecycle::BypassHeld::NONE,
            config.channels as usize,
            config.rate_policy.default_rate,
            RateRatio::ONE,
            None,
            config.rate_policy.clone(),
            None,
            false,
            Arc::clone(&shared),
            cmd_efd,
            ctrl_efd,
            req_rx,
            rt_cmds,
            read_events,
            pw_tx,
            None,
        );

        assert!(record_connection_loss(
            &shared,
            &std::cell::Cell::new(false),
            pw::core::PW_ID_CORE,
            -libc::EPIPE,
        ));
        assert!(rt_events.push(RtEvent::PipeWireParked).is_ok());
        control.drain_rt_events();
        (control, read_cmds, pw_rx)
    }

    #[test]
    fn release_and_quit_preempt_a_due_reconnect() {
        let (mut control, mut read_cmds, _pw_rx) = parked_control(&EngineDriverConfig::default());
        let shared = Arc::clone(&control.shared);
        let recovery = control.pipewire_recovery.as_mut().unwrap();
        recovery.backoff =
            crate::reconnect::RetryBackoff::new(Instant::now() - Duration::from_secs(1));
        assert!(control.lifecycle.output_held);

        shared.stop.store(true, Ordering::Release);
        control.retry_pipewire();
        assert!(
            control
                .pipewire_recovery
                .as_ref()
                .unwrap()
                .pending
                .is_none()
        );

        shared.stop.store(false, Ordering::Release);
        shared.release_requested.store(true, Ordering::Release);
        control.check_external_release();
        let (reply, _result) = mpsc::sync_channel(1);
        control.on_release_device(reply);
        control.retry_pipewire();
        assert!(control.awaiting_release_teardown);
        assert!(matches!(
            read_cmds.pop(),
            Ok(RtControlCmd::SuspendForRelease)
        ));
        assert!(
            control
                .pipewire_recovery
                .as_ref()
                .unwrap()
                .pending
                .is_none()
        );
    }

    #[test]
    fn device_edit_between_pipewire_reply_and_rt_handoff_requests_reopen() {
        let config = EngineDriverConfig::default();
        let (mut control, mut read_cmds, _pw_rx) = parked_control(&config);
        let shared = Arc::clone(&control.shared);

        let (reply_tx, reply) = mpsc::sync_channel(1);
        let (_dsp_prod, dsp_cons) = rtrb::RingBuffer::new(8);
        let (_direct_prod, direct_cons) = rtrb::RingBuffer::new(8);
        let raw = SendRawStream(std::ptr::NonNull::dangling(), 1);
        reply_tx.send(Ok(raw)).unwrap();
        control.pipewire_recovery.as_mut().unwrap().pending = Some(PendingPipeWireStream {
            reply,
            dsp_cons,
            direct_cons,
        });
        control.retry_pipewire();
        assert!(matches!(
            read_cmds.pop(),
            Ok(RtControlCmd::ReplacePipeWireStream { .. })
        ));

        let mut next = config;
        next.device = "hw:CARD=USB,DEV=0".into();
        control.on_update_config(Box::new(next), true);
        assert!(
            !shared.take_output_reopen(true),
            "the audio thread is still parked"
        );
        assert!(matches!(
            read_cmds.pop(),
            Ok(RtControlCmd::UpdateDesiredDsp(_))
        ));

        // Simulate the RT thread installing the queued stream.
        shared.pipewire_ready.store(1, Ordering::Release);
        assert!(!shared.pipewire_reconnecting());
        control.retry_pipewire();
        assert!(
            shared.take_output_reopen(false),
            "reopen before the first playback iteration"
        );
        assert!(!shared.take_output_reopen(false));
    }
}
