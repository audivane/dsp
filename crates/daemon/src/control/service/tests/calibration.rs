#[cfg(target_os = "linux")]
mod bindings;

use super::*;
use audivane_protocol::ChainConfig;

/// An engine that validates as the real one does (the convolution
/// guards, the follower chains), at 48 kHz.
struct GuardMock {
    inner: MockEngine,
    cache: Mutex<crate::engine::ir::IrCache>,
    warnings: Mutex<Vec<audivane_protocol::ipc::ConvWarning>>,
}
impl Engine for GuardMock {
    fn apply(&self, cfg: &EngineConfig) -> Result<(), EngineError> {
        let w =
            crate::engine::validate_engine_config(cfg, &mut self.cache.lock().unwrap(), 48_000)?;
        *self.warnings.lock().unwrap() = w;
        self.inner.apply(cfg)
    }
    fn conv_warnings(&self) -> Vec<audivane_protocol::ipc::ConvWarning> {
        self.warnings.lock().unwrap().clone()
    }
    fn ab_select(&self, side: AbSide, crossfade_ms: f64) -> Result<AbStatus, EngineError> {
        self.inner.ab_select(side, crossfade_ms)
    }
    fn snapshot(&self) -> EngineSnapshot {
        self.inner.snapshot()
    }
    fn meters(&self) -> Meters {
        self.inner.meters()
    }
    fn selftest(&self) -> Result<audivane_protocol::ipc::SelfTestResult, EngineError> {
        self.inner.selftest()
    }
    fn release_device(&self) -> Result<(), EngineError> {
        Ok(())
    }
    fn acquire_device(&self) -> Result<(), EngineError> {
        Ok(())
    }
    fn shutdown(&self) {}
}

