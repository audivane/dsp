//! The audio thread: woken by the DAC, it consumes the endpoints, runs the
//! engine's processor and writes exactly one period to the device.
//!
//! The thread owns the DAC stream (WASAPI streams are thread-affine), so
//! it also opens and closes it, when the control thread asks
//! ([`RtCmd::Open`], [`RtCmd::Close`]); opens happen only while nothing
//! plays. Everything else on the playing path is allocation-free and
//! lock-free: commands arrive on an `rtrb` ring, events leave on another
//! (stashed when full) and an event wakes the control thread.
//!
//! Per wakeup while playing:
//!
//! 1. Wait on the device's event and the command event.
//! 2. Read the DAC (delay, QPC time) and tell the processor, with the
//!    frames it output that wait in `stage` for the next write.
//! 3. Pick the sink (Direct while its endpoint is active, else DSP) and
//!    check whether the open still fits ([`decide_rt_reopen`]); if not,
//!    fade the outgoing stream out (taking only the input the fade
//!    plays), let the device play out, then stop and hand the device back
//!    to the control thread.
//! 4. Plan the period on the ratio's frame grid (frames carried from the
//!    last period count), exchange with the endpoints (the active one's
//!    frames kept, the other's nominal share discarded), process, write
//!    one period.
//!
//! When the endpoint goes inactive the chain's tail is flushed with
//! silence (a 5 ms fade at its end), a few silent periods let the device
//! play out, and the stream stops. Without a device (missing, released,
//! failed) the thread consumes the active endpoints on its own clock and
//! discards the audio, so clients keep real time.
//!
//! Varispeed: while the processor runs a stage for the sink, the period's
//! nominal frames go through it ([`crate::vs`]): the exchange tops a carry
//! up to the next pull's bound and the stage pulls from the carry, so the
//! active endpoint is consumed at the stage's speed on the DAC clock.

mod event_stash;
mod period;

use crate::endpoint::{EP_DIRECT, EP_DSP, EndpointBackend, EpState, Exchange, ep_of};
use crate::hold::dsp_held;
use crate::shared::Shared;
use crate::system::{CmdEvent, Dac, DacError, DacParams, DacSystem, OpenRequest, Wake};
use crate::tap::WireTap;
use crate::vs::{self, VsFeed};
use audivane_io_core::driver::{EngineAudioProcessor, VS_MAX_SRC_FRAMES, sink_to_u8};
use audivane_io_core::lifecycle::{
    BypassLeg, DesiredDspConfig, NegotiatedKey, PlaybackSessions, ResumeChainStatus,
    decide_rt_reopen, resume_chain_status, rt_takes,
};
use audivane_io_core::output_plan::RatioOpen;
use audivane_io_core::varispeed::sched::{MAX_SPEED, pull_bound};
use audivane_protocol::RateRatio;
use audivane_protocol::ipc::{EngineState, SinkChoice};
use event_stash::RtEventStash;
use std::sync::Arc;
use std::sync::atomic::Ordering;

/// The fade-out before a live reopen, and the fade-in after it when the
/// same stream goes on.
pub(crate) const FADE_MS: u32 = 25;
/// The fade at the end of the flushed tail.
pub(crate) const TAIL_CUT_MS: u32 = 5;
/// How often the thread looks at the endpoints while idle or without a
/// device (also the free-run clock's tick).
const IDLE_WAIT_MS: u32 = 10;
/// The wait while a starting device's events are still uneven.
const STARTUP_WAIT_MS: u32 = 200;
/// The longest a stream through a varispeed stage waits before its first
/// period for the endpoint to hold that period's largest pull.
const VS_PRIME_MAX_NS: u64 = 50_000_000;

/// Control thread to audio thread. Not boxed: a box would be freed on the
/// audio thread, and a ring of 64 slots of this size is small.
#[allow(clippy::large_enum_variant)]
pub(crate) enum RtCmd {
    /// The desired DSP config moved on.
    Desired(DesiredDspConfig),
    /// Open the device (closing one that is open). Replies
    /// [`RtEvent::Opened`] with the same `id`. All attempts from one
    /// hand-back carry the same `reopen`.
    Open {
        id: u64,
        reopen: u64,
        req: Box<OpenRequest>,
    },
    /// Play the opened device as negotiated. Replies [`RtEvent::Resumed`]
    /// with the same `id` once its chain is in, unless the device closes
    /// first.
    Resume(Resume),
    /// Close the device; `released`: stay without it until a reopen
    /// (`release_device`), else wait for the endpoints as a failed open
    /// does. Replies [`RtEvent::Closed`] with the same `id`.
    Close { id: u64, released: bool },
    /// The last open failed: run on the own clock and ask again when the
    /// route or the rate changes.
    /// `unplayable`: the device cannot play `rate` for `sink` at all.
    Aborted {
        rate: u32,
        sink: SinkChoice,
        unplayable: bool,
        native_only: bool,
    },
    /// Hand the device back for a reopen ([`RtEvent::NeedReopen`]), now or
    /// once the current stream allows.
    Reopen,
}

/// In addition to a rate or sink change, what can make a failed open work.
#[derive(Clone, Copy)]
enum RetryOn {
    NewStream(u64),
    ConversionPolicy { native_only: bool },
}

/// What a negotiated open resumes with.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Resume {
    /// The control thread's request this resume plays (that of the open
    /// it follows): [`RtEvent::Resumed`] carries it back.
    pub id: u64,
    pub graph_rate: u32,
    pub ratio: RateRatio,
    pub sink: SinkChoice,
    pub desired: DesiredDspConfig,
    pub key: NegotiatedKey,
    pub required_seq: Option<u64>,
    /// No chain could be built: stay in Error.
    pub hold_error: bool,
    /// Fade in (the reopen cut a stream that goes on).
    pub fade_in: bool,
}

pub(crate) struct OpenedOutput {
    pub params: DacParams,
    pub negotiation: RatioOpen,
    pub endpoint_id: Arc<str>,
}

