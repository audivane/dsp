//! The chassis scheduler: both stereo lanes of a circuit whose channels
//! share one supply. Shared circuits cap at two playback channels; a
//! chassis built for more counts the others as idle lanes at their rest
//! draw. Mono playback never reaches the scheduler: its lane runs alone and
//! counts the idle partner the same way.
//!
//! Every callback stages a chunk of solver inputs and output gains for both
//! lanes, solves the chunk, then rebuilds the output frames from it. The
//! circuit's policy sets the coupling at build ([`super::policy::Coupling`]):
//!
//! - **Every sample**: each solver sample reads the
//!   rail, steps both lanes, and advances the supply by both lanes' draws
//!   and the idle lanes' in order.
//! - **By sub-block**: Class AB exchanges every [`SUB_BLOCK`] solver samples.
//!   Cathode-bias SET and push-pull triode exchange every [`TUBE_SUB_BLOCK`].
//!   Where the rate and filter capacitance allow, push-pull pentode uses
//!   the same interval and fixed-bias SET exchanges every two samples.
//!
//! # Sub-blocks
//!
//! Each lane solves its own samples with the scalar solve, against a local
//! copy of the shared reservoir pair (a tube amp's one B+ supply). Within a
//! sub-block a lane advances its copy with its own draw, exactly, plus the
//! other lane's mean draw over the previous sub-block and the idle chassis
//! lanes. At each boundary the shared reservoir replays both lanes'
//! committed draws in sample order, so the shared state is exact there, and
//! both copies restart from it.
//!
//! Boundaries fall at multiples of the sub-block in the solver-sample
//! stream, not in the callback. A sub-block that a callback ends inside
//! continues in the next one: the local copies, partial sums and position
//! carry over, and the shared reservoir has replayed every committed
//! sample. Output therefore does not depend on how the stream is cut into
//! callbacks, apart from the per-callback borrowing ledger the amp keeps
//! ([`super::ss_feedback::FeedbackAmp::begin_callback`]). A live edit that
//! hands the lanes a playing supply restarts the copies from it.
//!
//! While two Class AB lanes hold the same state and see the same solver
//! input, one solve serves both and the reservoir takes twice its draw,
//! exactly. The lanes split at the first different input and rejoin only at
//! a boundary where their states and next inputs match again. Tube lanes
//! always solve separately, as they do when coupled every sample.
//!
//! With a worker attached ([`exchange`]), the callback thread solves the
//! left lane and the worker solves the right, one sub-block per request. A
//! lane's sub-block is a pure function of its checkpoint, its staged
//! inputs, its local reservoir and the prediction, so the worker, the
//! callback thread and an inline replay give the same bits. A worker that
//! stalls is abandoned: the callback recomputes the pending sub-block, and
//! the rest of the callback, from the last checkpoint the worker
//! published. The callback stops the worker once the last sub-block is
//! solved, before it rebuilds the output frames, so the lane is usually
//! back for the next callback; if not, that callback solves both lanes
//! inline.

mod exchange;
#[cfg(test)]
mod tests;

use self::exchange::Block;
pub(super) use self::exchange::Worker;
use super::admission::FeedbackWork;
use super::channel::SolverLane;
use super::policy::Coupling;
use super::shared_supply::Counters;
use super::source::{OverloadDrive, limit_source};
use super::{Amp, CircuitStage};
use super::{pp_pentode, se_triode, ss_feedback};
use crate::chain::workers::LanePool;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

type Rails = [f64; 2];

/// Solver samples between exact reconciliations of the shared reservoir,
/// and the most any chassis uses.
pub(super) const SUB_BLOCK: usize = 16;
/// The tube chassis's sub-block. Against coupling every sample, the
/// worst music peak difference is about -100 dBFS.
pub(super) const TUBE_SUB_BLOCK: usize = 4;
/// Output frames staged at once. Longer callbacks run in several chunks
/// with the same result.
const CHUNK: usize = 1024;

