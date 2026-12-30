//! Every stock Harmonics system follows the calibration rules
//! ([`audivane_dsp_core::harmonics::calibration`]): the Source at line
//! level, the power amp's clip at its calibrated knob position at Gain 0,
//! and unity level against Harmonics off on small signals on its own load.
//!
//! `cargo test -p audivane-dsp-core --test harmonics -- --ignored --exact
//! stock_calibration::regenerate` writes the calibrated values to
//! `target/stock_calibration.json` for the stock data
//! (`crates/protocol/catalog/harmonics_systems.json`). Set `AUDIVANE_SYSTEMS`
//! to a comma-separated list of stock IDs to regenerate only those systems.
//!
//! Routine runs check two representative systems. Run the whole catalog
//! with `--features qualification` after a change to Harmonics physics,
//! calibration or `harmonics_systems.json`:
//! `cargo nextest run -p audivane-dsp-core --features qualification --test harmonics
//! -E 'test(/^stock_calibration::/)'`.

use audivane_dsp_core::harmonics::calibration::{
    CLIP_TOLERANCE_DB, LEVEL_TOLERANCE_DB, calibrate, measure, path_order,
};
use audivane_protocol::{HARMONICS_LINE_PEAK_V, HarmonicsConfig, harmonics_systems};

/// `f` of each job, a few at a time (heavy renders), in order.
fn parallel<J: Sync, T: Send>(jobs: &[J], f: impl Fn(&J) -> T + Sync) -> Vec<T> {
    let workers = std::env::var("AUDIVANE_CPUS")
        .ok()
        .and_then(|n| n.parse::<usize>().ok())
        .unwrap_or_else(|| std::thread::available_parallelism().map_or(1, |n| n.get()))
        .clamp(1, jobs.len().max(1));
    let next = std::sync::atomic::AtomicUsize::new(0);
    let results = std::sync::Mutex::new(Vec::new());
    std::thread::scope(|s| {
        for _ in 0..workers {
            s.spawn(|| {
                loop {
                    let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let Some(job) = jobs.get(i) else { break };
                    let out = f(job);
                    results.lock().unwrap().push((i, out));
                }
            });
        }
    });
    let mut results = results.into_inner().unwrap();
    results.sort_by_key(|(i, _)| *i);
    results.into_iter().map(|(_, out)| out).collect()
}

/// Run `f` on selected stock systems, a few at a time (heavy renders).
fn each_system<T: Send>(f: impl Fn(&str, HarmonicsConfig) -> T + Sync) -> Vec<(String, T)> {
    let catalog = harmonics_systems();
    let systems = match std::env::var("AUDIVANE_SYSTEMS") {
        Ok(ids) => ids
            .split(',')
            .map(|id| {
                audivane_protocol::harmonics_system(id.trim())
                    .unwrap_or_else(|| panic!("unknown stock system {id:?}"))
            })
            .collect::<Vec<_>>(),
        Err(_) => catalog.iter().collect(),
    };
    let out = parallel(&systems, |system| {
        let mut config = system.to_config();
        config.enabled = true;
        f(&system.id, config)
    });
    systems.iter().map(|s| s.id.to_string()).zip(out).collect()
}

/// One SET circuit and the class D fit (whose clip sits above the knob's
/// top) keep `measure` and the calibration rules exercised in routine runs;
/// the whole catalog runs under `qualification`.
#[test]
fn representative_stock_systems_are_calibrated() {
    assert_calibration(|id| matches!(id, "set_amp" | "class_d_amp"));
}

// Every catalog index belongs to exactly one qualification shard.
// Round-robin assignment spreads adjacent systems of the same circuit family.
#[cfg(feature = "qualification")]
const CALIBRATION_SHARDS: usize = 4;

#[cfg(feature = "qualification")]
macro_rules! calibration_shards {
    ($($name:ident: $shard:literal;)*) => {
        $(
            #[test]
            fn $name() {
                let ids = harmonics_systems()
                    .iter()
                    .skip($shard)
                    .step_by(CALIBRATION_SHARDS)
                    .map(|s| s.id.as_str())
                    .collect::<Vec<_>>();
                assert_calibration(|id| ids.contains(&id));
            }
        )*
    };
}

