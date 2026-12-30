//! Exercise the profile RPC, persistence, admission and the real render path.

use super::harness::{BuilderProcHarness, temp_engine_dir, test_cfg, tone_at};
use crate::control::{Service, ShutdownFlag, config, cpu_budget};
use crate::engine::*;
use audivane_dsp_core::coupled_fit::MAX_PROFILE_BYTES;
use audivane_dsp_core::upsampling::cpu_bench::KernelRates;
use audivane_io_core::driver::EngineAudioProcessor;
use audivane_protocol::ipc::{AbCalibration, AbConfig, Call, CpuStage};
use audivane_protocol::{CrossfeedConfig, CrossfeedMode, SpeakerConfig};
use serde_json::json;
use std::fs;

fn config_at(dir: &std::path::Path) -> EngineConfig {
    let mut cfg = test_cfg();
    cfg.rate.follow_source = false;
    cfg.rate.allowed_rates = vec![48_000];
    cfg.chain.speaker = Some(SpeakerConfig {
        enabled: true,
        path: dir.join("fit.json").to_string_lossy().into_owned(),
        drive_db: 0.0,
        trim_db: 0.0,
        woofer_db: 0.0,
        tweeter_db: 0.0,
        compensated: false,
    });
    cfg
}

fn write_fit(cfg: &EngineConfig, compensated: bool) {
    let mut ir = vec![0; 16_512];
    ir[128] = 1;
    let mode = json!({
        "gain":[1,0],"feedback":[0,0],
        "inputs":[[1,0],[0,0],[0,0]],
        "outputs":[[1,0],[0,0],[0,0],[0,0],[0,0]]
    });
    let mut pair = mode.clone();
    pair["gain"] = json!([0, 0]);
    pair["feedback"] = json!([0.95, 0.1]);
    let mut profile = json!({
        "version":"coupled-fit-1","rate":48000,"peak":0.5,
        "fir":{"woofer":ir,"tweeter":ir,"volts":ir},
        "weights":{"woofer":vec![0;19]},
        "modes":[mode,pair],"feed":[0,1,0]
    });
    if compensated {
        profile["destination"] = json!("neutral-roomcal");
        profile["room"] = json!({"woofer":[[1],[1]],"tweeter":[[1],[1]]});
    }
    fs::write(
        &cfg.chain.speaker.as_ref().unwrap().path,
        profile.to_string(),
    )
    .unwrap();
}