/// The convolution guards through the control plane: a boost over the
/// cap is refused by `set_convolution`, a preset load, `set_ab` (side
/// B) and `set_config`, each leaving the config as it was; a boost
/// under it applies, with its warnings in the reply's notes and in
/// status. The engine here validates as the real one does.
#[test]
fn convolution_over_the_cap_is_refused_on_every_path() {
    let dir = std::env::temp_dir().join(format!(
        "avdsp-svc-convguard-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .subsec_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let ir = dir.join("ir.wav");
    {
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: 48_000,
            bits_per_sample: 32,
            sample_format: hound::SampleFormat::Float,
        };
        let mut w = hound::WavWriter::create(&ir, spec).unwrap();
        for i in 0..64 {
            w.write_sample(if i == 0 { 1.0_f32 } else { 0.0 }).unwrap();
        }
        w.finalize().unwrap();
    }
    let conv = |gain_db: f64| audivane_protocol::ConvolutionConfig {
        name: None,
        enabled: true,
        ir_path: ir.clone(),
        gain_db,
        matrix: None,
        calibration: false,
        ir_lead: None,
    };
    let store = Arc::new(ConfigStore::new(dir.join("config.json")));
    let config = EngineConfig {
        device: "hw:0,0".into(),
        ..EngineConfig::default()
    };
    let loud = ChainConfig {
        convolution: vec![conv(13.0)],
        ..config.chain.clone()
    };
    let presets = PresetStore::alongside(&store);
    presets.save(&Preset::new("Loud", loud.clone())).unwrap();
    presets
        .scoped(Some(PresetPart::Convolution))
        .save(&Preset::for_part(
            "Loud",
            PresetPart::Convolution,
            loud.clone(),
        ))
        .unwrap();
    let engine = guard_mock(&config);
    let service = Service::new(
        Arc::clone(&engine) as Arc<dyn Engine>,
        config,
        Some(Arc::clone(&store)),
        None,
        None,
        ShutdownFlag::new(),
    );

    // Under the cap: applied, its warnings (+6 dB down to DC) noted.
    let reply = match service
        .dispatch(Call::SetConvolution(vec![conv(6.0)]))
        .unwrap()
    {
        Dispatch::Value(v) => v,
        other => panic!("unexpected {other:?}"),
    };
    let notes = reply["notes"].as_array().expect("notes");
    assert!(
        notes[0]
            .as_str()
            .unwrap()
            .starts_with("The convolution: below 20 Hz, +6.0 dB on L"),
        "{reply}"
    );
    assert_eq!(service.status().conv_warnings.len(), 2);
    let before = service.config();

    let refused = |call: Call| {
        let err = service.dispatch(call).unwrap_err();
        assert_eq!(err.code, RpcError::INVALID_PARAMS);
        assert!(err.message.contains("+12.0 dB cap"), "{}", err.message);
        assert_eq!(service.config(), before);
        err.message
    };
    refused(Call::SetConvolution(vec![conv(13.0)]));
    refused(Call::LoadPreset {
        name: "Loud".into(),
        part: None,
    });
    refused(Call::LoadPreset {
        name: "Loud".into(),
        part: Some(PresetPart::Convolution),
    });
    let side_b = refused(Call::SetAb(Some(AbConfig::chain(loud.clone()))));
    assert!(side_b.starts_with("A/B side B:"), "{side_b}");
    refused(Call::SetConfig(EngineConfig {
        chain: loud,
        ..before.clone()
    }));
    assert_eq!(service.status().conv_warnings.len(), 2);

    // A higher cap lets it through.
    service
        .dispatch(Call::SetConvolutionSafety(
            audivane_protocol::ipc::ConvolutionSafety {
                max_boost_db: 14.0,
                ..Default::default()
            },
        ))
        .unwrap();
    service
        .dispatch(Call::SetConvolution(vec![conv(13.0)]))
        .unwrap();
    assert!(
        service
            .dispatch(Call::SetConvolutionSafety(
                audivane_protocol::ipc::ConvolutionSafety {
                    max_boost_db: 12.0,
                    ..Default::default()
                },
            ))
            .is_err()
    );
    assert_eq!(service.config().convolution_safety.max_boost_db, 14.0);

    service.flush_persist().unwrap();
    service.stop_persist();
    drop(service);
    std::fs::remove_dir_all(&dir).unwrap();
}

fn guard_mock(config: &EngineConfig) -> Arc<GuardMock> {
    Arc::new(GuardMock {
        inner: MockEngine {
            config: Mutex::new(config.clone()),
            applies: AtomicU64::new(0),
            refreshes: AtomicU64::new(0),
            applied: Mutex::new((None, 0)),
            measure: Mutex::new((0, Vec::new())),
            ab_pair: Mutex::new((Some(0), Some(0))),
            graph_rate: Mutex::new(None),
            live_suspends: AtomicU64::new(0),
            caps: Mutex::new(None),
            build_gate: Mutex::new(None),
        },
        cache: Mutex::new(crate::engine::ir::IrCache::new()),
        warnings: Mutex::new(Vec::new()),
    })
}

/// A room-calibration bundle through the control plane, the engine
/// validating as the real one does: a load applies everything or
/// nothing (a bad IR or a boost over the cap on the follower leaves the
/// master untouched); unload puts back the chain items, the follower's
/// patch and trim; a preset load keeps the calibration's item (and a
/// saved preset never holds it); `bundle_ab` makes side B chain A with
/// another calibration, or none.
#[test]
fn a_calibration_bundle_loads_whole_unloads_exactly_and_survives_presets() {
    use serde_json::json;
    let dir = std::env::temp_dir().join(format!(
        "avdsp-svc-bundle-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .subsec_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let wav = |name: &str, channels: u16, peak: f32| {
        let spec = hound::WavSpec {
            channels,
            sample_rate: 48_000,
            bits_per_sample: 32,
            sample_format: hound::SampleFormat::Float,
        };
        let mut w = hound::WavWriter::create(dir.join(name), spec).unwrap();
        for i in 0..64 {
            for _ in 0..channels {
                w.write_sample(if i == 0 { peak } else { 0.0 }).unwrap();
            }
        }
        w.finalize().unwrap();
    };
    wav("mine.wav", 1, 0.9);
    wav("other.wav", 1, 0.8);
    wav("ll.wav", 1, 1.0);
    wav("rr.wav", 1, 1.0);
    wav("sub.wav", 2, 0.5);
    // +14 dB on the follower's one output: over the +12 dB cap.
    wav("loud.wav", 2, 2.5);
    const SUB: &str = "hw:CARD=USB_1,DEV=0";
    let manifest = |name: &str, master_gain: f64, sub_ir: &str| {
        let body = json!({
            "bundle_version": 1, "label": name, "design_rate_hz": 48000,
            "devices": [
                { "role": "master", "gain_db": master_gain,
                  "matrix": [ { "in": 0, "out": 0, "ir": "ll.wav" },
                              { "in": 1, "out": 1, "ir": "rr.wav" } ] },
                { "role": "follower", "device": SUB, "trim_ms": 1.5,
                  "matrix": [ { "in": 0, "out": 0, "ir": sub_ir, "channel": 0 },
                              { "in": 1, "out": 0, "ir": sub_ir, "channel": 1 } ] } ]
        });
        let p = dir.join(format!("{name}.json"));
        std::fs::write(&p, body.to_string()).unwrap();
        p.display().to_string()
    };
    let conv = |file: &str| audivane_protocol::ConvolutionConfig {
        name: Some(file.into()),
        enabled: true,
        ir_path: dir.join(file),
        gain_db: 0.0,
        matrix: None,
        calibration: false,
        ir_lead: None,
    };
    let store = Arc::new(ConfigStore::new(dir.join("config.json")));
    let mut config = EngineConfig {
        device: "hw:CARD=USB,DEV=0".into(),
        ..EngineConfig::default()
    };
    config.chain.convolution = vec![conv("mine.wav")];
    let mut sub = FollowerConfig::new(SUB);
    sub.trim_ms = -2.0;
    sub.chain_patch = Some(json!({"limiter": {"mode": "limit"}}));
    config.outputs.followers.push(sub);
    let presets = PresetStore::alongside(&store);
    let other = ChainConfig {
        convolution: vec![conv("other.wav")],
        ..config.chain.clone()
    };
    presets
        .scoped(Some(PresetPart::Convolution))
        .save(&Preset::for_part("Other", PresetPart::Convolution, other))
        .unwrap();
    let engine = guard_mock(&config);
    let service = Service::new(
        Arc::clone(&engine) as Arc<dyn Engine>,
        config,
        Some(Arc::clone(&store)),
        None,
        None,
        ShutdownFlag::new(),
    );
    let value = |c: Call| match service.dispatch(c).unwrap() {
        Dispatch::Value(v) => v,
        other => panic!("unexpected {other:?}"),
    };
    let before = service.config();

    // Nothing changes on a bad follower part: its boost, or its file.
    let loud = manifest("loud", 0.0, "loud.wav");
    let err = service
        .dispatch(Call::BundleLoad { path: loud })
        .unwrap_err();
    assert!(
        err.message.contains("nothing changed")
            && err.message.contains(&format!("follower {SUB}"))
            && err.message.contains("+12.0 dB cap"),
        "{}",
        err.message
    );
    assert_eq!(service.config(), before);
    let missing = manifest("missing", 0.0, "nope.wav");
    let err = service
        .dispatch(Call::BundleLoad { path: missing })
        .unwrap_err();
    assert!(
        err.message.contains("devices[1].matrix[0].ir"),
        "{}",
        err.message
    );
    assert_eq!(service.config(), before);
    assert!(service.dispatch(Call::BundleUnload).is_err(), "none loaded");

    // A good one: the master's item after the user's, the follower's
    // patch and trim; status shows it.
    let desk = manifest("desk", -1.0, "sub.wav");
    let reply = value(Call::BundleLoad { path: desk.clone() });
    assert_eq!(reply["label"], "desk");
    let cfg = service.config();
    assert_eq!(cfg.chain.convolution.len(), 2);
    assert_eq!(cfg.chain.convolution[0], before.chain.convolution[0]);
    let item = cfg.chain.convolution[1].clone();
    assert!(item.calibration && item.gain_db == -1.0);
    let f = &cfg.outputs.followers[0];
    assert_eq!(f.trim_ms, 1.5);
    let patch = f.chain_patch.as_ref().unwrap();
    assert_eq!(patch["limiter"], json!({"mode": "limit"}));
    assert_eq!(
        patch["convolution"][0]["matrix"].as_array().unwrap().len(),
        2
    );
    let st = service.status().calibration.expect("status");
    assert_eq!(st.devices.len(), 2);
    assert!(st.devices.iter().all(|d| d.installed));
    assert_eq!(value(Call::BundleShow)["devices"][1]["device"], SUB);

    // Unload puts back exactly what was there, but the follower keeps
    // following at its level (an unload never moves or unmutes it).
    value(Call::BundleUnload);
    let mut want = before.clone();
    want.outputs.followers[0].follow_volume = true;
    want.outputs.followers[0].follow_ref_db = Some(0.0);
    assert_eq!(service.config(), want);
    assert!(value(Call::BundleShow).is_null());

    // Loaded again, a convolution preset replaces the user's item and
    // keeps the calibration's; it is not "modified" for it.
    value(Call::BundleLoad { path: desk.clone() });
    value(Call::LoadPreset {
        name: "Other".into(),
        part: Some(PresetPart::Convolution),
    });
    let cfg = service.config();
    assert_eq!(cfg.chain.convolution.len(), 2);
    assert_eq!(cfg.chain.convolution[0].name.as_deref(), Some("other.wav"));
    assert_eq!(cfg.chain.convolution[1], item);
    let parts = service.status().part_presets;
    assert!(parts.iter().all(|p| !p.modified), "{parts:?}");
    // A convolution edit without it gets it back.
    service
        .dispatch(Call::SetConvolution(vec![conv("mine.wav")]))
        .unwrap();
    assert_eq!(service.config().chain.convolution[1], item);
    // A saved preset holds the user's items only.
    service
        .dispatch(Call::SavePreset {
            name: "Saved".into(),
            overwrite: false,
            part: Some(PresetPart::Convolution),
            parts: None,
        })
        .unwrap();
    let saved = presets
        .scoped(Some(PresetPart::Convolution))
        .load("Saved")
        .unwrap();
    assert_eq!(saved.chain.convolution, vec![conv("mine.wav")]);

    // A/B of calibrations: B is chain A with the other one's master
    // part; A keeps its own.
    let quiet = manifest("quiet", -3.0, "sub.wav");
    let reply = value(Call::BundleAb { path: Some(quiet) });
    assert_eq!(reply["enabled"], true);
    let notes = reply["notes"].as_array().unwrap();
    assert!(
        notes
            .iter()
            .any(|n| n.as_str().unwrap().contains("master only")),
        "{notes:?}"
    );
    let cfg = service.config();
    let ab = cfg.ab.as_ref().unwrap();
    assert_eq!(ab.label.as_deref(), Some("Calibration: quiet"));
    assert_eq!(ab.chain_b.convolution.len(), 2);
    assert_eq!(ab.chain_b.convolution[0], cfg.chain.convolution[0]);
    assert_eq!(ab.chain_b.convolution[1].gain_db, -3.0);
    assert_eq!(cfg.chain.convolution[1], item);
    // A later edit of A reaches B; B keeps its calibration.
    service
        .dispatch(Call::SetConvolution(vec![conv("other.wav")]))
        .unwrap();
    let cfg = service.config();
    let b = &cfg.ab.as_ref().unwrap().chain_b;
    assert_eq!(b.convolution[0].name.as_deref(), Some("other.wav"));
    assert_eq!(b.convolution[1].gain_db, -3.0);
    // Without a calibration on B.
    value(Call::BundleAb { path: None });
    let cfg = service.config();
    let b = &cfg.ab.as_ref().unwrap().chain_b;
    assert_eq!(b.convolution, vec![conv("other.wav")]);
    // Any other side B keeps A's calibration.
    service
        .dispatch(Call::SetAb(Some(AbConfig::new(
            audivane_protocol::ipc::AbB::Patch(json!({"convolution": []})),
        ))))
        .unwrap();
    let cfg = service.config();
    assert_eq!(cfg.ab.as_ref().unwrap().chain_b.convolution, vec![item]);

    service.flush_persist().unwrap();
    service.stop_persist();
    drop(service);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// `bundle_enable`: off, the placed items are disabled (chain A, a
/// calibrated follower's patch, a side B that keeps A's calibration),
/// the stored parts stay as they were, and a convolution edit, a preset
/// load and a whole config keep it off; on, they play again; a side B
/// with its own bundle is unaffected; off without a calibration errors;
/// turning on is held by the guards.
#[test]
fn a_room_calibration_switches_off_and_on() {
    use serde_json::json;
    let dir = std::env::temp_dir().join(format!(
        "avdsp-svc-cal-enable-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .subsec_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let wav = |name: &str, channels: u16, peak: f32| {
        let spec = hound::WavSpec {
            channels,
            sample_rate: 48_000,
            bits_per_sample: 32,
            sample_format: hound::SampleFormat::Float,
        };
        let mut w = hound::WavWriter::create(dir.join(name), spec).unwrap();
        for i in 0..64 {
            for _ in 0..channels {
                w.write_sample(if i == 0 { peak } else { 0.0 }).unwrap();
            }
        }
        w.finalize().unwrap();
    };
    wav("mine.wav", 1, 0.9);
    wav("other.wav", 1, 0.8);
    wav("ll.wav", 1, 1.0);
    wav("rr.wav", 1, 1.0);
    wav("sub.wav", 2, 0.5);
    const SUB: &str = "hw:CARD=USB_1,DEV=0";
    let manifest = |name: &str| {
        let body = json!({
            "bundle_version": 1, "label": name, "design_rate_hz": 48000,
            "devices": [
                { "role": "master",
                  "matrix": [ { "in": 0, "out": 0, "ir": "ll.wav" },
                              { "in": 1, "out": 1, "ir": "rr.wav" } ] },
                { "role": "follower", "device": SUB, "trim_ms": 1.5,
                  "matrix": [ { "in": 0, "out": 0, "ir": "sub.wav", "channel": 0 },
                              { "in": 1, "out": 0, "ir": "sub.wav", "channel": 1 } ] } ]
        });
        let p = dir.join(format!("{name}.json"));
        std::fs::write(&p, body.to_string()).unwrap();
        p.display().to_string()
    };
    let conv = |file: &str| audivane_protocol::ConvolutionConfig {
        name: Some(file.into()),
        enabled: true,
        ir_path: dir.join(file),
        gain_db: 0.0,
        matrix: None,
        calibration: false,
        ir_lead: None,
    };
    let store = Arc::new(ConfigStore::new(dir.join("config.json")));
    let mut config = EngineConfig {
        device: "hw:CARD=USB,DEV=0".into(),
        ..EngineConfig::default()
    };
    config.chain.convolution = vec![conv("mine.wav")];
    let mut sub = FollowerConfig::new(SUB);
    sub.trim_ms = -2.0;
    config.outputs.followers.push(sub);
    let presets = PresetStore::alongside(&store);
    let other = ChainConfig {
        convolution: vec![conv("other.wav")],
        ..config.chain.clone()
    };
    presets
        .scoped(Some(PresetPart::Convolution))
        .save(&Preset::for_part("Other", PresetPart::Convolution, other))
        .unwrap();
    let engine = guard_mock(&config);
    let service = Service::new(
        Arc::clone(&engine) as Arc<dyn Engine>,
        config,
        Some(Arc::clone(&store)),
        None,
        None,
        ShutdownFlag::new(),
    );
    let value = |c: Call| match service.dispatch(c).unwrap() {
        Dispatch::Value(v) => v,
        other => panic!("unexpected {other:?}"),
    };
    /// The tagged item chain A plays.
    fn placed(cfg: &EngineConfig) -> audivane_protocol::ConvolutionConfig {
        cfg.chain
            .convolution
            .iter()
            .find(|c| c.calibration)
            .cloned()
            .expect("a placed calibration")
    }
    /// The calibration's item in a follower's patch.
    fn in_patch(cfg: &EngineConfig, device: &str) -> bool {
        cfg.outputs
            .followers
            .iter()
            .find(|f| f.device == device)
            .and_then(|f| f.chain_patch.as_ref())
            .and_then(|p| p.get("convolution"))
            .and_then(|c| c.get(0))
            .and_then(|c| c.get("enabled"))
            .and_then(serde_json::Value::as_bool)
            .expect("the follower's placed item")
    }

    // Off without a calibration: an error, nothing to change.
    let err = service
        .dispatch(Call::BundleEnable { on: false })
        .unwrap_err();
    assert_eq!(
        err.message,
        "bundle_enable: nothing changed: no room calibration is loaded"
    );

    // Loaded: it plays, on.
    let desk = manifest("desk");
    let reply = value(Call::BundleLoad { path: desk.clone() });
    assert_eq!(reply["enabled"], true);
    assert!(placed(&service.config()).enabled);

    // A hand-edited limit on disk must keep the bundle and its slot, but
    // never play the master half of the calibration alone.
    let recovery = ConfigStore::new(dir.join("recovery.json"));
    let mut saved = service.config();
    saved.outputs.max_followers = 0;
    recovery.save(&saved).unwrap();
    let recovered = recovery.load().config;
    assert_eq!(recovered.outputs.max_followers, 0);
    assert!(!placed(&recovered).enabled);
    assert!(!recovered.calibration.as_ref().unwrap().enabled);
    assert!(in_patch(&recovered, SUB));
    saved.outputs.followers[0].enabled = false;
    assert_eq!(recovered.outputs.followers, saved.outputs.followers);

    // Off: the placed items go quiet, the stored parts stay as they
    // were, and status says so.
    let reply = value(Call::BundleEnable { on: false });
    assert_eq!(reply["enabled"], false);
    let cfg = service.config();
    let cal = cfg.calibration.as_ref().unwrap();
    assert!(!cal.enabled);
    assert!(cal.master.as_ref().unwrap().enabled);
    assert!(cal.followers[0].item.enabled);
    assert!(!placed(&cfg).enabled);
    // The sub's part keeps playing (muted instead): its chain never
    // drops the low-pass.
    assert!(in_patch(&cfg, SUB));
    assert!(crate::engine::follower::muted_by_calibration(&cfg, SUB));
    assert!(!service.status().calibration.unwrap().enabled);

    // A side B that keeps A's calibration is off with it.
    service
        .dispatch(Call::SetAb(Some(AbConfig::new(
            audivane_protocol::ipc::AbB::Patch(json!({"convolution": []})),
        ))))
        .unwrap();
    let cfg = service.config();
    let b = &cfg.ab.as_ref().unwrap().chain_b.convolution;
    assert!(b.iter().any(|c| c.calibration && !c.enabled), "{b:?}");

    // A convolution edit, a preset load and a whole config keep it off.
    service
        .dispatch(Call::SetConvolution(vec![conv("mine.wav")]))
        .unwrap();
    assert!(!placed(&service.config()).enabled);
    value(Call::LoadPreset {
        name: "Other".into(),
        part: Some(PresetPart::Convolution),
    });
    let cfg = service.config();
    assert_eq!(cfg.chain.convolution[0].name.as_deref(), Some("other.wav"));
    assert!(!placed(&cfg).enabled);
    let mut whole = cfg.clone();
    whole.chain.convolution = vec![conv("mine.wav")];
    service.dispatch(Call::SetConfig(whole)).unwrap();
    let cfg = service.config();
    assert!(!cfg.calibration.as_ref().unwrap().enabled);
    assert!(!placed(&cfg).enabled);
    assert!(in_patch(&cfg, SUB));

    // On: every placed item plays again.
    let reply = value(Call::BundleEnable { on: true });
    assert_eq!(reply["enabled"], true);
    let cfg = service.config();
    assert!(cfg.calibration.as_ref().unwrap().enabled);
    assert!(placed(&cfg).enabled);
    assert!(in_patch(&cfg, SUB));
    let b = &cfg.ab.as_ref().unwrap().chain_b.convolution;
    assert!(b.iter().filter(|c| c.calibration).all(|c| c.enabled));

    // A side B with its own bundle is not affected by A's switch.
    value(Call::BundleEnable { on: false });
    value(Call::BundleAb {
        path: Some(desk.clone()),
    });
    let cfg = service.config();
    assert!(!cfg.calibration.as_ref().unwrap().enabled);
    let b = &cfg.ab.as_ref().unwrap().chain_b.convolution;
    assert!(b.iter().find(|c| c.calibration).unwrap().enabled);

    // On again is held by the guards: a level raised while off (the
    // item is off, so the cap does not count it) is over the cap on.
    value(Call::BundleUnload);
    assert!(value(Call::BundleShow).is_null());
    value(Call::BundleLoad { path: desk });
    value(Call::BundleEnable { on: false });
    value(Call::BundleGain {
        device: None,
        gain_db: Some(13.0),
    });
    let err = service
        .dispatch(Call::BundleEnable { on: true })
        .unwrap_err();
    assert!(
        err.message.contains("nothing changed") && err.message.contains("cap"),
        "{}",
        err.message
    );
    let cfg = service.config();
    assert!(!cfg.calibration.as_ref().unwrap().enabled);
    assert_eq!(placed(&cfg).gain_db, 13.0);
    assert!(!placed(&cfg).enabled);

    service.flush_persist().unwrap();
    service.stop_persist();
    drop(service);
    std::fs::remove_dir_all(&dir).unwrap();
}
