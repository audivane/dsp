use super::*;
use audivane_io_alsa::identity::testing::FakeTree;
use serde_json::json;

fn device(n: u32) -> String {
    format!("hw:CARD=USB_{n},DEV=0")
}

fn fixture(cards: &FakeTree, store: Option<Arc<ConfigStore>>) -> (Arc<Service>, Arc<MockEngine>) {
    for n in 1..=5 {
        let serial = n.to_string();
        cards.usb(n, &format!("USB_{n}"), "1234:0001", &serial, Some(&serial));
    }
    let (svc, engine) = service_with_store(store);
    svc.lock_identity().roots = cards.roots.clone();
    let mut cfg = svc.config();
    cfg.rate.default_rate = 48_000;
    cfg.rate.allowed_rates = vec![48_000];
    svc.dispatch(Call::SetConfig(cfg)).unwrap();
    (svc, engine)
}

fn value(svc: &Service, call: Call) -> Value {
    match svc.dispatch(call).unwrap() {
        Dispatch::Value(v) => v,
        other => panic!("unexpected {other:?}"),
    }
}

fn edit(params: Value) -> Call {
    serde_json::from_value(json!({"method": "set_follower", "params": params})).unwrap()
}

fn limit(svc: &Service, max_followers: u32) {
    let reply = value(svc, Call::SetMaxFollowers { max_followers });
    assert_eq!(reply["max_followers"], max_followers);
    assert_eq!(
        value(svc, Call::GetFollowerLimit)["max_followers"],
        max_followers
    );
}

fn check_slots(svc: &Service, playing: usize) {
    let status = value(svc, Call::Status);
    let slots = status["outputs"]["followers"].as_array().unwrap();
    let saved = svc.config().outputs.followers;
    assert_eq!(slots.len(), saved.len());
    for (i, (slot, f)) in slots.iter().zip(saved).enumerate() {
        assert_eq!(slot["device"], f.device);
        assert_eq!(slot["enabled"], f.enabled);
        if i < playing {
            assert_eq!(slot["state"], "off"); // Mock engine has no open devices.
        } else {
            assert_eq!(slot["state"], "parked");
            assert_eq!(slot["device_rate"], 0);
            assert!(!f.enabled);
        }
    }
}

#[test]
fn explicit_limit_counts_muted_slots_and_promotes_without_enabling() {
    let cards = FakeTree::new("limit-prefix");
    let (svc, _) = fixture(&cards, None);
    limit(&svc, 4);
    for n in 1..=4 {
        value(&svc, edit(json!({"device": device(n)})));
    }
    assert_eq!(svc.config().outputs.followers.len(), 4);
    assert!(svc.config().outputs.followers.iter().all(|f| !f.enabled));
    check_slots(&svc, 4);
    svc.dispatch(edit(json!({"device": device(5)})))
        .unwrap_err();
    value(&svc, edit(json!({"device": device(4), "enabled": true})));
    let mut fourth = svc.config().outputs.followers[3].clone();
    assert!(fourth.enabled);
    fourth.enabled = false;

    limit(&svc, 3);
    check_slots(&svc, 3);
    svc.dispatch(edit(json!({"device": device(4), "enabled": true})))
        .unwrap_err();
    assert_eq!(svc.config().outputs.followers[3], fourth);
    value(&svc, edit(json!({"device": device(1), "remove": true})));
    check_slots(&svc, 3);
    assert_eq!(svc.config().outputs.followers[2], fourth);
    value(&svc, edit(json!({"device": device(4), "enabled": true})));
    assert!(svc.config().outputs.followers[2].enabled);
}

#[test]
fn main_only_survives_restart_and_restores_muted_profiles() {
    let cards = FakeTree::new("limit-restart");
    let store = Arc::new(ConfigStore::new(cards.roots.sys.join("config.json")));
    let (svc, engine) = fixture(&cards, Some(store.clone()));
    value(&svc, edit(json!({"device": device(1), "enabled": true})));
    value(
        &svc,
        edit(json!({
            "device": device(2), "enabled": true, "follow_volume": false,
            "volume_db": -24.0, "trim_ms": 2.5, "output_channels": [1, 0],
            "chain_patch": {"eq": {"version": 2, "name": "Rear", "preamp_db": -3.0,
                                      "linked_enabled": true, "bands": []}}
        })),
    );
    let mut expected = svc.config().outputs.followers;
    assert!(
        expected
            .iter()
            .all(|f| f.enabled && !f.output_id.is_empty())
    );
    assert_ne!(expected[0].output_id, expected[1].output_id);
    assert_eq!(expected[1].volume_db, -24.0);
    assert!(expected[1].chain_patch.is_some());
    for f in &mut expected {
        f.enabled = false;
    }
    limit(&svc, 0);
    check_slots(&svc, 0);
    svc.flush_persist().unwrap();
    svc.stop_persist();
    drop(svc);

    let cfg = store.load().config;
    assert_eq!(cfg.outputs.followers, expected);
    let svc = Service::new(engine, cfg, None, None, None, ShutdownFlag::new());
    svc.lock_identity().roots = cards.roots.clone();
    assert_eq!(value(&svc, Call::GetFollowerLimit)["max_followers"], 0);
    check_slots(&svc, 0);
    limit(&svc, 2);
    check_slots(&svc, 2);
    assert_eq!(svc.config().outputs.followers, expected);
}

#[test]
fn idle_capacity_and_whole_config_respect_wire_defaults_and_zero() {
    let cards = FakeTree::new("limit-config");
    let (svc, _) = fixture(&cards, None);
    assert_eq!(value(&svc, Call::GetConfig)["outputs"]["max_followers"], 3);
    limit(&svc, u32::MAX);
    assert_eq!(
        value(&svc, Call::GetFollowerLimit),
        json!({"max_followers": u32::MAX})
    );
    assert!(svc.config().outputs.followers.is_empty());

    value(&svc, edit(json!({"device": device(1), "enabled": true})));
    let mut legacy = value(&svc, Call::GetConfig);
    legacy["outputs"]
        .as_object_mut()
        .unwrap()
        .remove("max_followers");
    svc.dispatch(Call::SetConfig(serde_json::from_value(legacy).unwrap()))
        .unwrap();
    assert_eq!(svc.config().outputs.max_followers, 3);
    let mut cfg = svc.config();
    assert!(cfg.outputs.followers[0].enabled);
    cfg.outputs.max_followers = 0;
    svc.dispatch(Call::SetConfig(cfg)).unwrap();
    assert_eq!(svc.config().outputs.max_followers, 0);
    assert_eq!(svc.config().outputs.followers.len(), 1);
    check_slots(&svc, 0);
}
