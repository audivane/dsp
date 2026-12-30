//! The output calibration follows the load in use.
//!
//! A system's output calibration (its terminal load's input reference,
//! calibration rule 3 in [`audivane_dsp_core::harmonics::calibration`])
//! holds Harmonics at unity against Harmonics off on small signals on the
//! system's own load. Into another load (the listener's speakers or
//! headphones) the level moves; this measures it for the load in use, and
//! the playing chain takes the difference as a live gain at the end of its
//! Harmonics path ([`audivane_dsp_core::harmonics::volume::load_gain::LoadGain`],
//! through [`crate::engine::processor::RtDspCmd::LoadCalibration`]): no
//! rebuild, ramped, reported in status with a pending flag.
//!
//! It measures when the system, the load or the rate changes, never on a
//! part edit (a part edit changes the level as it would on a real amp): a
//! side keeps the system as it was loaded (its base: the stock system the
//! config names, else the config as the system first played) and measures
//! that base with the load in use. A measurement renders the path for a few
//! seconds on one background thread. Each side wants at most one
//! measurement, the latest (a new one replaces it, and cancels it when it
//! is running); a result nobody wants any more is dropped; results are
//! remembered per system, load and rate, at most [`KEEP`] (the oldest
//! goes). Each value carries the key of what it was measured for (system,
//! load, rate): a chain takes only a value for the key it was built with,
//! and starts at its own known value. Imported paths reserve headroom while pending. The
//! builder can keep the previous path audible while the replacement waits.
//! The thread is cancelled and joined at shutdown ([`LoadCalibrator::stop`])
//! or when the calibrator goes.

use audivane_dsp_core::harmonics::calibration;
use audivane_dsp_core::harmonics::volume::load_gain::LoadCalibration;
use audivane_protocol::ipc::EngineConfig;
use audivane_protocol::{AmpGain, AmpProtection, HarmonicsConfig, HarmonicsDeviceKind};
use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};

/// Measures a side's level against Harmonics off with the load in use, dB,
/// at the rate the stage runs at, asking the last argument between chunks
/// whether to stop (`None`: it cannot be measured, or it stopped).
pub(crate) type Measure =
    Arc<dyn Fn(&HarmonicsConfig, f64, &dyn Fn() -> bool) -> Option<f64> + Send + Sync>;

/// Each side's calibration gain (dB, minus the level measured, a reserve on imported paths while
/// pending) and whether its measurement for the load in use is pending (A,
/// B; `None`: no Harmonics side there), as status reports it.
pub(crate) type LoadStatus = Arc<Mutex<[Option<(f64, bool)>; 2]>>;

/// Called by the measuring thread after each result lands.
pub(crate) type Landed = Arc<dyn Fn() + Send + Sync>;

/// Results remembered at most (the oldest goes first).
pub(crate) const KEEP: usize = 64;

/// One side's calibration: the system as loaded and what it plays now.
#[derive(Clone, Debug)]
struct Side {
    system: String,
    /// The system as loaded, at the measured settings (Gain 0, no
    /// protection, volume unset).
    base: HarmonicsConfig,
    /// What is measured: the base with the load in use (its result's key
    /// adds the rate).
    measured: String,
    /// The gain it plays, dB: minus the level measured, a reserve on imported paths while pending or
    /// when it could not be measured.
    gain_db: f64,
    /// Its measurement for the load in use has not landed yet.
    pending: bool,
}

/// A side's calibration as a chain takes it: the key of what it is
/// measured for, the gain (dB) and whether it is pending.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct SideCal {
    pub(crate) info: LoadCalibration,
    pub(crate) pending: bool,
}

/// A measurement's key as chains carry it (never 0, which means none).
fn key_of(key: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::hash::DefaultHasher::new();
    key.hash(&mut h);
    h.finish().max(1)
}

/// Only the fields the calibration takes from the terminal load. In
/// particular a system's calibration references and part values do not
/// turn an EQ or circuit edit into a load edit.
fn load_key(config: &HarmonicsConfig) -> u64 {
    let Some(device) = calibration::terminal_load(config).map(|i| &config.devices[i]) else {
        return 0;
    };
    let ([input], HarmonicsDeviceKind::Load { sections }) = (&device.inputs[..], &device.kind)
    else {
        return 0;
    };
    key_of(&serde_json::to_string(&(&input.impedance, sections)).unwrap_or_default())
}

