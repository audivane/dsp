use super::*;
use audivane_io_alsa::identity::testing::FakeTree;
use serde_json::json;
use std::path::Path;

const MAIN: &str = "hw:CARD=USB,DEV=0";
const FOLLOWER: &str = "hw:CARD=USB_1,DEV=0";
const RENAMED: &str = "hw:CARD=USB_2,DEV=0";
const MODEL: &str = "1234:0001";

fn control(config: EngineConfig, cards: &FakeTree) -> Arc<Service> {
    let service = Service::new(
        guard_mock(&config),
        config,
        None,
        None,
        None,
        ShutdownFlag::new(),
    );
    service.lock_identity().roots = cards.roots.clone();
    service.identity_tick();
    service
}

fn manifest(dir: &Path, label: &str) -> Call {
    manifest_for(dir, label, FOLLOWER)
}

fn manifest_for(dir: &Path, label: &str, device: &str) -> Call {
    std::fs::create_dir_all(dir).unwrap();
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: 48_000,
        bits_per_sample: 32,
        sample_format: hound::SampleFormat::Float,
    };
    let mut wav = hound::WavWriter::create(dir.join("ir.wav"), spec).unwrap();
    wav.write_sample(0.5_f32).unwrap();
    wav.finalize().unwrap();
    let path = dir.join("bundle.json");
    std::fs::write(
        &path,
        json!({
            "bundle_version": 1, "label": label, "design_rate_hz": 48_000,
            "devices": [{
                "role": "follower", "device": device, "trim_ms": 1.5,
                "matrix": [{ "in": 0, "out": 0, "ir": "ir.wav" }]
            }]
        })
        .to_string(),
    )
    .unwrap();
    Call::BundleLoad {
        path: path.to_string_lossy().into_owned(),
    }
}

fn initial_config() -> EngineConfig {
    EngineConfig {
        device: MAIN.into(),
        ..EngineConfig::default()
    }
}

fn initial_cards(tag: &str) -> FakeTree {
    let cards = FakeTree::new(tag);
    cards.usb(1, "USB", MODEL, "1", Some("mains"));
    cards.usb(2, "USB_1", MODEL, "2", Some("sub"));
    cards
}

#[test]
fn bundle_reload_follows_identical_dacs_after_their_names_swap() {
    let files = FakeTree::new("calibration-swap-files");
    let cards = initial_cards("calibration-swap-cards");
    let load = manifest(&files.roots.sys, "Original");
    let service = control(initial_config(), &cards);
    service.dispatch(load.clone()).unwrap();

    cards.clear();
    cards.usb(1, "USB", MODEL, "2", Some("sub"));
    cards.usb(2, "USB_1", MODEL, "1", Some("mains"));
    service.identity_tick();
    assert_eq!(service.config().device, FOLLOWER);
    assert_eq!(service.config().outputs.followers[0].device, MAIN);
    service.dispatch(load.clone()).unwrap();
    let config = service.config();
    let part = &config.calibration.unwrap().followers[0];
    assert_eq!(part.device, MAIN);
    assert_eq!(part.manifest_device.as_deref(), Some(FOLLOWER));
    assert_eq!(config.outputs.followers.len(), 1);
    assert_eq!(
        config.outputs.followers[0]
            .identity
            .as_ref()
            .unwrap()
            .serial
            .as_deref(),
        Some("sub")
    );

    let fresh = control(
        EngineConfig {
            device: FOLLOWER.into(),
            ..initial_config()
        },
        &cards,
    );
    let err = fresh.dispatch(load).unwrap_err();
    assert!(
        err.message.contains("conflicting calibration output"),
        "{err:?}"
    );
    assert!(fresh.config().calibration.is_none());
}

