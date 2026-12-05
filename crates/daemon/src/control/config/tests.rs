//! Tests for the config modules.

use super::bypass::*;
use super::design_check::*;
use super::rates::*;
use super::store::*;
use super::upsampler::*;
use super::validate::*;
use super::*;

use audivane_protocol::ipc::{AbConfig, AppRule, SinkChoice};
use audivane_protocol::{
    DitherKind, EqProfile, OutputConfig, RateTarget, UpsamplerConfig, WindowKind,
};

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
fn the_owned_output_network_and_termination_are_validated() {
    use audivane_protocol::{HarmonicsOutputNetwork, LoadRef, OutputResonance};
    let mut graph = audivane_protocol::harmonics_system("class_d_amp")
        .unwrap()
        .to_config();
    let amp = crate::harmonics_test_wiring::amplifier(&mut graph);
    let network = amp
        .approximation
        .as_mut()
        .unwrap()
        .output_network
        .as_mut()
        .unwrap();
    *network = HarmonicsOutputNetwork {
        high: Some(OutputResonance {
            hz: 50_000.0,
            q: 50.0,
        }),
        ..network.clone()
    };
    assert!(
        validate_harmonics("harmonics", &graph)
            .unwrap_err()
            .contains("approximation.output_network.high.q")
    );
    crate::harmonics_test_wiring::amplifier(&mut graph)
        .approximation
        .as_mut()
        .unwrap()
        .output_network
        .as_mut()
        .unwrap()
        .high = None;
    crate::harmonics_test_wiring::load(&mut graph).impedance =
        LoadRef::Archetype { id: "nope".into() };
    graph.enabled = false;
    assert!(
        validate_harmonics("harmonics", &graph)
            .unwrap_err()
            .contains("nope")
    );
}

#[test]
fn a_flux_layer_that_follows_the_output_network_is_validated() {
    use audivane_protocol::{FluxOutputLink, HarmonicsLayer};
    let mut graph = audivane_protocol::harmonics_system("class_d_amp")
        .unwrap()
        .to_config();
    let mut core = audivane_protocol::harmonics_preset("output_transformer")
        .unwrap()
        .to_layer();
    let HarmonicsLayer::Flux(flux) = &mut core else {
        unreachable!()
    };
    flux.follow_output = Some(FluxOutputLink {
        power_ratio: 50.0,
        ..FluxOutputLink::default()
    });
    crate::harmonics_test_wiring::layers(&mut graph).push(core);
    assert!(
        validate_harmonics("harmonics", &graph)
            .unwrap_err()
            .contains("follow_output.power_ratio")
    );
}

fn valid() -> EngineConfig {
    EngineConfig {
        device: "hw:0,0".into(),
        ..EngineConfig::default()
    }
}

