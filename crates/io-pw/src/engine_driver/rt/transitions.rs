//! Control commands, resume gating, and device handoff and retry.

use super::graph::drain_ring;
use super::*;
use crate::lifecycle::{ResumeChainStatus, resume_chain_status};

/// How early the free-running clock (no device) may fire a cycle: the
/// wait before it is a timed `ppoll`, which can wake a little late but
/// never much early.
const FREE_RUN_EARLY_NS: u64 = 250_000;

#[derive(Default)]
pub(super) struct ResumeGate {
    pending_chain: Option<Option<u64>>,
    /// A running stream is acknowledged once its PCM starts playing.
    ack_after_start: bool,
}

impl ResumeGate {
    /// A reopen may interrupt the chain wait while a start still owes an acknowledgment.
    pub(super) fn cancel_chain_wait(&mut self) {
        self.pending_chain = None;
    }
}

impl<P: EngineAudioProcessor> RtThread<P> {
    /// The state the thread starts in, before its first turn.
    pub(super) fn start(&mut self, init_hold_error: bool, init_required_seq: Option<u64>) {
        self.processor.poll_updates(
            self.active_sink,
            self.active_graph_rate,
            self.active_ratio,
            false,
        );
        let initial_chain = init_required_seq.map(Some);
        if init_hold_error {
            // No chain valid for the initial ratio could be built: start
            // suspended in `Error` (a later config apply triggers a fresh reopen).
            self.suspended = true;
            self.shared.set_state(EngineState::Error);
        } else if self.resume_chain_status(initial_chain) == ResumeChainStatus::Waiting {
            self.suspended = true;
            self.resume.pending_chain = initial_chain;
            self.shared.set_state(EngineState::Switching);
        }
    }

    pub(super) fn drain_control_commands(&mut self) {
        while let Ok(cmd) = self.ctrl_to_rt_rx.pop() {
            match cmd {
                RtControlCmd::UpdateDesiredDsp(cfg) => {
                    if crate::lifecycle::rt_takes(&self.rt_dsp_cfg, &cfg) {
                        self.rt_dsp_cfg = cfg;
                    }
                }
                RtControlCmd::ReplacePipeWireStream {
                    stream,
                    dsp_cons,
                    direct_cons,
                } => self.replace_pipewire_stream(stream, dsp_cons, direct_cons),
                RtControlCmd::SuspendForRelease => self.suspend_for_release(),
                RtControlCmd::ReopenAborted => self.on_reopen_aborted(),
                resume @ RtControlCmd::Resume { .. } => self.on_resume(resume),
            }
        }
    }

    pub(super) fn park_if_pipewire_lost(&mut self) {
        let loss = self.shared.pipewire_loss.load(Ordering::Acquire);
        if self.pipewire_loss == loss {
            return;
        }
        self.pipewire_loss = loss;
        self.pipewire_parked = true;
        self.idle_pcm = false;
        self.idle_prefill = 0;
        // Any queued rate change belongs to the graph that just went away.
        let cancelled_switch = self.pending_reopen.take().is_some();
        // A prime may have queued PCM frames before loss interrupted start.
        let discarded = self
            .alsa_opt
            .as_mut()
            .is_some_and(|alsa| alsa.drop_frames().is_ok());
        self.alsa_running = false;
        self.processor.reset_dsp_state();
        if discarded {
            self.processor.output_queue_discarded();
        }
        self.planner.reset();
        self.carry.clear();
        self.pacer.reset();
        self.vs.stop();
        self.vs.publish(&self.shared.varispeed);
        self.shared.alsa_delay_frames.store(0, Ordering::Relaxed);
        self.shared
            .dsp_load_bits
            .store(0.0_f64.to_bits(), Ordering::Relaxed);
        let state = self.shared.state();
        // A queued output edit keeps its `Switching`: the control thread
        // sets the state just before the request flag, so an edit landing
        // in that gap can still show `Ready` until PipeWire returns.
        if !self.released_idle
            && (state == EngineState::Playing
                || (state == EngineState::Switching
                    && cancelled_switch
                    && self.alsa_opt.is_some()
                    && !self.reopen_gate.rt_reopen_in_flight
                    && !self.shared.reopen_requested.load(Ordering::Acquire)))
        {
            self.shared.set_state(EngineState::Ready);
        }
        let _ = self.event_stash.push_or_stash(
            RtEvent::PipeWireParked,
            &mut self.rt_to_ctrl_tx,
            &self.ctrl_efd,
        );
    }

