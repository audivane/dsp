//! Varispeed on the audio thread: the carry the stage pulls from, and its
//! top-up through the period's exchange.
//!
//! On Linux the stage pulls from the DSP ring, which the driver refills by
//! triggering graph cycles on a watermark schedule. Here the client is
//! paced by our consumption (the soft writer, audiodg on the kernel
//! driver's packet completions), so the period's one exchange is the
//! refill: before the stage's calls it tops the carry up to the next
//! pull's bound, and [`vsl::run_period`] pulls from the carry as it pulls
//! from the DSP ring on Linux. The bound was sized by `after_pull` after
//! the previous period, and a command is read only after a period's last
//! plan, so no pull inside the period asks for more. A few frames stay in
//! the carry for the next period (more while the speed ramps down).
//!
//! Nothing here allocates after [`VsFeed::new`].

use crate::endpoint::EndpointBackend;
use audivane_io_core::driver::EngineAudioProcessor;
use audivane_io_core::varispeed::r#loop::{
    self as vsl, PeriodBufs, PeriodPlan, PeriodRun, VsDelay,
};
use audivane_io_core::varispeed::rt::{VarispeedCommandSlot, VarispeedDriver};
use audivane_io_core::varispeed::sched::{RING_ALLOC_FRAMES, Timing, pull_bound};
use rtrb::{Consumer, Producer, RingBuffer};

/// The carry's size, frames: Linux's DSP ring allocation, so every
/// period the speed cap allows fits.
pub(crate) const CARRY_FRAMES: usize = RING_ALLOC_FRAMES;

/// Source frames a stage call may take beyond its share of the period's
/// bound (`ceil(n · s) + 2` per call against `floor(P · s) + 3` for the
/// period).
const PER_CALL: usize = 3;

/// The scheduler's timing for a nominal period of `period` graph frames.
/// The quantum is the period and the cycle bound 1 ns: no cycles are
/// triggered here, so the slot rule never binds and only the ring rule
/// (the carry's size) can cap the speed.
pub(crate) fn timing(graph_rate: u32, period: u32) -> Timing {
    let p = period.max(1);
    Timing::new(graph_rate, p, p).with_cycle_bound(1)
}

/// What [`vsl::run_period`] sees of the graph here: nothing to trigger or
/// wait for (the exchange already brought the period's frames), and the
/// wakeup's time for the underfeed hold.
struct NoGraph(u64);

impl vsl::VsGraph for NoGraph {
    fn now_ns(&self) -> u64 {
        self.0
    }

    fn completed(&self) -> u64 {
        0
    }

    fn trigger(&mut self, _rate: u32, _quantum: u64, _delay: i64, _speed: f64) {}

    fn wait_until(&mut self, _until_ns: u64) {}
}

/// The varispeed schedule and the carry (DSP endpoint frames consumed and
/// not pulled yet).
pub(crate) struct VsFeed {
    pub(crate) vs: VarispeedDriver,
    prod: Producer<f32>,
    carry: Consumer<f32>,
    /// Never written: the pulls of a reopen's fade after its input, so
    /// the carry waits for the stream to resume.
    empty: Consumer<f32>,
    delay: VsDelay,
    channels: usize,
    /// The stream (`seq`) whose frames the carry holds, or the stage was
    /// last given and has not faded out yet (its look-ahead may still
    /// hold them).
    seq: Option<u64>,
}

impl VsFeed {
    /// Allocates the carry (before the thread turns real-time).
    pub(crate) fn new(channels: usize) -> Self {
        let ch = channels.max(1);
        let (prod, carry) = RingBuffer::new(CARRY_FRAMES * ch);
        let (_, empty) = RingBuffer::new(ch);
        Self {
            vs: VarispeedDriver::new(),
            prod,
            carry,
            empty,
            delay: VsDelay::default(),
            channels: ch,
            seq: None,
        }
    }

    /// Frames in the carry.
    pub(crate) fn fill(&self) -> usize {
        self.carry.slots() / self.channels
    }

    /// The stream the carry holds frames of, if any.
    pub(crate) fn seq(&self) -> Option<u64> {
        if self.fill() > 0 { self.seq } else { None }
    }

