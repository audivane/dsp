//! Convolution, binaural crossfeed, and calibration bundle reloads.

use super::harness::{BuilderProcHarness, eq_profile, temp_engine_dir, test_cfg, tone_at};
use crate::engine::*;
use audivane_protocol::ConvolutionConfig;
use audivane_protocol::ipc::{AbConfig, LevelMatch};
use std::path::{Path, PathBuf};

pub(in crate::engine) fn temp_ir_path(tag: &str) -> PathBuf {
    temp_engine_dir(tag).join("ir.wav")
}

fn write_test_ir(path: &Path) {
    let mut taps = [0.0; 64];
    taps[0] = 1.0;
    write_mono_ir(path, &taps);
}

fn write_mono_ir(path: &Path, taps: &[f32]) {
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: 48_000,
        bits_per_sample: 32,
        sample_format: hound::SampleFormat::Float,
    };
    let mut writer = hound::WavWriter::create(path, spec).unwrap();
    for &tap in taps {
        writer.write_sample(tap).unwrap();
    }
    writer.finalize().unwrap();
}

pub(in crate::engine) fn write_reload_test_ir(path: &Path, value: f32) {
    let mtime = std::fs::metadata(path)
        .and_then(|meta| meta.modified())
        .ok();
    write_mono_ir(path, &[value]);
    if let Some(mtime) = mtime {
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
    }
}

fn conv_cfg(path: &Path) -> ConvolutionConfig {
    ConvolutionConfig {
        name: None,
        enabled: true,
        ir_path: path.to_path_buf(),
        gain_db: 0.0,
        matrix: None,
        calibration: false,
        ir_lead: None,
    }
}

fn guarded_cfg(convs: Vec<ConvolutionConfig>) -> EngineConfig {
    let mut cfg = test_cfg();
    cfg.chain.limiter.mode = audivane_protocol::LimiterMode::AutoHeadroom;
    cfg.chain.convolution = convs;
    cfg
}

fn gained(path: &Path, gain_db: f64) -> ConvolutionConfig {
    ConvolutionConfig {
        gain_db,
        ..conv_cfg(path)
    }
}

/// Over the boost cap is refused (chain A, A/B side B, a matrix row
/// that sums its entries); under it passes.
#[test]
fn convolution_over_the_boost_cap_is_refused() {
    let ir = temp_ir_path("conv_cap");
    write_test_ir(&ir);
    let mut cache = IrCache::new();

    validate_engine_config(&guarded_cfg(vec![gained(&ir, 11.0)]), &mut cache, 48_000).unwrap();
    let err = validate_engine_config(&guarded_cfg(vec![gained(&ir, 13.0)]), &mut cache, 48_000)
        .unwrap_err();
    assert_eq!(err.code, RpcError::INVALID_PARAMS);
    assert!(
        err.message.contains("+13.0 dB on L") && err.message.contains("+12.0 dB cap"),
        "{err}"
    );
    // Two items in series add up.
    assert!(
        validate_engine_config(
            &guarded_cfg(vec![gained(&ir, 7.0), gained(&ir, 7.0)]),
            &mut cache,
            48_000
        )
        .is_err()
    );
    // The cap is a setting.
    let mut raised = guarded_cfg(vec![gained(&ir, 13.0)]);
    raised.convolution_safety.max_boost_db = 14.0;
    validate_engine_config(&raised, &mut cache, 48_000).unwrap();
    raised.convolution_safety.max_boost_db = 30.0;
    assert!(validate_engine_config(&raised, &mut cache, 48_000).is_err());

    // A/B side B over the cap: refused, naming side B.
    let mut ab = guarded_cfg(Vec::new());
    ab.ab = Some(AbConfig {
        level: LevelMatch::Off,
        headroom: Default::default(),
        ..AbConfig::chain(ChainConfig {
            convolution: vec![gained(&ir, 13.0)],
            ..ab.chain.clone()
        })
    });
    let err = validate_engine_config(&ab, &mut cache, 48_000).unwrap_err();
    assert!(err.message.starts_with("A/B side B:"), "{err}");
    if let Some(b) = ab.ab.as_mut() {
        b.chain_b.convolution = vec![gained(&ir, 6.0)];
    }
    validate_engine_config(&ab, &mut cache, 48_000).unwrap();

    // A matrix row sums its entries: +7 dB from each input into L is
    // +13 dB there, each entry alone under the cap.
    let entry = |input, output, gain_db| audivane_protocol::MatrixEntry {
        input,
        output,
        ir_path: ir.clone(),
        channel: None,
        gain_db,
        ir_digest: None,
    };
    let matrix = |entries| ConvolutionConfig {
        name: None,
        enabled: true,
        ir_path: Default::default(),
        gain_db: 0.0,
        matrix: Some(entries),
        calibration: false,
        ir_lead: None,
    };
    let over = matrix(vec![entry(0, 0, 7.0), entry(1, 0, 7.0), entry(1, 1, 0.0)]);
    let err = validate_engine_config(&guarded_cfg(vec![over]), &mut cache, 48_000).unwrap_err();
    assert!(err.message.contains("+13.0 dB on L"), "{err}");
    let under = matrix(vec![entry(0, 0, 5.0), entry(1, 0, 5.0), entry(1, 1, 0.0)]);
    validate_engine_config(&guarded_cfg(vec![under]), &mut cache, 48_000).unwrap();
}

