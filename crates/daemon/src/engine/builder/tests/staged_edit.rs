use super::harness::{BuilderProcHarness, dac, eq_profile, probed, test_cfg};
use crate::api::RatePlan;
use crate::engine::builder::{ChainBuild, build_pause};
use crate::engine::*;
use audivane_io_core::driver::{EngineAudioProcessor, EngineDriverSnapshot};
use audivane_protocol::ipc::{AbConfig, FollowerConfig, LevelMatch};
use std::sync::mpsc;

fn open(h: &mut BuilderProcHarness) -> EngineDriverSnapshot {
    open_at(h, RateRatio::ONE)
}

fn open_at(h: &mut BuilderProcHarness, ratio: RateRatio) -> EngineDriverSnapshot {
    let output_rate = ratio.output_rate(48_000).unwrap();
    let caps = dac(&[48_000, output_rate]);
    let key = NegotiatedKey {
        graph_rate: 48_000,
        ..probed(&caps).with_period(1024)
    };
    h.state.landing.key = Some(key);
    h.negotiate(48_000, ratio, SinkChoice::Dsp, SampleFormat::S32);
    EngineDriverSnapshot {
        state: EngineState::Playing,
        error: None,
        format: Some(SampleFormat::S32),
        graph_rate: 48_000,
        output_rate,
        ratio,
        quantum: 1024,
        alsa_delay_frames: 0,
        xruns: 0,
        ring_underruns: 0,
        dsp_load: 0.0,
        active_sink: Some(SinkChoice::Dsp),
        dsp_node: None,
        direct_node: None,
        frames_out: 0,
        dsp_latency_out_frames: 0,
        dsp_align_out_frames: 0,
        dsp_conv_graph_frames: 0,
        gaps: Default::default(),
        device_caps: Some(caps),
        open_key: Some(key),
        playback_session: 0,
        effective_policy: None,
        direct_rates: Vec::new(),
        playable_rates: Vec::new(),
        varispeed: Default::default(),
        rt_load_max: 0.0,
        waiting_for_device: false,
    }
}

fn render(h: &mut BuilderProcHarness) -> [i32; 2048] {
    h.proc
        .poll_updates(SinkChoice::Dsp, 48_000, RateRatio::ONE, true);
    let input: Vec<f32> = (0..1024)
        .flat_map(|i| {
            let x = 0.5 * (f32::sin(i as f32 * std::f32::consts::TAU / 48.0));
            [x; 2]
        })
        .collect();
    let mut out = [0; 2048];
    h.proc.process_block(
        SinkChoice::Dsp,
        &input,
        &input,
        &mut out,
        2,
        RateRatio::ONE,
        48_000,
        0,
    );
    while h.recycle_rx.pop().is_ok() {}
    out
}

fn select_b(h: &mut BuilderProcHarness) {
    h.state
        .push_cmd(
            RtDspCmd::AbSelect {
                side: AbSide::B,
                crossfade_ms: 0.0,
            },
            None,
        )
        .unwrap();
}