fn replace_legacy_bundle(tag: &str, manifest_available: bool) {
    let files = FakeTree::new(tag);
    let cards = initial_cards(&format!("{tag}-cards"));
    let original = files.roots.sys.join("original");
    let replacement = files.roots.sys.join("replacement");
    let service = control(initial_config(), &cards);
    service.dispatch(manifest(&original, "Original")).unwrap();

    cards.clear();
    cards.usb(1, "USB", MODEL, "1", Some("mains"));
    cards.usb(2, "USB_1", MODEL, "3", Some("other"));
    cards.usb(3, "USB_2", MODEL, "2", Some("sub"));
    service.identity_tick();
    assert_eq!(service.config().outputs.followers[0].device, RENAMED);

    let mut legacy = json!({"version": 1, "config": service.config()});
    let part = legacy
        .pointer_mut("/config/calibration/followers/0")
        .unwrap();
    part.as_object_mut().unwrap().remove("manifest_device");
    part["item"].as_object_mut().unwrap().remove("ir_lead");
    part["item"]["matrix"][0]
        .as_object_mut()
        .unwrap()
        .remove("ir_digest");
    legacy["config"]["outputs"]["followers"][0]["chain_patch"]["convolution"][0] =
        part["item"].clone();
    let store = ConfigStore::new(files.roots.sys.join("config.json"));
    std::fs::write(store.path(), legacy.to_string()).unwrap();
    if !manifest_available {
        std::fs::remove_file(original.join("bundle.json")).unwrap();
    }
    let upgraded = store.load();
    let service = control(upgraded.config, &cards);
    let before = service.config();
    let result = service.dispatch(manifest(&replacement, "Replacement"));

    if manifest_available {
        result.unwrap();
        let config = service.config();
        let part = &config.calibration.unwrap().followers[0];
        assert_eq!(part.device, RENAMED);
        assert_eq!(config.outputs.followers.len(), 1);
        assert_eq!(
            config.outputs.followers[0]
                .identity
                .as_ref()
                .unwrap()
                .serial
                .as_deref(),
            Some("sub")
        );
        let saved: Value =
            serde_json::from_str(&std::fs::read_to_string(store.path()).unwrap()).unwrap();
        assert_eq!(
            saved["config"]["calibration"]["followers"][0]["manifest_device"],
            FOLLOWER
        );
    } else {
        let err = result.unwrap_err();
        assert!(
            err.message
                .contains("cannot resolve an older calibration binding"),
            "{err:?}"
        );
        assert_eq!(service.config(), before);
        assert!(
            upgraded
                .warning
                .unwrap_or_default()
                .contains("calibration binding")
        );
    }
}

#[test]
fn bundle_replacement_recovers_the_original_slot_from_a_version_one_config() {
    replace_legacy_bundle("calibration-legacy-slot", true);
}

#[test]
fn bundle_replacement_preserves_an_unresolved_version_one_binding() {
    replace_legacy_bundle("calibration-missing-legacy-slot", false);
}

#[test]
fn calibration_rejoin_preserves_follow_choice_and_honors_explicit_edits() {
    let files = FakeTree::new("calibration-follow-files");
    let cards = initial_cards("calibration-follow-cards");
    let edit = |remove, follow_volume, volume_db| Call::SetFollower {
        device: FOLLOWER.into(),
        if_output_id: None,
        remove,
        enabled: None,
        trim_ms: None,
        volume_db,
        output_channels: None,
        follow_volume,
        chain_patch: None,
        period_ms: None,
    };
    for (saved, follow, level, want_follow, want_level) in [
        (false, None, None, false, -12.0),
        (true, Some(false), Some(-17.0), false, -17.0),
        (false, Some(true), Some(-22.0), true, -22.0),
        (true, None, Some(-18.0), true, -18.0),
    ] {
        let service = control(initial_config(), &cards);
        service
            .dispatch(manifest(&files.roots.sys, "Follow"))
            .unwrap();
        service
            .dispatch(edit(false, Some(saved), Some(-12.0)))
            .unwrap();
        service.dispatch(edit(true, None, None)).unwrap();
        // A set-aside part reserves no capacity. A refused rejoin keeps its level.
        service
            .dispatch(Call::SetMaxFollowers { max_followers: 0 })
            .unwrap();
        let standby = service.config();
        assert!(service.dispatch(edit(false, follow, level)).is_err());
        assert_eq!(service.config(), standby);
        service
            .dispatch(Call::SetMaxFollowers { max_followers: 1 })
            .unwrap();
        service.dispatch(edit(false, follow, level)).unwrap();
        let config = service.config();
        let follower = &config.outputs.followers[0];
        assert!(!follower.enabled);
        assert_eq!(follower.follow_volume, want_follow);
        assert_eq!(follower.volume_db, want_level);
        assert_eq!(follower.follow_ref_db, want_follow.then_some(0.0));
        assert_eq!(follower.trim_ms, 1.5);
        assert!(config.calibration.unwrap().followers[0].removed.is_none());
    }
}