fn expected_fallback_db() -> f64 {
    // -6 dBFS test sine through the -3 dB preamp, convolution disabled.
    -9.0
}

#[test]
fn failed_ratio_changing_rebuild_plays_fallback_chain_and_reports_error() {
    let ir_path = temp_ir_path("ratio_fallback");
    write_test_ir(&ir_path);

    let mut h = BuilderProcHarness::new(test_cfg());
    let mut cfg = test_cfg();
    cfg.chain.eq = Some(eq_profile(-3.0, 0.0));
    cfg.chain.convolution = vec![conv_cfg(&ir_path)];
    cfg.chain.upsampler = audivane_dsp_core::upsampling::resample::ManualConfig {
        target: RateTarget::Ratio(4),
        taps: 1024,
        ..Default::default()
    }
    .into_upsampler_config()
    .unwrap();
    // Apply at 44.1 kHz: the IR is validated and cached for 44.1 kHz.
    assert!(
        h.state
            .apply_config(&cfg, &h.mirror, EngineState::Ready, 44_100, None, None)
            .unwrap()
    );

    // The IR becomes unavailable before the ratio-changing reopen to 48 kHz x4.
    std::fs::remove_file(&ir_path).unwrap();

    let neg = h.negotiate(
        48_000,
        RateRatio::integer(4),
        SinkChoice::Dsp,
        SampleFormat::S32,
    );
    assert!(
        !neg.fatal,
        "a convolution failure must fall back to a ratio-valid chain"
    );
    let err = neg
        .error
        .clone()
        .expect("rebuild failure must be surfaced in status");
    assert!(err.contains("IR"), "unexpected error: {err}");
    assert!(
        h.mirror
            .chain_error()
            .is_some_and(|e| e.contains("fallback")),
        "status must report the degraded fallback chain"
    );

    // The fallback chain still satisfies the resume gate's ratio check, so
    // playback resumes instead of staying in `Switching` forever.
    let seq = neg
        .required_chain_seq
        .expect("fallback chain must be published for the resume gate");
    assert!(
        !audivane_io_core::driver::EngineAudioProcessor::is_chain_ready(
            &h.proc,
            SinkChoice::Dsp,
            RateRatio::integer(4),
            Some(seq)
        )
    );
    audivane_io_core::driver::EngineAudioProcessor::poll_updates(
        &mut h.proc,
        SinkChoice::Dsp,
        48_000,
        RateRatio::integer(4),
        false,
    );
    assert!(
        audivane_io_core::driver::EngineAudioProcessor::is_chain_ready(
            &h.proc,
            SinkChoice::Dsp,
            RateRatio::integer(4),
            Some(seq)
        )
    );

    // EQ survived the fallback; only convolution was disabled.
    let db = h.measure_1khz_peak_db(4);
    assert!(
        (db - expected_fallback_db()).abs() < 0.2,
        "expected {:.1} dBFS fallback, got {db:.3}",
        expected_fallback_db()
    );

    let _ = std::fs::remove_dir_all(ir_path.parent().unwrap());
}