#[test]
fn paused_chain_build_uses_live_levels_and_ab_selection_on_handoff() {
    let device = "hw:CARD=NoSuchSub,DEV=0";
    let mut cfg = test_cfg();
    cfg.chain.output.dither = audivane_protocol::DitherKind::None;
    let mut side_b = cfg.chain.clone();
    side_b.eq = Some(eq_profile(-6.0, 0.0));
    cfg.ab = Some(AbConfig {
        level: LevelMatch::Off,
        ..AbConfig::chain(side_b)
    });
    cfg.outputs.followers = vec![FollowerConfig {
        enabled: false,
        follow_volume: true,
        follow_ref_db: Some(0.0),
        volume_db: -3.0,
        ..FollowerConfig::new(device)
    }];
    let mut h = BuilderProcHarness::new(cfg.clone());
    let drv = open(&mut h);
    // A follower joining the host after capture invalidates the candidate,
    // even if the service generation has not moved.
    let mut without_b = cfg.clone();
    without_b.ab = None;
    let before_join = ChainBuild::capture(&h.state, &without_b, &drv).unwrap();
    h.state.sync_followers(None);
    assert_eq!(
        before_join.check_snapshot(&h.state, &drv).unwrap_err().code,
        RpcError::STALE_REVISION
    );
    let swap_before = h.state.publication.last_swap_seq();
    let mut next = cfg.clone();
    next.chain.eq = Some(eq_profile(0.0, -3.0));
    let mut build = ChainBuild::capture(&h.state, &next, &drv).expect("playing DSP");
    let (ready_tx, ready) = mpsc::channel();
    let (release, release_rx) = mpsc::channel();
    let plan = RatePlan::default();

    let mut build = std::thread::scope(|scope| {
        let task = scope.spawn(|| {
            build_pause::install(ready_tx, release_rx);
            assert!(build.build(&RatePlan::default()).unwrap());
            build
        });
        ready.recv_timeout(Duration::from_secs(5)).unwrap();
        cfg.volume.volume_db = -18.0;
        cfg.volume.balance_db = -4.0;
        cfg.volume.muted = true;
        h.state.apply_levels(&cfg, &h.mirror, None);
        select_b(&mut h);
        render(&mut h);
        assert!(render(&mut h).iter().all(|&sample| sample == 0));
        assert_eq!(h.state.publication.last_swap_seq(), swap_before);
        release.send(()).unwrap();
        task.join().unwrap()
    });

    next.volume = cfg.volume;
    build.check_commit(&mut h.state, &next, &drv).unwrap();
    build.publish(&mut h.state, &next, &plan, &h.mirror, None);
    let first = render(&mut h);
    let peak = first.iter().map(|sample| sample.unsigned_abs()).max();
    assert_eq!(peak, Some(0), "first block lost mute");
    assert_eq!(h.mirror.volume_status().volume_db, -18.0);
    assert_eq!(h.state.ab_side, AbSide::B);
    let level = h
        .state
        .tee
        .shared()
        .master_level
        .read_if_changed(&mut 0)
        .unwrap();
    assert_eq!(
        (level.volume_db, level.balance_db, level.muted),
        (-18.0, -4.0, true)
    );
    let (own, offset) = h.state.followers.controls(device).unwrap().level();
    assert_eq!(follower::heard_level(own, offset, &level).0, -21.0);

    next.volume.muted = false;
    h.state.apply_levels(&next, &h.mirror, None);
    let db = h.measure_1khz_peak_db(1);
    assert!(
        (db - (-6.0 - 18.0 - 6.0)).abs() < 0.3,
        "B at live volume: {db}"
    );
}

#[test]
fn candidate_is_stale_after_renegotiation_overload_or_a_new_ab_offset() {
    let mut cfg = test_cfg();
    cfg.ab = Some(AbConfig::chain(cfg.chain.clone()));
    let mut h = BuilderProcHarness::new(cfg.clone());
    let mut drv = open(&mut h);
    let mut next = cfg.clone();
    next.chain.eq = Some(eq_profile(-3.0, 0.0));
    let plan = RatePlan::default();
    let capture = |h: &BuilderProcHarness, drv: &EngineDriverSnapshot| {
        let mut build = ChainBuild::capture(&h.state, &next, drv).unwrap();
        assert!(build.build(&plan).unwrap());
        build
    };

    let mut before_open = capture(&h, &drv);
    drv = open(&mut h);
    let seq = h.state.publication.last_swap_seq();
    assert_eq!(
        before_open
            .check_commit(&mut h.state, &next, &drv)
            .unwrap_err()
            .code,
        RpcError::STALE_REVISION
    );
    assert_eq!(h.state.publication.last_swap_seq(), seq);

    let mut before_overload = capture(&h, &drv);
    drv.gaps.rt_overload_generation = 1;
    assert_eq!(
        before_overload
            .check_commit(&mut h.state, &next, &drv)
            .unwrap_err()
            .code,
        RpcError::STALE_REVISION
    );
    assert_eq!(h.state.publication.last_swap_seq(), seq);

    let mut before_offset = capture(&h, &drv);
    cfg.ab.as_mut().unwrap().level = LevelMatch::Manual { offset_db: -2.0 };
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
    assert_eq!(
        before_offset
            .check_commit(&mut h.state, &next, &drv)
            .unwrap_err()
            .code,
        RpcError::STALE_REVISION
    );
    assert_eq!(h.state.cfg.ab, cfg.ab);
}

