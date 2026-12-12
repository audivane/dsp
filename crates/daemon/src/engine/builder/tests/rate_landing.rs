//! Rate selection, preflight, and chain building at the negotiated rate.

use super::harness::{BuilderProcHarness, dac, eq_profile, probed, render_quiet_tone, test_cfg};
use crate::engine::validation::{match_output_amp, validate_chain_params};
use crate::engine::*;
use audivane_protocol::EqProfile;
use audivane_protocol::ipc::{AbConfig, LevelMatch};

#[test]
fn fractional_mhz_with_ab_and_a_follower_keeps_its_landing() {
    use crate::control::config::engine_buildable_rate_pairs;
    use crate::engine::landing::open_landing;
    use audivane_protocol::MAX_OUTPUT_RATE;
    use audivane_protocol::ipc::FollowerConfig;

    let mut cfg = test_cfg();
    cfg.chain.upsampler.target = RateTarget::MaxRateAny(MAX_OUTPUT_RATE);
    cfg.ab = Some(AbConfig::chain(cfg.chain.clone()));
    let old = cfg.clone();
    cfg.outputs
        .followers
        .push(FollowerConfig::new("hw:CARD=USB,DEV=0"));

    let mask = engine_buildable_rate_pairs(&cfg);
    let mut key = probed(&dac(&[1_536_000, MAX_OUTPUT_RATE]));
    let sink = Some(SinkChoice::Dsp);
    for input in [44_100, 88_200] {
        key.graph_rate = input;
        let high = RateRatio::from_rates(input, MAX_OUTPUT_RATE);
        assert!(mask.allows_ratio(input, high));
        assert_eq!(
            open_landing(&to_driver_config(&cfg), input, Some(&key), sink),
            Some(high)
        );
        assert!(!diff_requires_reopen(
            &old,
            &cfg,
            input,
            Some(&key),
            high,
            sink,
            false,
        ));
    }
}

#[test]
fn idle_fixed_rate_preference_defers_reopen_until_playback() {
    let mut old = test_cfg();
    old.rate.follow_source = false;
    old.rate.default_rate = 48_000;
    let mut new = old.clone();
    new.rate.default_rate = 44_100;
    assert!(diff_requires_reopen(
        &old,
        &new,
        48_000,
        None,
        RateRatio::ONE,
        None,
        false,
    ));
    assert!(!diff_requires_reopen(
        &old,
        &new,
        48_000,
        None,
        RateRatio::ONE,
        None,
        true,
    ));
}

#[test]
fn fixed_fractional_mhz_with_ab_and_a_follower_opens_the_target() {
    use audivane_io_core::driver::{DspLanding, predicted_dsp_landing};
    use audivane_protocol::MAX_OUTPUT_RATE;

    let mut cfg = test_cfg();
    cfg.rate.allowed_rates = vec![44_100, 48_000, 88_200];
    cfg.rate.default_rate = 48_000;
    cfg.chain.upsampler.target = RateTarget::Rate(MAX_OUTPUT_RATE);
    cfg.ab = Some(AbConfig::chain(cfg.chain.clone()));
    cfg.outputs
        .followers
        .push(audivane_protocol::ipc::FollowerConfig::new(
            "hw:CARD=USB,DEV=0",
        ));
    let caps = dac(&[1_536_000, MAX_OUTPUT_RATE]);
    let driver = to_driver_config(&cfg);
    for input in [44_100, 88_200] {
        assert_eq!(
            predicted_dsp_landing(&driver, Some(&caps), input).unwrap(),
            DspLanding::Opens(RateRatio::from_rates(input, MAX_OUTPUT_RATE))
        );
    }
}

#[test]
fn ab_quantum_edit_preflights_at_the_device_landing() {
    use audivane_protocol::{CircuitSolverRate, harmonics_system};

    const RATE: u32 = 48_000;
    let mut cfg = test_cfg();
    cfg.chain.upsampler.target = RateTarget::Ratio(3);
    let mut harmonics = harmonics_system("tube_output_stage").unwrap().to_config();
    harmonics.active_circuits_mut().next().unwrap().solver_rate = CircuitSolverRate::High;
    cfg.chain.harmonics = Some(harmonics);
    let mut ab = AbConfig::new(audivane_protocol::ipc::AbB::Chain(Box::new(
        cfg.chain.clone(),
    )));
    ab.chain_b = cfg.chain.clone();
    cfg.ab = Some(ab);

    let mut h = BuilderProcHarness::new(cfg.clone());
    let mut key = probed(&dac(&[RATE]));
    key.graph_rate = RATE;
    h.state.landing.key = Some(key);
    let negotiated = h.negotiate(RATE, RateRatio::ONE, SinkChoice::Dsp, SampleFormat::S32);
    assert!(negotiated.error.is_none(), "{negotiated:?}");
    cfg.quantum *= 2;
    let reopen = h
        .state
        .apply_config(
            &cfg,
            &h.mirror,
            EngineState::Playing,
            RATE,
            Some(SinkChoice::Dsp),
            None,
        )
        .unwrap();
    assert!(reopen);
    assert_eq!(h.state.cfg.quantum, cfg.quantum);
}

