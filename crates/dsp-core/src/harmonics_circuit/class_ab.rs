//! Stereo Class AB lanes on one chassis rail, coupled every [`SUB_BLOCK`]
//! solver samples.
//!
//! Each lane solves its own samples with the scalar solve, against a local
//! copy of the shared reservoir pair. Within a sub-block a lane advances its
//! copy with its own draw, exactly, plus the other lane's mean draw over the
//! previous sub-block and the idle chassis lanes. At each boundary the
//! shared reservoir replays both lanes' committed draws in sample order, so
//! the shared state is exact there, and both copies restart from it.
//!
//! Boundaries fall at multiples of [`SUB_BLOCK`] in the solver-sample
//! stream, not in the callback. A sub-block that a callback ends inside
//! continues in the next one: the local copies, partial sums and position
//! carry over, and the shared reservoir has replayed every committed
//! sample. Output therefore does not depend on how the stream is cut into
//! callbacks, apart from the per-callback borrowing ledger the amp keeps
//! ([`super::ss_feedback::FeedbackAmp::begin_callback`]).
//!
//! While the two lanes hold the same state and see the same solver input,
//! one solve serves both and the reservoir takes twice its draw, exactly.
//! The lanes split at the first different input and rejoin only at a
//! boundary where their states and next inputs match again.
//!
//! With a worker attached, the callback thread solves the left lane and the
//! worker solves the right, one sub-block per request. A lane's sub-block
//! is a pure function of its checkpoint, its staged inputs, its local
//! reservoir and the prediction, so the worker, the callback thread and an
//! inline replay give the same bits. A worker that stalls is abandoned:
//! the callback recomputes the pending sub-block, and the rest of the
//! callback, from the last checkpoint the worker published.

use super::shared_supply::Counters;
use super::ss_feedback::Supply;
use super::{Amp, CircuitStage, OverloadDrive, SolverLane, limit_source};
use crate::workers::{Lane, LanePool, LaneWork};
use std::cell::UnsafeCell;
use std::fmt;
use std::hint::spin_loop;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

type Rails = [f64; 2];

/// Solver samples between exact reconciliations of the shared reservoir.
pub(super) const SUB_BLOCK: usize = 16;
/// Output frames staged at once. Longer callbacks run in several chunks
/// with the same result.
const CHUNK: usize = 1024;
/// The callback gives up on the worker when one wait for a reply lasts
/// this share of its period: a sub-block is a few percent of a callback's
/// work, so a worker this late has stalled. A worker that keeps replying
/// is waited for, even when its lane is the heavier one or it runs on a
/// slower clock: finishing its lane inline would take about as long, and a
/// core that stays busy speeds up, while one left idle for the rest of
/// each callback can stay at a low clock.
const STALL_SHARE: f64 = 0.25;
/// The most a callback waits in all, as a share of its period: past this
/// the deadline is already missed, and the callback finishes inline.
const WAIT_SHARE: f64 = 1.0;
/// Blocks a stalled worker sits out before the next attempt, doubling on
/// each further stall up to the maximum, and the clean blocks that restore
/// the first value.
const RETRY_BLOCKS: usize = 8;
const MAX_RETRY_BLOCKS: usize = 128;
const STABLE_BLOCKS: usize = 8;
/// Callbacks shorter than this stay on one thread.
const MIN_WORKER_FRAMES: usize = 64;
const QUICK_POLLS: usize = 48;
const STOP: usize = usize::MAX;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Staged {
    input: f64,
    drive: Option<OverloadDrive>,
}

impl Staged {
    const SILENT: Self = Self {
        input: 0.0,
        drive: None,
    };

    fn same(self, other: Self) -> bool {
        self.input.to_bits() == other.input.to_bits() && self.drive == other.drive
    }
}

/// The draw of the chassis's idle lanes and the solver step.
#[derive(Clone, Copy)]
struct Chassis {
    idle: Rails,
    h: f64,
}

#[inline]
fn total(own: Rails, other: Rails, idle: Rails) -> Rails {
    std::array::from_fn(|i| own[i] + other[i] + idle[i])
}

/// One lane's run of samples against its local reservoir, which advances
/// with the lane's own draw plus `other` and the idle lanes. Writes each sample's
/// output and draw.
fn solve_run(
    lane: &mut SolverLane,
    staged: &[Staged],
    supply: &mut Supply,
    other: Rails,
    chassis: Chassis,
    output: &mut [f64],
    draws: &mut [Rails],
) {
    for ((entry, out), draw) in staged.iter().zip(output).zip(draws) {
        if let Some(drive) = entry.drive {
            lane.set_overload_drive(drive);
        }
        *out = lane.sample_at_rail(entry.input, Some(supply.rail()));
        *draw = lane.amp.shared_draw().0;
        supply.advance(total(*draw, other, chassis.idle), chassis.h);
    }
}

fn shared_supply(lane: &mut SolverLane) -> (&mut Supply, f64) {
    let Amp::SsFeedback(amp) = &mut lane.amp else {
        unreachable!("a Class AB chassis lane")
    };
    amp.supply_mut()
}

