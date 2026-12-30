//! The stage on the audio thread ([`StemsRt`]): the dry delay, the
//! exchange with the worker, the remix, misses, epochs and the toggles
//! that change the delay.
//!
//! Output: `delay_D(x) + w · Σ_k (P_k(s_k) − s_k)`
//! ([`audivane_dsp_core::stems`]). The stems for output frame `i` (source
//! index within the epoch) are the worker's frames for index `i − D`.
//!
//! **Misses.** A block needs the stems through `i − D + n + F` (`F` =
//! [`guard_frames`], the same guard the control side builds `D` with).
//! Short: the delta fades out over the frames it still holds (at most `F`,
//! which the previous block guaranteed), the block plays the delayed source
//! and the miss is counted. Once the stems lead by `F` again, the delta
//! fades back in over 20 ms ([`RECOVER_DYNAMICS_MS`] while a stem's
//! compressor plays, whose miss is a step of up to its gain reduction).
//! More than [`OVERLOAD_SHARE`] of a [`OVERLOAD_WINDOW_S`] window played
//! that way counts one overload ([`RtStatus::overloads`]): the control side
//! steps the separation up or turns the stage off. A worker that stopped
//! fades the delta out over the stems it had delivered.
//!
//! **Silent fallback.** A mix with a silent fallback (`fallback:
//! silence`) fades the whole output with the delta instead of returning
//! to the delayed source: on misses, during warm-up and once the worker
//! stopped the stage plays silence. A measurement or a retirement plays
//! the source again (the change ramps over 20 ms). A stage at delay 0 (off,
//! an unsupported rate) passes the source unchanged.
//!
//! **Epochs.** A stream start, a rate change, a gap (blocks the stage did
//! not see), a full input ring or a model swap starts a new epoch: the
//! worker drops its state, stale stems are skipped, the mixer's sections
//! (filters and compressors) start from rest, and the delta stays out for
//! [`WARMUP_MS`] of new stems before it fades in. A compressor's gain
//! reduction holds over a miss within an epoch.
//!
//! **Delay changes** (enable, disable, a model with another delay, one
//! more quantum of worker time, a larger block) while music plays: the output fades out
//! over [`STAGE_FADE_MS`] and switches delay. The output carries on from
//! the source index it left off at: a longer delay holds silence for the
//! difference (a dip, so nothing repeats, also when it changes again
//! during the dip or while paused) and at least until it has history; a
//! shorter one skips ahead. Then the output fades in. Idle, or with only
//! quiet audio around both delays, the switch is immediate. A measurement
//! that arms during the fade out reverses it. A stage being retired while
//! the processor does not run it (Direct, DSP off) retires at once.
//! A stage being retired switches to delay 0 (the input unchanged, bit
//! for bit) and then reports [`StemsRt::retired`]. A new stream (a reset,
//! a rate change) holds silence until the delay has history and fades in.
//!
//! **Measurement.** While [`StemsRt::set_neutral`] is on, the delta fades
//! out (the output is the delayed source, bit for bit, once it has) and
//! delay switches wait, so `D` stays what the measurement armed with.
//!
//! **Block sizes.** `D` follows the blocks ([`DelayTable::follow`]): the
//! first block the stage sees at a rate (or after the configured quantum
//! changed) sets the quantum `Q`, down or up from the configured one, and
//! any later block above `Q` grows it; both round up to [`FOLLOW_STEP`].
//! `Q` holds across stream starts at the same rate (a resume keeps it, so
//! varispeed's jitter grows it once per stage and rate, not per resume).
//! The largest block and `Q` are published ([`RtStatus::blocks`],
//! [`RtStatus::quantum`]). A block larger than the stage's scratch passes
//! through unchanged, counts as a miss and restarts the history (the
//! engine's blocks never get there: the tee takes the same limit).
//!
//! Nothing here allocates, frees or blocks after construction; retired
//! links go back through a queue.

use crate::worker::{InMsg, OutChunk, RtEnds};
use audivane_dsp_core::stems::{DryDelay, MixTarget, Ramp, STEM_CHANNELS, StemMixer, ms_frames};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};

/// Toggle fades.
pub const STAGE_FADE_MS: f64 = 5.0;
/// The stems' lead a block requires past its end, which is also how long
/// the delta fades out over at a miss ([`guard_frames`]). Short enough to
/// cost little delay, long enough for a click-free fade of the delta.
pub const MISS_GUARD_MS: f64 = 2.0;
/// A grown quantum is rounded up to a multiple of this (source frames).
pub const FOLLOW_STEP: u32 = 32;
/// The fade back in after a miss while a stem's compressor plays.
pub const RECOVER_DYNAMICS_MS: f64 = 50.0;
/// New stems after an epoch start before the delta plays.
pub const WARMUP_MS: f64 = 500.0;
pub const OVERLOAD_WINDOW_S: f64 = 10.0;
pub const OVERLOAD_SHARE: f64 = 0.05;
/// History at or below this is quiet: a delay switch needs no fade.
pub const QUIET_LEVEL: f32 = 1e-4;
/// Most rates a delay table holds.
pub const MAX_RATES: usize = 8;
/// The longest delay a stage holds (1 s at 192 kHz): a table with longer
/// entries is clamped (the delay reported is the delay played).
pub const MAX_DELAY_FRAMES: usize = 192_000;

