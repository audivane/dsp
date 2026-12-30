//! The follower's per-period state: the source queue and its fade, the stage,
//! the loop, the chain and its swaps.

use super::controls::{FollowerControls, MAX_TRIM_MS, known_rms, rate_family, seed_loop};
use super::pad::{OutPad, PAD_FADE_MS};
use super::status::{FollowerState, FollowerStatus};
use super::swaps::{ChainSwaps, OfferedChain, PlaybackIdentity};
use crate::engine::measure::FollowerMeasure;
use crate::engine::processor::{
    ActiveChain, MAX_METER_CHANNELS, OutFade, SerialFadeIn, VolumeTarget, warm_ring_cap,
};
use crate::engine::tee::{MAX_GRAPH_RATE, TeeReader, TeeShared, VsCommand, max_comp_frames};
use crate::engine::workers::FollowerWorker;
use audivane_dsp_core::level::gain::StereoGainRamp;
use audivane_dsp_core::time::drift::{
    BiasTracker, DriftLoop, FRAME, LoopConfig, PhaseDetector, PositionMap, RateEstimator, Reading,
    hermite,
};
use audivane_dsp_core::time::varispeed::{MAX_SPEED, Varispeed, VarispeedSpec};
use audivane_protocol::RateRatio;
use std::f64::consts::PI;

mod chain;
mod reading;
mod skip;

/// Source frames in 64.64 fixed point.
fn fixed(x: f64) -> i128 {
    (x * FRAME as f64).round() as i128
}
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

/// The source fade around muting, ms.
pub const FADE_MS: f64 = 5.0;

/// The largest stage call, graph frames.
pub const STAGE_FRAMES: usize = 4096;

/// Source frames kept behind the read point, at least (a repeat, a stage
/// restart); [`history_frames`] sizes it for the trim's range.
const MIN_HISTORY: usize = 2048;
/// Playback time kept behind the read point beyond a whole trim swing
/// (`2 ×` [`MAX_TRIM_MS`]), ms: a known step back of up to that much (a
/// trim edit, the lateness, the master's alignment) finds its source.
const HISTORY_MARGIN_MS: f64 = 10.0;
/// The fade's look-ahead at the highest rate: 5 ms at 768 kHz.
const MAX_FADE: usize = 3840;
/// Source frames the queue holds ahead of the history: a call's source at
/// speed 2 and the fade's look-ahead, with room.
const QUEUE_AHEAD: usize = 2 * STAGE_FRAMES + 2 + MAX_FADE + 4096;

/// The history at `graph_rate`, source frames: a whole trim swing and the
/// margin, at the fastest speed (source frames per playback time).
fn history_frames(graph_rate: u32) -> usize {
    let ms = 2.0 * MAX_TRIM_MS + HISTORY_MARGIN_MS;
    ((ms * 1e-3 * f64::from(graph_rate) * MAX_SPEED).ceil() as usize).max(MIN_HISTORY)
}

/// The longest a known step waits for a clear stretch of source (a cap
/// that never settles), seconds.
const DEFER_MAX_S: f64 = 1.0;
/// How long a follower stays shut after it ran short of source, seconds.
const STARVED_S: f64 = 0.1;

/// Where a chain swap is.
enum Swap {
    Idle,
    /// The new chain runs beside the playing one, its output dropped.
    Warming {
        next: ActiveChain,
        warmed: usize,
        target: usize,
        first_missed_period: Option<u64>,
    },
    /// The new chain plays; the old one fades out under it.
    Crossfade {
        old: ActiveChain,
        old_identity: PlaybackIdentity,
        pos: usize,
        len: usize,
    },
    /// The old chain fades out (the new one keeps warming), then the switch.
    FadeOut {
        next: ActiveChain,
        pos: usize,
        len: usize,
    },
    FadeIn {
        pos: usize,
        len: usize,
    },
    /// Only the old chain runs, until the block ends at silence.
    SerialFadeOut {
        next: ActiveChain,
        fade: OutFade,
        waiting_since: Option<u64>,
    },
    SerialFadeIn(SerialFadeIn),
}

/// The follower's source frames by index: what it read from its tee ring,
/// contiguous from `base`, with `history` frames kept behind the read
/// point. Frames it does not have (a gap in the ring, ahead of what the
/// master has written, or older than the history) read as zeros.
///
/// The frames sit at `buf[off..off + len]` of a buffer twice the window:
/// dropping old frames moves `off`, and they move back to the front only
/// once the window no longer fits after `off` (a copy per window's worth
/// of frames, not per call).
struct SourceQueue {
    buf: Vec<Vec<f64>>,
    off: usize,
    /// Index of `buf[..][off]`, and frames held.
    base: u64,
    len: usize,
    /// Frames it holds at most, and kept behind the read point.
    window: usize,
    history: usize,
    /// The tee ring delivered something since the last reset.
    seen: bool,
    /// The newest index seen + 1.
    end_seen: u64,
}

impl SourceQueue {
    fn new(channels: usize, history: usize) -> Self {
        let window = history + QUEUE_AHEAD;
        Self {
            buf: vec![vec![0.0; 2 * window]; channels],
            off: 0,
            base: 0,
            len: 0,
            window,
            history,
            seen: false,
            end_seen: 0,
        }
    }

    fn end(&self) -> u64 {
        self.base + self.len as u64
    }

    /// Drop frames older than `keep_from`.
    fn drop_before(&mut self, keep_from: u64) {
        if keep_from <= self.base {
            return;
        }
        let k = ((keep_from - self.base) as usize).min(self.len);
        if k == 0 {
            return;
        }
        self.off += k;
        self.base += k as u64;
        self.len -= k;
        if self.len == 0 {
            self.off = 0;
        }
    }

    /// Room for the whole window after `off`.
    fn compact(&mut self) {
        if self.off + self.window > self.buf.first().map_or(0, Vec::len) {
            let (off, len) = (self.off, self.len);
            for c in &mut self.buf {
                c.copy_within(off..off + len, 0);
            }
            self.off = 0;
        }
    }