/// The coupling state and per-chunk scratch of a stereo Class AB chassis.
/// The coupling state is part of the signal state: a clone renders the
/// same samples.
pub(super) struct ClassAb {
    /// Solver samples since the last boundary.
    pos: usize,
    /// The lanes solve separately (else one solve serves both).
    split: bool,
    /// Each lane's local copy of the reservoir pair.
    local: [Supply; 2],
    /// Each lane's mean draw over its previous sub-block: the prediction
    /// the other lane uses.
    mean: [Rails; 2],
    /// Draw sums and samples of the current sub-block.
    sum: [Rails; 2],
    count: usize,
    /// The left lane's counters when the right lane last took its state
    /// while joined.
    sync: Counters,
    staged: [Vec<Staged>; 2],
    solved: [Vec<f64>; 2],
    gains: Vec<[f64; 2]>,
    /// Solver samples between exchanges, at most [`SUB_BLOCK`] (research).
    #[cfg(feature = "classab-research")]
    exchange: usize,
}

// A clone keeps the scratch capacity, so it renders without allocating.
impl Clone for ClassAb {
    fn clone(&self) -> Self {
        let buffer = |v: &Vec<Staged>| {
            let mut copy = Vec::with_capacity(v.capacity());
            copy.extend_from_slice(v);
            copy
        };
        let mut gains = Vec::with_capacity(self.gains.capacity());
        gains.extend_from_slice(&self.gains);
        Self {
            pos: self.pos,
            split: self.split,
            local: self.local,
            mean: self.mean,
            sum: self.sum,
            count: self.count,
            sync: self.sync,
            staged: self.staged.each_ref().map(buffer),
            solved: self.solved.clone(),
            gains,
            #[cfg(feature = "classab-research")]
            exchange: self.exchange,
        }
    }
}

impl fmt::Debug for ClassAb {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClassAb")
            .field("pos", &self.pos)
            .field("split", &self.split)
            .finish_non_exhaustive()
    }
}

impl ClassAb {
    pub(super) fn new(left: &mut SolverLane, max_solver_steps: usize) -> Self {
        let shared = *shared_supply(left).0;
        let idle = left.amp.shared_draw().1;
        let buffer = || Vec::with_capacity(max_solver_steps);
        Self {
            pos: 0,
            split: false,
            local: [shared; 2],
            mean: [idle; 2],
            sum: [[0.0; 2]; 2],
            count: 0,
            sync: left.counters(),
            staged: [buffer(), buffer()],
            solved: [vec![0.0; max_solver_steps], vec![0.0; max_solver_steps]],
            gains: Vec::with_capacity(CHUNK),
            #[cfg(feature = "classab-research")]
            exchange: SUB_BLOCK,
        }
    }

    /// Solver samples between exchanges: [`SUB_BLOCK`] in playback.
    #[cfg(not(feature = "classab-research"))]
    #[inline(always)]
    fn exchange(&self) -> usize {
        SUB_BLOCK
    }

    #[cfg(feature = "classab-research")]
    #[inline(always)]
    fn exchange(&self) -> usize {
        self.exchange
    }

    /// A shorter exchange (research): 1 to [`SUB_BLOCK`] solver samples.
    #[cfg(feature = "classab-research")]
    pub(super) fn set_exchange(&mut self, samples: usize) {
        assert!((1..=SUB_BLOCK).contains(&samples) && self.pos == 0);
        self.exchange = samples;
    }

    /// Back to the joined state a fresh build starts from. Each lane keeps
    /// its cumulative counters.
    pub(super) fn reset(&mut self, left: &mut SolverLane) {
        let shared = *shared_supply(left).0;
        let idle = left.amp.shared_draw().1;
        self.pos = 0;
        self.split = false;
        self.local = [shared; 2];
        self.mean = [idle; 2];
        self.sum = [[0.0; 2]; 2];
        self.count = 0;
        self.sync = left.counters();
    }

    /// Start solving the lanes separately at the current sample, from the
    /// exact shared reservoir. The prediction starts from the joined draw.
    fn begin_split(&mut self, a: &SolverLane, b: &mut SolverLane, shared: Supply) {
        b.sync_feedback_state(a, self.sync);
        let draw = a.amp.shared_draw().0;
        self.split = true;
        self.local = [shared; 2];
        self.mean = [draw; 2];
        self.sum = [[0.0; 2]; 2];
        self.count = 0;
    }

    /// Fold a solved run into the shared reservoir and the sub-block sums;
    /// at a boundary, restart both copies from the exact reservoir.
    fn commit(&mut self, draws: [&[Rails]; 2], shared: &mut Supply, chassis: Chassis) {
        for (&a, &b) in draws[0].iter().zip(draws[1]) {
            shared.advance(total(a, b, chassis.idle), chassis.h);
            for (sum, draw) in self.sum.iter_mut().zip([a, b]) {
                *sum = total(*sum, draw, [0.0; 2]);
            }
        }
        self.count += draws[0].len();
        self.pos += draws[0].len();
        if self.pos == self.exchange() {
            self.pos = 0;
            let count = self.count as f64;
            self.mean = self.sum.map(|sum| sum.map(|x| x / count));
            self.local = [*shared; 2];
            self.sum = [[0.0; 2]; 2];
            self.count = 0;
        }
    }
}