    fn replace_pipewire_stream(
        &mut self,
        stream: SendRawStream,
        dsp_cons: rtrb::Consumer<f32>,
        direct_cons: rtrb::Consumer<f32>,
    ) {
        let old_dsp_cons = std::mem::replace(&mut self.dsp_cons, dsp_cons);
        let old_direct_cons = std::mem::replace(&mut self.direct_cons, direct_cons);
        let _ = self.event_stash.push_or_stash(
            RtEvent::RecycleBuffers {
                old_fds: Vec::new(),
                old_dsp_cons: Some(old_dsp_cons),
                old_direct_cons: Some(old_direct_cons),
                old_dsp_in: None,
                old_direct_in: None,
                old_out: None,
            },
            &mut self.rt_to_ctrl_tx,
            &self.ctrl_efd,
        );
        self.take_pipewire_stream(stream);
        self.first_prime_after_reopen = true;
        let fade_in_frames = (self.params.rate as usize * FADE_MS) / 1000;
        self.fade_ramp.start_fade_in(fade_in_frames);
    }

    fn take_pipewire_stream(&mut self, stream: SendRawStream) {
        self.raw_stream = stream;
        // A loss during the handoff is processed on this same iteration.
        self.pipewire_loss = stream.1;
        self.pipewire_parked = false;
        self.shared
            .pipewire_ready
            .store(stream.1, Ordering::Release);
    }