    /// Read what the ring has, while there is room (frames older than
    /// `keep_from` make room first).
    fn fill(&mut self, reader: &mut TeeReader, keep_from: u64) {
        self.drop_before(keep_from);
        self.compact();
        let ch = self.buf.len().min(MAX_METER_CHANNELS);
        loop {
            let room = self.window - self.len;
            if room == 0 {
                break;
            }
            let at = self.off + self.len;
            let top = self.off + self.window;
            let chunk = {
                let mut outs: [&mut [f64]; MAX_METER_CHANNELS] =
                    std::array::from_fn(|_| &mut [][..]);
                for (o, b) in outs.iter_mut().zip(self.buf.iter_mut()) {
                    *o = &mut b[at..top];
                }
                reader.read(&mut outs[..ch])
            };
            let Some(chunk) = chunk else { break };
            self.seen = true;
            self.end_seen = chunk.index + chunk.frames as u64;
            if self.len == 0 || chunk.index == self.end() {
                if self.len == 0 {
                    self.base = chunk.index;
                }
                self.len += chunk.frames;
                continue;
            }
            // A gap: zeros between, when they fit; otherwise start over at
            // the chunk (everything before it reads as zeros).
            let gap = chunk.index.saturating_sub(self.end()) as usize;
            if chunk.index > self.end() && self.len + gap + chunk.frames <= self.window {
                for c in &mut self.buf {
                    c.copy_within(at..at + chunk.frames, at + gap);
                    c[at..at + gap].fill(0.0);
                }
                self.len += gap + chunk.frames;
            } else {
                for c in &mut self.buf {
                    c.copy_within(at..at + chunk.frames, 0);
                }
                self.off = 0;
                self.base = chunk.index;
                self.len = chunk.frames;
            }
        }
    }

    /// The source index up to which frames are known (here or still in the
    /// ring, if it has no gap).
    fn known_end(&self, reader: &TeeReader) -> u64 {
        self.end() + reader.available() as u64
    }

    /// Frame `i` of channel `c` (zero when not held).
    #[inline]
    fn at(&self, c: usize, i: u64) -> f64 {
        if i >= self.base && i < self.end() {
            self.buf[c][self.off + (i - self.base) as usize]
        } else {
            0.0
        }
    }

    /// Frames of `[from, from + n)` held.
    fn held(&self, from: u64, n: usize) -> usize {
        let a = from.max(self.base);
        let b = (from + n as u64).min(self.end());
        b.saturating_sub(a) as usize
    }
}

/// A raised-cosine fade of the stage's input: `pos` frames into it
/// (0: silent, `len`: open).
#[derive(Clone, Copy, Debug)]
struct SourceFade {
    pos: usize,
    len: usize,
}

impl SourceFade {
    fn new(len: usize) -> Self {
        Self {
            pos: 0,
            len: len.max(1),
        }
    }

    /// The gain of the next frame, heading open or shut.
    #[inline]
    fn step(&mut self, open: bool) -> f64 {
        if open {
            self.pos = (self.pos + 1).min(self.len);
        } else {
            self.pos = self.pos.saturating_sub(1);
        }
        0.5 - 0.5 * (PI * self.pos as f64 / self.len as f64).cos()
    }

    fn silent(&self) -> bool {
        self.pos == 0
    }

    fn open(&self) -> bool {
        self.pos == self.len
    }
}

/// What a follower runs at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FollowerParams {
    /// The master's graph rate (the stage's rate).
    pub graph_rate: u32,
    pub channels: usize,
    /// Its device: rate, period and buffer (device frames).
    pub device_rate: u32,
    pub period: usize,
    pub buffer: usize,
    /// Device frames per graph frame (the chain's ratio).
    pub ratio: RateRatio,
}

/// Why [`FollowerRt::new`] failed.
pub type BuildError = String;

