//! The RT side of the tee: the processor's slot, its commands and the
//! handles followers read.

use super::align::{ALIGN_FADE_MS, AlignDelay};
use super::command::{CommandLog, PlaybackState, PlaybackStateSlot, VsCommand};
use super::limits::{
    MAX_ALIGN_MS, MAX_LEAD_MS, QUIET_MARGIN_MS, max_align_frames, max_comp_frames, ms_frames,
};
use super::position::{
    MasterPoint, MasterPositionSlot, STEP_MIN, STEP_UNIT_SHIFT, StageView, encode_pos, fixed,
};
use super::ring::TeeWriter;
use crate::engine::processor::SharedVolume;
use audivane_dsp_core::time::drift::{FRAME, MAP_LEN, PositionMap, Reading};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

pub(super) const QUEUE_LEN: usize = 16;
pub(super) const SHRINK_ACCEPTED: u64 = 1 << 63;

/// New attachments own their writer. A surviving attachment arrives
/// empty and takes its live writer from the previous list.
pub(super) struct Output {
    pub id: u64,
    pub writer: Option<Box<TeeWriter>>,
}

pub(super) struct Topology {
    pub outputs: Box<[Output]>,
    /// Supplied on transitions from zero to one or more outputs.
    pub delay: Option<Box<AlignDelay>>,
}

impl Topology {
    fn install(
        mut self,
        live: &mut Box<[Output]>,
        delay: &mut Option<Box<AlignDelay>>,
    ) -> TeeRetired {
        // Increasing IDs put all new attachments after the survivors.
        // Removed writers stay in the old allocation.
        let mut next = self.outputs.iter_mut().peekable();
        for old in live.iter_mut() {
            if let Some(row) = next.next_if(|row| row.id == old.id) {
                std::mem::swap(&mut row.writer, &mut old.writer);
            }
        }
        debug_assert!(next.all(|row| row.writer.is_some()));
        std::mem::swap(live, &mut self.outputs);

        // Reattachment during fade-out keeps the live line and its
        // history. Return the unused fresh line in the same record.
        if delay.is_none() {
            std::mem::swap(delay, &mut self.delay);
        }
        TeeRetired {
            _outputs: Some(self.outputs),
            _delay: self.delay,
        }
    }
}

#[derive(Default)]
pub(super) struct DelayChanges {
    /// The last follower left, possibly followed by a new group in the
    /// same edit. Discard the previous group's scheduled step.
    pub reset: bool,
    pub align_ms: Option<f64>,
    pub comp_frames: Option<usize>,
    /// A ticket and target in ms. A later alignment cancels this request.
    pub shrink: Option<(u64, f64)>,
}

impl DelayChanges {
    pub fn is_empty(&self) -> bool {
        !self.reset
            && self.align_ms.is_none()
            && self.comp_frames.is_none()
            && self.shrink.is_none()
    }
}

/// One control edit, optionally replacing the entire set of outputs.
pub struct TeeCmd {
    pub(super) topology: Option<Topology>,
    pub(super) changes: DelayChanges,
}

/// Storage returned together for destruction on the control thread.
pub struct TeeRetired {
    _outputs: Option<Box<[Output]>>,
    _delay: Option<Box<AlignDelay>>,
}