    /// The device was opened again (or started): take the new stream over.
    fn on_resume(&mut self, cmd: RtControlCmd) {
        let RtControlCmd::Resume {
            alsa,
            alsa_fds: new_fds,
            params: new_params,
            graph_rate,
            actual_ratio,
            target_sink,
            desired_dsp,
            negotiated_key,
            required_chain_seq,
            new_driver_stream,
            new_dsp_cons,
            new_direct_cons,
            dsp_in_buf: new_dsp_in,
            direct_in_buf: new_dir_in,
            out_buf: new_out,
            fade_in_frames,
            hold_error,
        } = cmd
        else {
            return;
        };
        if let Some(s) = new_driver_stream {
            self.take_pipewire_stream(s);
        }
        let old_dsp_cons = new_dsp_cons.map(|c| std::mem::replace(&mut self.dsp_cons, c));
        let old_direct_cons = new_direct_cons.map(|c| std::mem::replace(&mut self.direct_cons, c));
        let old_fds = std::mem::replace(&mut self.alsa_fds, new_fds);
        let old_dsp_in = new_dsp_in.map(|b| std::mem::replace(&mut self.dsp_in_buf, b));
        let old_direct_in = new_dir_in.map(|b| std::mem::replace(&mut self.direct_in_buf, b));
        let old_out = new_out.map(|b| std::mem::replace(&mut self.out_buf, b));
        if !old_fds.is_empty()
            || old_dsp_cons.is_some()
            || old_direct_cons.is_some()
            || old_dsp_in.is_some()
            || old_direct_in.is_some()
            || old_out.is_some()
        {
            let _ = self.event_stash.push_or_stash(
                RtEvent::RecycleBuffers {
                    old_fds,
                    old_dsp_cons,
                    old_direct_cons,
                    old_dsp_in,
                    old_direct_in,
                    old_out,
                },
                &mut self.rt_to_ctrl_tx,
                &self.ctrl_efd,
            );
        }
        if crate::lifecycle::rt_takes(&self.rt_dsp_cfg, &desired_dsp) {
            self.rt_dsp_cfg = desired_dsp;
        }
        self.last_negotiated_key = Some(negotiated_key);
        if graph_rate != self.active_graph_rate {
            self.shared.rate_switches.fetch_add(1, Ordering::Relaxed);
        }
        self.shared.resumes.fetch_add(1, Ordering::Relaxed);
        self.shared.fade_ins.fetch_add(1, Ordering::Relaxed);
        self.alsa_opt = Some(alsa);
        self.handle_xruns = 0;
        self.params = new_params;
        self.processor.set_device_period(new_params.period_frames);
        self.active_graph_rate = graph_rate;
        self.landed = false;
        self.active_ratio = actual_ratio;
        self.active_sink = target_sink;
        self.released_idle = false;
        self.reopen_gate.rt_finish_reopen();
        self.pending_reopen = None;
        self.inflight_reopen = None;
        self.aborted_reopen = None;
        self.alsa_running = false;
        self.idle_pcm = false;
        self.idle_prefill = 0;
        self.first_prime_after_reopen = true;
        // A reopen starts a new stream on the device: the frames
        // carried from the old one's periods do not apply, nor what the
        // processor learnt of its music.
        self.planner.reset();
        self.carry.clear();
        self.processor.device_reopened();
        self.fade_ramp.start_fade_in(fade_in_frames);
        self.processor.poll_updates(
            self.active_sink,
            self.active_graph_rate,
            self.active_ratio,
            false,
        );
        // A reopen restarts the stage under the fade-in;
        // the priming starts the schedule again.
        if let Some(port) = self.processor.varispeed(
            self.active_sink,
            self.active_ratio,
            self.active_graph_rate,
            self.channels,
        ) {
            port.reset();
        }
        self.vs.stop();
        self.vs.publish(&self.shared.varispeed);
        if hold_error {
            // The chain rebuild failed outright (no fallback chain
            // valid for this ratio): never report `Playing` or clear
            // the error. Stay suspended until a later config apply
            // or reopen negotiates a usable chain.
            self.suspended = true;
            self.resume.cancel_chain_wait();
            self.shared.set_state(EngineState::Error);
        } else {
            self.resume.pending_chain = Some(required_chain_seq);
            self.try_complete_resume_gate();
        }
    }

    fn suspend_for_release(&mut self) {
        let old_alsa = take_counted(
            &mut self.alsa_opt,
            |a| a.xruns(),
            &self.shared,
            &mut self.handle_xruns,
        )
        .map(|mut a| {
            let _ = a.drop_frames();
            a
        });
        let old_fds = std::mem::take(&mut self.alsa_fds);
        let _ = self.event_stash.push_or_stash(
            RtEvent::ReleasedIdle { old_alsa, old_fds },
            &mut self.rt_to_ctrl_tx,
            &self.ctrl_efd,
        );
        self.alsa_running = false;
        self.suspended = false;
        self.resume.cancel_chain_wait();
        self.reopen_gate.rt_finish_reopen();
        self.pending_reopen = None;
        self.released_idle = true;
        self.idle_pcm = false;
        self.idle_prefill = 0;
        self.inflight_reopen = None;
        self.aborted_reopen = None;
        // Control thread publishes `EngineState::Idle` only after full
        // ALSA close + PipeWire restore/disconnect + ReserveDevice1 drop.
        self.shared.set_state(EngineState::Switching);
    }