/// The follower's per-period state (see the module docs). Built off the
/// audio path; [`Self::on_reading`], [`Self::fill`], [`Self::pending`] and
/// [`Self::advance`] never allocate.
pub struct FollowerRt {
    p: FollowerParams,
    pcm_bits: u32,
    reader: TeeReader,
    pub(super) shared: TeeShared,
    status: Arc<FollowerStatus>,
    cap_write: Option<(
        crate::control::overload::class_ab::CapLanding,
        audivane_protocol::ipc::ClassAbWorkCap,
    )>,
    controls: Arc<FollowerControls>,
    stage: Box<Varispeed>,
    pub(super) chain: ActiveChain,
    /// This output's virtual DAC headroom
    /// ([`audivane_dsp_core::output::dac_headroom`]): every chain it plays reads
    /// and learns it; a follower is built per stream, so it starts fresh.
    pub(super) dac_headroom: Arc<audivane_dsp_core::output::dac_headroom::DacHeadroom>,
    /// Its volume and mute, ramped in the chain before its limiter (as the
    /// master's), at the device rate.
    gain: StereoGainRamp,
    /// The master's balance on its inputs (the chain's input: a sub's
    /// matrix sums them), ramped at the graph rate.
    in_gain: StereoGainRamp,
    /// The master's level last read ([`TeeShared::master_level`]) and its
    /// generation; the level set on the ramps (volume dB, balance dB,
    /// muted; `None` before the first block: it snaps); its own volume,
    /// linear (a `bypass` measurement's tap: no master level).
    master_gen: u64,
    master_level: VolumeTarget,
    level: Option<(f64, f64, bool)>,
    own_lin: f64,
    src: SourceQueue,
    stage_in: Vec<Vec<f64>>,
    stage_out: Vec<Vec<f64>>,
    /// Device frames rendered and not written yet (interleaved).
    fifo: Vec<i32>,
    fifo_frames: usize,
    fade: SourceFade,
    /// The next source index the stage takes, and the source position
    /// (64.64, the tee's index domain) of the stage's input frame 0.
    want: u64,
    origin: i128,
    started: bool,
    map: PositionMap,
    det: PhaseDetector,
    lp: DriftLoop,
    rate_est: RateEstimator,
    /// Device frames written, and rendered (written + the fifo).
    written: u64,
    rendered: u64,
    /// Graph frames into the chain since its reset (its frame grid).
    chain_in: u64,
    /// Graph frames the stage has output.
    graph_out: u64,
    /// ε over the coming period: from (value, slope) at graph frame
    /// `seg_start` to the loop's target `seg_h` seconds later.
    seg_start: u64,
    seg_from: (f64, f64),
    seg_to: (f64, f64),
    seg_h: f64,
    pending_skip: i64,
    /// Known steps waiting for a clear stretch of the source (no ramp, no
    /// command inside their span: `skip_clear`): the master's, source
    /// frames, and the follower's lateness, ms (taken in frames at the
    /// stage's speed then); since when (graph frames out), and whether any
    /// waits. The source position of the last command applied.
    deferred_frames: f64,
    deferred_ms: f64,
    deferred_since: u64,
    deferred: bool,
    /// Where the master's output jumped at the waiting step (source
    /// frames, the old mapping): the skip waits until the read point is
    /// there, shut from before it, so the step lands at both DACs
    /// together. And an alignment change the master has announced, not
    /// made yet (where it jumps at the earliest): shut from before it.
    deferred_at: Option<i64>,
    announced: Option<i64>,
    /// The known steps in the pending skip, as they were before it (frames,
    /// ms, the remainder, the skip, since when they wait): a skip sent back
    /// to waiting takes its lateness at the speed of the moment it lands,
    /// and keeps its deadline.
    committed: Option<(f64, f64, f64, i64, u64)>,
    last_cmd_at: i128,
    pending_reset: Option<VsCommand>,
    /// Readings of device frames before this hold (written before the last
    /// skip or restart, or while the stage ramped).
    hold_until: u64,
    log_cursor: Option<u64>,
    locked: bool,
    master_valid: bool,
    /// Device frame after the last rendered frame of an idle tail.
    idle_tail_end: Option<u64>,
    /// The master's position epoch last seen: a new one is a new stream
    /// (a pause, a reopen), and the loop places the follower anew.
    master_epoch: Option<u64>,
    master_ramping: bool,
    /// Both devices' readings against their own clocks (the reading bias,
    /// [`BiasTracker`]); the master's last reading taken (its time, known
    /// steps, speed) and its deviation (source frames, `NaN`: not taken
    /// out); the pair memory's generation the loop started from.
    bias_m: BiasTracker,
    bias_f: BiasTracker,
    bias_m_seen: (i64, i64, f64),
    bias_m_dev: f64,
    /// The master's last point on its line (position, time, epoch, known
    /// steps), and whether the newest is held back: off that line by more
    /// than `MASTER_ODD_S` without a step, a new stream or a ramp (a late
    /// reading at its DAC). It counts once the next agrees with it.
    master_line: Option<(i128, i64, u64, i64)>,
    master_odd: bool,
    /// Which devices' deviations were taken out at the last reading.
    bias_out: (bool, bool),
    pair_gen: u64,
    /// Device frames whose output is silenced from here (after a signalled
    /// xrun: what the chain and the pad held belongs to the old timeline).
    out_mute: usize,
    master_speed: f64,
    loop_rate: f64,
    /// The trim and the lateness (ms) the detector's offset was set for,
    /// and the offset (source frames at the master's speed).
    lateness_ms: f64,
    offset: f64,
    /// The master's known steps taken ([`TeeShared::steps`]), and the part
    /// of the known steps the whole-frame skips have not taken yet (it
    /// carries into the next one, so slider edits add up exactly).
    step_seen: i64,
    step_rest: f64,
    /// The least source slack over the window, frames, and the window's
    /// age, seconds; the slack published, ms.
    slack_min: f64,
    slack_age: f64,
    /// The stream's first slack window is not out yet (it is shorter, so
    /// the master's alignment is set within a fraction of a second).
    slack_first: bool,
    slack_last: f64,
    /// The best lower bound of the slack at the clocks' worst phase since
    /// the last change the follower cannot account for (ms, `NaN`: none),
    /// shifted by its own known steps; and the last window's phase
    /// allowance, frames.
    slack_best: f64,
    /// The least of the windows' lower bounds since the same changes, ms
    /// (`NaN`: none): the worst the follower had, for the alignment's
    /// shrink.
    slack_low: f64,
    spacing_prev: f64,
    /// The window saw the master gone (its position invalid: a rate
    /// change, a reopen, Direct): it publishes nothing.
    slack_void: bool,
    /// The ring's known end at the last call, and the largest step it made
    /// between two calls over the window (the master's write size: the
    /// slack is counted at the worst phase of the two clocks).
    known_last: u64,
    known_jump: u64,
    /// Graph frames the follower stays shut after it ran short of source
    /// (no flutter of the fade on a marginal look-ahead).
    starved: usize,
    /// How far the stage's call ends ran ahead of the master's stage over
    /// the window (source frames, the most) and the last window's, ms; the
    /// master's playback state last seen.
    lead_max: f64,
    lead_last: f64,
    state_at: i128,
    /// Chain swaps: the queues, where one is, its scratch output, and an
    /// old chain the full queue could not take yet.
    swaps: Option<ChainSwaps>,
    swap: Swap,
    swap_buf: Vec<i32>,
    worker: Option<Arc<FollowerWorker>>,
    worker_window: Option<Instant>,
    period_deadline: Option<Instant>,
    render_period: u64,
    /// Whether any chunk in the timed period took part in a swap.
    period_swapping: bool,
    recent_render_load: f64,
    worker_reopen_after: Option<u64>,
    render_missed: bool,
    retire_stash: Option<ActiveChain>,
    /// The newest chain that arrived while a swap was in flight, taken off
    /// the queue (latest wins, an older one retired) so the queue never
    /// fills and the last edit always lands; it starts once the swap ends.
    held: Option<OfferedChain>,
    identity: PlaybackIdentity,
    incoming_config: u32,
    /// The master's chain latency changes seen ([`TeeShared::chain_seq`]).
    chain_seq: u64,
    /// The compensation pad after the chain, the length it should have
    /// (device frames) and since when (device frames rendered).
    pad: OutPad,
    pad_want: usize,
    pad_since: u64,
    /// Measurement playback: the file at the stage input, and (`bypass`)
    /// the stage output around the chain.
    measure: FollowerMeasure,
    /// Chain swaps completed, tracked by the tests.
    pub swaps_done: u64,
}