/// Audio thread to control thread.
pub(crate) enum RtEvent<E> {
    /// The open no longer fits: reopen for `rate` (the endpoint's) and
    /// `sink`. `error`: the device failed. `fade_in`: the stream to play
    /// was already playing (or consumed) before, so it resumes mid-way.
    NeedReopen {
        reopen: u64,
        rate: u32,
        sink: SinkChoice,
        error: Option<E>,
        fade_in: bool,
    },
    Opened {
        id: u64,
        result: Result<OpenedOutput, E>,
    },
    Closed {
        id: u64,
    },
    /// The chain the resume `id` waited for is in: ready to play.
    Resumed {
        id: u64,
    },
}

/// A linear gain ramp over the first frames after a resume, bound to the
/// resumed stream (endpoint and `seq`): another stream plays untouched.
#[derive(Default)]
struct FadeIn {
    total: usize,
    done: usize,
    stream: (usize, u64),
}

impl FadeIn {
    fn start(&mut self, frames: usize, stream: (usize, u64)) {
        self.total = frames;
        self.done = 0;
        self.stream = stream;
    }

    /// Drop the ramp unless `stream` is the one it fades in.
    fn keep_for(&mut self, stream: (usize, u64)) {
        if self.stream != stream {
            self.total = 0;
        }
    }

    fn apply(&mut self, out: &mut [i32], channels: usize) {
        if self.done >= self.total {
            return;
        }
        for frame in out.chunks_exact_mut(channels) {
            if self.done >= self.total {
                break;
            }
            let g = self.done as f64 / self.total as f64;
            for s in frame {
                *s = (f64::from(*s) * g) as i32;
            }
            self.done += 1;
        }
    }
}

/// The varispeed stage a period runs (see [`Rt::vs_handover`]).
#[derive(Clone, Copy, Debug)]
struct VsStage {
    /// Its speed now.
    speed: f64,
    /// Its largest call, nominal frames.
    max_frames: usize,
    /// Its highest speed before it settles: what bounds the period's pulls.
    peak: f64,
}

/// The end of a stream on this open: the frames still to play under a
/// fade, then silent periods while the device plays out, then a stop
/// (the stream ended) or a hand-back (a reopen).
#[derive(Clone, Copy, Debug)]
struct Drain {
    /// Output frames still to play.
    tail_left: usize,
    /// The fade covers the last `fade` of them.
    fade: usize,
    /// Silent periods still to write once they are out.
    silent_left: u32,
    /// Keep taking the outgoing stream's frames (a live reopen cuts a
    /// stream that may still run); else zeros flush the chain's tail.
    feed: bool,
    /// With `feed`: input frames still to take, the ones whose output the
    /// tail plays (the stream resumes after them, none skipped).
    feed_left: usize,
    /// Hand the device back when done instead of stopping.
    reopen: bool,
}

impl Drain {
    /// Apply the tail's end to one period: frames past the tail are
    /// zeroed, the last `fade` frames of the tail fade out.
    fn apply(&mut self, out: &mut [i32], channels: usize) {
        let frames = out.len() / channels;
        let k = frames.min(self.tail_left);
        for (i, frame) in out.chunks_exact_mut(channels).enumerate() {
            if i >= k {
                frame.fill(0);
                continue;
            }
            let rem = self.tail_left - i;
            if rem <= self.fade && self.fade > 0 {
                let g = (rem - 1) as f64 / self.fade as f64;
                for s in frame {
                    *s = (f64::from(*s) * g) as i32;
                }
            }
        }
        self.tail_left -= k;
    }
}

/// The most input frames after `pos` whose output fits in `n_out` frames.
fn frames_in_within(ratio: RateRatio, pos: u64, n_out: usize) -> usize {
    let n = ratio.frames_in_for(pos, n_out);
    if ratio.frames_out(pos, n) > n_out {
        n - 1
    } else {
        n
    }
}

/// The audio thread's state.
pub(crate) struct Rt<S: DacSystem, P: EngineAudioProcessor> {
    shared: Arc<Shared>,
    cmd_event: Arc<S::Event>,
    cmds: rtrb::Consumer<RtCmd>,
    events: rtrb::Producer<RtEvent<S::Error>>,
    ctrl_event: Arc<S::Event>,
    stash: RtEventStash<S::Error>,
    processor: P,
    eps: S::Endpoints,
    tap: Option<WireTap>,
    channels: usize,

    dac: Option<S::Dac>,
    params: Option<DacParams>,
    timer: Option<S::TimerGuard>,
    running: bool,
    /// Waiting for the control thread (an open or its negotiation).
    suspended: bool,
    /// Released (`release_device`): no device until a reopen.
    released: bool,
    /// The last failed open and what can make it work.
    aborted: Option<(u32, SinkChoice, RetryOn)>,
    reopen_requested: bool,

    graph_rate: u32,
    ratio: RateRatio,
    sink: SinkChoice,
    desired: DesiredDspConfig,
    key: Option<NegotiatedKey>,
    sessions: PlaybackSessions,
    awaiting_chain: Option<Option<u64>>,
    /// The id of the last resume ([`RtEvent::Resumed`] answers it).
    resume_id: u64,
    hold_error: bool,

    in_dsp: Vec<f32>,
    in_direct: Vec<f32>,
    /// `in_direct` holds Direct frames (zeroed before a stage reads it).
    direct_dirty: bool,
    /// Varispeed's schedule and carry.
    feed: VsFeed,
    /// When a stream through a stage began waiting for its first pull
    /// (0: not waiting).
    vs_prime_since: u64,
    stage: Vec<i32>,
    /// Output frames in `stage` beyond the last written period.
    staged: usize,
    trailing_silence: usize,
    transport_epoch: [u64; 2],
    /// Input frames processed since the last reset.
    pos: u64,
    /// Idle endpoints' share: remainder of `period * rate` over the
    /// output rate.
    idle_acc: [u64; 2],
    fade_in: FadeIn,
    pending_fade: bool,
    drain: Option<Drain>,
    /// Per endpoint, the stream (`seq`) whose frames were last consumed:
    /// a stream that had frames consumed resumes mid-way after a reopen
    /// (fade in); one that did not starts at its first frame (no fade).
    consumed_seq: [Option<u64>; 2],
    /// The stream the open plays (a live reopen's fade takes only its
    /// frames).
    play_seq: u64,
    /// The stream the last reopen request was for (endpoint, rate, `seq`):
    /// the one a refused open refuses.
    reopen_for: Option<(usize, u32, u64)>,
    /// Free-run clock: when it last consumed, and the remainder.
    free_last_ns: u64,
    free_acc: [u64; 2],
    stream_underruns: u64,
    load_ewma: f64,
    load_max: [f64; 2],
    load_window_ns: u64,
}