#[test]
fn chain_params_validate_presets_and_designs() {
    let mut chain = ChainConfig {
        upsampler: audivane_dsp_core::upsampling::resample::ManualConfig {
            target: RateTarget::Ratio(4),
            taps: 0,
            cutoff: 5.0,
            kaiser_beta: -1.0,
            ..Default::default()
        }
        .into_upsampler_config()
        .unwrap(),
        ..ChainConfig::neutral()
    };
    assert!(validate_chain_params(&chain).is_err());
    chain.upsampler = UpsamplerConfig {
        target: RateTarget::Ratio(4),
        preset: Some(
            audivane_protocol::FilterPreset::GaussianShort
                .name()
                .to_string(),
        ),
        ..Default::default()
    };
    assert!(validate_chain_params(&chain).is_ok());
}

#[test]
fn builds_ab_chain_with_analytic_offset_and_preserves_b_side() {
    let mut cache = IrCache::new();
    let mut cfg = test_cfg();
    cfg.chain.eq = Some(EqProfile {
        name: "flat".into(),
        preamp_db: 0.0,
        ..Default::default()
    });
    cfg.ab = Some(AbConfig {
        level: LevelMatch::default(),
        headroom: Default::default(),
        ..AbConfig::chain(ChainConfig {
            eq: Some(EqProfile {
                name: "hot".into(),
                preamp_db: 3.0,
                ..Default::default()
            }),
            ..ChainConfig::neutral()
        })
    });

    let (chain, offset_db, has_effect) =
        build_active_chain(&cfg, &mut cache, 48_000, RateRatio::integer(1), AbSide::B).unwrap();
    let offset_db = offset_db.expect("a built pair reports its gains");
    assert!(has_effect);
    assert!(
        (offset_db.offset_db + 3.0).abs() < 1e-6,
        "got {offset_db:?}"
    );
    // Never boost: B is cut, A is not; B's +3 dB preamp is matched away,
    // so the auto headroom has nothing left to cover.
    assert_eq!(offset_db.gain_a_db, 0.0);
    assert!((offset_db.gain_b_db + 3.0).abs() < 1e-6, "{offset_db:?}");
    assert!(offset_db.headroom_db.abs() < 1e-6, "{offset_db:?}");
    match chain {
        ActiveChain::Ab(ab) => assert_eq!(ab.current(), Side::B),
        _ => panic!("expected ActiveChain::Ab"),
    }
}

#[test]
fn the_rate_plan_builds_its_upsampler_at_the_rates_it_names() {
    // A request with a per-rate plan for 96 kHz: an open there builds
    // the plan's upsampler (the request stays the config), an open at
    // 48 kHz the request's; an edit after the plan moved rebuilds.
    let x2 = RateRatio::integer(2);
    let mut cfg = test_cfg();
    cfg.chain.upsampler = audivane_dsp_core::upsampling::resample::ManualConfig {
        target: RateTarget::Ratio(2),
        taps: 4095,
        ..Default::default()
    }
    .into_upsampler_config()
    .unwrap();
    let light = UpsamplerConfig {
        target: cfg.chain.upsampler.target,
        ..crate::control::config::bypass_upsampler()
    };
    let mut h = BuilderProcHarness::new(cfg.clone());
    *h.state.rate_plan.lock().unwrap() = crate::api::RatePlan {
        made_for: Some((cfg.chain.upsampler.clone(), cfg.chain.output)),
        rates: vec![(96_000, light.clone())],
    };
    let n = h.negotiate(48_000, x2, SinkChoice::Dsp, SampleFormat::S32);
    assert!(n.error.is_none(), "{n:?}");
    assert_eq!(h.state.built_substitute, None);
    let n = h.negotiate(96_000, x2, SinkChoice::Dsp, SampleFormat::S32);
    assert!(n.error.is_none(), "{n:?}");
    assert_eq!(h.state.built_substitute.as_ref(), Some(&light));
    assert_eq!(h.state.cfg, cfg, "the request stays the config");
    // The plan no longer names 96 kHz: the same config rebuilds.
    *h.state.rate_plan.lock().unwrap() = crate::api::RatePlan::default();
    h.state
        .apply_config(
            &cfg,
            &h.mirror,
            EngineState::Playing,
            96_000,
            Some(SinkChoice::Dsp),
            None,
        )
        .unwrap();
    assert_eq!(h.state.built_substitute, None);
}