#[test]
fn newer_live_levels_survive_a_full_swap_queue_and_deferred_handoff() {
    let mut cfg = test_cfg();
    let mut h = BuilderProcHarness::new(cfg.clone());
    let drv = open(&mut h);
    h.proc.set_swap_drain_paused(true);
    for step in 1..=40 {
        cfg.chain.eq = Some(eq_profile(0.0, -f64::from(step) * 0.1));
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
        if h.state.publication.has_deferred_swap() {
            break;
        }
    }
    assert!(h.state.publication.has_deferred_swap());
    let mut next = cfg.clone();
    next.chain.eq = Some(eq_profile(-6.0, 0.0));
    let plan = RatePlan::default();
    let mut build = ChainBuild::capture(&h.state, &next, &drv).unwrap();
    assert!(build.build(&plan).unwrap());
    next.volume.volume_db = -18.0;
    h.state.apply_levels(&next, &h.mirror, None);
    build.check_commit(&mut h.state, &next, &drv).unwrap();
    build.publish(&mut h.state, &next, &plan, &h.mirror, None);
    assert!(h.state.publication.has_deferred_swap());

    next.volume.volume_db = -22.0;
    h.state.apply_levels(&next, &h.mirror, None);
    h.proc.set_swap_drain_paused(false);
    for _ in 0..8 {
        render(&mut h);
        h.state.flush_pending_swap(&h.mirror, None);
    }
    assert!(!h.state.publication.has_deferred_swap());
    let db = h.measure_1khz_peak_db(1);
    assert!(
        (db - (-6.0 - 22.0 - 6.0)).abs() < 0.3,
        "deferred swap: {db}"
    );
}

#[test]
fn rejected_chain_leaves_the_old_config_plan_and_warnings_in_place() {
    let mut cfg = test_cfg();
    cfg.ab = Some(AbConfig {
        level: LevelMatch::Manual { offset_db: -6.0 },
        ..AbConfig::chain(cfg.chain.clone())
    });
    let mut h = BuilderProcHarness::new(cfg.clone());
    let drv = open(&mut h);
    let swap = h.state.publication.last_swap_seq();
    select_b(&mut h);
    let mut next = cfg.clone();
    next.ab = None;
    let dir = super::harness::temp_engine_dir("missing-ir");
    std::fs::remove_dir(&dir).unwrap();
    next.chain
        .convolution
        .push(audivane_protocol::ConvolutionConfig {
            enabled: true,
            ir_path: dir.join("no-such.wav"),
            gain_db: 0.0,
            name: None,
            matrix: None,
            calibration: false,
            ir_lead: None,
        });
    let mut build = ChainBuild::capture(&h.state, &next, &drv).unwrap();
    let error = build.build(&RatePlan::default()).unwrap_err();
    assert!(error.message.contains("no-such.wav"), "{error}");
    assert_eq!(h.state.cfg, cfg);
    assert_eq!(h.state.ab_side, AbSide::B);
    let db = h.measure_1khz_peak_db(1);
    assert!((db + 12.0).abs() < 0.3, "refusal lost B: {db}");
    assert_eq!(h.state.publication.last_swap_seq(), swap);
    assert!((*h.mirror.conv_warnings.lock().unwrap()).is_empty());
    assert_eq!(*h.state.rate_plan.lock().unwrap(), RatePlan::default());
}

#[test]
fn an_upsampler_edit_stages_only_at_the_same_output_landing() {
    let upsampler = |taps| {
        audivane_dsp_core::upsampling::resample::ManualConfig {
            target: RateTarget::Ratio(2),
            taps,
            ..Default::default()
        }
        .into_upsampler_config()
        .unwrap()
    };
    let mut cfg = test_cfg();
    cfg.chain.upsampler = upsampler(1023);
    let mut h = BuilderProcHarness::new(cfg.clone());
    let drv = open_at(&mut h, RateRatio::integer(2));
    let seq = h.state.publication.last_swap_seq();
    let mut next = cfg.clone();
    next.chain.upsampler = upsampler(2047);
    let plan = RatePlan::default();
    let mut build = ChainBuild::capture(&h.state, &next, &drv).unwrap();
    assert!(build.build(&plan).unwrap());
    assert_eq!(h.state.publication.last_swap_seq(), seq);
    build.check_commit(&mut h.state, &next, &drv).unwrap();
    build.publish(&mut h.state, &next, &plan, &h.mirror, None);
    assert_eq!(h.state.publication.last_swap_seq(), seq + 1);
    assert_eq!(h.state.cfg.chain.upsampler, next.chain.upsampler);

    next.chain.upsampler.target = RateTarget::Off;
    let mut reopen = ChainBuild::capture(&h.state, &next, &drv).unwrap();
    assert!(!reopen.build(&plan).unwrap());
    assert_eq!(h.state.publication.last_swap_seq(), seq + 1);
}

