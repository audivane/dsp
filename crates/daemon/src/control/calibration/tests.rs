use super::{
    bind_replacement, follow_edits, install, lead, normalize, read, set_enabled, set_gain, status,
    uninstall,
};
use audivane_protocol::ConvolutionConfig;
use audivane_protocol::ipc::{
    CalibrationConfig, CalibrationFollower, CalibrationRestore, DeviceIdentity, EngineConfig,
    FollowerConfig, OutputsStatus,
};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

/// The master's level as the tests' engine plays it: as configured.
fn master(c: &EngineConfig) -> f64 {
    crate::engine::volume::target_db(&c.volume)
}

/// [`install`] and [`uninstall`] with the master at its configured level.
fn put(c: &mut EngineConfig, cal: CalibrationConfig) {
    let m = master(c);
    install(c, cal, m);
}

fn take(c: &mut EngineConfig) -> Option<Vec<String>> {
    uninstall(c)
}
pub(super) fn dir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("audivane-cal-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

#[test]
fn a_removed_part_rejoins_by_identity_and_unloads_to_the_new_slot_settings() {
    let original = "hw:CARD=USB,DEV=1";
    let renamed = "hw:CARD=USB_1,DEV=1";
    let identity = |card: &str, serial: &str| DeviceIdentity {
        card: card.into(),
        usb_id: "1234:5678".into(),
        serial: Some(serial.into()),
        port: None,
    };
    let mut cfg = EngineConfig {
        device: "hw:CARD=USB,DEV=0".into(),
        calibration: Some(CalibrationConfig {
            path: PathBuf::new(),
            label: "Room".into(),
            design_rate_hz: 48000,
            enabled: true,
            notes: None,
            master: None,
            master_manifest_gain_db: None,
            followers: vec![CalibrationFollower {
                device: original.into(),
                manifest_device: Some(original.into()),
                item: ConvolutionConfig {
                    name: None,
                    enabled: true,
                    gain_db: -3.0,
                    ir_path: PathBuf::new(),
                    matrix: None,
                    calibration: true,
                    ir_lead: None,
                },
                trim_ms: 2.0,
                removed: None,
                follow_on_rejoin: false,
                manifest_gain_db: Some(0.0),
                restore: CalibrationRestore {
                    added: true,
                    ..Default::default()
                },
            }],
        }),
        ..EngineConfig::default()
    };
    let mut follower = FollowerConfig::new(original);
    follower.identity = Some(identity("USB", "sub"));
    follower.trim_ms = 3.0;
    follower.volume_db = -4.0;
    follower.follow_volume = true;
    follower.follow_ref_db = Some(-12.0);
    cfg.outputs.followers.push(follower);
    normalize(&mut cfg);

    let old = cfg.clone();
    cfg.outputs.followers.clear();
    follow_edits(&old, &mut cfg).unwrap();
    set_gain(&mut cfg, Some(original), Some(-5.0)).unwrap();
    set_enabled(&mut cfg, false).unwrap();
    let standby = cfg.clone();
    let s = status(&cfg, 0, 0, &OutputsStatus::default()).unwrap();
    assert!(!s.devices[0].installed);
    assert_eq!(s.devices[0].trim_ms, 3.0);

    let mut wrong = FollowerConfig::new(original);
    wrong.identity = Some(identity("USB", "other"));
    cfg.outputs.followers.push(wrong);
    follow_edits(&standby, &mut cfg).unwrap();
    normalize(&mut cfg);
    assert!(cfg.outputs.followers[0].chain_patch.is_none());

    let mut f = FollowerConfig::new(renamed);
    f.identity = Some(identity("USB_1", "sub"));
    f.trim_ms = -9.0;
    f.chain_patch = Some(json!({"convolution": []}));
    cfg.outputs.followers.clear();
    cfg.outputs.followers.push(f);
    follow_edits(&standby, &mut cfg).unwrap();
    normalize(&mut cfg);
    let f = &cfg.outputs.followers[0];
    assert_eq!(f.trim_ms, 3.0);
    assert_eq!(f.volume_db, -4.0);
    assert_eq!(f.follow_ref_db, Some(-12.0));
    assert!(f.follow_volume);
    assert_eq!(
        f.chain_patch.as_ref().unwrap()["convolution"][0]["gain_db"],
        -5.0
    );
    assert!(crate::engine::follower::muted_by_calibration(&cfg, renamed));
    let mut renewed = cfg.clone();
    let mut replacement = cfg.calibration.clone().unwrap();
    replacement.followers[0].device = original.into();
    replacement.followers[0].follow_on_rejoin = false;
    replacement.followers[0].restore = CalibrationRestore::default();
    bind_replacement(&mut replacement, &renewed, &[]).unwrap();
    install(&mut renewed, replacement, -18.0);
    let active = renewed.clone();
    renewed.outputs.followers.clear();
    follow_edits(&active, &mut renewed).unwrap();
    let removed = renewed.clone();
    let mut again = FollowerConfig::new(renamed);
    again.identity = Some(identity("USB_1", "sub"));
    renewed.outputs.followers.push(again);
    follow_edits(&removed, &mut renewed).unwrap();
    let f = &renewed.outputs.followers[0];
    assert!(f.follow_volume);
    assert_eq!((f.volume_db, f.follow_ref_db), (-4.0, Some(-12.0)));

    uninstall(&mut cfg).unwrap();
    let f = &cfg.outputs.followers[0];
    assert_eq!(f.trim_ms, -9.0);
    assert_eq!(f.chain_patch, Some(json!({"convolution": []})));
}

#[test]
fn reloading_a_manifest_cannot_install_a_removed_part_under_a_recycled_name() {
    use crate::platform::devices::CardFacts;

    let directory = dir("recycled-name");
    irs(&directory);
    let mut cfg = cfg();
    let path = manifest(&directory, bundle());
    let fresh = read(&path, &cfg, 2).unwrap().calibration;
    put(&mut cfg, fresh.clone());
    let old_device = fresh.followers[0].device.clone();
    let renamed = "hw:CARD=USB_2,DEV=0";
    let card = |id: &str, serial: &str| CardFacts {
        index: 1,
        id: id.into(),
        usb_id: Some("1234:5678".into()),
        serial: Some(serial.into()),
        port: None,
    };
    let sub = card("USB_2", "sub");
    cfg.outputs.followers[0].device = renamed.into();
    cfg.outputs.followers[0].identity = sub.identity();
    cfg.calibration.as_mut().unwrap().followers[0].device = renamed.into();
    let playing = cfg.clone();
    cfg.outputs.followers.clear();
    follow_edits(&playing, &mut cfg).unwrap();

    for legacy in [false, true] {
        let mut cfg = cfg.clone();
        if legacy {
            cfg.calibration.as_mut().unwrap().followers[0].manifest_device = None;
        }
        let old = cfg.calibration.as_ref().unwrap();
        for cards in [
            vec![sub.clone(), card("USB_1", "other")],
            vec![sub.clone()],
            vec![],
        ] {
            let mut next = fresh.clone();
            assert_eq!(next.followers[0].device, old_device);
            bind_replacement(&mut next, &cfg, &cards).unwrap();
            assert_eq!(next.followers[0].device, renamed);
            assert_eq!(next.followers[0].removed, old.followers[0].removed);
            let mut installed = cfg.clone();
            put(&mut installed, next);
            assert!(installed.outputs.followers.is_empty());
        }
    }
    std::fs::remove_dir_all(directory).unwrap();
}

fn usb_card(index: u32, name: &str, serial: &str) -> crate::platform::devices::CardFacts {
    crate::platform::devices::CardFacts {
        index,
        id: name.into(),
        usb_id: Some("1234:5678".into()),
        serial: Some(serial.into()),
        port: None,
    }
}

#[test]
fn reloading_after_two_removed_dacs_swap_names_preserves_each_filter_binding() {
    let directory = dir("two-swapped-removed-dacs");
    irs(&directory);
    write_ir(&directory.join("sub2.wav"), 2, &[0.4]);
    let mut body = bundle();
    let mut b = body["devices"][1].clone();
    b["device"] = json!("hw:CARD=USB_2,DEV=0");
    for entry in b["matrix"].as_array_mut().unwrap() {
        entry["ir"] = json!("sub2.wav");
    }
    body["devices"].as_array_mut().unwrap().push(b);
    let mut playing = cfg();
    let path = manifest(&directory, body);
    let fresh = read(&path, &playing, 2).unwrap().calibration;
    put(&mut playing, fresh.clone());
    let a = usb_card(1, "USB_1", "a");
    let b = usb_card(2, "USB_2", "b");
    playing.outputs.followers[0].identity = a.identity();
    playing.outputs.followers[1].identity = b.identity();

    let mut removed = playing.clone();
    removed.outputs.followers.clear();
    follow_edits(&playing, &mut removed).unwrap();
    let cards = [usb_card(1, "USB_1", "b"), usb_card(2, "USB_2", "a")];
    let mut replacement = fresh.clone();
    bind_replacement(&mut replacement, &removed, &cards).unwrap();
    put(&mut removed, replacement);
    assert!(removed.outputs.followers.is_empty());

    let mut rejoined = removed.clone();
    for (part, card) in fresh.followers.iter().zip(cards) {
        let mut slot = FollowerConfig::new(part.device.clone());
        slot.identity = card.identity();
        rejoined.outputs.followers.push(slot);
    }
    follow_edits(&removed, &mut rejoined).unwrap();
    let parts = &rejoined.calibration.unwrap().followers;
    assert_eq!(parts[0].device, fresh.followers[1].device);
    assert_eq!(parts[1].device, fresh.followers[0].device);
    assert_eq!(parts[0].item.matrix, fresh.followers[0].item.matrix);
    assert_eq!(parts[1].item.matrix, fresh.followers[1].item.matrix);
    assert!(parts.iter().all(|p| p.removed.is_none()));
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn reloading_a_renamed_rejoined_dac_keeps_its_slot_and_following() {
    let directory = dir("reloaded-renamed-rejoin");
    irs(&directory);
    let mut playing = cfg();
    let path = manifest(&directory, bundle());
    let fresh = read(&path, &playing, 2).unwrap().calibration;
    put(&mut playing, fresh.clone());
    let f = &mut playing.outputs.followers[0];
    f.identity = usb_card(1, "USB_1", "sub").identity();
    f.volume_db = -14.0;
    f.follow_ref_db = Some(-32.0);
    let mut removed = playing.clone();
    removed.outputs.followers.clear();
    follow_edits(&playing, &mut removed).unwrap();

    let cards = [usb_card(1, "USB_1", "other"), usb_card(2, "USB_2", "sub")];
    let mut slot = FollowerConfig::new("hw:CARD=USB_2,DEV=0");
    slot.identity = cards[1].identity();
    let mut rejoined = removed.clone();
    rejoined.outputs.followers.push(slot.clone());
    follow_edits(&removed, &mut rejoined).unwrap();
    normalize(&mut rejoined);

    let mut replacement = fresh;
    bind_replacement(&mut replacement, &rejoined, &cards).unwrap();
    put(&mut rejoined, replacement);
    assert_eq!(rejoined.outputs.followers.len(), 1);
    assert_eq!(
        rejoined.calibration.as_ref().unwrap().followers[0].device,
        slot.device
    );
    assert!(rejoined.calibration.as_ref().unwrap().followers[0].follow_on_rejoin);

    let mut removed = rejoined.clone();
    removed.outputs.followers.clear();
    follow_edits(&rejoined, &mut removed).unwrap();
    let mut again = removed.clone();
    again.outputs.followers.push(slot);
    follow_edits(&removed, &mut again).unwrap();
    let f = &again.outputs.followers[0];
    assert!(f.follow_volume);
    assert_eq!((f.volume_db, f.follow_ref_db), (-14.0, Some(-32.0)));
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn a_changed_ir_refuses_rejoin_even_with_the_same_length_rate_and_timestamp() {
    let directory = dir("changed-removed-ir");
    let mut delayed = vec![0.0; 1024];
    delayed[500] = 0.25;
    let sub = directory.join("sub.wav");
    write_ir(&directory.join("ll.wav"), 1, &delayed);
    write_ir(&directory.join("rr.wav"), 1, &delayed);
    write_ir(&sub, 2, &delayed);
    let mut cfg = cfg();
    let path = manifest(&directory, bundle());
    let loaded = read(&path, &cfg, 2).unwrap();
    assert!(lead::recorded(&loaded.calibration).unwrap().frames > 0);
    put(&mut cfg, loaded.calibration);
    let mut removed = cfg.clone();
    let slot = removed.outputs.followers.pop().unwrap();
    follow_edits(&cfg, &mut removed).unwrap();
    let mut unchanged = removed.clone();
    unchanged.outputs.followers.push(slot.clone());
    follow_edits(&removed, &mut unchanged).unwrap();
    assert!(
        unchanged.calibration.unwrap().followers[0]
            .removed
            .is_none()
    );

    let timestamp = std::fs::metadata(&sub).unwrap().modified().unwrap();
    delayed[0] = 0.25;
    write_ir(&sub, 2, &delayed);
    std::fs::File::options()
        .write(true)
        .open(&sub)
        .unwrap()
        .set_modified(timestamp)
        .unwrap();
    let mut next = removed.clone();
    next.outputs.followers.push(slot);
    let error = follow_edits(&removed, &mut next).unwrap_err();
    assert!(error.contains("differs from the source"), "{error}");
    assert!(next.calibration.unwrap().followers[0].removed.is_some());
    std::fs::remove_dir_all(directory).unwrap();
}

pub(crate) fn write_ir(path: &Path, channels: u16, taps: &[f32]) {
    let spec = hound::WavSpec {
        channels,
        sample_rate: 48_000,
        bits_per_sample: 32,
        sample_format: hound::SampleFormat::Float,
    };
    let mut w = hound::WavWriter::create(path, spec).unwrap();
    for &t in taps {
        for _ in 0..channels {
            w.write_sample(t).unwrap();
        }
    }
    w.finalize().unwrap();
}

pub(super) fn cfg() -> EngineConfig {
    serde_json::from_value(json!({"device": "hw:CARD=USB,DEV=0"})).unwrap()
}

pub(super) fn manifest(d: &Path, body: Value) -> String {
    let p = d.join("bundle.json");
    std::fs::write(&p, serde_json::to_string(&body).unwrap()).unwrap();
    p.display().to_string()
}

pub(super) fn bundle() -> Value {
    json!({
        "bundle_version": 1, "label": "desk", "design_rate_hz": 48000,
        "devices": [
            { "role": "master", "gain_db": -1.0,
              "matrix": [ { "in": 0, "out": 0, "ir": "ll.wav" }, { "in": 1, "out": 1, "ir": "rr.wav" } ] },
            { "role": "follower", "device": "hw:CARD=USB_1,DEV=0", "trim_ms": 1.5,
              "matrix": [ { "in": 0, "out": 0, "ir": "sub.wav", "channel": 0 },
                          { "in": 1, "out": 0, "ir": "sub.wav", "channel": 1 } ] } ],
        "notes": "test"
    })
}

fn irs(d: &Path) {
    write_ir(&d.join("ll.wav"), 1, &[0.5]);
    write_ir(&d.join("rr.wav"), 1, &[0.5]);
    write_ir(&d.join("sub.wav"), 2, &[0.25]);
}

#[test]
fn bad_manifests_say_where() {
    let d = dir("bad");
    irs(&d);
    let err = |f: &dyn Fn(&mut Value)| {
        let mut b = bundle();
        f(&mut b);
        let config = cfg();
        read(&manifest(&d, b), &config, 2)
            .and_then(|mut loaded| bind_replacement(&mut loaded.calibration, &config, &[]))
            .unwrap_err()
    };
    assert!(err(&|b| b["bundle_version"] = json!(2)).contains("bundle_version 2"));
    assert!(err(&|b| b["label"] = json!(" ")).contains("label"));
    let e = err(&|b| b["devices"][1]["matrix"][0]["ir"] = json!("nope.wav"));
    assert!(
        e.starts_with("devices[1].matrix[0].ir") && e.contains("nope.wav"),
        "{e}"
    );
    let e = err(&|b| b["devices"][1]["matrix"][0]["channel"] = json!(2));
    assert!(e.contains("devices[1].matrix[0].channel 2"), "{e}");
    let e = err(&|b| b["devices"][0]["matrix"][0]["out"] = json!(2));
    assert!(e.contains("2 channels"), "{e}");
    let e = err(&|b| b["devices"][0]["trim_ms"] = json!(1.0));
    assert!(e.contains("devices[0].trim_ms must be 0"), "{e}");
    let e = err(&|b| b["devices"][1]["trim_ms"] = json!(80.0));
    assert!(e.contains("devices[1].trim_ms"), "{e}");
    let e = err(&|b| b["devices"][1]["device"] = json!("hw:CARD=USB,DEV=0"));
    assert!(e.contains("main device"), "{e}");
    let e = err(&|b| {
        b["devices"][1]["matrix"][1]["in"] = json!(0);
    });
    assert!(e.contains("listed twice"), "{e}");
    let e = err(&|b| b["devices"][0]["matrix"][0]["ir"] = json!("sub.wav"));
    assert!(e.contains("name one with `channel`"), "{e}");
    let _ = std::fs::remove_dir_all(&d);
}

/// Install records what it replaced; uninstall puts exactly that back.
#[test]
fn uninstall_restores_what_install_replaced() {
    let d = dir("install");
    irs(&d);
    let l = read(&manifest(&d, bundle()), &cfg(), 2).unwrap();
    let mut c = cfg();
    c.chain.convolution = vec![ConvolutionConfig {
        name: Some("mine".into()),
        enabled: true,
        ir_path: "/x.wav".into(),
        gain_db: 0.0,
        matrix: None,
        calibration: false,
        ir_lead: None,
    }];
    let mut other = FollowerConfig::new("hw:CARD=X,DEV=0");
    other.trim_ms = 2.0;
    c.outputs.followers.push(other);
    let before = c.clone();
    put(&mut c, l.calibration.clone());
    assert_eq!(c.chain.convolution.len(), 2);
    assert_eq!(c.chain.convolution[0], before.chain.convolution[0]);
    assert!(c.chain.convolution[1].calibration);
    let f = &c.outputs.followers[1];
    assert_eq!((f.device.as_str(), f.trim_ms), ("hw:CARD=USB_1,DEV=0", 1.5));
    let conv = &f.chain_patch.as_ref().unwrap()["convolution"];
    assert_eq!(conv.as_array().unwrap().len(), 1);
    assert_eq!(conv[0]["calibration"], json!(true));
    assert!(c.calibration.as_ref().unwrap().followers[0].restore.added);
    // A calibrated follower follows the main volume from its level now;
    // the other one keeps its own.
    let m = master(&c);
    assert!(f.follow_volume && f.follow_ref_db == Some(m), "{f:?}");
    assert!(!c.outputs.followers[0].follow_volume);
    assert!(take(&mut c).unwrap().is_empty());
    assert_eq!(c, before);
    // An existing follower with its own patch gets it back, and its trim.
    let mut c = cfg();
    let mut f = FollowerConfig::new("hw:CARD=USB_1,DEV=0");
    f.trim_ms = -3.0;
    let own = d.join("own.wav");
    write_ir(&own, 1, &[0.5]);
    f.chain_patch = Some(json!({"convolution": [{"ir_path": own}], "limiter": {"mode": "limit"}}));
    c.outputs.followers.push(f);
    let before = c.clone();
    put(&mut c, l.calibration.clone());
    let patch = c.outputs.followers[0].chain_patch.as_ref().unwrap();
    assert_eq!(patch["limiter"], json!({"mode": "limit"}));
    assert_eq!(patch["convolution"][0]["calibration"], json!(true));
    assert!(c.outputs.followers[0].follow_volume);
    // Loading again replaces it, and still restores the first state
    // (but the following it turned on: a follower keeps its level).
    put(&mut c, l.calibration.clone());
    assert!(take(&mut c).unwrap().is_empty());
    let mut want = before;
    want.outputs.followers[0].follow_volume = true;
    want.outputs.followers[0].follow_ref_db = Some(master(&want));
    assert_eq!(c, want);
    assert!(take(&mut c).is_none());
    let _ = std::fs::remove_dir_all(&d);
}
