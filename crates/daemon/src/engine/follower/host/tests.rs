use super::*;
use crate::engine::follower::opening::ChainBuildError;
use crate::engine::ir::{ConvolutionSources, IrCache};
use audivane_protocol::SampleFormat;

#[test]
fn saved_prefix_reserves_unavailable_devices_and_can_exceed_the_helper_pool() {
    let mut host = FollowerHost::new(
        Arc::new(|_, _, _, _, _, _, _| unreachable!("the graph has no rate")),
        Arc::new(|_, _| RateRatio::ONE),
    );
    let (mut tee, _rt) = TeeHost::pair(2);
    let mut cfg = EngineConfig::default();
    cfg.outputs.max_followers = 10;
    cfg.outputs.followers = (0..11)
        .map(|i| FollowerConfig {
            enabled: false,
            volume_db: -18.0,
            follow_volume: true,
            follow_ref_db: Some(-12.0),
            ..FollowerConfig::new(format!("hw:CARD=NoSuch{i},DEV=0"))
        })
        .collect();
    let first = cfg.outputs.followers[0].device.clone();
    let last = cfg.outputs.followers[10].device.clone();
    let opts = FollowerOptions::default();
    // Even before sync, a direct attach cannot use a reserved slot.
    assert!(host.add(&mut tee, &last, &cfg.device, &cfg, opts).is_err());
    // Check initial controls before sync can overwrite them.
    host.add(&mut tee, &first, &cfg.device, &cfg, opts).unwrap();
    let controls = Arc::clone(&host.by_device[&first].controls);
    assert!(!controls.enabled());
    assert_eq!(controls.level(), (-18.0, Some(-6.0)));
    host.sync(&mut tee, &cfg.device, &cfg, 0);
    assert_eq!(host.len(), 10);
    assert_eq!(tee.slots().len(), 10);
    assert!(!host.contains(&last));
    cfg.outputs.max_followers = 0;
    host.sync(&mut tee, &cfg.device, &cfg, 0);
    assert!(controls.stopping());
    assert!(host.is_empty() && tee.slots().is_empty());
    assert!(host.add(&mut tee, &first, &cfg.device, &cfg, opts).is_err());
    cfg.outputs.max_followers = 1;
    host.sync(&mut tee, &cfg.device, &cfg, 0);
    let returned = host.controls(&first).unwrap();
    assert!(!returned.enabled());
    assert_eq!(returned.level(), (-18.0, Some(-6.0)));
}

#[cfg(all(test, target_os = "linux"))]
#[test]
fn released_followers_stay_yielded_across_edits_until_acquire() {
    let mut host = FollowerHost::new(
        Arc::new(|_, _, _, _, _, _, _| unreachable!("the graph has no rate")),
        Arc::new(|_, _| RateRatio::ONE),
    );
    let (mut tee, _rt) = TeeHost::pair(2);
    let mut cfg = EngineConfig::default();
    cfg.outputs.keep_dac_awake = true;
    let device = "hw:CARD=USB,DEV=0";
    let mut follower = FollowerConfig::new(device);
    follower.identity = Some(ipc::DeviceIdentity {
        card: "USB".into(),
        usb_id: "0001:0002".into(),
        serial: Some("test".into()),
        port: None,
    });
    cfg.outputs.followers.push(follower);
    host.sync(&mut tee, &cfg.device, &cfg, 0);
    let controls = Arc::clone(&host.by_device[device].controls);
    controls.request_yield();
    assert!(controls.yielded());

    let renamed = "hw:CARD=USB_1,DEV=0";
    cfg.outputs.followers[0].device = renamed.into();
    cfg.outputs.followers[0].identity.as_mut().unwrap().card = "USB_1".into();
    host.sync(&mut tee, &cfg.device, &cfg, 0);
    assert!(host.by_device[renamed].controls.yielded());

    host.yield_group(&mut tee);
    assert!(host.is_empty());
    assert!(controls.stopping());
    cfg.outputs.keep_dac_awake = false;
    host.sync(&mut tee, &cfg.device, &cfg, 0);
    assert!(host.is_empty());
    assert!(host.rearm());
    host.sync(&mut tee, &cfg.device, &cfg, 0);
    let controls = &host.by_device[renamed].controls;
    assert!(!controls.yielded());
    controls.request_yield();
    assert!(!controls.yielded());
}