    pub(super) fn suspend_for_reopen(&mut self) {
        if !self.released_idle && self.reopen_gate.rt_try_begin_reopen() {
            let old_alsa = take_counted(
                &mut self.alsa_opt,
                |a| a.xruns(),
                &self.shared,
                &mut self.handle_xruns,
            )
            .map(|mut a| {
                let _ = a.drop_frames();
                a
            });
            let old_fds = std::mem::take(&mut self.alsa_fds);
            let cur_q = if old_alsa.is_some() {
                self.active_ratio
                    .scale_to_input(self.params.period_frames)
                    .max(32)
            } else {
                self.shared.target_quantum_at(self.active_graph_rate)
            };
            self.inflight_reopen = Some((self.active_graph_rate, self.active_sink));
            self.aborted_reopen = None;
            let _ = self.event_stash.push_or_stash(
                RtEvent::NeedReopen {
                    target_rate: self.active_graph_rate,
                    target_quantum: cur_q,
                    target_sink: self.active_sink,
                    old_alsa,
                    old_fds,
                    device_failed: false,
                },
                &mut self.rt_to_ctrl_tx,
                &self.ctrl_efd,
            );
            self.shared.reopens.fetch_add(1, Ordering::Relaxed);
            self.alsa_running = false;
            self.idle_pcm = false;
            self.idle_prefill = 0;
            self.suspended = true;
            self.resume.cancel_chain_wait();
            self.pending_reopen = None;
            self.shared.set_state(EngineState::Switching);
        }
    }

    fn on_reopen_aborted(&mut self) {
        self.reopen_gate.rt_finish_reopen();
        self.aborted_reopen = self.inflight_reopen.take();
    }

    /// The playback session the sinks' streams start, and the open's key in
    /// it.
    pub(super) fn observe_session(&mut self) -> Option<NegotiatedKey> {
        let (dsp_streams, direct_streams) = self.shared.session_streams();
        let session = self.sessions.observe(dsp_streams, direct_streams);
        self.shared
            .playback_session
            .store(session, Ordering::Release);
        self.last_negotiated_key.map(|k| k.in_session(session))
    }

    pub(super) fn poll_processor(&mut self) {
        let is_streaming =
            self.alsa_running && !self.idle_pcm && !self.suspended && !self.released_idle;
        self.processor.poll_updates(
            self.active_sink,
            self.active_graph_rate,
            self.active_ratio,
            is_streaming,
        );
        if self.resume.pending_chain.is_some() {
            self.try_complete_resume_gate();
        }
        self.shared.dsp_latency_out.store(
            self.processor.latency_out_frames(self.active_sink) as u64,
            Ordering::Relaxed,
        );
        self.shared.dsp_align_out.store(
            self.processor.align_out_frames(self.active_sink) as u64,
            Ordering::Relaxed,
        );
        self.shared.dsp_conv_graph.store(
            self.processor.conv_latency_frames(self.active_sink) as u64,
            Ordering::Relaxed,
        );
    }

