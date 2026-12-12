use super::*;
use audivane_io_alsa::identity::testing::FakeTree;
use serde_json::json;

const A: &str = "hw:CARD=USB,DEV=0";
const B: &str = "hw:CARD=USB_1,DEV=0";

fn fixture(tag: &str) -> (Arc<Service>, Arc<MockEngine>, FakeTree) {
    let cards = FakeTree::new(tag);
    cards.usb(1, "USB", "1234:0001", "1", Some("a"));
    cards.usb(2, "USB_1", "1234:0001", "2", Some("b"));
    let (svc, engine) = service();
    svc.lock_identity().roots = cards.roots.clone();
    (svc, engine, cards)
}

fn rpc(svc: &Service, request: Value) -> Result<Value, RpcError> {
    match svc.dispatch(serde_json::from_value(request).unwrap())? {
        Dispatch::Value(value) => Ok(value),
        other => panic!("unexpected {other:?}"),
    }
}

fn set(svc: &Service, method: &str, params: Value) {
    rpc(svc, json!({"method": method, "params": params})).unwrap();
}

fn state(svc: &Service) -> Value {
    let result = rpc(svc, json!({"method": "get_output_eq"})).unwrap();
    assert!(!result["revision"].as_str().unwrap().is_empty());
    result
}

fn edit(state: &Value, id: &Value, mode: &str) -> Value {
    json!({"method": "set_output_eq", "params": {
        "output_id": id, "revision": state["revision"], "mode": mode
    }})
}

fn volume(svc: &Service, db: f64, muted: bool) {
    set(
        svc,
        "set_volume",
        json!({"volume_db": db, "balance_db": 0.0, "muted": muted}),
    );
}

#[test]
fn manual_add_tracks_the_applied_muted_master_before_first_enable_and_after_restart() {
    let (svc, engine, cards) = fixture("output-add");
    volume(&svc, -35.0, true);
    let mut applied = VolumeStatus::from_config(&svc.config().volume);
    applied.volume_db = -36.0;
    *engine.applied.lock().unwrap() = (Some(applied), 1);
    set(&svc, "set_follower", json!({"device": A}));
    let cfg = svc.config();
    let f = &cfg.outputs.followers[0];
    assert!(cfg.volume.muted && !f.enabled && f.follow_volume);
    assert_eq!((f.volume_db, f.follow_ref_db), (-36.0, Some(-36.0)));

    *engine.applied.lock().unwrap() = (None, 2);
    volume(&svc, -42.0, true);
    set(&svc, "set_follower", json!({"device": A, "enabled": true}));
    let first = svc.config();
    let f = &first.outputs.followers[0];
    assert!(first.volume.muted && f.enabled && f.follow_volume);
    assert_eq!(crate::engine::follower::followed_level_db(f, -42.0), -42.0);
    volume(&svc, -30.0, false);
    set(
        &svc,
        "set_follower",
        json!({"device": B, "enabled": true, "follow_volume": false, "volume_db": -19.0}),
    );
    let saved = svc.config();
    assert_eq!(
        crate::engine::follower::followed_level_db(
            &saved.outputs.followers[0],
            saved.volume.volume_db
        ),
        -30.0
    );
    let independent = &saved.outputs.followers[1];
    assert!(independent.enabled && !independent.follow_volume);
    assert_eq!(independent.volume_db, -19.0);
    let before = state(&svc);
    let id = &before["followers"][0]["output_id"];
    assert!(!id.as_str().unwrap().is_empty());
    // A whole-config client predating output IDs can still save settings.
    let mut legacy = serde_json::to_value(&saved).unwrap();
    for follower in legacy["outputs"]["followers"].as_array_mut().unwrap() {
        follower.as_object_mut().unwrap().remove("output_id");
    }
    set(&svc, "set_config", legacy);
    assert_eq!(state(&svc)["followers"], before["followers"]);
    let config = serde_json::from_value(serde_json::to_value(svc.config()).unwrap()).unwrap();
    let restarted = Service::new(engine, config, None, None, None, ShutdownFlag::new());
    restarted.lock_identity().roots = cards.roots.clone();
    assert_eq!(restarted.config().outputs, saved.outputs);
    assert_eq!(state(&restarted)["followers"], before["followers"]);
    assert_eq!(
        rpc(&restarted, edit(&before, id, "off")).unwrap_err().code,
        RpcError::STALE_REVISION
    );
}