#[cfg(test)]
#[test]
fn fixed_circuit_preflight_uses_the_open_followers_own_chain() {
    use audivane_protocol::{CircuitSolverRate, harmonics_system};

    let mut host = FollowerHost::new(
        Arc::new(|_, _, _, _, _, _, _| panic!("preflight should only build the circuit")),
        Arc::new(|_, _| RateRatio::ONE),
    );
    let device = "hw:follower";
    let mut cfg = EngineConfig {
        dsp_enabled: true,
        ..EngineConfig::default()
    };
    let mut harmonics = harmonics_system("tube_preamps_class_a")
        .unwrap()
        .to_config();
    harmonics.enabled = true;
    crate::harmonics_test_wiring::set_circuit(&mut harmonics, true);
    let mut f: FollowerConfig =
        serde_json::from_value(serde_json::json!({ "device": device })).unwrap();
    f.chain_patch = Some(serde_json::json!({ "harmonics": harmonics }));
    cfg.outputs.followers.push(f);
    host.insert_idle(device, &cfg, None);
    let handle = &host.by_device[device];
    *handle.opened.lock().unwrap() = Some(OpenedAt {
        graph_rate: 48_000,
        ratio: RateRatio::integer(3),
        format: SampleFormat::S32,
        open_generation: 1,
        landing_displaced: false,
        pcm_period_frames: 1024,
    });

    harmonics.active_circuits_mut().next().unwrap().solver_rate = CircuitSolverRate::High;
    cfg.outputs.followers[0].chain_patch = Some(serde_json::json!({ "harmonics": harmonics }));
    let error = host.validate_fixed_circuits(&cfg).unwrap_err();
    assert!(error.contains("follower hw:follower"), "{error}");
    assert!(error.contains("384000 Hz solver"), "{error}");
    let old = handle.config.lock().unwrap();
    assert_eq!(
        old.config
            .chain
            .harmonics
            .as_ref()
            .unwrap()
            .active_circuit()
            .unwrap()
            .solver_rate,
        CircuitSolverRate::Standard,
    );
}

