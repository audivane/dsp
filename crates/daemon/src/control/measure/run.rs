//! The run: the service's handle on it, and the thread that builds, posts
//! and follows the job.

mod follow;
mod prepare;

use crate::api::{Engine, EngineError};
use crate::engine::measure::MeasureJob;
use audivane_protocol::RateRatio;
use audivane_protocol::ipc::{
    EngineConfig, MeasurePlayRequest, MeasureState, MeasureStatus, RpcError,
};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use super::carrier::Carrier;
use super::check::{DeviceRoutes, check_request};
use super::limits::{RETIRE_WAIT, bad_state, invalid};
use super::wav::{Wav, read_wav};

// ---------------------------------------------------------------------------
// The run.

/// What the service keeps: the status of the running (or last) run and its
/// stop flag.
#[derive(Default)]
pub struct Measurer {
    inner: Mutex<MeasurerInner>,
}

#[derive(Default)]
struct MeasurerInner {
    status: Arc<Mutex<MeasureStatus>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    runs: u64,
}

/// What a run ends with when `measure_stop` ends it before it played.
const STOPPED: &str = "stopped";

fn running(s: MeasureState) -> bool {
    matches!(
        s,
        MeasureState::Preparing | MeasureState::LeadIn | MeasureState::Playing | MeasureState::Tail
    )
}

impl Measurer {
    pub fn status(&self) -> MeasureStatus {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.status.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Stop the running measurement and wait for it to end (the fade, every
    /// device's drain and the mute's ramp): the reply is its final status.
    pub fn stop(&self) -> MeasureStatus {
        let thread = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            g.stop.store(true, Ordering::Release);
            g.thread.take()
        };
        if let Some(t) = thread {
            let _ = t.join();
        }
        self.status()
    }

    /// Check the request, load the file and start a run.
    pub fn play(
        &self,
        engine: Arc<dyn Engine>,
        cfg: EngineConfig,
        req: MeasurePlayRequest,
    ) -> Result<MeasureStatus, EngineError> {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if running(g.status.lock().unwrap_or_else(|e| e.into_inner()).state) {
            return Err(bad_state("a measurement is running (measure_stop ends it)"));
        }
        if let Some(t) = g.thread.take() {
            let _ = t.join();
        }
        let channels = crate::engine::DEFAULT_CHANNELS;
        let wav = read_wav(&req.file).map_err(invalid)?;
        let routes = check_request(&req, &cfg, channels, &wav)?;
        if !cfg.dsp_enabled {
            return Err(bad_state(
                "measure_play needs DSP on (bypass skips the chain's stages anyway)",
            ));
        }
        if cfg.varispeed.enabled {
            return Err(bad_state("measure_play needs varispeed off"));
        }
        g.runs += 1;
        let frames = wav.channels[0].len() as u64;
        let status = MeasureStatus {
            run: g.runs,
            state: MeasureState::Preparing,
            error: None,
            file: Some(req.file.clone()),
            chain: Some(req.chain),
            mute_others: req.mute_others,
            keepalive_db: req.keepalive_db,
            lead_in_ms: req.lead_in_ms,
            file_rate_hz: wav.rate,
            file_frames: frames,
            duration_s: frames as f64 / f64::from(wav.rate),
            ..MeasureStatus::default()
        };
        let shared = Arc::new(Mutex::new(status.clone()));
        let stop = Arc::new(AtomicBool::new(false));
        let run = Run {
            engine,
            req,
            wav,
            routes,
            status: Arc::clone(&shared),
            stop: Arc::clone(&stop),
            channels,
        };
        let thread = std::thread::Builder::new()
            .name("audivane-measure".into())
            .spawn(move || run.run())
            .map_err(|e| EngineError::new(RpcError::INTERNAL, format!("measure thread: {e}")))?;
        g.status = shared;
        g.stop = stop;
        g.thread = Some(thread);
        Ok(status)
    }
}

impl Drop for Measurer {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

struct Run {
    engine: Arc<dyn Engine>,
    req: MeasurePlayRequest,
    wav: Wav,
    routes: DeviceRoutes,
    status: Arc<Mutex<MeasureStatus>>,
    stop: Arc<AtomicBool>,
    channels: usize,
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
        let mut g = self.status.lock().unwrap_or_else(|e| e.into_inner());
        f(&mut g);
    }

    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }

    fn run(self) {
        let carrier = match Carrier::start(self.wav.rate, self.channels as u32) {
            Ok(c) => Some(c),
            Err(e) => {
                self.fail(format!("could not start the measurement stream: {e}"));
                return;
            }
        };
        let result = self.prepare().and_then(|job| {
            if let Err(e) = self.engine.measure_post(Some(Arc::clone(&job))) {
                return Err(e.message);
            }
            let r = self.follow(&job);
            let _ = self.engine.measure_post(None);
            self.retire(job);
            r
        });
        drop(carrier);
        match result {
            Ok(state) => self.set(|s| s.state = state),
            Err(e) => self.fail(e),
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

    /// End the run with `e`: `stopped` when a stop ended it before it
    /// played; anything else (a fault, a drain timeout, even after a stop)
    /// is an `error` with its message.
    fn fail(&self, e: String) {
        if e == STOPPED && self.stopped() {
            self.set(|s| s.state = MeasureState::Stopped);
            return;
        }
        log::warn!("measure: {e}");
        self.set(|s| {
            s.state = MeasureState::Error;
            s.error = Some(e);
        });
    }
}