#[derive(Clone, Copy, Debug, PartialEq)]
struct Staged {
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

/// The draw of the chassis's idle lanes.
#[derive(Clone, Copy)]
struct Chassis {
    idle: Rails,
}

/// A sub-block chassis's supply, as the exact shared state or one lane's
/// local copy.
#[derive(Clone, Copy, Debug)]
enum Supply {
    /// The Class AB reservoir pair and the solver step.
    Feedback(ss_feedback::Supply, f64),
    SeTriode(se_triode::ChassisRail),
    /// The push-pull amps' CLC and the solver step.
    PushPull(pp_pentode::supply::Supply, f64),
}

impl Supply {
    /// The supply the left lane owns.
    fn of(lane: &mut SolverLane) -> Self {
        match &mut lane.amp {
            Amp::SsFeedback(amp) => {
                let (supply, h) = amp.supply_mut();
                Self::Feedback(*supply, h)
            }
            Amp::SeTriode(amp) => Self::SeTriode(amp.chassis_rail().expect("a shared SET rail")),
            Amp::PpTriode(amp) => {
                let (supply, h) = amp.chassis_supply();
                Self::PushPull(supply, h)
            }
            Amp::PpPentode(amp) => {
                let (supply, h) = amp.chassis_supply();
                Self::PushPull(supply, h)
            }
            _ => unreachable!("a split chassis lane"),
        }
    }

    /// Back to the left lane.
    fn store(&self, lane: &mut SolverLane) {
        match (&mut lane.amp, self) {
            (Amp::SsFeedback(amp), Self::Feedback(supply, _)) => *amp.supply_mut().0 = *supply,
            (Amp::SeTriode(amp), Self::SeTriode(rail)) => amp.set_chassis_rail(rail),
            (Amp::PpPentode(amp), Self::PushPull(supply, _)) => amp.set_chassis_supply(supply),
            (Amp::PpTriode(amp), Self::PushPull(supply, _)) => amp.set_chassis_supply(supply),
            _ => unreachable!("a split chassis lane"),
        }
    }

    #[inline]
    fn rail(&self) -> Rails {
        match self {
            Self::Feedback(supply, _) => supply.rail(),
            Self::SeTriode(rail) => [rail.rail(), 0.0],
            Self::PushPull(supply, _) => [supply.rail(), 0.0],
        }
    }