#[cfg(test)]
#[test]
fn follower_auto_uses_its_own_deadline_and_keeps_other_dacs_and_settings() {
    use super::super::status::PeriodTiming;
    use crate::api::StageLoad;
    use audivane_protocol::harmonics_system;

    for source in [44_100, 48_000] {
        let mut cfg = EngineConfig {
            device: "hw:main".into(),
            ..EngineConfig::default()
        };
        let mut h = harmonics_system("tube_output_stage").unwrap().to_config();
        h.enabled = true;
        let circuit = h.active_circuits_mut().next().unwrap();
        circuit.solver_rate = CircuitSolverRate::Auto;
        // A follower has no Harmonics path unless its patch gives it one.
        let patch = serde_json::json!({ "harmonics": h });
        cfg.chain.harmonics = Some(h);
        cfg.outputs.followers = ["hw:hot", "hw:calm", "hw:upsampler"]
            .map(|d| FollowerConfig {
                chain_patch: Some(patch.clone()),
                ..FollowerConfig::new(d)
            })
            .into();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let mut host = FollowerHost::new(
            Arc::new({
                let calls = calls.clone();
                move |cfg, source, ratio, format, _, _, _| {
                    let tier = cfg
                        .chain
                        .harmonics
                        .as_ref()
                        .unwrap()
                        .active_circuit()
                        .unwrap()
                        .solver_rate;
                    calls.lock().unwrap().push((source, ratio, format, tier));
                    // The policy is exercised with fake timings. The
                    // follower serial swap is tested with real chains.
                    Ok(BuiltFollowerChain {
                        chain: ActiveChain::Bypass,
                        convolution: ConvolutionSources::default(),
                    })
                }
            }),
            Arc::new(|_, _| RateRatio::ONE),
        );
        for (i, f) in cfg.outputs.followers.iter().enumerate() {
            host.insert_idle(&f.device, &cfg, None);
            let h = &host.by_device[&f.device];
            *h.opened.lock().unwrap() = Some(OpenedAt {
                graph_rate: source,
                ratio: RateRatio::integer(if i == 0 { 4 } else { 1 }),
                format: SampleFormat::S32,
                open_generation: 1,
                landing_displaced: false,
                pcm_period_frames: 1024,
            });
            h.status.set_state(FollowerState::Locked);
        }

        let hot = PeriodTiming {
            load: 1.08,
            stages: StageLoad {
                upsampler: 0.04,
                circuit: 0.8,
                class_ab: 0.0,
            },
            reduced: false,
        };
        let identity = PlaybackIdentity { open: 1, config: 0 };
        for h in host.by_device.values() {
            h.status.publish_playing(identity);
        }
        for i in 0..12 {
            host.by_device["hw:hot"]
                .status
                .record_period_timing(identity, hot);
            host.by_device["hw:calm"]
                .status
                .record_period_timing(identity, PeriodTiming { load: 0.77, ..hot });
            host.by_device["hw:upsampler"].status.record_period_timing(
                identity,
                PeriodTiming {
                    stages: StageLoad {
                        upsampler: 0.8,
                        circuit: 0.12,
                        class_ab: 0.0,
                    },
                    ..hot
                },
            );
            host.govern_solver_rates(source);
            assert_eq!(calls.lock().unwrap().len(), usize::from(i >= 7));
        }
        assert_eq!(
            *calls.lock().unwrap(),
            [(
                source,
                RateRatio::integer(4),
                SampleFormat::S32,
                CircuitSolverRate::Reduced
            )]
        );

        let handle = &host.by_device["hw:hot"];
        assert_eq!(handle.status.snapshot().auto_solver_rate_hz, None);
        handle.status.record_period_timing(
            identity,
            PeriodTiming {
                reduced: true,
                ..hot
            },
        );
        host.govern_solver_rates(source);
        assert_eq!(
            host.by_device["hw:hot"]
                .status
                .snapshot()
                .auto_solver_rate_hz,
            None
        );
        host.by_device["hw:hot"].status.note_reduced_write(identity);
        host.govern_solver_rates(source);
        assert_eq!(
            host.by_device["hw:hot"]
                .status
                .snapshot()
                .auto_solver_rate_hz,
            Some(source * 2)
        );
        for f in &cfg.outputs.followers {
            let handle = &host.by_device[&f.device];
            assert_eq!(handle.config.lock().unwrap().config.chain, cfg.chain);
        }
    }
}