#[test]
fn staged_ab_uses_the_ramp_only_once_swaps_have_been_handed_off() {
    let mut cfg = test_cfg();
    let mut h = BuilderProcHarness::new(cfg.clone());
    let drv = open(&mut h);
    let plan = RatePlan::default();
    let publish = |h: &mut BuilderProcHarness, cfg: &EngineConfig| {
        let mut build = ChainBuild::capture(&h.state, cfg, &drv).expect("needs a build");
        assert!(build.build(&plan).unwrap());
        build.check_commit(&mut h.state, cfg, &drv).unwrap();
        build.publish(&mut h.state, cfg, &plan, &h.mirror, None);
    };
    cfg.ab = Some(AbConfig {
        level: LevelMatch::Off,
        ..AbConfig::chain(cfg.chain.clone())
    });
    publish(&mut h, &cfg);
    assert_eq!(h.state.ab_side, AbSide::A);

    // The first pair is still in the swap queue and would miss a ramp.
    cfg.ab.as_mut().unwrap().level = LevelMatch::Manual { offset_db: -2.0 };
    publish(&mut h, &cfg);
    render(&mut h);
    cfg.ab.as_mut().unwrap().level = LevelMatch::Manual { offset_db: -4.0 };
    assert!(ChainBuild::capture(&h.state, &cfg, &drv).is_none());
    let seq = h.state.publication.last_swap_seq();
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
    assert_eq!(h.state.publication.last_swap_seq(), seq);
    assert_eq!(h.state.ab_gains.unwrap().offset_db, -4.0);

    select_b(&mut h);
    cfg.ab.as_mut().unwrap().headroom = audivane_protocol::ipc::AbHeadroom::Fixed { db: 2.0 };
    publish(&mut h, &cfg);
    assert_eq!(h.state.ab_side, AbSide::B);
    cfg.ab = None;
    publish(&mut h, &cfg);
    assert_eq!(h.state.ab_side, AbSide::A);
}

#[test]
fn a_new_pair_starts_on_a_even_if_the_old_b_select_is_still_queued() {
    let comparison = |db| AbConfig {
        level: LevelMatch::Off,
        ..AbConfig::chain(ChainConfig {
            eq: Some(eq_profile(db, 0.0)),
            ..ChainConfig::neutral()
        })
    };
    let heard = |h: &mut BuilderProcHarness, expected: f64| {
        let db = h.measure_1khz_peak_db(1);
        assert!(
            (db - expected).abs() < 0.3,
            "heard {db}, expected {expected}"
        );
    };
    for staged in [false, true] {
        for queued in [false, true] {
            let mut cfg = test_cfg();
            cfg.ab = Some(comparison(-6.0));
            let mut h = BuilderProcHarness::new(cfg.clone());
            let drv = open(&mut h);
            let negotiation = h.state.negotiation_seq;
            let apply = |h: &mut BuilderProcHarness, next: &EngineConfig| {
                if staged {
                    let plan = RatePlan::default();
                    let mut build = ChainBuild::capture(&h.state, next, &drv).unwrap();
                    assert!(build.build(&plan).unwrap());
                    build.check_commit(&mut h.state, next, &drv).unwrap();
                    build.publish(&mut h.state, next, &plan, &h.mirror, None);
                } else {
                    let reopened = h
                        .state
                        .apply_config(next, &h.mirror, drv.state, 48_000, drv.active_sink, None)
                        .unwrap();
                    assert!(!reopened);
                }
                assert_eq!(h.state.negotiation_seq, negotiation);
                assert!(!h.state.awaiting_output);
            };
            heard(&mut h, -6.0);
            select_b(&mut h);
            if !queued {
                heard(&mut h, -12.0);
            }
            cfg.ab = None;
            apply(&mut h, &cfg);
            if !queued {
                heard(&mut h, -6.0);
            }
            cfg.ab = Some(comparison(-12.0));
            apply(&mut h, &cfg);
            assert_eq!(h.mirror.ab_status().unwrap().current, Some(AbSide::A));
            if queued {
                // Drain the old command separately from the new swap. It
                // must not switch the outgoing pair or change the next side.
                h.proc.set_swap_drain_paused(true);
                heard(&mut h, -6.0);
                h.proc.set_swap_drain_paused(false);
            }
            heard(&mut h, -6.0);

            select_b(&mut h);
            heard(&mut h, -18.0);
            cfg.ab = Some(comparison(-9.0));
            apply(&mut h, &cfg);
            assert_eq!(h.mirror.ab_status().unwrap().current, Some(AbSide::B));
            heard(&mut h, -15.0);
        }
    }
}