    /// No device to play on: wait for one, or hand a failed one back.
    pub(super) fn wait_without_device(&mut self) {
        // The last reopen failed (e.g. a route to a rate the device
        // cannot play). Retry as soon as the route or the graph rate
        // changes, so going back to a playable path recovers from
        // `Error` without a config apply.
        if let Some((failed_rate, failed_sink)) = self.aborted_reopen
            && !self.pipewire_parked
            && !self.released_idle
            && self.alsa_opt.is_none()
            && self.resume.pending_chain.is_none()
        {
            let want_sink = self.shared.pick_sink().unwrap_or(failed_sink);
            let fallback_q = self.shared.target_quantum_at(failed_rate) as u64;
            let (cur_rate, cur_q) = read_target_clock(&self.shared.io, failed_rate, fallback_q);
            // The control thread asks again once a lost device is back.
            let retry = self.shared.device_retry.load(Ordering::Acquire);
            if (want_sink != failed_sink || cur_rate != failed_rate || retry != self.seen_retry)
                && self.reopen_gate.rt_try_begin_reopen()
            {
                self.seen_retry = retry;
                self.aborted_reopen = None;
                self.inflight_reopen = Some((cur_rate, want_sink));
                let _ = self.event_stash.push_or_stash(
                    RtEvent::NeedReopen {
                        target_rate: cur_rate,
                        target_quantum: cur_q as u32,
                        target_sink: want_sink,
                        old_alsa: None,
                        old_fds: Vec::new(),
                        device_failed: false,
                    },
                    &mut self.rt_to_ctrl_tx,
                    &self.ctrl_efd,
                );
                self.shared.reopens.fetch_add(1, Ordering::Relaxed);
                self.suspended = true;
                self.active_sink = want_sink;
                self.shared.set_state(EngineState::Switching);
            }
        }
        let n_dsp = drain_ring(&mut self.dsp_cons) / self.channels;
        let n_dir = drain_ring(&mut self.direct_cons) / self.channels;
        self.shared
            .dsp_drained_idle
            .fetch_add(n_dsp as u64, Ordering::Relaxed);
        self.shared
            .direct_drained_idle
            .fetch_add(n_dir as u64, Ordering::Relaxed);
        // No device to pace the graph: while the control thread waits
        // for it, run the graph on our own clock at the rate PipeWire
        // asks for, so streams keep progressing (their audio is drained
        // above and discarded) instead of stalling or moving elsewhere.
        let mut wait_ns = 100_000_000u64;
        if self.alsa_opt.is_none()
            && !self.pipewire_parked
            && !self.released_idle
            && self.shared.device_missing.load(Ordering::Acquire)
            && self.shared.driving.load(Ordering::Acquire)
            && self.shared.pick_sink().is_some()
        {
            let fallback_q = self.shared.target_quantum_at(self.active_graph_rate) as u64;
            let (cur_rate, cur_q) =
                read_target_clock(&self.shared.io, self.active_graph_rate, fallback_q);
            if mono_now_ns()
                >= self
                    .clock_state
                    .next_time_ns
                    .saturating_sub(FREE_RUN_EARLY_NS)
            {
                self.clock_state.advance_and_trigger(
                    &self.shared.io,
                    self.raw_stream.0.as_ptr(),
                    cur_rate,
                    cur_q,
                    0,
                );
                self.shared.graph_rate.store(cur_rate, Ordering::Release);
                self.shared.quantum.store(cur_q as u32, Ordering::Release);
            }
            wait_ns = self
                .clock_state
                .next_time_ns
                .saturating_sub(mono_now_ns())
                .min(wait_ns);
        } else {
            // A new run (or the device's priming) starts a fresh clock.
            self.clock_state.next_time_ns = 0;
        }
        let mut fds = [libc::pollfd {
            fd: self.cmd_efd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        }];
        let timeout = libc::timespec {
            tv_sec: (wait_ns / 1_000_000_000) as libc::time_t,
            tv_nsec: (wait_ns % 1_000_000_000) as libc::c_long,
        };
        unsafe {
            libc::ppoll(fds.as_mut_ptr(), 1, &timeout, std::ptr::null());
        }
        self.cmd_efd.drain();
    }

    /// Check if sink switch (e.g. Direct ratio 1 vs DSP resolved ratio),
    /// updated DesiredDspConfig, or rate change requires ALSA reopen;
    /// so does a switch to a sink whose chain is not there (only a
    /// negotiation builds it). `true` when a reopen was requested.
    pub(super) fn reopen_before_prime(
        &mut self,
        target_sink: SinkChoice,
        live_key: Option<NegotiatedKey>,
        cur_rate: u32,
        cur_q: u64,
    ) -> bool {
        if !self.alsa_opt.is_some()
            || !(decide_rt_reopen(
                self.rt_dsp_cfg,
                live_key,
                self.active_sink,
                target_sink,
                self.active_graph_rate,
                cur_rate,
                self.active_ratio,
            )
            .is_some()
                || (target_sink != self.active_sink
                    && !self.processor.has_chain_for(target_sink, self.active_ratio)))
            || !self.reopen_gate.rt_try_begin_reopen()
        {
            return false;
        }
        let Some(mut old_alsa) = take_counted(
            &mut self.alsa_opt,
            |a| a.xruns(),
            &self.shared,
            &mut self.handle_xruns,
        ) else {
            return false;
        };
        let _ = old_alsa.drop_frames();
        let old_fds = std::mem::take(&mut self.alsa_fds);
        self.inflight_reopen = Some((cur_rate, target_sink));
        let _ = self.event_stash.push_or_stash(
            RtEvent::NeedReopen {
                target_rate: cur_rate,
                target_quantum: cur_q as u32,
                target_sink,
                old_alsa: Some(old_alsa),
                old_fds,
                device_failed: false,
            },
            &mut self.rt_to_ctrl_tx,
            &self.ctrl_efd,
        );
        self.shared.reopens.fetch_add(1, Ordering::Relaxed);
        self.alsa_running = false;
        self.idle_pcm = false;
        self.idle_prefill = 0;
        self.suspended = true;
        self.shared.set_state(EngineState::Switching);
        true
    }

