//! Control thread: scheduling, request dispatch, and control-to-RT commands.

mod recovery;

use super::*;
use crate::clock::EventFd;
use crate::error::{PwError, Result};
use crate::lifecycle::{DesiredDspConfig, DeviceBackend, DeviceLifecycle, ReopenGate};
use audivane_io_alsa::{DeviceReservation, alsa_lib_errors};
use audivane_protocol::RateRatio;
use audivane_protocol::ipc::{DeviceCapabilities, EngineState, RatePolicy, SinkChoice};
use pipewire as pw;
use recovery::{LostDevice, PipeWireRecovery, PresenceWatch, release_on_stop};
use std::collections::VecDeque;
use std::sync::atomic::Ordering;
use std::sync::{Arc, mpsc};
use std::time::Instant;

/// `status.error` while the engine waits for its device: "USB is not
/// connected." (the card name of a `hw:CARD=…` id, else the id).
pub fn waiting_text(device: &str) -> String {
    let name = device
        .split_once("CARD=")
        .map_or(device, |(_, rest)| rest.split(',').next().unwrap_or(rest));
    format!("{name} is not connected.")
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
    yield_group_on_release: bool,
    keep_awake_configured: bool,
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
            keep_awake_configured: config.keep_dac_awake,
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
            yield_group_on_release: false,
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
        self.flush_pending_rt_cmds();
        self.poll_output();

        // 1. Check ReserveDevice1 external release request.
        self.check_external_release();

        // 2. Drain requests from EngineDriverHandle (apply / release / acquire).
        self.drain_requests();

        // 3. Process RT events (NeedReopen / ReleasedIdle / Resumed / RecycleBuffers / FatalError).
        self.drain_rt_events();
        self.retry_pipewire();

        self.tick();
    }

    fn flush_pending_rt_cmds(&mut self) {
        let mut pushed_any = false;
        while let Some(cmd) = self.pending_rt_cmds.pop_front() {
            match self.ctrl_to_rt_tx.push(cmd) {
                Ok(()) => pushed_any = true,
                Err(rtrb::PushError::Full(returned)) => {
                    self.pending_rt_cmds.push_front(returned);
                    break;
                }
            }
        }
        if pushed_any {
            self.cmd_efd.signal();
        }
    }

    fn push_rt_cmd(&mut self, cmd: RtControlCmd) {
        self.flush_pending_rt_cmds();
        if self.pending_rt_cmds.is_empty() {
            if let Err(rtrb::PushError::Full(returned)) = self.ctrl_to_rt_tx.push(cmd) {
                self.pending_rt_cmds.push_back(returned);
            }
        } else {
            self.pending_rt_cmds.push_back(cmd);
        }
        self.cmd_efd.signal();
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
        self.keep_awake_configured |= self.config.keep_dac_awake;
        self.shared
            .keep_dac_awake
            .store(self.config.keep_dac_awake, Ordering::Release);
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

        self.push_rt_cmd(RtControlCmd::UpdateDesiredDsp(self.desired_dsp));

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
            self.push_rt_cmd(RtControlCmd::UpdateDesiredDsp(self.desired_dsp));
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
                    if !self.pending_acquire_waiters.is_empty() && !self.awaiting_release_teardown {
                        self.rearm_output_group();
                    }
                    finish_waiters(&mut self.pending_acquire_waiters, || Ok(()));
                }
                RtEvent::PipeWireParked => self.on_pipewire_parked(),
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
