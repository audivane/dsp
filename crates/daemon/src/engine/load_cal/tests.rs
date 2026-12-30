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
                    audivane_protocol::HarmonicsDeviceKind::Amplifier(a) => Some(a.input_gain_db),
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

/// A panicking measurement is treated as a failed measurement and does
/// not kill the measuring thread; later measurements still run.
#[test]
fn a_panicking_measurement_leaves_the_thread_running() {
    let calls = Arc::new(AtomicUsize::new(0));
    let c = Arc::clone(&calls);
    let mut cal = LoadCalibrator::new(Arc::new(
        move |_: &HarmonicsConfig, _: f64, _: &dyn Fn() -> bool| {
            if c.fetch_add(1, Ordering::SeqCst) == 0 {
                panic!("injected load calibration panic");
            }
            Some(1.0)
        },
    ));
    let first = engine(with_load(stock("set_amp"), 4.0));
    let start = Instant::now();
    loop {
        let side = cal.calibrations(&first, 48_000)[0].unwrap();
        if !side.pending {
            assert_eq!(side.info.target_db(), 0.0);
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(5), "never failed");
        std::thread::sleep(Duration::from_millis(2));
    }
    let second = engine(with_load(stock("set_amp"), 16.0));
    let level = settled(&mut cal, &second, 48_000);
    assert!((level - 1.0).abs() < 1e-9, "{level}");
    assert_eq!(calls.load(Ordering::SeqCst), 2);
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

#[test]
fn imported_paths_replace_stock_calibration_but_part_edits_keep_the_reference() {
    use crate::harmonics_test_wiring::{amplifier, custom_circuit_config};
    let (mut cal, count) = calibrator();
    // Keep the synthetic load term below the 30 dB correction limit.
    let mut h = with_load(custom_circuit_config(), 10_000.);
    h.system = Some("tube_output_stage".into());
    let stock = stock("tube_output_stage");
    assert_ne!(system_of(&stock), system_of(&h));
    assert_eq!(base_of(&h).devices, h.devices);
    let original = settled(&mut cal, &engine(h.clone()), 96_000);
    let mut changed = power_gain(h, 1.);
    assert_eq!(
        settled(&mut cal, &engine(changed.clone()), 96_000),
        original
    );
    assert_eq!(count.load(Ordering::SeqCst), 1);
    amplifier(&mut changed).import_revision = Some("replaced".into());
    let cfg = engine(changed);
    let pending = cal.calibrations(&cfg, 96_000)[0].unwrap();
    assert!(pending.pending);
    assert!(pending.info.target_db() < 0.);
    let next = settled(&mut cal, &cfg, 96_000);
    assert!((next - original - 0.01).abs() < 1e-9);
    assert_eq!(count.load(Ordering::SeqCst), 2);
}

#[test]
fn legacy_custom_paths_ignore_the_original_stock_calibration() {
    use crate::harmonics_test_wiring::{amplifier, custom_circuit_config};
    let mut h = custom_circuit_config();
    h.system = Some("tube_output_stage".into());
    amplifier(&mut h).import_revision = None;
    assert!(imported(&h));
    assert_eq!(base_of(&h).devices, h.devices);
}

#[test]
fn unmeasured_imports_keep_the_reserve_on_timeout_and_failure() {
    for invalid in [None, Some(f64::NAN)] {
        let mut cal = LoadCalibrator::new(Arc::new(move |_, _, _| invalid));
        let cfg = engine(crate::harmonics_test_wiring::custom_circuit_config());
        let pending = cal.calibrations(&cfg, 96_000)[0].unwrap();
        let old = LoadCalibration {
            required_db: Some(-60.),
            ..Default::default()
        };
        assert!(pending.pending);
        assert_eq!(pending.info.required_db, None);
        assert_eq!(pending.info.entry_db(old, -30., 0.), -30.);
        assert_eq!(settled(&mut cal, &cfg, 96_000), 30.);
        let failed = cal.calibrations(&cfg, 96_000)[0].unwrap();
        assert!(!failed.pending);
        assert_eq!(failed.info.required_db, None);
        assert_eq!(failed.info.target_db(), -30.);
    }
}

#[test]
fn compensation_does_not_change_the_first_play_reference_or_load_key() {
    let mut path = stock("set_amp");
    path.system = None;
    path.post_gain_db = 4.0;
    let mut slot = None;
    let work = Work::default();
    let (initial, job) = side(&mut slot, &work, &path, 48_000);
    assert_eq!(job.unwrap().config.post_gain_db, 0.0);
    path.post_gain_db = -3.0;
    let (edited, _) = side(&mut None, &work, &path, 48_000);
    assert_eq!(edited.info.key, initial.info.key);
    assert_eq!(path.post_gain_db, -3.0);
}
