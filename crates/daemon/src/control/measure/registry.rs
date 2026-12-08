//! Admission, cancellation and status for the engine's one measurement slot.

use crate::api::{Engine, EngineError};
use audivane_protocol::ipc::{
    EngineConfig, MeasureErrorCode as Code, MeasureErrorReason as Reason, MeasureExpect,
    MeasurePlayRequest, MeasureResult, MeasureRunOutcome as Outcome, MeasureRunReply,
    MeasureRunRequest, MeasureState, MeasureStatus, MeasureStopTarget, RpcError,
};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use super::check::check_request;
use super::run::Run;
use super::wav::read_wav;

const RESERVATION_TTL: Duration = Duration::from_secs(15);
const STOP_WAIT: Duration = Duration::from_secs(25);
const HISTORY: usize = 16;

pub struct Measurer {
    instance: String,
    inner: Mutex<Registry>,
}

#[derive(Default)]
struct Registry {
    next: u64,
    reservation: Option<Reservation>,
    active: Option<Arc<RunState>>,
    last: Option<MeasureStatus>,
    history: VecDeque<MeasureStatus>,
}

struct Reservation {
    status: MeasureStatus,
    expires: Instant,
    nonce: Option<String>,
}

impl Reservation {
    fn matches_nonce(&self, client: Option<&str>, nonce: &str) -> bool {
        self.nonce.as_deref() == Some(nonce) && self.status.client.as_deref() == client
    }
}

pub(super) struct RunState {
    status: Mutex<MeasureStatus>,
    complete: Condvar,
    pub(super) stop: Arc<AtomicBool>,
    pub(super) engine_closed: AtomicBool,
}

#[derive(Clone, Debug)]
pub(super) struct RunFailure {
    pub(super) code: Code,
    pub(super) message: String,
    reason: Option<Reason>,
    rpc_code: i32,
}

impl RunFailure {
    pub(super) fn new(code: Code, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            reason: None,
            rpc_code: RpcError::BAD_STATE,
        }
    }

    pub(super) fn precondition(reason: Reason, message: impl Into<String>) -> Self {
        Self {
            reason: Some(reason),
            ..Self::new(Code::PreconditionFailed, message)
        }
    }

    pub(super) fn cancelled() -> Self {
        Self::new(Code::Cancelled, "measurement stopped before playback")
    }

    pub(super) fn invalid(code: Code, message: impl Into<String>) -> Self {
        Self {
            rpc_code: RpcError::INVALID_PARAMS,
            ..Self::new(code, message)
        }
    }
}

impl From<String> for RunFailure {
    fn from(message: String) -> Self {
        Self::new(Code::PlaybackFailed, message)
    }
}

impl RunState {
    fn new(status: MeasureStatus) -> Self {
        Self {
            status: Mutex::new(status),
            complete: Condvar::new(),
            stop: Arc::new(AtomicBool::new(false)),
            engine_closed: AtomicBool::new(false),
        }
    }

