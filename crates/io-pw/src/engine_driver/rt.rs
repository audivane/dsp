//! ALSA real-time thread: the paced pull loop and its varispeed steps.

use super::*;
use crate::clock::{
    BoundedEventStash, DriverClockState, EventFd, FadeRamp, mono_now_ns, mono_raw_now_ns,
    read_target_clock,
};
use crate::lifecycle::{
    DesiredDspConfig, NegotiatedKey, PlaybackSessions, ReopenGate, decide_rt_reopen,
};
use crate::varispeed_loop::{self as vsl, Handover, PeriodBufs, PeriodPlan, VsDelay};
use crate::varispeed_rt::VarispeedDriver;
use crate::varispeed_sched::{PullKind, Timing};
use audivane_io_alsa::{AlsaOutput, NegotiatedParams, silence_alsa_lib_on_this_thread};
use audivane_protocol::RateRatio;
use audivane_protocol::ipc::{EngineState, SinkChoice};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread::{self};
use std::time::Duration;

/// The device started after its prefill: it plays, and a resume waiting
/// for that is acknowledged.
pub(crate) fn on_device_started(
    shared: &SharedEngineState,
    resume_ack: &mut bool,
    event_stash: &mut BoundedEventStash<RtEvent, 16>,
    rt_to_ctrl_tx: &mut rtrb::Producer<RtEvent>,
    ctrl_efd: &EventFd,
) {
    shared.set_state(EngineState::Playing);
    if std::mem::take(resume_ack) {
        let _ = event_stash.push_or_stash(RtEvent::Resumed, rt_to_ctrl_tx, ctrl_efd);
    }
}

/// Count the open's landing once: the graph runs at the rate the device
/// was opened for (a graph move it asked for, if any, was followed).
#[inline]
pub(crate) fn note_landing(
    shared: &SharedEngineState,
    landed: &mut bool,
    cur_rate: u32,
    opened_rate: u32,
) {
    if !*landed && cur_rate == opened_rate {
        *landed = true;
        shared.graph_landings.fetch_add(1, Ordering::AcqRel);
    }
}
// ---------------------------------------------------------------- ALSA RT thread

#[allow(clippy::too_many_arguments)]
pub(crate) fn try_complete_resume_gate<P: EngineAudioProcessor>(
    processor: &mut P,
    shared: &SharedEngineState,
    awaiting_chain_for_resume: &mut Option<Option<u64>>,
    suspended: &mut bool,
    resume_ack: &mut bool,
    active_sink: SinkChoice,
    active_ratio: RateRatio,
    event_stash: &mut BoundedEventStash<RtEvent, 16>,
    rt_to_ctrl_tx: &mut rtrb::Producer<RtEvent>,
    ctrl_efd: &EventFd,
) -> bool {
    let Some(req_seq) = *awaiting_chain_for_resume else {
        return true;
    };
    if !processor.is_chain_ready(active_sink, active_ratio, req_seq) {
        *suspended = true;
        shared.set_state(EngineState::Switching);
        return false;
    }
    *awaiting_chain_for_resume = None;
    *suspended = false;
    let streaming_now = shared.dsp_streaming.load(Ordering::Acquire)
        || shared.direct_streaming.load(Ordering::Acquire);
    if streaming_now {
        // The live graph check, the prefill and the start come first: the
        // device plays (and the resume is acknowledged) once it started
        // (`on_device_started`).
        shared.set_state(EngineState::Switching);
        *resume_ack = true;
    } else {
        shared.set_state(EngineState::Ready);
        let _ = event_stash.push_or_stash(RtEvent::Resumed, rt_to_ctrl_tx, ctrl_efd);
    }
    true
}

/// What one turn of the RT loop ends in: the loop goes on, or the thread
/// stops.
#[derive(Clone, Copy)]
enum RtStep {
    Continue,
    Break,
}

/// The prefill and start of a device that is not running yet: the plan of
/// one start, from its first priming period to the moment it plays.
struct PrimeRun {
    period_out: u32,
    period_in: u32,
    n_prefill_periods: u32,
    period_ns: u64,
    cycle_ns: u64,
    /// Never fire the next priming cycle sooner than one nominal period
    /// after this instant.
    prime_deadline_ns: u64,
    cur_rate: u32,
    cur_q: u64,
    /// The stage primes on its own schedule (no prefill cycles of ours).
    vs_prime: bool,
}

/// What a steady-state poll hands to the period it opens with.
struct SteadyRun {
    /// The DAC's queue at the poll, device frames.
    delay: i64,
    cur_rate: u32,
    cur_q: u64,
    chunk_in: usize,
    chunk_out: usize,
    period_out: u32,
}

/// A steady-state poll either opens a period, or ends the iteration.
enum PollOutcome {
    Period(SteadyRun),
    End(RtStep),
}

/// The RT thread's state: the loop's locals gathered on one struct, each
/// phase of the loop a method over them.
struct RtThread<P: EngineAudioProcessor> {
    shared: Arc<SharedEngineState>,
    cmd_efd: Arc<EventFd>,
    data_efd: Arc<EventFd>,
    ctrl_efd: Arc<EventFd>,
    raw_stream: SendRawStream,
    pipewire_loss: u64,
    pipewire_parked: bool,
    dsp_cons: rtrb::Consumer<f32>,
    direct_cons: rtrb::Consumer<f32>,
    ctrl_to_rt_rx: rtrb::Consumer<RtControlCmd>,
    rt_to_ctrl_tx: rtrb::Producer<RtEvent>,
    processor: P,
    test_stall: Option<TestStallConfig>,

    alsa_opt: Option<Box<AlsaOutput>>,
    alsa_fds: Vec<libc::pollfd>,
    /// The xruns of the open handle already counted into `xrun_events`.
    handle_xruns: u64,
    params: NegotiatedParams,
    channels: usize,
    active_graph_rate: u32,
    /// Whether this open's graph was seen at `active_graph_rate` yet.
    landed: bool,
    active_ratio: RateRatio,
    active_sink: SinkChoice,
    rt_dsp_cfg: DesiredDspConfig,
    last_negotiated_key: Option<NegotiatedKey>,
    sessions: PlaybackSessions,

    dsp_in_buf: Vec<f32>,
    direct_in_buf: Vec<f32>,
    out_buf: Vec<i32>,
    planner: PeriodPlanner,
    carry: OutCarry,
    pollfds: Vec<libc::pollfd>,
    event_stash: BoundedEventStash<RtEvent, 16>,

    rt_guard: crate::rt_overload::RtLoopGuard,
    clock_state: DriverClockState,
    fade_ramp: FadeRamp,
    alsa_running: bool,
    suspended: bool,
    awaiting_chain_for_resume: Option<Option<u64>>,
    /// A resume is acknowledged (`RtEvent::Resumed`) once the device started.
    resume_ack: bool,
    released_idle: bool,
    reopen_gate: ReopenGate,
    pending_reopen: Option<(u32, u32, SinkChoice)>,
    /// (graph rate, sink) of the reopen in flight, and of the last one the
    /// control thread aborted (open failed): a later route or rate change
    /// retries from there instead of staying in `Error`.
    inflight_reopen: Option<(u32, SinkChoice)>,
    aborted_reopen: Option<(u32, SinkChoice)>,
    seen_retry: u64,
    pacer: CyclePacer,
    /// Quantum, rate and DAC delay of the last written period, for cycles the
    /// pacer fires between DAC periods.
    pace_q: u64,
    pace_rate: u32,
    pace_delay_graph: i64,
    first_prime_after_reopen: bool,
    dsp_load_ewma: f64,
    stalled_once: bool,
    /// Varispeed: the watermark schedule while a stage runs, when to poll it
    /// next, and the clock delay for cycles between DAC wakeups.
    vs: VarispeedDriver,
    vs_wake: Option<u64>,
    vs_delay: VsDelay,
}