#[test]
fn round_trip_is_versioned_and_atomic() {
    let dir = temp_dir("roundtrip");
    let store = ConfigStore::new(dir.join("config.json"));
    let mut cfg = valid();
    cfg.quantum = 512;
    cfg.dsp_enabled = false;
    store.save(&cfg).unwrap();
    let text = fs::read_to_string(store.path()).unwrap();
    let value: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(value["version"], 1);
    assert_eq!(value["config"]["device"], "hw:0,0");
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
fn stored_harmonics_graph_round_trips() {
    let h = HarmonicsConfig::from_preset("triode").unwrap();
    let text = format!(
        r#"{{"device":"hw:1,2","chain":{{"harmonics":{}}}}}"#,
        serde_json::to_string(&h).unwrap()
    );
    let (cfg, _, migrated) = parse_migrating(&text).unwrap();
    assert!(!migrated);
    assert_eq!(cfg.chain.harmonics, Some(h));
}

#[test]
fn corrupt_file_is_backed_up() {
    let dir = temp_dir("corrupt");
    let path = dir.join("config.json");
    fs::write(&path, "{ this is not json").unwrap();
    let loaded = ConfigStore::new(&path).load();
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
    assert!(!loaded.config.device.is_empty());
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn invalid_values_are_reported_with_field_names() {
    let mut cfg = valid();
    cfg.device = "default".into();
    assert!(validate(&cfg).unwrap_err().contains("hw:"));
    cfg.device = "hw:0,0".into();

    cfg.quantum = 1000;
    assert!(validate(&cfg).unwrap_err().contains("quantum"));
    cfg.quantum = 1024;

    cfg.rate.allowed_rates = vec![44_100, 123_456];
    assert!(validate(&cfg).unwrap_err().contains("123456"));
    cfg.rate.allowed_rates = vec![44_100];
    assert!(validate(&cfg).unwrap_err().contains("default_rate"));
    cfg.rate = RatePolicy::default();

    let set_m = |cfg: &mut EngineConfig, m: &ManualConfig| {
        cfg.chain.upsampler = m.clone().into_upsampler_config().unwrap();
    };

    let mut m = ManualConfig {
        target: RateTarget::Ratio(4),
        ..Default::default()
    };
    m.taps = 0;
    set_m(&mut cfg, &m);
    assert!(validate(&cfg).unwrap_err().contains("taps"));
    m.taps = MAX_TAPS + 1;
    set_m(&mut cfg, &m);
    assert!(validate(&cfg).unwrap_err().contains("taps"));
    m.taps = 1024;

    m.cutoff = 1.5;
    set_m(&mut cfg, &m);
    assert!(validate(&cfg).unwrap_err().contains("cutoff"));

    cfg.chain.upsampler = UpsamplerConfig {
        target: RateTarget::Ratio(0),
        ..Default::default()
    };
    assert!(validate(&cfg).unwrap_err().contains("ratio"));
    cfg.chain.upsampler.target = RateTarget::MaxRate(1_000);
    assert!(validate(&cfg).unwrap_err().contains("max rate"));
    // Setting both preset and design is refused; unknown preset is refused.
    cfg.chain.upsampler = UpsamplerConfig {
        target: RateTarget::Ratio(4),
        preset: Some("flattop_long".into()),
        design: Some(StoredDesign::new(catalogue::recommended())),
    };
    assert!(validate(&cfg).unwrap_err().contains("not both"));
    cfg.chain.upsampler = UpsamplerConfig {
        target: RateTarget::Ratio(4),
        preset: Some("no_such_preset".into()),
        design: None,
    };
    assert!(
        validate(&cfg)
            .unwrap_err()
            .contains("unknown filter preset")
    );
    // `recommended` preset is accepted.
    cfg.chain.upsampler = UpsamplerConfig {
        target: RateTarget::MaxRate(768_000),
        preset: Some("recommended".into()),
        design: None,
    };
    assert!(validate(&cfg).is_ok());
    cfg.chain.upsampler = UpsamplerConfig::default();

    // Minimum phase is only designed for Kaiser beta 2..=20.
    let mut m = ManualConfig {
        target: RateTarget::Ratio(4),
        phase: FilterPhase::Minimum,
        kaiser_beta: 22.0,
        ..Default::default()
    };
    set_m(&mut cfg, &m);
    assert!(validate(&cfg).is_err());
    m.kaiser_beta = 1.0;
    set_m(&mut cfg, &m);
    assert!(validate(&cfg).is_err());
    m.kaiser_beta = 20.0;
    set_m(&mut cfg, &m);
    assert!(validate(&cfg).is_ok());
    m.kaiser_beta = 24.0;
    set_m(&mut cfg, &m);
    assert!(validate(&cfg).is_err());
    m.phase = FilterPhase::Linear;
    set_m(&mut cfg, &m);
    assert!(validate(&cfg).is_ok());
    cfg.chain.upsampler = UpsamplerConfig::default();

    // Every filter length the UI offers up to MAX_TAPS is accepted.
    for taps in [
        16_384, 32_768, 65_536, 131_072, 262_144, 524_288, 1_048_576, 2_097_152, 4_194_304,
    ] {
        let m = ManualConfig {
            target: RateTarget::Ratio(2),
            taps,
            ..Default::default()
        };
        set_m(&mut cfg, &m);
        assert!(validate(&cfg).is_ok(), "taps {taps}");
    }
    cfg.chain.upsampler = UpsamplerConfig::default();

    // Stop at Nyquist: designs outside the calibrated range are rejected.
    let mut m = ManualConfig {
        cutoff_mode: audivane_protocol::CutoffMode::NyquistStop,
        target: RateTarget::Ratio(16),
        kaiser_beta: 20.0,
        taps: 64,
        ..Default::default()
    };
    set_m(&mut cfg, &m);
    let err = validate(&cfg).unwrap_err();
    assert!(err.contains("only guaranteed from"), "{err}");
    m.taps = 16_384;
    set_m(&mut cfg, &m);
    assert!(validate(&cfg).is_ok());
    m.kaiser_beta = 25.0;
    set_m(&mut cfg, &m);
    assert!(validate(&cfg).unwrap_err().contains("beta"));
    m.kaiser_beta = 14.0;
    let min16 = audivane_dsp_core::resample::nyquist_stop_min_taps(16, 14.0).unwrap();
    m.target = RateTarget::MaxRate(768_000);
    assert_eq!(worst_case_ratio(m.target), 16);
    m.taps = min16 - 1;
    set_m(&mut cfg, &m);
    // x16 at 44.1/48 kHz is checked: the ladder skips it, and the
    // design plays at x8 there.
    validate(&cfg).unwrap();
    let mask = engine_buildable_rate_pairs(&cfg);
    assert!(!mask.allows(44_100, 705_600) && !mask.allows(48_000, 768_000));
    assert!(mask.allows(44_100, 352_800) && mask.allows(48_000, 384_000));
    m.taps = min16;
    set_m(&mut cfg, &m);
    assert!(validate(&cfg).is_ok());
    cfg.chain.upsampler = UpsamplerConfig::default();

    // Taps per input sample are checked at the largest ratio.
    let mut m = ManualConfig {
        target: RateTarget::MaxRate(768_000),
        taps_unit: audivane_protocol::TapsUnit::Input,
        taps: 65_535,
        ..Default::default()
    };
    set_m(&mut cfg, &m);
    assert!(validate(&cfg).is_ok());
    m.taps = MAX_TAPS / 16 + 1;
    set_m(&mut cfg, &m);
    assert!(validate(&cfg).is_err());
    cfg.chain.upsampler = UpsamplerConfig::default();

    // Band designs: edges, attenuation, and the length they need.
    let mut m = ManualConfig {
        target: RateTarget::Ratio(8),
        cutoff_mode: audivane_protocol::CutoffMode::Band,
        ..Default::default()
    };
    set_m(&mut cfg, &m);
    assert!(validate(&cfg).is_ok(), "default band spec");
    m.band.passband_end = 1.0;
    set_m(&mut cfg, &m);
    assert!(validate(&cfg).is_err());
    m.band.passband_end = 0.9;
    m.band.attenuation_db = 300.0;
    set_m(&mut cfg, &m);
    assert!(validate(&cfg).unwrap_err().contains("attenuation"));
    m.band.attenuation_db = 225.0;
    m.band.passband_end = 0.99999;
    set_m(&mut cfg, &m);
    assert!(validate(&cfg).is_err());
    m.band.passband_end = 0.9;
    // Minimum phase stops at 190 dB.
    m.phase = FilterPhase::Minimum;
    set_m(&mut cfg, &m);
    assert!(validate(&cfg).is_err());
    m.band.attenuation_db = 190.0;
    set_m(&mut cfg, &m);
    assert!(validate(&cfg).is_ok());
    cfg.chain.upsampler = UpsamplerConfig::default();

    // Intermediate phase: beta 2..=20, mix 0..=1, workspace bound.
    let mut m = ManualConfig {
        target: RateTarget::Ratio(8),
        phase: FilterPhase::Intermediate,
        ..Default::default()
    };
    set_m(&mut cfg, &m);
    assert!(validate(&cfg).is_ok());
    m.kaiser_beta = 22.0;
    set_m(&mut cfg, &m);
    assert!(validate(&cfg).is_err());
    m.kaiser_beta = 14.0;
    m.phase_mix = 1.5;
    set_m(&mut cfg, &m);
    assert!(validate(&cfg).unwrap_err().contains("mix"));
    m.phase_mix = 0.5;
    m.taps = MAX_TAPS / 4;
    set_m(&mut cfg, &m);
    assert!(validate(&cfg).is_ok());
    m.taps = MAX_TAPS / 4 + 1;
    set_m(&mut cfg, &m);
    assert!(validate(&cfg).is_err());
    // A reflected minimum phase longer than 2^21 taps is over the design workspace limit.
    {
        let mut m = ManualConfig {
            target: RateTarget::Ratio(2),
            phase: FilterPhase::Minimum,
            taps: 1 << 21,
            ..Default::default()
        };
        let mut cfg = cfg.clone();
        set_m(&mut cfg, &m);
        assert!(validate(&cfg).is_ok());
        m.taps = (1 << 21) + 1;
        set_m(&mut cfg, &m);
        let err = validate(&cfg).unwrap_err();
        assert!(err.contains("GB design limit"), "{err}");
    }
    cfg.chain.upsampler = UpsamplerConfig::default();

    // Keeping the original samples: linear phase, cutoff exactly 1.0.
    let mut m = ManualConfig {
        target: RateTarget::Ratio(8),
        preserve_samples: true,
        ..Default::default()
    };
    set_m(&mut cfg, &m);
    assert!(validate(&cfg).is_ok());
    m.cutoff = 0.95;
    set_m(&mut cfg, &m);
    assert!(validate(&cfg).unwrap_err().contains("preserve_samples"));
    m.cutoff = 1.0;
    m.phase = FilterPhase::Minimum;
    set_m(&mut cfg, &m);
    assert!(validate(&cfg).unwrap_err().contains("preserve_samples"));
    m.phase = FilterPhase::Linear;
    m.cutoff_mode = audivane_protocol::CutoffMode::NyquistStop;
    set_m(&mut cfg, &m);
    assert!(validate(&cfg).unwrap_err().contains("preserve_samples"));
    cfg.chain.upsampler = UpsamplerConfig::default();

    // Gaussian window: same rules, its own length for band designs and Stop at Nyquist.
    let mut m = ManualConfig {
        target: RateTarget::Ratio(8),
        window: WindowKind::Gaussian,
        ..Default::default()
    };
    set_m(&mut cfg, &m);
    assert!(validate(&cfg).is_ok());
    m.cutoff_mode = audivane_protocol::CutoffMode::NyquistStop;
    m.taps = 64;
    set_m(&mut cfg, &m);
    assert!(validate(&cfg).unwrap_err().contains("only guaranteed from"));
    m.taps = 65_536;
    set_m(&mut cfg, &m);
    assert!(validate(&cfg).is_ok());
    m.cutoff_mode = audivane_protocol::CutoffMode::Band;
    set_m(&mut cfg, &m);
    assert!(validate(&cfg).is_ok());
    cfg.chain.upsampler = UpsamplerConfig::default();

    // Tukey window: fraction mode and linear phase only, taper in (0, 1].
    let mut m = ManualConfig {
        target: RateTarget::Ratio(8),
        window: WindowKind::Tukey,
        preserve_samples: true,
        ..Default::default()
    };
    set_m(&mut cfg, &m);
    assert!(validate(&cfg).is_ok());
    m.taper = 0.0;
    set_m(&mut cfg, &m);
    assert!(validate(&cfg).unwrap_err().contains("taper"));
    m.taper = 1.0;
    set_m(&mut cfg, &m);
    assert!(validate(&cfg).is_ok());
    cfg.chain.upsampler = UpsamplerConfig::default();

    cfg.chain.output.bits = 8;
    assert!(validate(&cfg).unwrap_err().contains("output.bits"));
    cfg.chain.output = OutputConfig::default();

    cfg.chain.eq = Some(EqProfile {
        bands: vec![audivane_protocol::Band {
            kind: audivane_protocol::FilterType::Peaking,
            freq_hz: 0.0,
            gain_db: 1.0,
            q: 1.0,
            enabled: true,
        }],
        ..Default::default()
    });
    assert!(validate(&cfg).unwrap_err().contains("freq_hz"));
    cfg.chain.eq = Some(EqProfile {
        left: Some(audivane_protocol::ChannelEq {
            enabled: true,
            preamp_db: -200.0,
            bands: Vec::new(),
        }),
        ..Default::default()
    });
    assert!(validate(&cfg).unwrap_err().contains("eq.left.preamp_db"));
    cfg.chain.eq = Some(EqProfile {
        right: Some(audivane_protocol::ChannelEq {
            enabled: true,
            preamp_db: 100.0,
            bands: Vec::new(),
        }),
        ..Default::default()
    });
    assert!(validate(&cfg).unwrap_err().contains("eq.right.preamp_db"));
    cfg.chain.eq = None;

    cfg.chain.convolution = vec![audivane_protocol::ConvolutionConfig {
        name: None,
        enabled: true,
        ir_path: "/nonexistent/t5b.ir.wav".into(),
        gain_db: 0.0,
        matrix: None,
        calibration: false,
    }];
    assert!(validate(&cfg).unwrap_err().contains("ir_path"));
    cfg.chain.convolution.clear();

    cfg.routing = RoutingMode::Apps {
        rules: vec![AppRule {
            app: "  ".into(),
            sink: SinkChoice::Dsp,
        }],
    };
    assert!(validate(&cfg).unwrap_err().contains("rules[0]"));
    cfg.routing = RoutingMode::System;

    cfg.volume.volume_db = -121.0;
    assert!(validate(&cfg).unwrap_err().contains("volume.volume_db"));
    cfg.volume.volume_db = 0.5;
    assert!(validate(&cfg).unwrap_err().contains("volume.volume_db"));
    cfg.volume.volume_db = f64::NAN;
    assert!(validate(&cfg).unwrap_err().contains("volume.volume_db"));
    cfg.volume.volume_db = -12.0;

    cfg.volume.balance_db = -25.0;
    assert!(validate(&cfg).unwrap_err().contains("volume.balance_db"));
    cfg.volume.balance_db = 24.5;
    assert!(validate(&cfg).unwrap_err().contains("volume.balance_db"));
    cfg.volume.balance_db = f64::INFINITY;
    assert!(validate(&cfg).unwrap_err().contains("volume.balance_db"));
    cfg.volume.balance_db = -3.0;

    cfg.volume.max_volume_db = Some(1.0);
    assert!(validate(&cfg).unwrap_err().contains("volume.max_volume_db"));
    cfg.volume.max_volume_db = Some(f64::NAN);
    assert!(validate(&cfg).unwrap_err().contains("volume.max_volume_db"));
    cfg.volume.max_volume_db = Some(-20.0);
    cfg.volume.guard.max_rise_db_per_s = -1.0;
    assert!(validate(&cfg).unwrap_err().contains("max_rise_db_per_s"));
    cfg.volume.guard.max_rise_db_per_s = 3.0;
    cfg.volume.guard.stream_max_db = Some(-130.0);
    assert!(validate(&cfg).unwrap_err().contains("stream_max_db"));
    cfg.volume.guard.stream_max_db = Some(-10.0);
    assert!(validate(&cfg).is_ok());

    assert!(validate(&cfg).is_ok());
}

#[test]
fn ab_requires_matching_ratio_and_output() {
    let mut cfg = valid();
    cfg.chain.upsampler.target = RateTarget::MaxRate(768_000);
    cfg.ab = Some(AbConfig {
        level: LevelMatch::default(),
        headroom: Default::default(),
        ..AbConfig::chain(ChainConfig {
            upsampler: UpsamplerConfig {
                target: RateTarget::Ratio(4),
                ..UpsamplerConfig::default()
            },
            output: cfg.chain.output,
            limiter: cfg.chain.limiter.clone(),
            ..ChainConfig::neutral()
        })
    });
    assert!(validate(&cfg).unwrap_err().contains("ratio"));

    cfg.ab.as_mut().unwrap().chain_b.upsampler.target = RateTarget::MaxRate(768_000);
    // B's own bits and dither: an output compare.
    cfg.ab.as_mut().unwrap().chain_b.output.bits = 16;
    cfg.ab.as_mut().unwrap().chain_b.output.dither = DitherKind::Shaped;
    assert!(validate(&cfg).is_ok());

    cfg.ab.as_mut().unwrap().level = LevelMatch::Manual { offset_db: 80.0 };
    assert!(validate(&cfg).unwrap_err().contains("offset_db"));
    cfg.ab.as_mut().unwrap().level = LevelMatch::Manual { offset_db: -3.5 };
    assert!(validate(&cfg).is_ok());
    cfg.ab.as_mut().unwrap().headroom = AbHeadroom::Fixed { db: 13.0 };
    assert!(validate(&cfg).unwrap_err().contains("ab.headroom"));
    cfg.ab.as_mut().unwrap().headroom = AbHeadroom::Fixed { db: 3.0 };
    assert!(validate(&cfg).is_ok());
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
    let store = ConfigStore::new(dir.join("config.json"));
    let loaded = store.load();
    assert!(loaded.warning.is_none(), "{:?}", loaded.warning);
    assert!(!loaded.config.device.is_empty());
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn followers_are_validated() {
    use audivane_protocol::ipc::FollowerConfig;
    let mut cfg = valid();
    let f = |d: &str| FollowerConfig::new(d);
    cfg.outputs.followers = vec![f("hw:CARD=A,DEV=0"), f("hw:CARD=B,DEV=0")];
    validate(&cfg).unwrap();
    let refused_from = |base: &EngineConfig, edit: &dyn Fn(&mut EngineConfig), want: &str| {
        let mut c = base.clone();
        edit(&mut c);
        let e = validate(&c).unwrap_err();
        assert!(e.contains(want), "{e}");
    };
    refused_from(
        &cfg,
        &|c| {
            c.outputs
                .followers
                .extend([f("hw:CARD=C,DEV=0"), f("hw:CARD=D,DEV=0")]);
        },
        "at most 3",
    );
    refused_from(
        &cfg,
        &|c| c.outputs.followers[1].device = "hw:CARD=A,DEV=0".into(),
        "twice",
    );
    refused_from(
        &cfg,
        &|c| c.outputs.followers[0].device = "hw:0,0".into(),
        "main output",
    );
    refused_from(
        &cfg,
        &|c| c.outputs.followers[0].device = "default".into(),
        "`hw:`",
    );
    refused_from(&cfg, &|c| c.outputs.followers[0].trim_ms = 50.5, "trim_ms");
    refused_from(
        &cfg,
        &|c| c.outputs.followers[0].trim_ms = f64::NAN,
        "trim_ms",
    );
    refused_from(
        &cfg,
        &|c| c.outputs.followers[0].volume_db = 1.0,
        "volume_db",
    );
    // The speed cap while followers play, only when varispeed runs.
    cfg.varispeed.speed = 2.0;
    validate(&cfg).unwrap();
    refused_from(&cfg, &|c| c.varispeed.enabled = true, "at most 1.996");
    cfg.varispeed.enabled = true;
    cfg.varispeed.speed = FOLLOWED_MAX_SPEED;
    validate(&cfg).unwrap();
    cfg.outputs.followers.clear();
    cfg.varispeed.speed = 2.0;
    validate(&cfg).unwrap();
}

#[test]
fn validate_checks_varispeed_bounds_budget_and_allows_small_quanta() {
    let mut cfg = valid();
    cfg.varispeed.enabled = true;
    cfg.varispeed.speed = 0.5;
    cfg.varispeed.ramp_ms = 0.0;
    validate(&cfg).unwrap();

    cfg.varispeed.speed = 2.0;
    cfg.varispeed.ramp_ms = 10_000.0;
    validate(&cfg).unwrap();

    // Small quanta down to MIN_QUANTUM (32) stay allowed (the scheduler
    // caps the speed range instead of refusing the config); below
    // MIN_QUANTUM (e.g. 16) is rejected.
    for q in [32, 64, 128, 256] {
        cfg.quantum = q;
        validate(&cfg).unwrap();
    }
    cfg.quantum = 16;
    let err = validate(&cfg).unwrap_err();
    assert!(err.contains("between 32 and 8192"), "{err}");
    cfg.quantum = 1024;

    for bad_speed in [0.49, 2.01, 0.0, -1.0, f64::NAN, f64::INFINITY] {
        cfg.varispeed.speed = bad_speed;
        let err = validate(&cfg).unwrap_err();
        assert!(err.contains("varispeed.speed"), "{bad_speed}: {err}");
    }
    cfg.varispeed.speed = 1.0;

    for bad_ramp in [-1.0, 10_000.1, f64::NAN, f64::INFINITY] {
        cfg.varispeed.ramp_ms = bad_ramp;
        let err = validate(&cfg).unwrap_err();
        assert!(err.contains("varispeed.ramp_ms"), "{bad_ramp}: {err}");
    }
    cfg.varispeed.ramp_ms = 200.0;

    // Static budget: 768 → 705.6 kHz with 64 taps fits without varispeed,
    // is refused when varispeed is enabled, and passes with 16 taps.
    cfg.rate.allowed_rates = vec![768_000];
    cfg.rate.default_rate = 768_000;
    let per_in = |target, taps| {
        ManualConfig {
            target,
            taps,
            taps_unit: audivane_protocol::TapsUnit::Input,
            cutoff: 0.95,
            ..Default::default()
        }
        .into_upsampler_config()
        .unwrap()
    };
    cfg.chain.upsampler = per_in(RateTarget::Rate(705_600), 64);
    cfg.varispeed.enabled = false;
    validate(&cfg).unwrap();
    cfg.varispeed.enabled = true;
    let err = validate(&cfg).unwrap_err();
    assert!(err.contains("varispeed at 768000 Hz"), "{err}");
    cfg.chain.upsampler = per_in(RateTarget::Rate(705_600), 16);
    validate(&cfg).unwrap();

    // MaxRateAny(768_000): the nominal integer ratio at 768 kHz is 1:1,
    // but the driver's ladder includes decimating landings below 768 kHz
    // (720 kHz = 15/16, 705.6 kHz = 147/160) and at 705.6 kHz the
    // fractional 705.6 → 768 kHz landing (160/147). All must be priced at
    // admission.
    cfg.chain.upsampler = per_in(RateTarget::MaxRateAny(768_000), 64);
    cfg.rate.allowed_rates = vec![768_000];
    cfg.rate.default_rate = 768_000;
    cfg.varispeed.enabled = false;
    validate(&cfg).unwrap();
    cfg.varispeed.enabled = true;
    let err = validate(&cfg).unwrap_err();
    assert!(err.contains("varispeed at 768000 Hz"), "{err}");

    // Cap at 705.6 kHz so the highest decimating landing is 147/160.
    cfg.chain.upsampler.target = RateTarget::MaxRateAny(705_600);
    let err = validate(&cfg).unwrap_err();
    assert!(
        err.contains("varispeed at 768000 Hz") && err.contains("147/160"),
        "{err}"
    );

    // Fractional upsampling pair (705.6 → 768 kHz = 160/147) is priced too
    // (96 taps per input frame fits alone, but 674 M stage + 147 M chains
    // exceeds 800 M).
    cfg.chain.upsampler = per_in(RateTarget::MaxRateAny(768_000), 96);
    cfg.rate.allowed_rates = vec![705_600];
    cfg.rate.default_rate = 705_600;
    cfg.varispeed.enabled = false;
    validate(&cfg).unwrap();
    cfg.varispeed.enabled = true;
    let err = validate(&cfg).unwrap_err();
    assert!(
        err.contains("varispeed at 705600 Hz") && err.contains("160/147"),
        "{err}"
    );

    // A 16-tap chain fits both 768 → 705.6 and 705.6 → 768 kHz landings.
    cfg.chain.upsampler = ManualConfig {
        target: RateTarget::MaxRateAny(768_000),
        taps: 16,
        taps_unit: audivane_protocol::TapsUnit::Input,
        cutoff: 0.95,
        ..Default::default()
    }
    .into_upsampler_config()
    .unwrap();
    cfg.rate.allowed_rates = vec![705_600, 768_000];
    cfg.rate.default_rate = 768_000;
    validate(&cfg).unwrap();
}

#[test]
fn bypass_mask_covers_the_native_moves_and_follows_the_mode() {
    let cfg = EngineConfig::default();
    assert_eq!(
        cfg.rate.bypass_resampler,
        audivane_protocol::ipc::BypassResampler::Engine
    );
    let t = std::time::Instant::now();
    let mask = bypass_buildable_rate_pairs(&cfg);
    let first = t.elapsed();
    let t = std::time::Instant::now();
    assert_eq!(bypass_buildable_rate_pairs(&cfg), mask);
    let cached = t.elapsed();
    eprintln!("bypass mask: first {first:?}, cached {cached:?}");
    let mut built = Vec::new();
    let mut refused = Vec::new();
    for &i in ALLOWED_RATES {
        for &o in ALLOWED_RATES {
            if i != o {
                if mask.allows(i, o) {
                    built.push((i, o));
                } else {
                    refused.push((i, o));
                }
            }
        }
    }
    eprintln!("bypass mask refuses {refused:?}");
    // The moves PipeWire makes for DACs without the source's family.
    for (i, o) in [
        (44_100, 48_000),
        (88_200, 96_000),
        (176_400, 192_000),
        (48_000, 44_100),
        (96_000, 48_000),
        (192_000, 96_000),
        (44_100, 88_200),
    ] {
        assert!(mask.allows(i, o), "{i} -> {o}");
    }
    // Never to a rate outside the engine's graph rates.
    assert!(!mask.allows(44_100, 132_300));
    let pipewire = EngineConfig {
        rate: RatePolicy {
            bypass_resampler: audivane_protocol::ipc::BypassResampler::Pipewire,
            ..RatePolicy::default()
        },
        ..EngineConfig::default()
    };
    assert_eq!(
        bypass_buildable_rate_pairs(&pipewire),
        audivane_io_pw::RatePairMask::NONE
    );
}

/// An equiripple design of 1,279 taps over 0.9..1.0: too short at x16,
/// too deep at x4 and x2, fine at x8.
/// 1,279 fixed equiripple taps: too short at x16, builds at x8.
pub(crate) fn equiripple_1279(target: RateTarget) -> UpsamplerConfig {
    use audivane_protocol::design::{ArithmeticPath, OptimalMethod, Phase};
    let mut d = catalogue::recommended();
    if let FilterDesign::Kernel(k) = &mut d {
        k.shape = Shape::Optimal {
            method: OptimalMethod::Equiripple,
            length: Length::Fixed(1279),
            passband_end: 0.9,
            stopband_start: 1.0,
        };
        k.phase = Phase::Linear;
        k.numerics.path = ArithmeticPath::Fir;
    }
    UpsamplerConfig {
        target,
        preset: None,
        design: Some(StoredDesign::new(d)),
    }
}

fn at_rates(up: UpsamplerConfig, rates: &[u32]) -> EngineConfig {
    let mut cfg = valid();
    cfg.chain.upsampler = up;
    cfg.rate.allowed_rates = rates.to_vec();
    cfg.rate.default_rate = rates[0];
    cfg
}

/// Acceptance and the design check decide at the landings the ladder
/// picks: under a 768 kHz cap from 44.1 and 48 kHz, the ladder skips the
/// x16 rung the design does not build at and lands both at x8, where it
/// builds. Applied, with nothing falling back.
#[test]
fn a_design_that_builds_at_the_ladders_landings_is_applied() {
    let cfg = at_rates(
        equiripple_1279(RateTarget::MaxRate(768_000)),
        &[44_100, 48_000],
    );
    validate(&cfg).unwrap();
    let check = check_design(
        cfg.chain.upsampler.design.as_ref().unwrap(),
        None,
        None,
        &cfg,
        &cfg.chain.output,
        &audivane_dsp_core::cpu_bench::KernelRates::floor(),
        None,
    );
    assert!(check.errors.is_empty(), "{:?}", check.errors);
    assert!(check.advice.is_none(), "{:?}", check.advice);
    let mut landings: Vec<_> = check
        .plans
        .iter()
        .map(|p| (p.source_rate, p.ratio))
        .collect();
    landings.sort_unstable_by_key(|p| p.0);
    assert_eq!(
        landings,
        [
            (44_100, RateRatio::integer(8)),
            (48_000, RateRatio::integer(8))
        ]
    );
    // Where no rung builds (x16 fixed), refused in the same words.
    let x16 = at_rates(equiripple_1279(RateTarget::Ratio(16)), &[44_100, 48_000]);
    let err = validate(&x16).unwrap_err();
    assert!(
        err.starts_with("chain.upsampler.design.length: 1,279 taps is too short"),
        "{err}"
    );
}

/// Check the published rate mask against the actual prepare path with and
/// without A/B. The tasks sample every source rate and both pipeline counts.
#[cfg(feature = "qualification")]
#[test]
fn qualification_custom_designs_build_at_their_published_rate_pairs() {
    use audivane_dsp_core::design::{Named, prepare};
    let pairs: Vec<_> = published_rate_pairs().collect();
    // The rational prepare jobs share the current test CPU budget.
    use std::sync::atomic::{AtomicUsize, Ordering};
    let customs = mask_customs();
    let n = ALLOWED_RATES.len();
    let tasks: Vec<(usize, u32, bool)> = (0..customs.len())
        .flat_map(|d| {
            [
                (d, ALLOWED_RATES[(2 * d) % n], d % 2 == 0),
                (d, ALLOWED_RATES[(2 * d + 1) % n], d % 2 == 1),
            ]
        })
        .collect();
    let sources: std::collections::HashSet<u32> = tasks.iter().map(|t| t.1).collect();
    assert_eq!(sources.len(), n, "every source rate is sampled");
    let checks: usize = tasks
        .iter()
        .map(|&(_, i, _)| pairs.iter().filter(|p| p.0 == i).count())
        .sum();
    // One job per (task, output rate): a single pair can take most of a
    // second to prepare, so the jobs spread over every core.
    let jobs: Vec<(usize, u32, bool, u32)> = tasks
        .iter()
        .flat_map(|&(d, input, ab)| {
            pairs
                .iter()
                .filter(move |p| p.0 == input)
                .map(move |&(_, output)| (d, input, ab, output))
        })
        .collect();
    let masks: Vec<[_; 2]> = customs
        .iter()
        .map(|up| [false, true].map(|ab| buildable_rate_pairs(up, rational_pipelines(ab))))
        .collect();
    let designs: Vec<_> = customs
        .iter()
        .map(|up| Named::of(up).unwrap().design)
        .collect();
    let threads = std::env::var("AUDIVANE_CPUS")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or_else(|| std::thread::available_parallelism().map_or(4, |n| n.get()))
        .clamp(1, jobs.len());
    let (next, built, refused) = (
        AtomicUsize::new(0),
        AtomicUsize::new(0),
        AtomicUsize::new(0),
    );
    let failures = std::sync::Mutex::new(Vec::new());
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| {
                while let Some(&(d, i, ab, output)) = jobs.get(next.fetch_add(1, Ordering::Relaxed))
                {
                    if !masks[d][usize::from(ab)].allows(i, output) {
                        refused.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }
                    let pipelines = rational_pipelines(ab);
                    let r = RateRatio::from_rates(i, output);
                    match prepare(&designs[d], &design_context(i, r, pipelines)) {
                        Ok(_) => {
                            built.fetch_add(1, Ordering::Relaxed);
                        }
                        Err(e) => failures.lock().unwrap().push(format!(
                            "{:?} with {pipelines} pipelines: the mask allows \
                                 {i} -> {output}, prepare refuses: {e}",
                            customs[d]
                        )),
                    }
                }
            });
        }
    });
    let failures = failures.into_inner().unwrap();
    assert!(failures.is_empty(), "{failures:#?}");
    let (built, refused) = (built.into_inner(), refused.into_inner());
    assert_eq!(built + refused, checks);
    eprintln!("{built} allowed pairs build, {refused} not allowed");
    assert!(built > 100 && refused > 0, "{built} {refused}");
}