    /// One solver sample at the chassis's total draw.
    #[inline]
    fn advance(&mut self, draw: Rails) {
        match self {
            Self::Feedback(supply, h) => supply.advance(draw, *h),
            Self::SeTriode(rail) => rail.advance(draw[0]),
            Self::PushPull(supply, h) => supply.advance(draw[0], *h, *h),
        }
    }
}

#[inline]
fn total(own: Rails, other: Rails, idle: Rails) -> Rails {
    std::array::from_fn(|i| own[i] + other[i] + idle[i])
}

#[derive(Clone, Copy)]
struct Prediction {
    other: Rails,
    /// Only a partial run carries its local reservoir into the next run.
    carry: bool,
}

/// One lane's run of samples against its local reservoir, which advances
/// with the lane's own draw plus `other` and the idle lanes. Writes each sample's
/// output and draw.
fn solve_run(
    lane: &mut SolverLane,
    staged: &[Staged],
    supply: &mut Supply,
    prediction: Prediction,
    chassis: Chassis,
    output: &mut [f64],
    draws: &mut [Rails],
) {
    let mut samples = staged.iter().zip(output).zip(draws);
    // At a boundary commit replaces both local supplies. Keep the final
    // draw for the exact replay, but omit its unused prediction.
    let last = if prediction.carry {
        None
    } else {
        samples.next_back()
    };
    let mut solve = |entry: &Staged, out: &mut f64, draw: &mut Rails, supply: &Supply| {
        if let Some(drive) = entry.drive {
            lane.set_overload_drive(drive);
        }
        *out = lane.sample_at_rail(entry.input, Some(supply.rail()));
        *draw = lane.amp.shared_draw().0;
    };
    for ((entry, out), draw) in samples {
        solve(entry, out, draw, supply);
        supply.advance(total(*draw, prediction.other, chassis.idle));
    }
    if let Some(((entry, out), draw)) = last {
        solve(entry, out, draw, supply);
    }
}

/// Both lanes coupled every sample: each solver sample reads the left
/// lane's rail, steps both lanes against it, and advances the supply by
/// both draws and the idle lanes' in order.
fn solve_each_sample(
    a: &mut SolverLane,
    b: &mut SolverLane,
    staged: &[Vec<Staged>; 2],
    solved: &mut [Vec<f64>; 2],
    idle_lanes: usize,
) {
    let [solved_a, solved_b] = solved;
    let inputs = staged[0].iter().zip(&staged[1]);
    for ((l, r), (ya, yb)) in inputs.zip(solved_a.iter_mut().zip(solved_b.iter_mut())) {
        let rail = a.amp.rail_voltage().expect("shared chassis rail");
        for (lane, entry) in [(&mut *a, l), (&mut *b, r)] {
            if let Some(drive) = entry.drive {
                lane.set_overload_drive(drive);
            }
        }
        *ya = a.sample_at_rail(l.input, Some(rail));
        *yb = b.sample_at_rail(r.input, Some(rail));
        let (own, idle) = a.amp.shared_draw();
        let (other, _) = b.amp.shared_draw();
        let idle = idle.map(|x| x * idle_lanes as f64);
        a.amp.advance_rail(total(own, other, idle));
    }
}

/// The exchange state of a chassis coupled by sub-block. Part of the
/// signal state: a clone renders the same samples.
#[derive(Clone, Copy)]
struct SubBlocks {
    /// Solver samples since the last boundary.
    pos: usize,
    /// Solver samples between boundaries, at most [`SUB_BLOCK`].
    exchange: usize,
    /// One solve may serve both lanes (Class AB).
    joins: bool,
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
}

impl SubBlocks {
    fn new(left: &mut SolverLane, exchange: usize, joins: bool) -> Self {
        let mut state = Self {
            pos: 0,
            exchange,
            joins,
            split: !joins,
            local: [Supply::of(left); 2],
            mean: [[0.0; 2]; 2],
            sum: [[0.0; 2]; 2],
            count: 0,
            sync: Counters::default(),
        };
        state.reset(left);
        state
    }

    /// Solver samples between exchanges.
    #[inline(always)]
    fn exchange(&self) -> usize {
        self.exchange
    }

    /// Back to the state a fresh build starts from: Class AB lanes joined,
    /// tube lanes separate. Each lane keeps its cumulative counters.
    fn reset(&mut self, left: &mut SolverLane) {
        let shared = Supply::of(left);
        let idle = left.amp.shared_draw().1;
        self.pos = 0;
        self.split = !self.joins;
        self.local = [shared; 2];
        self.mean = [idle; 2];
        self.sum = [[0.0; 2]; 2];
        self.count = 0;
        if self.joins {
            self.sync = left.counters();
        }
    }

    /// Restart the exchange of split lanes at the current sample from the
    /// left lane's supply and both lanes' last draws.
    fn restart(&mut self, left: &mut SolverLane, right: &SolverLane) {
        debug_assert!(self.split);
        self.pos = 0;
        self.local = [Supply::of(left); 2];
        self.mean = [left.amp.shared_draw().0, right.amp.shared_draw().0];
        self.sum = [[0.0; 2]; 2];
        self.count = 0;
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
            shared.advance(total(a, b, chassis.idle));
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

/// One callback of a sub-block chassis: the exact shared reservoir, the
/// worker's share and the draws of the run in flight.
struct Exchanged<'a> {
    blocks: &'a mut SubBlocks,
    shared: Supply,
    chassis: Chassis,
    /// The worker is offered at most once per callback: at its start when
    /// the lanes are already separate, so it wakes while the callback
    /// stages its inputs, else at the first separate sub-block.
    offer: Option<&'a mut Worker>,
    block: Option<Block<'a>>,
    frames: usize,
    period: Duration,
    draws: [[Rails; SUB_BLOCK]; 2],
}

impl<'a> Exchanged<'a> {
    fn begin(
        blocks: &'a mut SubBlocks,
        a: &mut SolverLane,
        b: &mut SolverLane,
        worker: &'a mut Worker,
        idle_lanes: usize,
        frames: usize,
        period: Duration,
    ) -> Self {
        let idle = a.amp.shared_draw().1.map(|x| x * idle_lanes as f64);
        let shared = Supply::of(a);
        if !blocks.split && !a.same_feedback_state(b) {
            blocks.begin_split(a, b, shared);
        }
        let mut run = Self {
            blocks,
            shared,
            chassis: Chassis { idle },
            offer: Some(worker),
            block: None,
            frames,
            period,
            draws: [[[0.0; 2]; SUB_BLOCK]; 2],
        };
        if run.blocks.split {
            run.offer_worker(b);
        }
        run
    }