#[test]
fn matrix_convolution_sums_inputs_into_one_output() {
    let ir1 = temp_ir_path("matrix_ir_1");
    let ir2 = temp_ir_path("matrix_ir_2");
    write_test_ir(&ir1);
    write_test_ir(&ir2);

    let mut h = BuilderProcHarness::new(test_cfg());
    let mut cfg = test_cfg();
    let entry = |input, path: &Path| audivane_protocol::MatrixEntry {
        input,
        output: 0,
        ir_path: path.to_path_buf(),
        channel: None,
        gain_db: -6.0,
        ir_digest: None,
    };
    cfg.chain.convolution = vec![ConvolutionConfig {
        name: Some("Sub".into()),
        enabled: true,
        ir_path: Default::default(),
        gain_db: 0.0,
        matrix: Some(vec![entry(0, &ir1), entry(1, &ir2)]),
        calibration: false,
        ir_lead: None,
    }];
    assert!(
        !h.state
            .apply_config(&cfg, &h.mirror, EngineState::Ready, 48_000, None, None)
            .unwrap()
    );
    audivane_io_core::driver::EngineAudioProcessor::poll_updates(
        &mut h.proc,
        SinkChoice::Dsp,
        48_000,
        RateRatio::integer(1),
        false,
    );
    // The same -6 dBFS sine on L and R, each through -6 dB, summed into
    // the left output: -6 dBFS (one input alone would read -12).
    let db = h.measure_1khz_peak_db(1);
    assert!(
        (db - (-6.0)).abs() < 0.2,
        "expected -6.0 dBFS from the matrix sum, got {db:.3}"
    );

    // An entry out of range is refused with the chain's channels named.
    let mut bad = cfg.clone();
    bad.chain.convolution[0].matrix.as_mut().unwrap()[1].input = 2;
    let err = h
        .state
        .apply_config(&bad, &h.mirror, EngineState::Ready, 48_000, None, None)
        .unwrap_err();
    assert!(err.message.contains("must be below 2"), "{}", err.message);

    let _ = std::fs::remove_dir_all(ir1.parent().unwrap());
    let _ = std::fs::remove_dir_all(ir2.parent().unwrap());
}

fn binaural_cfg(path: &str) -> EngineConfig {
    let mut cfg = test_cfg();
    cfg.chain.crossfeed = Some(audivane_protocol::CrossfeedConfig {
        enabled: true,
        mode: audivane_protocol::CrossfeedMode::Binaural,
        binaural_path: path.into(),
        ..Default::default()
    });
    cfg
}

const BINAURAL_FIXTURE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../brir/tests/fixtures/simple_free_field_hrir.sofa"
);

#[test]
fn builds_a_binaural_crossfeed_from_a_sofa_file() {
    let mut cache = IrCache::new();
    let cfg = binaural_cfg(BINAURAL_FIXTURE);
    let (_chain, _, has_effect) =
        build_active_chain(&cfg, &mut cache, 48_000, RateRatio::integer(1), AbSide::A).unwrap();
    assert!(has_effect);
    // The guards read the same file: the tiny synthetic set is far under
    // the boost cap.
    let safety = cfg.convolution_safety;
    // Warnings for the flat synthetic responses are expected (DC gain,
    // limiter off); the cap itself must not refuse the build.
    check_chain_conv(&cfg.chain, AbSide::A, &safety, &mut cache, 48_000)
        .expect("the binaural rows are under the cap");
}

#[test]
fn dsp_off_with_a_binaural_ab_side_still_estimates_its_gains() {
    let mut cache = IrCache::new();
    let mut cfg = binaural_cfg(BINAURAL_FIXTURE);
    cfg.dsp_enabled = false;
    cfg.ab = Some(audivane_protocol::ipc::AbConfig::chain(
        ChainConfig::neutral(),
    ));
    let (chain, _, effect) =
        build_active_chain(&cfg, &mut cache, 48_000, RateRatio::integer(1), AbSide::A).unwrap();
    assert!(matches!(chain, ActiveChain::Bypass));
    assert!(!effect);
}