/// What the follower's period is for a device period of `period` frames.
fn period_seconds(p: &FollowerParams) -> f64 {
    p.period as f64 / f64::from(p.device_rate)
}

/// The placement floor on Windows (seconds): a first start's floor, kept
/// for good. WASAPI readings wander by a few frames over seconds, slower
/// than the bias trackers' window (about ±4 frames at 48 kHz once settled,
/// ±8 while the master's clock fit settles after a start), so the default
/// 0.05 ms floor muted a follower in place on that wander until its
/// placements failed into an acquisition (seconds of silence). 0.25 ms is
/// about 9 degrees at 100 Hz.
const WINDOWS_PLACE_ERROR_S: f64 = 0.25e-3;

/// The drift loop's constants (`windows`: on Windows devices, the wider
/// placement floor [`WINDOWS_PLACE_ERROR_S`]; elsewhere the defaults).
fn loop_config(windows: bool) -> LoopConfig {
    let mut cfg = LoopConfig::default();
    if windows {
        cfg.place_error_s = WINDOWS_PLACE_ERROR_S;
    }
    cfg
}

impl FollowerRt {
    /// A follower at `p` reading `reader`, with its `chain` (built for `p`:
    /// the graph rate, the ratio and the device's format).
    pub fn new(
        p: FollowerParams,
        reader: TeeReader,
        shared: TeeShared,
        mut chain: ActiveChain,
        status: Arc<FollowerStatus>,
        controls: Arc<FollowerControls>,
    ) -> Result<Self, BuildError> {
        let dac_headroom = audivane_dsp_core::output::dac_headroom::DacHeadroom::new_shared();
        chain.attach_headroom(&dac_headroom);
        if p.channels == 0 || p.channels > MAX_METER_CHANNELS || p.channels != reader.channels() {
            return Err(format!("{} channels", p.channels));
        }
        if p.graph_rate == 0 || p.graph_rate > MAX_GRAPH_RATE || p.period == 0 {
            return Err(format!("graph rate {} period {}", p.graph_rate, p.period));
        }
        if chain.input_rate().is_some_and(|r| r != p.graph_rate) || chain.ratio() != p.ratio {
            return Err("the chain is not built for this follower".into());
        }
        let g = f64::from(p.graph_rate);
        let mut stage = Box::new(
            Varispeed::new(VarispeedSpec {
                sample_rate: p.graph_rate,
                channels: p.channels,
                max_frames: STAGE_FRAMES,
                speed: 1.0,
            })
            .map_err(|e| format!("stage: {e}"))?,
        );
        stage.set_follower(true);
        let period_s = period_seconds(&p);
        // The loop's own delay: the device buffer and a period.
        let delay_s = (p.buffer + p.period) as f64 / f64::from(p.device_rate);
        let mut lp =
            DriftLoop::new(loop_config(cfg!(windows)), g, delay_s).map_err(|e| e.to_string())?;
        let pair_gen = controls.pair_gen.load(Ordering::Acquire);
        let mem = controls.memory_at(rate_family(p.device_rate));
        seed_loop(&mut lp, mem);
        let max_out = p.ratio.frames_out(0, STAGE_FRAMES) + p.ratio.up as usize + 1;
        let fade_len = ((FADE_MS * 1e-3 * g).round() as usize).clamp(1, MAX_FADE);
        let ch = p.channels;
        let measure = FollowerMeasure::new(Arc::clone(controls.measure_slot()), ch, STAGE_FRAMES);
        let mut rt = Self {
            pcm_bits: 32,
            reader,
            shared,
            status,
            cap_write: None,
            controls,
            stage,
            chain,
            dac_headroom,
            gain: StereoGainRamp::unity(p.device_rate),
            in_gain: StereoGainRamp::unity(p.graph_rate),
            master_gen: 0,
            master_level: VolumeTarget::default(),
            level: None,
            own_lin: 1.0,
            src: SourceQueue::new(ch, history_frames(p.graph_rate)),
            stage_in: vec![vec![0.0; 2 * STAGE_FRAMES + 2]; ch],
            stage_out: vec![vec![0.0; STAGE_FRAMES]; ch],
            fifo: vec![0; (p.buffer.max(p.period) + max_out) * ch],
            fifo_frames: 0,
            fade: SourceFade::new(fade_len),
            want: 0,
            origin: 0,
            started: false,
            map: PositionMap::new(),
            det: PhaseDetector::new(g),
            lp,
            rate_est: RateEstimator::new(),
            written: 0,
            rendered: 0,
            chain_in: 0,
            graph_out: 0,
            seg_start: 0,
            seg_from: (0.0, 0.0),
            seg_to: (0.0, 0.0),
            seg_h: period_s,
            pending_skip: 0,
            deferred_frames: 0.0,
            deferred_ms: 0.0,
            deferred_since: 0,
            deferred: false,
            deferred_at: None,
            announced: None,
            committed: None,
            last_cmd_at: i128::MIN,
            pending_reset: None,
            hold_until: 0,
            log_cursor: None,
            locked: false,
            master_valid: false,
            idle_tail_end: None,
            master_epoch: None,
            master_ramping: false,
            bias_m: BiasTracker::new(),
            bias_f: BiasTracker::new(),
            bias_m_seen: (i64::MIN, i64::MIN, f64::NAN),
            master_line: None,
            master_odd: false,
            bias_m_dev: f64::NAN,
            bias_out: (false, false),
            pair_gen: 0,
            out_mute: 0,
            master_speed: 1.0,
            loop_rate: g,
            lateness_ms: f64::NAN,
            offset: 0.0,
            step_seen: 0,
            step_rest: 0.0,
            slack_min: f64::INFINITY,
            slack_age: 0.0,
            slack_first: true,
            slack_last: f64::NAN,
            slack_best: f64::NAN,
            slack_low: f64::NAN,
            spacing_prev: f64::NAN,
            slack_void: false,
            known_last: 0,
            known_jump: 0,
            starved: 0,
            lead_max: f64::NEG_INFINITY,
            lead_last: f64::NAN,
            state_at: i128::MIN,
            swaps: None,
            swap: Swap::Idle,
            swap_buf: vec![0; max_out * ch],
            worker: None,
            worker_window: None,
            period_deadline: None,
            render_period: 0,
            period_swapping: false,
            recent_render_load: 0.0,
            worker_reopen_after: None,
            render_missed: false,
            retire_stash: None,
            held: None,
            identity: PlaybackIdentity::default(),
            incoming_config: 0,
            chain_seq: 0,
            pad: OutPad::new(
                ch,
                max_comp_frames(p.device_rate),
                ((PAD_FADE_MS * 1e-3 * f64::from(p.device_rate)).round() as usize).max(1),
            ),
            pad_want: 0,
            pad_since: 0,
            measure,
            swaps_done: 0,
            p,
        };
        rt.chain_seq = rt.shared.chain_seq.load(Ordering::Relaxed);
        rt.pair_gen = pair_gen;
        rt.bias_m.remember_rms_s(mem.master_bias_s);
        rt.bias_f.remember_rms_s(mem.follower_bias_s);
        rt.step_seen = rt.shared.steps.load(Ordering::Relaxed) as i64;
        // What the ring held before (the follower was away): the read
        // point starts at what comes next.
        loop {
            let mut outs: [&mut [f64]; MAX_METER_CHANNELS] = std::array::from_fn(|_| &mut [][..]);
            for (o, b) in outs.iter_mut().zip(rt.stage_in.iter_mut()) {
                *o = &mut b[..];
            }
            if rt.reader.read(&mut outs[..ch]).is_none() {
                break;
            }
        }
        // A new stream (a rate change, a reopen) plays from aligned: what
        // it needs late at this rate and period its slack shows again (muted
        // until it locks). The last stream's slack is not this one's.
        rt.controls.set_lag_ms(0.0);
        rt.status
            .slack_ms
            .store(f64::to_bits(f64::NAN), Ordering::Relaxed);
        rt.status
            .slack_low_ms
            .store(f64::to_bits(f64::NAN), Ordering::Relaxed);
        rt.status
            .device_rate
            .store(u64::from(p.device_rate), Ordering::Relaxed);
        rt.status.period.store(p.period as u64, Ordering::Relaxed);
        Ok(rt)
    }
}

