//! Varispeed on the audio thread, driven period by period (no threads, no
//! clock): the real [`Rt`] on the fake system, the software endpoints and
//! a stand-in stage that checks every source frame it is given arrives
//! once and in order, and can play a real signal through a source fade
//! like the daemon's stage.

use super::*;
use crate::endpoint::EP_DSP;
use crate::soft::{SoftCore, SoftWriter};
use crate::system::DacSystem;
use crate::tests::{FakeError, FakeSystem, reset_world, serial, world};
use audivane_io_core::lifecycle::Rungs;
use audivane_io_core::varispeed::rt::{VarispeedHold, VarispeedPort};
use audivane_protocol::SampleFormat;
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::time::Duration;

const RATE: u32 = 48_000;
/// The fake DAC's period at 48 kHz (10 ms).
const PERIOD: usize = 480;
const CH: usize = 2;
/// The DAC delay the tests report, output frames.
const DAC_DELAY: i64 = 960;

// ------------------------------------------------- allocation counting

struct Counting;

thread_local! {
    static ARMED: Cell<bool> = const { Cell::new(false) };
    static ALLOCS: Cell<usize> = const { Cell::new(0) };
}

fn note_alloc() {
    let _ = ARMED.try_with(|armed| {
        if armed.get() {
            ALLOCS.with(|c| c.set(c.get() + 1));
        }
    });
}

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        note_alloc();
        unsafe { System.alloc(layout) }
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        note_alloc();
        unsafe { System.alloc_zeroed(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        note_alloc();
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        note_alloc();
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// Allocations on this thread while `f` runs.
pub(super) fn allocations(f: impl FnOnce()) -> usize {
    ALLOCS.with(|c| c.set(0));
    ARMED.with(|a| a.set(true));
    f();
    ARMED.with(|a| a.set(false));
    ALLOCS.with(Cell::get)
}

// ------------------------------------------------------ the stand-ins

/// Source frame `i` (from 1): channel 0 holds `i / 2^24`, exact in `f32`.
fn src_value(i: usize) -> f32 {
    i as f32 / 16_777_216.0
}

fn src_index(v: f32) -> usize {
    (f64::from(v) * 16_777_216.0).round() as usize
}

/// A stage stand-in: plans `floor` of the accumulated `n · s` (at most
/// `ceil(n · s)`), ramps linearly to its target over the commanded time,
/// starting from its next plan.
struct Stage {
    speed: f64,
    target: f64,
    limit: f64,
    step: f64,
    frac: f64,
    max: usize,
    planned: Option<(usize, usize)>,
    valid: usize,
    /// The last call's padding is a gap (its source fades out before it).
    gap: bool,
    /// Calls that faded real frames out (an underfeed or a stream end;
    /// padding after a fade, still reported as a gap, fades nothing).
    fades: u64,
    /// No real frame since the last fade.
    silent: bool,
    /// Source frames held back from the output (the signal mode's fade
    /// span): its tail.
    hold: usize,
}

impl Stage {
    fn new(max: usize) -> Self {
        Self {
            speed: 1.0,
            target: 1.0,
            limit: 2.0,
            step: 0.0,
            frac: 0.0,
            max,
            planned: None,
            valid: 0,
            gap: false,
            fades: 0,
            silent: false,
            hold: 0,
        }
    }
}

impl VarispeedPort for Stage {
    fn plan(&mut self, n: usize) -> usize {
        assert!(n <= self.max, "a call of {n} frames");
        let x = self.frac + n as f64 * self.speed;
        let n_src = x.floor() as usize;
        self.frac = x - n_src as f64;
        let goal = self.target.min(self.limit);
        let d = goal - self.speed;
        let m = self.step * n as f64;
        self.speed = if d.abs() <= m {
            goal
        } else {
            self.speed + m * d.signum()
        };
        self.planned = Some((n, n_src));
        self.valid = n_src;
        self.gap = false;
        n_src
    }
    fn set_fill(&mut self, valid: usize, underfeed: bool) {
        self.valid = valid;
        self.gap = underfeed;
    }
    fn set_speed_limit(&mut self, max: f64) {
        self.limit = max;
    }
    fn set_speed(&mut self, speed: f64, ramp_ms: f64) {
        if speed == self.target {
            return;
        }
        self.target = speed;
        let goal = speed.min(self.limit);
        if ramp_ms <= 0.0 {
            self.speed = goal;
            self.step = 0.0;
        } else {
            self.step = (goal - self.speed).abs() / (ramp_ms * f64::from(RATE) / 1000.0);
        }
    }
    fn peak_until_settled(&self) -> f64 {
        self.speed.max(self.target.min(self.limit))
    }
    fn speed(&self) -> f64 {
        self.speed
    }
    fn latency_frames(&self) -> f64 {
        0.0
    }
    fn reset(&mut self) {
        self.speed = self.target.min(self.limit);
        self.frac = 0.0;
    }
    fn max_frames(&self) -> usize {
        self.max
    }
    fn tail_frames(&self) -> usize {
        self.hold
    }
}

/// The signal mode's tone: 1 kHz at -20 dBFS peak, by source frame.
fn tone(i: usize) -> f64 {
    0.1 * (2.0 * std::f64::consts::PI * (i % 48) as f64 / 48.0).sin()
}

/// The signal mode: the stand-in plays [`tone`] of each source frame's
/// index, holding `hold` source frames back, through the daemon stage's
/// source fade (`SourceFade::apply`, its fade length `hold`: a gap fades
/// the frames before it out, then a fade-in runs over the next new
/// frames, real or padding not reported as a gap), and maps each call's
/// released source frames onto its output frames (nearest frame).
struct Signal {
    pending: Vec<f64>,
    /// The fade-in's start gain and frames into it (`hold`: open).
    from: f64,
    pos: usize,
}

impl Signal {
    fn new() -> Self {
        Self {
            pending: Vec::with_capacity(4 * PERIOD),
            from: 1.0,
            pos: usize::MAX,
        }
    }
}

/// A processor that runs the stand-in stage on the DSP sink while
/// `enabled`, and checks the source frames that reach it.
struct VsProc {
    stage: Stage,
    enabled: bool,
    /// The next source frame expected.
    next: usize,
    /// Frames out of order (a skip or a repeat), or non-zero padding.
    errors: u64,
    /// Source frames through the stage and through raw blocks.
    via_stage: u64,
    via_raw: u64,
    /// Nominal frames the stage played.
    nominal: u64,
    /// Where a second stream's indices start: its first frame may follow
    /// any frame of the first.
    b_start: usize,
    /// Stage calls given frames of both streams.
    mixed: u64,
    signal: Option<Signal>,
}

impl VsProc {
    fn new(stage: Stage) -> Self {
        Self {
            stage,
            enabled: true,
            next: 1,
            errors: 0,
            via_stage: 0,
            via_raw: 0,
            nominal: 0,
            b_start: usize::MAX,
            mixed: 0,
            signal: None,
        }
    }

    fn check(&mut self, v: f32) {
        let i = src_index(v);
        if i != self.next && i != self.b_start {
            self.errors += 1;
        }
        self.next = i + 1;
    }

    /// Play `valid` of the call's `n_src` source frames (the rest padding)
    /// as the tone into `n` output frames.
    fn play(&mut self, dsp_in: &[f32], channels: usize, n: usize, out: &mut [i32]) {
        let st = &self.stage;
        let Some(sig) = self.signal.as_mut() else {
            out.fill(0);
            return;
        };
        let (n_src, valid) = (dsp_in.len() / channels, st.valid);
        let len = st.hold;
        let p = &mut sig.pending;
        let base = p.len();
        p.extend((0..n_src).map(|f| {
            if f < valid {
                tone(src_index(dsp_in[f * channels]))
            } else {
                0.0
            }
        }));
        // The fade-in, over the new frames.
        if sig.pos < len || sig.from != 1.0 {
            let real = if st.gap { valid } else { n_src };
            for i in 0..real {
                let k = sig.pos + i;
                if k < len {
                    let t = (k + 1) as f64 / len as f64;
                    let g = sig.from
                        + (1.0 - sig.from) * (0.5 - 0.5 * (std::f64::consts::PI * t).cos());
                    p[base + i] *= g;
                }
            }
            sig.pos = (sig.pos + real).min(len);
            if sig.pos >= len {
                sig.from = 1.0;
            }
        }
        // A gap: the frames before it fade out, then silence, and a
        // fade-in from silence next.
        if st.gap {
            let gap = base + valid;
            let start = gap.saturating_sub(len);
            let span = (gap - start) as f64;
            for (j, x) in p[start..gap].iter_mut().enumerate() {
                *x *= 0.5 + 0.5 * (std::f64::consts::PI * (j + 1) as f64 / span).cos();
            }
            p[gap..].fill(0.0);
            sig.from = 0.0;
            sig.pos = 0;
        }
        let r = p.len().saturating_sub(st.hold);
        for (k, frame) in out.chunks_exact_mut(channels).enumerate() {
            let v = if r == 0 {
                0.0
            } else {
                p[(k * r / n).min(r - 1)]
            };
            frame.fill((v * f64::from(i32::MAX)) as i32);
        }
        p.drain(..r);
    }
}

impl EngineAudioProcessor for VsProc {
    fn process_block(
        &mut self,
        _sink: SinkChoice,
        dsp_in: &[f32],
        _direct_in: &[f32],
        out: &mut [i32],
        channels: usize,
        _ratio: RateRatio,
        _graph_rate: u32,
        _in_pos: u64,
    ) {
        match self.stage.planned.take() {
            Some((n, n_src)) => {
                if dsp_in.len() != n_src * channels || out.len() != n * channels {
                    self.errors += 1;
                }
                let valid = self.stage.valid;
                let mut streams = (false, false);
                for f in 0..n_src {
                    let v = dsp_in[f * channels];
                    if f < valid {
                        self.check(v);
                        if src_index(v) < self.b_start {
                            streams.0 = true;
                        } else {
                            streams.1 = true;
                        }
                    } else if v != 0.0 {
                        self.errors += 1;
                    }
                }
                if streams == (true, true) {
                    self.mixed += 1;
                }
                let st = &mut self.stage;
                if st.gap {
                    if valid > 0 || !st.silent {
                        st.fades += 1;
                    }
                    st.silent = true;
                } else if valid > 0 {
                    st.silent = false;
                }
                self.via_stage += valid as u64;
                self.nominal += n as u64;
                self.play(&dsp_in[..n_src * channels], channels, n, out);
                return;
            }
            None => {
                for f in 0..dsp_in.len() / channels {
                    let v = dsp_in[f * channels];
                    if v != 0.0 {
                        self.check(v);
                        self.via_raw += 1;
                    }
                }
            }
        }
        out.fill(0);
    }

    fn run_selftest_direct(&mut self, _: &[f32], _: &mut [i32]) {}

    fn poll_updates(&mut self, _: SinkChoice, _: u32, _: RateRatio, _: bool) {}

    fn latency_out_frames(&self, _: SinkChoice) -> usize {
        0
    }

    fn reset_dsp_state(&mut self) {}

    fn varispeed(
        &mut self,
        sink: SinkChoice,
        _ratio: RateRatio,
        _graph_rate: u32,
        _channels: usize,
    ) -> Option<&mut dyn VarispeedPort> {
        (self.enabled && sink == SinkChoice::Dsp)
            .then_some(&mut self.stage as &mut dyn VarispeedPort)
    }
}

// ----------------------------------------------------------- harness

struct H {
    rt: Rt<FakeSystem, VsProc>,
    core: Arc<SoftCore>,
    w: SoftWriter,
    src: Vec<f32>,
    /// Source frames written to the endpoint.
    written: usize,
    /// What the client keeps queued.
    target: usize,
    _cmds: rtrb::Producer<RtCmd>,
    _events: rtrb::Consumer<RtEvent<FakeError>>,
}

fn open_request() -> OpenRequest {
    OpenRequest {
        device: "fake".into(),
        graph_rate: RATE,
        ladder: vec![RateRatio::ONE],
        quantum: PERIOD as u32,
        formats: vec![SampleFormat::S32],
        caps: None,
        channels: CH as u32,
        channel_map: Vec::new(),
    }
}

fn resume(fade_in: bool) -> Resume {
    Resume {
        graph_rate: RATE,
        ratio: RateRatio::ONE,
        sink: SinkChoice::Dsp,
        desired: DesiredDspConfig::default(),
        key: NegotiatedKey {
            graph_rate: RATE,
            period_out: Some(PERIOD as u32),
            rates: None,
            refused: Rungs::EMPTY,
            transient: Rungs::EMPTY,
            generation: 0,
            session: 0,
        },
        required_seq: None,
        hold_error: false,
        fade_in,
    }
}

impl H {
    /// A DSP stream of `frames` source frames at `speed` (the command
    /// before the first period), the stage's calls at most `max` frames.
    fn new(speed: f64, max: usize, frames: usize) -> Self {
        let core = reset_world(&[RATE]);
        let shared = Arc::new(Shared::new(PERIOD as u32, RATE));
        let (cmd_tx, cmd_rx) = rtrb::RingBuffer::new(16);
        let (ev_tx, ev_rx) = rtrb::RingBuffer::new(16);
        let eps = FakeSystem::endpoints(CH as u32).unwrap();
        let mut rt = Rt::<FakeSystem, VsProc>::new(
            Arc::clone(&shared),
            Arc::new(FakeSystem::event().unwrap()),
            cmd_rx,
            ev_tx,
            Arc::new(FakeSystem::event().unwrap()),
            VsProc::new(Stage::new(max)),
            eps,
            None,
            CH,
            DesiredDspConfig::default(),
            RATE,
        );
        rt.open(1, 0, &open_request());
        rt.resume(resume(false));
        shared.varispeed_cmd.send(speed, 0.0);
        let mut w = core.writer(EP_DSP).unwrap();
        assert!(w.begin(RATE, Duration::from_secs(1)));
        let mut src = vec![0.0f32; frames * CH];
        for (i, f) in src.as_chunks_mut::<CH>().0.iter_mut().enumerate() {
            f[0] = src_value(i + 1);
            f[1] = -f[0];
        }
        let target = w.target_frames(RATE);
        let mut h = Self {
            rt,
            core,
            w,
            src,
            written: 0,
            target,
            _cmds: cmd_tx,
            _events: ev_rx,
        };
        h.feed();
        let st = h.rt.eps.state();
        h.rt.start_stream(SinkChoice::Dsp, &st);
        assert!(h.rt.running);
        h
    }

    /// The client keeps its queue full (no waiting, no allocation).
    fn feed(&mut self) {
        let room = self.target.saturating_sub(self.w.queued());
        let end = (self.written + room).min(self.src.len() / CH);
        if end > self.written {
            self.written += self.w.write(&self.src[self.written * CH..end * CH]);
        }
    }

    /// One DAC period with the client fed first.
    fn period(&mut self) {
        self.feed();
        let st = self.rt.eps.state();
        self.rt
            .shared
            .delay_frames
            .store(DAC_DELAY, Ordering::Relaxed);
        self.rt
            .period(&st, FakeSystem::now_ns(), false, None)
            .unwrap();
    }

    fn consumed(&self) -> u64 {
        self.core.stats(EP_DSP).consumed
    }

    fn in_flight(&self) -> i64 {
        self.core.stats(EP_DSP).in_flight
    }

    fn proc(&self) -> &VsProc {
        &self.rt.processor
    }

    /// Every frame consumed reached the stage or a raw block, or waits in
    /// the carry.
    fn assert_accounted(&self) {
        let p = self.proc();
        assert_eq!(p.errors, 0, "frames skipped or repeated");
        assert_eq!(
            p.via_stage + p.via_raw + self.rt.feed.fill() as u64,
            self.consumed(),
            "consumed frames went missing"
        );
    }

    fn send(&self, speed: f64, ramp_ms: f64) {
        self.rt.shared.varispeed_cmd.send(speed, ramp_ms);
    }
}

/// Per-period consumption and heard position (consumed less in flight)
/// over `n` periods.
fn run(h: &mut H, n: usize) -> (Vec<u64>, Vec<i64>) {
    let mut demand = Vec::with_capacity(n);
    let mut heard = Vec::with_capacity(n);
    for _ in 0..n {
        let c0 = h.consumed();
        let p0 = c0 as i64 - h.in_flight();
        h.period();
        let c1 = h.consumed();
        demand.push(c1 - c0);
        heard.push(c1 as i64 - h.in_flight() - p0);
    }
    (demand, heard)
}

fn mean(v: &[u64]) -> f64 {
    v.iter().sum::<u64>() as f64 / v.len().max(1) as f64
}

// -------------------------------------------------------------- tests

#[test]
fn demand_and_position_follow_the_speed() {
    let _l = serial();
    for max in [8192, 100] {
        for s in [0.5, 0.9, 1.0, 1.05, 1.2, 2.0] {
            let mut h = H::new(s, max, 400 * 2 * PERIOD);
            run(&mut h, 20);
            let (demand, heard) = run(&mut h, 300);
            let want = s * PERIOD as f64;
            let avg = mean(&demand);
            assert!(
                (avg - want).abs() < 0.05,
                "speed {s} (calls of {max}): {avg} frames a period, want {want}"
            );
            // Each period takes its own speed's share, give or take the
            // stage's rounding.
            for &d in &demand {
                assert!(
                    (d as f64 - want).abs() <= 2.0,
                    "speed {s}: a period took {d}"
                );
            }
            // The position the endpoint reports (consumed less in flight)
            // moves at the same pace, continuously.
            for &p in &heard {
                assert!(
                    (p as f64 - want).abs() <= 4.0,
                    "speed {s}: position moved {p}"
                );
            }
            // The carry stays small: the bound's slack, no more.
            let slack = 3 * (PERIOD.div_ceil(max) + 3) + 3;
            assert!(h.rt.feed.fill() <= slack, "carry {}", h.rt.feed.fill());
            h.assert_accounted();
            let p = h.proc();
            assert_eq!(p.stage.fades, 0);
            assert_eq!(h.rt.shared.ring_underruns.load(Ordering::Relaxed), 0);
            assert!(
                (p.via_stage as f64 / p.nominal as f64 - s).abs() < 0.01,
                "speed {s}: {} source frames for {} nominal",
                p.via_stage,
                p.nominal
            );
            h.rt.feed.vs.publish(&h.rt.shared.varispeed);
            let snap = h.rt.shared.varispeed.snapshot();
            assert!(snap.active);
            assert_eq!(snap.underfeed_events, 0);
            assert_eq!(snap.cap, 2.0);
        }
    }
}

#[test]
fn speed_changes_mid_stream_skip_and_repeat_nothing() {
    let _l = serial();
    let mut h = H::new(1.0, 100, 1200 * PERIOD);
    world().written.lock().unwrap().reserve(1000 * PERIOD * CH);
    run(&mut h, 10);
    // Source frames the stage took each period.
    let mut src = Vec::with_capacity(1000);
    let n = allocations(|| {
        // Ramped up, cut down, ramped up again, then a ramp down
        // interrupted by a command the other way.
        for (k, cmd) in [
            (40, Some((1.25, 100.0))),
            (100, Some((0.8, 0.0))),
            (160, Some((1.5, 30.0))),
            (220, Some((0.6, 200.0))),
            (230, Some((1.1, 50.0))),
            (300, None),
        ] {
            while src.len() < k {
                let s0 = h.proc().via_stage;
                h.period();
                src.push(h.proc().via_stage - s0);
            }
            if let Some((s, ramp)) = cmd {
                h.send(s, ramp);
            }
        }
    });
    assert_eq!(n, 0, "the audio thread allocated");
    h.assert_accounted();
    assert_eq!(h.proc().stage.fades, 0);
    assert_eq!(h.rt.shared.ring_underruns.load(Ordering::Relaxed), 0);
    // Settled speeds between the commands, after their ramps.
    let at = |a: usize, b: usize| mean(&src[a..b]) / PERIOD as f64;
    assert!((at(20, 40) - 1.0).abs() < 0.01);
    assert!((at(70, 100) - 1.25).abs() < 0.01);
    assert!((at(110, 160) - 0.8).abs() < 0.01);
    assert!((at(170, 220) - 1.5).abs() < 0.01);
    assert!((at(260, 300) - 1.1).abs() < 0.01);
    // A ramp moves by steps, never a jump: 100 ms from 1.0 to 1.25 is 10
    // periods of 0.025 (12 frames) each, from the period after the one
    // that took the command.
    for k in 42..=51 {
        let d = src[k] as i64 - src[k - 1] as i64;
        assert!((1..=13).contains(&d), "period {k}: {d}");
    }
    assert!((src[55] as i64 - 600).abs() <= 1);
    // A cut applies at the next period.
    assert_eq!(src[101], (0.8 * PERIOD as f64) as u64);
}

#[test]
fn the_overload_hold_caps_the_demand_at_unity() {
    let _l = serial();
    let mut h = H::new(1.5, 8192, 400 * PERIOD);
    run(&mut h, 10);
    let seq = h.rt.shared.varispeed_cmd.set_hold(VarispeedHold::Unity);
    h.rt.feed
        .vs
        .sync_hold(&h.rt.shared.varispeed_cmd, &h.rt.shared.varispeed);
    assert_eq!(h.rt.shared.varispeed.snapshot().hold_ack, seq);
    run(&mut h, 2);
    let (demand, _) = run(&mut h, 20);
    assert!((mean(&demand) - PERIOD as f64).abs() < 0.05);
    h.rt.shared.varispeed_cmd.set_hold(VarispeedHold::None);
    run(&mut h, 2);
    let (demand, _) = run(&mut h, 20);
    assert!((mean(&demand) - 1.5 * PERIOD as f64).abs() < 0.05);
    h.assert_accounted();
}

#[test]
fn a_stage_that_stops_hands_its_carry_to_the_raw_path() {
    let _l = serial();
    let mut h = H::new(1.3, 100, 600 * PERIOD);
    run(&mut h, 30);
    assert!(h.rt.feed.fill() > 0);
    h.rt.processor.enabled = false;
    let (demand, _) = run(&mut h, 30);
    assert!(!h.rt.feed.vs.is_active());
    assert_eq!(h.rt.feed.fill(), 0, "the raw path took the carry");
    assert!((mean(&demand[1..]) - PERIOD as f64).abs() < 0.05);
    h.assert_accounted();
    // And back.
    h.rt.processor.enabled = true;
    let (demand, _) = run(&mut h, 30);
    assert!(h.rt.feed.vs.is_active());
    assert!((mean(&demand[1..]) - 1.3 * PERIOD as f64).abs() < 0.05);
    h.assert_accounted();
    assert_eq!(h.rt.shared.ring_underruns.load(Ordering::Relaxed), 0);
}

#[test]
fn the_stream_end_plays_the_carry_and_the_stage_tail() {
    let _l = serial();
    let total = 50 * PERIOD + 123;
    let mut h = H::new(1.2, 100, total);
    let p = h.rt.params.unwrap();
    // Play until the client wrote everything and its queue ran dry.
    for _ in 0..200 {
        h.period();
        if h.written == total {
            h.w.end();
        }
        let st = h.rt.eps.state();
        if !st[EP_DSP].active() {
            break;
        }
    }
    assert!(!h.rt.eps.state()[EP_DSP].active());
    h.rt.start_drain(p);
    for _ in 0..50 {
        if h.rt.drain.is_some_and(|d| d.tail_left == 0) {
            break;
        }
        h.period();
    }
    assert!(h.rt.drain.is_some_and(|d| d.tail_left == 0));
    assert_eq!(h.rt.feed.fill(), 0);
    let pr = h.proc();
    assert_eq!(pr.via_stage as usize, total, "every source frame played");
    assert_eq!(pr.errors, 0);
    assert_eq!(
        pr.stage.fades, 1,
        "the stage faded its source once, at the end"
    );
    h.rt.feed.vs.publish(&h.rt.shared.varispeed);
    assert_eq!(h.rt.shared.varispeed.snapshot().underfeed_events, 0);
    assert_eq!(h.rt.shared.ring_underruns.load(Ordering::Relaxed), 0);
}

/// Play a stream of `total` source frames to its end as the audio thread
/// does: periods while the DSP sink has frames (in its endpoint or the
/// carry), then the stream-end drain.
fn play_to_the_end(h: &mut H, total: usize) {
    let p = h.rt.params.unwrap();
    for _ in 0..1000 {
        h.period();
        if h.written == total {
            h.w.end();
        }
        let st = h.rt.eps.state();
        if h.rt.pick(&st).is_none() {
            break;
        }
    }
    assert!(h.rt.pick(&h.rt.eps.state()).is_none());
    h.rt.start_drain(p);
    for _ in 0..50 {
        if h.rt.drain.is_some_and(|d| d.tail_left == 0) {
            break;
        }
        h.period();
    }
    assert!(h.rt.drain.is_some_and(|d| d.tail_left == 0));
}

/// The largest step between output frames (channel 0), full scale 1.
fn largest_step(out: &[i32]) -> f64 {
    out.as_chunks::<CH>()
        .0
        .iter()
        .map(|f| f64::from(f[0]) / f64::from(i32::MAX))
        .collect::<Vec<_>>()
        .windows(2)
        .map(|w| (w[1] - w[0]).abs())
        .fold(0.0, f64::max)
}

#[test]
fn the_stream_end_fades_the_stage_source_without_a_step() {
    let _l = serial();
    for s in [0.9, 1.2, 1.7] {
        for max in [8192, 100] {
            // The last frame at the tone's peak, mid-period.
            let total = 40 * PERIOD + 12 + 48 * 3;
            assert!((tone(total) - 0.1).abs() < 1e-9);
            let mut h = H::new(s, max, total);
            h.rt.processor.stage.hold = 240;
            h.rt.processor.signal = Some(Signal::new());
            play_to_the_end(&mut h, total);
            let pr = h.proc();
            assert_eq!(pr.via_stage as usize, total);
            assert_eq!(pr.errors, 0);
            assert_eq!(pr.stage.fades, 1, "speed {s}, calls of {max}");
            let out = world().written.lock().unwrap().clone();
            // A 1 kHz tone at 0.1 moves at most about 0.04 a frame here
            // (two or three source frames at a call's edge); a step to
            // silence from the peak is 0.1.
            let step = largest_step(&out);
            assert!(step < 0.05, "speed {s}, calls of {max}: a step of {step}");
            let sound = out.as_chunks::<CH>().0.iter().filter(|f| f[0] != 0).count();
            assert!(
                sound as f64 > 0.9 * total as f64 / s,
                "{sound} frames of sound"
            );
            h.rt.feed.vs.publish(&h.rt.shared.varispeed);
            assert_eq!(h.rt.shared.varispeed.snapshot().underfeed_events, 0);
            assert_eq!(h.rt.shared.ring_underruns.load(Ordering::Relaxed), 0);
        }
    }
}

#[test]
fn the_position_is_the_frames_the_dac_plays() {
    let _l = serial();
    for max in [8192, 100] {
        for s in [0.5, 0.9, 1.0, 1.2, 2.0] {
            let mut h = H::new(s, max, 200 * 2 * PERIOD);
            run(&mut h, 20);
            for _ in 0..30 {
                // Source frames that reached the stage before this period,
                // less what the DAC still queues (at the speed): what it
                // plays as the period's exchange happens.
                let p = h.proc();
                let played = (p.via_stage + p.via_raw) as i64;
                let queued = (DAC_DELAY as f64 * p.stage.speed()).round() as i64;
                h.period();
                let position = h.consumed() as i64 - h.in_flight();
                assert_eq!(position, played - queued, "speed {s}, calls of {max}");
            }
            h.assert_accounted();
        }
    }
}

#[test]
fn a_reopen_keeps_the_carry_for_the_stream_it_resumes() {
    let _l = serial();
    let mut h = H::new(1.2, 100, 600 * PERIOD);
    run(&mut h, 30);
    let p = h.rt.params.unwrap();
    h.rt.begin_reopen(p);
    for _ in 0..20 {
        if h.rt.drain.is_some_and(|d| d.tail_left == 0) {
            break;
        }
        h.period();
    }
    let carried = h.rt.feed.fill();
    assert!(carried > 0, "the fade's last pull left frames");
    let st = h.rt.eps.state();
    h.rt.hand_back(RATE, SinkChoice::Dsp, None, &st);
    assert_eq!(h.rt.feed.fill(), carried, "the carry survives the reopen");
    // The control thread reopens and resumes the same stream.
    h.rt.open(2, 0, &open_request());
    h.rt.resume(resume(true));
    h.feed();
    let st = h.rt.eps.state();
    h.rt.start_stream(SinkChoice::Dsp, &st);
    let (demand, _) = run(&mut h, 30);
    assert!((mean(&demand[1..]) - 1.2 * PERIOD as f64).abs() < 0.05);
    h.assert_accounted();
    assert_eq!(h.proc().stage.fades, 0);
}

#[test]
fn a_stream_that_ends_during_a_reopen_plays_out_on_the_new_device() {
    let _l = serial();
    let max = 100;
    let slack = 3 * (PERIOD.div_ceil(max) + 3) + 3;
    // The reopen starts once the endpoint holds at most `left` frames
    // after the client stopped; the stream's length moves where in a
    // period that falls. The fade plays 25 ms (1440 source frames), so
    // the stream ends before it, during it, or after it with frames left
    // in the endpoint, or with frames left only in the carry.
    let mut carry_only_cases = 0;
    for (left, k) in [1000, 2000]
        .into_iter()
        .flat_map(|l| (0..90).map(move |k| (l, k)))
    {
        let total = 60 * PERIOD + 7 * k;
        let mut h = H::new(1.2, max, total);
        let p = h.rt.params.unwrap();
        for _ in 0..500 {
            h.period();
            if h.written == total {
                h.w.end();
            }
            let st = h.rt.eps.state();
            if !st[EP_DSP].running && st[EP_DSP].readable <= left {
                break;
            }
        }
        h.rt.begin_reopen(p);
        for _ in 0..20 {
            if h.rt.drain.is_some_and(|d| d.tail_left == 0) {
                break;
            }
            h.period();
        }
        assert!(h.rt.drain.is_some_and(|d| d.tail_left == 0));
        // The fade's last period took only what it could play.
        assert!(
            h.rt.feed.fill() <= slack,
            "left {left}, total {total}: carry {} after the fade",
            h.rt.feed.fill()
        );
        let st = h.rt.eps.state();
        let rest = st[EP_DSP].readable + h.rt.feed.fill();
        let carry_only = !st[EP_DSP].active() && rest > 0;
        if carry_only {
            carry_only_cases += 1;
        }
        h.rt.hand_back(RATE, SinkChoice::Dsp, None, &st);
        if rest > 0 {
            // The rest plays on the new device, then drains.
            assert_eq!(
                h.rt.pick(&st),
                Some(SinkChoice::Dsp),
                "left {left}, total {total}"
            );
            h.rt.open(2, 0, &open_request());
            h.rt.resume(resume(true));
            if carry_only {
                h.rt.eps.reopen_slot_pending = true;
                h.rt.turn();
                assert!(
                    !h.rt.running,
                    "the DAC started before the exchange slot returned"
                );
                h.rt.eps.reopen_slot_pending = false;
                h.rt.turn();
                assert!(h.rt.running, "the DAC did not start with the carry");
            } else {
                h.rt.start_stream(SinkChoice::Dsp, &st);
            }
            play_to_the_end(&mut h, total);
        }
        assert_eq!(h.rt.feed.fill(), 0, "left {left}, total {total}");
        let pr = h.proc();
        assert_eq!(
            pr.via_stage as usize, total,
            "left {left}, total {total}: every frame played"
        );
        assert_eq!(pr.errors, 0);
        assert_eq!(h.rt.shared.ring_underruns.load(Ordering::Relaxed), 0);
    }
    assert!(
        carry_only_cases > 0,
        "no reopen left frames only in the carry"
    );
}

#[test]
fn a_same_rate_successor_waits_for_the_carry_of_the_stream_before_it() {
    let _l = serial();
    for max in [8192, 100] {
        let total = 30 * PERIOD + 7;
        let mut h = H::new(1.2, max, total);
        // Stream A plays until its endpoint is empty, its last frames in
        // the carry.
        for _ in 0..200 {
            h.period();
            if h.written == total {
                h.w.end();
            }
            if h.rt.eps.state()[EP_DSP].readable == 0 && h.written == total {
                break;
            }
        }
        let a_seq = h.rt.eps.state()[EP_DSP].format.seq;
        let carried = h.rt.feed.fill();
        assert!(
            carried > 0,
            "calls of {max}: A's last frames wait in the carry"
        );
        assert_eq!(h.rt.feed.seq(), Some(a_seq));
        // Stream B starts at the same rate, its frames numbered apart.
        let b_start = 1_000_000;
        h.rt.processor.b_start = b_start;
        assert!(h.w.begin(RATE, Duration::from_secs(1)));
        let b_seq = h.rt.eps.state()[EP_DSP].format.seq;
        assert_ne!(b_seq, a_seq);
        let b: Vec<f32> = (0..20 * PERIOD)
            .flat_map(|i| {
                let v = src_value(b_start + i);
                [v, -v]
            })
            .collect();
        let mut b_written = h.w.write(&b);
        // The period after B began plays A's tail, faded at its end, and
        // takes nothing of B.
        let fades = h.proc().stage.fades;
        let c0 = h.consumed();
        h.period();
        assert_eq!(h.consumed(), c0, "calls of {max}: B waits for A's tail");
        assert_eq!(h.rt.feed.fill(), 0);
        assert_eq!(h.proc().stage.fades, fades + 1, "A's tail fades out");
        assert_eq!(h.proc().via_stage as usize, total, "all of A played");
        // Then B plays, under its own sequence.
        for _ in 0..10 {
            if b_written < b.len() / CH {
                b_written += h.w.write(&b[b_written * CH..]);
            }
            h.period();
        }
        assert_eq!(h.rt.feed.seq(), Some(b_seq));
        let pr = h.proc();
        assert_eq!(pr.mixed, 0, "no stage call mixed A and B");
        assert_eq!(pr.errors, 0);
        assert!(pr.via_stage as usize > total + 5 * PERIOD);
        assert_eq!(h.rt.shared.ring_underruns.load(Ordering::Relaxed), 0);
    }
}

/// A stream B after stream A on the same endpoint (A's writer ended):
/// begin it with its frames numbered from `b_start`, `frames` of them.
fn begin_b(h: &mut H, b_start: usize, frames: usize) -> Vec<f32> {
    h.rt.processor.b_start = b_start;
    assert!(h.w.begin(RATE, Duration::from_secs(1)));
    (0..frames)
        .flat_map(|i| {
            let v = src_value(b_start + i);
            [v, -v]
        })
        .collect()
}

/// `n` periods with B's client writing what fits first.
fn play_b(h: &mut H, b: &[f32], written: &mut usize, n: usize) {
    for _ in 0..n {
        if *written < b.len() / CH {
            *written += h.w.write(&b[*written * CH..]);
        }
        h.period();
    }
}

/// The first frame of sound at or after `from` (channel 0, full scale 1).
fn first_sound(out: &[i32], from: usize) -> f64 {
    out.as_chunks::<CH>().0[from..]
        .iter()
        .map(|f| f64::from(f[0]) / f64::from(i32::MAX))
        .find(|v| *v != 0.0)
        .unwrap_or(0.0)
}

/// B's first frame is the tone's peak: without a fade-in it steps from
/// silence by 0.1.
const B_START: usize = 999_996;

#[test]
fn a_successor_during_the_stream_end_drain_ramps_in_from_silence() {
    let _l = serial();
    assert!((tone(B_START) - 0.1).abs() < 1e-9);
    for max in [8192, 100] {
        let total = 20 * PERIOD + 7;
        let mut h = H::new(1.2, max, total);
        h.rt.processor.stage.hold = 240;
        h.rt.processor.signal = Some(Signal::new());
        let p = h.rt.params.unwrap();
        for _ in 0..200 {
            h.period();
            if h.written == total {
                h.w.end();
            }
            if h.rt.pick(&h.rt.eps.state()).is_none() {
                break;
            }
        }
        // A's end faded; the drain pads the stage for a while (far past
        // its fade length).
        h.rt.start_drain(p);
        h.period();
        h.period();
        assert_eq!(h.proc().via_stage as usize, total);
        // B comes during the drain: the audio thread plays on.
        let b = begin_b(&mut h, B_START, 10 * PERIOD);
        assert_eq!(h.rt.pick(&h.rt.eps.state()), Some(SinkChoice::Dsp));
        h.rt.drain = None;
        let mark = world().written.lock().unwrap().len() / CH;
        let mut written = 0;
        play_b(&mut h, &b, &mut written, 8);
        let out = world().written.lock().unwrap().clone();
        let first = first_sound(&out, mark);
        assert!(
            first.abs() < 0.005,
            "calls of {max}: B starts at {first}, not from silence"
        );
        let step = largest_step(&out);
        assert!(step < 0.05, "calls of {max}: a step of {step}");
        let pr = h.proc();
        assert_eq!((pr.errors, pr.mixed), (0, 0));
        assert!(pr.via_stage as usize > total + 4 * PERIOD);
    }
}

#[test]
fn a_successor_right_after_the_last_frame_waits_for_the_outgoing_fade() {
    let _l = serial();
    // At 1.25 every call takes an exact number of source frames, so A's
    // last frame ends a period's last pull: no pull runs short, and the
    // carry is empty while the stage still holds A's last frames.
    let s = 1.25;
    for max in [8192, 100] {
        let total = 30 * 600;
        let mut h = H::new(s, max, total);
        h.rt.processor.stage.hold = 240;
        h.rt.processor.signal = Some(Signal::new());
        for _ in 0..200 {
            h.period();
            if h.written == total {
                h.w.end();
            }
            let st = h.rt.eps.state();
            if h.written == total && st[EP_DSP].readable == 0 && h.rt.feed.fill() == 0 {
                break;
            }
        }
        assert_eq!(h.proc().via_stage as usize, total);
        assert_eq!(h.proc().stage.fades, 0, "calls of {max}: no short pull");
        // B is ready at the next wake: the stage fades A's last frames out
        // first and takes none of B's.
        let b = begin_b(&mut h, B_START, 12 * PERIOD);
        let mut written = h.w.write(&b);
        let c0 = h.consumed();
        h.period();
        assert_eq!(h.consumed(), c0, "calls of {max}: B waits for A's fade");
        assert_eq!(h.proc().stage.fades, 1, "calls of {max}: A fades out");
        assert_eq!(h.rt.feed.last_seq(), None);
        // Then B ramps in.
        let mark = world().written.lock().unwrap().len() / CH;
        play_b(&mut h, &b, &mut written, 8);
        let out = world().written.lock().unwrap().clone();
        let first = first_sound(&out, mark);
        assert!(first.abs() < 0.005, "calls of {max}: B starts at {first}");
        let step = largest_step(&out);
        assert!(step < 0.05, "calls of {max}: a step of {step}");
        let pr = h.proc();
        assert_eq!((pr.errors, pr.mixed), (0, 0));
        assert!(pr.via_stage as usize > total + 4 * PERIOD);
        assert_eq!(
            h.rt.feed.last_seq(),
            Some(h.rt.eps.state()[EP_DSP].format.seq)
        );
    }
}

#[test]
fn direct_takes_over_and_the_carry_goes_unused() {
    let _l = serial();
    let mut h = H::new(1.2, 8192, 600 * PERIOD);
    run(&mut h, 10);
    let carried = h.rt.feed.fill() as u64;
    let unused = h.rt.shared.dsp_drained_unused.load(Ordering::Relaxed);
    h.rt.sink = SinkChoice::Direct;
    run(&mut h, 1);
    assert_eq!(h.rt.feed.fill(), 0);
    assert!(!h.rt.feed.vs.is_active());
    // The carry, and the DSP stream's nominal share as the idle endpoint.
    let moved = h.rt.shared.dsp_drained_unused.load(Ordering::Relaxed) - unused;
    assert!(moved >= carried + PERIOD as u64 - 1, "{moved} {carried}");
}