/// The miss guard `F` at `rate`, source frames: the one value both the
/// delay (`audivane_stems::host`) and the stage's miss check use.
pub fn guard_frames(rate: u32) -> usize {
    ms_frames(MISS_GUARD_MS, f64::from(rate.max(8000))) as usize
}

/// The stage's delay `D = Q + W + rest` for quantum `quantum`, with
/// `wait` extra quanta of worker time (`W = wait · Q`) and `rest` the
/// model's lag, the miss guard and any post-separation latency.
pub fn stage_delay(quantum: usize, wait: usize, rest: usize) -> usize {
    (1 + wait) * quantum + rest
}

/// The quantum after a block of `n` frames with `q` so far (`0`: no block
/// yet): the first block sets it, a larger one grows it, both rounded up
/// to [`FOLLOW_STEP`].
pub fn follow_quantum(q: u32, n: u32) -> u32 {
    if q == 0 || n > q {
        n.div_ceil(FOLLOW_STEP) * FOLLOW_STEP
    } else {
        q
    }
}

/// One source rate's delay ([`stage_delay`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RateDelay {
    pub rate: u32,
    /// The configured quantum, assumed until the first block at this rate, source frames.
    pub quantum: u32,
    /// `lag + F + post`, source frames.
    pub rest: u32,
}

/// The stage's delay per source rate (a rate not listed is not supported
/// and passes through).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DelayTable {
    pub rates: [RateDelay; MAX_RATES],
    /// Extra quanta of worker time (0, or 1 after the runtime guard's last
    /// step).
    pub wait: u32,
    /// `Q` follows the stream's blocks ([`follow_quantum`]); otherwise it
    /// is the entry's quantum.
    pub follow: bool,
}

impl DelayTable {
    /// A fixed delay `d` at `rate` (no block following).
    pub fn fixed(rate: u32, d: usize) -> DelayTable {
        let mut t = DelayTable::default();
        t.rates[0] = RateDelay {
            rate,
            quantum: 0,
            rest: d as u32,
        };
        t
    }

    pub fn entry(&self, rate: u32) -> Option<RateDelay> {
        self.rates
            .iter()
            .copied()
            .find(|e| e.rate == rate && rate != 0)
    }

    /// The quantum `D` is built on at `rate` with `followed` the
    /// quantum so far (`0`: no block yet).
    pub fn quantum(&self, rate: u32, followed: u32) -> u32 {
        match self.entry(rate) {
            Some(_) if self.follow && followed > 0 => followed,
            Some(e) => e.quantum,
            None => 0,
        }
    }

    /// The delay at `rate` with `followed` the quantum from the blocks so far.
    pub fn get(&self, rate: u32, followed: u32) -> usize {
        self.entry(rate).map_or(0, |e| {
            stage_delay(
                self.quantum(rate, followed) as usize,
                self.wait as usize,
                e.rest as usize,
            )
        })
    }
}

/// Control side → audio thread. Unboxed: the audio thread drops what it
/// takes, and a box would free there.
#[allow(clippy::large_enum_variant)]
pub enum RtMsg {
    /// The mix, designed at `rate`.
    Mix {
        target: MixTarget,
        rate: u32,
    },
    Delays(DelayTable),
    /// Replace the worker (model, layout, precision or thread change).
    Swap(Box<RtEnds>),
    /// Switch to delay 0 and report retired.
    Retire,
}

/// The stage's state for status.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum RtState {
    Idle = 0,
    Warming = 1,
    Active = 2,
    Fallback = 3,
    /// The worker stopped.
    Error = 4,
}

impl RtState {
    pub fn from_u8(v: u8) -> RtState {
        match v {
            1 => RtState::Warming,
            2 => RtState::Active,
            3 => RtState::Fallback,
            4 => RtState::Error,
            _ => RtState::Idle,
        }
    }
}