/// The handles followers read (shared with the RT side).
#[derive(Clone, Debug, Default)]
pub struct TeeShared {
    pub position: Arc<MasterPositionSlot>,
    pub log: Arc<CommandLog>,
    pub state: Arc<PlaybackStateSlot>,
    /// The graph rate the master's processor runs at (0 before its first
    /// poll): a follower's stage and chain are built for it.
    pub graph_rate: Arc<AtomicU32>,
    /// Counts the changes of the master's alignment delay: the master's
    /// position steps by the change, which a follower re-acquires.
    pub align_seq: Arc<AtomicU64>,
    /// The master's alignment the RT side applies, ms (`f64` bits): a
    /// shrink waiting for silence shows here once it lands.
    pub align_ms: Arc<AtomicU64>,
    /// The current shrink ticket, with the top bit set once RT claims it.
    pub(super) shrink_ticket: Arc<AtomicU64>,
    /// How long the master's stage holds a speed command back (ms, `f64`
    /// bits; set by the control side from the followers' leads), so each
    /// follower reads its log entry before its stage reaches it.
    pub command_lead_ms: Arc<AtomicU64>,
    /// Counts the changes of the master's chain latency (a chain swap of
    /// another latency): its position steps by the change, as a follower's
    /// does when it swaps its own; a follower holds its readings over both.
    pub chain_seq: Arc<AtomicU64>,
    /// The master's chain latency as it maps its blocks, graph frames
    /// (`f64` bits; `NaN` before its first block): a follower pads its own
    /// path to it ([`Self::comp_frames`] included).
    pub master_chain_graph: Arc<F64Cell>,
    /// The master's chain compensation in its delay line, graph frames
    /// (what applies, the alignment's history permitting): the delay that
    /// makes its path as long as a follower's longer chain. A change counts
    /// in [`Self::chain_seq`], not in [`Self::steps`]: a follower's own
    /// padding moves with it.
    pub comp_frames: Arc<AtomicU64>,
    /// The master's known steps so far (`i64` bits, 2^-32 source frames):
    /// the sum of the jumps of its position at the DAC that are not its
    /// chain's latency (an alignment change, a stage installed or retired),
    /// stored when the block that steps is processed, so a follower takes
    /// the same step at once ([`MasterPoint::shift`] says when it has
    /// reached the master's DAC).
    pub steps: Arc<AtomicU64>,
    /// Where the master's output jumped at its last known step: the source
    /// position (whole frames, `i64` bits) it would have played next, in
    /// the old mapping. Stored before [`Self::steps`] (release): a follower
    /// that sees the step takes it once its own read point is there, so
    /// the step lands at both DACs together.
    pub step_at: Arc<AtomicU64>,
    /// An alignment change the master has scheduled and not made yet: the
    /// source position (whole frames, [`encode_pos`]; 0: none) its output
    /// jumps at, at the earliest. A follower shuts before its read point
    /// gets there and stays shut until it has taken the step. Cleared
    /// after the step is published in [`Self::steps`].
    pub step_announce: Arc<AtomicU64>,
    /// The master's level as heard (set by the engine whenever it applies
    /// its volume): the effective volume, hardware part included (a
    /// follower's equivalent digital gain), balance and mute. A follower
    /// with `follow_volume` plays at it plus its own volume.
    pub master_level: Arc<SharedVolume>,
}

/// An `f64` shared between threads (`NaN` by default).
#[derive(Debug)]
pub struct F64Cell(AtomicU64);

impl Default for F64Cell {
    fn default() -> Self {
        Self(AtomicU64::new(f64::NAN.to_bits()))
    }
}

impl F64Cell {
    pub fn get(&self) -> f64 {
        f64::from_bits(self.0.load(Ordering::Relaxed))
    }

    pub fn set(&self, x: f64) {
        self.0.store(x.to_bits(), Ordering::Relaxed);
    }
}

/// One block's device frames `[start, end)` and the speed at their ends,
/// beside the map: a reading takes its speed and ramp state from the block
/// its frame belongs to, as its position.
#[derive(Clone, Copy, Debug, Default)]
struct Span {
    start: u64,
    end: u64,
    speed: (f64, f64),
    ramping: bool,
    /// The known steps before the block and after it (they differ when
    /// the block steps).
    shift: (i64, i64),
}

