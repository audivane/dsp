use super::*;
use audivane_protocol::ipc::LevelMatch;
use audivane_protocol::{ChainConfig, UpsamplerConfig};

#[test]
fn edits_are_validated_and_applied() {
    let (service, engine) = service();
    let err = service
        .dispatch(Call::SetUpsampler(
            audivane_dsp_core::upsampling::resample::ManualConfig {
                taps: 0,
                ..Default::default()
            }
            .into_upsampler_config()
            .unwrap(),
        ))
        .unwrap_err();
    assert_eq!(err.code, RpcError::INVALID_PARAMS);
    assert!(err.message.contains("taps"));
    assert_eq!(engine.applies.load(Ordering::Relaxed), 0);

    service
        .dispatch(Call::SetUpsampler(UpsamplerConfig {
            target: audivane_protocol::RateTarget::Ratio(4),
            ..UpsamplerConfig::default()
        }))
        .unwrap();
    assert_eq!(engine.applies.load(Ordering::Relaxed), 1);
    assert_eq!(
        service.config().chain.upsampler.target,
        audivane_protocol::RateTarget::Ratio(4)
    );

    service
        .dispatch(Call::SetDspEnabled { enabled: false })
        .unwrap();
    assert!(!service.config().dsp_enabled);
    assert!(!engine.config.lock().unwrap().dsp_enabled);
}

/// The app's former whole-config edits each have a targeted setter that
/// writes only its own field: a setting another client changed in the
/// meantime (the CLI's `max_volume_db`, say) is never written back from a
/// stale copy.
#[test]
fn targeted_setters_leave_the_rest_of_the_config_alone() {
    use audivane_protocol::SampleFormat;
    let (service, engine) = service();
    // The app's copy, read before another client's edit.
    let stale = service.config();
    let mut cli = service.config();
    cli.volume.max_volume_db = Some(-40.0);
    service.dispatch(Call::SetConfig(cli)).unwrap();

    let mut output = stale.chain.output;
    output.bits = 16;
    service.dispatch(Call::SetOutput(output)).unwrap();
    let mut rate = stale.rate.clone();
    rate.default_rate = 44_100;
    service.dispatch(Call::SetRate(rate.clone())).unwrap();
    let formats = vec![SampleFormat::S24, SampleFormat::S32];
    service.dispatch(Call::SetFormats(formats.clone())).unwrap();
    assert!(!stale.outputs.keep_dac_awake);
    service
        .dispatch(Call::SetKeepDacAwake { enabled: true })
        .unwrap();
    service
        .dispatch(Call::SetDevice {
            device: "hw:1,0".into(),
            output_channels: None,
        })
        .unwrap();

    let cfg = service.config();
    assert_eq!(cfg.volume.max_volume_db, Some(-40.0));
    assert!(cfg.outputs.keep_dac_awake);
    assert_eq!(cfg.chain.output, output);
    assert_eq!(cfg.rate, rate);
    assert_eq!(cfg.formats, formats);
    assert_eq!(cfg.device, "hw:1,0");
    assert_eq!(*engine.config.lock().unwrap(), cfg);
    // Validated like any edit.
    let err = service.dispatch(Call::SetFormats(Vec::new())).unwrap_err();
    assert_eq!(err.code, RpcError::INVALID_PARAMS);
    assert_eq!(service.config().formats, formats);
}

/// Discovery selects a device only while none is set: one the user picked
/// between discovery's check and its edit stays.
#[test]
fn discovery_does_not_replace_a_device_the_user_picked() {
    let (service, engine) = service();
    // A device is set: nothing changes.
    assert!(!service.adopt_device_if_empty("x".into()).unwrap());
    assert_eq!(service.config().device, "hw:0,0");
    let empty = Service::new(
        Arc::clone(&engine) as Arc<dyn Engine>,
        EngineConfig {
            device: String::new(),
            ..EngineConfig::default()
        },
        None,
        None,
        None,
        ShutdownFlag::new(),
    );
    // Discovery saw no device and probed one; the user picks another first.
    empty
        .dispatch(Call::SetDevice {
            device: "hw:CARD=USB,DEV=0".into(),
            output_channels: None,
        })
        .unwrap();
    assert!(!empty.adopt_device_if_empty("hw:9,0".into()).unwrap());
    assert_eq!(empty.config().device, "hw:CARD=USB,DEV=0");
    assert_eq!(engine.config.lock().unwrap().device, "hw:CARD=USB,DEV=0");

    let fresh = Service::new(
        Arc::clone(&engine) as Arc<dyn Engine>,
        EngineConfig {
            device: String::new(),
            ..EngineConfig::default()
        },
        None,
        None,
        None,
        ShutdownFlag::new(),
    );
    assert!(fresh.adopt_device_if_empty("hw:9,0".into()).unwrap());
    assert_eq!(fresh.config().device, "hw:9,0");
    assert_eq!(engine.config.lock().unwrap().device, "hw:9,0");
}