#[test]
fn speaker_rpc_resolves_persists_rechecks_and_clears() {
    let dir = temp_engine_dir("speaker_rpc");
    let mut cfg = config_at(&dir);
    write_fit(&cfg, true);
    let requested = cfg.chain.speaker.take().unwrap();
    let store = Arc::new(config::ConfigStore::new(dir.join("config.json")));
    let svc = Service::new(
        Arc::new(waiting::WaitingEngine::new(cfg.clone(), "offline".into())),
        cfg,
        Some(store.clone()),
        None,
        None,
        ShutdownFlag::new(),
    );
    svc.dispatch(Call::SetSpeaker(Some(requested.clone())))
        .unwrap();
    svc.flush_persist().unwrap();
    let saved = svc.config();
    assert!(saved.chain.speaker.as_ref().unwrap().compensated);
    assert_eq!(store.load().config.chain.speaker, saved.chain.speaker);

    let mut forged = saved.clone();
    forged.chain.speaker = Some(requested.clone());
    let err = svc.dispatch(Call::SetConfig(forged)).unwrap_err();
    assert!(err.message.contains("destination"), "{err:?}");
    let mut single = requested.clone();
    single.tweeter_db = -3.;
    let err = svc.dispatch(Call::SetSpeaker(Some(single))).unwrap_err();
    assert!(err.message.contains("tweeter"), "{err:?}");
    let mut bad = requested;
    bad.trim_db = 1.0;
    assert!(svc.dispatch(Call::SetSpeaker(Some(bad))).is_err());
    assert_eq!(svc.config(), saved);

    write_fit(&saved, false);
    let mut changed = saved.chain.speaker.clone().unwrap();
    changed.woofer_db = -6.0;
    assert!(svc.dispatch(Call::SetSpeaker(Some(changed))).is_err());
    assert!(svc.dispatch(Call::SetPitch(Default::default())).is_err());
    svc.dispatch(Call::SetSpeaker(saved.chain.speaker.clone()))
        .unwrap();
    assert!(!svc.config().chain.speaker.unwrap().compensated);
    fs::remove_file(dir.join("fit.json")).unwrap();
    let mut disabled = svc.config().chain.speaker.unwrap();
    disabled.enabled = false;
    svc.dispatch(Call::SetSpeaker(Some(disabled))).unwrap();
    assert!(!svc.config().chain.speaker.unwrap().enabled);
    svc.dispatch(Call::SetSpeaker(None)).unwrap();
    svc.flush_persist().unwrap();
    assert!(store.load().config.chain.speaker.is_none());
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn speaker_b_gain_edits_recheck_the_same_file_without_changing_destination() {
    let dir = temp_engine_dir("speaker_b_gains");
    let mut cfg = config_at(&dir);
    write_fit(&cfg, true);
    let mut b = cfg.chain.clone();
    cfg.chain.speaker = None;
    let svc = Service::new(
        Arc::new(waiting::WaitingEngine::new(cfg.clone(), "offline".into())),
        cfg,
        None,
        None,
        None,
        ShutdownFlag::new(),
    );
    let set = |chain| svc.dispatch(Call::SetAb(Some(AbConfig::chain(chain))));
    set(b.clone()).unwrap();
    b.speaker.as_mut().unwrap().woofer_db = -6.;
    set(b.clone()).unwrap();
    let saved = svc.config();
    let speaker = saved.ab.as_ref().unwrap().chain_b.speaker.as_ref().unwrap();
    assert!(speaker.compensated);
    assert_eq!(speaker.woofer_db, -6.);
    let mut replacement = saved.clone();
    replacement.chain = b.clone();
    write_fit(&replacement, false);
    b.speaker.as_mut().unwrap().woofer_db = -12.;
    let err = set(b).unwrap_err();
    assert!(err.message.contains("destination"), "{err:?}");
    assert_eq!(svc.config(), saved);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn speaker_rejects_malformed_nonregular_and_oversized_profiles() {
    let dir = temp_engine_dir("speaker_files");
    let mut s = config_at(&dir).chain.speaker.unwrap();
    fs::create_dir(&s.path).unwrap();
    assert!(speaker::resolve(&mut s).is_err());
    fs::remove_dir(&s.path).unwrap();
    fs::write(&s.path, b"{}").unwrap();
    assert!(speaker::resolve(&mut s).is_err());
    fs::File::create(&s.path)
        .unwrap()
        .set_len(MAX_PROFILE_BYTES as u64 + 1)
        .unwrap();
    assert!(
        speaker::resolve(&mut s)
            .unwrap_err()
            .contains("regular file")
    );
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn speaker_rechecks_conflicts_on_later_edits() {
    let dir = temp_engine_dir("speaker_edits");
    let mut cfg = config_at(&dir);
    write_fit(&cfg, true);
    cfg.chain.speaker.as_mut().unwrap().compensated = true;
    cfg.calibration = Some(
        serde_json::from_value(json!({
            "label":"room", "path":"room.json", "design_rate_hz":48000, "enabled":false
        }))
        .unwrap(),
    );
    let svc = Service::new_with_uploads(
        Arc::new(waiting::WaitingEngine::new(cfg.clone(), "offline".into())),
        cfg.clone(),
        None,
        None,
        None,
        ShutdownFlag::new(),
        dir.join("uploads"),
    );
    let err = svc.dispatch(Call::BundleEnable { on: true }).unwrap_err();
    assert!(err.message.contains("Roomcal"), "{err:?}");
    assert!(!svc.config().calibration.unwrap().enabled);
    fs::write(dir.join("ir.wav"), b"unused").unwrap();
    let cf = CrossfeedConfig {
        enabled: true,
        mode: CrossfeedMode::Binaural,
        binaural_path: dir.join("ir.wav"),
        ..Default::default()
    };
    let err = svc.dispatch(Call::SetCrossfeed(Some(cf))).unwrap_err();
    assert!(err.message.contains("binaural"), "{err:?}");
    assert!(svc.config().chain.crossfeed.is_none());
    assert!(config::validate_against_device(&cfg, Some(&super::harness::dac(&[44_100]))).is_err());
    let mut mixed = cfg.clone();
    mixed.chain.upsampler.target = RateTarget::Ratio(2);
    config::validate_against_device(&mixed, Some(&super::harness::dac(&[96_000]))).unwrap();
    mixed = cfg.clone();
    mixed.rate.follow_source = true;
    mixed.rate.allowed_rates.push(44_100);
    assert!(config::validate(&mixed).unwrap_err().contains("48 kHz"));
    mixed = cfg.clone();
    mixed
        .outputs
        .followers
        .push(serde_json::from_value(json!({"device":"hw:USB"})).unwrap());
    assert!(config::validate(&mixed).unwrap_err().contains("followers"));
    mixed = cfg.clone();
    mixed.ab = Some(AbConfig::chain(cfg.chain.clone()));
    config::validate(&mixed).unwrap();
    mixed.chain.speaker = None;
    config::validate(&mixed).unwrap();
    mixed.calibration.as_mut().unwrap().enabled = true;
    assert!(config::validate(&mixed).unwrap_err().contains("Roomcal"));
    mixed.ab.as_mut().unwrap().calibration_b = Some(AbCalibration::default());
    config::validate(&mixed).unwrap();
    mixed.calibration.as_mut().unwrap().enabled = false;
    mixed
        .ab
        .as_mut()
        .unwrap()
        .calibration_b
        .as_mut()
        .unwrap()
        .master = Some(audivane_protocol::ConvolutionConfig {
        enabled: true,
        calibration: true,
        ir_path: dir.join("ir.wav"),
        name: None,
        gain_db: 0.0,
        matrix: None,
        ir_lead: None,
    });
    assert!(config::validate(&mixed).unwrap_err().contains("Roomcal"));
    mixed.ab.as_mut().unwrap().calibration_b = None;
    mixed.chain.crossfeed = Some(CrossfeedConfig {
        enabled: true,
        mode: CrossfeedMode::Binaural,
        binaural_path: dir.join("ir.wav"),
        ..Default::default()
    });
    config::validate(&mixed).unwrap();
    mixed.ab.as_mut().unwrap().chain_b.crossfeed = mixed.chain.crossfeed.take();
    assert!(config::validate(&mixed).unwrap_err().contains("binaural"));
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn speaker_prices_both_channels_and_rejects_excess_work() {
    let cfg = config_at(std::path::Path::new("."));
    let mut bypass = cfg.clone();
    bypass.chain.speaker.as_mut().unwrap().enabled = false;
    let mut rates = KernelRates::floor();
    let work = cpu_budget::worst_case(&rates, &cfg, None).unwrap().unwrap();
    assert_eq!(work.dominant_stage.unwrap().0, CpuStage::RoomCorrection);
    assert!(
        work.binding_load() > 0.0 && work.binding_load() <= cpu_budget::RT_BUDGET,
        "{work:?}"
    );
    assert_eq!(
        cpu_budget::worst_case(&rates, &bypass, None)
            .unwrap()
            .unwrap()
            .binding_load(),
        0.0
    );
    rates.dot.iter_mut().for_each(|(_, rate)| *rate /= 100.0);
    assert_eq!(work.load_conv, work.load_speaker);
    let err = cpu_budget::admit(&rates, &bypass, &cfg, None, None).unwrap_err();
    assert!(err.contains("Speaker Lab"), "{err}");
    let mut changed = cfg.clone();
    changed.quantum *= 2;
    assert!(cpu_budget::admit(&rates, &cfg, &changed, None, None).is_err());
}

#[test]
fn speaker_renders_at_48k_and_reports_latency_bypass_and_faults() {
    let dir = temp_engine_dir("speaker_render");
    let cfg = config_at(&dir);
    write_fit(&cfg, false);
    let mut h = BuilderProcHarness::new(cfg.clone());
    let dsp = SinkChoice::Dsp;
    let direct = SinkChoice::Direct;
    let ratio = RateRatio::ONE;
    let landing = h.negotiate(48_000, ratio, dsp, SampleFormat::S32);
    assert!(landing.error.is_none(), "{:?}", landing.error);
    let t = tone_at(&mut h, 48_000, dsp, ratio);
    assert!((t.peak_db + 12.0206).abs() < 0.05, "{}", t.peak_db);
    assert_eq!(h.proc.latency_out_frames(dsp), 128);
    assert_eq!(h.proc.latency_out_frames(direct), 0);
    let input = [f32::NAN; 128];
    let mut out = [0; 128];
    h.proc
        .process_block(dsp, &input, &input, &mut out, 2, ratio, 48_000, 40 * 1024);
    assert!(
        h.proc
            .meters()
            .speaker_fault()
            .unwrap()
            .contains("nonfinite input")
    );
    assert!(out.iter().all(|&x| x == 0));
    let t = tone_at(&mut h, 48_000, direct, ratio);
    assert!((t.peak_db + 6.0).abs() < 0.05);
    assert!(h.proc.meters().speaker_fault().is_none());
    h.proc.reset_dsp_state();
    assert!(!tone_at(&mut h, 48_000, dsp, ratio).silent);
    assert!(h.proc.meters().speaker_fault().is_none());
    let wrong = h.negotiate(44_100, ratio, dsp, SampleFormat::S32);
    assert!(wrong.fatal && wrong.error.unwrap().contains("48 kHz"));
    let mut off = cfg;
    off.dsp_enabled = false;
    fs::remove_dir_all(dir).unwrap();
    validate_engine_config(&off, &mut IrCache::new(), 48_000).unwrap();
    assert!(matches!(
        build_active_chain(&off, &mut IrCache::new(), 48_000, ratio, AbSide::A)
            .unwrap()
            .0,
        ActiveChain::Bypass
    ));
}

#[test]
fn speaker_reload_replaces_same_path_and_direct_defers_warm_build() {
    let dir = temp_engine_dir("speaker_reload");
    let mut cfg = config_at(&dir);
    write_fit(&cfg, false);
    let mut h = BuilderProcHarness::new(cfg.clone());
    let dsp = SinkChoice::Dsp;
    let direct = SinkChoice::Direct;
    let ratio = RateRatio::ONE;
    let n = h.negotiate(48_000, ratio, dsp, SampleFormat::S32);
    assert!(n.error.is_none(), "{:?}", n.error);
    let before = tone_at(&mut h, 48_000, dsp, ratio);
    let path = dir.join("fit.json");
    let data = fs::read_to_string(&path).unwrap();
    fs::write(&path, data.replace("\"peak\":0.5", "\"peak\":0.1")).unwrap();
    let applied = h
        .state
        .apply_config_at_landing(
            &cfg,
            &h.mirror,
            EngineState::Playing,
            48_000,
            Some(dsp),
            None,
            None,
            ApplyKind::SpeakerReload,
        )
        .unwrap();
    assert!(applied.master_generation.is_some());
    let after = tone_at(&mut h, 48_000, dsp, ratio);
    assert!(
        (before.peak_db - after.peak_db - 13.9794).abs() < 0.05,
        "{}",
        after.peak_db
    );
    let n = h.negotiate(44_100, ratio, direct, SampleFormat::S32);
    assert!(n.error.is_none());
    cfg.chain.speaker.as_mut().unwrap().trim_db = -6.0;
    assert!(
        !h.state
            .apply_config(
                &cfg,
                &h.mirror,
                EngineState::Playing,
                44_100,
                Some(direct),
                None
            )
            .unwrap()
    );
    assert!((tone_at(&mut h, 44_100, direct, ratio).peak_db + 6.0).abs() < 0.05);
    let n = h.negotiate(48_000, ratio, dsp, SampleFormat::S32);
    assert!(n.error.is_none());
    assert!((tone_at(&mut h, 48_000, dsp, ratio).peak_db + 32.0).abs() < 0.05);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn speaker_never_falls_back_to_uncorrected_playback() {
    let dir = temp_engine_dir("speaker_room");
    let mut cfg = config_at(&dir);
    write_fit(&cfg, false);
    cfg.chain
        .convolution
        .push(audivane_protocol::ConvolutionConfig {
            enabled: true,
            calibration: true,
            ir_path: dir.join("missing.wav"),
            name: None,
            gain_db: 0.0,
            matrix: None,
            ir_lead: None,
        });
    let mut h = BuilderProcHarness::new(cfg);
    let n = h.negotiate(48_000, RateRatio::ONE, SinkChoice::Dsp, SampleFormat::S32);
    assert!(n.fatal && n.error.unwrap().contains("room correction"));
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn speaker_pair_consumes_independent_fits_and_checks_b_on_deferred_builds() {
    let dir = temp_engine_dir("speaker_pair");
    let mut cfg = config_at(&dir);
    write_fit(&cfg, false);
    cfg.ab = Some(AbConfig::chain(cfg.chain.clone()));
    let mut cache = IrCache::new();
    validate_engine_config(&cfg, &mut cache, 48_000).unwrap();
    assert!(cache.speakers.iter().all(Option::is_some));
    let mut invalid = cfg.clone();
    invalid
        .ab
        .as_mut()
        .unwrap()
        .chain_b
        .speaker
        .as_mut()
        .unwrap()
        .tweeter_db = 1.;
    let err = validate_engine_config(&invalid, &mut cache, 48_000).unwrap_err();
    assert!(err.message.contains("tweeter"), "{err:?}");
    // The conservative CPU floor admits one fit. Exercise the pair on a
    // simulated faster machine, with the same prices for each side.
    let mut rates = KernelRates::floor();
    let cost = cpu_budget::worst_case(&rates, &cfg, None).unwrap().unwrap();
    assert!(cost.binding_load() > cpu_budget::RT_BUDGET);
    for (_, speed) in rates.dot.iter_mut().chain(&mut rates.spectral) {
        *speed *= 4.0;
    }
    for (_, time) in &mut rates.fft {
        *time /= 4.0;
    }
    chain_build::TEST_KERNEL_RATES.set(Some(rates));
    let (pair, _, _) =
        build_active_chain(&cfg, &mut cache, 48_000, RateRatio::ONE, AbSide::B).unwrap();
    assert!(cache.speakers.iter().all(Option::is_none));
    cfg.chain.speaker = None;
    let (b, _, _) =
        build_active_chain(&cfg, &mut cache, 48_000, RateRatio::ONE, AbSide::B).unwrap();
    assert!(b.swap_load() > 0.0);
    chain_build::TEST_KERNEL_RATES.set(None);
    assert_eq!(pair.swap_load(), 2.0 * b.swap_load());
    let mut h = BuilderProcHarness::new(cfg.clone());
    h.state.ab_side = AbSide::B;
    let dsp = SinkChoice::Dsp;
    let ratio = RateRatio::ONE;
    let n = h.negotiate(48_000, ratio, dsp, SampleFormat::S32);
    assert!(n.error.is_none(), "{:?}", n.error);
    assert!(!tone_at(&mut h, 48_000, dsp, ratio).silent);
    assert_eq!(h.proc.latency_out_frames(dsp), 128);
    let input = [f32::NAN; 128];
    h.proc.process_block(
        dsp,
        &input,
        &input,
        &mut [0; 128],
        2,
        ratio,
        48_000,
        40 * 1024,
    );
    assert!(h.proc.meters().speaker_fault().is_some());
    let wrong = h.negotiate(44_100, ratio, dsp, SampleFormat::S32);
    assert!(wrong.fatal && wrong.error.unwrap().contains("48 kHz"));
    let direct = h.negotiate(44_100, ratio, SinkChoice::Direct, SampleFormat::S32);
    assert!(direct.error.is_none());
    fs::remove_file(dir.join("fit.json")).unwrap();
    assert!(validate_engine_config(&cfg, &mut cache, 44_100).is_err());
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn speaker_reload_rereads_deferred_b_even_with_unchanged_metadata() {
    let dir = temp_engine_dir("speaker_reload_b");
    let mut cfg = config_at(&dir);
    write_fit(&cfg, false);
    cfg.ab = Some(AbConfig::chain(cfg.chain.clone()));
    cfg.chain.speaker = None;
    let mut h = BuilderProcHarness::new(cfg.clone());
    let direct = SinkChoice::Direct;
    let n = h.negotiate(44_100, RateRatio::ONE, direct, SampleFormat::S32);
    assert!(n.error.is_none());
    let reload = |h: &mut BuilderProcHarness| {
        h.state.apply_config_at_landing(
            &cfg,
            &h.mirror,
            EngineState::Playing,
            44_100,
            Some(direct),
            None,
            None,
            ApplyKind::SpeakerReload,
        )
    };
    reload(&mut h).unwrap();
    assert!(h.state.ir_cache.speakers[1].is_some());
    let path = dir.join("fit.json");
    let mtime = fs::metadata(&path).unwrap().modified().unwrap();
    let mut bytes = fs::read(&path).unwrap();
    bytes[0] = b'!';
    fs::write(&path, bytes).unwrap();
    fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(mtime)
        .unwrap();
    assert!(reload(&mut h).is_err());
    assert!(h.state.ir_cache.speakers[1].is_none());
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn b_path_keeps_its_destination_when_enabling_the_inherited_stage() {
    let dir = temp_engine_dir("speaker_b_inherited");
    let mut cfg = config_at(&dir);
    write_fit(&cfg, false);
    let mut b = cfg.clone();
    let path = dir.join("other.json");
    b.chain.speaker.as_mut().unwrap().path = path.to_string_lossy().into_owned();
    write_fit(&b, true);
    let enabled = cfg.chain.speaker.clone();
    cfg.chain.speaker.as_mut().unwrap().enabled = false;
    let svc = Service::new(
        Arc::new(waiting::WaitingEngine::new(cfg.clone(), "offline".into())),
        cfg,
        None,
        None,
        None,
        ShutdownFlag::new(),
    );
    let patch = audivane_protocol::ipc::AbB::Patch(json!({"speaker":{"path":path}}));
    svc.dispatch(Call::SetAb(Some(AbConfig::new(patch))))
        .unwrap();
    svc.dispatch(Call::SetSpeaker(enabled)).unwrap();
    let saved = svc.config();
    assert!(!saved.chain.speaker.unwrap().compensated);
    let b = saved.ab.unwrap().chain_b.speaker.unwrap();
    assert!(b.enabled && b.compensated);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn waiting_speaker_preview_uses_the_validated_driver_count() {
    let dir = temp_engine_dir("speaker_preview");
    let mut cfg = config_at(&dir);
    write_fit(&cfg, false);
    let mut b = cfg.chain.clone();
    b.speaker.as_mut().unwrap().woofer_db = -12.;
    cfg.ab = Some(AbConfig::chain(b));
    let engine = waiting::WaitingEngine::new(cfg.clone(), "offline".into());
    engine.apply(&cfg).unwrap();
    fs::remove_dir_all(dir).unwrap();
    assert!((engine.snapshot().ab.unwrap().offset_db - 12.).abs() < 1e-6);
}