/// What the audio thread publishes.
#[derive(Default)]
pub struct RtStatus {
    pub state: AtomicU8,
    /// The delay playing now, frames.
    pub delay: AtomicU32,
    pub rate: AtomicU32,
    pub misses: AtomicU64,
    /// Frames played dry after misses.
    pub fallback_frames: AtomicU64,
    /// Overload windows: more than [`OVERLOAD_SHARE`] of a
    /// [`OVERLOAD_WINDOW_S`] window played without stems.
    pub overloads: AtomicU64,
    pub resets: AtomicU64,
    /// Peak output since the control side last took it (`f32` bits).
    pub peak: AtomicU32,
    /// Each stem's largest gain reduction since the control side last took
    /// it, dB as `f32` bits plus one (`0`: no compressor played).
    pub gain_reduction: [AtomicU32; audivane_dsp_core::stems::MAX_STEMS],
    /// The rate the mixer needs a design for (`0`: none).
    pub mix_wanted: AtomicU32,
    pub retired: AtomicBool,
    /// Links swapped in.
    pub swaps: AtomicU64,
    /// Mixes asked for (with [`Self::mix_wanted`]): a new mixer after a
    /// swap or a rate change.
    pub mix_requests: AtomicU32,
    /// The stream count (high 32 bits) and the largest block of the
    /// current stream (low 32 bits, source frames; `0`: none yet). A
    /// stream starts at a reset, a rate change or a start after idle.
    pub blocks: AtomicU64,
    /// The quantum `D` is built on now, source frames
    /// ([`DelayTable::quantum`]).
    pub quantum: AtomicU32,
}

impl RtStatus {
    pub fn take_peak(&self) -> f32 {
        f32::from_bits(self.peak.swap(0, Ordering::AcqRel))
    }

    /// Each stem's largest gain reduction since the last call, dB (`None`:
    /// no compressor played on it).
    pub fn take_gain_reduction(&self) -> [Option<f32>; audivane_dsp_core::stems::MAX_STEMS] {
        std::array::from_fn(|k| {
            let v = self.gain_reduction[k].swap(0, Ordering::AcqRel);
            (v != 0).then(|| f32::from_bits(v - 1))
        })
    }

    /// The stream count and its largest block so far ([`Self::blocks`]).
    pub fn blocks(&self) -> (u32, u32) {
        let v = self.blocks.load(Ordering::Acquire);
        ((v >> 32) as u32, v as u32)
    }
}

#[derive(Clone, Copy, Debug)]
enum Phase {
    Play,
    /// Output fading out before a delay switch.
    FadeOut,
    /// Silence until the source index reaches `until`.
    Hold {
        until: u64,
    },
    FadeIn,
}

pub struct StemsRt {
    link: Option<Box<RtEnds>>,
    ctl: rtrb::Consumer<RtMsg>,
    retire: rtrb::Producer<Box<RtEnds>>,
    status: Arc<RtStatus>,
    delay: DryDelay,
    mixer: StemMixer,
    table: DelayTable,
    rate: u32,
    mix_rate: u32,
    d_cur: usize,
    d_target: usize,
    phase: Phase,
    gain: Ramp,
    fade_frames: u32,
    guard: usize,
    /// [`RECOVER_DYNAMICS_MS`], frames.
    recover_dynamics: u32,
    warmup: usize,
    epoch: u32,
    /// Source frames the stage has taken (never reset).
    idx: u64,
    /// The source index of the epoch's first frame sent to the worker
    /// (`None`: none sent yet). Stem index `j` of the epoch is source
    /// index `base + j`.
    epoch_base: Option<u64>,
    /// First source index with delay-line history.
    hist_start: u64,
    /// Stem indices (in the epoch) from this one on count (warm-up).
    warm_from: u64,
    reset_pending: bool,
    head: Option<OutChunk>,
    head_used: u32,
    retiring: bool,
    pending_swap: Option<Box<RtEnds>>,
    streaming: bool,
    gap: bool,
    /// A measurement runs: the stems stay out (the delay stays).
    neutral: bool,
    window_frames: u64,
    window_fallback: u64,
    scratch: Vec<f32>,
    out: Vec<f32>,
    max_frames: usize,
    /// The stream count and its largest block ([`RtStatus::blocks`]).
    stream: u32,
    block_max: u32,
    /// The quantum from the blocks at this rate ([`follow_quantum`]; `0`:
    /// no block yet). Kept across stream starts; reset by a rate change or
    /// a change of the configured quantum.
    followed: u32,
    /// Links the retired-links queue had no room for.
    stranded: [Option<Box<RtEnds>>; 2],
}