#[test]
fn a_missing_binaural_file_fails_the_build() {
    let mut cache = IrCache::new();
    let cfg = binaural_cfg("/nonexistent/audivane-test.sofa");
    let err = match build_active_chain(&cfg, &mut cache, 48_000, RateRatio::integer(1), AbSide::A) {
        Err(e) => e,
        Ok(_) => panic!("a missing binaural file must fail the build"),
    };
    assert_eq!(err.code, RpcError::INVALID_PARAMS);
    assert!(err.message.contains("could not open"), "{}", err.message);
}

#[test]
fn the_binaural_mode_needs_a_file() {
    let cfg = audivane_protocol::CrossfeedConfig {
        enabled: true,
        mode: audivane_protocol::CrossfeedMode::Binaural,
        ..Default::default()
    };
    let err = crate::control::config::validate_crossfeed("chain.crossfeed", &cfg).unwrap_err();
    assert!(err.contains("binaural_path"), "{err}");
    // The stage itself refuses to run without a loaded set.
    let err =
        audivane_dsp_core::stereo::crossfeed::Crossfeed::try_new(&cfg, 48_000.0, 2).unwrap_err();
    assert!(
        matches!(
            err,
            audivane_dsp_core::stereo::crossfeed::CrossfeedError::Binaural(_)
        ),
        "{err:?}"
    );
}

#[test]
fn binaural_ear_trims_are_finite_and_bounded() {
    let mut cfg = binaural_cfg(BINAURAL_FIXTURE).chain.crossfeed.unwrap();
    let validate = |cfg: &audivane_protocol::CrossfeedConfig| {
        crate::control::config::validate_crossfeed("chain.crossfeed", cfg)
    };
    cfg.binaural_left_trim_db = -12.0;
    cfg.binaural_right_trim_db = 12.0;
    validate(&cfg).unwrap();
    for bad in [-12.1, 12.1, f64::NAN, f64::INFINITY] {
        cfg.binaural_left_trim_db = bad;
        assert!(
            validate(&cfg)
                .unwrap_err()
                .contains("binaural_left_trim_db")
        );
        cfg.binaural_left_trim_db = 0.0;
        cfg.binaural_right_trim_db = bad;
        assert!(
            validate(&cfg)
                .unwrap_err()
                .contains("binaural_right_trim_db")
        );
        cfg.binaural_right_trim_db = 0.0;
    }
}

fn row(peak_db: f64) -> audivane_dsp_core::convolution::safety::RowGain {
    audivane_dsp_core::convolution::safety::RowGain {
        output: 0,
        peak_db,
        low_db: -20.0,
        low_hz: 10.0,
    }
}

#[test]
fn a_measured_crossfeed_gets_its_own_boost_cap() {
    let safety = audivane_protocol::ipc::ConvolutionSafety::default();
    let chain = test_cfg().chain;
    let guard = |gains: &[audivane_dsp_core::convolution::safety::RowGain], cap| {
        conv_guard(&chain, AbSide::A, &safety, gains, "binaural crossfeed", cap)
    };
    // A measured set after the level rule (the public ones read +12.0 to
    // +17): over the room cap, under its own.
    let measured = [row(12.2)];
    let err = guard(&measured, ConvBoostCap::Room).unwrap_err();
    assert!(err.message.contains("max_boost_db"), "{}", err.message);
    assert!(guard(&measured, ConvBoostCap::Binaural).is_ok());
    // A DC or LF drift fault reads far higher and is still refused.
    let drift = [row(27.0)];
    let err = guard(&drift, ConvBoostCap::Binaural).unwrap_err();
    assert!(
        err.message.contains("binaural_max_boost_db"),
        "{}",
        err.message
    );
}

/// A synthetic measured set: the right ear `ear_gain_db` in level under
/// the left (each ear's two paths identical, so the balance is exact).
fn binaural_test_set(ear_gain_db: f64) -> audivane_dsp_core::stereo::binaural::BinauralSet {
    let response = |seed: u64, gain: f64| {
        let mut s = seed | 1;
        (0..64)
            .map(|i| {
                s ^= s << 13;
                s ^= s >> 7;
                s ^= s << 17;
                let x = ((s >> 11) as f64 / (1u64 << 53) as f64) - 0.5;
                x * gain * (-(i as f64) / 16.0).exp()
            })
            .collect()
    };
    let g = audivane_dsp_core::math::db::db_to_lin(ear_gain_db);
    let pos = |az: f64| audivane_dsp_core::stereo::binaural::BinauralPosition {
        azimuth_deg: az,
        elevation_deg: 0.0,
        requested_azimuth_deg: az,
        requested_elevation_deg: 0.0,
        distance_deg: 0.0,
        distance_m: 1.4,
    };
    audivane_dsp_core::stereo::binaural::BinauralSet {
        irs: [
            response(1, 1.0),
            response(1, g),
            response(1, 1.0),
            response(1, g),
        ],
        sample_rate: 48_000,
        left: pos(30.0),
        right: pos(-30.0),
        source: "test".into(),
        note: None,
    }
}