    fn resume_chain_status(&self, request: Option<Option<u64>>) -> ResumeChainStatus {
        resume_chain_status(
            &self.processor,
            self.active_sink,
            self.active_ratio,
            request,
        )
    }

    fn try_complete_resume_gate(&mut self) {
        match self.resume_chain_status(self.resume.pending_chain) {
            ResumeChainStatus::NoRequest => return,
            ResumeChainStatus::Waiting => {
                self.suspended = true;
                self.shared.set_state(EngineState::Switching);
                return;
            }
            ResumeChainStatus::Ready => {}
        }
        self.resume.cancel_chain_wait();
        self.suspended = false;
        let streaming_now = self.shared.dsp_streaming.load(Ordering::Acquire)
            || self.shared.direct_streaming.load(Ordering::Acquire);
        if streaming_now {
            // The live graph check, prefill and PCM start come before the
            // resume acknowledgment.
            self.shared.set_state(EngineState::Switching);
            self.resume.ack_after_start = true;
        } else {
            self.resume.ack_after_start = false;
            self.shared.set_state(EngineState::Ready);
            self.send_resumed();
        }
    }

    pub(super) fn on_device_started(&mut self) {
        self.shared.set_state(EngineState::Playing);
        if std::mem::take(&mut self.resume.ack_after_start) {
            self.send_resumed();
        }
    }

    pub(super) fn ack_idle_resume(&mut self) {
        // The streams stopped before a resumed device started.
        if !self.suspended && std::mem::take(&mut self.resume.ack_after_start) {
            self.shared.set_state(EngineState::Ready);
            self.send_resumed();
        }
    }

    fn send_resumed(&mut self) {
        let _ = self.event_stash.push_or_stash(
            RtEvent::Resumed,
            &mut self.rt_to_ctrl_tx,
            &self.ctrl_efd,
        );
    }
}

/// The RT thread's device failed in a way a restart of the stream cannot
/// fix (usually it was unplugged): hand it to the control thread for a
/// reopen ([`RtEvent::NeedReopen`] with `device_failed`). A failed reopen
/// then waits for the device while the graph runs on the RT thread's own
/// clock. `false` when a reopen is already in flight (the caller then ends
/// the thread).
#[allow(clippy::too_many_arguments)]
pub(super) fn hand_back_failed_device(
    alsa_opt: &mut Option<Box<AlsaOutput>>,
    alsa_fds: &mut Vec<libc::pollfd>,
    shared: &SharedEngineState,
    handle_xruns: &mut u64,
    reopen_gate: &mut ReopenGate,
    event_stash: &mut RtEventStash,
    rt_to_ctrl_tx: &mut rtrb::Producer<RtEvent>,
    ctrl_efd: &EventFd,
    (rate, quantum): (u32, u32),
    sink: SinkChoice,
) -> bool {
    if !reopen_gate.rt_try_begin_reopen() {
        return false;
    }
    let old_alsa = take_counted(alsa_opt, |a| a.xruns(), shared, handle_xruns);
    let old_fds = std::mem::take(alsa_fds);
    let _ = event_stash.push_or_stash(
        RtEvent::NeedReopen {
            target_rate: rate,
            target_quantum: quantum,
            target_sink: sink,
            old_alsa,
            old_fds,
            device_failed: true,
        },
        rt_to_ctrl_tx,
        ctrl_efd,
    );
    shared.reopens.fetch_add(1, Ordering::Relaxed);
    shared.alsa_delay_frames.store(0, Ordering::Relaxed);
    shared.set_state(EngineState::Switching);
    true
}