#[cfg(test)]
#[test]
fn follower_closed_after_readiness_refuses_the_entire_post() {
    use crate::engine::measure::MeasureDevice;
    use audivane_protocol::ipc::MeasureChain;

    let mut host = FollowerHost::new(
        Arc::new(|_, _, _, _, _, _, _| {
            Ok(BuiltFollowerChain {
                chain: ActiveChain::Bypass,
                convolution: ConvolutionSources::default(),
            })
        }),
        Arc::new(|_, _| RateRatio::ONE),
    );
    let cfg = EngineConfig::default();
    let devices = ["hw:CARD=USB,DEV=0", "hw:CARD=USB,DEV=1"];
    for device in devices {
        host.insert_idle(device, &cfg, None);
        let follower = &host.by_device[device];
        follower.status.set_state(FollowerState::Locked);
        *follower.opened.lock().unwrap() = Some(OpenedAt {
            graph_rate: 48_000,
            ratio: RateRatio::ONE,
            format: SampleFormat::S32,
            open_generation: 1,
            landing_displaced: false,
            pcm_period_frames: 1024,
        });
    }
    // The close clears the live handle before the status switches to Lost.
    *host.by_device[devices[1]].opened.lock().unwrap() = None;
    let job = Arc::new(
        MeasureJob::new(
            MeasureChain::Active,
            true,
            0.0,
            2400,
            48_000,
            devices
                .into_iter()
                .map(|name| {
                    MeasureDevice::new(
                        Some(name.into()),
                        48_000,
                        48_000,
                        vec![(0, vec![0.1])],
                        2400,
                    )
                })
                .collect(),
        )
        .with_ceiling_dbfs(-12.0),
    );
    assert!(
        host.post_measurement(&job)
            .unwrap_err()
            .contains(devices[1])
    );
    assert_eq!(
        Arc::strong_count(&job),
        1,
        "no follower received a partial job"
    );
}

#[cfg(test)]
#[test]
fn same_path_reload_replaces_a_follower_chain_only_if_its_ir_changed() {
    use crate::engine::builder::tests::convolution::{temp_ir_path, write_reload_test_ir};

    let negotiated_period = 960;
    let ir = temp_ir_path("reload-follower-ir");
    write_reload_test_ir(&ir, 0.5);
    let calibrated = "hw:CARD=USB,DEV=0";
    let other = "hw:CARD=USB,DEV=1";
    let mut cfg = EngineConfig {
        dsp_enabled: true,
        ..EngineConfig::default()
    };
    let mut follower = FollowerConfig::new(calibrated);
    follower.chain_patch = Some(serde_json::json!({
        "convolution": [{"ir_path": ir, "calibration": true}]
    }));
    cfg.outputs.followers = vec![follower, FollowerConfig::new(other)];
    let mut host = FollowerHost::new(
        Arc::new(move |cfg, rate, ratio, _, period, _, _| {
            assert_eq!(period, negotiated_period);
            IrCache::new()
                .capture_convolution(|cache| {
                    crate::engine::build_active_chain(cfg, cache, rate, ratio, ipc::AbSide::A)
                })
                .map(|((chain, _, _), convolution)| BuiltFollowerChain { chain, convolution })
                .map_err(|e| ChainBuildError::Other(e.message))
        }),
        Arc::new(|_, _| RateRatio::ONE),
    );
    let mut receivers = Vec::new();
    for device in [calibrated, other] {
        host.insert_idle(device, &cfg, None);
        let h = host.by_device.get_mut(device).unwrap();
        *h.opened.lock().unwrap() = Some(OpenedAt {
            graph_rate: 48_000,
            ratio: RateRatio::ONE,
            format: SampleFormat::S32,
            open_generation: 1,
            landing_displaced: false,
            pcm_period_frames: negotiated_period,
        });
        let mut slot = h.config.lock().unwrap();
        let built = (host.build)(
            &slot.config,
            48_000,
            RateRatio::ONE,
            SampleFormat::S32,
            negotiated_period,
            None,
            None,
        )
        .unwrap();
        slot.convolution = Some(built.convolution);
        let (tx, rx) = chain_swaps();
        h.swaps = tx;
        receivers.push(rx);
    }
    host.config_changed(&cfg, false, None);
    assert!(receivers[0].incoming.is_empty());
    assert!(!host.config_changed(&cfg, true, None));
    assert!(receivers[0].incoming.is_empty());
    write_reload_test_ir(&ir, 0.25);
    assert!(host.config_changed(&cfg, true, None));
    let offer = receivers[0].incoming.pop().unwrap();
    assert_eq!(offer.identity, PlaybackIdentity { open: 1, config: 1 });
    assert_eq!(
        host.by_device[calibrated]
            .status
            .config_generation
            .load(Ordering::Acquire),
        1
    );
    assert!(receivers[1].incoming.is_empty());
    assert!(!host.config_changed(&cfg, true, None));
    assert!(receivers[0].incoming.is_empty());

    // The file is unchanged since the offer, but the RT chain rejected it.
    host.by_device[calibrated].status.reject(offer.identity);
    assert!(host.config_changed(&cfg, true, None));
    let retry = receivers[0].incoming.pop().unwrap();
    assert_eq!(retry.identity, PlaybackIdentity { open: 1, config: 2 });
    assert!(receivers[1].incoming.is_empty());
    std::fs::remove_file(&ir).unwrap();
    std::fs::remove_dir(ir.parent().unwrap()).unwrap();
}

