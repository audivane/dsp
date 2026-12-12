//! Input high-pass state across chain handovers.

use super::{Chain, ChainConfig, quiet_output, spec};
use crate::chain::workers;
use crate::worker_gate;
use audivane_protocol::RateTarget;
use std::sync::Arc;

/// `system` as the app loads it (its id kept) with every fitted device on
/// its Approximation, at unity, with `edit` applied.
fn approximations(
    system: &str,
    edit: impl Fn(&mut audivane_protocol::HarmonicsConfig),
) -> audivane_protocol::HarmonicsConfig {
    use audivane_protocol::{AmpProtection, HarmonicsDeviceKind, HarmonicsModelKind};

    let mut h = audivane_protocol::harmonics_system(system)
        .unwrap()
        .to_config();
    h.enabled = true;
    h.system = Some(system.into());
    h.volume_db = Some(0.0);
    h.amp_protection = AmpProtection::Off;
    for device in &mut h.devices {
        if let HarmonicsDeviceKind::Amplifier(amp) = &mut device.kind {
            assert!(
                amp.approximation
                    .as_ref()
                    .unwrap()
                    .input_high_pass
                    .is_some()
            );
            amp.active_model = HarmonicsModelKind::Approximation;
        }
    }
    edit(&mut h);
    h
}

/// Hand a chain of `playing`, settled on a held offset (0.1 and -0.2 FS),
/// over to one of `next` by `mode` ("warm", "take", "overlap" or "cold"),
/// on channel workers if `split`. The largest output of the next 500 ms.
/// A cold start takes nothing from the playing chain, so it skips settling
/// one.
fn handed_over_peak(
    playing: &audivane_protocol::HarmonicsConfig,
    next: &audivane_protocol::HarmonicsConfig,
    mode: &str,
    split: bool,
) -> f64 {
    const BLOCK: usize = 480;
    let build = |h: &audivane_protocol::HarmonicsConfig| {
        Chain::new(spec(
            ChainConfig {
                harmonics: Some(h.clone()),
                output: quiet_output(),
                ..ChainConfig::neutral()
            },
            2,
            BLOCK,
        ))
    };
    if mode == "cold" {
        assert!(!split);
        return held_offset_peak(&mut build(next), BLOCK, 50);
    }
    let (mut old, mut new) = (build(playing), build(next));
    if split {
        let pool = high_pass_test_pool(1);
        // Either may decline if its Harmonics runs whole.
        old.attach_workers(&pool);
        new.attach_workers(&pool);
    }
    held_offset_peak(&mut old, BLOCK, 1_200);
    assert!(
        held_offset_peak(&mut old, BLOCK, 1) < 1e-3,
        "the playing chain has settled"
    );
    assert_eq!(old.worker_late_blocks(), 0, "settling must render");
    match mode {
        "warm" => assert!(new.inherit_filter_state(&mut old, usize::MAX)),
        "take" => assert!(new.take_input_filter_state(&mut old)),
        "overlap" => assert!(new.take_stage_overlap_input_state(&mut old).is_some()),
        _ => unreachable!(),
    }
    let peak = held_offset_peak(&mut new, BLOCK, 50);
    assert_eq!(new.worker_late_blocks(), 0, "verification must render");
    peak
}

/// A live rebuild carries an Approximation's input high-pass, so a held
/// offset the playing chain has settled stays settled, where a fresh
/// chain passes it again from rest (review: 0.1 FS through
/// `tube_output_stage` after a layer amount edit).
#[test]
fn a_rebuild_keeps_the_settled_input_high_pass() {
    use audivane_protocol::{HarmonicsDeviceKind, HarmonicsLayer};

    let playing = approximations("tube_output_stage", |_| {});
    let edited = approximations("tube_output_stage", |h| {
        for device in &mut h.devices {
            if let HarmonicsDeviceKind::Amplifier(amp) = &mut device.kind {
                let fit = amp.approximation.as_mut().unwrap();
                let HarmonicsLayer::Chebyshev(curve) = &mut fit.layers[0] else {
                    unreachable!()
                };
                curve.amount *= 0.9;
            }
        }
    });
    assert!(handed_over_peak(&playing, &edited, "warm", false) < 2e-3);
    assert!(handed_over_peak(&playing, &edited, "cold", false) > 0.05);
}

