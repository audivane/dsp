//! Control-side device presence, release, acquire, and recovery.

use super::*;
use audivane_io_alsa::AlsaOutput;
use audivane_io_core::varispeed::sched::RING_ALLOC_FRAMES;
use std::time::Duration;

/// How often the control thread looks for a missing device.
const DEVICE_POLL: Duration = Duration::from_millis(500);
/// Retries of a device that is there but fails to open after a loss:
/// first after this long, doubling up to [`DEVICE_RETRY_MAX`].
const DEVICE_RETRY_FIRST: Duration = Duration::from_secs(1);
const DEVICE_RETRY_MAX: Duration = Duration::from_secs(30);

/// The control thread's watch on the device it holds open: `/proc/asound`
/// every [`DEVICE_POLL`]. ALSA only reports an unplug to a device that
/// plays, so between tracks this is what notices it. The device counts as
/// gone only after this watch saw it there, so a name it cannot resolve
/// never takes a working device away.
#[derive(Debug)]
pub(super) struct PresenceWatch {
    next: Instant,
    seen: bool,
}

impl PresenceWatch {
    pub(super) fn new(now: Instant) -> Self {
        Self {
            next: now,
            seen: false,
        }
    }

    /// Forget what was seen (no output held, or a new one).
    fn reset(&mut self) {
        self.seen = false;
    }