/// A measurement: its key, the config and the stage's rate.
#[derive(Clone)]
struct Job {
    key: String,
    config: HarmonicsConfig,
    rate: u32,
}

#[derive(Default)]
struct Work {
    /// Each side's wanted measurement (latest only).
    wanted: [Option<Job>; 2],
    /// Results by key, oldest first.
    known: VecDeque<(String, Option<f64>)>,
    stop: bool,
}

impl Work {
    fn known(&self, key: &str) -> Option<Option<f64>> {
        self.known.iter().find(|(k, _)| k == key).map(|&(_, v)| v)
    }

    fn wants(&self, key: &str) -> bool {
        self.wanted.iter().flatten().any(|j| j.key == key)
    }
}

struct Shared {
    work: Mutex<Work>,
    wake: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Work> {
        self.work.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// The calibration of each side (chain A, chain B with A/B on) and the
/// measuring thread.
pub(crate) struct LoadCalibrator {
    shared: Arc<Shared>,
    worker: Option<std::thread::JoinHandle<()>>,
    sides: [Option<Side>; 2],
    landed: Arc<OnceLock<Landed>>,
    status: LoadStatus,
}

impl LoadCalibrator {
    pub(crate) fn new(measure: Measure) -> Self {
        let shared = Arc::new(Shared {
            work: Mutex::new(Work::default()),
            wake: Condvar::new(),
        });
        let landed: Arc<OnceLock<Landed>> = Arc::new(OnceLock::new());
        let (sh, l) = (Arc::clone(&shared), Arc::clone(&landed));
        let worker = std::thread::Builder::new()
            .name("avdsp-load-cal".into())
            .spawn(move || run(&sh, &l, &measure))
            .inspect_err(|e| log::warn!("load calibration: no measuring thread: {e}"))
            .ok();
        Self {
            shared,
            worker,
            sides: [None, None],
            landed,
            status: LoadStatus::default(),
        }
    }

    /// Report each side's state into `status` (the engine's mirror).
    pub(crate) fn share_status(&mut self, status: LoadStatus) {
        self.status = status;
    }

    /// The production calibrator: the rules' small-signal level at the
    /// stage's rate.
    pub(crate) fn spawn() -> Self {
        Self::new(Arc::new(|h, rate, cancel| {
            calibration::load_level_db_cancellable(h, rate, cancel)
                .inspect_err(|e| log::warn!("load calibration: {e}"))
                .ok()
                .flatten()
        }))
    }

    /// Call `landed` after each measurement lands (once).
    pub(crate) fn set_landed(&self, landed: Landed) {
        let _ = self.landed.set(landed);
    }

    /// Each side's calibration for `cfg` with the stage at `rate` (Hz):
    /// its key, its gain (minus the level measured, dB, within
    /// [`audivane_dsp_core::harmonics::volume::load_gain::LOAD_GAIN_MAX_DB`]; imported paths reserve headroom while
    /// pending) and whether it is pending (`None`: no Harmonics side there).
    /// Asks for what is not measured yet (replacing what the side asked
    /// before); never blocks on a measurement.
    pub(crate) fn calibrations(&mut self, cfg: &EngineConfig, rate: u32) -> [Option<SideCal>; 2] {
        let sides = [
            cfg.chain.harmonics.as_ref(),
            cfg.ab.as_ref().and_then(|ab| ab.chain_b.harmonics.as_ref()),
        ];
        let mut out = [None; 2];
        let mut work = self.shared.lock();
        let mut asked = false;
        for (k, h) in sides.into_iter().enumerate() {
            match h.filter(|h| cfg.dsp_enabled && h.is_active()) {
                Some(h) => {
                    let (cal, job) = side(&mut self.sides[k], &work, h, rate);
                    out[k] = Some(cal);
                    if work.wanted[k].as_ref().map(|j| &j.key) != job.as_ref().map(|j| &j.key) {
                        asked |= job.is_some();
                        work.wanted[k] = job;
                    }
                }
                None => {
                    // Nothing to measure for this side: what it asked is stale.
                    work.wanted[k] = None;
                    if let Some(s) = &mut self.sides[k] {
                        s.pending = false;
                    }
                }
            }
        }
        drop(work);
        if asked {
            self.shared.wake.notify_all();
        }
        let status = self.status(cfg);
        *self.status.lock().unwrap_or_else(|e| e.into_inner()) = status;
        out
    }

    /// Each side's gain and whether its measurement is pending, as the
    /// last [`Self::calibrations`] left them (`None`: no Harmonics side
    /// there).
    pub(crate) fn status(&self, cfg: &EngineConfig) -> [Option<(f64, bool)>; 2] {
        let active = [
            cfg.chain.harmonics.as_ref(),
            cfg.ab.as_ref().and_then(|ab| ab.chain_b.harmonics.as_ref()),
        ]
        .map(|h| cfg.dsp_enabled && h.is_some_and(HarmonicsConfig::is_active));
        [0, 1].map(|k| {
            self.sides[k]
                .as_ref()
                .filter(|_| active[k])
                .map(|s| (s.gain_db, s.pending))
        })
    }

    /// Stop the thread (a measurement in progress is cancelled) and return
    /// it to join, which the caller does without holding the lock the
    /// thread's landing callback takes. Shutdown.
    pub(crate) fn stop(&mut self) -> Option<std::thread::JoinHandle<()>> {
        self.shared.lock().stop = true;
        self.shared.wake.notify_all();
        self.worker.take()
    }

    /// The level side A plays `h` at, when `h` is that side's system and
    /// load (a readout of the playing system, edited or not), dB.
    pub(crate) fn level_of(&self, h: &HarmonicsConfig) -> Option<f64> {
        let side = self.sides[0].as_ref()?;
        let measured = calibration::with_load_of(&side.base, h);
        (system_of(h) == side.system && serde_json::to_string(&measured).ok()? == side.measured)
            .then_some(-side.gain_db)
    }
}

impl Drop for LoadCalibrator {
    /// Cancel a measurement in progress and join the thread (unless this
    /// is that thread, dropping the last reference from its callback).
    fn drop(&mut self) {
        self.shared.lock().stop = true;
        self.shared.wake.notify_all();
        if let Some(worker) = self.worker.take()
            && worker.thread().id() != std::thread::current().id()
        {
            let _ = worker.join();
        }
    }
}

/// Side `slot` playing `h` at `rate`: its calibration now and the
/// measurement it wants (`None`: known). A path whose result is pending
/// uses a conservative starting gain for imported circuits.
fn side(
    slot: &mut Option<Side>,
    work: &Work,
    h: &HarmonicsConfig,
    rate: u32,
) -> (SideCal, Option<Job>) {
    let system = system_of(h);
    let previous = slot.take();
    let base = match &previous {
        Some(p) if p.system == system => p.base.clone(),
        _ => base_of(h),
    };
    let measured = calibration::with_load_of(&base, h);
    let json = serde_json::to_string(&measured).unwrap_or_default();
    let job_key = format!("{system}:{json}@{rate}");
    let known = work.known(&job_key);
    let info = LoadCalibration {
        key: key_of(&job_key),
        system: key_of(&system),
        load: load_key(&measured),
        // A cold start or a timed-out swap must not play an imported
        // high-gain chain at unity before the worker can correct it.
        reserve_unmeasured: imported(h),
        required_db: known
            .flatten()
            .map(|level| -level)
            .filter(|db| db.is_finite()),
    };
    let job = known.is_none().then_some(Job {
        key: job_key,
        config: measured,
        rate,
    });
    let cal = SideCal {
        info,
        pending: job.is_some(),
    };
    *slot = Some(Side {
        system,
        base,
        measured: json,
        gain_db: info.target_db(),
        pending: cal.pending,
    });
    (cal, job)
}

fn imported(h: &HarmonicsConfig) -> bool {
    h.devices.iter().any(|d| {
        let HarmonicsDeviceKind::Amplifier(a) = &d.kind else {
            return false;
        };
        a.import_revision.is_some()
            || a.circuit
                .as_ref()
                .is_some_and(|c| matches!(c.model, audivane_protocol::CircuitModel::Custom(_)))
            || a.approximation
                .as_ref()
                .and_then(|f| f.circuit_fit.as_ref())
                .is_some_and(|fit| fit.source_hash.starts_with("quick-v1-"))
    })
}

/// What names a side's system: its preset id, else its wiring (device ids
/// and kinds, and the connections).
fn system_of(h: &HarmonicsConfig) -> String {
    // Keep the stock ID for Reset, but measure the actual imported path.
    // A replacement is a new reference even with the same slot and pins.
    // Component edits and the listener's terminal load keep that reference.
    if imported(h) {
        let devices: Vec<_> = h
            .devices
            .iter()
            .map(|d| {
                let mut revision = None;
                let mut wiring = None;
                let mut fit = None;
                if let HarmonicsDeviceKind::Amplifier(a) = &d.kind {
                    revision = a.import_revision.as_deref();
                    if let Some(c) = &a.circuit
                        && let audivane_protocol::CircuitModel::Custom(deck) = &c.model
                    {
                        wiring = Some((
                            &deck.nodes,
                            &deck.ports,
                            deck.parts
                                .iter()
                                .map(|p| {
                                    let pins = serde_json::to_value(p).ok().and_then(|mut part| {
                                        part.get_mut("pins").map(serde_json::Value::take)
                                    });
                                    (p.id(), std::mem::discriminant(p), pins)
                                })
                                .collect::<Vec<_>>(),
                        ));
                    }
                    fit = a
                        .approximation
                        .as_ref()
                        .and_then(|f| f.circuit_fit.as_ref())
                        .map(|f| &f.source_hash)
                        .filter(|s| s.starts_with("quick-v1-"));
                }
                (
                    &d.id,
                    std::mem::discriminant(&d.kind),
                    revision,
                    wiring,
                    fit,
                )
            })
            .collect();
        return format!("import:{:?}:{devices:?}:{:?}", h.system, h.edges);
    }
    match &h.system {
        Some(id) => format!("id:{id}"),
        None => {
            let devices: Vec<_> = h
                .devices
                .iter()
                .map(|d| (&d.id, std::mem::discriminant(&d.kind)))
                .map(|(id, kind)| format!("{id}/{kind:?}"))
                .collect();
            format!(
                "wiring:{devices:?}:{}",
                serde_json::to_string(&h.edges).unwrap_or_default()
            )
        }
    }
}

/// The system `h` was loaded as: the stock system it names, else `h`
/// itself, at the measured settings.
fn base_of(h: &HarmonicsConfig) -> HarmonicsConfig {
    let mut base = h
        .system
        .as_deref()
        .filter(|_| !imported(h))
        .and_then(audivane_protocol::harmonics_system)
        .map(|s| s.to_config())
        .unwrap_or_else(|| h.clone());
    base.enabled = true;
    base.volume_db = None;
    base.amp_gain = AmpGain::Unity;
    // A first play with compensation must not bake its inverse into
    // the automatic correction (in particular for an imported system).
    base.post_gain_db = 0.0;
    base.amp_protection = AmpProtection::Off;
    base.system = h.system.clone();
    base
}

/// The measuring thread: the wanted measurements not known yet, one at a
/// time, each cancelled once no side wants it; a result lands only if a
/// side still wants it.
fn run(shared: &Shared, landed: &OnceLock<Landed>, measure: &Measure) {
    loop {
        let job = {
            let mut work = shared.lock();
            loop {
                if work.stop {
                    return;
                }
                let next = work
                    .wanted
                    .iter()
                    .flatten()
                    .find(|j| work.known(&j.key).is_none())
                    .cloned();
                if let Some(job) = next {
                    break job;
                }
                work = shared.wake.wait(work).unwrap_or_else(|e| e.into_inner());
            }
        };
        let cancelled = std::cell::Cell::new(false);
        let cancel = || {
            let work = shared.lock();
            let stop = work.stop || !work.wants(&job.key);
            cancelled.set(cancelled.get() || stop);
            stop
        };
        let level = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            measure(&job.config, f64::from(job.rate), &cancel)
        })) {
            Ok(level) => level,
            Err(_) => {
                log::error!(
                    "load calibration: measurement at {} Hz panicked; using no correction",
                    job.rate
                );
                None
            }
        };
        let landed_now = {
            let mut work = shared.lock();
            if work.stop {
                return;
            }
            // Cancelled (asked again if a side wants it again), or no side
            // wants it any more: dropped.
            if !cancelled.get() && work.wants(&job.key) {
                if work.known.len() >= KEEP {
                    work.known.pop_front();
                }
                work.known.push_back((job.key.clone(), level));
                true
            } else {
                false
            }
        };
        if landed_now && let Some(landed) = landed.get() {
            landed();
        }
    }
}

#[cfg(test)]
mod tests;