#[cfg(test)]
#[test]
fn reediting_a_follower_retries_the_displaced_landing() {
    let device = "hw:CARD=USB,DEV=0";
    let mut cfg = EngineConfig::default();
    cfg.outputs.followers.push(FollowerConfig::new(device));
    let mut host = FollowerHost::new(
        Arc::new(|_, _, _, _, _, _, _| panic!("reopening builds the new chain")),
        Arc::new(|_, _| RateRatio::integer(4)),
    );
    host.insert_idle(device, &cfg, None);
    *host.by_device[device].opened.lock().unwrap() = Some(OpenedAt {
        graph_rate: 48_000,
        ratio: RateRatio::integer(2),
        format: SampleFormat::S32,
        open_generation: 1,
        landing_displaced: true,
        pcm_period_frames: 1024,
    });
    cfg.chain.upsampler.target = audivane_protocol::RateTarget::Ratio(4);
    host.config_changed(&cfg, false, None);
    assert!(host.by_device[device].controls.take_reopen());
}

#[cfg(test)]
#[test]
fn assigned_follower_worker_waits_for_the_pcm_write_barrier() {
    let device = "hw:CARD=USB,DEV=0";
    let mut host = FollowerHost::new(
        Arc::new(|_, _, _, _, _, _, _| panic!("the PCM loop builds after a reopen")),
        Arc::new(|_, _| RateRatio::ONE),
    );
    host.insert_idle(device, &EngineConfig::default(), None);
    let h = &host.by_device[device];
    *h.opened.lock().unwrap() = Some(OpenedAt {
        graph_rate: 48_000,
        ratio: RateRatio::ONE,
        format: SampleFormat::S32,
        open_generation: 1,
        landing_displaced: false,
        pcm_period_frames: 1024,
    });
    h.status.set_state(FollowerState::Locked);
    h.status.audible.store(true, Ordering::Relaxed);

    let pool = audivane_dsp_core::chain::workers::LanePool::spawn(1, |_| ()).unwrap();
    assert!(pool.wait_started(Duration::from_secs(2)));
    let worker = Arc::new(FollowerWorker::with_test_pool(pool));
    worker.set_test_realtime(false);
    host.parked_workers.push(worker);
    host.worker_order.push(device.to_string());
    host.reap();
    host.reap();
    let h = &host.by_device[device];
    let worker = h.config.lock().unwrap().worker.clone().unwrap();
    assert!(worker.pending_pickup());
    assert!(h.status.worker_pending.load(Ordering::Acquire));
    assert_eq!(h.status.config_generation.load(Ordering::Acquire), 0);
    assert!(!h.controls.take_reopen());

    // The PCM thread has written a buffer of successful audible periods.
    h.status.worker_can_reopen.store(true, Ordering::Release);
    host.reap();
    assert!(!host.by_device[device].controls.take_reopen());
    worker.set_test_realtime(true);
    host.reap();
    host.reap();
    let h = &host.by_device[device];
    assert!(h.controls.take_reopen());
    assert_eq!(h.status.config_generation.load(Ordering::Acquire), 1);
}