impl FollowerRt {
    pub fn params(&self) -> FollowerParams {
        self.p
    }

    /// Give back the tee ring and the chain queues (the chains in a swap
    /// drop here, off the audio path).
    pub fn into_parts(self) -> (TeeReader, Option<ChainSwaps>) {
        (self.reader, self.swaps)
    }

    /// The queues new chains arrive by.
    pub fn set_swaps(&mut self, swaps: Option<ChainSwaps>) {
        self.swaps = swaps;
    }

    pub(super) fn set_playback_identity(&mut self, identity: PlaybackIdentity) {
        self.identity = identity;
        self.status.publish_playing(identity);
    }

    pub(super) fn set_worker(&mut self, worker: Option<Arc<FollowerWorker>>) {
        self.worker = worker;
    }

    /// Device frames written so far (a reading's `written`).
    pub fn written(&self) -> u64 {
        self.written
    }

    pub(super) fn measurement_device_closing(&mut self) {
        self.measure.poll();
        self.measure.output_closed();
    }

    /// The old output is closed, including its queued measurement samples.
    pub(in crate::engine::follower) fn measurement_device_closed(&mut self) {
        self.measurement_device_closing();
        if let Some(device) = self.measure.device()
            && !device.finished(false)
        {
            self.measure
                .fault(crate::engine::measure::MeasureFault::Interrupted);
            device.output_gone.store(true, Ordering::Release);
        }
    }

    pub(super) fn set_measurement_output_pair(
        &mut self,
        pair: audivane_protocol::ipc::OutputChannels,
    ) {
        self.measure.output_pair = pair;
    }

    pub(in crate::engine::follower) fn set_pcm_bits(&mut self, bits: u32) {
        self.pcm_bits = bits;
    }

    pub fn locked(&self) -> bool {
        self.locked
    }

    /// The source position (64.64, the tee's index domain) device frame
    /// `frame` carries, from the map (tests: the truth).
    pub fn source_at(&self, frame: u64) -> Option<i128> {
        self.map.source_at(frame)
    }

    /// The device's buffer was dropped and refilled from silence (an xrun):
    /// what was written before is gone, the loop sees the jump.
    pub fn xrun(&mut self) {
        self.worker_reopen_after = None;
        self.note_pcm_miss();
        self.status.xruns.fetch_add(1, Ordering::Relaxed);
        self.measure.interrupted();
        self.slack_best = f64::NAN;
        // Shut at once, before the prime renders: the device dropped what
        // it held, so what plays next is out of place until the loop has
        // placed it again (what the fifo, the chain and the pad still hold
        // is silenced too: the chain's whole tail, a convolution's ring
        // included, so nothing from before the xrun comes out of it).
        self.lp.realign();
        self.locked = false;
        self.fade.pos = 0;
        let ch = self.p.channels;
        self.fifo[..self.fifo_frames * ch].fill(0);
        self.out_mute = self.chain.tail_out_frames() + self.pad.delay() + self.p.period;
        self.hold_until = self.hold_until.max(self.rendered);
        self.bias_f.rebase();
        self.publish_audible(false);
        self.slack_low = f64::NAN;
    }

    pub(super) fn publish_audible(&self, on: bool) {
        self.status.audible.store(on, Ordering::Relaxed);
    }

    /// The stage's next output's source position (the log's domain).
    fn here(&self) -> i128 {
        self.origin + (self.stage.core().accumulator().position() >> 1) as i128
    }
}

impl FollowerRt {
    /// The chain's delay in graph frames, its compensation pad included.
    fn chain_graph(&self) -> f64 {
        self.out_graph(self.chain_out_frames())
    }

