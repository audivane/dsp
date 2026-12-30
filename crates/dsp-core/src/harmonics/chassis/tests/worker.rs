//! The right channel of a wired chassis on worker 0: its hand-back, the
//! inline replay of a refused, late or poisoned job, and recovery.

use super::super::Ran;
use super::{RATES, SYSTEMS, frames, general, leaf, ran, same_block, signal, stage};
use crate::Stage;
use crate::chain::workers::{Lane, LanePool, LaneWork};
use crate::harmonics::Harmonics;
use crate::harmonics::circuit::FeedbackWork;
use crate::worker_gate::{pausable_pool, worker_fence};
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;
use std::time::{Duration, Instant};

/// A wait for the job no scheduling delay outlasts, so a healthy worker
/// always hands back.
const PATIENCE: Option<Duration> = Some(Duration::from_secs(10));

impl Harmonics {
    /// Wait this long for each fitted chassis's job (tests).
    pub(crate) fn set_fitted_supply_patience(&mut self, patience: Option<Duration>) {
        if let Some(supply) = &mut self.fitted_supply {
            supply.worker.set_patience(patience);
        }
        for stage in &mut self.series {
            stage.set_fitted_supply_patience(patience);
        }
    }
}

fn pool() -> Arc<LanePool> {
    let pool = LanePool::spawn(1, |_| ()).unwrap();
    assert!(pool.wait_started(Duration::from_secs(10)));
    pool
}

/// `id` at `rate` with its right channel's job ready for callbacks of up
/// to `max` frames on `pool`.
fn on_worker(id: &str, rate: f64, pool: &Arc<LanePool>, max: usize) -> Harmonics {
    let mut h = stage(id, rate, 2);
    h.attach_fitted_supply_workers(pool, max);
    assert!(h.has_fitted_supply_worker(), "{id} at {rate}");
    h.set_fitted_supply_patience(PATIENCE);
    h
}

fn inline_runs(pool: &LanePool) -> u64 {
    pool.stats().inline_runs.load(Relaxed)
}

/// Block `block` from frame `at` on both stages, with the path the
/// candidate took and what its worker reported.
fn run(
    candidate: &mut Harmonics,
    reference: &mut Harmonics,
    (block, at, len, rate): (usize, usize, usize, f64),
) -> (Ran, FeedbackWork) {
    let what = format!("block {block} of {len} at {rate}");
    same_block(candidate, reference, &signal(block, at, len, rate), &what);
    (ran(candidate), candidate.take_feedback_work())
}

/// Long callbacks of both systems at ×16 and ×32 hand their right
/// channel to the worker and get it back, bit for bit as the stereo loop
/// renders it, state included, through overs and non-finite input, a
/// volume step, a reset and a short callback between them. A copy of the
/// stage renders inline.
#[test]
fn the_right_channel_comes_back_from_the_worker_exactly() {
    let pool = pool();
    for id in SYSTEMS {
        for rate in RATES {
            let long = frames(rate, 21.4, 17);
            let blocks = [
                (long, Ran::Worker),
                (frames(rate, 10.7, 3), Ran::Worker),
                (frames(rate, 2.7, 5), Ran::Stereo),
                (long + 32, Ran::Worker),
                (frames(rate, 10.05, 0), Ran::Worker),
                (long - 30, Ran::Worker),
            ];
            let mut worker = on_worker(id, rate, &pool, long + 32);
            let mut reference = general(id, rate);
            let mut at = 0;
            for (block, &(len, path)) in blocks.iter().enumerate() {
                if block == 2 {
                    worker.set_master_volume_db(-9.0);
                    reference.set_master_volume_db(-9.0);
                }
                if block == 4 {
                    worker.reset();
                    reference.reset();
                }
                let got = run(&mut worker, &mut reference, (block, at, len, rate));
                assert_eq!(got, (path, FeedbackWork::Normal), "{id}, block {block}");
                at += len;
            }
            assert_eq!(inline_runs(&pool), 0, "{id} at {rate}");
            let mut copy = worker.clone();
            assert!(!copy.has_fitted_supply_worker());
            let input = signal(5, at, long, rate);
            same_block(&mut copy, &mut worker, &input, "copy");
            assert_eq!(ran(&mut copy), Ran::Wired);
            assert_eq!(ran(&mut worker), Ran::Worker);
        }
    }
}