    fn offer_worker(&mut self, b: &SolverLane) {
        if let Some(worker) = self.offer.take() {
            self.block = worker.begin(b, self.frames, self.period);
        }
    }

    /// Solve one staged chunk.
    fn solve(
        &mut self,
        a: &mut SolverLane,
        b: &mut SolverLane,
        staged: &[Vec<Staged>; 2],
        solved: &mut [Vec<f64>; 2],
    ) {
        let n = staged[0].len();
        let mut t = 0;
        while t < n {
            let [l, r] = [staged[0][t], staged[1][t]];
            let state = &mut *self.blocks;
            if !state.split {
                if l.same(r) {
                    if let Some(drive) = l.drive {
                        a.set_overload_drive(drive);
                        b.set_overload_drive(drive);
                    }
                    let y = a.sample_at_rail(l.input, Some(self.shared.rail()));
                    let draw = a.amp.shared_draw().0;
                    self.shared.advance(total(draw, draw, self.chassis.idle));
                    solved[0][t] = y;
                    solved[1][t] = y;
                    state.pos = (state.pos + 1) % state.exchange();
                    t += 1;
                    continue;
                }
                state.begin_split(a, b, self.shared);
            } else if state.joins && state.pos == 0 && l.same(r) {
                // Rejoin at a boundary where the lanes match again.
                let joined = match &self.block {
                    Some(block) => a.same_feedback_state(block.right()),
                    None => a.same_feedback_state(b),
                };
                if joined {
                    if let Some(block) = self.block.take() {
                        block.finish(b);
                    }
                    state.split = false;
                    state.sync = a.counters();
                    continue;
                }
            }
            self.offer_worker(b);
            let state = &mut *self.blocks;
            let len = (state.exchange() - state.pos).min(n - t);
            let range = t..t + len;
            let carry = state.pos + len < state.exchange();
            let right = Prediction {
                other: state.mean[0],
                carry,
            };
            if let Some(worker) = &mut self.block {
                worker.post(&staged[1][range.clone()], &state.local[1], right);
            }
            solve_run(
                a,
                &staged[0][range.clone()],
                &mut state.local[0],
                Prediction {
                    other: state.mean[1],
                    carry,
                },
                self.chassis,
                &mut solved[0][range.clone()],
                &mut self.draws[0][..len],
            );
            let mut reply = None;
            let mut abandoned = false;
            if let Some(worker) = &mut self.block {
                let replied = worker.collect(b).unwrap_or_else(|included| {
                    abandoned = true;
                    included
                });
                if replied {
                    let slot = worker.committed(worker.seq);
                    solved[1][range.clone()].copy_from_slice(&slot.output[..len]);
                    if carry {
                        state.local[1] = slot.supply;
                    }
                    reply = Some(&slot.draws[..len]);
                    #[cfg(feature = "test-worker-sync")]
                    worker
                        .worker
                        .pool
                        .stats()
                        .test_feedback_replies
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
            }
            // Consume a published slot before posting again or dropping the block.
            let right_draws = if let Some(draws) = reply {
                draws
            } else {
                solve_run(
                    b,
                    &staged[1][range.clone()],
                    &mut state.local[1],
                    right,
                    self.chassis,
                    &mut solved[1][range.clone()],
                    &mut self.draws[1][..len],
                );
                &self.draws[1][..len]
            };
            state.commit(
                [&self.draws[0][..len], right_draws],
                &mut self.shared,
                self.chassis,
            );
            if abandoned {
                self.block = None;
            }
            t += len;
        }
    }

    /// Stop the worker as soon as the last request is in, so it hands the
    /// lane back while the callback rebuilds its output.
    fn stop_worker(&mut self, b: &mut SolverLane) {
        if let Some(block) = self.block.take() {
            block.finish(b);
        }
    }

    fn end(mut self, a: &mut SolverLane, b: &mut SolverLane) {
        self.stop_worker(b);
        if !self.blocks.split {
            b.sync_feedback_state(a, self.blocks.sync);
            self.blocks.sync = a.counters();
        }
        self.shared.store(a);
    }
}

/// The coupling state and per-chunk scratch of a stereo chassis.
pub(super) struct Scheduler {
    /// The exchange of a chassis coupled by sub-block; `None` couples every
    /// sample.
    blocks: Option<SubBlocks>,
    staged: [Vec<Staged>; 2],
    solved: [Vec<f64>; 2],
    gains: Vec<[f64; 2]>,
}

// A clone keeps the scratch capacity, so it renders without allocating.
impl Clone for Scheduler {
    fn clone(&self) -> Self {
        let buffer = |v: &Vec<Staged>| {
            let mut copy = Vec::with_capacity(v.capacity());
            copy.extend_from_slice(v);
            copy
        };
        let mut gains = Vec::with_capacity(self.gains.capacity());
        gains.extend_from_slice(&self.gains);
        Self {
            blocks: self.blocks,
            staged: self.staged.each_ref().map(buffer),
            solved: self.solved.clone(),
            gains,
        }
    }
}

impl fmt::Debug for Scheduler {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let blocks = self.blocks.as_ref();
        f.debug_struct("ChassisScheduler")
            .field("sub_block", &blocks.map(|b| b.exchange))
            .field("pos", &blocks.map(|b| b.pos))
            .field("split", &blocks.map(|b| b.split))
            .finish_non_exhaustive()
    }
}

impl Scheduler {
    fn new(left: &mut SolverLane, max_solver_steps: usize, coupling: Coupling) -> Self {
        let buffer = || Vec::with_capacity(max_solver_steps);
        let blocks = match coupling {
            Coupling::Exchange { samples, joins } => Some(SubBlocks::new(left, samples, joins)),
            Coupling::EverySample | Coupling::Independent => None,
        };
        Self {
            blocks,
            staged: [buffer(), buffer()],
            solved: [vec![0.0; max_solver_steps], vec![0.0; max_solver_steps]],
            gains: Vec::with_capacity(CHUNK),
        }
    }