impl<P: EngineAudioProcessor> RtThread<P> {
    #[allow(clippy::too_many_arguments)]
    fn new(
        config: EngineDriverConfig,
        init_rate: u32,
        init_ratio: RateRatio,
        init_desired: DesiredDspConfig,
        init_key: Option<NegotiatedKey>,
        alsa_init: Option<Box<AlsaOutput>>,
        init_params: NegotiatedParams,
        alsa_fds: Vec<libc::pollfd>,
        raw_stream: SendRawStream,
        shared: Arc<SharedEngineState>,
        cmd_efd: Arc<EventFd>,
        data_efd: Arc<EventFd>,
        ctrl_efd: Arc<EventFd>,
        dsp_cons: rtrb::Consumer<f32>,
        direct_cons: rtrb::Consumer<f32>,
        ctrl_to_rt_rx: rtrb::Consumer<RtControlCmd>,
        rt_to_ctrl_tx: rtrb::Producer<RtEvent>,
        processor: P,
        test_stall: Option<TestStallConfig>,
    ) -> Self {
        let started_missing = alsa_init.is_none();
        let channels = init_params.channels as usize;
        let max_in_frames =
            (init_ratio.scale_to_input(init_params.buffer_frames) + 2).max(4096) as usize;
        // The input buffers always hold a varispeed block's largest pull.
        let in_frames_cap = max_in_frames.max(VS_MAX_SRC_FRAMES);
        let dsp_in_buf = vec![0.0f32; in_frames_cap * channels];
        let direct_in_buf = vec![0.0f32; in_frames_cap * channels];
        let out_buf = vec![0i32; init_ratio.max_frames_out(max_in_frames) * channels];
        // Sized for every reopen: the channel count is the thread's, and no
        // ratio carries more than `CARRY_MAX_FRAMES`.
        let carry = OutCarry::with_capacity(CARRY_MAX_FRAMES * channels);
        let pollfds: Vec<libc::pollfd> = Vec::with_capacity(16);
        let event_stash: BoundedEventStash<RtEvent, 16> = BoundedEventStash::new();
        // alsa-lib's own messages (a failed recovery `prepare`) go to a
        // counter the control thread logs, not to stderr from this thread.
        silence_alsa_lib_on_this_thread();
        // After the allocations above.
        let rt_guard = crate::rt_overload::RtLoopGuard::start(&shared.rt, config.rt_priority);
        // Started without the device: as after a failed open, the control
        // thread's retry (`device_retry`) opens it.
        let aborted_reopen = started_missing.then_some((init_rate, SinkChoice::Dsp));
        let seen_retry = shared.device_retry.load(Ordering::Acquire);
        Self {
            shared,
            cmd_efd,
            data_efd,
            ctrl_efd,
            raw_stream,
            pipewire_loss: 0,
            pipewire_parked: false,
            dsp_cons,
            direct_cons,
            ctrl_to_rt_rx,
            rt_to_ctrl_tx,
            processor,
            test_stall,
            alsa_opt: alsa_init,
            alsa_fds,
            handle_xruns: 0,
            params: init_params,
            channels,
            active_graph_rate: init_rate,
            landed: false,
            active_ratio: init_ratio,
            active_sink: SinkChoice::Dsp,
            rt_dsp_cfg: init_desired,
            last_negotiated_key: init_key,
            sessions: PlaybackSessions::default(),
            dsp_in_buf,
            direct_in_buf,
            out_buf,
            planner: PeriodPlanner::default(),
            carry,
            pollfds,
            event_stash,
            rt_guard,
            clock_state: DriverClockState::new(),
            fade_ramp: FadeRamp::unity(),
            alsa_running: false,
            suspended: false,
            awaiting_chain_for_resume: None,
            resume_ack: false,
            released_idle: false,
            reopen_gate: ReopenGate::new(),
            pending_reopen: None,
            inflight_reopen: None,
            aborted_reopen,
            seen_retry,
            pacer: CyclePacer::default(),
            pace_q: 0,
            pace_rate: 0,
            pace_delay_graph: 0,
            first_prime_after_reopen: false,
            dsp_load_ewma: 0.0_f64,
            stalled_once: false,
            vs: VarispeedDriver::new(),
            vs_wake: None,
            vs_delay: VsDelay::default(),
        }
    }

    /// The state the thread starts in, before its first turn.
    fn start(&mut self, init_hold_error: bool, init_required_seq: Option<u64>) {
        self.processor.poll_updates(
            self.active_sink,
            self.active_graph_rate,
            self.active_ratio,
            false,
        );
        if init_hold_error {
            // No chain valid for the initial ratio could be built: start
            // suspended in `Error` (a later config apply triggers a fresh reopen).
            self.suspended = true;
            self.shared.set_state(EngineState::Error);
        } else if init_required_seq.is_some()
            && !self.processor.is_chain_ready(
                self.active_sink,
                self.active_ratio,
                init_required_seq,
            )
        {
            self.suspended = true;
            self.awaiting_chain_for_resume = Some(init_required_seq);
            self.shared.set_state(EngineState::Switching);
        }
    }

    fn run(mut self) {
        while !self.shared.stop.load(Ordering::Acquire) {
            if matches!(self.iteration(), RtStep::Break) {
                break;
            }
        }
        self.finish();
    }

    /// One turn of the loop: its phases in the order the thread runs them.
    fn iteration(&mut self) -> RtStep {
        self.begin_iteration();

        // 1. Drain control commands.
        self.drain_control_commands();
        self.park_if_pipewire_lost();
        // A device edit can arrive while the replacement stream is queued.
        // Service it before this iteration can write to the retained PCM.
        // While released, leave the request for the iteration after the
        // resume: `suspend_for_reopen` ignores it when idle, so taking it
        // here would lose it.
        if !self.released_idle
            && !self.reopen_gate.rt_reopen_in_flight
            && self.shared.take_output_reopen(self.pipewire_parked)
        {
            self.suspend_for_reopen();
        }

        // A stream starting on either sink starts a playback session:
        // every ladder entry a blind open saw fail gets another try, here
        // and in the daemon's predictions (`NegotiatedKey::in_session`).
        let live_key = self.observe_session();

        // Poll lock-free DSP updates (chain swaps, A/B side, self-tests) on RT thread.
        self.poll_processor();

        if self.pipewire_parked || self.released_idle || self.suspended || self.alsa_opt.is_none() {
            self.wait_without_device();
            return RtStep::Continue;
        }

        // Determine active sink under v1 policy:
        // Direct owns the DAC exclusively while a running client feeds it
        // (`SharedEngineState::pick_sink`), otherwise the DSP sink while it
        // streams.
        // Note: PipeWire always invokes `direct_stream.process()` (with silence) when the
        // `audivane-dac` driver group runs, so `direct_cons.slots()` is NOT a client indicator.
        let (target_sink, want_active) = self.publish_sink_pick();
        if !want_active {
            self.stop_idle_device();
            return RtStep::Continue;
        }

        if !self.alsa_running {
            return self.prime_device(target_sink, live_key);
        }

        self.steady_iteration(target_sink, live_key)
    }

    fn begin_iteration(&mut self) {
        self.vs
            .sync_hold(&self.shared.varispeed_cmd, &self.shared.varispeed);
        self.rt_guard.on_iteration(
            &self.shared.rt,
            self.processor.running_generation(),
            self.vs.hold_seq(),
        );
        self.event_stash
            .flush(&mut self.rt_to_ctrl_tx, &self.ctrl_efd);
    }

