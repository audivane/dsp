//! The worker exchange of a split chassis: the right lane's sub-blocks on a
//! [`LanePool`] worker, one request in flight.
//!
//! The callback posts a sub-block's staged inputs, the right lane's local
//! supply and the prediction, and the worker solves it from the checkpoint
//! of its last reply into the other of two preallocated slots. A reply is a
//! checkpoint only once the callback accepts it. A worker that stalls is
//! abandoned: the callback takes the last published checkpoint and replays
//! the rest inline. The callback sends STOP after its final request, so the
//! worker hands the lane back while the callback rebuilds its output. The
//! slots are reused only after that full hand-back: a busy or poisoned lane
//! runs inline. When the worker may take a callback, and how long the
//! callback waits for it, is the shared admission policy's
//! ([`super::super::admission`]).

use super::{Chassis, Prediction, Rails, SUB_BLOCK, Staged, Supply, solve_run};
use crate::chain::workers::{Lane, LanePool, LaneWork};
use crate::harmonics::circuit::admission::{Admission, FeedbackWork};
use crate::harmonics::circuit::channel::SolverLane;
use std::cell::UnsafeCell;
use std::fmt;
use std::hint::spin_loop;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

const QUICK_POLLS: usize = 48;
const STOP: usize = usize::MAX;

// One request is in flight at a time: the callback posts the next only
// after reading the reply to the last.
// Keep writes to the staged payload off the line the worker polls.
#[repr(align(64))]
struct Request {
    len: usize,
    staged: [Staged; SUB_BLOCK],
    supply: Supply,
    prediction: Prediction,
}

#[repr(align(64))]
pub(super) struct Slot {
    lane: SolverLane,
    pub(super) supply: Supply,
    pub(super) output: [f64; SUB_BLOCK],
    pub(super) draws: [Rails; SUB_BLOCK],
}

#[repr(C, align(64))]
pub(super) struct Exchange {
    request: AtomicUsize,
    reply: AtomicUsize,
    payload: UnsafeCell<Request>,
    slots: [UnsafeCell<Slot>; 2],
    #[cfg(test)]
    pub(super) hold_reply_at: AtomicUsize,
    /// Keep the lane on the worker after STOP until cleared.
    #[cfg(test)]
    pub(super) hold_lane: std::sync::atomic::AtomicBool,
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

pub(super) struct RightLane {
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
                #[cfg(test)]
                while exchange.hold_lane.load(Ordering::Acquire) {
                    std::thread::yield_now();
                }
                return;
            }
            if seq == last {
                spin_loop();
                continue;
            }
            // SAFETY: see `Exchange`. The request is published and the
            // pending slot differs from the last published one. The callback
            // cannot reuse the payload until we publish the reply, or
            // after cancellation until it owns the lane again.
            let (request, previous, next) = unsafe {
                (
                    &*exchange.payload.get(),
                    &*exchange.slots[last % 2].get(),
                    &mut *exchange.slots[seq % 2].get(),
                )
            };
            next.lane.copy_lane_state(&previous.lane);
            next.supply = request.supply;
            let len = request.len;
            solve_run(
                &mut next.lane,
                &request.staged[..len],
                &mut next.supply,
                request.prediction,
                self.chassis,
                &mut next.output[..len],
                &mut next.draws[..len],
            );
            #[cfg(test)]
            if seq == exchange.hold_reply_at.load(Ordering::Relaxed) {
                // Keep the solved slot private until this block is cancelled.
                last = seq;
                continue;
            }
            exchange.reply.store(seq, Ordering::Release);
            last = seq;
        }
    }
}

// Healthy exchanges in the bit-exactness tests have no audio deadline.
#[cfg(test)]
pub(super) const TEST_WAIT: Duration = Duration::from_secs(10);

#[cfg(test)]
#[derive(Clone, Copy)]
pub(super) enum TestWait {
    Healthy,
    Stall,
    Abandon { seq: usize, after_reply: bool },
}

pub(super) struct Configured {
    pub(super) pool: Arc<LanePool>,
    pub(super) exchange: Arc<Exchange>,
    pub(super) lane: Lane<RightLane>,
    pub(super) admission: Admission,
    #[cfg(test)]
    pub(super) test_wait: Option<TestWait>,
}

/// The right lane's worker for a split stereo chassis.
#[derive(Default)]
pub(in crate::harmonics::circuit) struct Worker(pub(super) Option<Box<Configured>>);

// A clone renders alone. The worker belongs to the chain that attached it.
impl Clone for Worker {
    fn clone(&self) -> Self {
        Self::default()
    }
}