impl StemsRt {
    /// A stage that starts at delay 0 and heads for `table`'s delay at the
    /// running rate. `max_frames`: the largest block. Built off the audio
    /// thread.
    pub fn new(
        link: Box<RtEnds>,
        table: DelayTable,
        ctl: rtrb::Consumer<RtMsg>,
        retire: rtrb::Producer<Box<RtEnds>>,
        status: Arc<RtStatus>,
        max_frames: usize,
        rate: u32,
    ) -> StemsRt {
        let (stems, slots) = (link.stems, link.slots);
        let r = f64::from(rate.max(8000));
        StemsRt {
            link: Some(link),
            ctl,
            retire,
            status,
            delay: DryDelay::new(MAX_DELAY_FRAMES, STEM_CHANNELS),
            mixer: StemMixer::with_slots(stems, slots, r),
            table,
            rate,
            mix_rate: 0,
            d_cur: 0,
            d_target: table.get(rate, 0).min(MAX_DELAY_FRAMES),
            phase: Phase::Play,
            gain: Ramp::at(1.0),
            fade_frames: ms_frames(STAGE_FADE_MS, r),
            guard: guard_frames(rate),
            recover_dynamics: ms_frames(RECOVER_DYNAMICS_MS, r),
            warmup: ms_frames(WARMUP_MS, r) as usize,
            epoch: 0,
            idx: 0,
            epoch_base: None,
            hist_start: 0,
            warm_from: 0,
            reset_pending: true,
            head: None,
            head_used: 0,
            retiring: false,
            pending_swap: None,
            streaming: false,
            gap: false,
            neutral: false,
            window_frames: 0,
            window_fallback: 0,
            scratch: vec![0.0; max_frames * audivane_dsp_core::stems::MAX_SLOTS * STEM_CHANNELS],
            out: vec![0.0; max_frames * STEM_CHANNELS],
            max_frames,
            stream: 0,
            block_max: 0,
            followed: 0,
            stranded: [None, None],
        }
    }

    /// The delay playing now (source frames): it counts in the latency and
    /// the clock delay.
    pub fn delay_frames(&self) -> usize {
        self.d_cur
    }

    /// The most the delay can be before the next switch completes.
    pub fn max_delay_frames(&self) -> usize {
        self.d_cur.max(self.d_target)
    }

    /// Retired: at delay 0 and settled; the slot can hand it back.
    pub fn retired(&self) -> bool {
        self.retiring && self.d_cur == 0 && matches!(self.phase, Phase::Play)
    }

    /// Take the worker link out (when handing a retired stage back).
    pub fn take_link(&mut self) -> Option<Box<RtEnds>> {
        self.link.take()
    }

    fn failed(&self) -> bool {
        self.link
            .as_ref()
            .is_none_or(|l| l.shared.failed.load(Ordering::Acquire))
    }

    /// Control messages and stream state (the processor's poll, before
    /// blocks). `streaming`: the device plays.
    pub fn poll(&mut self, streaming: bool) {
        self.return_stranded();
        while let Ok(msg) = self.ctl.pop() {
            match msg {
                RtMsg::Mix { target, rate } => {
                    if rate == self.rate {
                        self.mixer.set_target(&target);
                        self.mix_rate = rate;
                        self.status.mix_wanted.store(0, Ordering::Release);
                    }
                }
                RtMsg::Delays(t) => {
                    // Another configured quantum: the next block sets `Q`
                    // afresh (a guard step keeps it).
                    let was = self.table.entry(self.rate).map(|e| e.quantum);
                    if t.entry(self.rate).map(|e| e.quantum) != was {
                        self.followed = 0;
                    }
                    self.table = t;
                    if !self.retiring {
                        self.retarget(self.planned());
                    }
                }
                RtMsg::Swap(link) => {
                    if let Some(old) = self.pending_swap.replace(link) {
                        self.hand_back(old);
                    }
                    self.mixer.fade_wet(false, self.mixer.ramp_frames());
                }
                RtMsg::Retire => {
                    self.retiring = true;
                    self.retarget(0);
                }
            }
        }
        if streaming && !self.streaming {
            // A stream start after idle: the worker's state is stale.
            self.new_epoch();
            self.new_stream();
        }
        self.streaming = streaming;
        if !streaming {
            self.settle_now();
        }
        self.publish();
    }

    /// Keep the stems out (a measurement): the delta fades out and delay
    /// switches wait until it ends.
    pub fn set_neutral(&mut self, on: bool) {
        self.neutral = on;
    }

    /// Blocks the stage did not see (Direct, DSP off, a non-stereo source):
    /// its history no longer continues. A stage on its way out is not heard
    /// here, so it retires at once.
    pub fn note_gap(&mut self) {
        self.gap = true;
        if self.retiring {
            self.d_target = 0;
            self.settle_now();
        }
    }

    /// Whatever plays now is replaced by a new stream (the driver's own
    /// fade covers it): clear the history, restart the separation.
    pub fn reset(&mut self) {
        self.delay.clear();
        self.hist_start = self.idx;
        self.settle_now();
        self.new_epoch();
        self.new_stream();
    }

    /// A new stream: block sizes count afresh (the quantum learned at this
    /// rate stays).
    fn new_stream(&mut self) {
        self.stream = self.stream.wrapping_add(1);
        self.block_max = 0;
        self.publish_blocks();
    }

    /// The delay the table asks for at the running rate and quantum.
    fn planned(&self) -> usize {
        self.table.get(self.rate, self.followed)
    }