#[test]
fn s16_device_dithers_at_16_bits_even_when_configured_for_24() {
    // "Dither to 24" (the default) with an EQ so the chain is active.
    let mut cfg = test_cfg();
    cfg.chain.eq = Some(eq_profile(-1.0, -1.0));
    cfg.chain.output.bits = 24;
    cfg.chain.output.dither = audivane_protocol::DitherKind::Tpdf;

    // Device negotiated S16 (e.g. a 48 kHz-only USB speaker): every sample must
    // already be a 16-bit value with dither noise in it, so the S16
    // packer drops nothing.
    let mut h = BuilderProcHarness::new(cfg.clone());
    h.negotiate(
        48_000,
        RateRatio::integer(1),
        SinkChoice::Dsp,
        SampleFormat::S16,
    );
    let out = render_quiet_tone(&mut h);
    let tail = &out[out.len() / 2..];
    assert!(
        tail.iter().all(|s| s & 0xFFFF == 0),
        "not quantized to 16 bits"
    );
    let distinct: std::collections::HashSet<i32> = tail.iter().copied().collect();
    assert!(distinct.len() >= 3, "no dither at 16 bits: {distinct:?}");

    // Same config on an S32 device keeps dithering at 24 bits: the low
    // 16 bits carry signal.
    let mut h = BuilderProcHarness::new(cfg);
    h.negotiate(
        48_000,
        RateRatio::integer(1),
        SinkChoice::Dsp,
        SampleFormat::S32,
    );
    let out = render_quiet_tone(&mut h);
    let tail = &out[out.len() / 2..];
    assert!(tail.iter().all(|s| s & 0xFF == 0));
    assert!(
        tail.iter().any(|s| s & 0xFFFF != 0),
        "24-bit dither expected"
    );
}

#[test]
fn first_ab_patch_inherits_saved_match_output_but_cannot_introduce_it() {
    use audivane_protocol::ipc::AbB;
    let mut cfg = test_cfg();
    cfg.chain.harmonics = Some(match_output_amp(false));
    let mut h = BuilderProcHarness::new(cfg.clone());
    let n = h.negotiate(48_000, RateRatio::ONE, SinkChoice::Dsp, SampleFormat::S32);
    assert!(n.error.is_none(), "{n:?}");
    cfg.ab = Some(AbConfig::new(AbB::Patch(
        serde_json::json!({"output":{"bits":16}}),
    )));
    assert!(crate::control::config::normalize_ab(&mut cfg).is_none());
    h.state
        .apply_config(
            &cfg,
            &h.mirror,
            EngineState::Playing,
            48_000,
            Some(SinkChoice::Dsp),
            None,
        )
        .unwrap();
    assert!(h.state.cfg.ab.is_some());

    // A new B with its own saved circuit must also be checked on a reopen.
    let mut plain = test_cfg();
    let mut h = BuilderProcHarness::new(plain.clone());
    plain.quantum *= 2;
    plain.ab = Some(AbConfig::new(AbB::Patch(
        serde_json::json!({"harmonics":match_output_amp(false)}),
    )));
    assert!(crate::control::config::normalize_ab(&mut plain).is_none());
    let err = h
        .state
        .apply_config(&plain, &h.mirror, EngineState::Idle, 48_000, None, None)
        .unwrap_err();
    assert!(
        err.message.contains("chain B") && err.message.contains("Standard solver tier"),
        "{err:?}"
    );
    assert!(h.state.cfg.ab.is_none());
}

#[test]
fn cached_direct_resampler_still_checks_active_and_saved_match_output() {
    let mut cfg = test_cfg();
    cfg.dsp_enabled = false;
    cfg.chain.upsampler.target = RateTarget::Rate(48_000);
    let mut h = BuilderProcHarness::new(cfg.clone());
    let mut key = probed(&dac(&[48_000]));
    key.graph_rate = 44_100;
    h.state.landing.key = Some(key);
    let ratio = RateRatio::from_rates(44_100, 48_000);
    let n = h.negotiate(44_100, ratio, SinkChoice::Direct, SampleFormat::S32);
    assert!(n.required_chain_seq.is_some(), "{n:?}");
    // Turning DSP on requests the same bypass key while Direct plays.
    // Wait for the spare queued when negotiation took the first chain.
    h.state.designer.wait_idle();
    cfg.dsp_enabled = true;
    for active in [false, true] {
        cfg.chain.harmonics = Some(match_output_amp(active));
        assert!(!diff_requires_reopen(
            &h.state.cfg,
            &cfg,
            44_100,
            h.state.landing.key.as_ref(),
            ratio,
            Some(SinkChoice::Direct),
            false,
        ));
        let err = h
            .state
            .apply_config(
                &cfg,
                &h.mirror,
                EngineState::Playing,
                44_100,
                Some(SinkChoice::Direct),
                None,
            )
            .unwrap_err();
        assert!(err.message.contains("Standard solver tier"), "{err:?}");
        assert!(!h.state.cfg.dsp_enabled);
    }
}