    pub(super) fn lock(&self) -> MutexGuard<'_, MeasureStatus> {
        self.status.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(super) fn finish(&self, state: MeasureState, error: Option<RunFailure>) {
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

    pub(super) fn fail(&self, error: RunFailure) {
        if error.code == Code::Cancelled {
            self.finish(MeasureState::Stopped, None);
        } else {
            log::warn!("measure: {}", error.message);
            self.finish(MeasureState::Error, Some(error));
        }
    }

    pub(super) fn drain_unconfirmed(&self) {
        let mut status = self.lock();
        if status.result.is_none() {
            status.output_ended = Some(false);
            self.complete.notify_all();
        }
    }

    fn stop(&self) -> Outcome {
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

fn error(code: Code, message: impl Into<String>, status: Option<MeasureStatus>) -> Outcome {
    Outcome::Error {
        code,
        message: message.into(),
        reason: None,
        status,
    }
}

fn stop_unconfirmed(mut status: MeasureStatus) -> Outcome {
    status.output_ended = Some(false);
    error(
        Code::StopUnconfirmed,
        "could not confirm that the measurement output stopped",
        Some(status),
    )
}

fn invalid_reservation_key(client: Option<&str>, nonce: Option<&str>) -> Option<Outcome> {
    [("client", client), ("nonce", nonce)]
        .into_iter()
        .find(|(_, value)| {
            value.is_some_and(|s| s.is_empty() || s.len() > 64 || s.chars().any(char::is_control))
        })
        .map(|(field, _)| {
            error(
                Code::InvalidParams,
                format!("{field} must be 1 to 64 bytes with no control characters"),
                None,
            )
        })
}

impl Registry {
    fn remember(&mut self, status: MeasureStatus) {
        if self.history.len() == HISTORY {
            self.history.pop_front();
        }
        self.history.push_back(status);
    }

    fn refresh(&mut self, now: Instant) {
        if let Some(status) = self.active.as_ref().and_then(|run| {
            let status = run.lock();
            status.result.is_some().then(|| status.clone())
        }) {
            self.active = None;
            self.last = Some(status.clone());
            self.remember(status);
        }
        if self.reservation.as_ref().is_some_and(|r| now >= r.expires) {
            self.cancel_reservation(Code::ReservationExpired, "measurement reservation expired");
        }
    }

    fn cancel_reservation(&mut self, code: Code, message: &str) -> Option<MeasureStatus> {
        let mut status = self.reservation.take()?.status;
        status.state = MeasureState::Cancelled;
        status.result = Some(MeasureResult::Cancelled);
        status.error_code = Some(code);
        status.output_ended = Some(true);
        status.error = Some(message.into());
        self.remember(status.clone());
        Some(status)
    }

    fn occupying(&self) -> Option<MeasureStatus> {
        self.active
            .as_ref()
            .map(|r| r.lock().clone())
            .or_else(|| self.reservation.as_ref().map(|r| r.status.clone()))
    }

    fn known(&self, id: &str) -> Option<MeasureStatus> {
        self.occupying()
            .filter(|s| s.run_id.as_deref() == Some(id))
            .or_else(|| {
                self.history
                    .iter()
                    .rev()
                    .find(|s| s.run_id.as_deref() == Some(id))
                    .cloned()
            })
    }

    fn matches_reservation(&self, id: &str) -> bool {
        self.reservation
            .as_ref()
            .is_some_and(|r| r.status.run_id.as_deref() == Some(id))
    }

    fn unknown(&self, instance: &str, id: &str) -> Outcome {
        // IDs have a contiguous sequence within the instance. Require the
        // issued spelling too, so malformed representations cannot alias it.
        let issued = id.rsplit_once('-').is_some_and(|(issuer, sequence)| {
            issuer == instance
                && sequence
                    .parse::<u64>()
                    .is_ok_and(|run| (1..=self.next).contains(&run) && sequence == run.to_string())
        });
        let (reason, message) = if issued {
            (
                Reason::Evicted,
                "the measurement's terminal status is no longer retained",
            )
        } else {
            (
                Reason::NeverIssued,
                "this daemon did not issue the measurement ID",
            )
        };
        Outcome::Error {
            code: Code::UnknownId,
            message: message.into(),
            reason: Some(reason),
            status: None,
        }
    }

    fn new_status(&mut self, instance: &str, client: Option<String>) -> MeasureStatus {
        self.next += 1;
        MeasureStatus {
            run: self.next,
            run_id: Some(format!("{instance}-{}", self.next)),
            instance: Some(instance.into()),
            client,
            ..MeasureStatus::default()
        }
    }
}

impl Measurer {
    pub fn new(instance: String) -> Self {
        Self {
            instance,
            inner: Mutex::new(Registry::default()),
        }
    }

    fn registry(&self) -> MutexGuard<'_, Registry> {
        self.registry_now().0
    }

    fn registry_now(&self) -> (MutexGuard<'_, Registry>, Instant) {
        let mut registry = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        registry.refresh(now);
        (registry, now)
    }

    fn idle(&self) -> MeasureStatus {
        MeasureStatus {
            instance: Some(self.instance.clone()),
            ..MeasureStatus::default()
        }
    }

    pub fn status(&self) -> MeasureStatus {
        let registry = self.registry();
        registry
            .active
            .as_ref()
            .map(|run| run.lock().clone())
            .or_else(|| registry.last.clone())
            .unwrap_or_else(|| self.idle())
    }

    pub fn stop(&self) -> MeasureStatus {
        let run = {
            let mut registry = self.registry();
            if let Some(status) =
                registry.cancel_reservation(Code::Cancelled, "reservation stopped")
            {
                // Keep the legacy reply's state vocabulary.
                return MeasureStatus {
                    state: MeasureState::Stopped,
                    ..status
                };
            }
            let Some(run) = &registry.active else {
                return registry.last.clone().unwrap_or_else(|| self.idle());
            };
            Arc::clone(run)
        };
        match run.stop() {
            Outcome::Stopped { status } | Outcome::AlreadyEnded { status } => status,
            Outcome::Error {
                status: Some(mut status),
                code,
                message,
                reason,
            } => {
                status.state = MeasureState::Error;
                status.error_code = Some(code);
                status.reason = reason;
                status.error = Some(message);
                status.result = Some(MeasureResult::Error);
                status
            }
            _ => unreachable!("stopping a running measurement always returns its status"),
        }
    }

    pub fn begin_shutdown(&self) {
        let registry = self.registry();
        if let Some(run) = &registry.active {
            run.stop.store(true, Ordering::Release);
            run.drain_unconfirmed();
        }
    }

    pub fn engine_closed(&self) {
        let run = self.registry().active.clone();
        if let Some(run) = run {
            run.engine_closed.store(true, Ordering::Release);
            let _ = run
                .complete
                .wait_timeout_while(run.lock(), Duration::from_secs(8), |s| s.result.is_none());
        }
    }

    pub fn play(
        &self,
        engine: Arc<dyn Engine>,
        cfg: EngineConfig,
        play: MeasurePlayRequest,
    ) -> Result<MeasureStatus, EngineError> {
        let state = {
            let mut registry = self.registry();
            if registry.occupying().is_some() {
                return Err(EngineError::new(
                    RpcError::BAD_STATE,
                    "a measurement occupies the slot (measure_stop ends it)",
                ));
            }
            let status = registry.new_status(&self.instance, None);
            Self::claim(&mut registry, status, &play, None)
        };
        Self::start(state, engine, cfg, play, None, MeasureExpect::default())
            .map_err(|failure| EngineError::new(failure.rpc_code, failure.message))
    }

    pub fn call(
        &self,
        engine: Arc<dyn Engine>,
        cfg: EngineConfig,
        req: MeasureRunRequest,
    ) -> MeasureRunReply {
        let outcome = match req {
            MeasureRunRequest::Reserve { client, nonce } => self.reserve(client, nonce),
            MeasureRunRequest::Play {
                run_id,
                play,
                ceiling_dbfs,
                expect,
            } => self.play_reserved(
                &run_id,
                engine,
                cfg,
                play,
                ceiling_dbfs,
                expect.unwrap_or_default(),
            ),
            MeasureRunRequest::Stop(MeasureStopTarget::Run { run_id }) => self.stop_id(&run_id),
            MeasureRunRequest::Stop(MeasureStopTarget::Reservation { nonce, client }) => {
                self.stop_nonce(&client, &nonce)
            }
            MeasureRunRequest::Status { run_id } => {
                let registry = self.registry();
                registry.known(&run_id).map_or_else(
                    || registry.unknown(&self.instance, &run_id),
                    |status| Outcome::Status { status },
                )
            }
        };
        MeasureRunReply {
            instance: self.instance.clone(),
            outcome,
        }
    }

    fn reserve(&self, client: Option<String>, nonce: Option<String>) -> Outcome {
        if let Some(error) = invalid_reservation_key(client.as_deref(), nonce.as_deref()) {
            return error;
        }
        let (mut registry, now) = self.registry_now();
        if let Some(reservation) = &registry.reservation
            && let Some(nonce) = nonce.as_deref()
            && reservation.matches_nonce(client.as_deref(), nonce)
        {
            return Outcome::Reserved {
                run_id: reservation
                    .status
                    .run_id
                    .clone()
                    .expect("a reservation has an ID"),
                expires_in_ms: reservation.expires.duration_since(now).as_millis() as u32,
            };
        }
        if let Some(status) = registry.occupying() {
            return error(Code::Busy, "a measurement occupies the slot", Some(status));
        }
        let mut status = registry.new_status(&self.instance, client);
        status.state = MeasureState::Reserved;
        let run_id = status.run_id.clone().expect("a reservation has an ID");
        registry.reservation = Some(Reservation {
            status,
            expires: now + RESERVATION_TTL,
            nonce,
        });
        Outcome::Reserved {
            run_id,
            expires_in_ms: RESERVATION_TTL.as_millis() as u32,
        }
    }

    fn stop_nonce(&self, client: &str, nonce: &str) -> Outcome {
        if let Some(error) = invalid_reservation_key(Some(client), Some(nonce)) {
            return error;
        }
        let mut registry = self.registry();
        if registry
            .reservation
            .as_ref()
            .is_some_and(|r| r.matches_nonce(Some(client), nonce))
            && let Some(status) =
                registry.cancel_reservation(Code::Cancelled, "reservation stopped")
        {
            return Outcome::CancelledBeforeStart { status };
        }
        error(
            Code::UnknownId,
            "no live reservation matches the client and nonce",
            None,
        )
    }

    fn stop_id(&self, id: &str) -> Outcome {
        let run = {
            let mut registry = self.registry();
            if registry.matches_reservation(id)
                && let Some(status) =
                    registry.cancel_reservation(Code::Cancelled, "reservation stopped")
            {
                return Outcome::CancelledBeforeStart { status };
            }
            if let Some(run) = &registry.active
                && run.lock().run_id.as_deref() == Some(id)
            {
                Arc::clone(run)
            } else {
                return registry.known(id).map_or_else(
                    || registry.unknown(&self.instance, id),
                    |status| {
                        if status.output_ended != Some(true) {
                            stop_unconfirmed(status)
                        } else {
                            Outcome::AlreadyEnded { status }
                        }
                    },
                );
            }
        };
        run.stop()
    }

    fn play_reserved(
        &self,
        id: &str,
        engine: Arc<dyn Engine>,
        cfg: EngineConfig,
        play: MeasurePlayRequest,
        ceiling_dbfs: Option<f64>,
        expect: MeasureExpect,
    ) -> Outcome {
        let state = {
            let mut registry = self.registry();
            if !registry.matches_reservation(id) {
                return registry.known(id).map_or_else(
                    || registry.unknown(&self.instance, id),
                    |status| {
                        let code = match status.error_code {
                            Some(code @ (Code::Cancelled | Code::ReservationExpired)) => code,
                            _ => Code::DuplicateId,
                        };
                        let message = match code {
                            Code::ReservationExpired => "measurement reservation expired",
                            Code::Cancelled => "measurement reservation was stopped",
                            _ => "measurement ID was already used",
                        };
                        error(code, message, Some(status))
                    },
                );
            }
            let status = registry
                .reservation
                .take()
                .expect("matched reservation")
                .status;
            Self::claim(&mut registry, status, &play, ceiling_dbfs)
        };
        match Self::start(Arc::clone(&state), engine, cfg, play, ceiling_dbfs, expect) {
            Ok(status) => Outcome::Status { status },
            Err(failure) => Outcome::Error {
                code: failure.code,
                message: failure.message,
                reason: failure.reason,
                status: Some(state.lock().clone()),
            },
        }
    }

    fn claim(
        registry: &mut Registry,
        mut status: MeasureStatus,
        play: &MeasurePlayRequest,
        ceiling_dbfs: Option<f64>,
    ) -> Arc<RunState> {
        status.state = MeasureState::Preparing;
        status.file = Some(play.file.clone());
        status.chain = Some(play.chain);
        status.mute_others = play.mute_others;
        status.keepalive_db = play.keepalive_db;
        status.lead_in_ms = play.lead_in_ms;
        status.ceiling_dbfs = ceiling_dbfs;
        let state = Arc::new(RunState::new(status));
        registry.active = Some(Arc::clone(&state));
        state
    }

    fn start(
        state: Arc<RunState>,
        engine: Arc<dyn Engine>,
        cfg: EngineConfig,
        req: MeasurePlayRequest,
        ceiling_dbfs: Option<f64>,
        expect: MeasureExpect,
    ) -> Result<MeasureStatus, RunFailure> {
        let start = || {
            let channels = crate::engine::DEFAULT_CHANNELS;
            if let Some(db) = ceiling_dbfs
                && (!db.is_finite() || db > -1.0)
            {
                return Err(RunFailure::invalid(
                    Code::InvalidParams,
                    "ceiling_dbfs must be finite and at most -1 dBFS",
                ));
            }
            if expect.calibration_revision.is_some()
                && req.chain != audivane_protocol::ipc::MeasureChain::Active
            {
                return Err(RunFailure::invalid(
                    Code::InvalidParams,
                    "a calibration revision requires the active chain",
                ));
            }
            if let Some(want) = &expect.main_device
                && *want != cfg.device
            {
                return Err(RunFailure::precondition(
                    Reason::MainDevice,
                    format!("the main device changed ({want} to {})", cfg.device),
                ));
            }
            let expect_calibration = expect
                .calibration_revision
                .as_ref()
                .map(|token| {
                    let instance = state.lock().instance.clone().unwrap_or_default();
                    let epoch = token
                        .rsplit_once('-')
                        .filter(|(issuer, _)| *issuer == instance)
                        .and_then(|(_, epoch)| epoch.parse().ok())
                        .ok_or_else(|| {
                            RunFailure::precondition(
                                Reason::Calibration,
                                "the calibration revision is from a different daemon or is invalid",
                            )
                        })?;
                    if engine.calibration_revision() != epoch {
                        return Err(RunFailure::precondition(
                            Reason::Calibration,
                            engine.calibration_change_message(epoch),
                        ));
                    }
                    Ok(epoch)
                })
                .transpose()?;
            if !cfg.dsp_enabled || cfg.varispeed.enabled {
                return Err(RunFailure::new(
                    Code::PlaybackFailed,
                    "measure_play needs DSP on and varispeed off",
                ));
            }
            let wav = read_wav(&req.file)
                .map_err(|message| RunFailure::invalid(Code::InvalidParams, message))?;
            let routes = check_request(&req, &cfg, channels, &wav)?;
            let status = {
                let mut status = state.lock();
                if state.stop.load(Ordering::Acquire) {
                    return Err(RunFailure::cancelled());
                }
                status.file_rate_hz = wav.rate;
                status.file_frames = wav.channels[0].len() as u64;
                status.duration_s = status.file_frames as f64 / f64::from(wav.rate);
                status.clone()
            };
            let run = Run {
                engine,
                req,
                wav,
                routes,
                state: Arc::clone(&state),
                expect_main: expect.main_device,
                expect_calibration,
                master: cfg.device,
                ceiling_dbfs,
                channels,
            };
            std::thread::Builder::new()
                .name("audivane-measure".into())
                .spawn(move || run.run())
                .map_err(|e| RunFailure {
                    rpc_code: RpcError::INTERNAL,
                    ..RunFailure::new(Code::PlaybackFailed, format!("measure thread: {e}"))
                })?;
            Ok(status)
        };
        start().inspect_err(|e| state.fail(e.clone()))
    }
}

impl Drop for Measurer {
    fn drop(&mut self) {
        self.begin_shutdown();
        self.engine_closed();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reserve(measurer: &Measurer, client: &str) -> String {
        let Outcome::Reserved {
            run_id,
            expires_in_ms,
        } = measurer.reserve(Some(client.into()), None)
        else {
            panic!("expected a reservation");
        };
        assert_eq!(expires_in_ms, 15_000);
        run_id
    }

    #[test]
    fn reserve_nonce_replays_the_live_id_without_extending_it() {
        let measurer = Measurer::new("one".into());
        let request =
            |label: &str, nonce: &str| measurer.reserve(Some(label.into()), Some(nonce.into()));
        let Outcome::Reserved { run_id: first, .. } = request("roomcal", "token") else {
            panic!("expected the first reservation");
        };
        let expires = Instant::now() + Duration::from_secs(7);
        measurer.registry().reservation.as_mut().unwrap().expires = expires;
        let Outcome::Reserved {
            run_id,
            expires_in_ms,
        } = request("roomcal", "token")
        else {
            panic!("expected the live reservation on retry");
        };
        assert_eq!(run_id, first);
        assert!(expires_in_ms <= 7_000);
        assert_eq!(
            measurer.registry().reservation.as_ref().unwrap().expires,
            expires
        );
        for attempt in [
            request("other", "token"),
            request("roomcal", "different"),
            measurer.reserve(Some("roomcal".into()), None),
        ] {
            assert!(matches!(
                attempt,
                Outcome::Error {
                    code: Code::Busy,
                    ..
                }
            ));
        }
        measurer.registry().reservation.as_mut().unwrap().expires = Instant::now();
        let Outcome::Reserved { run_id: next, .. } = request("roomcal", "token") else {
            panic!("expected a new reservation after expiry");
        };
        assert_ne!(next, first);
    }

    #[test]
    fn nonce_stop_revokes_only_the_live_matching_reservation() {
        let measurer = Measurer::new("one".into());
        let reserve = || measurer.reserve(Some("roomcal".into()), Some("token".into()));
        let Outcome::Reserved { run_id, .. } = reserve() else {
            panic!("expected a reservation");
        };
        assert!(matches!(
            measurer.stop_nonce("roomcal", ""),
            Outcome::Error {
                code: Code::InvalidParams,
                ..
            }
        ));
        for (client, nonce) in [("other", "token"), ("roomcal", "other")] {
            assert!(matches!(
                measurer.stop_nonce(client, nonce),
                Outcome::Error {
                    code: Code::UnknownId,
                    reason: None,
                    status: None,
                    ..
                }
            ));
        }
        assert!(matches!(
            measurer.stop_nonce("roomcal", "token"),
            Outcome::CancelledBeforeStart { status }
                if status.run_id.as_deref() == Some(run_id.as_str())
                    && status.output_ended == Some(true)
        ));
        assert!(matches!(
            measurer.stop_nonce("roomcal", "token"),
            Outcome::Error {
                code: Code::UnknownId,
                ..
            }
        ));
        assert!(matches!(reserve(), Outcome::Reserved { .. }));
        measurer.registry().reservation.as_mut().unwrap().expires = Instant::now();
        assert!(matches!(
            measurer.stop_nonce("roomcal", "token"),
            Outcome::Error {
                code: Code::UnknownId,
                ..
            }
        ));
    }

    #[test]
    fn nonce_stop_leaves_a_claimed_run_alone() {
        let measurer = Measurer::new("one".into());
        assert!(matches!(
            measurer.reserve(Some("roomcal".into()), Some("token".into())),
            Outcome::Reserved { .. }
        ));
        let active = {
            let mut registry = measurer.registry();
            let mut status = registry.reservation.take().unwrap().status;
            status.state = MeasureState::Playing;
            let active = Arc::new(RunState::new(status));
            registry.active = Some(Arc::clone(&active));
            active
        };
        let reply = measurer.stop_nonce("roomcal", "token");
        let stopped = active.stop.load(Ordering::Acquire);
        active.finish(MeasureState::Done, None);
        assert!(matches!(
            reply,
            Outcome::Error {
                code: Code::UnknownId,
                ..
            }
        ));
        assert!(!stopped);
    }

    #[test]
    fn stop_before_play_revokes_only_its_own_reservation() {
        let measurer = Measurer::new("one".into());
        let id = reserve(&measurer, "roomcal");
        assert!(matches!(
            measurer.reserve(None, None),
            Outcome::Error { code: Code::Busy, status: Some(status), .. }
                if status.run_id.as_deref() == Some(id.as_str()) && status.client.as_deref() == Some("roomcal")
        ));
        assert!(matches!(
            measurer.stop_id(&id),
            Outcome::CancelledBeforeStart { .. }
        ));
        let next = reserve(&measurer, "other");
        assert_ne!(id, next);
        assert!(matches!(
            measurer.stop_id(&id),
            Outcome::AlreadyEnded { status } if status.result == Some(MeasureResult::Cancelled)
        ));
        let registry = measurer.registry();
        assert!(!registry.matches_reservation(&id));
        assert!(registry.matches_reservation(&next));
    }

    #[test]
    fn expiry_is_retained_without_allowing_an_old_run_to_start() {
        let measurer = Measurer::new("one".into());
        let expired = reserve(&measurer, "roomcal");
        measurer
            .inner
            .lock()
            .unwrap()
            .reservation
            .as_mut()
            .unwrap()
            .expires = Instant::now();
        let registry = measurer.registry();
        assert!(!registry.matches_reservation(&expired));
        assert_eq!(
            registry.known(&expired).unwrap().error_code,
            Some(Code::ReservationExpired)
        );
        drop(registry);
        for _ in 0..HISTORY {
            let id = reserve(&measurer, "cal");
            measurer.stop_id(&id);
        }
        assert!(matches!(
            measurer.stop_id(&expired),
            Outcome::Error {
                code: Code::UnknownId,
                reason: Some(Reason::Evicted),
                ..
            }
        ));
        let restarted = Measurer::new("two".into());
        let new = reserve(&restarted, "cal");
        assert_ne!(expired, new);
        assert!(matches!(
            restarted.stop_id(&expired),
            Outcome::Error {
                code: Code::UnknownId,
                reason: Some(Reason::NeverIssued),
                ..
            }
        ));
        assert!(restarted.registry().matches_reservation(&new));
        for id in ["two-0", "two-01", "two-+1", "two-2"] {
            assert!(matches!(
                restarted.stop_id(id),
                Outcome::Error {
                    code: Code::UnknownId,
                    reason: Some(Reason::NeverIssued),
                    ..
                }
            ));
        }
    }

    #[test]
    fn concurrent_stops_keep_the_selected_run_through_handoff() {
        let measurer = Measurer::new("daemon".into());
        let (id, state) = {
            let mut registry = measurer.registry();
            let mut status = registry.new_status(&measurer.instance, None);
            status.state = MeasureState::Preparing;
            let id = status.run_id.clone().unwrap();
            let state = Arc::new(RunState::new(status));
            registry.active = Some(Arc::clone(&state));
            (id, state)
        };
        std::thread::scope(|scope| {
            let stop_a = scope.spawn(|| measurer.stop_id(&id));
            let stop_b = scope.spawn(|| measurer.stop_id(&id));
            let deadline = Instant::now() + Duration::from_secs(2);
            while !state.stop.load(Ordering::Acquire) {
                assert!(Instant::now() < deadline, "no stop attempted");
                std::thread::yield_now();
            }
            assert!(matches!(
                measurer.reserve(None, None),
                Outcome::Error {
                    code: Code::Busy,
                    ..
                }
            ));
            state.finish(MeasureState::Stopped, None);
            let next = reserve(&measurer, "other");
            for result in [stop_a.join().unwrap(), stop_b.join().unwrap()] {
                let status = match result {
                    Outcome::Stopped { status } | Outcome::AlreadyEnded { status } => status,
                    other => panic!("unexpected result {other:?}"),
                };
                assert_eq!(status.run_id.as_deref(), Some(id.as_str()));
                assert_eq!(status.output_ended, Some(true));
            }
            assert!(measurer.registry().matches_reservation(&next));
        });
    }

    #[test]
    fn a_terminal_fault_with_unconfirmed_drain_does_not_acknowledge_stop() {
        let state = RunState::new(MeasureStatus {
            output_ended: Some(false),
            ..MeasureStatus::default()
        });
        state.fail(RunFailure::new(Code::DeviceLost, "lost"));
        assert!(matches!(state.stop(), Outcome::Error {
            code: Code::StopUnconfirmed,
            status: Some(status),
            ..
        } if status.error_code == Some(Code::DeviceLost) && status.output_ended == Some(false)));
    }
}