fn published_rate_pairs() -> impl Iterator<Item = (u32, u32)> {
    use audivane_io_pw::lifecycle::MASK_OUTPUT_RATES;
    ALLOWED_RATES
        .iter()
        .flat_map(|&i| MASK_OUTPUT_RATES.iter().map(move |&o| (i, o)))
        .filter(|&(i, o)| i != o)
}

#[test]
fn preset_rate_masks_match_feasibility_and_the_driver_term_limit() {
    let pairs: Vec<_> = published_rate_pairs().collect();
    // The presets' mask is their feasibility, within the driver's term
    // limit (the fingerprint tiers prepare every such pair).
    let term = audivane_io_pw::lifecycle::MAX_RATIONAL_TERM;
    for &p in audivane_protocol::FilterPreset::ALL {
        let up = UpsamplerConfig {
            preset: Some(p.name().to_string()),
            target: RateTarget::MaxRateAny(audivane_protocol::MAX_OUTPUT_RATE),
            ..UpsamplerConfig::default()
        };
        for pipelines in [rational_pipelines(false), rational_pipelines(true)] {
            let mask = buildable_rate_pairs(&up, pipelines);
            for &(input, output) in &pairs {
                let r = RateRatio::from_rates(input, output);
                let ok = r.up <= term
                    && r.down <= term
                    && design::feasibility(
                        &catalogue::design(p),
                        &design_context(input, r, pipelines),
                    )
                    .is_ok();
                assert_eq!(mask.allows(input, output), ok, "{p:?} {input} -> {output}");
            }
        }
    }
    // 44.1 kHz to 3.072 MHz is 10240/147: past the term limit, never
    // offered (halfband_tiny is feasible there, and its kernel fails
    // the gate's DC check).
    let tiny = audivane_dsp_core::resample::ManualConfig {
        preset: Some(audivane_protocol::FilterPreset::HalfbandTiny),
        target: RateTarget::MaxRateAny(audivane_protocol::MAX_OUTPUT_RATE),
        ..Default::default()
    }
    .into_upsampler_config()
    .unwrap();
    assert!(!buildable_rate_pairs(&tiny, rational_pipelines(false)).allows(44_100, 3_072_000));
}

