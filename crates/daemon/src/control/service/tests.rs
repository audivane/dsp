//! Tests for the control service and its modules.

use super::*;
use crate::api::EngineSnapshot;
use audivane_protocol::ipc::LevelMatch;
use audivane_protocol::ipc::{AbSide, EngineState, Meters};
use audivane_protocol::{ChainConfig, UpsamplerConfig};
use std::sync::atomic::{AtomicU64, Ordering};

struct MockEngine {
    config: Mutex<EngineConfig>,
    applies: AtomicU64,
    refreshes: AtomicU64,
    /// The volume as applied (`None`: not reported) and its generation.
    applied: Mutex<(Option<VolumeStatus>, u64)>,
    /// The A/B measurement epoch asked for, and hops waiting to be taken.
    measure: Mutex<(u32, Vec<(u64, audivane_dsp_core::ab_measure::AbHop)>)>,
    ab_pair: Mutex<(Option<u64>, Option<u64>)>,
    /// The graph rate `snapshot` reports instead of the config's.
    graph_rate: Mutex<Option<u32>>,
    /// `harmonics_live_suspend` calls.
    live_suspends: AtomicU64,
    /// The probe `snapshot` reports.
    caps: Mutex<Option<audivane_protocol::ipc::DeviceCapabilities>>,
}

impl MockEngine {}