// One request is in flight at a time: the callback posts the next only
// after reading the reply to the last.
#[derive(Clone, Copy)]
struct Request {
    len: usize,
    staged: [Staged; SUB_BLOCK],
    supply: Supply,
    other: Rails,
}

#[repr(align(64))]
struct Slot {
    lane: SolverLane,
    supply: Supply,
    output: [f64; SUB_BLOCK],
    draws: [Rails; SUB_BLOCK],
}

#[repr(C, align(64))]
struct Exchange {
    request: AtomicUsize,
    reply: AtomicUsize,
    payload: UnsafeCell<Request>,
    slots: [UnsafeCell<Slot>; 2],
}

// SAFETY: the callback writes the payload only while no request is
// outstanding, then publishes it with a release store of the request; the
// worker reads it after an acquire load. The worker writes only the slot of
// the request it is solving, distinct from the published one, and
// publishes it with a release store of the reply. The callback reads a
// slot only after an acquire load of the reply that published it. On
// cancellation the callback stops posting and reads only a published slot;
// a worker still running finishes the one pending request in the other
// slot. The callback seeds slot zero only while it owns the Lane.
unsafe impl Sync for Exchange {}

struct RightLane {
    exchange: Arc<Exchange>,
    chassis: Chassis,
}

impl LaneWork for RightLane {
    fn run(&mut self) {
        let exchange = &self.exchange;
        let mut last = 0;
        loop {
            let seq = exchange.request.load(Ordering::Acquire);
            if seq == STOP {
                return;
            }
            if seq == last {
                spin_loop();
                continue;
            }
            // SAFETY: see `Exchange`. The request is published and the
            // pending slot differs from the last published one.
            let (request, previous, next) = unsafe {
                (
                    *exchange.payload.get(),
                    &*exchange.slots[last % 2].get(),
                    &mut *exchange.slots[seq % 2].get(),
                )
            };
            next.lane.copy_feedback_state(&previous.lane);
            next.supply = request.supply;
            let len = request.len;
            solve_run(
                &mut next.lane,
                &request.staged[..len],
                &mut next.supply,
                request.other,
                self.chassis,
                &mut next.output[..len],
                &mut next.draws[..len],
            );
            exchange.reply.store(seq, Ordering::Release);
            last = seq;
        }
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum FeedbackWork {
    #[default]
    Normal,
    InlineFallback,
    TimedOut,
}

struct Configured {
    pool: Arc<LanePool>,
    exchange: Arc<Exchange>,
    lane: Lane<RightLane>,
    cooldown: usize,
    retry_blocks: usize,
    stable_blocks: usize,
    outcome: FeedbackWork,
    #[cfg(test)]
    wait: Option<Duration>,
}

/// The right lane's worker for a stereo Class AB chassis.
#[derive(Default)]
pub(super) struct Worker(Option<Box<Configured>>);

// A clone renders alone. The worker belongs to the chain that attached it.
impl Clone for Worker {
    fn clone(&self) -> Self {
        Self::default()
    }
}

impl fmt::Debug for Worker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClassAbWorker")
            .field("attached", &self.0.is_some())
            .finish()
    }
}

impl Worker {
    pub(super) fn configure(
        &mut self,
        pool: &Arc<LanePool>,
        left: &mut SolverLane,
        right: &SolverLane,
        idle_lanes: usize,
    ) {
        let (supply, h) = shared_supply(left);
        let supply = *supply;
        let idle = left.amp.shared_draw().1.map(|x| x * idle_lanes as f64);
        let exchange = Arc::new(Exchange {
            request: AtomicUsize::new(0),
            reply: AtomicUsize::new(0),
            payload: UnsafeCell::new(Request {
                len: 0,
                staged: [Staged::SILENT; SUB_BLOCK],
                supply,
                other: [0.0; 2],
            }),
            slots: std::array::from_fn(|_| {
                UnsafeCell::new(Slot {
                    lane: right.clone(),
                    supply,
                    output: [0.0; SUB_BLOCK],
                    draws: [[0.0; 2]; SUB_BLOCK],
                })
            }),
        });
        self.0 = Some(Box::new(Configured {
            pool: Arc::clone(pool),
            lane: Lane::new(RightLane {
                exchange: Arc::clone(&exchange),
                chassis: Chassis { idle, h },
            }),
            exchange,
            cooldown: 0,
            retry_blocks: RETRY_BLOCKS,
            stable_blocks: 0,
            outcome: FeedbackWork::Normal,
            #[cfg(test)]
            wait: None,
        }));
    }