    /// The chain's delay and the pad's, device frames.
    fn chain_out_frames(&self) -> usize {
        self.chain.latency_out_frames() + self.pad.delay()
    }

    /// Device frames in graph frames.
    fn out_graph(&self, frames: usize) -> f64 {
        let r = self.p.ratio;
        frames as f64 * f64::from(r.down) / f64::from(r.up.max(1))
    }
}

impl FollowerRt {
    /// The source position at the DAC of the stage's next output (the
    /// master's formula, `TeeRt::stage_span`).
    fn out_position(&self) -> i128 {
        let s = self.stage.speed();
        let delay = (self.stage.latency_frames() - 0.5) * s + self.chain_graph() * s;
        self.here() - fixed(delay)
    }
}

impl FollowerRt {
    fn begin_render_period(&mut self, deadline: Option<Instant>, dispatch_ready: bool) {
        self.period_deadline = deadline;
        self.worker_window = deadline.filter(|_| dispatch_ready);
        self.render_period = self.render_period.wrapping_add(1);
        self.render_missed = false;
    }

    pub fn fill(&mut self, n: usize) {
        let dispatch_ready = self.worker.as_ref().is_some_and(|worker| {
            (cfg!(test) || crate::platform::rt::thread_is_realtime(0)) && worker.ready()
        });
        self.fill_period(n, dispatch_ready);
    }

    /// Prime the PCM using the admitted inline layout without a worker wait.
    pub(super) fn fill_for_prime(&mut self, n: usize) {
        self.fill_period(n, false);
    }

    /// All chunks and both sides of a swap share one deadline. Leave
    /// the last twentieth of the period for padding and the PCM write.
    fn fill_period(&mut self, n: usize, dispatch_ready: bool) {
        let ch = self.p.channels;
        let n = n.min(self.fifo.len() / ch);
        let previous = self.fifo_frames;
        self.update_idle_tail();
        if self.idle_tail_end.is_some_and(|end| self.rendered >= end) {
            self.fill_idle_zeros(n);
            return;
        }
        self.begin_render_period(
            Some(Instant::now() + Duration::from_secs_f64(period_seconds(&self.p) * 0.95)),
            dispatch_ready,
        );
        let mut guard = 0;
        while self.fifo_frames < n && guard < 64 {
            guard += 1;
            let need = n - self.fifo_frames;
            let m = if self.p.ratio.is_unity() {
                need
            } else {
                self.p.ratio.frames_in_for(self.chain_in, need)
            };
            self.stage_call(m.clamp(1, STAGE_FRAMES));
        }
        if let Some(end) = self.idle_tail_end {
            let fade = self.idle_fade_frames();
            for (frame, samples) in self.fifo[previous * ch..self.fifo_frames * ch]
                .chunks_exact_mut(ch)
                .enumerate()
            {
                let frame = self.written + (previous + frame) as u64;
                let left = end.saturating_sub(frame + 1);
                if left < fade {
                    let gain = left as f64 / fade as f64;
                    for sample in samples {
                        *sample = (f64::from(*sample) * gain).round() as i32;
                    }
                }
            }
            if self.rendered >= end {
                self.clear_idle_tail();
            }
        }
    }

    // The FIFO already contains the faded samples. Recursive filters and
    // the pad may still hold signal, even after the estimated tail.
    fn clear_idle_tail(&mut self) {
        let pos = self.chain_in;
        self.chain.reset_to(pos);
        match &mut self.swap {
            Swap::Warming {
                next,
                warmed,
                target,
                first_missed_period,
            } => {
                next.reset_to(pos);
                *target = next.cold_warm_frames(warm_ring_cap(self.p.graph_rate, self.p.ratio));
                *warmed = 0;
                *first_missed_period = None;
            }
            Swap::FadeOut { next, .. } | Swap::SerialFadeOut { next, .. } => next.reset_to(pos),
            Swap::Crossfade { old, .. } => old.reset_to(pos),
            Swap::Idle | Swap::FadeIn { .. } | Swap::SerialFadeIn(_) => {}
        }
        self.pad.clear_history();
    }

    fn idle_fade_frames(&self) -> u64 {
        ((f64::from(self.p.device_rate) * FADE_MS / 1_000.0) as u64).max(1)
    }

    fn update_idle_tail(&mut self) {
        let keep_awake = self.controls.keep_dac_awake();
        if !keep_awake && self.idle_tail_end.is_none() {
            return;
        }
        self.measure.poll();
        let measuring = self.measure.device().is_some_and(|d| !d.finished(false));
        if !keep_awake || self.master_valid || measuring {
            if self
                .idle_tail_end
                .take()
                .is_some_and(|end| self.rendered >= end)
            {
                self.lp.realign();
                self.locked = false;
                self.fade.pos = 0;
                self.starved = 0;
            }
        } else if self.idle_tail_end.is_none() {
            let tail = if self.rendered == 0 {
                0
            } else {
                let source_tail = self.fade.len + self.stage.latency_frames().ceil() as usize;
                self.p.ratio.max_frames_out(source_tail) as u64
                    + self.chain.tail_out_frames() as u64
                    + self.pad.delay() as u64
                    + self.idle_fade_frames()
            };
            self.idle_tail_end = Some(self.rendered + tail);
        }
    }

    fn fill_idle_zeros(&mut self, n: usize) {
        self.map.clear();
        self.publish_audible(false);
        self.render_missed = false;
        let ch = self.p.channels;
        if n > self.fifo_frames {
            self.fifo[self.fifo_frames * ch..n * ch].fill(0);
            self.rendered += (n - self.fifo_frames) as u64;
            self.fifo_frames = n;
        }
        self.hold_until = self.rendered;
        self.out_mute = 0;
    }

    /// The first `n` rendered frames (interleaved), for the device.
    pub fn pending(&self, n: usize) -> &[i32] {
        let n = n.min(self.fifo_frames);
        &self.fifo[..n * self.p.channels]
    }

    /// `n` rendered frames were written.
    pub fn advance(&mut self, n: usize) {
        let ch = self.p.channels;
        let n = n.min(self.fifo_frames);
        self.fifo.copy_within(n * ch..self.fifo_frames * ch, 0);
        self.fifo_frames -= n;
        self.written += n as u64;
    }
}