impl Engine for MockEngine {
    fn harmonics_live_suspend(&self) {
        self.live_suspends.fetch_add(1, Ordering::Relaxed);
    }
    fn apply(&self, cfg: &EngineConfig) -> Result<(), EngineError> {
        *self.config.lock().unwrap() = cfg.clone();
        self.applies.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
    fn ab_select(&self, side: AbSide, _crossfade_ms: f64) -> Result<AbStatus, EngineError> {
        Ok(AbStatus {
            enabled: true,
            current: Some(side),
            offset_db: -3.0,
            error: None,
            ..Default::default()
        })
    }
    fn snapshot(&self) -> EngineSnapshot {
        let cfg = self.config.lock().unwrap().clone();
        EngineSnapshot {
            state: EngineState::Ready,
            device: cfg.device.clone(),
            error: None,
            format: None,
            graph_rate: self
                .graph_rate
                .lock()
                .unwrap()
                .unwrap_or(cfg.rate.default_rate),
            output_rate: 48_000,
            ratio: RateRatio::ONE,
            quantum: cfg.quantum,
            latency_ms: 0.0,
            filter_latency_ms: 0.0,
            fractional_bridges: [None; 2],
            conv_latency_ms: 0.0,
            xruns: 0,
            dsp_load: 0.0,
            dsp_active: false,
            active_sink: None,
            ab: None,
            load_calibration: [None, None],
            load_calibration_held_generation: None,
            volume: self.applied.lock().unwrap().0.clone(),
            dsp_node: None,
            direct_node: None,
            frames_out: 0,
            chain_generation: 0,
            chain_swap_seq: 0,
            gaps: Default::default(),
            device_caps: self.caps.lock().unwrap().clone(),
            effective_rates: Vec::new(),
            direct_rates: Vec::new(),
            playable_rates: Vec::new(),
            effective_default_rate: None,
            dither_bits: None,
            bypass_resampler: None,
            rt_load_max: 0.0,
            varispeed: None,
            waiting_for_device: false,
        }
    }
    fn meters(&self) -> Meters {
        Meters {
            peak_db: vec![-12.0, -12.0],
            rms_db: vec![-18.0, -18.0],
            clipped: 0,
            clipped_ch: vec![0, 0],
            circuit: None,
            input_peak_db: vec![-6.0, -6.0],
            chain_peak_db: Vec::new(),
            limiter: None,
            xruns: 0,
            dsp_load: 0.0,
        }
    }
    fn selftest(&self) -> Result<audivane_protocol::ipc::SelfTestResult, EngineError> {
        Ok(audivane_protocol::ipc::SelfTestResult {
            passed: true,
            frames: 1024,
            rate: 48_000,
            format: None,
            expected_hash: "0".into(),
            actual_hash: "0".into(),
            detail: "mock".into(),
        })
    }
    fn release_device(&self) -> Result<(), EngineError> {
        Ok(())
    }
    fn acquire_device(&self) -> Result<(), EngineError> {
        Ok(())
    }
    fn shutdown(&self) {}
    fn refresh_sink_volume(&self) {
        self.refreshes.fetch_add(1, Ordering::Relaxed);
    }
    fn volume_state(&self) -> (Option<VolumeStatus>, u64) {
        self.applied.lock().unwrap().clone()
    }
    fn ab_measure_pair(&self) -> (Option<u64>, Option<u64>) {
        *self.ab_pair.lock().unwrap()
    }

    fn set_ab_measure(&self, epoch: u32) {
        self.measure.lock().unwrap().0 = epoch;
    }
    fn take_ab_hops(&self, out: &mut Vec<(u64, audivane_dsp_core::ab_measure::AbHop)>) {
        out.append(&mut self.measure.lock().unwrap().1);
    }
}

impl MockEngine {}

fn service() -> (Arc<Service>, Arc<MockEngine>) {
    let engine = Arc::new(MockEngine {
        config: Mutex::new(EngineConfig {
            device: "hw:0,0".into(),
            ..EngineConfig::default()
        }),
        applies: AtomicU64::new(0),
        refreshes: AtomicU64::new(0),
        applied: Mutex::new((None, 0)),
        measure: Mutex::new((0, Vec::new())),
        ab_pair: Mutex::new((Some(0), Some(0))),
        graph_rate: Mutex::new(None),
        live_suspends: AtomicU64::new(0),
        caps: Mutex::new(None),
    });
    let svc = Service::new(
        Arc::clone(&engine) as Arc<dyn Engine>,
        engine.config.lock().unwrap().clone(),
        None,
        None,
        None,
        ShutdownFlag::new(),
    );
    (svc, engine)
}

#[test]
fn edits_are_validated_and_applied() {
    let (service, engine) = service();
    let err = service
        .dispatch(Call::SetUpsampler(
            audivane_dsp_core::resample::ManualConfig {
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
    service
        .dispatch(Call::SetDevice {
            device: "hw:1,0".into(),
            output_channels: None,
        })
        .unwrap();

    let cfg = service.config();
    assert_eq!(cfg.volume.max_volume_db, Some(-40.0));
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

    // `set_ab` ends it.
    ab_value(Call::AbBlind { enabled: true });
    let status = ab_value(config());
    assert_eq!((status.blind, status.current), (false, Some(AbSide::A)));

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

#[test]
fn harmonics_fit_worker_guards_the_source_and_installs_its_result() {
    assert_harmonics_fit_transaction(false);
}

#[cfg(feature = "qualification")]
#[test]
fn qualification_harmonics_fit_worker_returns_a_real_settled_fit() {
    assert_harmonics_fit_transaction(true);
}

fn assert_harmonics_fit_transaction(run_fitter: bool) {
    use audivane_protocol::ipc::HarmonicsFitStatus;
    use audivane_protocol::{HarmonicsDeviceKind, LoadRef, harmonics_system};

    let (service, engine) = service();
    let mut wiring = harmonics_system("tube_output_stage").unwrap().to_config();
    let device_id = "line_stage";
    crate::harmonics_test_wiring::load(&mut wiring).impedance = LoadRef::Resistor { ohm: 75_000.0 };
    let previous = wiring.clone();
    service
        .dispatch(Call::SetHarmonics(Some(previous.clone())))
        .unwrap();

    let reply = |call| -> serde_json::Value {
        let Dispatch::Value(value) = service.dispatch(call).unwrap() else {
            unreachable!()
        };
        value
    };
    let sources = reply(Call::HarmonicsFitSources {
        config: previous.clone(),
    });
    let start = || {
        reply(Call::HarmonicsFitStart {
            config: previous.clone(),
            device_id: device_id.into(),
        })
        .as_str()
        .unwrap()
        .to_string()
    };
    let cancelled = start();
    assert_eq!(
        reply(Call::HarmonicsFitCancel {
            job: cancelled.clone(),
        }),
        serde_json::Value::Null
    );
    let superseded = start();
    let job = start();
    for old in [cancelled, superseded] {
        let status = reply(Call::HarmonicsFitPoll { job: old.clone() });
        assert!(matches!(
            serde_json::from_value::<HarmonicsFitStatus>(status).unwrap(),
            HarmonicsFitStatus::Failed { message } if message.contains("cancelled")
        ));
        assert_eq!(
            service
                .dispatch(Call::HarmonicsFitApply { job: old })
                .unwrap_err()
                .code,
            RpcError::BAD_STATE
        );
    }

    if !run_fitter {
        let mut completed = previous
            .devices
            .iter()
            .find_map(|device| match &device.kind {
                HarmonicsDeviceKind::Amplifier(amp) if device.id == device_id => {
                    amp.approximation.clone()
                }
                _ => None,
            })
            .expect("stock line-stage approximation");
        completed.circuit_fit.as_mut().unwrap().source_hash =
            sources[device_id].as_str().unwrap().to_string();
        service.complete_harmonics_fit_for_test(&job, completed);
    }

    crate::harmonics_test_wiring::load(&mut wiring).impedance = LoadRef::Resistor { ohm: 47_000.0 };
    service
        .dispatch(Call::SetHarmonics(Some(wiring.clone())))
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let fitted = loop {
        let status = reply(Call::HarmonicsFitPoll { job: job.clone() });
        match serde_json::from_value::<HarmonicsFitStatus>(status).unwrap() {
            HarmonicsFitStatus::Complete {
                approximation,
                residuals,
            } => {
                assert!(residuals.response_db.is_finite());
                break *approximation;
            }
            HarmonicsFitStatus::Failed { message } => panic!("{message}"),
            HarmonicsFitStatus::Running { .. } => {
                assert!(std::time::Instant::now() < deadline, "fit worker timed out");
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        }
    };
    let calibration = fitted.circuit_fit.as_ref().unwrap();
    assert_eq!(
        calibration.source_hash,
        sources[device_id].as_str().unwrap()
    );
    assert!(calibration.accuracy.as_ref().unwrap().settled);
    let rejected = service
        .dispatch(Call::HarmonicsFitApply { job: job.clone() })
        .unwrap_err();
    assert_eq!(rejected.code, RpcError::BAD_STATE);
    assert_eq!(service.config().chain.harmonics, Some(wiring));

    service
        .dispatch(Call::SetHarmonics(Some(previous.clone())))
        .unwrap();
    assert_eq!(
        reply(Call::HarmonicsFitApply { job }),
        serde_json::Value::Null
    );
    let applied = engine
        .config
        .lock()
        .unwrap()
        .chain
        .harmonics
        .clone()
        .unwrap();
    let mut expected = previous;
    let HarmonicsDeviceKind::Amplifier(amp) = &mut expected
        .devices
        .iter_mut()
        .find(|device| device.id == device_id)
        .unwrap()
        .kind
    else {
        unreachable!()
    };
    amp.approximation = Some(fitted);
    assert_eq!(applied, expected);
}

#[test]
fn a_measured_match_waits_for_and_only_accepts_the_requested_pair() {
    use audivane_dsp_core::ab_measure::AbHop;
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