#[cfg(test)]
#[test]
fn governor_and_calibration_use_the_surviving_follower_identity_after_rollback() {
    use super::super::status::PeriodTiming;
    use crate::api::StageLoad;
    use crate::control::overload::class_ab::CapLanding;
    use crate::engine::measure::{ArmGuard, MeasureDevice, Revision};
    use audivane_protocol::ipc::{ClassAbWorkCap, MeasureChain};

    let device = "hw:CARD=USB,DEV=0";
    let mut host = FollowerHost::new(
        Arc::new(|_, _, _, _, _, _, _| {
            panic!("the governor must not rebuild the rejected request")
        }),
        Arc::new(|_, _| RateRatio::ONE),
    );
    host.insert_idle(device, &EngineConfig::default(), None);
    let status = host.by_device[device].status.clone();
    *host.by_device[device].opened.lock().unwrap() = Some(OpenedAt {
        graph_rate: 48_000,
        ratio: RateRatio::ONE,
        format: SampleFormat::S32,
        open_generation: 1,
        landing_displaced: false,
        pcm_period_frames: 1024,
    });
    status.set_state(FollowerState::Locked);
    let playing = PlaybackIdentity { open: 1, config: 1 };
    let failed = PlaybackIdentity {
        config: 2,
        ..playing
    };
    status
        .config_generation
        .store(failed.config, Ordering::Release);
    status.publish_playing(playing);
    status.reject(failed);
    host.reap();
    assert!(status.snapshot().error.unwrap().contains("previous chain"));

    let landing = CapLanding::follower(playing.bits());
    for _ in 0..10 {
        status
            .class_ab_cap
            .rendered(landing, ClassAbWorkCap::Extended, true);
        status.record_period_timing(
            playing,
            PeriodTiming {
                load: 1.1,
                stages: StageLoad {
                    upsampler: 0.05,
                    circuit: 0.9,
                    class_ab: 0.82,
                },
                reduced: false,
            },
        );
        host.govern_solver_rates(48_000);
    }
    assert_eq!(
        status.class_ab_cap.desired(landing),
        ClassAbWorkCap::Reduced
    );
    status
        .class_ab_cap
        .rendered(landing, ClassAbWorkCap::Reduced, false);
    status
        .class_ab_cap
        .acknowledge(landing, ClassAbWorkCap::Reduced);
    assert_eq!(
        status.snapshot().class_ab_work_cap,
        Some(ClassAbWorkCap::Reduced)
    );

    let revision = Arc::new(Revision::default());
    let job = Arc::new(MeasureJob::new(
        MeasureChain::Active,
        true,
        0.0,
        0,
        48_000,
        vec![MeasureDevice::new(
            Some(device.into()),
            48_000,
            48_000,
            vec![(0, vec![0.1])],
            0,
        )],
    ));
    job.arm_guard
        .set(ArmGuard {
            epoch: revision.epoch(),
            revision,
            pending_main_swap: Arc::default(),
            calibration: true,
        })
        .unwrap();
    assert!(
        host.post_measurement(&job)
            .unwrap_err()
            .contains("rejected")
    );
    let repaired = PlaybackIdentity {
        config: 3,
        ..playing
    };
    status
        .config_generation
        .store(repaired.config, Ordering::Release);
    status.publish_playing(repaired);
    host.reap();
    assert!(host.post_measurement(&job).is_ok());
    assert!(status.snapshot().error.is_none());
}