    fn drain_control_commands(&mut self) {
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

    fn park_if_pipewire_lost(&mut self) {
        let loss = self.shared.pipewire_loss.load(Ordering::Acquire);
        if self.pipewire_loss == loss {
            return;
        }
        self.pipewire_loss = loss;
        self.pipewire_parked = true;
        // A prime may have queued PCM frames before loss interrupted start.
        if let Some(alsa) = self.alsa_opt.as_mut() {
            let _ = alsa.drop_frames();
        }
        self.alsa_running = false;
        self.processor.reset_dsp_state();
        self.planner.reset();
        self.carry.clear();
        self.pacer.reset();
        self.vs.stop();
        self.vs.publish(&self.shared.varispeed);
        self.shared.alsa_delay_frames.store(0, Ordering::Relaxed);
        self.shared
            .dsp_load_bits
            .store(0.0_f64.to_bits(), Ordering::Relaxed);
        if !self.released_idle && self.shared.state() == EngineState::Playing {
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
            self.awaiting_chain_for_resume = None;
            self.shared.set_state(EngineState::Error);
        } else {
            self.awaiting_chain_for_resume = Some(required_chain_seq);
            try_complete_resume_gate(
                &mut self.processor,
                &self.shared,
                &mut self.awaiting_chain_for_resume,
                &mut self.suspended,
                &mut self.resume_ack,
                self.active_sink,
                self.active_ratio,
                &mut self.event_stash,
                &mut self.rt_to_ctrl_tx,
                &self.ctrl_efd,
            );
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
        self.awaiting_chain_for_resume = None;
        self.reopen_gate.rt_finish_reopen();
        self.pending_reopen = None;
        self.released_idle = true;
        self.inflight_reopen = None;
        self.aborted_reopen = None;
        // Control thread publishes `EngineState::Idle` only after full
        // ALSA close + PipeWire restore/disconnect + ReserveDevice1 drop.
        self.shared.set_state(EngineState::Switching);
    }

    fn suspend_for_reopen(&mut self) {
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
            self.suspended = true;
            self.awaiting_chain_for_resume = None;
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
    fn observe_session(&mut self) -> Option<NegotiatedKey> {
        let (dsp_streams, direct_streams) = self.shared.session_streams();
        let session = self.sessions.observe(dsp_streams, direct_streams);
        self.shared
            .playback_session
            .store(session, Ordering::Release);
        self.last_negotiated_key.map(|k| k.in_session(session))
    }

    fn poll_processor(&mut self) {
        let is_streaming = self.alsa_running && !self.suspended && !self.released_idle;
        self.processor.poll_updates(
            self.active_sink,
            self.active_graph_rate,
            self.active_ratio,
            is_streaming,
        );
        if self.awaiting_chain_for_resume.is_some() {
            try_complete_resume_gate(
                &mut self.processor,
                &self.shared,
                &mut self.awaiting_chain_for_resume,
                &mut self.suspended,
                &mut self.resume_ack,
                self.active_sink,
                self.active_ratio,
                &mut self.event_stash,
                &mut self.rt_to_ctrl_tx,
                &self.ctrl_efd,
            );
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

    /// Publish which sink drives the DAC now, and return it.
    fn publish_sink_pick(&mut self) -> (SinkChoice, bool) {
        let picked = self.shared.pick_sink();
        let want_active = self.shared.driving.load(Ordering::Acquire) && picked.is_some();
        let target_sink = picked.unwrap_or(self.active_sink);
        self.shared.active_sink.store(
            if want_active {
                sink_to_u8(Some(target_sink))
            } else {
                0
            },
            Ordering::Release,
        );
        (target_sink, want_active)
    }

    /// No device to play on: wait for one, or hand a failed one back.
    fn wait_without_device(&mut self) {
        // The last reopen failed (e.g. a route to a rate the device
        // cannot play). Retry as soon as the route or the graph rate
        // changes, so going back to a playable path recovers from
        // `Error` without a config apply.
        if let Some((failed_rate, failed_sink)) = self.aborted_reopen
            && !self.pipewire_parked
            && !self.released_idle
            && self.alsa_opt.is_none()
            && self.awaiting_chain_for_resume.is_none()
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

    /// Nothing drives the DAC: end a running stream, or wait for one.
    fn stop_idle_device(&mut self) {
        if self.alsa_running {
            self.shared.idle_stops.fetch_add(1, Ordering::Relaxed);
            if let Some(alsa) = self.alsa_opt.as_mut() {
                if !self.shared.stop.load(Ordering::Acquire) {
                    drain_alsa_tail(
                        alsa,
                        self.active_sink,
                        &mut self.dsp_cons,
                        &mut self.direct_cons,
                        &mut self.processor,
                        &mut self.fade_ramp,
                        &mut self.dsp_in_buf,
                        &mut self.direct_in_buf,
                        &mut self.out_buf,
                        self.params,
                        self.channels,
                        self.active_ratio,
                        self.active_graph_rate,
                        &mut self.planner,
                        &mut self.carry,
                        &mut self.vs,
                        self.pipewire_loss,
                        &self.shared,
                        &mut self.rt_guard,
                    );
                }
                let _ = alsa.drop_frames();
                // An idle handle may stay open a long time: count an
                // underrun in the drain now, not at the close.
                note_xruns(&self.shared, alsa.xruns(), &mut self.handle_xruns);
            }
            self.processor.reset_dsp_state();
            self.planner.reset();
            self.carry.clear();
            self.alsa_running = false;
            self.pacer.reset();
            self.vs.stop();
            self.vs.publish(&self.shared.varispeed);
            self.shared.alsa_delay_frames.store(0, Ordering::Relaxed);
            self.shared
                .dsp_load_bits
                .store(0.0_f64.to_bits(), Ordering::Relaxed);
            if self.shared.state() == EngineState::Playing {
                self.shared.set_state(EngineState::Ready);
            }
        }
        // The device went while nothing played: ALSA says nothing
        // then, the control thread's presence watch does. Hand it back
        // as after a failure; the reopen finds it gone and waits.
        if self.shared.device_gone.load(Ordering::Acquire)
            && !self.suspended
            && hand_back_failed_device(
                &mut self.alsa_opt,
                &mut self.alsa_fds,
                &self.shared,
                &mut self.handle_xruns,
                &mut self.reopen_gate,
                &mut self.event_stash,
                &mut self.rt_to_ctrl_tx,
                &self.ctrl_efd,
                (
                    self.active_graph_rate,
                    self.shared.target_quantum_at(self.active_graph_rate),
                ),
                self.active_sink,
            )
        {
            self.inflight_reopen = Some((self.active_graph_rate, self.active_sink));
            self.aborted_reopen = None;
            self.suspended = true;
            self.awaiting_chain_for_resume = None;
            self.pending_reopen = None;
            return;
        }
        // The streams stopped before a resumed device started: it is
        // ready, and the resume is done.
        if !self.suspended && std::mem::take(&mut self.resume_ack) {
            self.shared.set_state(EngineState::Ready);
            let _ = self.event_stash.push_or_stash(
                RtEvent::Resumed,
                &mut self.rt_to_ctrl_tx,
                &self.ctrl_efd,
            );
        }
        let mut fds = [libc::pollfd {
            fd: self.cmd_efd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        }];
        unsafe {
            libc::poll(fds.as_mut_ptr(), 1, 200);
        }
        self.cmd_efd.drain();
    }

    /// The device is not running yet and the streams feed the graph: prefill
    /// it, cushion its ring and start the DAC.
    fn prime_device(&mut self, target_sink: SinkChoice, live_key: Option<NegotiatedKey>) -> RtStep {
        let (cur_rate, cur_q) = self.reset_for_prime();
        if self.reopen_before_prime(target_sink, live_key, cur_rate, cur_q) {
            return RtStep::Continue;
        }
        self.active_sink = target_sink;

        let Some(alsa) = self.alsa_opt.as_mut() else {
            return RtStep::Continue;
        };
        let unplugged = self.shared.device_gone.load(Ordering::Relaxed);
        if unplugged || alsa.prepare().is_err() {
            // Gone (usually unplugged): the control thread opens it
            // again, or waits for it with the graph on our own clock.
            if hand_back_failed_device(
                &mut self.alsa_opt,
                &mut self.alsa_fds,
                &self.shared,
                &mut self.handle_xruns,
                &mut self.reopen_gate,
                &mut self.event_stash,
                &mut self.rt_to_ctrl_tx,
                &self.ctrl_efd,
                (
                    self.active_graph_rate,
                    self.shared.target_quantum_at(self.active_graph_rate),
                ),
                self.active_sink,
            ) {
                self.inflight_reopen = Some((self.active_graph_rate, self.active_sink));
                self.aborted_reopen = None;
                self.suspended = true;
                self.awaiting_chain_for_resume = None;
                self.pending_reopen = None;
                self.vs.stop();
                self.vs.publish(&self.shared.varispeed);
                return RtStep::Continue;
            }
            let _ = self.event_stash.push_or_stash(
                RtEvent::FatalError {
                    msg: "ALSA prepare failed",
                },
                &mut self.rt_to_ctrl_tx,
                &self.ctrl_efd,
            );
            return RtStep::Break;
        }
        // No rounded-period remainder from the old queue may enter prime.
        self.carry.clear();
        self.processor.stream_prepared();

        let mut run = self.begin_prime(target_sink, cur_rate, cur_q);
        let step = self.prefill(&mut run);
        if matches!(step, RtStep::Break) {
            return step;
        }
        if self.shared.pipewire_loss.load(Ordering::Acquire) != self.pipewire_loss {
            return RtStep::Continue;
        }
        self.start_cushion(&run);
        if self.shared.pipewire_loss.load(Ordering::Acquire) != self.pipewire_loss {
            return RtStep::Continue;
        }
        self.start_device(&run)
    }

    /// A device that is not running starts from a fresh clock: drain what
    /// plays no more, then publish the rate the graph runs at now.
    fn reset_for_prime(&mut self) -> (u32, u64) {
        let n_dsp = drain_ring(&mut self.dsp_cons) / self.channels;
        let n_dir = drain_ring(&mut self.direct_cons) / self.channels;
        self.shared
            .dsp_drained_prime
            .fetch_add(n_dsp as u64, Ordering::Relaxed);
        self.shared
            .direct_drained_prime
            .fetch_add(n_dir as u64, Ordering::Relaxed);
        self.data_efd.drain();
        self.pacer.reset();
        self.clock_state.reset();

        let default_q = self
            .active_ratio
            .scale_to_input(self.params.period_frames)
            .max(32) as u64;
        let (cur_rate, cur_q) =
            read_target_clock(&self.shared.io, self.active_graph_rate, default_q);
        self.shared.graph_rate.store(cur_rate, Ordering::Release);
        self.shared.quantum.store(cur_q as u32, Ordering::Release);
        note_landing(
            &self.shared,
            &mut self.landed,
            cur_rate,
            self.active_graph_rate,
        );
        (cur_rate, cur_q)
    }

    /// Check if sink switch (e.g. Direct ratio 1 vs DSP resolved ratio),
    /// updated DesiredDspConfig, or rate change requires ALSA reopen;
    /// so does a switch to a sink whose chain is not there (only a
    /// negotiation builds it). `true` when a reopen was requested.
    fn reopen_before_prime(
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
        self.suspended = true;
        self.shared.set_state(EngineState::Switching);
        true
    }

    /// Plan one start: its periods, its pace and whether the stage primes
    /// on its own schedule.
    fn begin_prime(&mut self, target_sink: SinkChoice, cur_rate: u32, cur_q: u64) -> PrimeRun {
        let period_out = self.params.period_frames.max(1);
        // Nominal input frames per period (the exact count varies by
        // one on a rational frame grid; see `PeriodPlanner`).
        let period_in = self.planner.plan(self.active_ratio, period_out).0 as u32;
        let n_prefill_periods = prefill_periods(self.params.buffer_frames, period_out);
        // Prime at the nominal graph rate instead of as fast as the graph
        // can complete: consuming several quanta in a burst outruns the
        // source client's converter, which then fills a cycle with silence
        // (an audible dropout right after playback starts).
        let period_ns = (u64::from(period_in) * 1_000_000_000) / u64::from(cur_rate.max(8_000));
        let cycle_ns = (cur_q.max(1) * 1_000_000_000) / u64::from(cur_rate.max(8_000));
        let prime_deadline_ns = mono_now_ns();
        // The clock delay's geometry is this open's, also when the
        // stage only starts later (a live handover).
        self.vs_delay
            .set_geometry(self.active_ratio, self.active_graph_rate);
        // Varispeed primes on its own schedule: the ring flushed, the
        // scheduler reset, cycles paced at the target speed until each
        // prime period's pull and then the watermark are in.
        let vs_prime = cur_rate == self.active_graph_rate
            && match self.processor.varispeed(
                self.active_sink,
                self.active_ratio,
                self.active_graph_rate,
                self.channels,
            ) {
                Some(port) => {
                    let timing = Timing::new(
                        self.active_graph_rate,
                        vs_period_frames(self.active_ratio, period_out),
                        cur_q as u32,
                    );
                    // The latest command and the new cap first: the
                    // stage resets at the capped target, so the first
                    // prime block plays at it.
                    self.vs
                        .start_priming(timing, port, &self.shared.varispeed_cmd);
                    self.vs_delay = VsDelay::new(self.active_ratio, self.active_graph_rate);
                    self.vs_delay.dac_read(mono_now_ns(), 0, false);
                    self.vs_wake = None;
                    self.pace_q = cur_q;
                    self.pace_rate = cur_rate;
                    true
                }
                None => {
                    self.vs.stop();
                    false
                }
            };
        if vs_prime {
            self.vs_delay
                .set_latency(self.processor.latency_out_frames(target_sink));
        }
        self.vs.publish(&self.shared.varispeed);
        PrimeRun {
            period_out,
            period_in,
            n_prefill_periods,
            period_ns,
            cycle_ns,
            prime_deadline_ns,
            cur_rate,
            cur_q,
            vs_prime,
        }
    }

    /// Fill the device's buffer before starting it: whole periods, on the
    /// plan's pace (or through the stage, on its own).
    fn prefill(&mut self, run: &mut PrimeRun) -> RtStep {
        let Some(alsa) = self.alsa_opt.as_mut() else {
            return RtStep::Continue;
        };
        for p in 0..run.n_prefill_periods {
            if self.shared.pipewire_loss.load(Ordering::Acquire) != self.pipewire_loss {
                return RtStep::Continue;
            }
            if self.shared.stop.load(Ordering::Acquire) {
                return RtStep::Break;
            }
            // A prefill with the source already buffered runs period
            // after period without the RT loop's own checkpoint.
            self.rt_guard.on_iteration(
                &self.shared.rt,
                self.processor.running_generation(),
                self.vs.hold_seq(),
            );
            if !run.vs_prime {
                pace_until(&self.shared, &self.cmd_efd, run.prime_deadline_ns);
            }
            let (prime_in, prime_out) = self.planner.plan(self.active_ratio, run.period_out);
            let prime_timeout_ms = if self.first_prime_after_reopen && p == 0 {
                80
            } else {
                60
            };
            if run.vs_prime {
                // Varispeed: each stage call's planned source frames,
                // on the schedule's priming pace.
                let out_slice = &mut self.out_buf[..prime_out * self.channels];
                let ran = {
                    let mut graph = RtGraph {
                        clock_state: &mut self.clock_state,
                        shared: &self.shared,
                        raw_stream: self.raw_stream,
                        data_efd: &self.data_efd,
                        other: Some(&mut self.direct_cons),
                        channels: self.channels,
                        guard: &mut self.rt_guard,
                        mark: (self.processor.running_generation(), self.vs.hold_seq()),
                    };
                    vsl::run_period(
                        &mut self.vs,
                        &mut graph,
                        &mut self.processor,
                        PeriodBufs {
                            ring: &mut self.dsp_cons,
                            dsp_in: &mut self.dsp_in_buf,
                            direct_in: &self.direct_in_buf,
                            out: out_slice,
                        },
                        &self.shared.varispeed_cmd,
                        PeriodPlan {
                            sink: self.active_sink,
                            ratio: self.active_ratio,
                            graph_rate: self.active_graph_rate,
                            channels: self.channels,
                            pos: self.planner.pos,
                            n_in: prime_in,
                            n_out: prime_out,
                            kind: PullKind::Play,
                            prime_wait_ns: Some(prime_timeout_ms as u64 * 1_000_000),
                            poll: false,
                            quantum: run.cur_q,
                        },
                        &mut self.vs_delay,
                    )
                };
                match ran {
                    Some(played) => {
                        self.shared
                            .dsp_popped_frames
                            .fetch_add(played.taken as u64, Ordering::Relaxed);
                        self.planner.commit(prime_in, prime_out, run.period_out);
                        self.fade_ramp.apply_interleaved(out_slice, self.channels);
                        let (w, _) =
                            self.carry
                                .prime_write(&mut **alsa, out_slice, self.channels, &|| {
                                    self.shared.stop.load(Ordering::Acquire)
                                        || self.shared.release_requested.load(Ordering::Acquire)
                                });
                        self.shared
                            .frames_out
                            .fetch_add(w as u64, Ordering::Relaxed);
                        self.vs_delay.wrote(w, prime_in);
                    }
                    None => {
                        self.vs_delay.clear_pending();
                        if self.carry.is_empty()
                            && let Some(w) = prime_silence(
                                &mut **alsa,
                                &mut self.planner,
                                prime_out,
                                run.period_out,
                            )
                        {
                            self.shared
                                .prime_silence_periods
                                .fetch_add(1, Ordering::Relaxed);
                            self.shared
                                .frames_out
                                .fetch_add(w as u64, Ordering::Relaxed);
                            self.vs_delay.wrote(w, 0);
                        }
                    }
                }
                continue;
            }
            let sample_len_in = prime_in * self.channels;
            let cons_slots = match self.active_sink {
                SinkChoice::Direct => self.direct_cons.slots(),
                _ => self.dsp_cons.slots(),
            };
            let mut completion_ns = None;
            if cons_slots < sample_len_in {
                let completed = self
                    .shared
                    .cycle_counter(self.active_sink == SinkChoice::Direct);
                // A period may need more than one graph cycle when the
                // quantum PipeWire runs is smaller than the period; space
                // them like the steady loop does.
                let max_cycles = (prime_in as u32).div_ceil(run.cur_q.max(1) as u32).max(1);
                for c in 0..max_cycles {
                    if c > 0 {
                        let slots = match self.active_sink {
                            SinkChoice::Direct => self.direct_cons.slots(),
                            _ => self.dsp_cons.slots(),
                        };
                        if slots >= sample_len_in || self.shared.stop.load(Ordering::Acquire) {
                            break;
                        }
                        pace_until(
                            &self.shared,
                            &self.cmd_efd,
                            mono_now_ns().saturating_add(run.cycle_ns / 2),
                        );
                    }
                    trigger_and_wait(
                        &mut self.clock_state,
                        &self.shared,
                        &self.data_efd,
                        self.raw_stream,
                        run.cur_rate,
                        run.cur_q,
                        (p as i64) * (run.period_in as i64),
                        prime_timeout_ms,
                        completed,
                    );
                    completion_ns = Some(mono_now_ns());
                }
            }
            // Never fire the next cycle sooner than one nominal period
            // after either the previous deadline or the previous cycle's
            // completion. A slow first cycle (client startup, chain load)
            // must not turn the remaining primes into a catch-up burst.
            run.prime_deadline_ns =
                next_prime_deadline_ns(run.prime_deadline_ns, completion_ns, run.period_ns);
            let have_data = match self.active_sink {
                SinkChoice::Direct => {
                    let n = drain_ring(&mut self.dsp_cons) / self.channels;
                    self.shared
                        .dsp_drained_unused
                        .fetch_add(n as u64, Ordering::Relaxed);
                    self.direct_cons.slots() >= sample_len_in
                }
                _ => {
                    let n = drain_ring(&mut self.direct_cons) / self.channels;
                    self.shared
                        .direct_drained_unused
                        .fetch_add(n as u64, Ordering::Relaxed);
                    self.dsp_cons.slots() >= sample_len_in
                }
            };
            if have_data {
                match self.active_sink {
                    SinkChoice::Direct => {
                        let n = pop_f32_zero_pad(
                            &mut self.direct_cons,
                            &mut self.direct_in_buf[..sample_len_in],
                        );
                        self.shared
                            .direct_popped_frames
                            .fetch_add((n / self.channels) as u64, Ordering::Relaxed);
                    }
                    _ => {
                        let n = pop_f32_zero_pad(
                            &mut self.dsp_cons,
                            &mut self.dsp_in_buf[..sample_len_in],
                        );
                        self.shared
                            .dsp_popped_frames
                            .fetch_add((n / self.channels) as u64, Ordering::Relaxed);
                    }
                }
                let out_slice = &mut self.out_buf[..prime_out * self.channels];
                self.processor.process_block(
                    self.active_sink,
                    &self.dsp_in_buf[..sample_len_in],
                    &self.direct_in_buf[..sample_len_in],
                    out_slice,
                    self.channels,
                    self.active_ratio,
                    self.active_graph_rate,
                    self.planner.pos,
                );
                self.planner.commit(prime_in, prime_out, run.period_out);
                self.fade_ramp.apply_interleaved(out_slice, self.channels);
                // Auto-start is off: a write that does not fit would
                // wait for room that only `start()` frees.
                let (w, _) = self
                    .carry
                    .prime_write(&mut **alsa, out_slice, self.channels, &|| {
                        self.shared.stop.load(Ordering::Acquire)
                            || self.shared.release_requested.load(Ordering::Acquire)
                    });
                self.shared
                    .frames_out
                    .fetch_add(w as u64, Ordering::Relaxed);
            } else if self.carry.is_empty()
                && let Some(w) =
                    prime_silence(&mut **alsa, &mut self.planner, prime_out, run.period_out)
            {
                self.shared
                    .prime_silence_periods
                    .fetch_add(1, Ordering::Relaxed);
                self.shared
                    .frames_out
                    .fetch_add(w as u64, Ordering::Relaxed);
            }
        }
        self.first_prime_after_reopen = false;

        if self.shared.stop.load(Ordering::Acquire) {
            return RtStep::Break;
        }
        RtStep::Continue
    }

    /// Trigger one extra PipeWire cycle and wait for its completion before
    /// starting ALSA DMA so the ring holds one period ahead of the first
    /// hardware IRQ (avoids a startup race with PipeWire graph wakeup).
    /// When the period and the quantum differ, the cushion also covers the
    /// cycles still owed to a period when it is written.
    fn start_cushion(&mut self, run: &PrimeRun) {
        let ring_frames = self.dsp_cons.buffer().capacity() / self.channels;
        let cushion_slots =
            start_cushion_frames(run.period_in, run.cur_q as u32, ring_frames) * self.channels;
        let max_cushion_cycles = if run.vs_prime {
            // Varispeed's start cushion is the low watermark,
            // on the scheduler's priming pace.
            let want = self.vs.scheduler().watermark();
            let speed = self
                .processor
                .varispeed(
                    self.active_sink,
                    self.active_ratio,
                    self.active_graph_rate,
                    self.channels,
                )
                .map_or(1.0, |port| port.speed());
            let cycles = want.div_ceil(run.cur_q.max(1) as usize) as u64 + 2;
            let timeout_ns = cycles * run.cycle_ns.max(1_000_000) * 2 + 60_000_000;
            let mut graph = RtGraph {
                clock_state: &mut self.clock_state,
                shared: &self.shared,
                raw_stream: self.raw_stream,
                data_efd: &self.data_efd,
                other: Some(&mut self.direct_cons),
                channels: self.channels,
                guard: &mut self.rt_guard,
                mark: (self.processor.running_generation(), self.vs.hold_seq()),
            };
            vsl::fill_until(
                &mut self.vs,
                &mut graph,
                &self.dsp_cons,
                self.channels,
                run.cur_rate,
                run.cur_q,
                &self.vs_delay,
                speed,
                want,
                timeout_ns,
            );
            0
        } else {
            (cushion_slots / self.channels)
                .div_ceil(run.cur_q.max(1) as usize)
                .max(1)
        };
        for c in 0..max_cushion_cycles {
            self.rt_guard.on_iteration(
                &self.shared.rt,
                self.processor.running_generation(),
                self.vs.hold_seq(),
            );
            let have_cushion = match self.active_sink {
                SinkChoice::Direct => self.direct_cons.slots() >= cushion_slots,
                _ => self.dsp_cons.slots() >= cushion_slots,
            };
            if have_cushion || self.shared.stop.load(Ordering::Acquire) {
                break;
            }
            if c == 0 {
                pace_until(&self.shared, &self.cmd_efd, run.prime_deadline_ns);
            } else {
                pace_until(
                    &self.shared,
                    &self.cmd_efd,
                    mono_now_ns().saturating_add(run.cycle_ns / 2),
                );
            }
            let completed = self
                .shared
                .cycle_counter(self.active_sink == SinkChoice::Direct);
            trigger_and_wait(
                &mut self.clock_state,
                &self.shared,
                &self.data_efd,
                self.raw_stream,
                run.cur_rate,
                run.cur_q,
                i64::from(self.active_ratio.scale_to_input(self.params.buffer_frames)),
                60,
                completed,
            );
            // The inactive sink's ring fills too; keep it from overflowing.
            match self.active_sink {
                SinkChoice::Direct => {
                    let n = drain_ring(&mut self.dsp_cons) / self.channels;
                    self.shared
                        .dsp_drained_unused
                        .fetch_add(n as u64, Ordering::Relaxed);
                }
                _ => {
                    let n = drain_ring(&mut self.direct_cons) / self.channels;
                    self.shared
                        .direct_drained_unused
                        .fetch_add(n as u64, Ordering::Relaxed);
                }
            }
        }
    }

    /// Start the DAC; a failed start is handed back, or ends the thread.
    fn start_device(&mut self, run: &PrimeRun) -> RtStep {
        let started = match self.alsa_opt.as_mut() {
            Some(alsa) => alsa.start(),
            None => return RtStep::Continue,
        };
        if started.is_err() {
            if hand_back_failed_device(
                &mut self.alsa_opt,
                &mut self.alsa_fds,
                &self.shared,
                &mut self.handle_xruns,
                &mut self.reopen_gate,
                &mut self.event_stash,
                &mut self.rt_to_ctrl_tx,
                &self.ctrl_efd,
                (
                    self.active_graph_rate,
                    self.shared.target_quantum_at(self.active_graph_rate),
                ),
                self.active_sink,
            ) {
                self.inflight_reopen = Some((self.active_graph_rate, self.active_sink));
                self.aborted_reopen = None;
                self.suspended = true;
                self.awaiting_chain_for_resume = None;
                self.pending_reopen = None;
                self.planner.reset();
                self.carry.clear();
                self.vs.stop();
                self.vs.publish(&self.shared.varispeed);
                return RtStep::Continue;
            }
            let _ = self.event_stash.push_or_stash(
                RtEvent::FatalError {
                    msg: "ALSA start failed",
                },
                &mut self.rt_to_ctrl_tx,
                &self.ctrl_efd,
            );
            return RtStep::Break;
        }
        self.alsa_running = true;
        if run.vs_prime {
            self.vs.finish_priming();
            self.vs.publish(&self.shared.varispeed);
            let queued = self
                .alsa_opt
                .as_mut()
                .and_then(|alsa| alsa.delay().ok())
                .unwrap_or(0);
            self.vs_delay.dac_read(mono_now_ns(), queued, true);
        }
        on_device_started(
            &self.shared,
            &mut self.resume_ack,
            &mut self.event_stash,
            &mut self.rt_to_ctrl_tx,
            &self.ctrl_efd,
        );
        if let Some(alsa) = self.alsa_opt.as_mut()
            && let Ok(d) = alsa.delay()
        {
            self.shared.alsa_delay_frames.store(d, Ordering::Relaxed);
        }
        RtStep::Continue
    }

    fn steady_iteration(
        &mut self,
        target_sink: SinkChoice,
        live_key: Option<NegotiatedKey>,
    ) -> RtStep {
        let run = match self.steady_poll(target_sink, live_key) {
            PollOutcome::Period(run) => run,
            PollOutcome::End(step) => return step,
        };
        self.steady_period(run)
    }

    /// Steady-state polling: wait for the DAC (or an owed graph cycle), then
    /// read its status and plan the period it opens.
    fn steady_poll(
        &mut self,
        target_sink: SinkChoice,
        live_key: Option<NegotiatedKey>,
    ) -> PollOutcome {
        self.pollfds.clear();
        self.pollfds.extend_from_slice(&self.alsa_fds);
        let cmd_idx = self.pollfds.len();
        let cmd_fd = self.cmd_efd.as_raw_fd();
        let data_fd = self.data_efd.as_raw_fd();
        self.pollfds.push(libc::pollfd {
            fd: cmd_fd,
            events: libc::POLLIN,
            revents: 0,
        });
        // Varispeed also wakes on each cycle completion (`data_efd`).
        let data_idx = self.vs.is_active().then(|| {
            self.pollfds.push(libc::pollfd {
                fd: data_fd,
                events: libc::POLLIN,
                revents: 0,
            });
            self.pollfds.len() - 1
        });
        // Wake for an owed graph cycle (period/quantum mismatch, or the
        // varispeed schedule's next slot) as well as for the DAC.
        let next_due = if self.vs.is_active() {
            self.vs_wake
        } else {
            self.pacer.next_due_ns()
        };
        let timeout_ns = next_due.map_or(200_000_000, |due| {
            due.saturating_sub(mono_now_ns()).min(200_000_000)
        });
        let timeout = libc::timespec {
            tv_sec: (timeout_ns / 1_000_000_000) as libc::time_t,
            tv_nsec: (timeout_ns % 1_000_000_000) as libc::c_long,
        };
        let rc = unsafe {
            libc::ppoll(
                self.pollfds.as_mut_ptr(),
                self.pollfds.len() as libc::nfds_t,
                &timeout,
                std::ptr::null(),
            )
        };
        self.vs
            .sync_hold(&self.shared.varispeed_cmd, &self.shared.varispeed);
        self.rt_guard.on_iteration(
            &self.shared.rt,
            self.processor.running_generation(),
            self.vs.hold_seq(),
        );
        if self.shared.pipewire_loss.load(Ordering::Acquire) != self.pipewire_loss {
            return PollOutcome::End(RtStep::Continue);
        }
        if rc >= 0 && self.vs.is_active() {
            // A completion or the slot time: the schedule may trigger the
            // next cycle. The ALSA fds ready in the same ppoll are handled
            // below as usual.
            let completed = data_idx.is_some_and(|i| self.pollfds[i].revents != 0);
            if completed {
                self.data_efd.drain();
            }
            if completed || self.vs_wake.is_some_and(|w| mono_now_ns() >= w) {
                let speed = self
                    .processor
                    .varispeed(
                        self.active_sink,
                        self.active_ratio,
                        self.active_graph_rate,
                        self.channels,
                    )
                    .map_or(1.0, |port| port.speed());
                let mut graph = RtGraph {
                    clock_state: &mut self.clock_state,
                    shared: &self.shared,
                    raw_stream: self.raw_stream,
                    data_efd: &self.data_efd,
                    other: None,
                    channels: self.channels,
                    guard: &mut self.rt_guard,
                    mark: (self.processor.running_generation(), self.vs.hold_seq()),
                };
                self.vs_wake = vsl::poll_trigger(
                    &mut self.vs,
                    &mut graph,
                    &self.dsp_cons,
                    self.channels,
                    self.pace_rate,
                    self.pace_q,
                    &self.vs_delay,
                    speed,
                );
            }
        } else if rc >= 0
            && self
                .pacer
                .take_due(mono_now_ns(), self.pace_q, self.pace_rate)
        {
            self.clock_state.advance_and_trigger(
                &self.shared.io,
                self.raw_stream.0.as_ptr(),
                self.pace_rate,
                self.pace_q,
                self.pace_delay_graph,
            );
        }
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) {
                return PollOutcome::End(RtStep::Continue);
            }
            let _ = self.event_stash.push_or_stash(
                RtEvent::FatalError {
                    msg: "ALSA poll error",
                },
                &mut self.rt_to_ctrl_tx,
                &self.ctrl_efd,
            );
            return PollOutcome::End(RtStep::Break);
        }
        if self.pollfds[cmd_idx].revents != 0 {
            self.cmd_efd.drain();
            return PollOutcome::End(RtStep::Continue);
        }
        if rc == 0 {
            return PollOutcome::End(RtStep::Continue);
        }
        if data_idx.is_some() && self.pollfds[..cmd_idx].iter().all(|p| p.revents == 0) {
            // Only a cycle completion: nothing for the DAC yet.
            return PollOutcome::End(RtStep::Continue);
        }

        let Some(alsa) = self.alsa_opt.as_mut() else {
            return PollOutcome::End(RtStep::Continue);
        };
        let _ = alsa.poll_revents(&self.pollfds[..cmd_idx]);

        let (avail, delay) = match alsa.avail_and_delay() {
            Ok(v) => v,
            Err(_) => {
                note_xruns(&self.shared, alsa.xruns(), &mut self.handle_xruns);
                self.alsa_running = false;
                return PollOutcome::End(RtStep::Continue);
            }
        };
        self.shared
            .alsa_delay_frames
            .store(delay, Ordering::Relaxed);
        note_xruns(&self.shared, alsa.xruns(), &mut self.handle_xruns);
        // The clock delay's DAC term, tracked from here to each trigger.
        self.vs_delay.dac_read(mono_now_ns(), delay, true);
        self.vs_delay.clear_pending();
        // The followers' convention: the status's delay at its timestamp
        // (the last pointer update), not at the time this code runs: the
        // wakeup's lateness would make every follower play that much late.
        // Only a running stream's: stopped (an xrun), the status still has a
        // timestamp, with a delay of 0 (the end of what was written, not the
        // DAC's position).
        match alsa.status_reading() {
            Ok((ts, d, true)) if ts > 0 => self.processor.dac_read(d, ts),
            Ok((_, _, false)) => {}
            _ if alsa.is_running() => self.processor.dac_read(delay, mono_raw_now_ns()),
            _ => {}
        }

        if alsa.needs_restart()
            || !alsa.is_running()
            || self.shared.device_gone.load(Ordering::Relaxed)
        {
            self.alsa_running = false;
            return PollOutcome::End(RtStep::Continue);
        }

        let default_q = self
            .active_ratio
            .scale_to_input(self.params.period_frames)
            .max(32) as u64;
        let (cur_rate, cur_q) =
            read_target_clock(&self.shared.io, self.active_graph_rate, default_q);
        self.shared.graph_rate.store(cur_rate, Ordering::Release);
        self.shared.quantum.store(cur_q as u32, Ordering::Release);
        note_landing(
            &self.shared,
            &mut self.landed,
            cur_rate,
            self.active_graph_rate,
        );

        // Check if active sink switch, updated DesiredDspConfig, or rate switch requires ALSA reopen.
        let need_reopen = decide_rt_reopen(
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
                && !self.processor.has_chain_for(target_sink, self.active_ratio));
        if need_reopen && self.pending_reopen.is_none() {
            self.pending_reopen = Some((cur_rate, cur_q as u32, target_sink));
            let fade_out_frames = ((self.params.rate as usize) * FADE_MS) / 1000;
            self.fade_ramp.start_fade_out(fade_out_frames);
            self.shared.fade_outs.fetch_add(1, Ordering::Relaxed);
            self.shared.set_state(EngineState::Switching);
        } else if target_sink != self.active_sink && self.pending_reopen.is_none() {
            self.active_sink = target_sink;
        }

        let period_out = self.params.period_frames.max(1);
        let (chunk_in, chunk_out) = self.planner.plan(self.active_ratio, period_out);
        if (avail as usize) < chunk_out {
            return PollOutcome::End(RtStep::Continue);
        }
        // Frames the prefill planned beyond the buffer go out first, before
        // any input is taken for the next block.
        match write_carry_ahead(
            &mut self.carry,
            &mut **alsa,
            self.channels,
            &self.shared,
            self.pipewire_loss,
        ) {
            CarryNext::Block => {}
            CarryNext::Wait => return PollOutcome::End(RtStep::Continue),
            CarryNext::Restart => {
                self.alsa_running = false;
                return PollOutcome::End(RtStep::Continue);
            }
        }
        PollOutcome::Period(SteadyRun {
            delay,
            cur_rate,
            cur_q,
            chunk_in,
            chunk_out,
            period_out,
        })
    }

    /// One DAC period: varispeed's part, the block, its write, and the
    /// reopen or graph cycle it leaves owed.
    fn steady_period(&mut self, run: SteadyRun) -> RtStep {
        // Varispeed: take the schedule over, retune it, or hand it back
        // (once the ring holds the first raw pull). No stage runs while the
        // graph moved to another rate (a reopen is fading out; the input is
        // discarded then).
        {
            let vs_period = vs_period_frames(self.active_ratio, run.period_out);
            let mark = (self.processor.running_generation(), self.vs.hold_seq());
            let port = if run.cur_rate == self.active_graph_rate {
                self.processor.varispeed(
                    self.active_sink,
                    self.active_ratio,
                    self.active_graph_rate,
                    self.channels,
                )
            } else {
                None
            };
            let raw_pull = if self.active_sink == SinkChoice::Dsp {
                run.chunk_in
            } else {
                0
            };
            let wait_ns = (run.chunk_in as u64 * 1_000_000_000)
                / u64::from(self.active_graph_rate.max(1))
                / 2;
            let mut graph = RtGraph {
                clock_state: &mut self.clock_state,
                shared: &self.shared,
                raw_stream: self.raw_stream,
                data_efd: &self.data_efd,
                other: None,
                channels: self.channels,
                guard: &mut self.rt_guard,
                mark,
            };
            let h = vsl::handover(
                &mut self.vs,
                &mut graph,
                &self.dsp_cons,
                port,
                self.channels,
                self.active_graph_rate,
                vs_period,
                run.cur_q as u32,
                raw_pull,
                &self.vs_delay,
                wait_ns,
            );
            if matches!(h, Handover::Started | Handover::Restarted) {
                self.vs_delay
                    .set_geometry(self.active_ratio, self.active_graph_rate);
            }
            if let Handover::HandedBack { .. } = h {
                self.pacer.reset();
                if self.active_sink == SinkChoice::Dsp {
                    // What the refill did not bring in yet: a period and a
                    // quantum, so the raw path's next pull finds them.
                    let q = run.cur_q.max(1) as usize;
                    let want = run.chunk_in + q;
                    let fill = vsl::ring_fill(&self.dsp_cons, self.channels);
                    self.pacer.owe(want.saturating_sub(fill).div_ceil(q) as u32);
                }
            }
            if h != Handover::Unchanged {
                self.vs.publish(&self.shared.varispeed);
            }
        }
        if self.vs.is_active() {
            self.pace_q = run.cur_q;
            self.pace_rate = run.cur_rate;
        } else {
            self.vs_wake = None;
        }

        let out_samples_len = run.chunk_out * self.channels;
        // Varispeed: the period's stage calls (split when the period is
        // longer than one call takes), each planned, pulled and processed;
        // the schedule is polled around each block.
        let mut t0 = mono_now_ns();
        let vs_ran = if self.vs.is_active()
            && self
                .processor
                .varispeed(
                    self.active_sink,
                    self.active_ratio,
                    self.active_graph_rate,
                    self.channels,
                )
                .is_some()
        {
            let nd = drain_ring(&mut self.direct_cons) / self.channels;
            self.shared
                .direct_drained_unused
                .fetch_add(nd as u64, Ordering::Relaxed);
            self.vs_delay
                .set_latency(self.processor.latency_out_frames(self.active_sink));
            let mut graph = RtGraph {
                clock_state: &mut self.clock_state,
                shared: &self.shared,
                raw_stream: self.raw_stream,
                data_efd: &self.data_efd,
                other: None,
                channels: self.channels,
                guard: &mut self.rt_guard,
                mark: (self.processor.running_generation(), self.vs.hold_seq()),
            };
            let played = vsl::run_period(
                &mut self.vs,
                &mut graph,
                &mut self.processor,
                PeriodBufs {
                    ring: &mut self.dsp_cons,
                    dsp_in: &mut self.dsp_in_buf,
                    direct_in: &self.direct_in_buf,
                    out: &mut self.out_buf[..out_samples_len],
                },
                &self.shared.varispeed_cmd,
                PeriodPlan {
                    sink: self.active_sink,
                    ratio: self.active_ratio,
                    graph_rate: self.active_graph_rate,
                    channels: self.channels,
                    pos: self.planner.pos,
                    n_in: run.chunk_in,
                    n_out: run.chunk_out,
                    kind: PullKind::Play,
                    prime_wait_ns: None,
                    poll: true,
                    quantum: run.cur_q,
                },
                &mut self.vs_delay,
            );
            if let Some(played) = played {
                self.shared
                    .dsp_popped_frames
                    .fetch_add(played.taken as u64, Ordering::Relaxed);
            }
            played
        } else {
            None
        };
        if let Some(played) = vs_ran {
            self.vs_wake = played.wake_at_ns;
        }
        let in_samples_len =
            vs_ran.map_or(run.chunk_in * self.channels, |r| r.pulled * self.channels);

        let popped = match self.active_sink {
            _ if vs_ran.is_some() => vs_ran.map_or(0, |r| r.taken * self.channels),
            SinkChoice::Direct => {
                let nd = drain_ring(&mut self.dsp_cons) / self.channels;
                self.shared
                    .dsp_drained_unused
                    .fetch_add(nd as u64, Ordering::Relaxed);
                let (n, gone) = take_block_input(
                    &mut self.direct_cons,
                    &mut self.direct_in_buf[..in_samples_len],
                    run.cur_rate,
                    self.active_graph_rate,
                );
                self.shared
                    .direct_popped_frames
                    .fetch_add((n / self.channels) as u64, Ordering::Relaxed);
                self.shared
                    .direct_drained_unused
                    .fetch_add((gone / self.channels) as u64, Ordering::Relaxed);
                // Discarded input is no underrun.
                if gone > 0 { in_samples_len } else { n }
            }
            _ => {
                let nd = drain_ring(&mut self.direct_cons) / self.channels;
                self.shared
                    .direct_drained_unused
                    .fetch_add(nd as u64, Ordering::Relaxed);
                let (n, gone) = take_block_input(
                    &mut self.dsp_cons,
                    &mut self.dsp_in_buf[..in_samples_len],
                    run.cur_rate,
                    self.active_graph_rate,
                );
                self.shared
                    .dsp_popped_frames
                    .fetch_add((n / self.channels) as u64, Ordering::Relaxed);
                self.shared
                    .dsp_drained_unused
                    .fetch_add((gone / self.channels) as u64, Ordering::Relaxed);
                // Discarded input is no underrun.
                if gone > 0 { in_samples_len } else { n }
            }
        };
        if popped < in_samples_len {
            self.shared.ring_underruns.fetch_add(1, Ordering::Relaxed);
            let missing_frames = ((in_samples_len - popped) / self.channels) as u64;
            match self.active_sink {
                SinkChoice::Direct => {
                    self.shared
                        .direct_zero_periods
                        .fetch_add(1, Ordering::Relaxed);
                    self.shared
                        .direct_zero_frames
                        .fetch_add(missing_frames, Ordering::Relaxed);
                }
                _ => {
                    self.shared.dsp_zero_periods.fetch_add(1, Ordering::Relaxed);
                    self.shared
                        .dsp_zero_frames
                        .fetch_add(missing_frames, Ordering::Relaxed);
                }
            }
        }

        if let Some(stall) = self.test_stall
            && !self.stalled_once
            && self.shared.frames_out.load(Ordering::Relaxed) >= stall.after_frames_out
        {
            self.stalled_once = true;
            thread::sleep(Duration::from_millis(stall.stall_ms));
        }

        if vs_ran.is_none() {
            t0 = mono_now_ns();
            self.processor.process_block(
                self.active_sink,
                &self.dsp_in_buf[..in_samples_len],
                &self.direct_in_buf[..in_samples_len],
                &mut self.out_buf[..out_samples_len],
                self.channels,
                self.active_ratio,
                self.active_graph_rate,
                self.planner.pos,
            );
        }
        self.planner
            .commit(run.chunk_in, run.chunk_out, run.period_out);
        let dt_ns = mono_now_ns().saturating_sub(t0);
        let cycle_ns =
            (run.chunk_in as f64) * 1_000_000_000.0 / (self.active_graph_rate.max(1) as f64);
        let inst_load = if cycle_ns > 0.0 {
            (dt_ns as f64) / cycle_ns
        } else {
            0.0
        };
        self.processor.note_processing_load(inst_load);
        self.dsp_load_ewma = self.dsp_load_ewma * 0.9 + inst_load * 0.1;
        self.shared
            .dsp_load_bits
            .store(self.dsp_load_ewma.to_bits(), Ordering::Relaxed);
        // `rt_load_max`, and the processing budget varispeed's cap is
        // derated for.
        self.vs.note_load(
            mono_now_ns(),
            inst_load,
            self.processor.varispeed(
                self.active_sink,
                self.active_ratio,
                self.active_graph_rate,
                self.channels,
            ),
        );
        self.shared
            .rt_load_max_bits
            .store(self.vs.load().peak().to_bits(), Ordering::Relaxed);

        self.fade_ramp
            .apply_interleaved(&mut self.out_buf[..out_samples_len], self.channels);

        let shared = &self.shared;
        let stop_write = || {
            shared.stop.load(Ordering::Acquire) || shared.release_requested.load(Ordering::Acquire)
        };
        let Some(alsa) = self.alsa_opt.as_mut() else {
            return RtStep::Continue;
        };
        let write_res = alsa
            .write_i32_all_until(&self.out_buf[..out_samples_len], stop_write)
            .ok();
        note_xruns(&self.shared, alsa.xruns(), &mut self.handle_xruns);
        self.rt_guard.period_done(&self.shared.rt);

        match write_res {
            Some(written) => {
                self.shared
                    .frames_out
                    .fetch_add(written as u64, Ordering::Relaxed);
                self.vs_delay.wrote(written, run.chunk_in);
            }
            None => {
                self.alsa_running = false;
                return RtStep::Continue;
            }
        }

        if alsa.needs_restart() || !alsa.is_running() {
            self.alsa_running = false;
            return RtStep::Continue;
        }

        if let Some((target_rate, target_quantum, reopen_sink)) = self.pending_reopen
            && self.fade_ramp.is_fade_out_done()
        {
            let _ = alsa.drop_frames();
            if self.alsa_opt.is_some()
                && self.reopen_gate.rt_try_begin_reopen()
                && let Some(old_alsa) = take_counted(
                    &mut self.alsa_opt,
                    |a| a.xruns(),
                    &self.shared,
                    &mut self.handle_xruns,
                )
            {
                let old_fds = std::mem::take(&mut self.alsa_fds);
                self.inflight_reopen = Some((target_rate, reopen_sink));
                let _ = self.event_stash.push_or_stash(
                    RtEvent::NeedReopen {
                        target_rate,
                        target_quantum,
                        target_sink: reopen_sink,
                        old_alsa: Some(old_alsa),
                        old_fds,
                        device_failed: false,
                    },
                    &mut self.rt_to_ctrl_tx,
                    &self.ctrl_efd,
                );
                self.shared.reopens.fetch_add(1, Ordering::Relaxed);
                self.alsa_running = false;
                self.suspended = true;
                self.pending_reopen = None;
                return RtStep::Continue;
            }
            self.pending_reopen = None;
        }

        // One graph cycle per quantum consumed. Cycles a period owes beyond
        // the first are fired from the poll above, spaced (never back to
        // back: the source clients could not keep up and PipeWire would
        // fill those cycles with silence).
        if self.vs.is_active() {
            self.vs.publish(&self.shared.varispeed);
            return RtStep::Continue;
        }
        self.pacer.consumed(run.chunk_in as u64, run.cur_q);
        self.pace_q = run.cur_q;
        self.pace_rate = run.cur_rate;
        // The DAC's queue, and the alignment delay ahead of the chain
        // (multi-device; zero without followers).
        self.pace_delay_graph = i64::from(
            self.active_ratio
                .scale_to_input(run.delay.clamp(0, i64::from(u32::MAX)) as u32),
        ) + self.processor.alignment_frames(self.active_sink) as i64;
        if self.pacer.take_due(mono_now_ns(), run.cur_q, run.cur_rate) {
            self.clock_state.advance_and_trigger(
                &self.shared.io,
                self.raw_stream.0.as_ptr(),
                run.cur_rate,
                run.cur_q,
                self.pace_delay_graph,
            );
        }
        RtStep::Continue
    }

    fn finish(&mut self) {
        self.event_stash
            .flush(&mut self.rt_to_ctrl_tx, &self.ctrl_efd);
        if let Some(mut alsa) = take_counted(
            &mut self.alsa_opt,
            |a| a.xruns(),
            &self.shared,
            &mut self.handle_xruns,
        ) {
            if self.alsa_running {
                let _ = alsa.drop_frames();
            }
            let old_fds = std::mem::take(&mut self.alsa_fds);
            let _ = self.event_stash.push_or_stash(
                RtEvent::ReleasedIdle {
                    old_alsa: Some(alsa),
                    old_fds,
                },
                &mut self.rt_to_ctrl_tx,
                &self.ctrl_efd,
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn run_alsa_thread<P: EngineAudioProcessor>(
    config: EngineDriverConfig,
    init_rate: u32,
    init_ratio: RateRatio,
    init_desired: DesiredDspConfig,
    init_key: Option<NegotiatedKey>,
    init_required_seq: Option<u64>,
    init_hold_error: bool,
    alsa_init: Option<Box<AlsaOutput>>,
    init_params: NegotiatedParams,
    alsa_fds: Vec<libc::pollfd>,
    raw_stream: SendRawStream,
    shared: Arc<SharedEngineState>,
    cmd_efd: Arc<EventFd>,
    data_efd: Arc<EventFd>,
    ctrl_efd: Arc<EventFd>,
    dsp_cons: rtrb::Consumer<f32>,
    direct_cons: rtrb::Consumer<f32>,
    ctrl_to_rt_rx: rtrb::Consumer<RtControlCmd>,
    rt_to_ctrl_tx: rtrb::Producer<RtEvent>,
    processor: P,
    test_stall: Option<TestStallConfig>,
) {
    let mut rt = RtThread::new(
        config,
        init_rate,
        init_ratio,
        init_desired,
        init_key,
        alsa_init,
        init_params,
        alsa_fds,
        raw_stream,
        shared,
        cmd_efd,
        data_efd,
        ctrl_efd,
        dsp_cons,
        direct_cons,
        ctrl_to_rt_rx,
        rt_to_ctrl_tx,
        processor,
        test_stall,
    );
    rt.start(init_hold_error, init_required_seq);
    rt.run();
}

// ------------------------------------------------- varispeed in the RT loop
//
// The RT loop's varispeed steps live here, apart from the loop, so the loop
// itself only calls them.

/// The largest nominal period, graph frames, the planner asks for at
/// `ratio` (a rational grid varies by a frame): the scheduler's `P`.
/// How early the free-running clock (no device) may fire a cycle: the
/// wait before it is a timed `ppoll`, which can wake a little late but
/// never much early.
pub(crate) const FREE_RUN_EARLY_NS: u64 = 250_000;

/// The RT thread's device failed in a way a restart of the stream cannot
/// fix (usually it was unplugged): hand it to the control thread for a
/// reopen ([`RtEvent::NeedReopen`] with `device_failed`). A failed reopen
/// then waits for the device while the graph runs on the RT thread's own
/// clock. `false` when a reopen is already in flight (the caller then ends
/// the thread).
#[allow(clippy::too_many_arguments)]
pub(crate) fn hand_back_failed_device<const N: usize>(
    alsa_opt: &mut Option<Box<AlsaOutput>>,
    alsa_fds: &mut Vec<libc::pollfd>,
    shared: &SharedEngineState,
    handle_xruns: &mut u64,
    reopen_gate: &mut ReopenGate,
    event_stash: &mut BoundedEventStash<RtEvent, N>,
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

pub(crate) fn vs_period_frames(ratio: RateRatio, period_out: u32) -> u32 {
    let period_out = period_out.max(1);
    if ratio.is_integer() {
        (period_out / ratio.up.max(1)).max(1)
    } else {
        (u64::from(period_out) * u64::from(ratio.down)).div_ceil(u64::from(ratio.up)) as u32 + 1
    }
}

// ------------------------------------------------ the RT loop's timed steps

/// Fire a graph cycle and wait for its completion (or the timeout), the
/// device's wakeup `data_efd` drained meanwhile.
#[allow(clippy::too_many_arguments)]
fn trigger_and_wait(
    clock_state: &mut DriverClockState,
    shared: &SharedEngineState,
    data_efd: &EventFd,
    stream: SendRawStream,
    cur_rate: u32,
    cur_q: u64,
    delay_graph: i64,
    timeout_ms: i32,
    completed: &AtomicU64,
) {
    if shared.pipewire_loss.load(Ordering::Acquire) != stream.1 {
        return;
    }
    let before = completed.load(Ordering::Acquire);
    clock_state.advance_and_trigger(&shared.io, stream.0.as_ptr(), cur_rate, cur_q, delay_graph);
    let mut pfd = [libc::pollfd {
        fd: data_efd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    }];
    let start_wait_ns = mono_now_ns();
    let timeout_ns = (timeout_ms.max(0) as u64) * 1_000_000;
    while completed.load(Ordering::Acquire) == before
        && !shared.stop.load(Ordering::Acquire)
        && shared.pipewire_loss.load(Ordering::Acquire) == stream.1
    {
        let elapsed_ns = mono_now_ns().saturating_sub(start_wait_ns);
        if elapsed_ns >= timeout_ns {
            break;
        }
        let rem_ms = ((timeout_ns - elapsed_ns) / 1_000_000).max(1) as i32;
        unsafe {
            libc::poll(pfd.as_mut_ptr(), 1, rem_ms);
        }
        data_efd.drain();
    }
}

/// Wait until `deadline_ns` or a stop, draining control commands meanwhile.
fn pace_until(shared: &SharedEngineState, cmd_efd: &EventFd, deadline_ns: u64) {
    loop {
        let now = mono_now_ns();
        if now >= deadline_ns || shared.stop.load(Ordering::Acquire) {
            break;
        }
        let rem_ms = ((deadline_ns - now) / 1_000_000).max(1) as i32;
        let mut fds = [libc::pollfd {
            fd: cmd_efd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        }];
        unsafe {
            libc::poll(fds.as_mut_ptr(), 1, rem_ms);
        }
        cmd_efd.drain();
    }
}