#[cfg(feature = "qualification")]
calibration_shards! {
    qualification_stock_calibration_shard_0: 0;
    qualification_stock_calibration_shard_1: 1;
    qualification_stock_calibration_shard_2: 2;
    qualification_stock_calibration_shard_3: 3;
}

fn assert_calibration(selected: impl Fn(&str) -> bool) {
    let systems = harmonics_systems()
        .iter()
        .filter(|system| selected(&system.id))
        .collect::<Vec<_>>();
    assert!(!systems.is_empty());
    let measured = parallel(&systems, |system| {
        let mut config = system.to_config();
        config.enabled = true;
        let source = path_order(&config)[0];
        let source_v = config.devices[source].outputs[0].nominal_peak_v;
        (source_v, measure(&config).unwrap())
    });
    let results = systems.into_iter().map(|s| &s.id).zip(measured);
    let mut failures = Vec::new();
    for (id, (source_v, m)) in results {
        if (source_v - HARMONICS_LINE_PEAK_V).abs() > 1e-9 {
            failures.push(format!("{id}: Source at {source_v} V"));
        }
        // The push-pull music fit clips above the knob's top with the
        // stock sensitivity. The tube-rectified music fit has no
        // crossing in the probe range. The class D curve's edge sits past
        // full scale at Gain 0 (drive -2.1 dB): it reads its static clip
        // curve past it, so it crosses above the knob's top.
        let expected_clip_db = match id.as_str() {
            "pp_amp" => Some(3.04),
            "class_d_amp" => Some(3.37),
            "pp_amp_tube_rectifier" => None,
            _ => Some(0.0),
        };
        match (m.clip_db, expected_clip_db) {
            (Some(clip), Some(expected)) if (clip - expected).abs() > CLIP_TOLERANCE_DB => {
                failures.push(format!(
                    "{id}: clips at {clip:+.2} dB on the knob, expected {expected:+.2}"
                ));
            }
            (None, Some(expected)) if expected != 0.0 => {
                failures.push(format!("{id}: expected a clip at {expected:+.2} dB"));
            }
            (Some(clip), None) => failures.push(format!(
                "{id}: clips at {clip:+.2} dB on the knob, expected no crossing"
            )),
            // A path that never compresses within the probe's range (a
            // line stage) has no clip to place.
            _ => {}
        }
        if m.small_signal_db.abs() > LEVEL_TOLERANCE_DB {
            failures.push(format!(
                "{id}: {:+.2} dB against Harmonics off",
                m.small_signal_db
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// These power fits have their own clip positions at Gain 0.
/// Select the fits explicitly because these systems start in Circuit mode.
#[cfg(feature = "qualification")]
#[test]
fn qualification_power_approximations_clip_at_their_calibrated_knob_positions() {
    use audivane_protocol::{HarmonicsDeviceKind, HarmonicsModelKind};

    for (id, expected_clip_db) in [("set_amp_rectified", 0.00), ("tube_preamps_class_a", 0.17)] {
        let mut config = harmonics_systems()
            .iter()
            .find(|system| system.id == id)
            .unwrap()
            .to_config();
        for device in &mut config.devices {
            if let HarmonicsDeviceKind::Amplifier(amp) = &mut device.kind
                && amp.approximation.is_some()
            {
                amp.active_model = HarmonicsModelKind::Approximation;
            }
        }
        let clip = measure(&config).unwrap().clip_db.unwrap();
        assert!(
            (clip - expected_clip_db).abs() <= CLIP_TOLERANCE_DB,
            "{id}: approximation clips at {clip:+.2} dB on the knob, expected {expected_clip_db:+.2}"
        );
    }
}

/// The output calibration follows the load in use:
/// every stock system into a flat resistor and into a headphone load (a
/// line-level system into two resistors), calibrated as the engine does
/// for the load in use, plays within 0.5 dB of Harmonics off on small
/// signals.
#[test]
fn the_output_calibration_follows_the_load() {
    assert_output_calibration(|id| matches!(id, "tube_otl_headphone" | "class_d_amp"));
}

#[cfg(feature = "qualification")]
#[test]
fn qualification_every_stock_system_is_calibrated_on_alternate_loads() {
    assert_output_calibration(|_| true);
}

fn assert_output_calibration(selected: impl Fn(&str) -> bool) {
    use audivane_dsp_core::harmonics::calibration::{
        load_level_db, load_level_with_gain_db, tone_level_db,
    };
    use audivane_protocol::{HarmonicsJackLevel, LoadRef};
    const RATE: f64 = 48_000.0;
    // Every system into each of its two loads, one job each.
    let jobs: Vec<(String, HarmonicsConfig, LoadRef)> = harmonics_systems()
        .iter()
        .filter(|system| selected(&system.id))
        .flat_map(|system| {
            let mut config = system.to_config();
            config.enabled = true;
            let load = *path_order(&config).last().unwrap();
            let loads = match config.devices[load].inputs[0].level {
                HarmonicsJackLevel::Line => [
                    LoadRef::Resistor { ohm: 10_000.0 },
                    LoadRef::Resistor { ohm: 600.0 },
                ],
                _ => [
                    LoadRef::Resistor { ohm: 8.0 },
                    LoadRef::Archetype {
                        id: "headphone_planar".into(),
                    },
                ],
            };
            loads.map(|impedance| {
                let mut c = config.clone();
                c.devices[load].inputs[0].impedance = impedance.clone();
                (system.id.to_string(), c, impedance)
            })
        })
        .collect();
    // The calibration as the chain plays it (a live gain at the path's
    // end), checked on the actual level: the ungated K-weighted reference,
    // and into a resistor (a flat load) a plain 1 kHz tone's RMS.
    let results = parallel(&jobs, |(_, c, load)| {
        let before = load_level_db(c, RATE).unwrap();
        let after = load_level_with_gain_db(c, RATE, -before).unwrap();
        let tone = matches!(load, LoadRef::Resistor { .. })
            .then(|| tone_level_db(c, RATE, -before, 1_000.0).unwrap());
        (before, after, tone)
    });
    let otl = jobs
        .iter()
        .zip(&results)
        .filter_map(|((id, ..), (before, ..))| (id == "tube_otl_headphone").then_some(*before))
        .collect::<Vec<_>>();
    assert_eq!(otl.len(), 2);
    assert!(
        (otl[0] - otl[1]).abs() > 0.5,
        "the OTL needs distinct corrections: {otl:?}"
    );
    let mut failures = Vec::new();
    for ((id, _, load), (before, after, tone)) in jobs.iter().zip(results) {
        eprintln!("{id} into {load:?}: {before:+.2} dB, calibrated {after:+.3} dB, tone {tone:?}");
        if after.is_nan() || after.abs() > 0.5 {
            failures.push(format!("{id} into {load:?}: {after:+.2} dB"));
        }
        if let Some(tone) = tone
            && (tone.is_nan() || tone.abs() > 0.5)
        {
            failures.push(format!("{id} into {load:?}: a 1 kHz tone {tone:+.2} dB"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// Write the calibrated values of every stock system (the Source and jack
/// references, each amplifier's input gain) to `target/stock_calibration.json`.
#[test]
#[ignore = "regenerates the stock calibration (minutes of renders)"]
fn regenerate() {
    let results = each_system(|_, config| {
        let calibrated = calibrate(&config).unwrap();
        let after = measure(&calibrated).unwrap();
        (calibrated, after)
    });
    let mut out = serde_json::Map::new();
    for (id, (c, after)) in &results {
        let devices: serde_json::Map<String, serde_json::Value> = c
            .devices
            .iter()
            .map(|d| {
                (
                    d.id.clone(),
                    serde_json::json!({
                        "inputs": d.inputs.iter().map(|j| j.nominal_peak_v).collect::<Vec<_>>(),
                        "outputs": d.outputs.iter().map(|j| j.nominal_peak_v).collect::<Vec<_>>(),
                        "input_gain_db": d.input_gain_db(),
                    }),
                )
            })
            .collect();
        println!(
            "{id:26} clip {:?} small {:+.3}",
            after.clip_db.map(|c| (c * 100.0).round() / 100.0),
            after.small_signal_db
        );
        out.insert(id.clone(), serde_json::Value::Object(devices));
    }
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../target/stock_calibration.json"
    );
    std::fs::write(path, serde_json::to_string_pretty(&out).unwrap()).unwrap();
}
