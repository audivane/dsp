use super::super::store::{migrate_volume_modes, parse_migrating, tmp_path};
use super::super::{CONFIG_VERSION, ConfigStore, validate};
use super::{capture_warnings, valid};
use audivane_protocol::RateTarget;
use audivane_protocol::ipc::AbB;
use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "avdsp-cfg-test-{}-{name}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .subsec_nanos()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn round_trip_is_versioned_and_atomic() {
    let dir = temp_dir("roundtrip");
    let store = ConfigStore::new(dir.join("config.json"));
    let mut cfg = valid();
    cfg.quantum = 512;
    cfg.alsa_periods = 2;
    cfg.dsp_enabled = false;
    store.save(&cfg).unwrap();
    let text = fs::read_to_string(store.path()).unwrap();
    let value: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(value["version"], CONFIG_VERSION);
    assert_eq!(value["config"]["device"], "hw:0,0");
    assert_eq!(value["config"]["alsa_periods"], 2);
    let loaded = store.load();
    assert!(loaded.warning.is_none(), "{:?}", loaded.warning);
    assert_eq!(loaded.config, cfg);
    // No temp file left behind.
    assert!(
        fs::read_dir(&dir).unwrap().all(|e| !e
            .unwrap()
            .file_name()
            .to_string_lossy()
            .contains(".tmp."))
    );
    fs::remove_dir_all(&dir).unwrap();
}