    pub(super) fn take_outcome(&mut self) -> FeedbackWork {
        self.0
            .as_deref_mut()
            .map_or(FeedbackWork::Normal, |worker| {
                std::mem::take(&mut worker.outcome)
            })
    }

    /// Hand the right lane, at its checkpoint, to the worker for the rest
    /// of a callback of `frames` lasting `period`.
    fn begin(&mut self, right: &SolverLane, frames: usize, period: Duration) -> Option<Block<'_>> {
        let worker = self.0.as_deref_mut()?;
        if frames < MIN_WORKER_FRAMES {
            return None;
        }
        if worker.cooldown > 0 {
            worker.cooldown -= 1;
            worker.outcome = worker.outcome.max(FeedbackWork::InlineFallback);
            return None;
        }
        if !worker.pool.is_idle(0) || worker.lane.is_poisoned() || worker.lane.get_mut().is_none() {
            worker.outcome = worker.outcome.max(FeedbackWork::InlineFallback);
            return None;
        }
        // SAFETY: the chain owns the lane, so the worker holds no slot.
        unsafe { &mut *worker.exchange.slots[0].get() }
            .lane
            .copy_feedback_state(right);
        worker.exchange.request.store(0, Ordering::Relaxed);
        worker.exchange.reply.store(0, Ordering::Relaxed);
        if !worker.pool.submit(0, &mut worker.lane) {
            worker.outcome = worker.outcome.max(FeedbackWork::InlineFallback);
            return None;
        }
        let (wait, stall) = (period.mul_f64(WAIT_SHARE), period.mul_f64(STALL_SHARE));
        #[cfg(test)]
        let (wait, stall) = worker.wait.map_or((wait, stall), |wait| (wait, wait));
        Some(Block {
            worker,
            wait,
            stall,
            seq: 0,
        })
    }
}

/// A worker's share of one callback.
struct Block<'a> {
    worker: &'a mut Configured,
    /// What the callback may still spend waiting.
    wait: Duration,
    /// One wait this long is a stall.
    stall: Duration,
    seq: usize,
}

impl Block<'_> {
    fn post(&mut self, staged: &[Staged], supply: Supply, other: Rails) {
        let exchange = &self.worker.exchange;
        // SAFETY: no request is outstanding (see `Exchange`).
        let payload = unsafe { &mut *exchange.payload.get() };
        payload.len = staged.len();
        payload.staged[..staged.len()].copy_from_slice(staged);
        payload.supply = supply;
        payload.other = other;
        self.seq += 1;
        exchange.request.store(self.seq, Ordering::Release);
    }

    /// The published slot of the last completed request.
    fn committed(&self, seq: usize) -> &Slot {
        // SAFETY: `seq` was published and no later request is pending
        // into this slot (see `Exchange`).
        unsafe { &*self.worker.exchange.slots[seq % 2].get() }
    }

    /// The right lane's state at the last reply.
    fn right(&self) -> &SolverLane {
        &self.committed(self.seq).lane
    }

    /// Wait for the reply to the posted request (`Ok(true)`). On timeout,
    /// stop the worker, give `right` the last published checkpoint and
    /// return whether that checkpoint already includes the posted request.
    fn collect(&mut self, right: &mut SolverLane) -> Result<bool, bool> {
        let exchange = &self.worker.exchange;
        if exchange.reply.load(Ordering::Acquire) == self.seq {
            return Ok(true);
        }
        let start = Instant::now();
        loop {
            for _ in 0..QUICK_POLLS {
                if exchange.reply.load(Ordering::Acquire) == self.seq {
                    self.wait = self.wait.saturating_sub(start.elapsed());
                    return Ok(true);
                }
                spin_loop();
            }
            let now = Instant::now();
            let waited = now.duration_since(start);
            if waited >= self.stall || waited >= self.wait {
                return Err(self.abandon(right, waited >= self.stall));
            }
        }
    }

    #[cold]
    fn abandon(&mut self, right: &mut SolverLane, stalled: bool) -> bool {
        let completed = self.stop();
        let worker = &mut *self.worker;
        if stalled {
            worker.outcome = FeedbackWork::TimedOut;
            worker.cooldown = worker.retry_blocks;
            worker.retry_blocks = (2 * worker.retry_blocks).min(MAX_RETRY_BLOCKS);
            worker.stable_blocks = 0;
        } else {
            worker.outcome = worker.outcome.max(FeedbackWork::InlineFallback);
        }
        right.copy_feedback_state(&self.committed(completed).lane);
        completed == self.seq
    }

    /// End the block normally: the right lane takes the last reply.
    fn finish(self, right: &mut SolverLane) {
        let completed = self.stop();
        debug_assert_eq!(completed, self.seq);
        right.copy_feedback_state(&self.committed(completed).lane);
        let worker = &mut *self.worker;
        worker.stable_blocks = (worker.stable_blocks + 1).min(STABLE_BLOCKS);
        if worker.stable_blocks == STABLE_BLOCKS {
            worker.retry_blocks = RETRY_BLOCKS;
        }
    }

    fn stop(&self) -> usize {
        let exchange = &self.worker.exchange;
        exchange.request.store(STOP, Ordering::Release);
        exchange.reply.load(Ordering::Acquire)
    }
}