#[test]
fn calibration_limit_guards_install_lowering_and_reactivation() {
    let files = FakeTree::new("calibration-limit-files");
    let cards = initial_cards("calibration-limit-cards");
    cards.usb(3, "USB_2", MODEL, "3", Some("other"));
    let mut cfg = initial_config();
    cfg.outputs.max_followers = 1;
    let mut other = FollowerConfig::new(RENAMED);
    other.enabled = false;
    cfg.outputs.followers.push(other);
    let service = control(cfg, &cards);
    let load = manifest(&files.roots.sys, "Desk");
    let limit = |max_followers| Call::SetMaxFollowers { max_followers };
    let refused = |call| {
        let before = service.config();
        let err = service.dispatch(call).unwrap_err();
        assert_eq!(err.code, RpcError::INVALID_PARAMS);
        for detail in ["Desk", FOLLOWER, "at least 2"] {
            assert!(err.message.contains(detail), "{err:?}");
        }
        assert_eq!(service.config(), before);
        err.message
    };

    // Even muted, the unrelated first slot counts toward the minimum.
    assert!(!refused(load.clone()).contains("disable"));
    service.dispatch(limit(2)).unwrap();
    service.dispatch(load.clone()).unwrap();
    assert!(refused(limit(1)).contains("disable"));
    let mut whole = service.config();
    whole.outputs.max_followers = 0;
    whole.outputs.park_excess();
    assert!(refused(Call::SetConfig(whole)).contains("disable"));

    service.dispatch(Call::BundleEnable { on: false }).unwrap();
    let before = service.config();
    let mut expected = before.outputs.followers[1].clone();
    assert!(expected.enabled);
    expected.enabled = false;
    service.dispatch(limit(1)).unwrap();
    let parked = service.config();
    assert_eq!(parked.outputs.followers[1], expected);
    assert_eq!(parked.calibration, before.calibration);
    assert!(!refused(Call::BundleEnable { on: true }).contains("disable"));
    assert!(!refused(load).contains("disable"));

    service.dispatch(limit(2)).unwrap();
    service.dispatch(Call::BundleEnable { on: true }).unwrap();
    assert_eq!(service.config().outputs.followers[1], expected);
    assert!(refused(limit(1)).contains("disable"));
    service.dispatch(Call::BundleEnable { on: false }).unwrap();
    service.dispatch(limit(0)).unwrap();
    service.dispatch(Call::BundleUnload).unwrap();
    let cfg = service.config();
    assert!(cfg.calibration.is_none());
    assert_eq!(cfg.outputs.followers, parked.outputs.followers[..1]);
}

#[test]
fn calibration_replacement_can_free_a_slot_without_unmuting_its_new_member() {
    let files = FakeTree::new("calibration-replace-limit-files");
    let cards = initial_cards("calibration-replace-limit-cards");
    cards.usb(3, "USB_2", MODEL, "3", Some("other"));
    let service = control(initial_config(), &cards);
    service.dispatch(manifest(&files.roots.sys, "Old")).unwrap();
    let mut cfg = service.config();
    let mut other = FollowerConfig::new(RENAMED);
    other.volume_db = -19.0;
    other.follow_volume = true;
    other.follow_ref_db = Some(-12.0);
    other.trim_ms = -2.0;
    cfg.outputs.followers.push(other);
    service.dispatch(Call::SetConfig(cfg)).unwrap();
    service
        .dispatch(Call::SetMaxFollowers { max_followers: 1 })
        .unwrap();
    let parked = service.config().outputs.followers[1].clone();
    assert!(!parked.enabled);

    // Uninstalling Old first moves the saved user slot into range.
    service
        .dispatch(manifest_for(&files.roots.sys, "New", RENAMED))
        .unwrap();
    let cfg = service.config();
    assert_eq!(cfg.outputs.playing().len(), 1);
    let f = &cfg.outputs.followers[0];
    assert_eq!(f.output_id, parked.output_id);
    assert!(!f.enabled);
    assert_eq!((f.volume_db, f.follow_ref_db), (-19.0, Some(-12.0)));
    assert_eq!(f.trim_ms, 1.5);

    service.dispatch(Call::BundleEnable { on: false }).unwrap();
    service
        .dispatch(Call::SetMaxFollowers { max_followers: 0 })
        .unwrap();
    service.dispatch(Call::BundleUnload).unwrap();
    assert_eq!(service.config().outputs.followers, [parked]);
}