    /// Another Class AB exchange (research and tests): 1 to [`SUB_BLOCK`]
    /// solver samples.
    #[cfg(any(test, feature = "classab-research"))]
    pub(super) fn set_exchange(&mut self, samples: usize) {
        let blocks = self.blocks.as_mut().expect("a sub-block chassis");
        assert!((1..=SUB_BLOCK).contains(&samples) && blocks.pos == 0);
        blocks.exchange = samples;
    }

    /// Back to the state a fresh build starts from. Each lane keeps its
    /// cumulative counters.
    pub(super) fn reset(&mut self, left: &mut SolverLane) {
        if let Some(blocks) = &mut self.blocks {
            blocks.reset(left);
        }
    }

    /// Restart the exchange of split lanes at the current sample from the
    /// left lane's supply and both lanes' last draws: after the lanes take
    /// a playing chassis's supply ([`CircuitStage::inherit_rectified_state`]).
    pub(super) fn restart(&mut self, left: &mut SolverLane, right: &SolverLane) {
        if let Some(blocks) = &mut self.blocks {
            blocks.restart(left, right);
        }
    }

    /// Continue `old`'s exchange, of a chassis with the same build, in the
    /// existing buffers.
    pub(super) fn continue_from(&mut self, old: &Self) {
        if let (Some(blocks), Some(old)) = (&mut self.blocks, &old.blocks) {
            debug_assert_eq!(blocks.exchange, old.exchange);
            *blocks = *old;
        }
    }
}

impl CircuitStage {
    /// A stereo chassis whose policy lets a worker take its right lane.
    pub(crate) fn splits_lanes(&self) -> bool {
        self.chassis.is_some() && self.policy.chassis_worker
    }