/// The tee's slot in the RT processor.
pub struct TeeRt {
    rx: Option<rtrb::Consumer<TeeCmd>>,
    recycle: Option<rtrb::Producer<TeeRetired>>,
    outs: Box<[Output]>,
    active: bool,
    delay: Option<Box<AlignDelay>>,
    retire_delay: bool,
    align_ms: f64,
    /// A shrink of the alignment waiting for silence, ms; a measurement
    /// runs (it holds it).
    align_quiet: Option<(f64, u64)>,
    measuring: bool,
    /// The alignment part of the delay applied (frames), and a change of
    /// it scheduled at a source index (announced: [`TeeShared::step_announce`]);
    /// the announcement goes once the step is published.
    align_now: usize,
    align_due: Option<(usize, u64)>,
    announce_clear: bool,
    /// The compensation asked for, and the part of the delay it has now
    /// (graph frames).
    comp_want: usize,
    comp_now: usize,
    rate: u32,
    /// The next block's source index.
    index: u64,
    map: PositionMap,
    /// Device frames the processor has output since the last reset.
    out: u64,
    epoch: u64,
    /// The map's blocks (newest last, `MAP_LEN` at most).
    spans: [Span; MAP_LEN],
    span_head: usize,
    span_len: usize,
    /// The speed the alignment cap is worked out at (in
    /// playback time, see [`Self::bound_speed`]), and the stage's slowest
    /// speed at the last block.
    cap_speed: f64,
    speed_now: f64,
    /// The stage's fastest speed until it settles, at the last block (a
    /// scheduled step's lead is playback time: source frames at it).
    speed_fast: f64,
    /// A stream started: the next block fits the cap to its speed (the
    /// prime has reset the stage at the speed the stream plays at by then).
    refit: bool,
    /// Source frames since the stage last ramped.
    settled_frames: usize,
    /// The last block on the DSP path ran the stage (its retirement logs
    /// [`VsCommand::Off`]).
    staged: bool,
    /// The chain's delay the last block was mapped with (graph frames).
    chain_graph: f64,
    /// The position after the last block without the chain's delay, and
    /// the known steps so far ([`TeeShared::steps`]).
    last_next: Option<i128>,
    /// The last block's end as mapped (the position its next frame would
    /// carry at the DAC, 64.64): a step is published there.
    last_next_map: i128,
    /// The last block's source frames (a scheduled change lands on a
    /// block start: blocks keep their size in steady play).
    last_block: usize,
    shift: i64,
    shared: TeeShared,
}

impl TeeRt {
    /// A slot that never gets a follower (no queues).
    pub fn inert() -> Self {
        Self::build(None, None, TeeShared::default())
    }

    pub fn new(
        rx: rtrb::Consumer<TeeCmd>,
        recycle: rtrb::Producer<TeeRetired>,
        shared: TeeShared,
    ) -> Self {
        Self::build(Some(rx), Some(recycle), shared)
    }

    fn build(
        rx: Option<rtrb::Consumer<TeeCmd>>,
        recycle: Option<rtrb::Producer<TeeRetired>>,
        shared: TeeShared,
    ) -> Self {
        Self {
            rx,
            recycle,
            outs: Box::default(),
            active: false,
            delay: None,
            retire_delay: false,
            align_ms: 0.0,
            align_quiet: None,
            measuring: false,
            align_now: 0,
            align_due: None,
            announce_clear: false,
            comp_want: 0,
            comp_now: 0,
            rate: 48_000,
            index: 0,
            map: PositionMap::new(),
            out: 0,
            epoch: 0,
            spans: [Span::default(); MAP_LEN],
            span_head: 0,
            span_len: 0,
            cap_speed: 1.0,
            speed_now: 1.0,
            speed_fast: 1.0,
            refit: false,
            settled_frames: 0,
            staged: false,
            chain_graph: f64::NAN,
            last_next: None,
            last_next_map: 0,
            last_block: 0,
            shift: 0,
            shared,
        }
    }

    pub fn shared(&self) -> &TeeShared {
        &self.shared
    }

    /// A follower is attached: the processor tees, maps and logs.
    #[inline]
    pub fn is_active(&self) -> bool {
        self.active
    }

    /// The alignment at the running rate, frames: the request, at most
    /// [`MAX_ALIGN_MS`] of playback at the cap's speed (source frames
    /// drain at the speed, so at 0.5 the cap is half as many frames).
    fn align_frames(&self) -> usize {
        let cap = (max_align_frames(self.rate) as f64 * self.cap_speed.min(1.0)).floor() as usize;
        ms_frames(self.align_ms.min(MAX_ALIGN_MS), self.rate).min(cap)
    }