    /// Note a block of `n` frames (`fits`: within the scratch). A block
    /// the quantum grows for retargets the delay.
    fn note_block(&mut self, n: usize, fits: bool) {
        let n = n.min(u32::MAX as usize) as u32;
        if n > self.block_max {
            self.block_max = n;
            self.publish_blocks();
        }
        if fits {
            let q = follow_quantum(self.followed, n);
            if q != self.followed {
                self.followed = q;
                if !self.retiring {
                    self.retarget(self.planned());
                }
            }
        }
    }

    fn publish_blocks(&self) {
        let v = (u64::from(self.stream) << 32) | u64::from(self.block_max);
        self.status.blocks.store(v, Ordering::Release);
    }

    /// The new mixer needs a design at `rate`.
    fn ask_mix(&self, rate: u32) {
        self.status.mix_wanted.store(rate, Ordering::Release);
        self.status.mix_requests.fetch_add(1, Ordering::AcqRel);
    }

    /// Return a link to the control side. The control side keeps the queue
    /// large enough; a link that does not fit waits here (never dropped on
    /// the audio thread) and goes out on a later poll.
    fn hand_back(&mut self, link: Box<RtEnds>) {
        if let Err(rtrb::PushError::Full(link)) = self.retire.push(link) {
            match self.stranded.iter_mut().find(|s| s.is_none()) {
                Some(slot) => *slot = Some(link),
                // Unreachable with the control side's bound: leak rather
                // than free here.
                None => std::mem::forget(link),
            }
        }
    }

    fn return_stranded(&mut self) {
        for slot in &mut self.stranded {
            if let Some(link) = slot.take()
                && let Err(rtrb::PushError::Full(link)) = self.retire.push(link)
            {
                *slot = Some(link);
                return;
            }
        }
    }

    fn retarget(&mut self, d: usize) {
        let d = d.min(MAX_DELAY_FRAMES);
        if d == self.d_target {
            return;
        }
        self.d_target = d;
    }

    /// Finish any switch now (nothing audible is playing): play, or hold
    /// silence until the source reaches where the output left off (a
    /// longer delay set while paused does not repeat audio) and the delay
    /// has history, then fade in.
    fn settle_now(&mut self) {
        let src = self.resume_at();
        if self.d_cur != self.d_target {
            self.mixer.cut_wet();
        }
        self.d_cur = self.d_target;
        self.phase = Phase::Play;
        self.gain = Ramp::at(1.0);
        // Nothing audible plays.
        self.mixer.settle_floor();
        self.hold_until(src + self.d_cur as u64);
    }

    /// The source index the output carries on from: where a hold resumes,
    /// or what plays now.
    fn resume_at(&self) -> u64 {
        let d = self.d_cur as u64;
        match self.phase {
            Phase::Hold { until } => until.saturating_sub(d),
            _ => self.idx.saturating_sub(d),
        }
    }

    fn new_epoch(&mut self) {
        self.epoch = self.epoch.wrapping_add(1) & 0xff_ffff;
        self.epoch_base = None;
        self.warm_from = self.warmup as u64;
        self.reset_pending = true;
        self.restart_window();
        self.mixer.cut_wet();
        self.mixer.reset();
        self.status.resets.fetch_add(1, Ordering::Relaxed);
        if let Some(l) = &self.link {
            l.shared.epoch.store(self.epoch, Ordering::Release);
        }
    }

    fn post_reset(&mut self) {
        if !self.reset_pending {
            return;
        }
        if let Some(l) = &mut self.link
            && l.in_ctl
                .push(InMsg::Reset {
                    epoch: self.epoch,
                    rate: self.rate,
                })
                .is_ok()
        {
            self.reset_pending = false;
            l.thread.unpark();
        }
    }

    fn start_swap(&mut self) {
        if let Some(new) = self.pending_swap.take() {
            if let Some(old) = self.link.replace(new) {
                self.hand_back(old);
            }
            let (stems, slots) = self.link.as_ref().map_or((0, 0), |l| (l.stems, l.slots));
            let mut mixer = StemMixer::with_slots(stems, slots, f64::from(self.rate.max(8000)));
            mixer.carry_fallback(&self.mixer);
            self.mixer = mixer;
            self.mix_rate = 0;
            self.ask_mix(self.rate);
            self.head = None;
            self.head_used = 0;
            self.status.swaps.fetch_add(1, Ordering::Relaxed);
            // The new worker starts from its own epoch.
            self.new_epoch();
        }
    }