/// The filters pair by device, not by place in the path (review: moving
/// the volume off the first preamp's pot removes a stage before the
/// devices, and the second preamp took the first one's state, 0.2 FS).
#[test]
fn a_rebuild_that_moves_a_device_keeps_its_input_high_pass() {
    use audivane_protocol::HarmonicsVolumePosition;

    let digital = approximations("tube_preamps_class_a", |_| {});
    let pot = approximations("tube_preamps_class_a", |h| {
        h.volume_position = HarmonicsVolumePosition::Device {
            device: "first_preamp".into(),
        };
    });
    for (playing, next) in [(&pot, &digital), (&digital, &pot)] {
        let warm = handed_over_peak(playing, next, "warm", false);
        assert!(warm < 2e-3, "{warm}");
    }
    assert!(handed_over_peak(&pot, &digital, "cold", false) > 0.05);
}

/// A small corner change (a refit of the same circuit) carries the
/// playing state on every handover path, on channel workers too (review:
/// 0.6356 to 0.6366 Hz woke a 0.1 FS offset); a large one starts at rest.
#[test]
fn a_refit_corner_keeps_the_held_offset() {
    use audivane_protocol::HarmonicsDeviceKind;

    let playing = approximations("tube_output_stage", |_| {});
    let corner = |hz: f64| {
        approximations("tube_output_stage", |h| {
            for device in &mut h.devices {
                if let HarmonicsDeviceKind::Amplifier(amp) = &mut device.kind {
                    let fit = amp.approximation.as_mut().unwrap();
                    fit.input_high_pass.as_mut().unwrap().corners_hz[0] = hz;
                }
            }
        })
    };
    for split in [false, true] {
        for mode in ["warm", "take", "overlap"] {
            let peak = handed_over_peak(&playing, &corner(0.6356 + 0.001), mode, split);
            assert!(peak < 2e-3, "{mode} split={split}: {peak}");
        }
    }
    let far = handed_over_peak(&playing, &corner(0.01), "warm", false);
    assert!(far > 0.05, "a large change starts at rest: {far}");
    assert!(handed_over_peak(&playing, &corner(0.6356 + 0.001), "cold", false) > 0.05);
}

/// A preset switch starts at rest, as the circuits do, though both
/// systems name their amp `power` with the same corners (review: a switch
/// between two systems' `power` amps carried one amp's state into the
/// other).
#[test]
fn a_preset_switch_starts_the_input_high_pass_at_rest() {
    let playing = approximations("class_a_ss_amp", |_| {});
    let next = approximations("tube_preamps_class_a", |_| {});
    let warm = handed_over_peak(&playing, &next, "warm", false);
    let cold = handed_over_peak(&playing, &next, "cold", false);
    assert_eq!(warm, cold);
    // The same amp in a graph edited from it keeps its state.
    let edited = approximations("class_a_ss_amp", |h| {
        for device in &mut h.devices {
            if let audivane_protocol::HarmonicsDeviceKind::Amplifier(amp) = &mut device.kind {
                let fit = amp.approximation.as_mut().unwrap();
                if let audivane_protocol::HarmonicsLayer::Chebyshev(curve) = &mut fit.layers[0] {
                    curve.amount *= 0.9;
                }
            }
        }
    });
    assert!(handed_over_peak(&playing, &edited, "warm", false) < 2e-3);
}