    /// The stage's slowest speed until it settles, and whether it ramps,
    /// before a block (1 and settled without a stage).
    ///
    /// The cap is fitted at a stream start (the first block after
    /// [`Self::new_stream`], at its speed: the prime has reset the stage by
    /// then) and refitted once the stage has been settled at 1.0 for
    /// the cap's worth of source (`frames`: this block's), so the longer
    /// delay never looks back over frames that played slower. Through the
    /// speed changes in between, the delay holds in source frames: a change
    /// would step the master's position under every follower (a skip and a
    /// re-acquisition). While slowed, the alignment therefore adds up to
    /// [`MAX_ALIGN_MS`] divided by the speed of playback.
    pub fn bound_speed(&mut self, slowest: f64, ramping: bool, frames: usize) {
        let s = if slowest.is_finite() && slowest > 0.0 {
            slowest.min(1.0)
        } else {
            1.0
        };
        self.speed_now = s;
        let settled = !ramping && self.settled_frames >= max_align_frames(self.rate);
        if std::mem::take(&mut self.refit) {
            if s != self.cap_speed {
                self.cap_speed = s;
                self.apply_align();
            }
        } else if s >= 1.0 && self.cap_speed < 1.0 && settled {
            self.cap_speed = 1.0;
            self.apply_align();
        }
        self.settled_frames = if ramping {
            0
        } else {
            self.settled_frames.saturating_add(frames)
        };
    }

    /// The stage's fastest speed until it settles, before a block (1
    /// without a stage).
    pub fn note_fastest(&mut self, fastest: f64) {
        self.speed_fast = if fastest.is_finite() && fastest > 0.0 {
            fastest
        } else {
            1.0
        };
    }

    /// A delay line is installed.
    #[inline]
    pub fn has_delay(&self) -> bool {
        self.delay.is_some()
    }

    fn apply_align(&mut self) {
        self.apply_align_with(false);
    }

    /// Apply the alignment and compensation asked for. A change of the
    /// alignment while followers follow the master's position (its map
    /// runs) is not made at once unless `immediate`: it is scheduled a
    /// command lead and two fades ahead (the followers' stages run at most
    /// their measured lead ahead of the master's) and announced, so each
    /// follower shuts before it gets there, then takes the step at the
    /// source position the master's output jumps at: the step lands at both
    /// DACs together, whatever each one queues.
    fn apply_align_with(&mut self, immediate: bool) {
        let (align, comp) = if self.retire_delay {
            (0, 0)
        } else {
            (
                self.align_frames(),
                self.comp_want.min(max_comp_frames(self.rate)),
            )
        };
        let timed = !immediate && !self.retire_delay && self.active && !self.map.is_empty();
        if align == self.align_now {
            if self.align_due.take().is_some() {
                self.announce_clear = true;
            }
        } else if !timed || self.delay.is_none() {
            self.align_now = align;
            if self.align_due.take().is_some() {
                self.announce_clear = true;
            }
        } else if self.align_due.map(|d| d.0) != Some(align) {
            // (A change while one waits keeps its place: announced already.)
            let at = self.align_due.map_or_else(
                || {
                    // The followers' lead and the fades are playback
                    // time: source frames at the fastest the stage plays
                    // until the step (twice as many at 2×).
                    let play = self.command_lead_frames() + 2 * ms_frames(ALIGN_FADE_MS, self.rate);
                    let lead = (play as f64 * self.speed_fast.max(self.speed_now)).ceil() as usize;
                    // On a block start (in whole blocks of the last one's
                    // size), so it lands where it is announced.
                    let n = self.last_block.max(1);
                    self.index + (lead.div_ceil(n) * n) as u64
                },
                |d| d.1,
            );
            let varying = self.speed_fast != 1.0 || self.speed_now != 1.0;
            let n_block = if varying { self.last_block.max(1) } else { 0 };
            self.align_due = Some((align, at));
            // As the step will be published: the position the master's
            // output carries at the DAC there, at the earliest. The source
            // runs that far past where its next frame is mapped now (the
            // delay, the stage's filter and what it holds, the chain);
            // off 1×, a block more (the stage pulls source in blocks of
            // varying size, the step lands within one) and the chain's
            // growth up to the fastest speed: a follower shuts a little
            // early, never late.
            let grow = if self.chain_graph.is_finite() {
                self.chain_graph * (self.speed_fast.max(self.speed_now) - self.speed_now).max(0.0)
            } else {
                0.0
            };
            let now = self.last_next_map.div_euclid(FRAME) as i64;
            let from =
                now + (at as i64 - self.index as i64) - n_block as i64 - grow.ceil() as i64 - 1;
            self.announce_clear = false;
            self.shared
                .step_announce
                .store(encode_pos(from), Ordering::Release);
        }
        let align = self.align_now;
        let fade = ms_frames(ALIGN_FADE_MS, self.rate).max(1);
        let mut comp_now = 0;
        if let Some(d) = self.delay.as_mut() {
            let frames = (align + comp).min(d.max_delay());
            comp_now = frames.saturating_sub(align);
            if d.delay() != frames {
                self.shared.align_seq.fetch_add(1, Ordering::Relaxed);
            }
            d.set_delay(frames, fade);
        }
        if comp_now != self.comp_now {
            // A chain latency to the followers (they pad to it), not a
            // step: they hold their readings over it.
            self.comp_now = comp_now;
            self.shared.chain_seq.fetch_add(1, Ordering::Relaxed);
        }
        self.shared
            .comp_frames
            .store(comp_now as u64, Ordering::Relaxed);
        self.shared
            .align_ms
            .store(self.align_ms.to_bits(), Ordering::Relaxed);
    }

