//! The worker that builds, posts and follows one measurement.

mod follow;
mod prepare;

use crate::api::Engine;
use crate::engine::measure::{MeasureFault, MeasureJob, OutputPairGuard};
use audivane_protocol::RateRatio;
use audivane_protocol::ipc::{
    MeasureErrorCode, MeasureErrorReason, MeasurePlayRequest, MeasureStatus, RpcError,
};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use super::carrier::Carrier;
use super::check::DeviceRoutes;
use super::limits::RETIRE_WAIT;
use super::registry::RunFailure;
use super::registry::run_state::RunState;
use super::wav::Wav;

pub(super) struct Run {
    pub(super) engine: Arc<dyn Engine>,
    pub(super) req: MeasurePlayRequest,
    pub(super) wav: Wav,
    pub(super) routes: DeviceRoutes,
    pub(super) state: Arc<RunState>,
    pub(super) expect_main: Option<String>,
    pub(super) expect_calibration: Option<u64>,
    pub(super) output_pairs: Option<OutputPairGuard>,
    pub(super) master: String,
    pub(super) ceiling_dbfs: Option<f64>,
    pub(super) channels: usize,
}

/// Where each device takes the file.
#[derive(Clone, Debug)]
pub(super) struct Plan {
    pub(super) graph_rate: u32,
    pub(super) ratio: RateRatio,
    pub(super) output_rate: u32,
    /// The main device's name.
    pub(super) master: String,
    /// Per device in `routes` order: (role text, device name, output rate).
    pub(super) devices: Vec<(String, String, u32)>,
}

impl Run {
    fn set(&self, f: impl FnOnce(&mut MeasureStatus)) {
        let mut g = self.state.lock();
        f(&mut g);
    }

    fn stopped(&self) -> bool {
        self.state.stop.load(Ordering::Acquire)
    }

    fn precondition_reason(&self, current_master: &str) -> MeasureErrorReason {
        if !current_master.is_empty() && current_master != self.master {
            MeasureErrorReason::MainDevice
        } else if self
            .expect_calibration
            .is_some_and(|expected| self.engine.calibration_revision() != expected)
        {
            MeasureErrorReason::Calibration
        } else {
            MeasureErrorReason::Configuration
        }
    }

    pub(super) fn run(mut self) {
        let carrier = match Carrier::start(self.wav.rate, self.channels as u32) {
            Ok(c) => Some(c),
            Err(e) => {
                self.state
                    .fail(format!("could not start the measurement stream: {e}").into());
                return;
            }
        };
        let result = self.prepare().and_then(|job| {
            if self.stopped() {
                return Err(RunFailure::cancelled());
            }
            self.engine
                .measure_post(Some(Arc::clone(&job)))
                .map_err(|e| match e.code {
                    RpcError::STALE_REVISION | RpcError::STALE_INSTANCE => {
                        let reason = if job.fault() == MeasureFault::OutputPair {
                            MeasureErrorReason::OutputPair
                        } else {
                            self.precondition_reason(&self.engine.snapshot().device)
                        };
                        RunFailure::precondition(reason, e.message)
                    }
                    RpcError::IO => RunFailure::new(MeasureErrorCode::DeviceLost, e.message),
                    _ => RunFailure::new(MeasureErrorCode::PlaybackFailed, e.message),
                })?;
            let result = self.follow(&job);
            let cleared = self.engine.measure_post(None);
            self.retire(job);
            if let Err(e) = cleared {
                self.set(|s| s.output_ended = Some(false));
                return Err(RunFailure::new(
                    MeasureErrorCode::StopUnconfirmed,
                    e.message,
                ));
            }
            result
        });
        drop(carrier);
        match result {
            Ok(state) => self.state.finish(state, None),
            Err(e) => self.state.fail(e),
        }
    }

    /// Let go of a job the audio threads are handing back: they never free
    /// it, so it is dropped here (or by the engine's reaper) once they have.
    fn retire(&self, job: Arc<MeasureJob>) {
        let deadline = Instant::now() + RETIRE_WAIT;
        loop {
            self.engine.measure_reclaim();
            if Arc::strong_count(&job) == 1 {
                return;
            }
            if Instant::now() >= deadline {
                log::warn!("measure: an audio thread still holds the job; freed later");
                self.engine.measure_retire(job);
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}