/// Unnamed graphs (no `system`) pair by the fit's circuit too (review: an
/// unnamed `pp_triode_amp` then an unnamed `set_amp_cancel`, both `power`
/// at 0.05 Hz, carried one amp's state into the other).
#[test]
fn unnamed_graphs_do_not_pair_unrelated_amps() {
    let playing = approximations("pp_triode_amp", |h| h.system = None);
    let next = approximations("set_amp_cancel", |h| h.system = None);
    assert_eq!(
        handed_over_peak(&playing, &next, "warm", false),
        handed_over_peak(&playing, &next, "cold", false)
    );
    // A refit of the same unnamed circuit still keeps its state.
    let refit = approximations("pp_triode_amp", |h| {
        h.system = None;
        for device in &mut h.devices {
            if let audivane_protocol::HarmonicsDeviceKind::Amplifier(amp) = &mut device.kind
                && let Some(hp) = amp
                    .approximation
                    .as_mut()
                    .and_then(|fit| fit.input_high_pass.as_mut())
            {
                hp.corners_hz[0] *= 1.002;
            }
        }
    });
    let warm = handed_over_peak(&playing, &refit, "warm", false);
    let same = handed_over_peak(&playing, &playing, "warm", false);
    assert!((warm - same).abs() < 1e-4, "{warm} vs {same}");
    assert!(handed_over_peak(&playing, &refit, "cold", false) > 0.05);
}

fn high_pass_placement_configs() -> [audivane_protocol::HarmonicsConfig; 2] {
    use audivane_protocol::{HarmonicsDeviceKind, HarmonicsLayer};

    let with_sag = approximations("tube_pre_ss_power", |_| {});
    let without_sag = approximations("tube_pre_ss_power", |h| {
        let power = h.devices.iter_mut().find(|d| d.id == "power").unwrap();
        let HarmonicsDeviceKind::Amplifier(amp) = &mut power.kind else {
            unreachable!()
        };
        for layer in &mut amp.approximation.as_mut().unwrap().layers {
            if let HarmonicsLayer::Chebyshev(layer) = layer {
                layer.sag = None;
            }
        }
    });
    [with_sag, without_sag]
}

fn held_offset_peak(chain: &mut Chain, block: usize, blocks: usize) -> f64 {
    let input = [0.1_f32, -0.2].repeat(block);
    let mut out = vec![0; chain.max_output_frames() * 2];
    let mut peak = 0.0_f64;
    for _ in 0..blocks {
        let samples = chain.output_frames(block) * 2;
        chain.process_f32(&input, &mut out[..samples]);
        for &v in &out[..samples] {
            peak = peak.max((f64::from(v) / 2_147_483_648.0).abs());
        }
    }
    peak
}

fn high_pass_test_pool(workers: usize) -> Arc<workers::LanePool> {
    use std::time::Duration;

    let pool = workers::LanePool::spawn(workers, |_| ()).unwrap();
    assert!(pool.wait_started(Duration::from_secs(2)));
    pool.set_min_wait(Duration::from_secs(5));
    pool
}

/// An edit that moves Harmonics between the whole stage and per-channel
/// workers keeps the unchanged preamp's filter.
#[test]
fn a_placement_change_keeps_the_input_high_pass() {
    const BLOCK: usize = 480;
    let configs = high_pass_placement_configs();
    let build = |side: usize| {
        Chain::new(spec(
            ChainConfig {
                harmonics: Some(configs[side].clone()),
                output: quiet_output(),
                ..ChainConfig::neutral()
            },
            2,
            BLOCK,
        ))
    };
    let pool = high_pass_test_pool(1);
    for (from, to) in [(0, 1), (1, 0)] {
        let (mut old, mut new) = (build(from), build(to));
        assert_eq!(old.attach_workers(&pool), from == 1);
        assert_eq!(new.attach_workers(&pool), to == 1);
        held_offset_peak(&mut old, BLOCK, 1_200);
        assert!(held_offset_peak(&mut old, BLOCK, 1) < 1e-3);
        assert_eq!(old.worker_late_blocks(), 0, "settling must render");
        assert!(new.inherit_filter_state(&mut old, usize::MAX));
        let peak = held_offset_peak(&mut new, BLOCK, 50);
        assert_eq!(new.worker_late_blocks(), 0, "verification must render");
        assert!(peak < 2e-3, "placement {from} to {to}: {peak}");
    }
    let mut cold = build(1);
    assert!(cold.attach_workers(&pool));
    assert!(held_offset_peak(&mut cold, BLOCK, 50) > 0.05);
    assert_eq!(cold.worker_late_blocks(), 0);
}