    /// The right lane's worker for a split stereo chassis.
    pub(crate) fn attach_feedback_worker(&mut self, pool: &Arc<LanePool>) {
        if self.splits_lanes() {
            let idle_lanes = self.shared_rail_channels - 2;
            let [a, b] = self.chans.as_mut_slice() else {
                unreachable!("stereo chassis")
            };
            self.feedback_worker
                .configure(pool, &mut a.solver, &b.solver, idle_lanes);
        }
    }

    pub(crate) fn take_feedback_work(&mut self) -> FeedbackWork {
        self.feedback_worker
            .take_outcome()
            .max(self.line_worker.take_outcome())
    }

    pub(super) fn new_chassis(&mut self) {
        self.chassis = None;
        if self.shares_channel_state() {
            let steps = self.built.rest_rs.max_solver_steps(CHUNK);
            let coupling = self.policy.coupling;
            let state = Scheduler::new(&mut self.chans[0].solver, steps, coupling);
            self.chassis = Some(Box::new(state));
        }
    }

    /// The shared supply's rail, from the left lane (tests).
    #[cfg(test)]
    fn chassis_rail(&self) -> Rails {
        Supply::of(&mut self.chans[0].solver.clone()).rail()
    }

    /// Both stereo lanes of a shared-supply chassis for one callback.
    pub(super) fn process_chassis(&mut self, left: &mut [f64], right: &mut [f64]) {
        let frames = left.len().max(right.len());
        let idle_lanes = self.shared_rail_channels - 2;
        let Self {
            chans,
            built,
            calibration,
            follow,
            chassis,
            feedback_worker,
            ..
        } = self;
        let Scheduler {
            blocks,
            staged,
            solved,
            gains: chunk_gains,
        } = chassis.as_deref_mut().expect("chassis scheduler");
        let [a, b] = chans.as_mut_slice() else {
            unreachable!("stereo chassis")
        };
        let controls = follow.as_ref().map(|f| (f.g, f.target, f.coef));
        let mut gains = (controls, controls);
        let frame_time = built.output_rate.recip();
        let period = Duration::from_secs_f64(frames as f64 / built.output_rate);
        let mut exchanged = blocks.as_mut().map(|blocks| {
            Exchanged::begin(
                blocks,
                &mut a.solver,
                &mut b.solver,
                feedback_worker,
                idle_lanes,
                frames,
                period,
            )
        });
        for start in (0..frames).step_by(CHUNK) {
            let end = (start + CHUNK).min(frames);
            // Stage the chunk's solver inputs and output gains.
            staged.iter_mut().for_each(Vec::clear);
            chunk_gains.clear();
            let mut phase = a.rs.phase();
            for i in start..end {
                let (ga_in, ga_out) = a.next_gain(&mut gains.0);
                let (gb_in, gb_out) = b.next_gain(&mut gains.1);
                chunk_gains.push([ga_out, gb_out]);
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
            match &mut exchanged {
                Some(run) => {
                    run.solve(&mut a.solver, &mut b.solver, staged, solved);
                    if end == frames {
                        run.stop_worker(&mut b.solver);
                    }
                }
                None => solve_each_sample(&mut a.solver, &mut b.solver, staged, solved, idle_lanes),
            }

            // Reconstruct the chunk's output frames.
            let mut k = 0;
            for (i, [ga, gb]) in (start..end).zip(chunk_gains.iter().copied()) {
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
            debug_assert_eq!(k, staged[0].len());
        }
        if let Some(run) = exchanged {
            run.end(&mut a.solver, &mut b.solver);
        }
        if let (Some(f), Some((gain, _, _))) = (follow, gains.0) {
            f.g = gain;
        }
    }
}