/// `ab_blind` hides the side from every reply and from status, refuses
/// a level measurement, and ends on `{enabled: false}`, `set_ab` or A/B
/// off.
#[test]
fn ab_blind_masks_the_side() {
    let (service, engine) = service();
    let ab_value = |call| match service.dispatch(call).unwrap() {
        Dispatch::Value(value) => serde_json::from_value::<AbStatus>(value).unwrap(),
        other => panic!("unexpected {other:?}"),
    };
    let err = service
        .dispatch(Call::AbBlind { enabled: true })
        .unwrap_err();
    assert_eq!(err.code, RpcError::INVALID_PARAMS, "no A/B yet");
    let config = || {
        Call::SetAb(Some(AbConfig {
            level: LevelMatch::Manual { offset_db: -2.0 },
            headroom: Default::default(),
            ..AbConfig::chain(ChainConfig::neutral())
        }))
    };
    ab_value(config());

    let status = ab_value(Call::AbBlind { enabled: true });
    assert!(status.blind);
    assert_eq!(status.current, None);
    // The live view forgets everything at the mask (and again at its
    // end), so nothing from the run carries over.
    assert_eq!(engine.live_suspends.load(Ordering::Relaxed), 1);
    let status = ab_value(Call::AbSelect {
        side: AbSide::B,
        crossfade_ms: 10.0,
    });
    assert_eq!((status.blind, status.current), (true, None));
    assert_eq!(status.offset_db, -2.0, "the level still shows");
    let ab = service.status().ab.expect("A/B on");
    assert_eq!((ab.blind, ab.current), (true, None));
    let err = service
        .dispatch(Call::AbMeasure {
            max_seconds: None,
            cancel: false,
            accept: false,
        })
        .unwrap_err();
    assert_eq!(err.code, RpcError::BAD_STATE);
    assert!(err.message.contains("blind"));

    // The harmonics live view hides too (it would give the side away).
    match service.dispatch(Call::HarmonicsLive).unwrap() {
        Dispatch::Value(v) => assert_eq!(v["state"], "hidden"),
        other => panic!("unexpected {other:?}"),
    }
    // So does the volume's clip tick (the selected side's amp).
    *engine.applied.lock().unwrap() = (
        Some(VolumeStatus {
            amp_clip_db: Some(-7.0),
            ..VolumeStatus::from_config(&Default::default())
        }),
        1,
    );
    let volume = service.status().volume.unwrap();
    assert_eq!(volume.amp_clip_db, None);

    let status = ab_value(Call::AbBlind { enabled: false });
    assert_eq!((status.blind, status.current), (false, Some(AbSide::B)));
    assert_eq!(service.status().volume.unwrap().amp_clip_db, Some(-7.0));
    assert_eq!(engine.live_suspends.load(Ordering::Relaxed), 2);

    // `set_ab` ends the mask but keeps the selected side.
    ab_value(Call::AbBlind { enabled: true });
    let status = ab_value(config());
    assert_eq!((status.blind, status.current), (false, Some(AbSide::B)));

    // A/B off ends it, and it does not come back with A/B.
    ab_value(Call::AbBlind { enabled: true });
    service.dispatch(Call::SetAb(None)).unwrap();
    assert!(!service.ab_blind.load(Ordering::Relaxed));
    let status = ab_value(config());
    assert!(!status.blind);
}

