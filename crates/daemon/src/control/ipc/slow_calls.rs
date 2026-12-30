//! Latest-wins worker lanes for slow, read-only calls.

use super::ServerInner;
use super::connection::Replier;
use super::request::{error_response, handle_call, handle_cancellable_call};
use audivane_protocol::ipc::{Call, RpcError};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

/// Read-only calls that can take tens of milliseconds to seconds. They run
/// on a worker per connection and kind, off the reader thread, so quick
/// calls on the same connection (volume, mute, edits) are not held up, and
/// their replies may arrive out of order.
///
/// Per connection and kind, at most one call runs and one waits; a newer
/// call replaces the waiting one, which is answered `SUPERSEDED` at once.
/// A newer custom circuit import also cancels the running one, which then
/// answers `SUPERSEDED`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum SlowKind {
    /// Simulates the harmonics stage (~10–60 ms, more with a sweep).
    HarmonicsReadout,
    /// Simulates a tone through the harmonics stage (milliseconds; up to
    /// ~0.4 s with tape layers at 768 kHz).
    HarmonicsSpectrum,
    /// Builds the wired prefix that drives the selected stock curve.
    HarmonicsStockCurveGain,
    /// Parses a custom circuit deck and runs the offline gate at two
    /// rates (seconds; capped by the gate's tick budget).
    HarmonicsCustomImport,
    /// Designs and measures a kernel when the design is not cached
    /// (0.1–1.5 s on an uncached preset; ~0.3 ms cached).
    UpsamplerResponse,
    /// Loads and transforms a chain's convolution filters when not cached
    /// (tens of milliseconds to a second for long filters at high rates).
    ConvResponse,
}

impl SlowKind {
    const COUNT: usize = 6;

    pub(super) fn of(call: &Call) -> Option<Self> {
        match call {
            Call::HarmonicsReadout { .. } => Some(Self::HarmonicsReadout),
            Call::HarmonicsSpectrum { .. } => Some(Self::HarmonicsSpectrum),
            Call::HarmonicsStockCurveGain { .. } => Some(Self::HarmonicsStockCurveGain),
            Call::HarmonicsCustomImport { .. } => Some(Self::HarmonicsCustomImport),
            Call::UpsamplerResponse { .. } => Some(Self::UpsamplerResponse),
            Call::ConvResponse { .. } => Some(Self::ConvResponse),
            _ => None,
        }
    }

    /// Whether a newer call cancels the running one, not only the waiting
    /// one.
    fn cancels_running(self) -> bool {
        matches!(self, Self::HarmonicsCustomImport)
    }

    fn method(self) -> &'static str {
        match self {
            Self::HarmonicsReadout => "harmonics_readout",
            Self::HarmonicsSpectrum => "harmonics_spectrum",
            Self::HarmonicsStockCurveGain => "harmonics_stock_curve_gain",
            Self::HarmonicsCustomImport => "harmonics_custom_import",
            Self::UpsamplerResponse => "upsampler_response",
            Self::ConvResponse => "conv_response",
        }
    }
}

#[derive(Default)]
struct Lane {
    /// A worker thread is running this lane.
    running: bool,
    /// The call waiting for it (request id and call).
    queued: Option<(u64, Call)>,
    /// The running call's cancel flag.
    cancel: Option<Arc<AtomicBool>>,
}

pub(super) struct SlowCalls {
    inner: Arc<ServerInner>,
    conn_id: u64,
    replier: Replier,
    lanes: [Arc<Mutex<Lane>>; SlowKind::COUNT],
    workers: Vec<JoinHandle<()>>,
}

impl SlowCalls {
    pub(super) fn new(inner: Arc<ServerInner>, conn_id: u64, replier: Replier) -> Self {
        Self {
            inner,
            conn_id,
            replier,
            lanes: Default::default(),
            workers: Vec::new(),
        }
    }

    pub(super) fn submit(&mut self, kind: SlowKind, id: u64, call: Call) {
        self.join_finished();
        let lane = Arc::clone(&self.lanes[kind as usize]);
        let (start, superseded) = {
            let mut state = lane.lock().unwrap_or_else(|e| e.into_inner());
            let superseded = state.queued.replace((id, call)).map(|(old, _)| old);
            if kind.cancels_running()
                && let Some(cancel) = &state.cancel
            {
                cancel.store(true, Ordering::Relaxed);
            }
            let start = !state.running;
            state.running = true;
            (start, superseded)
        };
        if let Some(old) = superseded {
            self.replier.send(error_response(
                old,
                RpcError::SUPERSEDED,
                format!("superseded by a newer {} request", kind.method()),
            ));
        }
        if !start {
            return;
        }
        let worker_lane = Arc::clone(&lane);
        let inner = Arc::clone(&self.inner);
        let replier = self.replier.clone();
        let conn_id = self.conn_id;
        let spawned = thread::Builder::new()
            .name(format!("avdsp-ipc-s{conn_id}-{}", kind as usize))
            .spawn(move || run_lane(&inner, conn_id, &worker_lane, &replier));
        match spawned {
            Ok(handle) => self.workers.push(handle),
            Err(err) => {
                // No thread: answer it here, as before.
                log::warn!("cannot start an IPC worker: {err}");
                let job = {
                    let mut state = lane.lock().unwrap_or_else(|e| e.into_inner());
                    state.running = false;
                    state.queued.take()
                };
                if let Some((id, call)) = job {
                    let (reply, _) = handle_call(&self.inner, conn_id, id, call);
                    self.replier.send(reply);
                }
            }
        }
    }

    fn join_finished(&mut self) {
        let mut index = 0;
        while index < self.workers.len() {
            if self.workers[index].is_finished() {
                let _ = self.workers.swap_remove(index).join();
            } else {
                index += 1;
            }
        }
    }
}

impl Drop for SlowCalls {
    /// The reader is done: let the workers answer what they have (a client
    /// that half-closes its end still gets its replies) and join them, so
    /// the reader thread, which shutdown waits on, outlives every dispatch.
    fn drop(&mut self) {
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
    }
}

fn run_lane(inner: &ServerInner, conn_id: u64, lane: &Mutex<Lane>, replier: &Replier) {
    loop {
        let cancel = Arc::new(AtomicBool::new(false));
        let job = {
            let mut state = lane.lock().unwrap_or_else(|e| e.into_inner());
            match state.queued.take() {
                Some(job) => {
                    state.cancel = Some(Arc::clone(&cancel));
                    job
                }
                None => {
                    state.running = false;
                    state.cancel = None;
                    return;
                }
            }
        };
        let (id, call) = job;
        let reply = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            handle_cancellable_call(inner, conn_id, id, call, &cancel).0
        }))
        .unwrap_or_else(|_| error_response(id, RpcError::INTERNAL, "the call panicked"));
        if !replier.send(reply) {
            // The connection is gone: drop what waits instead of computing it.
            let mut state = lane.lock().unwrap_or_else(|e| e.into_inner());
            state.queued = None;
            state.running = false;
            state.cancel = None;
            return;
        }
    }
}