#[test]
fn equal_copy_is_independent_and_reset_preserves_other_stages() {
    let (svc, _, _cards) = fixture("output-copy");
    let eq = json!({"version": 2, "name": "Copy", "preamp_db": -3.0, "linked_enabled": true, "bands": []});
    set(&svc, "set_eq", eq.clone());
    let limiter = json!({"mode": "limit"});
    set(
        &svc,
        "set_follower",
        json!({"device": A, "chain_patch": {"limiter": limiter, "eq": {"preamp_db": -5.0}}}),
    );
    let custom = state(&svc);
    let entry = &custom["followers"][0];
    let id = &entry["output_id"];
    assert_eq!(entry["mode"], "custom");
    assert_eq!(entry["profile"]["preamp_db"], -5.0);
    assert_eq!(entry["profile"]["name"], "Copy");
    for mode in ["custom", "own"] {
        assert!(rpc(&svc, edit(&custom, id, mode)).is_err());
    }
    let mut own = edit(&custom, id, "own");
    own["params"]["profile"] = eq.clone();
    let copied = rpc(&svc, own).unwrap();
    assert_eq!(copied["followers"][0]["mode"], "own");
    assert_eq!(copied["followers"][0]["profile"], eq);
    assert_eq!(
        rpc(&svc, edit(&custom, id, "off")).unwrap_err().code,
        RpcError::STALE_REVISION
    );

    let mut main = eq.clone();
    main["preamp_db"] = json!(-7.0);
    main["left"] = json!({"enabled": true, "preamp_db": -1.0, "bands": []});
    main["tone"] = json!({"bass_db": 1.0, "treble_db": 0.0});
    set(&svc, "set_eq", main.clone());
    let current = state(&svc);
    assert_eq!(current["followers"], copied["followers"]);
    let check = |reply: &Value, mode: &str, profile: &Value| {
        let entry = &reply["followers"][0];
        assert_eq!(entry["mode"], mode);
        assert_eq!(entry.get("profile"), Some(profile));
        let cfg = svc.config();
        let f = &cfg.outputs.followers[0];
        let chain = crate::control::follower_chain::chain(&cfg, f, 0).unwrap();
        assert_eq!(serde_json::to_value(chain.eq).unwrap(), *profile);
        assert_eq!(serde_json::to_value(cfg.chain.eq).unwrap(), main);
        assert_eq!(f.chain_patch.as_ref().unwrap()["limiter"], limiter);
    };
    check(&current, "own", &eq);
    let off = rpc(&svc, edit(&current, id, "off")).unwrap();
    check(&off, "off", &Value::Null);
    let inherited = rpc(&svc, edit(&off, id, "inherit")).unwrap();
    check(&inherited, "inherit", &main);
}