    /// Run a block (interleaved stereo source frames at `rate`): the
    /// output, the same length.
    pub fn process<'a>(&'a mut self, input: &'a [f32], rate: u32) -> &'a [f32] {
        let n = input.len() / STEM_CHANNELS;
        if n > self.max_frames {
            // Larger than the scratch: the block passes unchanged (no
            // delay), counts as a miss, and the history restarts.
            self.note_block(n, false);
            self.status.misses.fetch_add(1, Ordering::Relaxed);
            self.gap = true;
            self.publish();
            return input;
        }
        if rate != self.rate {
            self.rate = rate;
            let r = f64::from(rate.max(8000));
            self.fade_frames = ms_frames(STAGE_FADE_MS, r);
            self.guard = guard_frames(rate);
            self.recover_dynamics = ms_frames(RECOVER_DYNAMICS_MS, r);
            self.warmup = ms_frames(WARMUP_MS, r) as usize;
            let mut mixer = StemMixer::with_slots(self.mixer.stems(), self.mixer.slots(), r);
            mixer.carry_fallback(&self.mixer);
            self.mixer = mixer;
            self.mix_rate = 0;
            self.ask_mix(rate);
            // A rate change is a reopen: the history restarts, and the
            // first block at the new rate sets the quantum.
            self.followed = 0;
            if !self.retiring {
                self.d_target = self.planned().min(MAX_DELAY_FRAMES);
            }
            self.delay.clear();
            self.hist_start = self.idx;
            self.settle_now();
            self.new_epoch();
            self.new_stream();
        }
        self.note_block(n, true);
        if self.gap {
            self.gap = false;
            // Stale history: fade in on new history at the same delay.
            self.delay.clear();
            self.hist_start = self.idx;
            self.new_epoch();
            if self.d_cur > 0 {
                self.phase = Phase::Hold {
                    until: self.idx + self.d_cur as u64,
                };
                self.gain = Ramp::at(0.0);
            }
        }
        if self.pending_swap.is_some() && self.mixer.wet() == 0.0 {
            self.start_swap();
        }
        self.post_reset();
        self.mixer.set_force_dry(self.neutral || self.retiring);
        self.feed(&input[..n * STEM_CHANNELS]);
        if self.neutral && matches!(self.phase, Phase::FadeOut) {
            // A measurement armed during a switch's fade out: back to the
            // delay it armed with; the switch waits until it ends.
            self.phase = Phase::FadeIn;
            self.gain.set(1.0, self.fade_frames);
        }
        // A switch is due (not while a measurement runs): at once while
        // silent or quiet, otherwise after a fade out.
        if self.d_cur != self.d_target && !self.neutral {
            match self.phase {
                Phase::Hold { .. } => self.switch_delay(),
                Phase::Play if !self.streaming || self.quiet_for_switch() => self.switch_delay(),
                Phase::Play => {
                    self.phase = Phase::FadeOut;
                    self.gain.set(0.0, self.fade_frames);
                    self.mixer.fade_wet(false, self.fade_frames);
                }
                Phase::FadeOut | Phase::FadeIn => {}
            }
        }
        let mut done = 0;
        while done < n {
            let m = self.segment(n - done);
            self.run_segment(input, done, m);
            done += m;
        }
        self.publish();
        &self.out[..n * STEM_CHANNELS]
    }

    /// Nothing audible plays around the current or the new delay: the
    /// last frames played and the first the new delay plays (a new stage's
    /// first block follows the unprocessed source, which it has not seen).
    fn quiet_for_switch(&self) -> bool {
        if self.d_cur == 0 && self.idx == self.hist_start {
            return false;
        }
        let span = self.d_cur.max(self.d_target) + self.fade_frames as usize;
        self.delay.quiet(span, QUIET_LEVEL)
    }

    /// Switch to the target delay (the output is silent or quiet): the
    /// output carries on from the source index it left off at (a hold's
    /// resume point), so a longer delay holds silence for the difference
    /// and a shorter one skips ahead.
    fn switch_delay(&mut self) {
        let src = self.resume_at();
        self.d_cur = self.d_target;
        self.restart_window();
        self.mixer.cut_wet();
        self.hold_until(src + self.d_cur as u64);
    }

    /// Silence until source index `until` and until the delay has history.
    fn hold_until(&mut self, until: u64) {
        let until = until.max(self.hist_start + self.d_cur as u64);
        if until > self.idx {
            self.phase = Phase::Hold { until };
            self.gain = Ramp::at(0.0);
        } else if self.gain.value() < 1.0 {
            self.phase = Phase::FadeIn;
            self.gain.set(1.0, self.fade_frames);
        } else {
            self.phase = Phase::Play;
        }
    }

    /// Frames until the next phase event, at most `left`.
    fn segment(&self, left: usize) -> usize {
        match self.phase {
            Phase::Play => left,
            Phase::FadeOut | Phase::FadeIn => left.min(self.gain.left() as usize).max(1),
            Phase::Hold { until } => (until.saturating_sub(self.idx) as usize).clamp(1, left),
        }
    }