impl<S: DacSystem, P: EngineAudioProcessor> Rt<S, P> {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        shared: Arc<Shared>,
        cmd_event: Arc<S::Event>,
        cmds: rtrb::Consumer<RtCmd>,
        events: rtrb::Producer<RtEvent<S::Error>>,
        ctrl_event: Arc<S::Event>,
        processor: P,
        eps: S::Endpoints,
        tap: Option<WireTap>,
        channels: usize,
        desired: DesiredDspConfig,
        graph_rate: u32,
    ) -> Self {
        let event_drops = Arc::clone(&shared.event_drops);
        Self {
            shared,
            cmd_event,
            cmds,
            events,
            ctrl_event,
            stash: RtEventStash::with_counter(event_drops),
            processor,
            eps,
            tap,
            channels: channels.max(1),
            dac: None,
            params: None,
            timer: None,
            running: false,
            suspended: false,
            released: false,
            aborted: None,
            reopen_requested: false,
            graph_rate,
            ratio: RateRatio::ONE,
            sink: SinkChoice::Dsp,
            desired,
            key: None,
            sessions: PlaybackSessions::default(),
            awaiting_chain: None,
            resume_id: 0,
            hold_error: false,
            in_dsp: Vec::new(),
            in_direct: Vec::new(),
            direct_dirty: false,
            feed: VsFeed::new(channels.max(1)),
            vs_prime_since: 0,
            stage: Vec::new(),
            staged: 0,
            trailing_silence: 0,
            transport_epoch: [0; 2],
            pos: 0,
            idle_acc: [0; 2],
            fade_in: FadeIn::default(),
            pending_fade: false,
            drain: None,
            consumed_seq: [None; 2],
            play_seq: 0,
            reopen_for: None,
            free_last_ns: 0,
            free_acc: [0; 2],
            stream_underruns: 0,
            load_ewma: 0.0,
            load_max: [0.0; 2],
            load_window_ns: 0,
        }
    }

    pub(crate) fn run(mut self) {
        let _thread = S::audio_thread();
        self.processor
            .poll_updates(self.sink, self.graph_rate, self.ratio, false);
        while !self.shared.stop.load(Ordering::Acquire) {
            self.turn();
        }
        if let Some(mut dac) = self.dac.take() {
            let _ = dac.stop_reset();
        }
        self.timer = None;
    }

    /// Queue an event for the control thread and wake it. Lock-free: the
    /// ring, else the stash (in order), and an event set.
    fn send(&mut self, ev: RtEvent<S::Error>) {
        self.stash.send(ev, &mut self.events, &*self.ctrl_event);
    }

    fn drain_cmds(&mut self) {
        while let Ok(cmd) = self.cmds.pop() {
            match cmd {
                RtCmd::Desired(cfg) => {
                    if rt_takes(&self.desired, &cfg) {
                        self.desired = cfg;
                    }
                }
                RtCmd::Open { id, reopen, req } => self.open(id, reopen, &req),
                RtCmd::Resume(r) => self.resume(r),
                RtCmd::Close { id, released } => {
                    self.close_device();
                    if released {
                        self.eps.clock(None);
                    }
                    self.released = released;
                    self.suspended = false;
                    self.aborted = None;
                    self.send(RtEvent::Closed { id });
                }
                RtCmd::Aborted {
                    rate,
                    sink,
                    unplayable,
                    native_only,
                } => {
                    self.close_device();
                    self.eps.clock(None);
                    if unplayable
                        && let Some((ep, r, seq)) = self.reopen_for
                        && (ep, r) == (ep_of(sink), rate)
                    {
                        self.eps.stream_refused(ep, seq);
                    }
                    self.suspended = false;
                    let failed = if unplayable {
                        RetryOn::ConversionPolicy { native_only }
                    } else {
                        RetryOn::NewStream(self.eps.state()[ep_of(sink)].format.seq)
                    };
                    self.aborted = Some((rate, sink, failed));
                }
                RtCmd::Reopen => {
                    if self.dac.is_some() {
                        self.reopen_requested = true;
                    } else if !self.suspended {
                        let st = self.eps.state();
                        let sink = self.pick(&st).unwrap_or(self.sink);
                        let rate = st[ep_of(sink)].format.rate;
                        let fade_in = self.continues(sink, &st);
                        self.released = false;
                        self.request_reopen(rate, sink, None, fade_in);
                    }
                }
            }
        }
    }

    /// Open on this thread (nothing plays: the control thread asks only
    /// after a hand-back or a close). Allocates the period buffers.
    fn open(&mut self, id: u64, reopen: u64, req: &OpenRequest) {
        self.close_device();
        self.eps.begin_open(reopen);
        let opened = S::open(req);
        self.eps.end_open();
        match opened {
            Ok((dac, ro)) => {
                let p = dac.params();
                let ch = self.channels;
                let period = p.period_frames as usize;
                // A rational ratio completes up to ceil(up/down) - 1
                // frames beyond the period; a ratio below one needs more
                // input than output.
                let ratio = ro.ratio;
                let extra = (ratio.up as usize).div_ceil(ratio.down.max(1) as usize) + 1;
                // A varispeed block takes up to the stage's largest pull.
                let max_in = (ratio.max_frames_in_for(period) + 2).max(VS_MAX_SRC_FRAMES);
                self.in_dsp = vec![0.0; max_in * ch];
                self.in_direct = vec![0.0; max_in * ch];
                self.stage = vec![0; (period + extra) * ch];
                self.timer = S::fine_timer();
                self.eps.clock(Some(p));
                self.params = Some(p);
                let endpoint_id = Arc::clone(dac.output_route().0);
                self.dac = Some(dac);
                self.stream_underruns = 0;
                self.send(RtEvent::Opened {
                    id,
                    result: Ok(OpenedOutput {
                        params: p,
                        negotiation: ro,
                        endpoint_id,
                    }),
                });
            }
            Err(e) => {
                self.eps.clock(None);
                self.send(RtEvent::Opened { id, result: Err(e) });
            }
        }
    }

    fn close_device(&mut self) {
        self.note_underruns();
        if let Some(mut dac) = self.dac.take()
            && self.running
        {
            let _ = dac.stop_reset();
        }
        self.params = None;
        self.timer = None;
        self.running = false;
        self.drain = None;
        self.staged = 0;
        self.trailing_silence = 0;
        self.pos = 0;
        // The device's queue and the staged frames are gone: no follower
        // follows the old position (a reopen starts a new one).
        self.processor.output_gap(0);
        // The carry stays: a stream that resumes after a reopen plays it
        // first.
        self.feed.vs.stop();
        self.feed.vs.publish(&self.shared.varispeed);
        self.shared.output_rate.store(0, Ordering::Release);
        self.shared.delay_frames.store(0, Ordering::Relaxed);
        self.shared.active_sink.store(0, Ordering::Release);
        // A resume waiting for its chain was for this device: it never
        // answers (a release or a new open supersedes it).
        self.awaiting_chain = None;
    }

    fn resume(&mut self, r: Resume) {
        let Some(p) = self.params else {
            return;
        };
        if r.graph_rate != self.graph_rate {
            self.shared.rate_switches.fetch_add(1, Ordering::Relaxed);
        }
        if rt_takes(&self.desired, &r.desired) {
            self.desired = r.desired;
        }
        self.graph_rate = r.graph_rate;
        self.ratio = r.ratio;
        self.sink = r.sink;
        self.key = Some(r.key);
        self.resume_id = r.id;
        self.suspended = false;
        self.released = false;
        self.aborted = None;
        self.reopen_requested = false;
        self.staged = 0;
        self.trailing_silence = 0;
        self.pos = 0;
        self.idle_acc = [0; 2];
        self.pending_fade = r.fade_in;
        let s = &self.shared;
        s.graph_rate.store(r.graph_rate, Ordering::Release);
        s.output_rate.store(p.rate, Ordering::Release);
        s.ratio.store(r.ratio.to_bits(), Ordering::Release);
        s.quantum.store(
            r.ratio.scale_to_input(p.period_frames).max(1),
            Ordering::Release,
        );
        s.set_format(Some(p.format));
        s.resumes.fetch_add(1, Ordering::Relaxed);
        s.device_missing.store(false, Ordering::Release);
        self.processor.set_device_period(p.period_frames);
        self.processor.device_reopened();
        self.processor
            .poll_updates(self.sink, self.graph_rate, self.ratio, false);
        self.hold_error = r.hold_error;
        if r.hold_error {
            self.awaiting_chain = None;
            self.shared.set_state(EngineState::Error);
        } else {
            self.awaiting_chain = Some(r.required_seq);
            self.try_gate();
        }
    }

    /// The chain a resume waits for: once it is in, the device may play.
    fn try_gate(&mut self) {
        match resume_chain_status(&self.processor, self.sink, self.ratio, self.awaiting_chain) {
            ResumeChainStatus::NoRequest => return,
            ResumeChainStatus::Waiting => {
                self.shared.set_state(EngineState::Switching);
                return;
            }
            ResumeChainStatus::Ready => {}
        }
        self.awaiting_chain = None;
        self.shared.set_state(EngineState::Ready);
        self.send(RtEvent::Resumed { id: self.resume_id });
    }

    fn turn(&mut self) {
        self.stash.flush(&mut self.events, &*self.ctrl_event);
        self.feed
            .vs
            .sync_hold(&self.shared.varispeed_cmd, &self.shared.varispeed);
        if self.running {
            self.playing_turn();
            return;
        }
        self.drain_cmds();
        self.eps.maintain(self.heartbeat_allowed());
        let st = self.eps.state();
        let pick = self.observe(&st);
        self.poll_processor(false);
        if self.dac.is_none() || self.suspended {
            self.without_device(&st, pick);
            return;
        }
        // A reopen the control thread asked for (a config edit, or a way
        // out of a failed chain) comes before the gates below.
        if std::mem::take(&mut self.reopen_requested) {
            let sink = pick.unwrap_or(self.sink);
            self.hand_back(st[ep_of(sink)].format.rate, sink, None, &st);
            return;
        }
        let Some(sink) = pick else {
            self.cmd_event.wait(IDLE_WAIT_MS);
            return;
        };
        if self.hold_error || self.awaiting_chain.is_some() {
            self.cmd_event.wait(2);
            return;
        }
        if self.needs_reopen(sink, &st) {
            let rate = st[ep_of(sink)].format.rate;
            self.hand_back(rate, sink, None, &st);
            return;
        }
        if self.eps.reopen_slot_pending()
            || (st[ep_of(sink)].active() && !self.eps.ready(ep_of(sink)))
            || self.vs_priming(sink, &st)
        {
            self.cmd_event.wait(2);
            return;
        }
        self.start_stream(sink, &st);
    }

    /// A stream that a varispeed stage will play waits (at most
    /// [`VS_PRIME_MAX_NS`]) until its endpoint holds the first period's
    /// largest pull, so the stage does not start on an underfeed (the
    /// client has just started writing).
    fn vs_priming(&mut self, sink: SinkChoice, st: &[EpState; 2]) -> bool {
        let ep = ep_of(sink);
        let stage = self
            .processor
            .varispeed(sink, self.ratio, self.graph_rate, self.channels)
            .is_some();
        let carried = if self.feed.seq() == Some(st[ep].format.seq) {
            self.feed.fill()
        } else {
            0
        };
        let need = pull_bound(MAX_SPEED, self.vs_period()).saturating_sub(carried);
        if !stage || !st[ep].running || st[ep].readable >= need {
            self.vs_prime_since = 0;
            return false;
        }
        let now = S::now_ns();
        if self.vs_prime_since == 0 {
            self.vs_prime_since = now;
        }
        if now.saturating_sub(self.vs_prime_since) >= VS_PRIME_MAX_NS {
            self.vs_prime_since = 0;
            return false;
        }
        true
    }

    /// The largest nominal period, graph frames (the varispeed
    /// scheduler's `P`).
    fn vs_period(&self) -> u32 {
        self.params.map_or(1, |p| {
            u32::try_from(self.ratio.max_frames_in_for(p.period_frames as usize))
                .unwrap_or(u32::MAX)
                .max(1)
        })
    }

    /// Drop the carry (DSP endpoint frames no stream will play), counted
    /// as unused.
    fn drop_carry(&mut self) {
        let n = self.feed.clear();
        if n > 0 {
            self.shared
                .dsp_drained_unused
                .fetch_add(n as u64, Ordering::Relaxed);
        }
    }

    /// Varispeed at the start of a period: take the schedule over when a
    /// stage runs for the sink (re-priming the stage at a stream's first
    /// period: it starts at the target, no ramp), restart it for another
    /// period, hand back when none runs. Returns the stage when one runs.
    fn vs_handover(&mut self, first: bool) -> Option<VsStage> {
        let t = vs::timing(self.graph_rate, self.vs_period());
        let feed = &mut self.feed;
        let Some(port) =
            self.processor
                .varispeed(self.sink, self.ratio, self.graph_rate, self.channels)
        else {
            if feed.vs.is_active() {
                feed.vs.stop();
                feed.vs.publish(&self.shared.varispeed);
            }
            return None;
        };
        if first {
            feed.vs.start_priming(t, port, &self.shared.varispeed_cmd);
            feed.vs.publish(&self.shared.varispeed);
        } else if !feed.vs.is_active() || !feed.vs.runs(t.graph_rate, t.period, t.quantum) {
            feed.vs.start(t, false, port);
            feed.vs.publish(&self.shared.varispeed);
        }
        let mut peak = port.peak_until_settled().max(port.speed());
        if port.raw_next() {
            // As `after_pull` bounds it: the pull after a stop is raw.
            peak = peak.max(1.0);
        }
        let speed = port.speed();
        Some(VsStage {
            speed: if speed.is_finite() { speed } else { 1.0 },
            max_frames: port.max_frames(),
            peak,
        })
    }

    /// Who drives the DAC: Direct while its endpoint is active, else DSP
    /// (active, its frames still in the carry, or held for a measurement).
    /// Publishes the playback session.
    fn observe(&mut self, st: &[EpState; 2]) -> Option<SinkChoice> {
        let dsp = self.dsp_active(st) || dsp_held();
        let direct = st[EP_DIRECT].active();
        self.shared
            .direct_pcm32
            .store(direct && self.eps.direct_pcm32(), Ordering::Relaxed);
        // Whose Direct plays decides whether it may convert (a player's
        // Direct plays native rates only).
        self.shared
            .direct_native_only
            .store(self.eps.direct_native_only(), Ordering::Release);
        let session = self.sessions.observe(dsp, direct);
        self.shared
            .playback_session
            .store(session, Ordering::Release);
        let pick = self.pick(st);
        self.shared
            .dsp_wanted
            .store(pick == Some(SinkChoice::Dsp), Ordering::Relaxed);
        pick
    }

    fn pick(&self, st: &[EpState; 2]) -> Option<SinkChoice> {
        if st[EP_DIRECT].active() {
            Some(SinkChoice::Direct)
        } else if self.dsp_active(st) || dsp_held() {
            Some(SinkChoice::Dsp)
        } else {
            None
        }
    }

    /// The DSP stream still has frames to play: in its endpoint, or in the
    /// carry (a reopen may cut a stream after its writer stopped; the
    /// carry then plays on the new device).
    fn dsp_active(&self, st: &[EpState; 2]) -> bool {
        st[EP_DSP].active() || self.feed.seq() == Some(st[EP_DSP].format.seq)
    }

    fn poll_processor(&mut self, streaming: bool) {
        self.processor
            .poll_updates(self.sink, self.graph_rate, self.ratio, streaming);
        if self.awaiting_chain.is_some() {
            self.try_gate();
        }
        let s = &self.shared;
        s.latency_out.store(
            self.processor.latency_out_frames(self.sink) as u64,
            Ordering::Relaxed,
        );
        s.align_out.store(
            self.processor.align_out_frames(self.sink) as u64,
            Ordering::Relaxed,
        );
        s.conv_graph.store(
            self.processor.conv_latency_frames(self.sink) as u64,
            Ordering::Relaxed,
        );
    }

    /// Whether playing `sink` needs another open: its endpoint's rate, the
    /// desired config (`decide_rt_reopen`), a sink without its chain, or a
    /// reopen the control thread asked for.
    fn needs_reopen(&mut self, sink: SinkChoice, st: &[EpState; 2]) -> bool {
        if std::mem::take(&mut self.reopen_requested) {
            return true;
        }
        let cur_rate = st[ep_of(sink)].format.rate;
        let live_key = self.key.map(|k| k.in_session(self.sessions.current()));
        // The endpoints' Direct plays only native rates: it never takes
        // over a converting DAC stream (the control thread opens it so).
        let mut desired = self.desired;
        if sink == SinkChoice::Direct && self.shared.direct_native_only.load(Ordering::Acquire) {
            desired.bypass = BypassLeg::OFF;
        }
        decide_rt_reopen(
            desired,
            live_key,
            self.sink,
            sink,
            self.graph_rate,
            cur_rate,
            self.ratio,
        )
        .is_some()
            || (sink != self.sink && !self.processor.has_chain_for(sink, self.ratio))
    }

    /// Whether `sink`'s stream already had frames consumed (it resumes
    /// mid-way after a reopen).
    fn continues(&self, sink: SinkChoice, st: &[EpState; 2]) -> bool {
        let ep = ep_of(sink);
        self.consumed_seq[ep] == Some(st[ep].format.seq)
    }

    /// Stop and close the device, and ask the control thread for a reopen
    /// at `rate` for `sink`.
    fn hand_back(
        &mut self,
        rate: u32,
        sink: SinkChoice,
        error: Option<S::Error>,
        st: &[EpState; 2],
    ) {
        let fade_in = self.continues(sink, st);
        self.request_reopen(rate, sink, error, fade_in);
    }

    fn request_reopen(
        &mut self,
        rate: u32,
        sink: SinkChoice,
        error: Option<S::Error>,
        fade_in: bool,
    ) {
        let reopen = self.shared.reopens.fetch_add(1, Ordering::Relaxed) + 1;
        let ep = ep_of(sink);
        let format = self.eps.state()[ep].format;
        self.reopen_for = (format.rate == rate).then_some((ep, rate, format.seq));
        if self.dac.is_some() {
            if error.is_none() {
                self.eps.prepare_reopen(reopen, &self.shared.reopen_inhibit);
            }
            self.close_device();
        }
        self.suspended = true;
        self.aborted = None;
        self.awaiting_chain = None;
        self.shared.set_state(EngineState::Switching);
        self.send(RtEvent::NeedReopen {
            reopen,
            rate,
            sink,
            error,
            fade_in,
        });
    }

    /// No device (or waiting for the control thread): consume the active
    /// endpoints on the own clock, retry a failed open on a change.
    fn without_device(&mut self, st: &[EpState; 2], pick: Option<SinkChoice>) {
        if !self.suspended
            && !self.released
            && let Some((rate, sink, failed)) = self.aborted
        {
            let want = pick.unwrap_or(sink);
            let cur = st[ep_of(want)].format.rate;
            // Windows Direct can convert a rate that player Direct had to refuse.
            let fresh = pick.is_some()
                && match failed {
                    RetryOn::NewStream(seq) => st[ep_of(want)].format.seq != seq,
                    RetryOn::ConversionPolicy { native_only } => {
                        want == SinkChoice::Direct && self.eps.direct_native_only() != native_only
                    }
                };
            if want != sink || cur != rate || fresh {
                let fade_in = self.continues(want, st);
                self.request_reopen(cur, want, None, fade_in);
            }
        }
        // While an open or its negotiation runs, the clients wait (the
        // driver's watchdog frees them if the owner stalls); otherwise they run
        // at the nominal rate into nothing.
        if !self.suspended {
            self.free_run(st);
        } else {
            self.free_last_ns = 0;
        }
        self.cmd_event.wait(IDLE_WAIT_MS);
    }

    fn heartbeat_allowed(&self) -> bool {
        self.shared.reopen_inhibit.load(Ordering::Acquire) == 0
    }

    fn exchange(&mut self, x: &Exchange) -> [usize; 2] {
        if x.want == [0, 0] && !self.heartbeat_allowed() {
            return [0, 0];
        }
        self.eps.exchange(x)
    }

    fn free_run(&mut self, st: &[EpState; 2]) {
        let now = S::now_ns();
        if self.free_last_ns == 0 {
            self.free_last_ns = now;
            return;
        }
        let dt = now.saturating_sub(self.free_last_ns).min(1_000_000_000);
        self.free_last_ns = now;
        let mut x = Exchange::default();
        for i in 0..2 {
            if !st[i].active() {
                self.free_acc[i] = 0;
                continue;
            }
            let total = self.free_acc[i] + dt * u64::from(st[i].format.rate);
            x.want[i] = (total / 1_000_000_000) as usize;
            self.free_acc[i] = total % 1_000_000_000;
            x.seq[i] = st[i].format.seq;
        }
        if x.want == [0, 0] {
            return;
        }
        let got = self.exchange(&x);
        self.note_consumed(&x, got);
        // The stream moved on without the carry.
        let carried = self.feed.clear();
        self.shared
            .dsp_drained_idle
            .fetch_add((got[EP_DSP] + carried) as u64, Ordering::Relaxed);
        self.shared
            .direct_drained_idle
            .fetch_add(got[EP_DIRECT] as u64, Ordering::Relaxed);
    }

    fn start_stream(&mut self, sink: SinkChoice, st: &[EpState; 2]) {
        // The carry plays first only for the DSP stream it came from (one
        // a reopen cut).
        if ep_of(sink) != EP_DSP || self.feed.seq() != Some(st[EP_DSP].format.seq) {
            self.drop_carry();
        }
        self.sink = sink;
        self.staged = 0;
        self.trailing_silence = 0;
        self.pos = 0;
        self.drain = None;
        self.idle_acc = [0; 2];
        self.processor.stream_prepared();
        self.processor
            .poll_updates(self.sink, self.graph_rate, self.ratio, true);
        self.shared.note_stream_start(sink);
        self.play_seq = st[ep_of(sink)].format.seq;
        let p = self.params.expect("open device has params");
        // A reopen that cut this same stream fades it back in; a stream
        // that starts here plays from its first frame untouched.
        let fade = if std::mem::take(&mut self.pending_fade) && self.continues(sink, st) {
            self.shared.fade_ins.fetch_add(1, Ordering::Relaxed);
            (p.rate * FADE_MS / 1000) as usize
        } else {
            0
        };
        self.fade_in.start(fade, (ep_of(sink), self.play_seq));
        // The first period goes in before Start.
        if let Err(e) = self.period(st, 0, true, None) {
            self.fail(e);
            return;
        }
        let Some(dac) = self.dac.as_mut() else {
            return;
        };
        if let Err(e) = dac.start() {
            self.fail(e);
            return;
        }
        self.eps.stream_started(ep_of(sink), self.play_seq);
        self.running = true;
        self.shared
            .active_sink
            .store(sink_to_u8(Some(sink)), Ordering::Release);
        self.shared.set_state(EngineState::Playing);
    }

    /// A device call failed: hand the device back (the control thread
    /// reopens it, or waits for it when it is gone).
    fn fail(&mut self, e: S::Error) {
        if e.is_lost() {
            self.eps.clock(None);
            self.eps.dac_lost();
            self.drop_carry();
        }
        let st = self.eps.state();
        let sink = self.pick(&st).unwrap_or(self.sink);
        let rate = st[ep_of(sink)].format.rate;
        self.hand_back(rate, sink, Some(e), &st);
    }

    /// Whether this period takes the active stream's frames.
    fn feeding(&self) -> bool {
        self.drain.is_none_or(|d| d.feed)
    }

    fn playing_turn(&mut self) {
        let Some(p) = self.params else {
            self.running = false;
            return;
        };
        let steady = self.dac.as_ref().is_some_and(Dac::steady);
        let period_ms = (u64::from(p.period_frames) * 1000 / u64::from(p.rate.max(1))) as u32;
        let timeout = if steady {
            2 * period_ms + 2
        } else {
            STARTUP_WAIT_MS
        };
        let Some(dac) = self.dac.as_mut() else {
            self.running = false;
            return;
        };
        let wake = match dac.wait(&self.cmd_event, timeout) {
            Ok(w) => w,
            Err(e) => {
                self.fail(e);
                return;
            }
        };
        let t0 = S::now_ns();
        let period_ns = u64::from(p.period_frames) * 1_000_000_000 / u64::from(p.rate.max(1));
        let io_deadline = std::time::Instant::now()
            + std::time::Duration::from_nanos((period_ns / 4).min(2_000_000));
        self.drain_cmds();
        if !self.running {
            // A command closed the device.
            return;
        }
        match wake {
            Wake::Buffer => {}
            Wake::Command => {
                // A requested reopen is taken at the next period, under a
                // fade.
                self.poll_processor(self.feeding());
                return;
            }
            Wake::Timeout => {
                if steady {
                    self.shared.missed_events.fetch_add(1, Ordering::Relaxed);
                }
                return;
            }
        }
        let reading = match self.dac.as_mut().map(Dac::reading) {
            Some(Ok(r)) => r,
            Some(Err(e)) => {
                self.fail(e);
                return;
            }
            None => return,
        };
        if reading.clock_gap {
            self.processor.output_gap(0);
        }
        // The processor counts rendered frames, including those still in
        // `stage`. Keep the raw delay for transport, which adds them itself.
        // Followers sync to the fitted time; measurements keep the raw one.
        self.processor.dac_read_fitted(
            reading.delay_frames + self.staged as i64,
            reading.qpc_ns,
            reading.sync_qpc_ns,
        );
        self.shared
            .delay_frames
            .store(reading.delay_frames, Ordering::Relaxed);

        self.eps.refresh_state();
        self.reset_transport(ep_of(self.sink));
        let st = self.eps.state();
        let pick = self.observe(&st);
        self.poll_processor(self.feeding());
        // A reopen under way plays out first; nothing changes it.
        if !self.drain.is_some_and(|d| d.reopen) {
            let reopen = match pick {
                Some(sink) => self.needs_reopen(sink, &st),
                None => std::mem::take(&mut self.reopen_requested),
            };
            if reopen {
                self.begin_reopen(p);
            } else if let Some(sink) = pick {
                let resumed = self.drain.take().is_some();
                if resumed || sink != self.sink {
                    // A stream came back during the flush, or the other
                    // sink took over: play on.
                    self.sink = sink;
                    self.shared.note_stream_start(sink);
                    self.shared
                        .active_sink
                        .store(sink_to_u8(Some(sink)), Ordering::Release);
                }
            } else if self.drain.is_none() {
                self.start_drain(p);
            }
        }

        if let Some(d) = self.drain
            && d.tail_left == 0
            && d.silent_left == 0
        {
            if d.reopen {
                let sink = pick.unwrap_or(self.sink);
                self.hand_back(st[ep_of(sink)].format.rate, sink, None, &st);
            } else {
                self.stop_stream();
            }
            return;
        }
        let result = if self.drain.is_some_and(|d| d.tail_left == 0) {
            self.silent_period(&st, reading.qpc_ns, io_deadline)
        } else {
            self.period(&st, reading.qpc_ns, false, Some(io_deadline))
        };
        if let Err(e) = result {
            self.fail(e);
            return;
        }
        // The DAC plays the stream: a same-rate stream that took over
        // without a reopen is acknowledged here (a fresh start right after
        // `dac.start()`).
        if self.feeding() {
            self.eps.stream_started(ep_of(self.sink), self.play_seq);
        }
        self.account(p, t0);
    }

    /// Silent periods that let the device play out what it holds.
    fn play_out_periods(&self, p: DacParams) -> u32 {
        let lead = self
            .dac
            .as_ref()
            .map_or(0, |d| d.steady_lead().max(0) as u64);
        let period = u64::from(p.period_frames.max(1));
        let lead = if lead > 0 { lead } else { 2 * period };
        (lead.div_ceil(period) + 1) as u32
    }

    /// The endpoint went quiet: flush the chain's tail, then stop. With a
    /// stage, the carry plays first (at the stage's slowest speed until it
    /// settles), then the stage's own tail, then the chain's (Linux's
    /// `VsDrain`).
    fn start_drain(&mut self, p: DacParams) {
        let stage = if self.feed.vs.is_active() {
            self.processor
                .varispeed(self.sink, self.ratio, self.graph_rate, self.channels)
                .map(|port| (port.tail_frames(), port.drain_speed()))
        } else {
            None
        };
        let (stage_tail, speed) = stage.unwrap_or((0, 1.0));
        let s = if speed.is_finite() {
            speed.max(0.5)
        } else {
            1.0
        };
        let per_speed = |n: usize| (n as f64 / s).ceil() as usize;
        let tail_in = self.processor.chain_tail_frames(self.sink)
            + per_speed(self.processor.alignment_max_frames(self.sink))
            + per_speed(self.feed.fill())
            + stage_tail;
        let tail_out = self.ratio.max_frames_out(tail_in);
        self.drain = Some(Drain {
            tail_left: tail_out,
            fade: tail_out.min((p.rate * TAIL_CUT_MS / 1000) as usize),
            silent_left: self.play_out_periods(p),
            feed: false,
            feed_left: 0,
            reopen: false,
        });
        self.shared.idle_stops.fetch_add(1, Ordering::Relaxed);
        self.shared.active_sink.store(0, Ordering::Release);
    }

    /// The open no longer fits while it plays: fade the outgoing stream
    /// out (its own frames, or the tail a flush already plays), let the
    /// device play out, then hand it back. Other streams wait meanwhile:
    /// none of their frames are dropped, so a new one starts at its first.
    ///
    /// The fade plays exactly the input it takes: what the stage and the
    /// chain already hold, then the input whose output fits the fade. The
    /// rest of the last period is silence, and the stream resumes at the
    /// first frame not taken.
    fn begin_reopen(&mut self, p: DacParams) {
        if let Some(d) = self.drain.as_mut() {
            d.reopen = true;
            d.feed = false;
            return;
        }
        let fade = (p.rate * FADE_MS / 1000) as usize;
        let held = self.staged + self.processor.latency_out_frames(self.sink);
        let feed_left = frames_in_within(self.ratio, self.pos, fade.saturating_sub(held));
        let tail = held + self.ratio.frames_out(self.pos, feed_left);
        self.drain = Some(Drain {
            tail_left: tail,
            fade: tail,
            silent_left: self.play_out_periods(p),
            feed: true,
            feed_left,
            reopen: true,
        });
    }

    /// The stream ended and played out: stop the device (it stays open).
    fn stop_stream(&mut self) {
        self.note_underruns();
        if let Some(dac) = self.dac.as_mut() {
            let _ = dac.stop_reset();
        }
        // A reset stream counts from zero again.
        self.stream_underruns = 0;
        self.running = false;
        self.drain = None;
        self.staged = 0;
        self.trailing_silence = 0;
        self.pos = 0;
        self.drop_carry();
        self.feed.vs.stop();
        self.feed.vs.publish(&self.shared.varispeed);
        self.processor.reset_dsp_state();
        self.shared.delay_frames.store(0, Ordering::Relaxed);
        self.shared
            .dsp_load
            .store(0f64.to_bits(), Ordering::Relaxed);
        self.shared.active_sink.store(0, Ordering::Release);
        if self.shared.state() == EngineState::Playing {
            self.shared.set_state(EngineState::Ready);
        }
    }

    /// Count the stream's new underruns into the driver's totals. Returns
    /// how many are new.
    fn note_underruns(&mut self) -> u64 {
        let Some(n) = self.dac.as_ref().map(Dac::underruns) else {
            return 0;
        };
        let new = n.saturating_sub(self.stream_underruns);
        self.stream_underruns = n;
        if new > 0 {
            self.shared.xrun_events.fetch_add(new, Ordering::Relaxed);
        }
        self.shared.xruns.store(n, Ordering::Relaxed);
        new
    }

    /// The idle endpoint's share of one DAC period at its own rate.
    fn idle_share(&mut self, ep: usize, st: &EpState, p: &DacParams) -> usize {
        if !st.active() {
            self.idle_acc[ep] = 0;
            return 0;
        }
        let total = self.idle_acc[ep] + u64::from(p.period_frames) * u64::from(st.format.rate);
        let out = u64::from(p.rate.max(1));
        self.idle_acc[ep] = total % out;
        (total / out) as usize
    }

    fn reset_transport(&mut self, ep: usize) -> bool {
        let epoch = self.eps.transport_epoch(ep);
        if epoch == self.transport_epoch[ep] {
            return false;
        }
        self.transport_epoch[ep] = epoch;
        let endpoint = self.eps.state()[ep];
        let interrupted = self.running && self.consumed_seq[ep] == Some(self.play_seq);
        if !interrupted && self.measurement_only(ep, &endpoint) {
            return false;
        }
        self.drop_carry();
        self.feed.vs.stop();
        self.feed.vs.publish(&self.shared.varispeed);
        self.processor.reset_dsp_state();
        self.staged = 0;
        self.pos = 0;
        self.vs_prime_since = 0;
        self.trailing_silence = 0;
        self.drain = None;
        self.consumed_seq[ep] = None;
        if let Some(p) = self.params {
            let fade = if interrupted && endpoint.active() {
                (p.rate * FADE_MS / 1000) as usize
            } else {
                0
            };
            self.fade_in.start(fade, (ep, endpoint.format.seq));
        }
        true
    }

    fn measurement_only(&self, ep: usize, endpoint: &EpState) -> bool {
        ep == EP_DSP && !endpoint.active() && self.feed.fill() == 0 && dsp_held()
    }

    /// Remember whose frames an exchange consumed.
    fn note_consumed(&mut self, x: &Exchange, got: [usize; 2]) {
        for (ep, &n) in got.iter().enumerate() {
            if n > 0 {
                self.consumed_seq[ep] = Some(x.seq[ep]);
            }
        }
    }

    /// Load and counters after a written period.
    fn account(&mut self, p: DacParams, t0: u64) {
        let now = S::now_ns();
        let cycle = now.saturating_sub(t0);
        let period_ns = u64::from(p.period_frames) * 1_000_000_000 / u64::from(p.rate.max(1));
        let load = cycle as f64 / period_ns.max(1) as f64;
        self.processor.note_processing_load(load);
        // The processing budget varispeed's cap is derated for (the slot
        // rule does not bind here, so it moves nothing but the status).
        if self.feed.vs.is_active() {
            let port =
                self.processor
                    .varispeed(self.sink, self.ratio, self.graph_rate, self.channels);
            self.feed.vs.note_load(now, load, port);
            self.feed.vs.publish(&self.shared.varispeed);
        }
        self.load_ewma += 0.05 * (load - self.load_ewma);
        let s = &self.shared;
        s.dsp_load
            .store(self.load_ewma.to_bits(), Ordering::Relaxed);
        s.max_cycle_ns.fetch_max(cycle, Ordering::Relaxed);
        if now.saturating_sub(self.load_window_ns) >= 1_000_000_000 {
            self.load_window_ns = now;
            self.load_max = [self.load_max[1], 0.0];
        }
        self.load_max[1] = self.load_max[1].max(load);
        s.rt_load_max.store(
            self.load_max[0].max(self.load_max[1]).to_bits(),
            Ordering::Relaxed,
        );
        s.periods.fetch_add(1, Ordering::Relaxed);
        if self.note_underruns() > 0 {
            // Invalidate now, before the first post-underrun reading.
            self.processor.output_gap(0);
        }
    }
}

#[cfg(test)]
#[path = "rt_vs_tests.rs"]
mod vs_tests;