impl FollowerRt {
    /// One stage call of up to `m` graph frames, through the chain into
    /// the fifo.
    fn stage_call(&mut self, m: usize) {
        let ch = self.p.channels;
        let g = f64::from(self.p.graph_rate);
        if !self.started {
            // The first frames the ring gives set the read point; the
            // loop's alignment moves it to the master's.
            self.src.fill(&mut self.reader, 0);
            if self.src.seen {
                // The stage has run on silence until now (the prime, the
                // wait for the master's first frames): the ring's first
                // frame follows the source frames it has taken, so the
                // origin takes them off.
                let taken = self.want;
                self.want = self.src.base;
                self.origin = (i128::from(self.want) - i128::from(taken)) * FRAME;
                self.started = true;
            }
        }
        // A known step, once the source around it is clear; then the skip,
        // once muted, before the log: the next command's boundary is
        // counted from where the read point lands.
        let overdue = |since: u64, now: u64| now.saturating_sub(since) as f64 > DEFER_MAX_S * g;
        if self.deferred {
            let frames = self.deferred_step();
            let k = (frames + self.step_rest).round() as i64;
            // A step of the master's waits for the read point to reach
            // where the master's output jumped (shut before it, below), so
            // the follower's DAC jumps when the master's does: not earlier
            // (a follower that queues less), and a later one is shut over
            // the difference.
            // (Its trim and lateness: it plays the master's position that
            // much later, so it jumps that much earlier in the source.)
            // (Both count what is heard: the master's position as its DAC
            // carries it, the source the read point takes in, which the
            // follower's DAC plays its delay later.)
            let off = self.offset.round() as i64;
            let there = self.deferred_at.is_none_or(|p| self.want as i64 + off >= p);
            if (there && self.skip_clear(k)) || overdue(self.deferred_since, self.graph_out) {
                self.commit_step(frames);
            }
        }
        if self.fade.silent() && self.pending_skip != 0 {
            let late = self.committed.is_some_and(|c| overdue(c.4, self.graph_out));
            if late || self.skip_clear(self.pending_skip) {
                // (Past its deadline it goes now, whatever the stage does:
                // a ramp that outlasts it, a cap that keeps moving.)
                self.committed = None;
                self.apply_skip();
            } else if let Some((frames, ms, rest, k, since)) = self.committed.take() {
                // A command came within its span meanwhile: back to
                // waiting (the fade opens again), the deadline kept.
                self.pending_skip -= k;
                self.deferred_since = if self.deferred {
                    self.deferred_since.min(since)
                } else {
                    since
                };
                self.deferred = true;
                self.deferred_frames += frames;
                self.deferred_ms += ms;
                self.step_rest = rest;
            } else {
                self.apply_skip();
            }
        }
        let mut m = m;
        if let Some(k) = self.replay_log() {
            m = m.min(k);
        }
        // A restart, once muted (the log may just have asked for it).
        if self.fade.silent()
            && let Some(cmd) = self.pending_reset.take()
        {
            self.apply_reset(cmd);
            if let Some(k) = self.replay_log() {
                m = m.min(k);
            }
        }
        self.measure_lead(m);
        // ε at this call's end.
        let t_end = (self.graph_out + m as u64).saturating_sub(self.seg_start) as f64 / g;
        let (e, d) = hermite(self.seg_from, self.seg_to, self.seg_h, t_end);
        let (e, d) = self.within_range(e, d);
        self.stage.set_epsilon_target(e, d);
        let v0 = self.out_position();
        let n_src = match self.stage.plan(m) {
            Ok(n) => n,
            Err(_) => {
                // A guard (ε stays within the range, `within_range`):
                // restart the stage with ε at zero and the loop unlocked,
                // and play silence for the call. The next call plans at
                // the master's own step.
                self.status.refused_plans.fetch_add(1, Ordering::Relaxed);
                self.stage.set_follower(true);
                self.seg_from = (0.0, 0.0);
                self.seg_to = (0.0, 0.0);
                self.lp.unlock();
                // Shut at once: another render can run before the next
                // reading.
                self.locked = false;
                self.stage.reset();
                self.origin = i128::from(self.want) * FRAME;
                for c in &mut self.stage_out {
                    c[..m].fill(0.0);
                }
                self.hold_until = self.hold_until.max(self.rendered);
                self.chain_out(m, None);
                return;
            }
        };
        // The source, faded; is there enough ahead for the fade?
        // (Never the newest history the ring gave: a read point that ran
        // on ahead of the source, through a pause, finds it after its skip
        // back.)
        let keep = self.want.min(self.src.end_seen);
        self.src.fill(
            &mut self.reader,
            keep.saturating_sub(self.src.history as u64),
        );
        let known = self.src.known_end(&self.reader);
        if self.known_last > 0 && known > self.known_last {
            self.known_jump = self.known_jump.max(known - self.known_last);
        }
        self.known_last = known;
        let ahead = self.want + n_src as u64 + self.fade.len as u64;
        // Counted once the loop has aligned the read point (before, it is
        // anywhere).
        if self.lp.aligned()
            && self.master_valid
            && self.pending_skip == 0
            && !self.deferred
            && !self.lp.skip_pending()
        {
            let slack = known as f64 - ahead as f64;
            self.slack_min = self.slack_min.min(slack);
        }
        let enough = known >= ahead;
        let held = self.src.held(self.want, n_src);
        if held < n_src && self.started {
            self.status.underfeeds.fetch_add(1, Ordering::Relaxed);
        }
        if !enough {
            self.starved = (STARVED_S * g) as usize;
        }
        // (A repeat further back than the history reads silence: it stays
        // shut until the source is held again.)
        // (After a signalled xrun, not before the output's mute has run
        // out: the chain has then heard silence for its whole tail, so its
        // output fades in from zero rather than stepping where the mute
        // lifts.)
        // Shut before a step of the master's position, from the frame its
        // fade must end by: an announced alignment change, or a step that
        // waits for the read point (until it is taken).
        let off = self.offset.round() as i64;
        let step_ahead = |p: Option<i64>| p.is_some_and(|p| ahead as i64 + off >= p);
        let stepping =
            step_ahead(self.announced) || (self.deferred && step_ahead(self.deferred_at));
        let open = self.locked
            && self.master_valid
            && self.controls.enabled()
            && held == n_src
            && self.starved == 0
            && self.pending_skip == 0
            && self.pending_reset.is_none()
            && self.out_mute == 0
            && !stepping;
        self.starved = self.starved.saturating_sub(m);
        for i in 0..n_src {
            let gain = self.fade.step(open);
            let idx = self.want + i as u64;
            for (c, chan) in self.stage_in.iter_mut().enumerate().take(ch) {
                chan[i] = gain * self.src.at(c, idx);
            }
        }
        // A measurement: the file on the routed channels by source index,
        // before the stage (so the drift loop's correction applies).
        self.measure.poll();
        self.check_measurement_chain();
        let measuring = self
            .measure
            .inject_s0(self.p.graph_rate, self.p.device_rate, self.p.ratio);
        if let Some((_, s0)) = measuring {
            let k0 = self.want as i64 - s0 as i64;
            self.measure
                .inj
                .fill_planar(&mut self.stage_in, n_src, k0, open);
        }
        self.want += n_src as u64;
        {
            let mut ins: [&[f64]; MAX_METER_CHANNELS] = [&[]; MAX_METER_CHANNELS];
            for (x, s) in ins.iter_mut().zip(self.stage_in.iter()) {
                *x = &s[..n_src];
            }
            let mut outs: [&mut [f64]; MAX_METER_CHANNELS] = std::array::from_fn(|_| &mut [][..]);
            for (o, s) in outs.iter_mut().zip(self.stage_out.iter_mut()) {
                *o = &mut s[..m];
            }
            self.stage.process(&ins[..ch], &mut outs[..ch]);
        }
        // `bypass`: the routed channels go around the chain (which hears
        // silence on them), crossfaded at both ends, until the stage has
        // passed the file's last frame (its resampler's tail included).
        if self.measure.begin_tap(self.p.graph_rate) && self.p.ratio.is_unity() {
            for c in 0..ch {
                if self.measure.routed(c) {
                    self.measure.tap[c][..m].copy_from_slice(&self.stage_out[c][..m]);
                    for f in 0..m {
                        self.stage_out[c][f] *= 1.0 - self.measure.tap_weight(f);
                    }
                }
            }
            self.measure.tapped = m;
        }
        self.publish_audible(open && self.fade.open() && self.pad.open());
        self.chain_out(m, Some(v0));
    }
}