#[test]
fn a_measured_crossfeeds_ears_are_held_to_the_balance_limits() {
    let safety = audivane_protocol::ipc::ConvolutionSafety::default();
    let cfg = audivane_protocol::CrossfeedConfig {
        enabled: true,
        mode: audivane_protocol::CrossfeedMode::Binaural,
        ..Default::default()
    };
    let mut cache = IrCache::new();
    let chain = test_cfg().chain;
    let guard = |set: &audivane_dsp_core::stereo::binaural::BinauralSet, cache: &mut IrCache| {
        binaural_guard(&chain, AbSide::A, &safety, &cfg, set, 48_000, cache)
    };
    // 1 dB: nothing. 4: a warning. 12: refused.
    assert!(
        !guard(&binaural_test_set(-1.0), &mut cache)
            .unwrap()
            .iter()
            .any(|w| w.kind == audivane_protocol::ipc::ConvWarningKind::Balance)
    );
    let warnings = guard(&binaural_test_set(-4.0), &mut cache).unwrap();
    let balance = warnings
        .iter()
        .find(|w| w.kind == audivane_protocol::ipc::ConvWarningKind::Balance)
        .expect("a balance warning");
    assert!((balance.gain_db - 4.0).abs() < 0.1, "{}", balance.gain_db);
    assert!(balance.message.contains("ear"), "{}", balance.message);
    let cfg = audivane_protocol::CrossfeedConfig {
        binaural_right_trim_db: 12.0,
        ..cfg
    };
    let err = binaural_guard(
        &chain,
        AbSide::A,
        &safety,
        &cfg,
        &binaural_test_set(-12.0),
        48_000,
        &mut cache,
    )
    .unwrap_err();
    assert_eq!(err.code, RpcError::INVALID_PARAMS);
    assert!(err.message.contains("louder"), "{}", err.message);
}

#[test]
fn a_measured_crossfeeds_trim_counts_toward_the_width_off_guard() {
    let mut set = binaural_test_set(0.0);
    set.irs = [vec![1.0], vec![0.0], vec![0.0], vec![1.0]];
    let safety = audivane_protocol::ipc::ConvolutionSafety {
        binaural_max_boost_db: 3.0,
        ..Default::default()
    };
    let mut cfg = audivane_protocol::CrossfeedConfig {
        mode: audivane_protocol::CrossfeedMode::Binaural,
        width: 2.0,
        ..Default::default()
    };
    let chain = test_cfg().chain;
    let mut cache = IrCache::new();
    binaural_guard(&chain, AbSide::A, &safety, &cfg, &set, 48_000, &mut cache)
        .expect("the guard measures with width off");
    cfg.binaural_right_trim_db = 6.0;
    let err =
        binaural_guard(&chain, AbSide::A, &safety, &cfg, &set, 48_000, &mut cache).unwrap_err();
    assert_eq!(err.code, RpcError::INVALID_PARAMS);
    assert!(
        err.message.contains("binaural_max_boost_db"),
        "{}",
        err.message
    );
}

