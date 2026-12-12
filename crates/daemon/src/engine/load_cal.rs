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
//! and starts at its own known value, or at 0 dB while it is pending. The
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

/// Each side's calibration gain (dB, minus the level measured, 0 while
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
    /// The gain it plays, dB: minus the level measured, 0 while pending or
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
    /// [`audivane_dsp_core::harmonics::volume::load_gain::LOAD_GAIN_MAX_DB`]; 0 while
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
/// has 0 dB correction.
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

/// What names a side's system: its preset id, else its wiring (device ids
/// and kinds, and the connections).
fn system_of(h: &HarmonicsConfig) -> String {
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
        .and_then(audivane_protocol::harmonics_system)
        .map(|s| s.to_config())
        .unwrap_or_else(|| h.clone());
    base.enabled = true;
    base.volume_db = None;
    base.amp_gain = AmpGain::Unity;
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
        let level = measure(&job.config, f64::from(job.rate), &cancel);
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
mod tests {
    use super::*;
    use audivane_protocol::{LoadRef, harmonics_system};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    /// A calibrator whose "measurement" reads the load's resistance and the
    /// power amp's input gain, counting the measurements.
    fn calibrator() -> (LoadCalibrator, Arc<AtomicUsize>) {
        let count = Arc::new(AtomicUsize::new(0));
        let c = Arc::clone(&count);
        let cal = LoadCalibrator::new(Arc::new(
            move |h: &HarmonicsConfig, rate: f64, _: &dyn Fn() -> bool| {
                c.fetch_add(1, Ordering::SeqCst);
                let load = calibration::path_order(h).last().copied()?;
                let ohm = match &h.devices[load].inputs[0].impedance {
                    LoadRef::Resistor { ohm } => *ohm,
                    _ => 8.0,
                };
                let gain: f64 = h
                    .devices
                    .iter()
                    .filter_map(|d| match &d.kind {
                        audivane_protocol::HarmonicsDeviceKind::Amplifier(a) => {
                            Some(a.input_gain_db)
                        }
                        _ => None,
                    })
                    .sum();
                // Scaled into the gains' range.
                Some((ohm / 8.0 + gain + rate / 1e6) / 100.0)
            },
        ));
        (cal, count)
    }

    fn engine(h: HarmonicsConfig) -> EngineConfig {
        let mut cfg = EngineConfig {
            dsp_enabled: true,
            ..Default::default()
        };
        cfg.chain.harmonics = Some(HarmonicsConfig { enabled: true, ..h });
        cfg
    }

    fn stock(id: &str) -> HarmonicsConfig {
        HarmonicsConfig {
            system: Some(id.into()),
            ..harmonics_system(id).unwrap().to_config()
        }
    }

    fn with_load(mut h: HarmonicsConfig, ohm: f64) -> HarmonicsConfig {
        let load = *calibration::path_order(&h).last().unwrap();
        h.devices[load].inputs[0].impedance = LoadRef::Resistor { ohm };
        h
    }

    impl LoadCalibrator {
        /// Each side's level as its gain plays it (minus the gain).
        fn levels(&mut self, cfg: &EngineConfig, rate: u32) -> [f64; 2] {
            self.calibrations(cfg, rate)
                .map(|c| c.map_or(0.0, |c| -c.info.target_db()))
        }
    }

    fn power_gain(mut h: HarmonicsConfig, db: f64) -> HarmonicsConfig {
        let power = calibration::power_amp(&h).unwrap();
        if let audivane_protocol::HarmonicsDeviceKind::Amplifier(a) = &mut h.devices[power].kind {
            a.input_gain_db += db;
        }
        h
    }

    /// `cal`'s side A level once its measurements land.
    fn settled(cal: &mut LoadCalibrator, cfg: &EngineConfig, rate: u32) -> f64 {
        let start = Instant::now();
        loop {
            let side = cal.calibrations(cfg, rate)[0].unwrap();
            if !side.pending {
                return -side.info.target_db();
            }
            assert!(start.elapsed() < Duration::from_secs(5), "never landed");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// A new load is measured (the side plays its previous level until it
    /// lands); a part edit keeps the level (it changes the level as on a
    /// real amp); a new system or rate is measured; a system and load seen
    /// before take their result at once.
    #[test]
    fn the_calibration_follows_the_system_load_and_rate_not_part_edits() {
        let (mut cal, count) = calibrator();
        let set = with_load(stock("set_amp"), 16.0);
        let gain0 = power_gain(stock("set_amp"), 0.0);
        let stock_gain = match &gain0.devices[calibration::power_amp(&gain0).unwrap()].kind {
            audivane_protocol::HarmonicsDeviceKind::Amplifier(a) => a.input_gain_db,
            _ => unreachable!(),
        };
        let expect = |ohm: f64, rate: f64| (ohm / 8.0 + stock_gain + rate / 1e6) / 100.0;
        let level = settled(&mut cal, &engine(set.clone()), 48_000);
        assert!((level - expect(16.0, 48e3)).abs() < 1e-9, "{level}");
        // A part edit: no measurement, the same level.
        let edited = power_gain(set.clone(), 3.0);
        let n = count.load(Ordering::SeqCst);
        assert_eq!(cal.levels(&engine(edited.clone()), 48_000)[0], level);
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(count.load(Ordering::SeqCst), n, "a part edit measured");
        // A new load on the edited system: no correction (never the
        // previous load's) until the stock system (not the edit) is
        // measured with the new load.
        let loaded = with_load(edited.clone(), 4.0);
        assert_eq!(cal.levels(&engine(loaded.clone()), 48_000)[0], 0.0);
        let level4 = settled(&mut cal, &engine(loaded.clone()), 48_000);
        assert!((level4 - expect(4.0, 48e3)).abs() < 1e-9, "{level4}");
        // A new rate is measured.
        let at96 = settled(&mut cal, &engine(loaded.clone()), 96_000);
        assert!((at96 - expect(4.0, 96e3)).abs() < 1e-9, "{at96}");
        // Another system, then back: the first is remembered.
        let other = with_load(stock("class_ab_ss_amp"), 16.0);
        settled(&mut cal, &engine(other), 48_000);
        let n = count.load(Ordering::SeqCst);
        let back = cal.levels(&engine(set), 48_000)[0];
        assert!((back - expect(16.0, 48e3)).abs() < 1e-9, "{back}");
        assert_eq!(count.load(Ordering::SeqCst), n, "remeasured a known system");
        // A config without a preset id is its own system as first played.
        let custom = HarmonicsConfig {
            system: None,
            ..power_gain(with_load(stock("set_amp"), 16.0), 2.0)
        };
        let custom_level = settled(&mut cal, &engine(custom.clone()), 48_000);
        assert!((custom_level - (expect(16.0, 48e3) + 0.02)).abs() < 1e-9);
        let n = count.load(Ordering::SeqCst);
        assert_eq!(
            cal.levels(&engine(power_gain(custom, 1.0)), 48_000)[0],
            custom_level
        );
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(count.load(Ordering::SeqCst), n, "a part edit measured");
    }

    /// Latest only: a side that moves on before its measurement lands
    /// cancels it (the running render stops), and a result nobody wants is
    /// dropped, so the load in use is measured next, not after stale jobs.
    /// Dropping the calibrator cancels and joins the thread.
    #[test]
    fn a_stale_request_is_cancelled_and_dropped() {
        use std::sync::atomic::AtomicBool;
        let started = Arc::new(AtomicUsize::new(0));
        let cancelled = Arc::new(AtomicUsize::new(0));
        let release = Arc::new(AtomicBool::new(false));
        let (s, c, r) = (
            Arc::clone(&started),
            Arc::clone(&cancelled),
            Arc::clone(&release),
        );
        let mut cal = LoadCalibrator::new(Arc::new(
            move |h: &HarmonicsConfig, _, cancel: &dyn Fn() -> bool| {
                s.fetch_add(1, Ordering::SeqCst);
                let load = calibration::path_order(h).last().copied()?;
                let ohm = match &h.devices[load].inputs[0].impedance {
                    LoadRef::Resistor { ohm } => *ohm,
                    _ => 8.0,
                };
                // A slow render: until released, or cancelled.
                while !r.load(Ordering::SeqCst) {
                    if cancel() {
                        c.fetch_add(1, Ordering::SeqCst);
                        return None;
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
                Some(ohm)
            },
        ));
        let wait = |what: &str, f: &dyn Fn() -> bool| {
            let start = Instant::now();
            while !f() {
                assert!(start.elapsed() < Duration::from_secs(5), "{what}");
                std::thread::sleep(Duration::from_millis(1));
            }
        };
        let first = engine(with_load(stock("set_amp"), 4.0));
        cal.levels(&first, 48_000);
        wait("first started", &|| started.load(Ordering::SeqCst) == 1);
        // The load moves on: the running measurement is cancelled.
        let second = engine(with_load(stock("set_amp"), 16.0));
        assert_eq!(cal.levels(&second, 48_000)[0], 0.0);
        assert_eq!(cal.status(&second)[0], Some((0.0, true)));
        wait("first cancelled", &|| cancelled.load(Ordering::SeqCst) == 1);
        wait("second started", &|| started.load(Ordering::SeqCst) == 2);
        release.store(true, Ordering::SeqCst);
        let level = settled(&mut cal, &second, 48_000);
        assert_eq!(level, 16.0);
        assert_eq!(cal.status(&second)[0], Some((-16.0, false)));
        // The first load was never stored: asked again, it is measured.
        let n = started.load(Ordering::SeqCst);
        assert_eq!(settled(&mut cal, &first, 48_000), 4.0);
        assert_eq!(started.load(Ordering::SeqCst), n + 1);
        // A measurement running at shutdown is cancelled and the thread
        // joined ([`LoadCalibrator::stop`]); nothing runs after it.
        release.store(false, Ordering::SeqCst);
        cal.levels(&engine(with_load(stock("set_amp"), 2.0)), 48_000);
        wait("third started", &|| started.load(Ordering::SeqCst) == n + 2);
        cal.stop().expect("the thread").join().unwrap();
        assert_eq!(cancelled.load(Ordering::SeqCst), 2);
        assert!(cal.stop().is_none(), "stopped twice");
        cal.levels(&engine(with_load(stock("set_amp"), 3.0)), 48_000);
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(
            started.load(Ordering::SeqCst),
            n + 2,
            "measured after shutdown"
        );
        drop(cal);
    }

    /// The results kept are bounded: the oldest goes first.
    #[test]
    fn the_results_kept_are_bounded() {
        let (mut cal, _) = calibrator();
        for k in 0..KEEP + 8 {
            settled(
                &mut cal,
                &engine(with_load(stock("set_amp"), 1.0 + k as f64)),
                48_000,
            );
        }
        assert_eq!(cal.shared.lock().known.len(), KEEP);
    }
}