    fn run_segment(&mut self, input: &[f32], at: usize, m: usize) {
        let r = at * STEM_CHANNELS..(at + m) * STEM_CHANNELS;
        let d = self.d_cur;
        self.delay
            .process(&input[r.clone()], &mut self.out[r.clone()], d);
        match self.phase {
            Phase::Play => {
                if d > 0 {
                    self.remix(at, m);
                } else {
                    self.mixer.cut_wet();
                }
            }
            Phase::Hold { until } => {
                self.out[r].fill(0.0);
                // Silent: a fallback change needs no ramp.
                self.mixer.settle_floor();
                if self.idx + m as u64 >= until {
                    self.phase = Phase::FadeIn;
                    self.gain.set(1.0, self.fade_frames);
                }
            }
            Phase::FadeOut | Phase::FadeIn => {
                let fading_out = matches!(self.phase, Phase::FadeOut);
                if d > 0 && (fading_out || self.mixer.wet() > 0.0) {
                    // The remix fades with the output (no step to dry),
                    // also when a measurement reversed a fade out while
                    // the wet weight was still on its way down.
                    self.remix(at, m);
                } else if d > 0 && !self.mixer.floor_dry() {
                    // Fading in without stems: a silent fallback stays
                    // silent.
                    self.mixer.process(&mut self.out[r.clone()], &[], 0);
                }
                for f in self.out[r].as_chunks_mut::<STEM_CHANNELS>().0 {
                    let g = self.gain.step() as f32;
                    f[0] *= g;
                    f[1] *= g;
                }
                if self.gain.settled() {
                    if fading_out {
                        self.idx += m as u64;
                        self.switch_delay();
                        return;
                    }
                    self.phase = Phase::Play;
                }
            }
        }
        self.idx += m as u64;
    }

    /// Send the source frames to the worker.
    fn feed(&mut self, frames: &[f32]) {
        let n = frames.len() / STEM_CHANNELS;
        if n == 0 || self.reset_pending || self.failed() {
            return;
        }
        let Some(l) = &mut self.link else { return };
        if l.in_samples.slots() < frames.len() || l.in_ctl.slots() == 0 {
            // The worker is far behind: start over.
            self.new_epoch();
            return;
        }
        if let Ok(mut w) = l.in_samples.write_chunk_uninit(frames.len()) {
            let (a, b) = w.as_mut_slices();
            let (fa, fb) = frames.split_at(a.len());
            for (d, s) in a.iter_mut().zip(fa) {
                d.write(*s);
            }
            for (d, s) in b.iter_mut().zip(fb) {
                d.write(*s);
            }
            // SAFETY: every slot of the chunk was written above.
            unsafe { w.commit_all() };
            let _ = l.in_ctl.push(InMsg::Frames {
                frames: n as u32,
                epoch: self.epoch,
            });
            l.thread.unpark();
            if self.epoch_base.is_none() {
                self.epoch_base = Some(self.idx);
            }
        }
    }

    /// Remix `m` output frames from `at` (Play): fetch the stems, handle a
    /// miss or a recovery, run the mixer.
    fn remix(&mut self, at: usize, m: usize) {
        let d = self.d_cur as u64;
        let r = at * STEM_CHANNELS..(at + m) * STEM_CHANNELS;
        let Some(s0) = self
            .epoch_base
            .and_then(|base| self.idx.checked_sub(d)?.checked_sub(base))
        else {
            // Before the epoch's first stems.
            self.mixer.cut_wet();
            self.mixer.process(&mut self.out[r], &self.scratch[..0], 0);
            return;
        };
        // Stems a stopped worker delivered still carry the fade out.
        let have = self.contiguous_from(s0);
        let want_wet = !self.neutral
            && !self.retiring
            && matches!(self.phase, Phase::Play)
            && !self.failed()
            && self.pending_swap.is_none()
            && s0 >= self.warm_from
            && self.mix_rate == self.rate;
        let dynamics = self.mixer.has_dynamics();
        let guard = self.guard;
        let wet_on = self.mixer.wet_target() > 0.0;
        if wet_on {
            if !want_wet {
                self.mixer.fade_wet(false, (have.min(guard) as u32).max(1));
            } else if have < m + guard {
                self.status.misses.fetch_add(1, Ordering::Relaxed);
                self.mixer.fade_wet(false, (have.min(guard) as u32).max(1));
            }
        } else if want_wet && have >= m + guard && self.mixer.wet() == 0.0 {
            let frames = if dynamics {
                self.recover_dynamics
            } else {
                self.mixer.ramp_frames()
            };
            self.mixer.fade_wet(true, frames);
        }
        if want_wet && self.mixer.wet_target() == 0.0 {
            self.status
                .fallback_frames
                .fetch_add(m as u64, Ordering::Relaxed);
            self.window_fallback += m as u64;
        }
        self.window_frames += m as u64;
        let window = (OVERLOAD_WINDOW_S * f64::from(self.rate)) as u64;
        if self.window_frames >= window {
            if self.window_fallback as f64 > OVERLOAD_SHARE * self.window_frames as f64 {
                self.status.overloads.fetch_add(1, Ordering::AcqRel);
            }
            self.restart_window();
        }
        let got = self.fetch(s0, m.min(have));
        let k = self.mixer.slots() * STEM_CHANNELS;
        self.mixer
            .process(&mut self.out[r], &self.scratch[..got * k], got);
    }