#[cfg(test)]
#[test]
fn a_same_landing_follower_edit_publishes_its_prebuilt_chain() {
    let device = "hw:CARD=USB,DEV=0";
    let ratio = RateRatio::integer(2);
    let upsampler = |taps| {
        audivane_dsp_core::upsampling::resample::ManualConfig {
            target: audivane_protocol::RateTarget::Ratio(2),
            taps,
            ..Default::default()
        }
        .into_upsampler_config()
        .unwrap()
    };
    let mut cfg = EngineConfig {
        chain: audivane_protocol::ChainConfig::neutral(),
        ..Default::default()
    };
    cfg.chain.upsampler = upsampler(511);
    let mut follower = FollowerConfig::new(device);
    follower.chain_patch = Some(serde_json::json!({ "eq": { "preamp_db": -6.0 } }));
    cfg.outputs.followers.push(follower);
    let building = Arc::new(AtomicBool::new(false));
    let gate = building.clone();
    let mut host = FollowerHost::with_ladder(
        Arc::new(|_, _, _, _, _, _, _| panic!("construction under the builder lock")),
        Arc::new(move |_, _| ratio),
        Arc::new(move |_, _, _| {
            assert!(
                gate.load(Ordering::Relaxed),
                "ladder search under the builder lock"
            );
            vec![ratio]
        }),
    );
    let caps = Arc::new(DeviceCapabilities {
        device: device.into(),
        ..Default::default()
    });
    host.insert_idle(device, &cfg, Some(caps.clone()));
    let (tx, mut rx) = chain_swaps();
    let h = host.by_device.get_mut(device).unwrap();
    h.swaps = tx;
    let at = OpenedAt {
        graph_rate: 48_000,
        ratio,
        format: SampleFormat::S32,
        open_generation: 1,
        landing_displaced: false,
        pcm_period_frames: 1024,
    };
    *h.opened.lock().unwrap() = Some(at);

    cfg.chain.upsampler = upsampler(1023);
    let mut builds = host.capture_builds(&cfg);
    let plan = crate::api::RatePlan::default();
    building.store(true, Ordering::Relaxed);
    builds.build(&plan, &plan);
    building.store(false, Ordering::Relaxed);
    assert!(rx.incoming.is_empty());
    assert!(host.builds_still_fit(&builds));
    let h = &host.by_device[device];
    *h.opened.lock().unwrap() = Some(OpenedAt {
        pcm_period_frames: 512,
        ..at
    });
    assert!(!host.builds_still_fit(&builds));
    *h.opened.lock().unwrap() = Some(at);
    h.status.set_caps(Arc::new(DeviceCapabilities {
        rate_max: 96_000,
        ..(*caps).clone()
    }));
    assert!(!host.builds_still_fit(&builds));
    h.status.set_caps(caps);
    assert!(host.builds_still_fit(&builds));

    cfg.volume.volume_db = -25.0;
    host.config_changed(&cfg, false, Some(&mut builds));
    let offered = rx.incoming.pop().unwrap();
    assert_eq!(offered.identity, PlaybackIdentity { open: 1, config: 1 });
    assert_eq!(
        host.by_device[device]
            .config
            .lock()
            .unwrap()
            .config
            .volume
            .volume_db,
        -25.0,
    );
}

#[test]
fn saved_match_output_uses_the_followers_predicted_reopen_rate() {
    let device = "hw:CARD=USB,DEV=0";
    let mut cfg = EngineConfig::default();
    cfg.outputs.followers.push(FollowerConfig::new(device));
    let mut host = FollowerHost::new(
        Arc::new(|_, _, _, _, _, _, _| unreachable!()),
        Arc::new(|_, _| RateRatio::integer(4)),
    );
    host.insert_idle(device, &cfg, None);
    let opened = &host.by_device[device].opened;
    *opened.lock().unwrap() = Some(OpenedAt {
        graph_rate: 48_000,
        ratio: RateRatio::ONE,
        format: SampleFormat::S32,
        open_generation: 1,
        landing_displaced: false,
        pcm_period_frames: 1024,
    });
    let graph = crate::engine::validation::match_output_amp(false);
    cfg.outputs.followers[0].chain_patch = Some(serde_json::json!({"harmonics":graph}));
    let err = host.validate_fixed_circuits(&cfg).unwrap_err();
    assert!(
        err.contains(device) && err.contains("Standard solver tier"),
        "{err}"
    );
    opened.lock().unwrap().as_mut().unwrap().landing_displaced = true;
    host.validate_fixed_circuits(&cfg).unwrap();
}