    /// `Some(gone)` when a look is due at `now`; `present` is asked then.
    fn look(&mut self, now: Instant, present: impl FnOnce() -> bool) -> Option<bool> {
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
fn end_waiting(shared: &SharedEngineState, lost: &mut Option<LostDevice>, device: &str) {
    *lost = None;
    shared.device_missing.store(false, Ordering::Release);
    shared.device_gone.store(false, Ordering::Release);
    shared.clear_error_if(&waiting_text(device));
}

/// The control thread's view of a lost device: it waits for the device to
/// appear (missing), or retries a present one that keeps failing.
#[derive(Debug)]
pub(super) struct LostDevice {
    /// When to look (or retry) next.
    next: Instant,
    /// The wait before the next retry of a present device.
    backoff: Duration,
    /// Whether it was there at the last look.
    present: bool,
}

impl LostDevice {
    pub(super) fn new(present: bool, now: Instant) -> Self {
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
    fn due(&mut self, present: bool, now: Instant) -> bool {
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

/// Whether a failed reopen enters the lost-device wait/retry: a device
/// that went (or is not there) is waited for, one that failed and keeps
/// failing is retried, and a present device whose failure was transient
/// (see [`DeviceBackend::last_open_transient`]) is retried the same way.
/// A present device with a capability/permanent failure is not: it stays
/// in `Error` until something else changes.
fn reopen_failure_waits(
    device_failed: bool,
    already_lost: bool,
    present: bool,
    transient: bool,
) -> bool {
    device_failed || already_lost || !present || (transient && present)
}

struct PendingPipeWireStream {
    reply: mpsc::Receiver<Result<SendRawStream>>,
    dsp_cons: rtrb::Consumer<f32>,
    direct_cons: rtrb::Consumer<f32>,
}

pub(super) struct PipeWireRecovery {
    backoff: crate::reconnect::RetryBackoff,
    pending: Option<PendingPipeWireStream>,
}

impl ControlThread {
    pub(super) fn poll_output(&mut self) {
        // A reacquire opened the device again (`device_missing` cleared).
        if self.lost.is_some() && !self.shared.device_missing.load(Ordering::Acquire) {
            self.lost = None;
        }
        self.watch_presence();
        self.retry_lost_device();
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
                    .look(Instant::now(), || self.shared.output_device_present(device))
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
                let present = self.shared.output_device_present(&self.config.device);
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

    pub(super) fn check_external_release(&mut self) {
        let ext_rel = self.shared.release_requested.load(Ordering::Acquire)
            || self.lifecycle.reservation_release_requested(&self.backend);
        if ext_rel && !self.released_externally && !self.awaiting_release_teardown {
            self.released_externally = true;
            self.awaiting_release_teardown = true;
            self.yield_group_on_release = self.config.keep_dac_awake;
            self.reopen_gate.ctrl_clear_for_release();
            log::info!("ReserveDevice1 release requested: suspending DAC and idling");
            self.shared.set_state(EngineState::Switching);
            self.push_rt_cmd(RtControlCmd::SuspendForRelease);
        }
    }

    pub(super) fn on_release_device(&mut self, reply_tx: mpsc::SyncSender<Result<()>>) {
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
            if self.config.keep_dac_awake {
                run_release_hook(&self.shared, ReleaseKind::YieldGroup, &self.config.device);
            }
            let _ = reply_tx.send(Ok(()));
        } else {
            self.pending_release_waiters.push(reply_tx);
            self.yield_group_on_release |= self.config.keep_dac_awake;
            if !self.awaiting_release_teardown {
                self.released_externally = true;
                self.awaiting_release_teardown = true;
                self.reopen_gate.ctrl_clear_for_release();
                if self.config.keep_dac_awake {
                    self.shared.release_requested.store(true, Ordering::Release);
                }
                self.shared.set_state(EngineState::Switching);
                self.push_rt_cmd(RtControlCmd::SuspendForRelease);
            }
        }
    }

    pub(super) fn on_acquire_device(&mut self, reply_tx: mpsc::SyncSender<Result<()>>) {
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
            self.rearm_output_group();
            let _ = reply_tx.send(Ok(()));
        }
    }

    pub(super) fn rearm_output_group(&self) {
        if self.keep_awake_configured {
            run_release_hook(&self.shared, ReleaseKind::RearmGroup, &self.config.device);
        }
    }

    pub(super) fn on_pipewire_parked(&mut self) {
        if !self.released_externally {
            self.pipewire_recovery
                .get_or_insert_with(|| PipeWireRecovery {
                    backoff: crate::reconnect::RetryBackoff::new(Instant::now()),
                    pending: None,
                });
        }
    }

    pub(super) fn retry_pipewire(&mut self) {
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
                    self.push_rt_cmd(RtControlCmd::ReplacePipeWireStream {
                        stream,
                        dsp_cons: pending.dsp_cons,
                        direct_cons: pending.direct_cons,
                    });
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
    pub(super) fn on_need_reopen(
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
                    // A newer output request is queued. Close this
                    // open before resuming it.
                    log::info!(
                        "reopen of '{}' superseded by a newer output request",
                        self.config.device
                    );
                    drop(new_fds);
                    self.backend.close_output(new_alsa);
                    self.lifecycle.output_held = false;
                    self.push_rt_cmd(RtControlCmd::ReopenAborted);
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
                self.push_rt_cmd(RtControlCmd::Resume {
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
                });
            }
            Err(msg) => {
                // Capture before the reprobe: it probes again (and may
                // fail itself), which must not change the classification
                // of the failure being handled.
                let transient = self.backend.last_open_transient();
                run_release_hook(&self.shared, ReleaseKind::Lost, &self.config.device);
                self.backend.reprobe_after_failure(&self.config.device);
                self.shared.clear_negotiation(&self.config.device);
                // A device that went (or is not there) is
                // waited for, and one that failed and keeps
                // failing is retried; the sinks stay up on the
                // engine's own clock meanwhile.
                let present = self.shared.output_device_present(&self.config.device);
                if reopen_failure_waits(device_failed, self.lost.is_some(), present, transient) {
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
                self.push_rt_cmd(RtControlCmd::ReopenAborted);
            }
        }
    }

    pub(super) fn on_released_idle(
        &mut self,
        old_alsa: Option<Box<AlsaOutput>>,
        old_fds: Vec<libc::pollfd>,
    ) {
        if std::mem::take(&mut self.yield_group_on_release) {
            run_release_hook(&self.shared, ReleaseKind::YieldGroup, &self.config.device);
        }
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

    pub(super) fn on_fatal_error(&mut self, msg: &'static str) {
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
    pub(super) fn perform_acquire(&mut self) -> bool {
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
            // A newer output request is queued. Acquire again with it.
            log::info!(
                "acquire of '{}' superseded by a newer output request; acquiring again",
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
        self.push_rt_cmd(RtControlCmd::Resume {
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
        });
        false
    }
}

/// Stopping: playback has stopped (the output thread is joined) and the
/// reservation is still ours, so the engine gets the same hand-over as on a
/// release, before the reservation goes.
pub(super) fn release_on_stop<B: DeviceBackend>(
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

type GrowthBuffers = (Option<Vec<f32>>, Option<Vec<f32>>, Option<Vec<i32>>);

fn maybe_grow_buffers(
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
    use crate::engine_driver::pw::session::record_connection_loss;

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
    fn transient_present_reopen_failure_waits_but_capability_does_not() {
        // Present device, not already lost, not a device failure: only
        // the transient classification admits it to the retrying wait.
        assert!(reopen_failure_waits(false, false, true, true));
        assert!(!reopen_failure_waits(false, false, true, false));
        // The pre-existing admissions are unchanged.
        assert!(reopen_failure_waits(true, false, true, false));
        assert!(reopen_failure_waits(false, true, true, false));
        assert!(reopen_failure_waits(false, false, false, false));
        assert!(reopen_failure_waits(false, false, false, true));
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
    fn release_latches_the_group_before_ack_and_acquire_rearms_it() {
        pw::init();
        for keep_dac_awake in [false, true] {
            let config = EngineDriverConfig {
                keep_dac_awake,
                ..EngineDriverConfig::default()
            };
            let (mut control, mut rt, pw_rx) = parked_control(&config);
            let events = Arc::new(std::sync::Mutex::new(Vec::new()));
            *control.shared.before_release.lock().unwrap() = Some(Arc::new({
                let events = Arc::clone(&events);
                move |kind, _| events.lock().unwrap().push(kind)
            }));
            let (reply, result) = mpsc::sync_channel(1);
            control.on_release_device(reply);
            assert!(matches!(rt.pop(), Ok(RtControlCmd::SuspendForRelease)));
            assert!(result.try_recv().is_err());
            // A live edit must preserve the ownership decision already made.
            control.config.keep_dac_awake = false;
            let mainloop = pw::main_loop::MainLoopRc::new(None).unwrap();
            let _attached = pw_rx.attach(mainloop.loop_(), {
                let mainloop = mainloop.clone();
                let events = Arc::clone(&events);
                move |msg| {
                    if let PwMsg::DisconnectAndRestore { ack_tx } = msg {
                        assert_eq!(
                            events.lock().unwrap().contains(&ReleaseKind::YieldGroup),
                            keep_dac_awake,
                        );
                        ack_tx.send(Ok(())).unwrap();
                        mainloop.quit();
                    }
                }
            });
            let timer = mainloop.loop_().add_timer({
                let mainloop = mainloop.clone();
                move |_| mainloop.quit()
            });
            let _ = timer.update_timer(Some(Duration::from_secs(4)), None);
            std::thread::scope(|scope| {
                scope.spawn(|| control.on_released_idle(None, Vec::new()));
                mainloop.run();
            });
            assert!(result.try_recv().unwrap().is_ok());
            assert_eq!(control.shared.state(), EngineState::Idle);

            // The driver already holds the master when only a follower yielded.
            control.shared.pipewire_ready.store(1, Ordering::Release);
            control.shared.set_state(EngineState::Ready);
            let (reply, result) = mpsc::sync_channel(1);
            control.on_acquire_device(reply);
            assert!(result.try_recv().unwrap().is_ok());
            assert_eq!(
                events.lock().unwrap().contains(&ReleaseKind::RearmGroup),
                keep_dac_awake,
            );
        }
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