/// Custom designs over the length rules, phases and windows the mask
/// sees, short enough to design at every pair.
#[cfg(feature = "qualification")]
fn mask_customs() -> Vec<UpsamplerConfig> {
    use audivane_protocol::{BandSpec, CutoffMode, TapsUnit, WindowKind};
    let custom = ManualConfig {
        preset: None,
        target: RateTarget::MaxRateAny(audivane_protocol::MAX_OUTPUT_RATE),
        taps: 24,
        taps_unit: TapsUnit::Input,
        kaiser_beta: 10.0,
        cutoff: 0.95,
        ..Default::default()
    };
    let band = BandSpec {
        passband_end: 0.8,
        passband_end_hz: None,
        stopband_start: 1.0,
        attenuation_db: 90.0,
    };
    let to_up = |m: ManualConfig| m.into_upsampler_config().unwrap();
    vec![
        to_up(custom.clone()),
        to_up(ManualConfig {
            taps: 255,
            taps_unit: TapsUnit::Output,
            ..custom.clone()
        }),
        to_up(ManualConfig {
            phase: FilterPhase::Minimum,
            ..custom.clone()
        }),
        to_up(ManualConfig {
            phase: FilterPhase::Intermediate,
            phase_mix: 0.5,
            ..custom.clone()
        }),
        to_up(ManualConfig {
            phase: FilterPhase::Intermediate,
            phase_mix: 1.0,
            ..custom.clone()
        }),
        to_up(ManualConfig {
            cutoff_mode: CutoffMode::NyquistStop,
            ..custom.clone()
        }),
        to_up(ManualConfig {
            cutoff_mode: CutoffMode::Band,
            band,
            ..custom.clone()
        }),
        to_up(ManualConfig {
            window: WindowKind::Tukey,
            cutoff: 1.0,
            ..custom.clone()
        }),
        // Two taps at x2: all zeros, never offered.
        to_up(ManualConfig {
            window: WindowKind::Tukey,
            cutoff: 1.0,
            taps: 2,
            taps_unit: TapsUnit::Output,
            ..custom.clone()
        }),
        to_up(ManualConfig {
            window: WindowKind::Gaussian,
            ..custom.clone()
        }),
    ]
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
                assert!(super::store::migrate_volume_modes(&mut root));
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

/// The output limiter always runs while processing does: `off` in chain A,
/// side B or a follower patch is stored as `limit`, with a note.
#[test]
fn the_output_limiter_cannot_be_turned_off() {
    use audivane_protocol::LimiterMode;
    let mut cfg = EngineConfig::default();
    cfg.chain.limiter.mode = LimiterMode::Off;
    let mut b = cfg.chain.clone();
    b.limiter.mode = LimiterMode::Off;
    cfg.ab = Some(AbConfig::chain(b));
    let mut f = audivane_protocol::ipc::FollowerConfig::new("hw:CARD=USB,DEV=0");
    f.chain_patch = Some(serde_json::json!({"limiter": {"mode": "off"}}));
    cfg.outputs.followers = vec![f];
    let note = normalize_config(&mut cfg).unwrap();
    assert!(note.contains("always runs"), "{note}");
    assert_eq!(cfg.chain.limiter.mode, LimiterMode::Limit);
    assert_eq!(cfg.ab.unwrap().chain_b.limiter.mode, LimiterMode::Limit);
    assert_eq!(
        cfg.outputs.followers[0].chain_patch.as_ref().unwrap()["limiter"]["mode"],
        "limit"
    );
}