    /// A measurement plays on this block (a shrink waiting for silence
    /// holds: it would move the measured timing).
    pub fn set_measuring(&mut self, on: bool) {
        self.measuring = on;
    }

    /// Apply a pending shrink once the delay line's history has been
    /// silent for both delays plus [`QUIET_MARGIN_MS`].
    fn try_quiet(&mut self) {
        let Some((ms, ticket)) = self.align_quiet else {
            return;
        };
        if self.measuring || self.shared.shrink_ticket.load(Ordering::Acquire) != ticket {
            return;
        }
        let quiet = match self.delay.as_deref() {
            None => true,
            Some(d) => {
                let cap = (max_align_frames(self.rate) as f64 * self.cap_speed.min(1.0)).floor();
                let new =
                    ms_frames(ms.min(MAX_ALIGN_MS), self.rate).min(cap as usize) + self.comp_now;
                let need = d.held().max(new) + ms_frames(QUIET_MARGIN_MS, self.rate);
                d.quiet_frames() >= need as u64
            }
        };
        if quiet
            && self
                .shared
                .shrink_ticket
                .compare_exchange(
                    ticket,
                    ticket | SHRINK_ACCEPTED,
                    Ordering::AcqRel,
                    Ordering::Relaxed,
                )
                .is_ok()
        {
            // In silence the step is not heard on any device: at once.
            self.align_quiet = None;
            self.align_ms = ms;
            self.apply_align_with(true);
        }
    }

    /// The compensation in the delay now, graph frames.
    pub fn comp_frames(&self) -> usize {
        self.comp_now
    }

    /// Drain the control queue (RT, from `poll_updates`), at `graph_rate`.
    pub fn poll_cmds(&mut self, graph_rate: u32) {
        let rate = graph_rate.max(8_000);
        let mut changed = rate != self.rate;
        self.rate = rate;
        if self.shared.graph_rate.load(Ordering::Relaxed) != rate {
            self.shared.graph_rate.store(rate, Ordering::Relaxed);
        }
        let mut reset = false;
        if let (Some(rx), Some(recycle)) = (&mut self.rx, &mut self.recycle) {
            // Snapshot the work so a concurrent producer cannot extend this
            // poll. Reserve a return slot before accepting any ownership.
            for _ in 0..rx.slots().min(QUEUE_LEN) {
                let Ok(entry) = recycle.write_chunk_uninit(1) else {
                    break;
                };
                let Ok(TeeCmd { topology, changes }) = rx.pop() else {
                    break;
                };
                changed = true;
                if let Some(topology) = topology {
                    let retired = topology.install(&mut self.outs, &mut self.delay);
                    self.retire_delay = self.outs.is_empty() && self.delay.is_some();
                    entry.fill_from_iter([retired]);
                }
                reset |= changes.reset;
                if let Some(ms) = changes.align_ms {
                    self.align_quiet = None;
                    self.align_ms = ms;
                }
                if let Some(frames) = changes.comp_frames {
                    self.comp_want = frames;
                }
                if let Some((ticket, ms)) = changes.shrink {
                    self.align_quiet = Some((ms, ticket));
                }
            }
        }
        if reset {
            self.align_due = None;
            self.announce_clear = false;
            self.shared.step_announce.store(0, Ordering::Release);
        }
        let active = !self.outs.is_empty();
        if active != self.active || (reset && active) {
            self.active = active;
            self.clear_position();
        }
        if changed {
            self.apply_align();
        }
        self.try_quiet();
        // This return is independent of any edit. Leave an identity line
        // installed until control has made room to take it back.
        if self.retire_delay
            && self.delay.as_ref().is_some_and(|d| d.is_identity())
            && let Some(recycle) = &mut self.recycle
            && let Ok(entry) = recycle.write_chunk_uninit(1)
        {
            self.retire_delay = false;
            entry.fill_from_iter([TeeRetired {
                _outputs: None,
                _delay: self.delay.take(),
            }]);
        }
    }