impl Drop for Block<'_> {
    /// A worker never outlives its block's requests, even on unwinding.
    fn drop(&mut self) {
        self.stop();
    }
}

impl CircuitStage {
    pub(crate) fn attach_feedback_worker(&mut self, pool: &Arc<LanePool>) {
        if self.is_feedback_chassis() {
            let idle_lanes = self.shared_rail_channels - 2;
            let [a, b] = self.chans.as_mut_slice() else {
                unreachable!("stereo chassis")
            };
            self.feedback_worker
                .configure(pool, &mut a.solver, &b.solver, idle_lanes);
        }
    }

    pub(crate) fn take_feedback_work(&mut self) -> FeedbackWork {
        self.feedback_worker.take_outcome()
    }

    /// Test hook: the callback's wait for the worker (each and in all), and
    /// no cooldown.
    #[cfg(test)]
    pub(crate) fn set_class_ab_wait_for_test(&mut self, wait: Option<Duration>) {
        if let Some(worker) = self.feedback_worker.0.as_deref_mut() {
            worker.wait = wait;
            worker.cooldown = 0;
        }
    }

    pub(super) fn new_class_ab(&mut self) {
        if self.is_feedback_chassis() {
            let steps = self.built.rest_rs.max_solver_steps(CHUNK);
            self.class_ab = Some(Box::new(ClassAb::new(&mut self.chans[0].solver, steps)));
        }
    }