impl FollowerRt {
    /// ε (and its slope) kept where `v·(1 + ε)` stays within the stage's
    /// step range ([`Varispeed::step_range`]) over the speeds it plays
    /// until it settles (the master caps at 1.996 while followed; this
    /// guards the rest).
    fn within_range(&self, e: f64, d: f64) -> (f64, f64) {
        let st = &self.stage;
        let v = st.envelope_step().to_f64();
        // The stage's own bounds (0.499 to 2.0 and the cap's 0.2 % over).
        let (low, high) = st.step_range();
        // (A hair inside: the stage checks the steps exactly.)
        let hi = high / st.peak_until_settled().max(v) - 1.0 - 1e-9;
        let lo = low / st.target().min(v) - 1.0 + 1e-9;
        if e > hi {
            (hi.max(0.0), 0.0)
        } else if e < lo {
            (lo.min(0.0), 0.0)
        } else {
            (e, d)
        }
    }

    /// How far this call's end runs ahead of the master's stage: the
    /// master's playback state (fresh ones only) has its next output.
    fn measure_lead(&mut self, m: usize) {
        if !self.started {
            return;
        }
        let Some(st) = self.shared.state.read() else {
            return;
        };
        if st.at == self.state_at {
            return;
        }
        self.state_at = st.at;
        let end = self.here() + self.stage.step().bits() as i128 * m as i128;
        self.lead_max = self.lead_max.max((end - st.at) as f64 / FRAME as f64);
    }
}

impl FollowerRt {
    fn publish(&self, reading: Reading) {
        let s = &self.status;
        let r = Ordering::Relaxed;
        if self.locked && !self.lp.placed() {
            self.controls
                .remember_rate(self.p.device_rate, self.lp.rate_eps());
        }
        if self.bias_m.rms_known() || self.bias_f.rms_known() {
            self.controls.remember_bias(
                self.p.device_rate,
                known_rms(&self.bias_m),
                known_rms(&self.bias_f),
            );
        }
        s.set_state(if self.locked {
            FollowerState::Locked
        } else {
            FollowerState::Acquiring
        });
        s.ppm.store(f64::to_bits(self.lp.ppm()), r);
        s.phase_error
            .store(f64::to_bits(self.lp.filtered_error()), r);
        s.bandwidth.store(f64::to_bits(self.lp.bandwidth()), r);
        s.eps.store(f64::to_bits(self.stage.epsilon().0), r);
        s.gated.store(self.lp.gated(), r);
        s.slack_ms.store(f64::to_bits(self.slack_last), r);
        s.slack_low_ms.store(f64::to_bits(self.slack_low), r);
        s.slack_speed.store(
            f64::to_bits(self.loop_rate / f64::from(self.p.graph_rate)),
            r,
        );
        s.lead_ms.store(f64::to_bits(self.lead_last), r);
        let chain = self.chain.latency_out_frames();
        s.chain_graph.set(self.out_graph(chain));
        s.chain_frames.store(chain as u64, r);
        s.pad_frames.store(self.pad.delay() as u64, r);
        // The path from the read point to the DAC.
        if let (Some(f), true) = (reading.played(), self.started) {
            let lat = self
                .map
                .source_at(f)
                .map(|p| (i128::from(self.want) * FRAME - p) as f64 / FRAME as f64);
            if let Some(l) = lat {
                s.latency_ms
                    .store(f64::to_bits(l / self.loop_rate * 1e3), r);
            }
        }
    }
}