    /// Take the next block's source index and advance it by `frames`.
    #[inline]
    pub fn begin_block(&mut self, frames: usize) -> u64 {
        let i = self.index;
        // The scheduled alignment change, at the first block from its
        // index on (its step is published with the block, `note_block`).
        if self.align_due.is_some_and(|d| i >= d.1) {
            self.apply_align_with(true);
        }
        self.index += frames as u64;
        self.last_block = frames;
        i
    }

    /// The source index the next block starts at (what `begin_block`
    /// returns next).
    pub fn next_index(&self) -> u64 {
        self.index
    }

    /// Write a block of source frames (interleaved, `channels`) carrying
    /// indices from `index` to every follower's ring.
    pub fn write(&mut self, index: u64, block: &[f32], channels: usize) {
        for row in &mut self.outs {
            if let Some(w) = &mut row.writer
                && w.channels() == channels
            {
                w.write(index, block);
            }
        }
    }

    /// The alignment is cross-fading to a new delay.
    pub fn delay_fading(&self) -> bool {
        self.delay.as_ref().is_some_and(|d| d.from != d.delay)
    }

    /// The alignment applied once a fade ends, frames.
    pub fn delay_frames(&self) -> usize {
        self.delay.as_ref().map_or(0, |d| d.delay())
    }

    /// The most the alignment can grow to while the cap's speed recovers
    /// (the requested alignment at a cap speed of 1), frames: what a
    /// stream-end flush budgets, so a delay that grows during the drain is
    /// still pushed out.
    pub fn max_delay_frames(&self) -> usize {
        if self.delay.is_none() || self.retire_delay {
            return self.delay_frames();
        }
        (ms_frames(self.align_ms.min(MAX_ALIGN_MS), self.rate) + self.comp_now)
            .max(self.delay_frames())
    }

    /// The most a block can be delayed until the alignment settles: what a
    /// stage before the delay waits for before the delay's history restarts
    /// (`VarispeedRt::set_post_delay`).
    pub fn post_delay_frames(&self) -> usize {
        self.delay
            .as_ref()
            .map_or(0, |d| d.held())
            .max(self.max_delay_frames())
    }

    /// Move the delay line out for a block (no allocation). A shrink
    /// waiting for silence applies first when the history before this
    /// block is silent enough.
    pub fn take_delay(&mut self) -> Option<Box<AlignDelay>> {
        self.try_quiet();
        self.delay.take()
    }

    pub fn put_delay(&mut self, d: Option<Box<AlignDelay>>) {
        if d.is_some() {
            self.delay = d;
        }
    }