/// At 44.1 kHz, whole and with the upsampler overlap; the 384 kHz cells
/// (the same paths, 2.3 M frames) run under `qualification`.
#[test]
fn a_missed_worker_deadline_keeps_the_input_high_pass() {
    assert_missed_deadline_keeps_the_input_high_pass(&[(44_100, false), (44_100, true)]);
}

#[cfg(feature = "qualification")]
#[test]
fn qualification_a_missed_worker_deadline_keeps_the_input_high_pass_at_384k() {
    assert_missed_deadline_keeps_the_input_high_pass(&[(384_000, false), (384_000, true)]);
}

fn assert_missed_deadline_keeps_the_input_high_pass(cells: &[(u32, bool)]) {
    use std::time::Duration;
    use worker_gate::{pausable_pool, worker_fence};

    let [with_sag, without_sag] = high_pass_placement_configs();
    let mut upsampler = crate::upsampling::resample::ManualConfig {
        target: RateTarget::Ratio(2),
        taps: 64,
        ..Default::default()
    }
    .into_upsampler_config()
    .unwrap();
    for &(harmonics_rate, overlap) in cells {
        let sample_rate = if overlap {
            harmonics_rate / 2
        } else {
            harmonics_rate
        };
        let block = sample_rate as usize / 100;
        upsampler.target = if overlap {
            RateTarget::Ratio(2)
        } else {
            RateTarget::Off
        };
        let build = |harmonics: &audivane_protocol::HarmonicsConfig| {
            let config = ChainConfig {
                harmonics: Some(harmonics.clone()),
                output: quiet_output(),
                upsampler: upsampler.clone(),
                ..ChainConfig::neutral()
            };
            let mut spec = spec(config, 2, block);
            spec.sample_rate = sample_rate;
            let chain = Chain::new(spec);
            assert_eq!(chain.output_rate(), harmonics_rate);
            chain
        };
        let (pool, armed, release) = pausable_pool();
        let up_pool = overlap.then(|| high_pass_test_pool(2));
        let mut old = build(&without_sag);
        assert!(old.attach_workers(&pool));
        if let Some(up_pool) = &up_pool {
            assert!(old.enable_stage_overlap(up_pool, block));
        }

        let fresh = || {
            let mut chain = build(&with_sag);
            if overlap {
                // Match the outgoing upsampler's held input while keeping
                // the incoming Harmonics filters at rest for the handover.
                let harmonics = chain.pipeline.harmonics.take();
                held_offset_peak(&mut chain, block, 4);
                chain.pipeline.harmonics = harmonics;
            }
            chain
        };
        let (mut new, mut cold) = (fresh(), fresh());
        held_offset_peak(&mut old, block, 600);
        assert!(held_offset_peak(&mut old, block, 1) < 1e-3);
        assert_eq!(old.worker_late_blocks(), 0);

        // Give the overlap's upsampler lanes time to return. The gate
        // holds the Harmonics job through the timeout and the handover.
        worker_fence(&pool, 0, Some(armed));
        pool.set_min_wait(if overlap {
            Duration::from_millis(250)
        } else {
            Duration::ZERO
        });
        assert_eq!(held_offset_peak(&mut old, block, 1), 0.0);
        assert_eq!(old.worker_late_blocks(), 1);
        let right_out = |chain: &Chain| {
            let split = chain.pipeline.split.as_ref().unwrap();
            if let Some(overlap) = &split.overlap {
                !overlap.jobs.as_ref().unwrap()[1].is_idle()
            } else {
                !split.lanes[1].is_idle()
            }
        };
        assert!(right_out(&old));
        assert!(new.inherit_filter_state(&mut old, usize::MAX));
        let first = held_offset_peak(&mut new, block, 1);
        assert!(right_out(&old));
        drop(release);

        let peak = first.max(held_offset_peak(&mut new, block, 49));
        assert!(
            peak < 2e-3,
            "{harmonics_rate} Hz, overlap={overlap}: {peak}"
        );
        assert!(held_offset_peak(&mut cold, block, 50) > 0.05);
    }
}
