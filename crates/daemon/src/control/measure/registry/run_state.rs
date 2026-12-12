use super::{RunFailure, error};
use audivane_protocol::ipc::{
    MeasureErrorCode as Code, MeasureResult, MeasureRunOutcome as Outcome, MeasureState,
    MeasureStatus,
};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;

const STOP_WAIT: Duration = Duration::from_secs(25);

pub(in crate::control::measure) struct RunState {
    status: Mutex<MeasureStatus>,
    pub(super) complete: Condvar,
    pub(in crate::control::measure) stop: Arc<AtomicBool>,
    pub(in crate::control::measure) engine_closed: AtomicBool,
}

impl RunState {
    pub(super) fn new(status: MeasureStatus) -> Self {
        Self {
            status: Mutex::new(status),
            complete: Condvar::new(),
            stop: Arc::new(AtomicBool::new(false)),
            engine_closed: AtomicBool::new(false),
        }
    }

    pub(in crate::control::measure) fn lock(&self) -> MutexGuard<'_, MeasureStatus> {
        self.status.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(in crate::control::measure) fn finish(
        &self,
        state: MeasureState,
        error: Option<RunFailure>,
    ) {
        let mut status = self.lock();
        status.state = state;
        status.output_ended.get_or_insert(true);
        status.result = Some(match state {
            MeasureState::Done => MeasureResult::Done,
            MeasureState::Stopped => MeasureResult::Stopped,
            _ => MeasureResult::Error,
        });
        if let Some(error) = error {
            status.error = Some(error.message);
            status.error_code = Some(error.code);
            status.reason = error.reason;
        }
        self.complete.notify_all();
    }

    pub(in crate::control::measure) fn fail(&self, error: RunFailure) {
        if error.code == Code::Cancelled {
            self.finish(MeasureState::Stopped, None);
        } else {
            log::warn!("measure: {}", error.message);
            self.finish(MeasureState::Error, Some(error));
        }
    }

    pub(in crate::control::measure) fn drain_unconfirmed(&self) {
        let mut status = self.lock();
        if status.result.is_none() {
            status.output_ended = Some(false);
            self.complete.notify_all();
        }
    }

    pub(super) fn stop(&self) -> Outcome {
        let mut status = self.lock();
        let already_ended = status.result.is_some();
        if !already_ended {
            self.stop.store(true, Ordering::Release);
            (status, _) = self
                .complete
                .wait_timeout_while(status, STOP_WAIT, |s| {
                    s.result.is_none() && s.output_ended != Some(false)
                })
                .unwrap_or_else(|e| e.into_inner());
        }
        let status = status.clone();
        if status.result.is_none() || status.output_ended != Some(true) {
            stop_unconfirmed(status)
        } else if !already_ended && status.result == Some(MeasureResult::Stopped) {
            Outcome::Stopped { status }
        } else {
            Outcome::AlreadyEnded { status }
        }
    }
}

pub(super) fn stop_unconfirmed(mut status: MeasureStatus) -> Outcome {
    status.output_ended = Some(false);
    error(
        Code::StopUnconfirmed,
        "could not confirm that the measurement output stopped",
        Some(status),
    )
}