    /// A block of `out_frames` device frames went out. `span`: the source
    /// positions its first frame and the frame after its last carry at the
    /// DAC (`None`: it played nothing a follower can follow). `speed`: the
    /// speed at its ends; `ramping`: the stage ramped over it.
    pub fn note_block(
        &mut self,
        span: Option<(i128, i128)>,
        out_frames: usize,
        speed: (f64, f64),
        ramping: bool,
    ) {
        let start = self.out;
        self.out += out_frames as u64;
        match span {
            Some((first, next)) => {
                // A jump from the last block's end, beside the chain's own
                // latency (a follower's chain steps it there too): a known
                // step.
                // The compensation in the delay counts with the chain: a
                // follower's padding moves with it.
                let comp = self.comp_now as i128 * FRAME;
                let chain = |s: f64| {
                    comp + if self.chain_graph.is_finite() {
                        fixed(self.chain_graph * s)
                    } else {
                        0
                    }
                };
                let before = self.shift;
                if self.map.is_empty() {
                    self.map.push(start, first);
                } else if let Some(prev) = self.last_next {
                    let jump = first + chain(speed.0) - prev;
                    if jump.abs() >= STEP_MIN {
                        self.shift = self.shift.wrapping_add((jump >> STEP_UNIT_SHIFT) as i64);
                        // Where the master's output jumped, as its frames
                        // carry it at the DAC (its stage's filter delay,
                        // its chain and compensation taken off): what a
                        // follower's output carries is compared with it.
                        let at = self.last_next_map.div_euclid(FRAME) as i64;
                        self.shared.step_at.store(at as u64, Ordering::Relaxed);
                        self.shared
                            .steps
                            .store(self.shift as u64, Ordering::Release);
                    }
                }
                self.last_next = Some(next + chain(speed.1));
                self.last_next_map = next;
                if out_frames > 0 {
                    self.map.push(self.out, next);
                    self.spans[self.span_head] = Span {
                        start,
                        end: self.out,
                        speed,
                        ramping,
                        shift: (before, self.shift),
                    };
                    self.span_head = (self.span_head + 1) % MAP_LEN;
                    self.span_len = (self.span_len + 1).min(MAP_LEN);
                }
            }
            None => {
                if !self.map.is_empty() {
                    self.clear_position();
                }
            }
        }
        // The announced step is published (or nothing follows): the
        // announcement goes after it.
        if std::mem::take(&mut self.announce_clear) {
            self.shared.step_announce.store(0, Ordering::Release);
        }
    }

    /// The speed, ramp state and known steps of device frame `f`: from its
    /// block (the newest block's end for the frame after it).
    fn span_at(&self, f: u64) -> Option<(f64, bool, i64)> {
        for i in 0..self.span_len {
            let sp = self.spans[(self.span_head + MAP_LEN - 1 - i) % MAP_LEN];
            if i == 0 && f == sp.end {
                return Some((sp.speed.1, sp.ramping, sp.shift.1));
            }
            if (sp.start..sp.end).contains(&f) {
                let t = (f - sp.start) as f64 / (sp.end - sp.start) as f64;
                // Inside a block that steps the map is interpolated across
                // the step: a total no follower holds.
                let shift = if f == sp.start || sp.shift.0 == sp.shift.1 {
                    sp.shift.0
                } else {
                    i64::MIN
                };
                return Some((
                    sp.speed.0 + (sp.speed.1 - sp.speed.0) * t,
                    sp.ramping,
                    shift,
                ));
            }
        }
        None
    }

    /// A DAC reading: `delay` device frames queued ahead of the DAC at
    /// `time_ns` (`CLOCK_MONOTONIC_RAW`), everything the processor has
    /// output being written. The position, the speed and the ramp state
    /// are all the frame at the DAC's.
    pub fn dac_read(&mut self, delay: i64, time_ns: u64) {
        if !self.active {
            return;
        }
        let reading = Reading {
            written: self.out,
            delay,
            time_ns: time_ns as i64,
        };
        let Some(f) = reading.played() else {
            return;
        };
        let (Some(pos), Some((speed, ramping, shift))) = (self.map.source_at(f), self.span_at(f))
        else {
            return;
        };
        self.shared.position.publish(MasterPoint {
            pos,
            time_ns: reading.time_ns,
            speed,
            ramping,
            epoch: self.epoch,
            shift,
        });
    }

    /// A discontinuity: the map restarts and the published position goes
    /// invalid under a new epoch.
    pub fn clear_position(&mut self) {
        self.map.clear();
        self.span_len = 0;
        self.last_next = None;
        self.epoch += 1;
        self.shared.position.invalidate(self.epoch);
    }

    /// Output frames the stage holds commands back (0 without a
    /// follower), [`TeeShared::command_lead_ms`].
    pub fn command_lead_frames(&self) -> usize {
        if !self.active {
            return 0;
        }
        let ms = f64::from_bits(self.shared.command_lead_ms.load(Ordering::Relaxed));
        ms_frames(
            if ms.is_finite() {
                ms.min(MAX_LEAD_MS)
            } else {
                0.0
            },
            self.rate,
        )
    }

