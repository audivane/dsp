//! Worker gates for the engine's deadline tests: a worker held through a
//! callback, released by the test, instead of a sleep raced against the
//! deadline.

use audivane_dsp_core::chain::workers::{Lane, LanePool, LaneWork, WorkerHook};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

pub(crate) const WORKER_WAIT: Duration = Duration::from_secs(10);

struct WorkerFence(Option<Arc<AtomicBool>>);

impl LaneWork for WorkerFence {
    fn run(&mut self) {
        if let Some(armed) = &self.0 {
            armed.store(true, Ordering::Relaxed);
        }
    }
}

/// Wait for prior jobs on `worker` to give their lanes back: a marker job
/// queued behind them has run and come back. With `arm`, the worker then
/// holds its next job until the test releases it.
pub(crate) fn worker_fence(pool: &LanePool, worker: usize, arm: Option<Arc<AtomicBool>>) {
    let mut fence = Lane::new(WorkerFence(arm));
    assert!(pool.submit(worker, &mut fence));
    assert!(pool.wait(worker, &fence, Instant::now() + WORKER_WAIT));
}

struct PauseWorker {
    armed: Arc<AtomicBool>,
    release: mpsc::Receiver<()>,
}

impl WorkerHook for PauseWorker {
    fn between_jobs(&mut self) {
        if self.armed.swap(false, Ordering::Relaxed) {
            // A dropped sender also releases the worker if the test panics.
            let _ = self.release.recv_timeout(WORKER_WAIT);
        }
    }
}

/// One worker that can be held between jobs ([`worker_fence`] with the
/// returned flag arms it; a send or dropping the sender releases it), with
/// a generous lane deadline so healthy callbacks always render.
pub(crate) fn pausable_pool() -> (Arc<LanePool>, Arc<AtomicBool>, mpsc::Sender<()>) {
    let armed = Arc::new(AtomicBool::new(false));
    let (release, receiver) = mpsc::channel();
    let receiver = Mutex::new(Some(receiver));
    let worker_armed = Arc::clone(&armed);
    let pool = LanePool::spawn(1, move |_| PauseWorker {
        armed: Arc::clone(&worker_armed),
        release: receiver.lock().unwrap().take().unwrap(),
    })
    .unwrap();
    assert!(pool.wait_started(WORKER_WAIT));
    pool.set_min_wait(Duration::from_secs(60));
    (pool, armed, release)
}