    /// A new overload window (an epoch or a delay switch starts one, so a
    /// step the control side took is judged on its own).
    fn restart_window(&mut self) {
        self.window_frames = 0;
        self.window_fallback = 0;
    }

    /// Stem frames available without a hole from index `from` (this
    /// epoch's chunks, the head and those queued behind it, read in place).
    /// The worker drops output when its ring is full and its index moves
    /// on, so the end it publishes does not prove the frames before it are
    /// all there: a hole ends the run here, and the block takes the miss
    /// fade before it.
    fn contiguous_from(&mut self, from: u64) -> usize {
        let epoch = self.epoch;
        let head = self.head.map(|c| (c, self.head_used));
        let Some(l) = self.link.as_deref_mut() else {
            return 0;
        };
        let mut end: Option<u64> = None;
        let mut take = |c: OutChunk, used: u32| -> bool {
            if c.epoch != epoch {
                return true;
            }
            let start = c.start + u64::from(used);
            let stop = c.start + u64::from(c.frames);
            if stop <= from {
                return true;
            }
            let reach = end.unwrap_or(from);
            if start > reach {
                return false;
            }
            end = Some(reach.max(stop));
            true
        };
        if let Some((c, used)) = head
            && !take(c, used)
        {
            return 0;
        }
        let queued = l.out_ctl.slots();
        if let Ok(chunk) = l.out_ctl.read_chunk(queued) {
            let (a, b) = chunk.as_slices();
            for c in a.iter().chain(b) {
                if !take(*c, 0) {
                    break;
                }
            }
            // Not committed: the chunks stay queued for `fetch`.
        }
        end.map_or(0, |e| (e - from) as usize)
    }

    /// Copy the stems for indices `from..from + m` into the scratch,
    /// dropping older and other-epoch frames: the frames copied (fewer if
    /// some are missing).
    fn fetch(&mut self, from: u64, m: usize) -> usize {
        let Some(l) = self.link.as_deref_mut() else {
            return 0;
        };
        let stride = l.slots * STEM_CHANNELS;
        let mut got = 0;
        loop {
            if self.head.is_none() {
                match l.out_ctl.pop() {
                    Ok(c) => {
                        self.head = Some(c);
                        self.head_used = 0;
                    }
                    Err(_) => break,
                }
            }
            let Some(c) = self.head else { break };
            let left = (c.frames - self.head_used) as usize;
            let pos = c.start + u64::from(self.head_used);
            let want = from + got as u64;
            let skip = if c.epoch != self.epoch {
                left
            } else if pos < want {
                ((want - pos) as usize).min(left)
            } else {
                0
            };
            if skip > 0 {
                let _ = l
                    .out_samples
                    .read_chunk(skip * stride)
                    .map(|ch| ch.commit_all());
                self.head_used += skip as u32;
            } else if pos > want || got == m {
                // A gap in the worker's output, or done.
                break;
            } else {
                let take = left.min(m - got);
                if let Ok(ch) = l.out_samples.read_chunk(take * stride) {
                    let (a, b) = ch.as_slices();
                    let dst = &mut self.scratch[got * stride..(got + take) * stride];
                    dst[..a.len()].copy_from_slice(a);
                    dst[a.len()..].copy_from_slice(b);
                    ch.commit_all();
                    got += take;
                    self.head_used += take as u32;
                } else {
                    break;
                }
            }
            if self.head_used as usize >= self.head.map_or(0, |c| c.frames as usize) {
                self.head = None;
            }
        }
        got
    }

    fn publish(&mut self) {
        let s = &self.status;
        let state = if self.failed() {
            RtState::Error
        } else if self.d_cur == 0 || self.retiring {
            RtState::Idle
        } else if self.mixer.wet() > 0.0 {
            RtState::Active
        } else if self
            .epoch_base
            .is_none_or(|b| self.idx < b + self.d_cur as u64 + self.warm_from)
            || self.pending_swap.is_some()
        {
            RtState::Warming
        } else {
            RtState::Fallback
        };
        s.state.store(state as u8, Ordering::Relaxed);
        s.delay.store(self.d_cur as u32, Ordering::Relaxed);
        s.quantum.store(
            self.table.quantum(self.rate, self.followed),
            Ordering::Relaxed,
        );
        s.rate.store(self.rate, Ordering::Relaxed);
        s.retired.store(self.retired(), Ordering::Release);
        let p = self.mixer.take_peak();
        // Non-negative floats order like their bits.
        s.peak.fetch_max(p.to_bits(), Ordering::AcqRel);
        for (slot, gr) in s
            .gain_reduction
            .iter()
            .zip(self.mixer.take_gain_reduction())
        {
            if let Some(gr) = gr {
                slot.fetch_max(gr.max(0.0).to_bits() + 1, Ordering::AcqRel);
            }
        }
    }
}