    /// The stream whose frames the carry holds or the stage may still
    /// hold: another stream's frames wait until it faded out.
    pub(crate) fn last_seq(&self) -> Option<u64> {
        self.seq
    }

    /// The stage faded out the last frames it was given (or restarts
    /// without them) and the carry is empty: the next stream needs no
    /// boundary.
    pub(crate) fn forget(&mut self) {
        if self.fill() == 0 {
            self.seq = None;
        }
    }

    /// Source frames to ask the exchange for, so the carry holds what
    /// `nominal` frames' pulls can take at up to `peak` (the stage's
    /// highest speed before it settles, as `after_pull` sized the bound):
    /// [`pull_bound`] and a few frames per stage call (`max_frames` each),
    /// less what it holds. A reopen's last fade period asks only for what
    /// it plays.
    pub(crate) fn want(&self, max_frames: usize, nominal: usize, peak: f64) -> usize {
        if nominal == 0 {
            return 0;
        }
        let calls = nominal.div_ceil(max_frames.max(1)) + 2;
        let bound = pull_bound(peak, u32::try_from(nominal).unwrap_or(u32::MAX));
        let target = bound.saturating_add(PER_CALL * calls).min(CARRY_FRAMES);
        target.saturating_sub(self.fill())
    }

    /// Move the `n` frames the last exchange kept for `ep` (stream `seq`)
    /// into the carry. Returns the frames moved.
    pub(crate) fn absorb<E: EndpointBackend>(
        &mut self,
        eps: &mut E,
        ep: usize,
        n: usize,
        seq: u64,
    ) -> usize {
        let ch = self.channels;
        let n = n.min(self.prod.slots() / ch);
        if n == 0 {
            return 0;
        }
        let Ok(mut chunk) = self.prod.write_chunk(n * ch) else {
            return 0;
        };
        let (a, b) = chunk.as_mut_slices();
        // Whole frames go in and out, so both halves hold whole frames.
        let mut got = eps.take(ep, a);
        if got * ch == a.len() && !b.is_empty() {
            got += eps.take(ep, b);
        }
        chunk.commit(got * ch);
        if got > 0 {
            self.seq = Some(seq);
        }
        got
    }

    /// Up to `dst`'s frames from the carry, for the raw path after a stage
    /// stopped (its frames play before the endpoint's). Returns frames.
    pub(crate) fn pop(&mut self, dst: &mut [f32]) -> usize {
        let ch = self.channels;
        let n = (dst.len() / ch).min(self.fill());
        if n == 0 {
            return 0;
        }
        let Ok(chunk) = self.carry.read_chunk(n * ch) else {
            return 0;
        };
        let (a, b) = chunk.as_slices();
        dst[..a.len()].copy_from_slice(a);
        dst[a.len()..a.len() + b.len()].copy_from_slice(b);
        chunk.commit_all();
        n
    }

    /// Drop what the carry holds (the stage restarts without it). Returns
    /// the frames dropped.
    pub(crate) fn clear(&mut self) -> usize {
        self.seq = None;
        let n = self.fill();
        if n > 0
            && let Ok(chunk) = self.carry.read_chunk(n * self.channels)
        {
            chunk.commit_all();
        }
        n
    }

    /// One part of a period through the stage, its pulls from the carry
    /// (`from_carry`) or from nothing. `None`: no stage runs.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn run<P: EngineAudioProcessor + ?Sized>(
        &mut self,
        processor: &mut P,
        now_ns: u64,
        from_carry: bool,
        dsp_in: &mut [f32],
        direct_in: &[f32],
        out: &mut [i32],
        slot: &VarispeedCommandSlot,
        plan: PeriodPlan,
    ) -> Option<PeriodRun> {
        let ring = if from_carry {
            &mut self.carry
        } else {
            &mut self.empty
        };
        let run = vsl::run_period(
            &mut self.vs,
            &mut NoGraph(now_ns),
            processor,
            PeriodBufs {
                ring,
                dsp_in,
                direct_in,
                out,
            },
            slot,
            plan,
            &mut self.delay,
        );
        self.delay.clear_pending();
        run
    }
}