#[test]
fn reloading_a_follower_only_calibration_keeps_the_master_chain() {
    use audivane_protocol::harmonics_system;
    use audivane_protocol::ipc::{CalibrationConfig, CalibrationFollower};

    let ir = temp_ir_path("follower-only-room-ir");
    write_reload_test_ir(&ir, 0.5);
    let mut cfg = test_cfg();
    cfg.chain.harmonics = Some(harmonics_system("pp_triode_amp").unwrap().to_config());
    let calibration = CalibrationConfig {
        path: "/filters/room.json".into(),
        label: "Room".into(),
        design_rate_hz: 48_000,
        enabled: true,
        notes: None,
        master: None,
        master_manifest_gain_db: None,
        followers: vec![CalibrationFollower {
            device: "hw:CARD=USB,DEV=1".into(),
            manifest_device: None,
            item: ConvolutionConfig {
                name: None,
                enabled: true,
                ir_path: ir.clone(),
                gain_db: 0.0,
                matrix: None,
                calibration: true,
                ir_lead: None,
            },
            trim_ms: 0.0,
            manifest_gain_db: None,
            restore: Default::default(),
            removed: None,
            follow_on_rejoin: false,
        }],
    };
    let device = calibration.followers[0].device.clone();
    crate::control::calibration::install(&mut cfg, calibration.clone(), 0.0);
    let mut h = BuilderProcHarness::new(cfg.clone());
    h.state.followers.insert_idle(&device, &cfg, None);
    let negotiated = h.negotiate(48_000, RateRatio::ONE, SinkChoice::Dsp, SampleFormat::S32);
    assert!(negotiated.error.is_none(), "{negotiated:?}");
    assert!(!tone_at(&mut h, 48_000, SinkChoice::Dsp, RateRatio::ONE).silent);
    let swap = h.mirror.requested_swap_seq.load(Ordering::Acquire);

    crate::control::calibration::install(&mut cfg, calibration, 0.0);
    let applied = h
        .state
        .apply_config_at_landing(
            &cfg,
            &h.mirror,
            EngineState::Playing,
            48_000,
            Some(SinkChoice::Dsp),
            None,
            None,
            crate::api::ApplyKind::CalibrationReload,
        )
        .unwrap();
    assert!(!applied.force_reopen);
    assert_eq!(applied.master_generation, None);
    assert_eq!(
        h.mirror.requested_swap_seq.load(Ordering::Acquire),
        swap,
        "a follower-only reload must not replace the master chain"
    );
    assert!(!tone_at(&mut h, 48_000, SinkChoice::Dsp, RateRatio::ONE).silent);
    std::fs::remove_file(&ir).unwrap();
    std::fs::remove_dir(ir.parent().unwrap()).unwrap();
}

#[test]
fn reloading_the_same_calibration_path_replaces_the_audible_ir() {
    let ir = temp_ir_path("reload-room-ir");
    write_reload_test_ir(&ir, 0.5);

    let mut cfg = test_cfg();
    cfg.chain.convolution = vec![ConvolutionConfig {
        name: None,
        enabled: true,
        ir_path: ir.clone(),
        gain_db: 0.0,
        matrix: None,
        calibration: true,
        ir_lead: None,
    }];
    let mut h = BuilderProcHarness::new(cfg.clone());
    h.negotiate(48_000, RateRatio::ONE, SinkChoice::Dsp, SampleFormat::S32);
    let before = tone_at(&mut h, 48_000, SinkChoice::Dsp, RateRatio::ONE).peak_db;
    let old_gen = h.proc.active_generation();
    let reload = |h: &mut BuilderProcHarness| {
        h.state
            .apply_config_at_landing(
                &cfg,
                &h.mirror,
                EngineState::Playing,
                48_000,
                Some(SinkChoice::Dsp),
                None,
                None,
                crate::api::ApplyKind::CalibrationReload,
            )
            .unwrap()
    };
    assert_eq!(reload(&mut h).master_generation, None);

    write_reload_test_ir(&ir, 0.25);
    let applied = reload(&mut h);
    assert!(!applied.force_reopen);
    assert_eq!(
        applied.master_generation,
        Some(h.state.publication.config_generation())
    );
    // A second reload can reuse the accepted build even before it has landed.
    assert_eq!(reload(&mut h).master_generation, None);

    let after = tone_at(&mut h, 48_000, SinkChoice::Dsp, RateRatio::ONE).peak_db;
    std::fs::remove_file(&ir).unwrap();
    std::fs::remove_dir(ir.parent().unwrap()).unwrap();
    assert!(
        h.proc.active_generation() > old_gen,
        "the reloaded chain did not land"
    );
    assert_eq!(Some(h.proc.active_generation()), applied.master_generation);
    assert!(
        (after - before + 6.0206).abs() < 0.1,
        "{before} dBFS to {after} dBFS"
    );
}
