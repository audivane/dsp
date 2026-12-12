//! ALSA real-time thread: the paced pull loop and its varispeed steps.

mod event_stash;
pub(super) mod graph;
mod idle;
mod prime;
mod steady;
mod transitions;

use super::*;
use crate::clock::{DriverClockState, EventFd, FadeRamp, mono_now_ns, read_target_clock};
use crate::lifecycle::{
    DesiredDspConfig, NegotiatedKey, PlaybackSessions, ReopenGate, decide_rt_reopen,
};
use audivane_io_alsa::{AlsaOutput, NegotiatedParams, silence_alsa_lib_on_this_thread};
use audivane_io_core::varispeed::r#loop::{self as vsl, PeriodBufs, PeriodPlan, VsDelay};
use audivane_io_core::varispeed::rt::VarispeedDriver;
use audivane_io_core::varispeed::sched::{PullKind, Timing};
use audivane_protocol::RateRatio;
use audivane_protocol::ipc::{EngineState, SinkChoice};
use event_stash::RtEventStash;
use graph::CyclePacer;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use steady::SteadyRun;
use transitions::{ResumeGate, hand_back_failed_device};

/// Count the open's landing once: the graph runs at the rate the device
/// was opened for (a graph move it asked for, if any, was followed).
#[inline]
fn note_landing(shared: &SharedEngineState, landed: &mut bool, cur_rate: u32, opened_rate: u32) {
    if !*landed && cur_rate == opened_rate {
        *landed = true;
        shared.graph_landings.fetch_add(1, Ordering::AcqRel);
    }
}

/// What one turn of the RT loop ends in: the loop goes on, or the thread
/// stops.
#[derive(Clone, Copy)]
enum RtStep {
    Continue,
    Break,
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
    event_stash: RtEventStash,

    rt_guard: crate::rt_overload::RtLoopGuard,
    clock_state: DriverClockState,
    fade_ramp: FadeRamp,
    alsa_running: bool,
    /// A running PCM with only silence queued, or being primed for silence.
    idle_pcm: bool,
    idle_prefill: u32,
    suspended: bool,
    resume: ResumeGate,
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
    #[cfg(feature = "pipewire-test-faults")]
    test_stall: Option<super::test_faults::TestStall>,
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
        mut processor: P,
    ) -> Self {
        processor.set_device_period(init_params.period_frames);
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
        let event_stash = RtEventStash::default();
        // alsa-lib's own messages (a failed recovery `prepare`) go to a
        // counter the control thread logs, not to stderr from this thread.
        silence_alsa_lib_on_this_thread();
        // After the allocations above.
        let rt_guard = crate::rt_overload::RtLoopGuard::start(&shared.rt, config.rt_priority);
        // Started without the device: as after a failed open, the control
        // thread's retry (`device_retry`) opens it.
        let aborted_reopen = started_missing.then_some((init_rate, SinkChoice::Dsp));
        let seen_retry = shared.device_retry.load(Ordering::Acquire);
        #[cfg(feature = "pipewire-test-faults")]
        let test_stall = shared.test_faults.stall_at_rate(
            init_rate,
            init_desired.resolve_ratio_for(SinkChoice::Dsp, init_rate),
        );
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
            idle_pcm: false,
            idle_prefill: 0,
            suspended: false,
            resume: ResumeGate::default(),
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
            #[cfg(feature = "pipewire-test-faults")]
            test_stall,
            vs: VarispeedDriver::new(),
            vs_wake: None,
            vs_delay: VsDelay::default(),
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
        let keep_awake = self.shared.keep_dac_awake.load(Ordering::Acquire);
        if let Some(alsa) = &mut self.alsa_opt {
            alsa.set_suspend_recovery(!keep_awake);
        }
        if !want_active {
            if keep_awake {
                if !self.idle_pcm {
                    self.finish_playback(true);
                    self.idle_pcm = true;
                }
                return self.keep_device_awake(None, live_key);
            }
            self.stop_idle_device();
            return RtStep::Continue;
        }

        if self.idle_pcm {
            return self.keep_device_awake(Some(target_sink), live_key);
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
    );
    rt.start(init_hold_error, init_required_seq);
    rt.run();
}

/// The largest nominal period, graph frames, the planner asks for at
/// `ratio` (a rational grid varies by a frame): the scheduler's `P`.
fn vs_period_frames(ratio: RateRatio, period_out: u32) -> u32 {
    let period_out = period_out.max(1);
    if ratio.is_integer() {
        (period_out / ratio.up.max(1)).max(1)
    } else {
        (u64::from(period_out) * u64::from(ratio.down)).div_ceil(u64::from(ratio.up)) as u32 + 1
    }
}
