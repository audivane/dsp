//! No device required. Exercise the RPC, admission and actual DSP landing.
use super::harness::{BuilderProcHarness, dac, temp_engine_dir, test_cfg, tone_at};
use crate::control::{Service, ShutdownFlag, config, follower_chain};
use crate::engine::*;
use audivane_io_core::driver::EngineAudioProcessor;
use audivane_protocol::CodecConfig;
use audivane_protocol::ipc::{AbConfig, Call, FollowerConfig};
use serde_json::json;

const OPUS: CodecConfig = CodecConfig {
    kind: audivane_protocol::LiveCodec::Opus,
    enabled: true,
    kbps: 128,
};

fn configured() -> EngineConfig {
    let mut cfg = test_cfg();
    cfg.rate.default_rate = 48_000;
    cfg.rate.follow_source = false;
    cfg.chain.codec = Some(OPUS);
    cfg
}

#[test]
fn codec_edits_persist_and_invalid_changes_are_atomic() {
    let dir = temp_engine_dir("codec_rpc");
    let mut cfg = configured();
    cfg.chain.codec = None;
    let store = Arc::new(config::ConfigStore::new(dir.join("config.json")));
    let svc = Service::new(
        Arc::new(waiting::WaitingEngine::new(cfg.clone(), "offline".into())),
        cfg,
        Some(store.clone()),
        None,
        None,
        ShutdownFlag::new(),
    );
    svc.dispatch(Call::SetCodec(Some(OPUS))).unwrap();
    svc.flush_persist().unwrap();
    assert_eq!(store.load().config.chain.codec, Some(OPUS));
    let mut rate = svc.config().rate;
    rate.follow_source = true;
    rate.allowed_rates = vec![44_100, 48_000];
    assert!(
        svc.dispatch(Call::SetRate(rate.clone()))
            .unwrap_err()
            .message
            .contains("48 kHz")
    );
    let bad = CodecConfig { kbps: 257, ..OPUS };
    assert!(svc.dispatch(Call::SetCodec(Some(bad))).is_err());
    let mut full = svc.config();
    full.chain.codec = Some(bad);
    assert!(svc.dispatch(Call::SetConfig(full)).is_err());
    assert_eq!(svc.config().chain.codec, Some(OPUS));
    svc.dispatch(Call::SetCodec(Some(CodecConfig {
        enabled: false,
        ..OPUS
    })))
    .unwrap();
    svc.dispatch(Call::SetRate(rate)).unwrap();
    svc.dispatch(Call::SetCodec(None)).unwrap();
    svc.flush_persist().unwrap();
    assert!(store.load().config.chain.codec.is_none());
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn codec_route_accepts_both_ab_sides_but_rejects_followers_and_unplayable_dacs() {
    let cfg = configured();
    config::validate(&cfg).unwrap();
    assert!(config::validate_against_device(&cfg, Some(&dac(&[44_100]))).is_err());
    config::validate_against_device(&cfg, Some(&dac(&[48_000]))).unwrap();
    let mut cmp = cfg.clone();
    cmp.ab = Some(AbConfig::chain(cfg.chain.clone()));
    config::validate(&cmp).unwrap();
    cmp.chain.codec = None;
    config::validate(&cmp).unwrap();
    assert!(config::validate_against_device(&cmp, Some(&dac(&[44_100]))).is_err());
    cmp.rate.default_rate = 44_100;
    assert!(config::validate(&cmp).unwrap_err().contains("48 kHz"));
    cmp.rate.default_rate = 48_000;
    let mut follower: FollowerConfig = serde_json::from_value(json!({"device":"hw:USB"})).unwrap();
    cmp.outputs.followers.push(follower.clone());
    assert!(config::validate(&cmp).unwrap_err().contains("followers"));
    let mut routes = cfg;
    routes.outputs.followers.push(follower.clone());
    assert!(config::validate(&routes).unwrap_err().contains("followers"));
    routes.chain.codec = None;
    follower.chain_patch = Some(json!({"codec":OPUS}));
    assert!(follower_chain::chain(&routes, &follower, 0).is_err());
}

#[test]
fn codec_landing_reports_packet_delay_and_rejects_wrong_rate_without_dry_fallback() {
    let mut h = BuilderProcHarness::new(configured());
    let dsp = SinkChoice::Dsp;
    let direct = SinkChoice::Direct;
    let ratio = RateRatio::ONE;
    let landing = h.negotiate(48_000, ratio, dsp, SampleFormat::S32);
    assert!(landing.error.is_none(), "{:?}", landing.error);
    let t = tone_at(&mut h, 48_000, dsp, ratio);
    assert!(!t.silent);
    assert_eq!(h.proc.latency_out_frames(dsp), 360);
    assert_eq!(h.proc.latency_out_frames(direct), 0);
    let input = [f32::NAN; 128];
    let mut out = [0; 128];
    h.proc
        .process_block(dsp, &input, &input, &mut out, 2, ratio, 48_000, 40 * 1024);
    assert!(h.proc.meters().codec_fault().is_some());
    assert!(out.iter().all(|&x| x == 0));
    h.proc.reset_dsp_state();
    assert!(h.proc.meters().codec_fault().is_none());
    assert!(!tone_at(&mut h, 48_000, dsp, ratio).silent);

    let wrong = h.negotiate(44_100, ratio, dsp, SampleFormat::S32);
    assert!(wrong.fatal && wrong.error.unwrap().contains("48 kHz"));
    let bypass = h.negotiate(44_100, ratio, direct, SampleFormat::S32);
    assert!(bypass.error.is_none());
}

#[test]
fn codec_prices_whole_packets_for_admission_actual_period_and_swaps() {
    use crate::control::cpu_budget;
    use audivane_dsp_core::upsampling::cpu_bench::KernelRates;
    use audivane_protocol::ipc::CpuStage;

    let mut cfg = configured();
    let rates = KernelRates::floor();
    cfg.quantum = 32;
    let mut prior = cfg.clone();
    prior.chain.codec = None;
    let err = cpu_budget::admit(&rates, &prior, &cfg, None, None).unwrap_err();
    assert!(err.contains("codec"), "{err}");
    cfg.quantum = 128;
    let work = cpu_budget::worst_case(&rates, &cfg, None).unwrap().unwrap();
    assert_eq!(work.dominant_stage.unwrap().0, CpuStage::Codec);
    assert_eq!(work.binding_load(), work.load_codec);
    assert!(work.load_codec > 0.0 && work.load_codec < cpu_budget::RT_BUDGET);

    // With 256 input frames the callback can finish two packets. The
    // doubled budget therefore yields the same worst-case fraction as 128.
    cfg.quantum = 256;
    let twice = cpu_budget::worst_case(&rates, &cfg, None).unwrap().unwrap();
    assert_eq!(twice.load_codec, work.load_codec);
    let (mut chain, _, _) =
        build_active_chain(&cfg, &mut IrCache::new(), 48_000, RateRatio::ONE, AbSide::A).unwrap();
    assert_eq!(chain.swap_load(), work.load_codec);
    // A shorter actual device period is charged even if the requested
    // quantum was larger. During an overlap two chains carry this charge.
    assert!(
        chain_build::price_built_chain(&mut chain, &cfg, 48_000, RateRatio::ONE, Some(64)).is_ok()
    );
    assert_eq!(chain.swap_load(), 2.0 * work.load_codec);
    assert!(2.0 * chain.swap_load() > cpu_budget::RT_BUDGET);
}

#[test]
fn codec_pair_prices_both_sides_and_reports_b_faults() {
    let mut cfg = configured();
    cfg.quantum = 1024;
    cfg.ab = Some(AbConfig::chain(cfg.chain.clone()));
    let build = |cfg: &EngineConfig| {
        build_active_chain(cfg, &mut IrCache::new(), 48_000, RateRatio::ONE, AbSide::B)
            .unwrap()
            .0
            .swap_load()
    };
    let dual = build(&cfg);
    cfg.chain.codec = None;
    let single = build(&cfg);
    assert!(single > 0.0);
    assert_eq!(dual, single * 2.0);

    let mut h = BuilderProcHarness::new(cfg);
    h.state.ab_side = AbSide::B;
    let dsp = SinkChoice::Dsp;
    let ratio = RateRatio::ONE;
    let landing = h.negotiate(48_000, ratio, dsp, SampleFormat::S32);
    assert!(landing.error.is_none(), "{:?}", landing.error);
    assert!(!tone_at(&mut h, 48_000, dsp, ratio).silent);
    assert_eq!(h.proc.latency_out_frames(dsp), 360);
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
    assert!(h.proc.meters().codec_fault().is_some());
    h.proc.reset_dsp_state();
    assert!(h.proc.meters().codec_fault().is_none());
    let wrong = h.negotiate(44_100, ratio, dsp, SampleFormat::S32);
    assert!(wrong.fatal && wrong.error.unwrap().contains("48 kHz"));
    let direct = h.negotiate(44_100, ratio, SinkChoice::Direct, SampleFormat::S32);
    assert!(direct.error.is_none());
}

#[test]
fn a_longer_packet_on_b_rechecks_an_already_active_stage() {
    use crate::control::cpu_budget;
    use audivane_dsp_core::upsampling::cpu_bench::KernelRates;
    let mut prior = configured();
    prior.quantum = 128;
    prior.chain.codec.as_mut().unwrap().kind = audivane_protocol::LiveCodec::Lc3;
    let mut b = prior.chain.clone();
    b.codec = Some(CodecConfig {
        enabled: true,
        kind: audivane_protocol::LiveCodec::Pcm16,
        kbps: 1536,
    });
    prior.ab = Some(AbConfig::chain(b));
    let mut next = prior.clone();
    next.ab = Some(AbConfig::chain(next.chain.clone()));
    let rates = KernelRates::floor();
    let before = cpu_budget::worst_case(&rates, &prior, None)
        .unwrap()
        .unwrap();
    let after = cpu_budget::worst_case(&rates, &next, None)
        .unwrap()
        .unwrap();
    assert!(before.binding_load() < cpu_budget::RT_BUDGET);
    assert!(after.binding_load() > cpu_budget::RT_BUDGET);
    assert!(cpu_budget::admit(&rates, &prior, &next, None, None).is_err());
}

/// Run from the staged Linux bin directory to exercise the shipped backend.
#[cfg(target_os = "linux")]
#[test]
fn packaged_worker_deadlines_use_the_negotiated_period_on_both_sides() {
    if std::env::var_os("AUDIVANE_TEST_CODEC_BUNDLE").is_none() {
        return;
    }
    use audivane_protocol::LiveCodec::{Mp2, Mp3};
    let mut cfg = configured();
    cfg.quantum = 128;
    cfg.chain.codec = Some(CodecConfig { kind: Mp2, ..OPUS });
    let delay = |cfg: &EngineConfig, period| {
        chain_build::build_active_chain_for_period(
            cfg,
            &mut IrCache::new(),
            48_000,
            RateRatio::ONE,
            AbSide::A,
            period,
        )
        .map(|(chain, _, _)| chain.latency_out_frames())
    };
    // The chain chunks are 512 frames in every case.
    assert_eq!(delay(&cfg, Some(128)).unwrap(), 2560);
    assert_eq!(delay(&cfg, Some(1024)).unwrap(), 3840);
    assert_eq!(delay(&cfg, None).unwrap(), 5888);
    let mut b = cfg.chain.clone();
    b.codec = Some(CodecConfig {
        kind: Mp3,
        kbps: 192,
        ..OPUS
    });
    cfg.ab = Some(AbConfig::chain(b));
    assert_eq!(delay(&cfg, Some(128)).unwrap(), 5376);
    assert_eq!(delay(&cfg, Some(1024)).unwrap(), 6912);
    assert!(delay(&cfg, Some(4097)).is_err());
}