#[test]
fn import_apo_writes_an_eq_preset_with_the_file_preamp() {
    let dir = std::env::temp_dir().join(format!(
        "avdsp-svc-apo-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .subsec_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let store = Arc::new(ConfigStore::new(dir.join("config.json")));
    let config = EngineConfig {
        device: "hw:0,0".into(),
        ..EngineConfig::default()
    };
    let engine = Arc::new(MockEngine {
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
    });
    let service = Service::new(
        Arc::clone(&engine) as Arc<dyn Engine>,
        config,
        Some(Arc::clone(&store)),
        None,
        None,
        ShutdownFlag::new(),
    );
    service
        .dispatch(Call::ImportApo {
            name: "HP".into(),
            text: "Preamp: -6 dB\nFilter 1: ON PK Fc 1000 Hz Gain 5 dB Q 1\n".into(),
        })
        .unwrap();
    let root = PresetStore::alongside(&store);
    assert!(root.load("HP").is_err(), "not a global preset");
    let preset = root.scoped(Some(PresetPart::Eq)).load("HP").unwrap();
    assert_eq!(preset.part, Some(PresetPart::Eq));
    assert_eq!(preset.chain.eq.as_ref().unwrap().preamp_db, -6.0);

    service.flush_persist().unwrap();
    service.stop_persist();
    drop(service);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A config that sets a ceiling below its own volume stores the
/// ceiling, so nothing (status, the sinks, a later mode) sees the
/// louder level.
#[test]
fn set_config_never_stores_a_volume_above_the_ceiling() {
    let (service, engine) = service();
    let mut cfg = service.config();
    cfg.volume.volume_db = -2.0;
    cfg.volume.max_volume_db = Some(-10.0);
    service.dispatch(Call::SetConfig(cfg)).unwrap();
    assert_eq!(service.config().volume.volume_db, -10.0);
    assert_eq!(engine.config.lock().unwrap().volume.volume_db, -10.0);
    assert_eq!(service.status().volume.unwrap().volume_db, -10.0);

    // Lowering the ceiling later through an edit clamps as well.
    service
        .edit(|cfg| cfg.volume.max_volume_db = Some(-20.0))
        .unwrap();
    assert_eq!(service.config().volume.volume_db, -20.0);
    // set_config ignores the incoming level (out of range included);
    // set_volume still rejects one out of range.
    let mut cfg = service.config();
    cfg.volume.volume_db = 40.0;
    service.dispatch(Call::SetConfig(cfg)).unwrap();
    assert_eq!(service.config().volume.volume_db, -20.0);
    assert!(
        service
            .dispatch(Call::SetVolume {
                volume_db: 40.0,
                balance_db: 0.0,
                muted: false,
            })
            .is_err()
    );
}

fn follow(service: &Service, edit: impl FnOnce(&mut VolumeConfig)) {
    let mut cfg = service.config();
    cfg.volume.sink_volume = SinkVolumePolicy::Follow;
    edit(&mut cfg.volume);
    // The level is set by `set_volume` only; the settings by `set_config`.
    service
        .dispatch(Call::SetVolume {
            volume_db: cfg.volume.volume_db,
            balance_db: cfg.volume.balance_db,
            muted: cfg.volume.muted,
        })
        .unwrap();
    service.dispatch(Call::SetConfig(cfg)).unwrap();
}

fn sink_request(volume_db: Option<f64>, muted: Option<bool>) -> SinkVolumeRequest {
    SinkVolumeRequest {
        sink: SinkChoice::Dsp,
        volume_db,
        balance_db: volume_db.map(|_| 0.0),
        muted,
    }
}

#[test]
fn followed_sink_volume_drives_the_config_through_the_ceiling() {
    let (service, engine) = service();
    follow(&service, |v| v.max_volume_db = Some(-6.0));
    service.on_sink_volume(sink_request(Some(-20.0), None));
    assert_eq!(service.config().volume.volume_db, -20.0);
    service.on_sink_volume(sink_request(None, Some(true)));
    assert!(service.config().volume.muted);
    assert_eq!(service.config().volume.volume_db, -20.0);

    // +10 dB from the desktop: capped at the ceiling, and logged.
    let refreshes = engine.refreshes.load(Ordering::Relaxed);
    service.on_sink_volume(sink_request(Some(10.6), None));
    assert_eq!(service.config().volume.volume_db, -6.0);
    assert!(engine.refreshes.load(Ordering::Relaxed) == refreshes);
    let status = service.status().volume.unwrap();
    assert_eq!(status.blocked, 1);
    let last = status.last_blocked.unwrap();
    assert_eq!(last.reason, BlockReason::Capped);
    assert_eq!(last.applied_db, -6.0);
    assert_eq!(
        last.source,
        VolumeSource::Sink {
            sink: SinkChoice::Dsp
        }
    );

    // Our own set_volume above the ceiling is capped as well.
    let reply = service
        .dispatch(Call::SetVolume {
            volume_db: -1.0,
            balance_db: 0.0,
            muted: false,
        })
        .unwrap();
    assert!(matches!(reply, Dispatch::Value(_)));
    assert_eq!(service.config().volume.volume_db, -6.0);
    assert_eq!(service.status().volume.unwrap().blocked, 2);
    // The other volume fields survive set_volume.
    assert_eq!(
        service.config().volume.sink_volume,
        SinkVolumePolicy::Follow
    );
    assert_eq!(service.config().volume.max_volume_db, Some(-6.0));
}

#[cfg(not(windows))]
#[test]
fn direct_sink_volume_is_refused_and_its_mute_is_the_engine_mute() {
    let (service, _engine) = service();
    follow(&service, |v| v.volume_db = -12.0);
    service.on_sink_volume(SinkVolumeRequest {
        sink: SinkChoice::Direct,
        volume_db: Some(-6.0),
        balance_db: Some(0.0),
        muted: Some(true),
    });
    let cfg = service.config();
    assert_eq!(cfg.volume.volume_db, -12.0);
    assert!(cfg.volume.muted);
    let last = service.status().volume.unwrap().last_blocked.unwrap();
    assert_eq!(last.reason, BlockReason::DirectBitPerfect);
}

#[cfg(windows)]
#[test]
fn direct_sink_volume_follows_the_ceiling_and_guard_and_shares_mute() {
    let (service, engine) = service();
    follow(&service, |v| {
        v.volume_db = -12.0;
        v.max_volume_db = Some(-6.0);
    });
    service.on_sink_volume(SinkVolumeRequest {
        sink: SinkChoice::Direct,
        volume_db: Some(0.0),
        balance_db: None,
        muted: Some(true),
    });
    let cfg = service.config();
    assert_eq!(cfg.volume.volume_db, -6.0);
    assert!(cfg.volume.muted);
    let last = service.status().volume.unwrap().last_blocked.unwrap();
    assert_eq!(last.reason, BlockReason::Capped);
    assert_eq!(
        last.source,
        VolumeSource::Sink {
            sink: SinkChoice::Direct
        }
    );

    follow(&service, |v| v.guard.mode = GuardMode::Lock);
    service.on_sink_volume(SinkVolumeRequest {
        sink: SinkChoice::Direct,
        volume_db: Some(-20.0),
        balance_db: None,
        muted: Some(false),
    });
    let cfg = service.config();
    assert_eq!(cfg.volume.volume_db, -6.0);
    assert!(!cfg.volume.muted);
    assert_eq!(engine.config.lock().unwrap().volume, cfg.volume);
    let last = service.status().volume.unwrap().last_blocked.unwrap();
    assert_eq!(last.reason, BlockReason::Locked);
}

#[test]
fn a_measured_match_waits_for_and_only_accepts_the_requested_pair() {
    use audivane_dsp_core::level::ab_measure::AbHop;
    use audivane_protocol::ipc::{AbConfig, LevelMatch};
    let (service, engine) = service();
    service
        .set_ab(Some(AbConfig::chain(ChainConfig::neutral())))
        .unwrap();
    *engine.ab_pair.lock().unwrap() = (Some(2), Some(1));
    service.ab_measure(None, false, false).unwrap();
    assert_eq!(
        engine.measure.lock().unwrap().0,
        0,
        "metered the outgoing pair"
    );
    assert_eq!(
        service.ab_measure(None, false, true).unwrap_err().code,
        RpcError::BAD_STATE
    );

    // The new pair has installed but is still in a fade.
    *engine.ab_pair.lock().unwrap() = (Some(2), None);
    service.ab_measure_step();
    assert_eq!(engine.measure.lock().unwrap().0, 0);
    *engine.ab_pair.lock().unwrap() = (Some(2), Some(2));
    service.ab_measure_step();

    let feed = |seq, offset: f64| {
        let mut state = engine.measure.lock().unwrap();
        let epoch = state.0;
        assert_ne!(epoch, 0);
        for _ in 0..8 {
            state.1.push((
                seq,
                AbHop {
                    epoch,
                    a: 0.005,
                    b: 0.005 * 10f64.powf(-offset / 10.0),
                    limited: false,
                },
            ));
        }
    };
    feed(1, 17.7);
    assert_eq!(
        service.ab_measure(None, false, true).unwrap_err().code,
        RpcError::BAD_STATE
    );
    feed(2, -2.0);
    service.ab_measure(None, false, true).unwrap();
    assert!(matches!(service.config().ab.unwrap().level,
        LevelMatch::Measured { offset_db, .. } if (offset_db + 2.0).abs() < 0.01));
}