/// A replacement that fails before its rename (the temp file cannot be
/// written) or is cut short by a crash (a partial temp file left behind)
/// never reaches `config.json`: the last good config still loads, without
/// a warning or a backup, and the next save replaces it.
#[test]
fn an_interrupted_save_keeps_the_last_good_config() {
    let dir = temp_dir("interrupted");
    let store = ConfigStore::new(dir.join("config.json"));
    let mut good = valid();
    good.quantum = 512;
    store.save(&good).unwrap();
    let good_bytes = fs::read(store.path()).unwrap();
    let mut next = good.clone();
    next.quantum = 2048;
    let tmp = tmp_path(store.path());

    // The write fails: the temp path is taken by a directory.
    fs::create_dir(&tmp).unwrap();
    assert!(store.save(&next).is_err(), "the injected failure took");
    fs::remove_dir(&tmp).unwrap();
    assert_eq!(fs::read(store.path()).unwrap(), good_bytes);
    let loaded = store.load();
    assert_eq!(loaded.config, good);
    assert!(loaded.warning.is_none(), "{:?}", loaded.warning);

    // A crash between the write and the rename: half the new file.
    let doc =
        serde_json::to_vec_pretty(&serde_json::json!({"version": 1, "config": next})).unwrap();
    fs::write(&tmp, &doc[..doc.len() / 2]).unwrap();
    let loaded = store.load();
    assert_eq!(loaded.config, good);
    assert!(loaded.warning.is_none(), "{:?}", loaded.warning);
    assert!(
        fs::read_dir(&dir).unwrap().all(|e| !e
            .unwrap()
            .file_name()
            .to_string_lossy()
            .contains("corrupt-")),
        "the good config was not moved aside"
    );
    store.save(&next).unwrap();
    assert_eq!(store.load().config, next);
    assert!(!tmp.exists());
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn bare_config_is_accepted_and_unknown_fields_ignored() {
    let dir = temp_dir("bare");
    let path = dir.join("config.json");
    fs::write(
        &path,
        r#"{"device":"hw:1,2","quantum":256,"future_field":{"x":1}}"#,
    )
    .unwrap();
    let loaded = ConfigStore::new(&path).load();
    assert_eq!(loaded.config.device, "hw:1,2");
    assert_eq!(loaded.config.quantum, 256);
    assert!(loaded.warning.is_none());
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn saved_enabled_stems_loads_even_without_a_model_installed() {
    let dir = temp_dir("enabled-stems");
    let path = dir.join("config.json");
    fs::write(
        &path,
        r#"{"device":"hw:1,2","stems":{"enabled":true,"model":"four-0123456789ab"}}"#,
    )
    .unwrap();
    let loaded = ConfigStore::new(&path).load();
    assert!(loaded.warning.is_none());
    assert!(loaded.config.stems.enabled);
    assert_eq!(
        loaded.config.stems.model.as_deref(),
        Some("four-0123456789ab")
    );
    validate(&loaded.config).unwrap();
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn stored_harmonics_graph_round_trips() {
    let dir = temp_dir("harmonics-roundtrip");
    let store = ConfigStore::new(dir.join("config.json"));
    let system = audivane_protocol::harmonics_system("tube_output_stage").unwrap();
    let mut graph = system.to_config();
    graph.system = Some(system.id.to_string());
    let mut cfg = valid();
    cfg.chain.harmonics = Some(graph);
    store.save(&cfg).unwrap();

    let saved = fs::read_to_string(store.path()).unwrap();
    assert!(!parse_migrating(&saved).unwrap().2);
    assert_eq!(store.load().config.chain.harmonics, cfg.chain.harmonics);
    assert_eq!(fs::read_to_string(store.path()).unwrap(), saved);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_012_harmonics_graph_loads_without_rewriting_its_fit() {
    use serde_json::{Value, json};

    let dir = temp_dir("old-harmonics");
    let store = ConfigStore::new(dir.join("config.json"));
    let graph: Value = serde_json::from_str(include_str!(
        "../fixtures/harmonics-tube-output-stage-0.12.0.json"
    ))
    .unwrap();
    let expected = serde_json::from_value(graph.clone()).unwrap();
    let saved = json!({"version": 1, "config": {
        "device": FIXTURE_DEVICE, "quantum": 256, "chain": {"harmonics": graph},
    }})
    .to_string();
    fs::write(store.path(), &saved).unwrap();

    let loaded = store.load();
    assert!(loaded.warning.is_none(), "{:?}", loaded.warning);
    assert_eq!(loaded.config.quantum, 256);
    assert_eq!(loaded.config.chain.harmonics, Some(expected));
    assert_eq!(fs::read_to_string(store.path()).unwrap(), saved);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn unreadable_harmonics_is_skipped_on_each_saved_path() {
    use serde_json::json;

    let dir = temp_dir("unreadable-harmonics");
    let store = ConfigStore::new(dir.join("config.json"));
    let system = audivane_protocol::harmonics_system("tube_output_stage").unwrap();
    let graph = system.to_config();
    let mut old = json!(graph);
    old["drive_follows_volume"] = json!(true);

    let mut saved = json!({
        "version": 1,
        "config": {
            "device": FIXTURE_DEVICE,
            "quantum": 256,
            "chain": {"harmonics": old},
            "ab": {
                "b": {"chain": {"harmonics": {"devices": [], "edges": []}}},
                "chain_b": {"harmonics": old}
            },
            "outputs": {"followers": [{
                "device": "hw:CARD=USB,DEV=1",
                "chain_patch": {"harmonics": old, "eq": null}
            }]}
        }
    });
    fs::write(store.path(), saved.to_string()).unwrap();
    let (loaded, warnings) = capture_warnings(|| store.load());
    assert!(loaded.warning.is_none(), "{:?}", loaded.warning);
    assert_eq!(loaded.config.quantum, 256);
    assert!(loaded.config.chain.harmonics.is_none());
    assert!(loaded.config.ab.unwrap().chain_b.harmonics.is_none());
    assert_eq!(
        loaded.config.outputs.followers[0].chain_patch,
        Some(json!({"eq": null}))
    );
    for at in [
        "/chain",
        "/ab/b/chain",
        "/ab/chain_b",
        "outputs.followers[0].chain_patch",
    ] {
        let expected = format!("{at}: skipping Harmonics");
        assert!(
            warnings
                .iter()
                .any(|warning| warning.starts_with(&expected)),
            "{warnings:?}"
        );
    }
    let rewritten = fs::read_to_string(store.path()).unwrap();
    assert!(!parse_migrating(&rewritten).unwrap().2);

    saved["config"]["chain"]["harmonics"] = json!(graph);
    saved["config"]["ab"] =
        json!({"b": {"patch": {"harmonics": {"routing": "parallel"}, "eq": null}}});
    fs::write(store.path(), saved.to_string()).unwrap();
    let (loaded, warnings) = capture_warnings(|| store.load());
    let ab = loaded.config.ab.unwrap();
    assert_eq!(ab.b, AbB::Patch(json!({"eq": null})));
    assert_eq!(ab.chain_b.harmonics.as_ref(), Some(&graph));
    assert!(
        warnings
            .iter()
            .any(|warning| warning.starts_with("ab.b.patch: skipping Harmonics")),
        "{warnings:?}"
    );
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn retired_crossfeed_levels_warn_and_are_written_out_of_configs() {
    use serde_json::json;

    let dir = temp_dir("retired-crossfeed");
    let store = ConfigStore::new(dir.join("config.json"));
    let saved = json!({
        "device": FIXTURE_DEVICE,
        "chain": {"crossfeed": {"level": "peak_safe", "width": 0.7}},
        "ab": {"b": {"patch": {"crossfeed": {"level": "matched", "width": 0.8}}}}
    });
    fs::write(store.path(), saved.to_string()).unwrap();

    let (loaded, warnings) = capture_warnings(|| store.load());
    assert!(loaded.warning.is_none(), "{:?}", loaded.warning);
    assert_eq!(loaded.config.chain.crossfeed.unwrap().width, 0.7);
    let ab = loaded.config.ab.unwrap();
    assert_eq!(ab.chain_b.crossfeed.unwrap().width, 0.8);
    assert_eq!(ab.b, AbB::Patch(json!({"crossfeed": {"width": 0.8}})));
    for level in ["peak_safe", "matched"] {
        let expected = format!(r#"config: dropping retired crossfeed level "{level}""#);
        assert!(
            warnings
                .iter()
                .any(|warning| warning.starts_with(&expected)),
            "{warnings:?}"
        );
    }
    let rewritten = fs::read_to_string(store.path()).unwrap();
    assert!(!rewritten.contains("peak_safe"));
    assert!(!parse_migrating(&rewritten).unwrap().2);
    fs::remove_dir_all(dir).unwrap();
}

const FIXTURE_DEVICE: &str = "hw:CARD=USB,DEV=0";

fn store_with_fixture_device(path: impl Into<PathBuf>) -> ConfigStore {
    ConfigStore::new(path).with_default_device(|| Some(FIXTURE_DEVICE.into()))
}

fn expected_fixture_device() -> &'static str {
    if crate::engine::HAS_OUTPUT_DRIVER {
        FIXTURE_DEVICE
    } else {
        ""
    }
}

#[test]
fn corrupt_file_is_backed_up() {
    let dir = temp_dir("corrupt");
    let path = dir.join("config.json");
    fs::write(&path, "{ this is not json").unwrap();
    let loaded = store_with_fixture_device(&path).load();
    assert!(!path.exists());
    assert!(
        loaded.warning.as_deref().unwrap().contains("invalid"),
        "{:?}",
        loaded.warning
    );
    let backups: Vec<_> = fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.contains("corrupt-"))
        .collect();
    assert_eq!(backups.len(), 1, "{backups:?}");
    assert_eq!(loaded.config.device, expected_fixture_device());
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_stale_chain_b_in_the_file_is_realigned_not_discarded() {
    let dir = temp_dir("stale-ab");
    let path = dir.join("config.json");
    // Chain A upsamples x4 but chain B was left off; the old file would
    // fail validation and be treated as corrupt.
    fs::write(
            &path,
            r#"{"device":"hw:0,0","chain":{"upsampler":{"target":{"ratio":4}}},"ab":{"b":{"chain":{"output":{"bits":24,"dither":"tpdf"}}}}}"#,
        )
        .unwrap();
    let loaded = ConfigStore::new(&path).load();
    assert!(
        loaded
            .warning
            .as_deref()
            .is_some_and(|w| w.contains("chain A")),
        "{:?}",
        loaded.warning
    );
    assert!(path.exists(), "the config must not be moved aside");
    assert!(validate(&loaded.config).is_ok());
    assert_eq!(
        loaded.config.ab.unwrap().chain_b.upsampler.target,
        RateTarget::Ratio(4)
    );
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn missing_file_yields_defaults_with_a_device() {
    let dir = temp_dir("missing");
    let store = store_with_fixture_device(dir.join("config.json"));
    let loaded = store.load();
    assert!(loaded.warning.is_none(), "{:?}", loaded.warning);
    assert_eq!(loaded.config.device, expected_fixture_device());
    assert_eq!(
        (loaded.config.quantum, loaded.config.alsa_periods),
        (256, 3)
    );
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn legacy_buffer_settings_survive_load_and_resave() {
    let dir = temp_dir("legacy-buffer");
    let store = store_with_fixture_device(dir.join("config.json"));
    for quantum in [None, Some(512_u32)] {
        let mut saved =
            serde_json::json!({"version": CONFIG_VERSION, "config": {"device": FIXTURE_DEVICE}});
        if let Some(q) = quantum {
            saved["config"]["quantum"] = q.into();
        }
        fs::write(store.path(), saved.to_string()).unwrap();
        let loaded = store.load();
        assert!(loaded.warning.is_none(), "{:?}", loaded.warning);
        assert_eq!(loaded.config.quantum, quantum.unwrap_or(1024));
        assert_eq!(loaded.config.alsa_periods, 3);
        store.save(&loaded.config).unwrap();
        assert_eq!(store.load().config, loaded.config);
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn invalid_saved_period_count_is_rejected() {
    let dir = temp_dir("invalid-period-count");
    let store = store_with_fixture_device(dir.join("config.json"));
    for periods in [0, 1, 4, u32::MAX] {
        let mut cfg = valid();
        cfg.alsa_periods = periods;
        assert!(validate(&cfg).unwrap_err().contains("alsa_periods"));
        let saved = serde_json::json!({"version": CONFIG_VERSION, "config": cfg});
        fs::write(store.path(), saved.to_string()).unwrap();
        let loaded = store.load();
        assert!(loaded.warning.unwrap().contains("alsa_periods"));
        assert_eq!(loaded.config.alsa_periods, 3);
    }
    fs::remove_dir_all(dir).unwrap();
}

/// Old volume modes become a software knob at the level they were heard
/// at. The mixer stays where it was (at or below 0 dB), so the output is
/// never heard louder, whatever the mixer holds. A follower that follows
/// keeps its level. The ceiling allows no more than it did.
#[test]
fn old_volume_modes_migrate_without_raising_anything() {
    let old_heard = |mode: &str, hw: Option<f64>, v: f64| match mode {
        "software" => hw.unwrap_or(0.0) + v,
        _ => v,
    };
    for mode in ["auto", "hardware", "hybrid", "software"] {
        for hw in [None, Some(-12.0), Some(0.0)] {
            for v in [-70.0_f64, -30.0, -6.0, 0.0] {
                let mut volume =
                    serde_json::json!({"volume_db": v, "mode": mode, "max_volume_db": -2.0});
                if let Some(h) = hw {
                    volume["hardware_db"] = h.into();
                }
                let mut root = serde_json::json!({
                    "device": "hw:0,0",
                    "volume": volume,
                    "outputs": {"followers": [{"device": "hw:1,0", "volume_db": -20.0,
                        "follow_volume": true, "follow_ref_db": -30.0}]},
                });
                assert!(migrate_volume_modes(&mut root));
                let at = format!("{mode} hw {hw:?} v {v}");
                assert!(root.get("trims").is_none(), "{at}");
                let vol = &root["volume"];
                assert!(vol.get("mode").is_none() && vol.get("hardware_db").is_none());
                let knob = vol["volume_db"].as_f64().unwrap();
                let v_in = v.min(-2.0);
                let heard = old_heard(mode, hw, v_in);
                // Heard now: the mixer as left plus the knob.
                for mixer in [0.0, -12.0, -60.0] {
                    assert!(mixer + knob <= heard + 1e-9, "{at}: louder");
                }
                assert!((knob - heard).abs() < 1e-9, "{at}: {knob} vs {heard}");
                let ceiling = vol["max_volume_db"].as_f64().unwrap();
                assert!(ceiling <= old_heard(mode, hw, -2.0) + 1e-9, "{at}");
                let f = &root["outputs"]["followers"][0];
                let (own, r) = (
                    f["volume_db"].as_f64().unwrap(),
                    f["follow_ref_db"].as_f64().unwrap(),
                );
                let old_level = (-20.0 + v_in + 30.0_f64).min(0.0);
                let new_level = (own + knob - r).min(0.0);
                assert!(
                    (new_level - old_level).abs() < 1e-9,
                    "{at}: follower {new_level} vs {old_level}"
                );
                assert!(r <= 0.0 && own <= 0.0, "{at}");
            }
        }
    }
}

/// An Auto master at -70 dB with a follower set to -20 dB at a -30 dB
/// reference played the follower at -60 dB; it still does. The master's
/// knob is -70 dB, and the mixer is left alone.
#[test]
fn a_following_output_keeps_its_level_through_the_migration() {
    let text = serde_json::json!({
        "device": "hw:0,0",
        "volume": {"mode": "auto", "volume_db": -70.0},
        "outputs": {"followers": [{"device": "hw:1,0", "volume_db": -20.0,
            "follow_volume": true, "follow_ref_db": -30.0}]},
    })
    .to_string();
    let (cfg, _, migrated) = parse_migrating(&text).unwrap();
    assert!(migrated);
    assert_eq!(cfg.volume.volume_db, -70.0);
    let f = &cfg.outputs.followers[0];
    let level = crate::engine::follower::followed_level_db(f, cfg.volume.volume_db);
    assert!((level - -60.0).abs() < 1e-9, "{level}");
    // Written back once: the new format does not migrate again.
    let again = serde_json::to_string(&cfg).unwrap();
    let (_, _, migrated) = parse_migrating(&again).unwrap();
    assert!(!migrated);
}

#[test]
fn follower_ids_migrate_once_without_changing_legacy_levels_or_merges() {
    use serde_json::json;

    let dir = temp_dir("follower-ids");
    let store = ConfigStore::new(dir.join("config.json"));
    let legacy = json!({
        "device": "hw:0,0",
        "volume": {"volume_db": -30.0},
        "rate": {"allowed_rates": [48000], "default_rate": 48000},
        "outputs": {"followers": [
            {"device":"hw:1,0", "volume_db": -13.0, "chain_patch":{"eq":{"preamp_db": -5.0}}},
            {"device":"hw:2,0", "output_id":"duplicate", "enabled":false},
            {"device":"hw:3,0", "output_id":"duplicate", "follow_volume":true, "follow_ref_db": -24.0},
            {"device":"hw:4,0", "enabled":"invalid"},
            {"device":"hw:5,0", "chain_patch":{"eq":{"bands":false}}}
        ]}
    });
    fs::write(store.path(), legacy.to_string()).unwrap();
    let cfg = store.load().config;
    let followers = &cfg.outputs.followers;
    assert_eq!(followers.len(), 3);
    for (i, f) in followers.iter().enumerate() {
        assert!(!f.output_id.is_empty() && f.output_id != "duplicate");
        assert!(followers[..i].iter().all(|g| g.output_id != f.output_id));
    }
    assert_eq!(cfg.volume.volume_db, -30.0);
    let f = &followers[0];
    assert!(f.enabled && !f.follow_volume && !f.replace_eq);
    assert_eq!(f.volume_db, -13.0);
    assert_eq!(f.chain_patch, Some(json!({"eq":{"preamp_db": -5.0}})));
    assert!(!followers[1].enabled);
    assert_eq!(followers[2].follow_ref_db, Some(-24.0));
    let rewritten = fs::read_to_string(store.path()).unwrap();
    let (again, _, migrated) = parse_migrating(&rewritten).unwrap();
    assert!(!migrated);
    assert_eq!(again, cfg);
    fs::remove_dir_all(dir).unwrap();
}

fn write_test_ir(dir: &std::path::Path) -> PathBuf {
    let ir = dir.join("ir.wav");
    let mut writer = hound::WavWriter::create(
        &ir,
        hound::WavSpec {
            channels: 1,
            sample_rate: 48_000,
            bits_per_sample: 32,
            sample_format: hound::SampleFormat::Float,
        },
    )
    .unwrap();
    writer.write_sample(0.5_f32).unwrap();
    writer.finalize().unwrap();
    ir
}

#[test]
fn invalid_saved_followers_do_not_reset_the_master_or_other_calibration_parts() {
    use serde_json::json;

    let dir = temp_dir("invalid-follower-level");
    let store = ConfigStore::new(dir.join("config.json"));
    let ir = write_test_ir(&dir);
    let part = |device: &str| {
        json!({
            "device": device, "manifest_device": device, "trim_ms": 1.0,
            "restore": {"added": true, "trim_ms": 0.0},
            "item": {"ir_path": ir, "calibration": true, "ir_lead": {"frames": 0, "rate": 48000}}
        })
    };
    let mut standby = part("hw:4,0");
    standby["removed"] = json!({"volume_db": -28.0});
    let saved = json!({
        "device": "hw:0,0",
        "volume": {"volume_db": -41.0, "muted": true},
        "rate": {"allowed_rates": [48000], "default_rate": 48000},
        "outputs": {"followers": [
            {"device":"hw:1,0", "output_id":"bad-level", "follow_volume":true, "volume_db":5.0},
            {"device":"hw:2,0", "output_id":"healthy", "follow_volume":true, "volume_db":-29.0,
             "follow_ref_db":-22.0, "trim_ms":1.0},
            {"device":"hw:3,0", "output_id":"bad-eq", "follow_volume":false,
             "chain_patch":{"eq":{"preamp_db":100.0}}}
        ]},
        "calibration": {"path":dir.join("bundle.json"), "label":"Room", "design_rate_hz":48000,
                        "followers":[part("hw:1,0"), part("hw:2,0"), standby]}
    });
    fs::write(store.path(), saved.to_string()).unwrap();
    let (loaded, warnings) = capture_warnings(|| store.load());
    assert!(
        warnings
            .iter()
            .any(|w| w.contains("hw:1,0") && w.contains("volume_db"))
    );
    assert!(
        warnings
            .iter()
            .any(|w| w.contains("hw:3,0") && w.contains("preamp_db"))
    );
    let cfg = loaded.config;
    assert_eq!(cfg.volume.volume_db, -41.0);
    assert!(cfg.volume.muted);
    assert_eq!(cfg.outputs.followers.len(), 1);
    let f = &cfg.outputs.followers[0];
    assert_eq!(f.output_id, "healthy");
    assert_eq!((f.volume_db, f.follow_ref_db), (-29.0, Some(-22.0)));
    assert_eq!(
        f.chain_patch.as_ref().unwrap()["convolution"][0]["calibration"],
        true
    );
    let parts = &cfg.calibration.as_ref().unwrap().followers;
    assert_eq!(parts.len(), 2);
    assert_eq!(parts[0].device, "hw:2,0");
    assert_eq!(parts[1].removed.as_ref().unwrap().volume_db, Some(-28.0));
    let rewritten = fs::read_to_string(store.path()).unwrap();
    let (again, _, migrated) = parse_migrating(&rewritten).unwrap();
    assert_eq!(again, cfg);
    assert!(!migrated);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn invalid_follower_limits_are_repaired_locally_once() {
    use serde_json::json;

    let dir = temp_dir("invalid-follower-limit");
    let store = ConfigStore::new(dir.join("config.json"));
    for bad in [
        json!(-1),
        json!(1.5),
        json!(4294967296_u64),
        json!(null),
        json!("0"),
    ] {
        let saved = json!({
            "device":"hw:0,0", "volume":{"volume_db":-41.0},
            "outputs":{"max_followers":bad, "keep_dac_awake":true, "followers":[
                {"device":"hw:1,0", "output_id":"one", "volume_db":-25.0, "follow_volume":false}
            ]}
        });
        fs::write(store.path(), saved.to_string()).unwrap();
        let loaded = store.load();
        assert!(loaded.warning.unwrap().contains("max_followers"));
        let cfg = loaded.config;
        assert_eq!(cfg.volume.volume_db, -41.0);
        assert_eq!(cfg.outputs.max_followers, 3);
        assert!(cfg.outputs.keep_dac_awake);
        assert_eq!(cfg.outputs.followers[0].output_id, "one");
        assert_eq!(cfg.outputs.followers[0].volume_db, -25.0);
        let again = store.load();
        assert!(again.warning.is_none());
        assert_eq!(again.config, cfg);
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn skipping_a_malformed_slot_does_not_unmute_the_next_device() {
    let dir = temp_dir("parked-slot-recovery");
    let store = ConfigStore::new(dir.join("config.json"));
    let saved = serde_json::json!({
        "device":"hw:0,0",
        "outputs":{"max_followers":1, "followers":[
            {"device":false},
            {"device":"hw:2,0", "output_id":"two", "enabled":true, "trim_ms":0.5}
        ]}
    });
    fs::write(store.path(), saved.to_string()).unwrap();
    let cfg = store.load().config;
    assert_eq!(cfg.outputs.playing().len(), 1);
    assert!(!cfg.outputs.playing()[0].enabled);
    assert_eq!(cfg.outputs.playing()[0].trim_ms, 0.5);
    assert_eq!(store.load().config, cfg);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn zero_on_disk_disables_a_split_room_and_persists_its_muted_slots() {
    use serde_json::json;

    let dir = temp_dir("parked-calibration");
    let store = ConfigStore::new(dir.join("config.json"));
    let ir = write_test_ir(&dir);
    let item = json!({"ir_path":ir, "calibration":true, "ir_lead":{"frames":0, "rate":48000}});
    let saved = json!({
        "device":"hw:0,0", "volume":{"volume_db":-40.0},
        "rate":{"allowed_rates":[48000], "default_rate":48000},
        "outputs":{"max_followers":0, "followers":[
            {"device":"hw:1,0", "output_id":"one", "enabled":true, "volume_db":-24.0,
             "follow_volume":true, "follow_ref_db":-30.0, "trim_ms":1.0}
        ]},
        "calibration":{"path":dir.join("bundle.json"), "label":"Room", "design_rate_hz":48000,
            "master":item, "followers":[{
                "device":"hw:1,0", "manifest_device":"hw:1,0", "trim_ms":1.0,
                "restore":{"added":true, "trim_ms":0.0}, "item":item
            }]}
    });
    fs::write(store.path(), saved.to_string()).unwrap();
    let loaded = store.load();
    assert!(
        loaded
            .warning
            .unwrap()
            .contains("room calibration disabled")
    );
    let cfg = loaded.config;
    assert_eq!(cfg.outputs.max_followers, 0);
    assert_eq!(cfg.volume.volume_db, -40.0);
    assert!(!cfg.calibration.as_ref().unwrap().enabled);
    assert!(!cfg.chain.convolution[0].enabled);
    let f = &cfg.outputs.followers[0];
    assert!(!f.enabled);
    assert_eq!(f.output_id, "one");
    assert_eq!((f.volume_db, f.follow_ref_db), (-24.0, Some(-30.0)));
    validate(&cfg).unwrap();
    let saved = fs::read_to_string(store.path()).unwrap();
    let (again, _, migrated) = parse_migrating(&saved).unwrap();
    assert!(!migrated);
    assert_eq!(again, cfg);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn malformed_limit_keeps_parked_profiles_and_bindings_at_double_speed() {
    use serde_json::json;

    let dir = temp_dir("malformed-limit-speed");
    let store = ConfigStore::new(dir.join("config.json"));
    let ir = write_test_ir(&dir);
    let saved = json!({
        "device":"hw:0,0", "volume":{"volume_db":-42.0},
        "rate":{"allowed_rates":[48000], "default_rate":48000},
        "varispeed":{"enabled":true, "speed":2.0},
        "outputs":{"max_followers":"0", "followers":[
            {"device":"hw:1,0", "output_id":"one", "enabled":false, "volume_db":-24.0,
             "follow_volume":true, "follow_ref_db":-30.0, "trim_ms":1.0},
            {"device":"hw:2,0", "output_id":"two", "enabled":false,
             "chain_patch":{"eq":{"preamp_db":-5.0}}}
        ]},
        "calibration":{"path":dir.join("bundle.json"), "label":"Room", "design_rate_hz":48000,
            "enabled":false, "followers":[{
                "device":"hw:1,0", "manifest_device":"hw:1,0", "trim_ms":1.0,
                "restore":{"added":true, "trim_ms":0.0},
                "item":{"ir_path":ir, "calibration":true, "ir_lead":{"frames":0, "rate":48000}}
            }]}
    });
    fs::write(store.path(), saved.to_string()).unwrap();
    let loaded = store.load();
    let warning = loaded.warning.unwrap();
    assert!(
        warning.contains("max_followers")
            && warning.contains("using 0")
            && warning.contains("varispeed.speed"),
        "{warning}"
    );
    let cfg = loaded.config;
    validate(&cfg).unwrap();
    assert!(cfg.varispeed.enabled);
    assert_eq!(cfg.varispeed.speed, 2.0);
    assert_eq!(cfg.volume.volume_db, -42.0);
    assert_eq!(cfg.outputs.max_followers, 0);
    let followers = &cfg.outputs.followers;
    assert_eq!(followers.len(), 2);
    assert!(followers.iter().all(|f| !f.enabled));
    assert_eq!(followers[0].output_id, "one");
    assert_eq!(followers[0].follow_ref_db, Some(-30.0));
    assert_eq!(followers[1].output_id, "two");
    assert_eq!(
        followers[1].chain_patch,
        Some(json!({"eq":{"preamp_db":-5.0}}))
    );
    let room = cfg.calibration.as_ref().unwrap();
    assert!(!room.enabled);
    assert_eq!(room.followers[0].device, followers[0].device);
    let again = store.load();
    assert!(again.warning.is_none(), "{:?}", again.warning);
    assert_eq!(again.config, cfg);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn malformed_limit_preserves_a_parked_chain_over_the_playing_budget() {
    use audivane_dsp_core::upsampling::resample::ManualConfig;
    use audivane_protocol::ipc::FollowerConfig;

    let dir = temp_dir("malformed-limit-budget");
    let store = ConfigStore::new(dir.join("config.json"));
    let mut cfg = valid();
    cfg.rate.default_rate = 768_000;
    cfg.rate.allowed_rates = vec![768_000];
    cfg.chain.upsampler = ManualConfig {
        target: RateTarget::Rate(705_600),
        taps: 64,
        taps_unit: audivane_protocol::TapsUnit::Input,
        cutoff: 0.95,
        ..Default::default()
    }
    .into_upsampler_config()
    .unwrap();
    cfg.outputs.followers.push(FollowerConfig::new("hw:1,0"));
    cfg.outputs.max_followers = 0;
    super::super::normalize_config(&mut cfg);
    validate(&cfg).unwrap();
    let mut saved = serde_json::json!({"version":CONFIG_VERSION, "config":cfg});
    saved["config"]["outputs"]["max_followers"] = serde_json::Value::Null;
    fs::write(store.path(), saved.to_string()).unwrap();
    let loaded = store.load();
    assert!(loaded.warning.unwrap().contains("follower at 768000 Hz"));
    assert_eq!(loaded.config, cfg);
    assert_eq!(store.load().config, cfg);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_saved_custom_circuit_plays_when_admitted_and_is_skipped_when_refused() {
    use crate::harmonics_test_wiring::{
        REFUSED_DECK_REASON, custom_circuit_config, refused_circuit_config,
    };
    use serde_json::json;

    let dir = temp_dir("custom-circuit");
    let store = ConfigStore::new(dir.join("config.json"));
    let saved = |harmonics: serde_json::Value| {
        let saved = json!({"version": 1, "config": {
            "device": FIXTURE_DEVICE, "quantum": 256, "chain": {"harmonics": harmonics},
        }});
        fs::write(store.path(), saved.to_string()).unwrap();
        capture_warnings(|| store.load())
    };
    // An admitted deck restores.
    let (loaded, warnings) = saved(json!(custom_circuit_config()));
    assert!(loaded.warning.is_none(), "{:?}", loaded.warning);
    assert!(loaded.config.chain.harmonics.is_some(), "{warnings:?}");
    // A refused deck, or another version, is skipped and logged; the rest
    // of the config loads.
    let mut invalid = json!(custom_circuit_config());
    invalid["devices"][1]["circuit"]["model"]["version"] = json!(9);
    for (harmonics, why) in [
        (json!(refused_circuit_config()), REFUSED_DECK_REASON),
        (invalid, "version 9"),
    ] {
        let (loaded, warnings) = saved(harmonics);
        assert!(loaded.warning.is_none(), "{:?}", loaded.warning);
        assert_eq!(loaded.config.quantum, 256);
        assert!(loaded.config.chain.harmonics.is_none());
        assert!(
            warnings
                .iter()
                .any(|w| w.starts_with("/chain: skipping Harmonics") && w.contains(why)),
            "{warnings:?}"
        );
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn an_unreadable_calibration_drops_and_clears_the_stale_chain_b_copy() {
    use audivane_protocol::ConvolutionConfig;
    use audivane_protocol::ipc::{AbConfig, CalibrationConfig};

    let dir = temp_dir("unreadable-calibration");
    let store = ConfigStore::new(dir.join("config.json"));
    let ir = write_test_ir(&dir);
    let item = ConvolutionConfig {
        name: None,
        enabled: true,
        ir_path: ir.clone(),
        gain_db: 0.0,
        matrix: None,
        calibration: true,
        ir_lead: Some(audivane_protocol::CalibrationIrLead {
            frames: 0,
            rate: 48_000,
        }),
    };
    let mut cfg = valid();
    cfg.chain.convolution = vec![item.clone()];
    cfg.calibration = Some(CalibrationConfig {
        path: dir.join("bundle.json"),
        label: "Room".into(),
        design_rate_hz: 48_000,
        enabled: true,
        notes: None,
        master: Some(item.clone()),
        master_manifest_gain_db: None,
        followers: Vec::new(),
    });
    let mut ab = AbConfig::new(AbB::Patch(serde_json::json!({})));
    // The stale copy: chain B still holding the calibration's item.
    ab.chain_b.convolution = vec![item];
    cfg.ab = Some(ab);
    store.save(&cfg).unwrap();
    fs::remove_file(&ir).unwrap();

    let loaded = store.load();
    let cfg = loaded.config;
    assert!(cfg.calibration.is_none());
    let warning = loaded.warning.unwrap_or_default();
    assert!(
        warning.contains("room calibration") && warning.contains("is not loaded"),
        "{warning}"
    );
    assert!(
        cfg.chain.convolution.iter().all(|c| !c.calibration),
        "{:?}",
        cfg.chain.convolution
    );
    let ab = cfg.ab.as_ref().expect("A/B itself survives");
    assert!(
        ab.chain_b.convolution.iter().all(|c| !c.calibration),
        "chain B kept a stale calibration copy: {:?}",
        ab.chain_b.convolution
    );
    validate(&cfg).unwrap();
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn an_unreadable_calibration_b_drops_and_clears_chain_b() {
    use audivane_protocol::ConvolutionConfig;
    use audivane_protocol::ipc::{AbCalibration, AbConfig};

    let dir = temp_dir("unreadable-calibration-b");
    let store = ConfigStore::new(dir.join("config.json"));
    let ir = write_test_ir(&dir);
    let item = ConvolutionConfig {
        name: None,
        enabled: true,
        ir_path: ir.clone(),
        gain_db: -2.0,
        matrix: None,
        calibration: true,
        ir_lead: Some(audivane_protocol::CalibrationIrLead {
            frames: 0,
            rate: 48_000,
        }),
    };
    let mut cfg = valid();
    let mut ab = AbConfig::new(AbB::Patch(serde_json::json!({})));
    ab.chain_b.convolution = vec![item.clone()];
    ab.calibration_b = Some(AbCalibration {
        path: Some(dir.join("bundle.json")),
        label: Some("Room B".into()),
        master: Some(item),
    });
    cfg.ab = Some(ab);
    store.save(&cfg).unwrap();
    fs::remove_file(&ir).unwrap();

    let loaded = store.load();
    let cfg = loaded.config;
    let warning = loaded.warning.unwrap_or_default();
    assert!(
        warning.contains("side B room calibration") && warning.contains("is not loaded"),
        "{warning}"
    );
    let ab = cfg.ab.as_ref().expect("A/B itself survives");
    assert!(ab.calibration_b.is_none());
    assert!(
        ab.chain_b.convolution.iter().all(|c| !c.calibration),
        "chain B kept a stale calibration copy: {:?}",
        ab.chain_b.convolution
    );
    validate(&cfg).unwrap();
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn restore_never_enables_expert_without_machine_opt_in() {
    let dir = temp_dir("expert-restore");
    let store = ConfigStore::new(dir.join("config.json"));
    let mut cfg = valid();
    cfg.chain.harmonics = Some(crate::harmonics_test_wiring::expert_circuit_config());
    cfg.quantum = 256;
    store.save(&cfg).unwrap();
    let loaded = store.load();
    assert_eq!(loaded.config.quantum, 256);
    assert!(!loaded.config.chain.harmonics.unwrap().enabled);
    assert!(loaded.warning.unwrap().contains("custom_circuit_expert"));
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn retired_dc_block_is_written_out_once() {
    use serde_json::json;
    let dir = temp_dir("retired-dc-block");
    let store = ConfigStore::new(dir.join("config.json"));
    let saved = json!({
        "version": CONFIG_VERSION,
        "config": {
            "device": FIXTURE_DEVICE,
            "chain": {"dc_block": {"enabled": true}},
            "ab": {"b": {"patch": {"dc_block": null, "crossfeed": {"width": 0.8}}}}
        }
    });
    fs::write(store.path(), saved.to_string()).unwrap();
    let loaded = store.load();
    assert!(loaded.warning.is_none(), "{:?}", loaded.warning);
    assert_eq!(
        loaded.config.ab.unwrap().chain_b.crossfeed.unwrap().width,
        0.8
    );
    let rewritten = fs::read_to_string(store.path()).unwrap();
    assert!(!rewritten.contains("dc_block"));
    assert!(!parse_migrating(&rewritten).unwrap().2);
    fs::remove_dir_all(dir).unwrap();
}
