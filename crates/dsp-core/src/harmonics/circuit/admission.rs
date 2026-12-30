//! One admission policy for the Harmonics stage's internal workers: the
//! split chassis's exchange ([`super::chassis`]), the line worker
//! ([`super::line_worker`]) and a fitted chassis's right channel
//! (`crate::harmonics::chassis`). All take worker 0 of the chain's
//! [`LanePool`], the slot an A/B pair's sides and the channel lanes
//! contend for.
//!
//! A callback hands its job to the worker only when the callback is long
//! enough, the worker is idle, the job's lane is home and not poisoned, and
//! no stall backoff is running. Every wait is bounded by a share of the
//! callback's period, leaving the callback a margin to replay the job
//! inline. A worker that stalls sits out a number of callbacks that doubles
//! with each further stall, and clean callbacks restore it.

use crate::chain::workers::{Lane, LanePool, LaneWork};
use std::sync::atomic::Ordering;
use std::time::Duration;

/// Callbacks shorter than this stay on one thread.
const MIN_WORKER_FRAMES: usize = 64;
/// An exchange gives up on its worker when one wait for a reply lasts this
/// share of the period: a sub-block is a few percent of a callback's work,
/// so a worker this late has stalled. A worker that keeps replying is
/// waited for, even when its lane is the heavier one or it runs on a slower
/// clock: finishing its lane inline would take about as long, and a core
/// that stays busy speeds up, while one left idle for the rest of each
/// callback can stay at a low clock.
const STALL_SHARE: f64 = 0.25;
/// The most an exchange waits in all, as a share of the period: past this
/// the deadline is already missed, and the callback finishes inline.
const WAIT_SHARE: f64 = 1.0;
/// The most a one-shot job (a whole channel) is waited for, from its
/// submission, as a share of the period: the rest is the margin to replay
/// the channel inline, which costs about what the callback spent on its
/// own channel meanwhile.
const JOB_SHARE: f64 = 0.5;
/// Callbacks a stalled worker sits out before the next attempt, doubling
/// on each further stall up to the maximum, and the clean callbacks that
/// restore the first value.
const RETRY_BLOCKS: usize = 8;
const MAX_RETRY_BLOCKS: usize = 128;
const STABLE_BLOCKS: usize = 8;

/// The worst use a callback made of its worker.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum FeedbackWork {
    #[default]
    Normal,
    InlineFallback,
    TimedOut,
}

/// The waits of one callback's exchange.
#[derive(Clone, Copy, Debug)]
pub(super) struct Waits {
    /// What the callback may spend waiting in all.
    pub(super) total: Duration,
    /// One wait this long is a stall.
    pub(super) stall: Duration,
}

/// One internal worker's admission state.
#[derive(Clone, Debug)]
pub(in crate::harmonics) struct Admission {
    cooldown: usize,
    retry_blocks: usize,
    stable_blocks: usize,
    outcome: FeedbackWork,
    /// The last job ended normally with an early hand-back still owed.
    owed: bool,
}

impl Default for Admission {
    fn default() -> Self {
        Self {
            cooldown: 0,
            retry_blocks: RETRY_BLOCKS,
            stable_blocks: 0,
            outcome: FeedbackWork::Normal,
            owed: false,
        }
    }
}

impl Admission {
    /// Whether a callback of `frames` may hand `lane` to worker 0 of
    /// `pool` now. A refusal past the length check records an inline
    /// fallback.
    pub(in crate::harmonics) fn admit<W: LaneWork + 'static>(
        &mut self,
        pool: &LanePool,
        lane: &Lane<W>,
        frames: usize,
    ) -> bool {
        if frames < MIN_WORKER_FRAMES {
            return false;
        }
        if self.cooldown > 0 {
            self.cooldown -= 1;
            self.fell_back();
            return false;
        }
        let pending = !lane.is_idle();
        if pending && self.owed {
            // The worker has not yet returned the lane it was told to stop
            // at the end of the last callback (early STOP).
            let stats = pool.stats();
            stats.pending_handbacks.fetch_add(1, Ordering::Relaxed);
        }
        if pending || !pool.is_idle(0) || lane.is_poisoned() {
            self.fell_back();
            return false;
        }
        self.owed = false;
        true
    }

    /// The waits of an exchange in a callback lasting `period`.
    pub(super) fn exchange_waits(period: Duration) -> Waits {
        Waits {
            total: period.mul_f64(WAIT_SHARE),
            stall: period.mul_f64(STALL_SHARE),
        }
    }

    /// The longest wait for a one-shot job, from its submission, in a
    /// callback lasting `period`.
    pub(in crate::harmonics) fn job_wait(period: Duration) -> Duration {
        period.mul_f64(JOB_SHARE)
    }

    /// Part or all of the job ran inline.
    pub(in crate::harmonics) fn fell_back(&mut self) {
        self.outcome = self.outcome.max(FeedbackWork::InlineFallback);
    }

    /// The worker stalled: back off.
    pub(in crate::harmonics) fn stalled(&mut self) {
        self.outcome = FeedbackWork::TimedOut;
        self.cooldown = self.retry_blocks;
        self.retry_blocks = (2 * self.retry_blocks).min(MAX_RETRY_BLOCKS);
        self.stable_blocks = 0;
    }

    /// The job ended normally. `owed`: the worker still hands its lane
    /// back after the callback moves on.
    pub(in crate::harmonics) fn finished(&mut self, owed: bool) {
        self.owed = owed;
        self.stable_blocks = (self.stable_blocks + 1).min(STABLE_BLOCKS);
        if self.stable_blocks == STABLE_BLOCKS {
            self.retry_blocks = RETRY_BLOCKS;
        }
    }

    pub(in crate::harmonics) fn take_outcome(&mut self) -> FeedbackWork {
        std::mem::take(&mut self.outcome)
    }

    /// Run the next callback's job on the worker whatever the backoff
    /// (tests).
    #[cfg(test)]
    pub(in crate::harmonics) fn clear_cooldown(&mut self) {
        self.cooldown = 0;
    }

    /// A stall's backoff is running (tests).
    #[cfg(test)]
    pub(in crate::harmonics) fn backing_off(&self) -> bool {
        self.cooldown > 0
    }
}