#[test]
fn swapped_names_and_reused_slots_do_not_redirect_edits() {
    let (svc, _, cards) = fixture("output-swap");
    for device in [A, B] {
        set(&svc, "set_follower", json!({"device": device}));
    }
    let before = state(&svc);
    let id_for = |s: &Value, device: &str| {
        s["followers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["device"] == device)
            .unwrap()["output_id"]
            .clone()
    };
    let a = id_for(&before, A);
    let b = id_for(&before, B);
    assert_ne!(a, b);
    cards.clear();
    cards.usb(1, "USB", "1234:0001", "2", Some("b"));
    cards.usb(2, "USB_1", "1234:0001", "1", Some("a"));
    svc.identity_tick();
    let swapped = state(&svc);
    assert_eq!(id_for(&swapped, B), a);
    assert_eq!(id_for(&swapped, A), b);
    let edited = rpc(&svc, edit(&swapped, &a, "off")).unwrap();
    assert_eq!(edited["followers"].as_array().unwrap().len(), 2);
    for entry in edited["followers"].as_array().unwrap() {
        assert_eq!(
            entry["mode"],
            if entry["device"] == B {
                "off"
            } else {
                "inherit"
            }
        );
    }
    let pending = edit(&edited, &a, "inherit");
    set(&svc, "set_follower", json!({"device": B, "remove": true}));
    for readded in [false, true] {
        if readded {
            set(&svc, "set_follower", json!({"device": B}));
            assert_ne!(id_for(&state(&svc), B), a);
        }
        let cfg = svc.config();
        assert!(rpc(&svc, pending.clone()).is_err());
        assert!(rpc(&svc, edit(&state(&svc), &a, "off")).is_err());
        assert_eq!(svc.config(), cfg);
    }
}

#[test]
fn guarded_follower_edits_and_removals_require_the_same_device_and_id() {
    let (svc, engine, cards) = fixture("output-guard");
    let request = |device: &str, id: &Value, remove: bool| {
        json!({"method": "set_follower", "params": {
            "device": device, "if_output_id": id, "remove": remove, "trim_ms": 3.0
        }})
    };
    assert!(serde_json::from_value::<Call>(request(A, &Value::Null, false)).is_err());
    let stale = |device: &str, id: &Value| {
        let cfg = svc.config();
        let applies = engine.applies.load(Ordering::Relaxed);
        for remove in [false, true] {
            let err = rpc(&svc, request(device, id, remove)).unwrap_err();
            assert_eq!(err.code, RpcError::STALE_REVISION);
        }
        assert_eq!(svc.config(), cfg);
        assert_eq!(engine.applies.load(Ordering::Relaxed), applies);
    };

    set(&svc, "set_follower", json!({"device": A}));
    let id = state(&svc)["followers"][0]["output_id"].clone();
    stale(A, &json!(""));
    stale(A, &json!("unknown"));
    rpc(&svc, request(A, &id, false)).unwrap();
    assert_eq!(svc.config().outputs.followers[0].trim_ms, 3.0);

    cards.clear();
    cards.usb(2, "USB_1", "1234:0001", "1", Some("a"));
    svc.identity_tick();
    assert_eq!(svc.config().outputs.followers[0].device, B);
    stale(A, &id);
    rpc(&svc, request(B, &id, true)).unwrap();
    assert!(svc.config().outputs.followers.is_empty());
    stale(B, &id);
    set(&svc, "set_follower", json!({"device": B}));
    stale(B, &id);
}

#[test]
fn bundle_rejoin_restores_relative_level_and_eq_edits_keep_calibration() {
    let (svc, _, cards) = fixture("output-bundle");
    let dir = &cards.roots.sys;
    let mut wav = hound::WavWriter::create(
        dir.join("ir.wav"),
        hound::WavSpec {
            channels: 1,
            sample_rate: 48_000,
            bits_per_sample: 32,
            sample_format: hound::SampleFormat::Float,
        },
    )
    .unwrap();
    wav.write_sample(0.5_f32).unwrap();
    wav.finalize().unwrap();
    let path = dir.join("bundle.json");
    std::fs::write(
        &path,
        json!({
            "bundle_version": 1, "label": "Test", "design_rate_hz": 48_000,
            "devices": [{"role": "follower", "device": A, "trim_ms": 1.5,
                "matrix": [{"in": 0, "out": 0, "ir": "ir.wav"}]}]
        })
        .to_string(),
    )
    .unwrap();
    set(&svc, "bundle_load", json!({"path": path}));
    let loaded = state(&svc);
    let id = &loaded["followers"][0]["output_id"];
    assert!(!id.as_str().unwrap().is_empty());
    let patch = svc.config().outputs.followers[0]
        .chain_patch
        .clone()
        .unwrap();
    assert_eq!(patch["convolution"][0]["calibration"], true);
    let off = rpc(&svc, edit(&loaded, id, "off")).unwrap();
    assert_eq!(
        svc.config().outputs.followers[0]
            .chain_patch
            .as_ref()
            .unwrap()["convolution"],
        patch["convolution"]
    );
    rpc(&svc, edit(&off, id, "inherit")).unwrap();
    assert_eq!(
        svc.config().outputs.followers[0].chain_patch.as_ref(),
        Some(&patch)
    );

    volume(&svc, -20.0, false);
    set(
        &svc,
        "set_follower",
        json!({"device": A, "volume_db": -29.0, "follow_volume": true}),
    );
    set(&svc, "set_follower", json!({"device": A, "remove": true}));
    volume(&svc, -32.0, false);
    set(&svc, "set_follower", json!({"device": A}));
    let cfg = svc.config();
    let f = &cfg.outputs.followers[0];
    assert!(f.follow_volume);
    assert_eq!(f.trim_ms, 1.5);
    assert_eq!(crate::engine::follower::followed_level_db(f, -32.0), -41.0);
    assert_eq!(
        f.chain_patch.as_ref().unwrap()["convolution"],
        patch["convolution"]
    );
    assert_ne!(state(&svc)["followers"][0]["output_id"], *id);
}