impl fmt::Debug for Worker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ChassisWorker")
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
        let supply = Supply::of(left);
        let idle = left.amp.shared_draw().1.map(|x| x * idle_lanes as f64);
        let exchange = Arc::new(Exchange {
            request: AtomicUsize::new(0),
            reply: AtomicUsize::new(0),
            payload: UnsafeCell::new(Request {
                len: 0,
                staged: [Staged::SILENT; SUB_BLOCK],
                supply,
                prediction: Prediction {
                    other: [0.0; 2],
                    carry: false,
                },
            }),
            slots: std::array::from_fn(|_| {
                UnsafeCell::new(Slot {
                    lane: right.clone(),
                    supply,
                    output: [0.0; SUB_BLOCK],
                    draws: [[0.0; 2]; SUB_BLOCK],
                })
            }),
            #[cfg(test)]
            hold_reply_at: AtomicUsize::new(0),
            #[cfg(test)]
            hold_lane: std::sync::atomic::AtomicBool::new(false),
        });
        self.0 = Some(Box::new(Configured {
            pool: Arc::clone(pool),
            lane: Lane::new(RightLane {
                exchange: Arc::clone(&exchange),
                chassis: Chassis { idle },
            }),
            exchange,
            admission: Admission::default(),
            #[cfg(test)]
            test_wait: None,
        }));
    }

    pub(super) fn take_outcome(&mut self) -> FeedbackWork {
        self.0
            .as_deref_mut()
            .map_or(FeedbackWork::Normal, |worker| {
                worker.admission.take_outcome()
            })
    }

    /// Hand the right lane, at its checkpoint, to the worker for the rest
    /// of a callback of `frames` lasting `period`.
    pub(super) fn begin(
        &mut self,
        right: &SolverLane,
        frames: usize,
        period: Duration,
    ) -> Option<Block<'_>> {
        let worker = self.0.as_deref_mut()?;
        if !worker.admission.admit(&worker.pool, &worker.lane, frames) {
            return None;
        }
        // SAFETY: the chain owns the lane, so the worker holds no slot.
        unsafe { &mut *worker.exchange.slots[0].get() }
            .lane
            .copy_lane_state(right);
        worker.exchange.request.store(0, Ordering::Relaxed);
        worker.exchange.reply.store(0, Ordering::Relaxed);
        if !worker.pool.submit(0, &mut worker.lane) {
            worker.admission.fell_back();
            return None;
        }
        let waits = Admission::exchange_waits(period);
        let (wait, stall) = (waits.total, waits.stall);
        #[cfg(test)]
        let wait = if worker.test_wait.is_some() {
            TEST_WAIT
        } else {
            wait
        };
        Some(Block {
            worker,
            wait,
            stall,
            seq: 0,
        })
    }
}

/// A worker's share of one callback.
pub(super) struct Block<'a> {
    pub(super) worker: &'a mut Configured,
    /// What the callback may still spend waiting.
    wait: Duration,
    /// One wait this long is a stall.
    stall: Duration,
    pub(super) seq: usize,
}

impl Block<'_> {
    pub(super) fn post(&mut self, staged: &[Staged], supply: &Supply, prediction: Prediction) {
        let exchange = &self.worker.exchange;
        // SAFETY: no request is outstanding (see `Exchange`).
        let payload = unsafe { &mut *exchange.payload.get() };
        payload.len = staged.len();
        payload.staged[..staged.len()].copy_from_slice(staged);
        payload.supply = *supply;
        payload.prediction = prediction;
        self.seq += 1;
        exchange.request.store(self.seq, Ordering::Release);
    }

    /// The published slot of the last completed request.
    pub(super) fn committed(&self, seq: usize) -> &Slot {
        // SAFETY: `seq` was published and no later request is pending
        // into this slot (see `Exchange`).
        unsafe { &*self.worker.exchange.slots[seq % 2].get() }
    }

    /// The right lane's state at the last reply.
    pub(super) fn right(&self) -> &SolverLane {
        &self.committed(self.seq).lane
    }

    /// Wait for the reply to the posted request (`Ok(true)`). On timeout,
    /// stop the worker, give `right` the last published checkpoint and
    /// return whether that checkpoint already includes the posted request.
    pub(super) fn collect(&mut self, right: &mut SolverLane) -> Result<bool, bool> {
        let exchange = &self.worker.exchange;
        let stall = self.stall;
        #[cfg(test)]
        let stall = match self.worker.test_wait {
            Some(TestWait::Abandon { seq, after_reply }) if self.seq == seq => {
                // Cover both sides of a reply arriving at the deadline.
                if after_reply {
                    self.wait_for_test_reply(Instant::now() + TEST_WAIT);
                }
                let included = self.abandon(right, false);
                assert_eq!(included, after_reply);
                return Err(included);
            }
            Some(TestWait::Stall) if self.seq == 1 => stall,
            Some(_) => self.wait,
            None => stall,
        };
        #[cfg(feature = "test-worker-sync")]
        if let Some(deadline) = self.worker.pool.test_worker_deadline() {
            self.wait_for_test_reply(deadline);
            return Ok(true);
        }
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
            if waited >= stall || waited >= self.wait {
                return Err(self.abandon(right, waited >= stall));
            }
        }
    }

    #[cfg(any(test, feature = "test-worker-sync"))]
    fn wait_for_test_reply(&self, deadline: Instant) {
        while self.worker.exchange.reply.load(Ordering::Acquire) != self.seq {
            assert!(
                Instant::now() < deadline,
                "worker did not publish reply {}",
                self.seq
            );
            std::thread::yield_now();
        }
    }

    #[cold]
    fn abandon(&mut self, right: &mut SolverLane, stalled: bool) -> bool {
        let completed = self.stop();
        let worker = &mut *self.worker;
        if stalled {
            worker.admission.stalled();
        } else {
            worker.admission.fell_back();
        }
        right.copy_lane_state(&self.committed(completed).lane);
        completed == self.seq
    }

    /// End the block normally: the right lane takes the last reply.
    pub(super) fn finish(self, right: &mut SolverLane) {
        let completed = self.stop();
        debug_assert_eq!(completed, self.seq);
        right.copy_lane_state(&self.committed(completed).lane);
        let worker = &mut *self.worker;
        // STOP is sent: the worker hands the lane back on its own.
        worker.admission.finished(true);
        #[cfg(feature = "test-worker-sync")]
        if let Some(deadline) = worker.pool.test_worker_deadline() {
            // STOP ends the exchange, and hand-back makes the next block dispatchable.
            assert!(worker.pool.wait(0, &worker.lane, deadline));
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