    /// The chain's delay a block is mapped with (graph frames): a change
    /// counts in [`TeeShared::chain_seq`].
    pub fn note_chain_latency(&mut self, chain_graph: f64) {
        if chain_graph != self.chain_graph {
            if self.chain_graph.is_finite() {
                self.shared.chain_seq.fetch_add(1, Ordering::Relaxed);
            }
            self.chain_graph = chain_graph;
            self.shared.master_chain_graph.set(chain_graph);
        }
    }

    /// Append to the command log (only while a follower is attached).
    pub fn log(&self, at: i128, cmd: VsCommand) {
        if self.active {
            self.shared.log.append(at, cmd);
        }
    }

    /// A DSP reset or reopen: the device count restarts with the map, and
    /// the delay line's history.
    pub fn reset(&mut self) {
        self.out = 0;
        self.new_stream();
    }

    /// The PCM was prepared for a new stream (a start, a rate reopen, a
    /// recovery): what the delay line holds belongs to the old one, and the
    /// device's queue starts empty.
    pub fn new_stream(&mut self) {
        if self.active {
            self.clear_position();
        }
        // The followers place themselves anew: a change waiting goes now.
        if self.align_due.is_some() {
            self.apply_align_with(true);
            self.shared.step_announce.store(0, Ordering::Release);
            self.announce_clear = false;
        }
        self.refit = true;
        if let Some(d) = self.delay.as_mut() {
            d.restart();
        }
    }

    /// The source position (log domain: no filter delays) of the delayed
    /// source frame the block at `index` starts with.
    pub fn input_position(&self, index: u64) -> i128 {
        (i128::from(index) - self.delay_frames() as i128) * FRAME
    }

    /// After a block that ran the stage: the state it left, when settled
    /// (`next_at`: its next output frame's position).
    pub fn stage_block(&mut self, next_at: i128, settled: Option<VsCommand>) {
        self.staged = true;
        if let Some(cmd) = settled {
            self.publish_state(next_at, cmd);
        }
    }

    /// After a block on the DSP path without a stage (`[first_at, next_at)`
    /// in the log's domain): a stage that ran before retired, so the log
    /// says [`VsCommand::Off`], and the state is unity.
    pub fn plain_block(&mut self, first_at: i128, next_at: i128) {
        if std::mem::take(&mut self.staged) {
            self.log(first_at, VsCommand::Off);
        }
        self.publish_state(next_at, VsCommand::Off);
    }

    fn publish_state(&self, at: i128, cmd: VsCommand) {
        if self.active {
            self.shared.state.publish(PlaybackState {
                cursor: self.shared.log.head(),
                at,
                cmd,
            });
        }
    }

    /// The source positions (at the DAC) of a block's first output frame
    /// and the frame after its last, when the stage ran: `v0` before the
    /// call, `v1` after. `chain_graph`: the chain's delay in frames at the
    /// graph rate (stage output frames: scaled by the speed here).
    pub fn stage_span(
        &self,
        index: u64,
        v0: StageView,
        v1: StageView,
        chain_graph: f64,
    ) -> (i128, i128) {
        let origin = self.stage_origin(index, v0);
        let at = |v: StageView| {
            origin + (v.acc >> 1) as i128 - fixed(v.delay_src + chain_graph * v.speed)
        };
        (at(v0), at(v1))
    }

    /// The source position (tee domain) of the stage's input frame 0 for
    /// a block at `index`: the stage takes the delayed source behind its
    /// look-ahead.
    pub fn stage_origin(&self, index: u64, v0: StageView) -> i128 {
        (i128::from(index) - i128::from(v0.fed) - v0.hold as i128 - self.delay_frames() as i128)
            * FRAME
    }

    /// The span of a block without a stage: `frames` source frames from
    /// `index`, behind the alignment and the chain's delay.
    pub fn plain_span(&self, index: u64, frames: usize, chain_graph: f64) -> (i128, i128) {
        let first = (i128::from(index) - self.delay_frames() as i128) * FRAME - fixed(chain_graph);
        (first, first + frames as i128 * FRAME)
    }
}