    /// Both stereo Class AB lanes for one callback.
    pub(super) fn process_class_ab(&mut self, left: &mut [f64], right: &mut [f64]) {
        let frames = left.len().max(right.len());
        let idle_lanes = self.shared_rail_channels - 2;
        let Self {
            chans,
            built,
            calibration,
            follow,
            class_ab,
            feedback_worker,
            ..
        } = self;
        let state = class_ab.as_deref_mut().expect("Class AB coupling state");
        let [a, b] = chans.as_mut_slice() else {
            unreachable!("stereo chassis")
        };
        let idle = a.solver.amp.shared_draw().1.map(|x| x * idle_lanes as f64);
        let (shared, h) = shared_supply(&mut a.solver);
        let chassis = Chassis { idle, h };
        let mut shared = *shared;
        if !state.split && !a.solver.same_feedback_state(&b.solver) {
            state.begin_split(&a.solver, &mut b.solver, shared);
        }
        let controls = follow.as_ref().map(|f| (f.g, f.target, f.coef));
        let mut gains = (controls, controls);
        let frame_time = built.output_rate.recip();
        let period = Duration::from_secs_f64(frames as f64 / built.output_rate);
        // The worker is offered at most once per callback: at its start
        // when the lanes are already separate, so it wakes while the
        // callback stages its inputs, else at the first separate sub-block.
        let mut offer = Some(feedback_worker);
        let mut block: Option<Block<'_>> = None;
        if state.split
            && let Some(worker) = offer.take()
        {
            block = worker.begin(&b.solver, frames, period);
        }
        let mut draws = [[[0.0; 2]; SUB_BLOCK]; 2];
        for start in (0..frames).step_by(CHUNK) {
            let end = (start + CHUNK).min(frames);
            // Stage the chunk's solver inputs and output gains.
            state.staged.iter_mut().for_each(Vec::clear);
            state.gains.clear();
            let mut phase = a.rs.phase();
            for i in start..end {
                let (ga_in, ga_out) = a.next_gain(&mut gains.0);
                let (gb_in, gb_out) = b.next_gain(&mut gains.1);
                state.gains.push([ga_out, gb_out]);
                let calibrated = |sample: f64, gain: f64| {
                    let sample = if sample.is_finite() { sample } else { 0.0 };
                    sample * calibration.input * gain
                };
                let input = [
                    calibrated(left.get(i).copied().unwrap_or(0.0), ga_in),
                    calibrated(right.get(i).copied().unwrap_or(0.0), gb_in),
                ];
                let drives = a.source_drive.is_some().then(|| {
                    [
                        a.feedback_drive(i, input[0], frame_time),
                        b.feedback_drive(i, input[1], frame_time),
                    ]
                });
                let input = input.map(|sample| limit_source(sample, built.source_scale));
                let staged = &mut state.staged;
                a.rs.stage_pair(&mut b.rs, input, &mut phase, |u| {
                    for (c, lane) in staged.iter_mut().enumerate() {
                        lane.push(Staged {
                            input: u[c],
                            drive: drives.map(|d| d[c]),
                        });
                    }
                });
            }

            // Solve it.
            let n = state.staged[0].len();
            let mut t = 0;
            while t < n {
                let [l, r] = [state.staged[0][t], state.staged[1][t]];
                if !state.split {
                    if l.same(r) {
                        if let Some(drive) = l.drive {
                            a.solver.set_overload_drive(drive);
                            b.solver.set_overload_drive(drive);
                        }
                        let y = a.solver.sample_at_rail(l.input, Some(shared.rail()));
                        let draw = a.solver.amp.shared_draw().0;
                        shared.advance(total(draw, draw, idle), h);
                        state.solved[0][t] = y;
                        state.solved[1][t] = y;
                        state.pos = (state.pos + 1) % state.exchange();
                        t += 1;
                        continue;
                    }
                    state.begin_split(&a.solver, &mut b.solver, shared);
                } else if state.pos == 0 && l.same(r) {
                    // Rejoin at a boundary where the lanes match again.
                    let joined = match &block {
                        Some(block) => a.solver.same_feedback_state(block.right()),
                        None => a.solver.same_feedback_state(&b.solver),
                    };
                    if joined {
                        if let Some(block) = block.take() {
                            block.finish(&mut b.solver);
                        }
                        state.split = false;
                        state.sync = a.solver.counters();
                        continue;
                    }
                }
                if let Some(worker) = offer.take() {
                    block = worker.begin(&b.solver, frames, period);
                }
                let len = (state.exchange() - state.pos).min(n - t);
                let range = t..t + len;
                if let Some(worker) = &mut block {
                    worker.post(
                        &state.staged[1][range.clone()],
                        state.local[1],
                        state.mean[0],
                    );
                }
                solve_run(
                    &mut a.solver,
                    &state.staged[0][range.clone()],
                    &mut state.local[0],
                    state.mean[1],
                    chassis,
                    &mut state.solved[0][range.clone()],
                    &mut draws[0][..len],
                );
                let mut inline = true;
                let mut abandoned = false;
                if let Some(worker) = &mut block {
                    let replied = worker.collect(&mut b.solver).unwrap_or_else(|included| {
                        abandoned = true;
                        included
                    });
                    if replied {
                        let slot = worker.committed(worker.seq);
                        state.solved[1][range.clone()].copy_from_slice(&slot.output[..len]);
                        draws[1][..len].copy_from_slice(&slot.draws[..len]);
                        state.local[1] = slot.supply;
                        inline = false;
                    }
                }
                if abandoned {
                    block = None;
                }
                if inline {
                    solve_run(
                        &mut b.solver,
                        &state.staged[1][range.clone()],
                        &mut state.local[1],
                        state.mean[0],
                        chassis,
                        &mut state.solved[1][range.clone()],
                        &mut draws[1][..len],
                    );
                }
                state.commit([&draws[0][..len], &draws[1][..len]], &mut shared, chassis);
                t += len;
            }

            // Reconstruct the chunk's output frames.
            let mut k = 0;
            let solved = &state.solved;
            for (i, [ga, gb]) in (start..end).zip(state.gains.iter().copied()) {
                let [ya, yb] = a.rs.drain_pair(&mut b.rs, || {
                    k += 1;
                    [solved[0][k - 1], solved[1][k - 1]]
                });
                let out_a = a.finish_sample(built, ya, ga) * calibration.output;
                let out_b = b.finish_sample(built, yb, gb) * calibration.output;
                if let Some(y) = left.get_mut(i) {
                    *y = out_a;
                }
                if let Some(y) = right.get_mut(i) {
                    *y = out_b;
                }
            }
            debug_assert_eq!(k, n);
        }
        if let Some(block) = block {
            block.finish(&mut b.solver);
        }
        if !state.split {
            b.solver.sync_feedback_state(&a.solver, state.sync);
            state.sync = a.solver.counters();
        }
        *shared_supply(&mut a.solver).0 = shared;
        if let (Some(f), Some((gain, _, _))) = (follow, gains.0) {
            f.g = gain;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{HarmonicsCircuit, ss_feedback};
    use super::*;
    use audivane_protocol::{CircuitModel, CircuitSolverRate, LoadRef, ipc::ClassAbWorkCap};
    use std::f64::consts::TAU;

    const RATE: f64 = 48_000.0;

    fn stereo_class_ab(rate: f64, tier: CircuitSolverRate) -> CircuitStage {
        let model = HarmonicsCircuit {
            solver_rate: tier,
            line_input: None,
            input_network: None,
            model: CircuitModel::SsFeedback(ss_feedback::REFERENCE),
        };
        CircuitStage::new_wired(
            &model,
            &LoadRef::Resistor { ohm: 4.0 },
            None,
            None,
            rate,
            2,
            2,
        )
        .unwrap()
    }

    /// Identical channels, then a quadrature pair that ramps through the
    /// clip, then identical channels again on different lane states.
    fn signal(frames: usize, rate: f64, level: f64) -> [Vec<f64>; 2] {
        let tone = |n: usize, phase: f64| {
            let ramp = (n as f64 / (0.02 * rate)).min(1.0);
            level * ramp * (TAU * 1_000.0 * n as f64 / rate + phase).sin()
        };
        let split = 301;
        let rejoin = frames * 3 / 4;
        let left = (0..frames).map(|n| tone(n, 0.0)).collect();
        let right = (0..frames)
            .map(|n| {
                let phase = if (split..rejoin).contains(&n) {
                    1.3
                } else {
                    0.0
                };
                tone(n, phase)
            })
            .collect();
        [left, right]
    }

    /// Everything that decides the stage's future output.
    fn fingerprint(stage: &CircuitStage) -> Vec<u64> {
        let state = stage.class_ab.as_deref().unwrap();
        let [a, b] = stage.chans.as_slice() else {
            unreachable!()
        };
        assert!(a.solver.same_feedback_state(&a.solver.clone()));
        let (phase, rails) = stage.feedback_supply();
        let mut bits = vec![phase.to_bits(), state.pos as u64, u64::from(state.split)];
        bits.extend(rails.map(f64::to_bits));
        bits.extend(state.local.iter().flat_map(|s| s.rail()).map(f64::to_bits));
        bits.extend(
            state
                .mean
                .iter()
                .chain(&state.sum)
                .flatten()
                .map(|x| x.to_bits()),
        );
        bits.push(state.count as u64);
        let stats = |lane: &SolverLane| {
            let s = lane.amp.stats();
            [
                s.full,
                s.halves,
                s.quarters,
                s.iters,
                s.clipped,
                lane.skipped,
                lane.failed,
            ]
        };
        bits.extend(stats(&a.solver));
        bits.extend(stats(&b.solver));
        bits.extend([a.solver.credit.to_bits(), b.solver.credit.to_bits()]);
        bits.push(stage.solve_stats().clipped);
        bits
    }

    #[derive(Clone, Copy)]
    enum Mode {
        Inline,
        Worker,
        /// The worker sleeps before its job on these callbacks.
        Stalled,
        /// The wait for each reply is a few microseconds, varied by
        /// callback, so timeouts land throughout the exchange.
        Hurried,
    }

    fn render(
        mut stage: CircuitStage,
        input: &[Vec<f64>; 2],
        block: usize,
        mode: Mode,
    ) -> ([Vec<f64>; 2], Vec<u64>, usize) {
        let pool = LanePool::spawn(1, |_| ()).unwrap();
        assert!(pool.wait_started(Duration::from_secs(1)));
        if !matches!(mode, Mode::Inline) {
            stage.attach_feedback_worker(&pool);
        }
        let mut out = input.clone();
        let mut timeouts = 0;
        let [left, right] = &mut out;
        for (i, (l, r)) in left
            .chunks_mut(block)
            .zip(right.chunks_mut(block))
            .enumerate()
        {
            match mode {
                Mode::Stalled => {
                    // The callback's own deadline share; no cooldown.
                    stage.set_class_ab_wait_for_test(None);
                    if i % 5 == 2 {
                        pool.stall_next(0, Duration::from_millis(3));
                    }
                }
                Mode::Hurried => stage.set_class_ab_wait_for_test(Some(Duration::from_nanos(
                    [0, 300, 1_000, 3_000, 10_000, 30_000][i % 6],
                ))),
                Mode::Worker => {
                    // A busy test runner must not time out a healthy worker.
                    stage.set_class_ab_wait_for_test(Some(Duration::from_secs(5)));
                }
                Mode::Inline => {}
            }
            stage.process(&mut [l, r]);
            timeouts += usize::from(stage.take_feedback_work() != FeedbackWork::Normal);
            // Let a late worker finish before the next callback, so the
            // next one can use it.
            let until = Instant::now() + Duration::from_secs(1);
            while !pool.is_idle(0) && Instant::now() < until {
                std::thread::yield_now();
            }
        }
        let bits = fingerprint(&stage);
        (out, bits, timeouts)
    }

    fn assert_same(
        name: &str,
        got: &([Vec<f64>; 2], Vec<u64>, usize),
        want: &([Vec<f64>; 2], Vec<u64>, usize),
    ) {
        for lane in 0..2 {
            for (n, (a, b)) in got.0[lane].iter().zip(&want.0[lane]).enumerate() {
                assert_eq!(
                    a.to_bits(),
                    b.to_bits(),
                    "{name}: lane {lane}, frame {n}: {a} vs {b}"
                );
            }
        }
        assert_eq!(got.1, want.1, "{name}: final state");
    }

    /// The worker, an inline render, a late worker and workers abandoned at
    /// any point in the exchange give the same bits, at both work caps.
    /// Different callback sizes match here too, but not in general: the
    /// borrowing allowance resets every callback, so where borrowing binds
    /// at a rail step the output can depend on where callbacks fall.
    #[test]
    fn lanes_match_across_threads_timeouts_and_callback_sizes() {
        for (cap, level) in [
            (ClassAbWorkCap::Extended, 1.5),
            (ClassAbWorkCap::Reduced, 2.2),
        ] {
            let mut stage = stereo_class_ab(RATE, CircuitSolverRate::Standard);
            stage.set_class_ab_work_cap(cap);
            let input = signal(9_600, RATE, level);
            let want = render(stage.clone(), &input, 128, Mode::Inline);
            assert!(want.1[2] == 1, "the lanes split");
            assert!(*want.1.last().unwrap() > 0, "the test clips");
            let worker = render(stage.clone(), &input, 128, Mode::Worker);
            assert_same("worker", &worker, &want);
            assert_eq!(worker.2, 0);
            let stalled = render(stage.clone(), &input, 128, Mode::Stalled);
            assert_same("stalled", &stalled, &want);
            assert!(stalled.2 > 0, "the stalls time out");
            let hurried = render(stage.clone(), &input, 128, Mode::Hurried);
            assert_same("hurried", &hurried, &want);
            assert!(hurried.2 > 0, "the short waits time out");
            for block in [131, 1024, 2048] {
                let name = format!("{block} frames");
                assert_same(
                    &name,
                    &render(stage.clone(), &input, block, Mode::Inline),
                    &want,
                );
                assert_same(
                    &name,
                    &render(stage.clone(), &input, block, Mode::Worker),
                    &want,
                );
            }
        }
    }

    /// Research exchange lengths: 16 is playback's coupling, and a shorter
    /// length couples differently but stays deterministic across threads
    /// and stalls.
    #[cfg(feature = "classab-research")]
    #[test]
    fn research_exchange_lengths() {
        let stage = stereo_class_ab(RATE, CircuitSolverRate::Standard);
        let input = signal(9_600, RATE, 1.5);
        let want = render(stage.clone(), &input, 128, Mode::Inline);
        let with = |samples| {
            let mut stage = stage.clone();
            stage.class_ab.as_deref_mut().unwrap().set_exchange(samples);
            stage
        };
        assert_same("16", &render(with(16), &input, 128, Mode::Inline), &want);
        for samples in [1, 2, 4, 8] {
            let inline = render(with(samples), &input, 128, Mode::Inline);
            assert_ne!(inline.0, want.0, "{samples}: a different coupling");
            let worker = render(with(samples), &input, 128, Mode::Worker);
            assert_same(&format!("{samples}, worker"), &worker, &inline);
            let stalled = render(with(samples), &input, 128, Mode::Stalled);
            assert_same(&format!("{samples}, stalled"), &stalled, &inline);
        }
    }

    /// Identical channels share one solve and never wake the worker.
    #[test]
    fn identical_channels_share_one_solve() {
        let stage = stereo_class_ab(RATE, CircuitSolverRate::Standard);
        let tone: Vec<f64> = (0..4_800)
            .map(|n| 1.2 * (TAU * 1_000.0 * n as f64 / RATE).sin())
            .collect();
        let input = [tone.clone(), tone];
        let (out, bits, timeouts) = render(stage, &input, 128, Mode::Worker);
        assert_eq!(out[0], out[1]);
        assert_eq!(bits[2], 0, "still joined");
        assert_eq!(timeouts, 0);
    }

    /// A solver rate below the output rate stages and drains whole
    /// decimation groups across callbacks.
    #[test]
    fn a_downsampling_solver_rate_matches_across_modes() {
        let stage = stereo_class_ab(384_000.0, CircuitSolverRate::Standard);
        let input = signal(19_200, 384_000.0, 1.2);
        let want = render(stage.clone(), &input, 128, Mode::Inline);
        assert_same(
            "worker",
            &render(stage.clone(), &input, 128, Mode::Worker),
            &want,
        );
        assert_same(
            "131",
            &render(stage.clone(), &input, 131, Mode::Inline),
            &want,
        );
    }

    /// Reset keeps each lane's cumulative counters: a lane that clipped
    /// alone does not hand its counts to the other.
    #[test]
    fn reset_keeps_each_lanes_counters() {
        let mut stage = stereo_class_ab(RATE, CircuitSolverRate::Standard);
        let [mut l, _] = signal(4_800, RATE, 2.2);
        let mut r = vec![0.0; l.len()];
        stage.process(&mut [&mut l, &mut r]);
        let before = stage.solve_stats();
        assert!(before.clipped > 0);
        stage.reset();
        stage.process(&mut [&mut [0.0][..], &mut [0.0][..]]);
        let after = stage.solve_stats();
        assert_eq!(after.clipped, before.clipped);
        assert_eq!(after.skipped, before.skipped);
        assert_eq!(after.failed, before.failed);
    }

    /// Reset returns the coupling to the joined state of a fresh build.
    #[test]
    fn reset_restores_a_fresh_build() {
        let fresh = stereo_class_ab(RATE, CircuitSolverRate::Standard);
        let input = signal(4_800, RATE, 1.2);
        let mut used = fresh.clone();
        let [mut l, mut r] = input.clone();
        used.process(&mut [&mut l, &mut r]);
        used.reset();
        // Solver statistics are cumulative; compare the output.
        let want = render(fresh, &input, 128, Mode::Inline).0;
        assert_eq!(render(used, &input, 128, Mode::Inline).0, want);
    }
}