/// A worker held past the wait: the right channel replays inline from its
/// own history, the stall backs off, and once the late job is back its
/// results are never read. Every block matches the stereo loop.
#[test]
fn a_held_worker_replays_inline_then_discards_its_late_job() {
    let (pool, armed, release) = pausable_pool();
    let (id, rate) = ("pp_amp", RATES[0]);
    let len = frames(rate, 21.4, 17);
    let mut worker = on_worker(id, rate, &pool, len);
    let mut reference = general(id, rate);
    let mut at = 0;
    let mut next = |block: usize| {
        let a = at;
        at += len;
        (block, a, len, rate)
    };
    let got = run(&mut worker, &mut reference, next(0));
    assert_eq!(got, (Ran::Worker, FeedbackWork::Normal));

    // Held through the callback's own wait (the period's, not the test's).
    worker_fence(&pool, 0, Some(Arc::clone(&armed)));
    worker.set_fitted_supply_patience(None);
    let got = run(&mut worker, &mut reference, next(1));
    assert_eq!(got, (Ran::Replayed, FeedbackWork::TimedOut));
    assert_eq!(inline_runs(&pool), 1);
    release.send(()).unwrap();
    // The late job runs and hands its lane back.
    worker_fence(&pool, 0, None);

    let supply = leaf(&mut worker).fitted_supply.as_mut().unwrap();
    assert!(supply.worker.admission().unwrap().backing_off());
    let got = run(&mut worker, &mut reference, next(2));
    assert_eq!(got, (Ran::Wired, FeedbackWork::InlineFallback));

    let supply = leaf(&mut worker).fitted_supply.as_mut().unwrap();
    supply.worker.admission().unwrap().clear_cooldown();
    worker.set_fitted_supply_patience(PATIENCE);
    for block in 3..5 {
        let got = run(&mut worker, &mut reference, next(block));
        assert_eq!(got, (Ran::Worker, FeedbackWork::Normal), "block {block}");
    }
    assert_eq!(inline_runs(&pool), 1);
}

struct Idle;

impl LaneWork for Idle {
    fn run(&mut self) {}
}

/// A callback that finds worker 0 busy renders the block inline without
/// handing anything over, and takes the worker again once it is free.
#[test]
fn a_busy_worker_leaves_the_block_inline() {
    let (pool, armed, release) = pausable_pool();
    let (id, rate) = ("tube_pre_ss_power", RATES[0]);
    let len = frames(rate, 21.4, 17);
    let mut worker = on_worker(id, rate, &pool, len);
    let mut reference = general(id, rate);
    worker_fence(&pool, 0, Some(Arc::clone(&armed)));
    let mut other = Lane::new(Idle);
    assert!(pool.submit(0, &mut other));
    let got = run(&mut worker, &mut reference, (0, 0, len, rate));
    assert_eq!(got, (Ran::Wired, FeedbackWork::InlineFallback));
    release.send(()).unwrap();
    assert!(pool.wait(0, &other, Instant::now() + Duration::from_secs(10)));
    let got = run(&mut worker, &mut reference, (1, len, len, rate));
    assert_eq!(got, (Ran::Worker, FeedbackWork::Normal));
    assert_eq!(inline_runs(&pool), 0);
}

/// A job that panics: its channel replays inline, and the poisoned lane
/// never goes out again.
#[test]
fn a_panicking_job_replays_inline_and_stays_off_the_worker() {
    let pool = pool();
    let (id, rate) = ("pp_amp", RATES[1]);
    let len = frames(rate, 12.0, 1);
    let mut worker = on_worker(id, rate, &pool, len);
    let mut reference = general(id, rate);
    let got = run(&mut worker, &mut reference, (0, 0, len, rate));
    assert_eq!(got, (Ran::Worker, FeedbackWork::Normal));
    pool.panic_next(0);
    let got = run(&mut worker, &mut reference, (1, len, len, rate));
    assert_eq!(got, (Ran::Replayed, FeedbackWork::InlineFallback));
    assert_eq!(inline_runs(&pool), 1);
    for block in 2..4 {
        let got = run(&mut worker, &mut reference, (block, block * len, len, rate));
        assert_eq!(
            got,
            (Ran::Wired, FeedbackWork::InlineFallback),
            "block {block}"
        );
    }
}
