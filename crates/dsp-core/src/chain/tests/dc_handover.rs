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

/// At 44.1 kHz, whole and with the upsampler overlap; the 384 kHz cells
/// (the same paths, 2.3 M frames) run under `qualification`.
#[test]
fn a_missed_worker_deadline_keeps_the_input_high_pass() {
    assert_missed_deadline_keeps_the_input_high_pass(&[(44_100, false), (44_100, true)]);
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
