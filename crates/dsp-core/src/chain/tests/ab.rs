//! A/B gains, crossfades, taps and latency alignment.

use super::{AbChain, Chain, ChainConfig, ChainSpec, RateRatio, Side, quiet_output, spec};
use crate::level::ab_level::{AbLevel, AbOffset};
use crate::stereo::binaural::{BinauralPosition, BinauralSet};
use audivane_protocol::{CrossfeedMode, RateTarget};

#[test]
fn ab_live_tap_keeps_the_side_with_harmonics() {
    let with = ChainConfig {
        harmonics: Some(audivane_protocol::HarmonicsConfig {
            enabled: true,
            ..Default::default()
        }),
        ..ChainConfig::neutral()
    };
    let mut without = ChainConfig::neutral();
    // Not passthrough, so both sides run the f64 path.
    without.upsampler.target = RateTarget::Ratio(1);
    let x: Vec<f32> = (0..128).map(|n| 0.5 * ((n as f32) * 0.37).sin()).collect();
    let mut out = vec![0i32; 128];
    // (A, B, side selected) -> the side tapped (`None`: no stage).
    let cases = [
        (&with, &without, Side::A, Some(0u8)),
        (&with, &without, Side::B, Some(0)),
        (&without, &with, Side::A, Some(1)),
        (&with, &with, Side::B, Some(1)),
        (&without, &without, Side::B, None),
    ];
    for (a, b, side, want) in cases {
        let mut ab = AbChain::new(
            spec(a.clone(), 2, 64),
            spec(b.clone(), 2, 64),
            AbLevel::fixed(0.0),
        )
        .unwrap();
        ab.set_harmonics_tap(true);
        ab.select(side, 0);
        ab.process_f32(&x, &mut out);
        assert_eq!(ab.has_harmonics(), want.is_some(), "{side:?} {want:?}");
        assert_eq!(ab.harmonics_tap().map(|t| t.side), want, "{side:?}");
    }
}

#[test]
fn ab_applies_never_boost_gains_and_ramps_changes() {
    let config = ChainConfig {
        output: quiet_output(),
        ..ChainConfig::neutral()
    };
    let peak = |out: &[i32]| out.iter().map(|s| (*s as f64).abs()).fold(0.0, f64::max);
    let level_db = |p: f64| 20.0 * (p / (0.25 * 2_147_483_648.0)).log10();
    let frames = 32;
    let input = vec![0.25f32; frames * 2];
    let mut out = vec![0i32; frames * 2];
    // (offset, A's level, B's level): the louder side is cut, nothing
    // is raised.
    for (offset, want_a, want_b) in [(-6.0, 0.0, -6.0), (6.0, -6.0, 0.0), (0.0, 0.0, 0.0)] {
        let mut ab = AbChain::new(
            spec(config.clone(), 2, 64),
            spec(config.clone(), 2, 64),
            AbLevel::fixed(offset),
        )
        .unwrap();
        assert_eq!(ab.current(), Side::A);
        assert_eq!(ab.level_offset_db(), offset);
        let g = ab.gains();
        assert_eq!(
            (g.gain_a_db, g.gain_b_db, g.headroom_db),
            (want_a, want_b, 0.0)
        );
        assert_eq!(ab.output_rate(), 48_000);
        assert_eq!(ab.ratio(), RateRatio::integer(1));
        ab.process_f32(&input, &mut out);
        assert!((level_db(peak(&out)) - want_a).abs() < 1e-3, "{offset}: A");
        ab.select(Side::B, 0);
        assert_eq!(ab.current(), Side::B);
        ab.process_f32(&input, &mut out);
        assert!((level_db(peak(&out)) - want_b).abs() < 1e-3, "{offset}: B");
    }

    // A new offset ramps over 50 ms (2400 frames): never a step.
    let mut ab = AbChain::new(
        spec(config.clone(), 2, 64),
        spec(config, 2, 64),
        AbLevel::fixed(-6.0),
    )
    .unwrap();
    ab.select(Side::B, 0);
    ab.process_f32(&input, &mut out);
    ab.set_level_offset_db(0.0);
    let mut last = peak(&out);
    let mut largest_step: f64 = 0.0;
    for _ in 0..(2400 / frames + 2) {
        ab.process_f32(&input, &mut out);
        for f in out.as_chunks::<2>().0 {
            let v = f64::from(f[0]);
            largest_step = largest_step.max((v - last).abs());
            last = v;
        }
    }
    assert!(
        level_db(last).abs() < 1e-3,
        "after the ramp: {}",
        level_db(last)
    );
    // 6 dB over 2400 frames on a 0.25 DC: under 0.0001 of full scale.
    assert!(largest_step / 2_147_483_648.0 < 1e-4, "step {largest_step}");
}

#[test]
fn ab_crossfade_is_click_free_and_equal_gain() {
    let config = ChainConfig {
        output: quiet_output(),
        ..ChainConfig::neutral()
    };
    let mut ab = AbChain::new(
        spec(config.clone(), 1, 64),
        spec(config, 1, 64),
        AbLevel::fixed(0.0),
    )
    .unwrap();
    let frames = 64;
    let input = vec![0.5f32; frames];
    let mut out = vec![0i32; frames];
    ab.process_f32(&input, &mut out);
    ab.select(Side::B, 40);
    ab.process_f32(&input, &mut out);
    // Equal-gain mixing of two identical signals keeps the level constant
    // through the fade: no dip and no jump.
    for (i, &sample) in out.iter().enumerate() {
        let value = sample as f64 / 2_147_483_648.0;
        assert!((value - 0.5).abs() < 2e-6, "sample {i} jumped to {value}");
    }
    assert_eq!(ab.current(), Side::B);
}

#[test]
fn ab_time_aligns_different_latencies() {
    // Two upsamplers with different kernel lengths: same ratio, different
    // latency, so one side must be delayed.
    let a = ChainConfig {
        upsampler: crate::upsampling::resample::ManualConfig {
            target: RateTarget::Ratio(2),
            taps: 512,
            ..Default::default()
        }
        .into_upsampler_config()
        .unwrap(),
        output: quiet_output(),
        ..ChainConfig::neutral()
    };
    let b = ChainConfig {
        upsampler: crate::upsampling::resample::ManualConfig {
            target: RateTarget::Ratio(2),
            taps: 2048,
            ..Default::default()
        }
        .into_upsampler_config()
        .unwrap(),
        output: quiet_output(),
        ..ChainConfig::neutral()
    };

    let chain_a = Chain::new(spec(a.clone(), 1, 32));
    let chain_b = Chain::new(spec(b.clone(), 1, 32));
    let expected = chain_a
        .latency_out_frames()
        .max(chain_b.latency_out_frames());
    let mut ab = AbChain::new(spec(a, 1, 32), spec(b, 1, 32), AbLevel::fixed(0.0)).unwrap();
    assert_eq!(ab.latency_out_frames(), expected);
    assert_eq!(ab.ratio(), RateRatio::integer(2));

    // A block of silence must stay silent on both sides.
    let mut out = vec![0i32; 64];
    ab.process_f32(&[0.0; 32], &mut out);
    assert!(out.iter().all(|&s| s == 0));
    ab.select(Side::B, 8);
    ab.reset();
    ab.process_f32(&[0.0; 32], &mut out);
    assert!(out.iter().all(|&s| s == 0));
}

#[test]
fn room_latency_is_independent_of_callback_capacity_and_ab_shares_bundle_origin() {
    let room = |lead: Option<u32>, capacity: usize| {
        let mut config = ChainConfig::neutral();
        config.output = quiet_output();
        config
            .convolution
            .push(audivane_protocol::ConvolutionConfig {
                name: None,
                enabled: true,
                ir_path: Default::default(),
                gain_db: 0.0,
                matrix: None,
                calibration: true,
                ir_lead: lead.map(|frames| audivane_protocol::CalibrationIrLead {
                    frames,
                    rate: 48_000,
                }),
            });
        let mut taps = vec![0.0; 300 - lead.unwrap_or_default() as usize];
        *taps.last_mut().unwrap() = 0.125;
        ChainSpec {
            config,
            sample_rate: 48_000,
            channels: 1,
            max_block: capacity,
            irs: Some(crate::convolution::matrix::ConvIrs::Channels(vec![taps])),
        }
    };
    let block = crate::convolution::conv::ROOM_CONVOLUTION_BLOCK;
    for capacity in [64, 512, 1024] {
        assert_eq!(
            Chain::new(room(Some(20), capacity)).latency_out_frames(),
            block
        );
    }
    for (a, b) in [(Some(20), Some(90)), (Some(90), Some(20)), (Some(90), None)] {
        let render = |side| {
            let mut ab = AbChain::new(room(a, 1024), room(b, 1024), AbLevel::fixed(0.0)).unwrap();
            assert_eq!(
                ab.latency_out_frames(),
                block + a.unwrap_or_default().saturating_sub(b.unwrap_or_default()) as usize
            );
            ab.select(side, 0);
            let mut out = vec![0_i32; 1024];
            let mut input = vec![0.0; 1024];
            input[0] = 1.0;
            ab.process_f32(&input, &mut out);
            out.iter().position(|x| x.abs() > 100_000).unwrap()
        };
        let expected = block + 299 - a.unwrap_or_default().min(b.unwrap_or_default()) as usize;
        assert_eq!(render(Side::A), expected);
        assert_eq!(render(Side::B), expected);
    }
}

#[test]
fn estimate_gains_accepts_a_binaural_crossfeed_with_its_responses() {
    let pos = |az: f64| BinauralPosition {
        azimuth_deg: az,
        elevation_deg: 0.0,
        requested_azimuth_deg: az,
        requested_elevation_deg: 0.0,
        distance_deg: 0.0,
        distance_m: 1.4,
    };
    let set = BinauralSet {
        irs: [
            vec![0.5, 0.25, 0.0, 0.0],
            vec![0.1, 0.05, 0.0, 0.0],
            vec![0.1, 0.05, 0.0, 0.0],
            vec![0.5, 0.25, 0.0, 0.0],
        ],
        sample_rate: 48_000,
        left: pos(30.0),
        right: pos(-30.0),
        source: "test".into(),
        note: None,
    };
    let cfg = ChainConfig {
        crossfeed: Some(audivane_protocol::CrossfeedConfig {
            enabled: true,
            mode: CrossfeedMode::Binaural,
            ..Default::default()
        }),
        ..ChainConfig::neutral()
    };
    let level = AbLevel {
        offset: AbOffset::Analytic(crate::level::loudness::Weighting::A),
        headroom: audivane_protocol::ipc::AbHeadroom::Fixed { db: 0.0 },
    };
    let gains =
        AbChain::estimate_gains_with(&cfg, &cfg, 48_000, level, Some(&set), Some(&set)).unwrap();
    assert!(gains.offset_db.abs() < 1e-12, "{gains:?}");
    let mut trimmed = cfg.clone();
    let crossfeed = trimmed.crossfeed.as_mut().unwrap();
    crossfeed.binaural_left_trim_db = 6.0;
    crossfeed.binaural_right_trim_db = -3.0;
    let gains = AbChain::estimate_gains_with(&cfg, &trimmed, 48_000, level, Some(&set), Some(&set))
        .unwrap();
    // The two untrimmed ears have equal power at every frequency.
    let ratio = (10f64.powf(6.0 / 10.0) + 10f64.powf(-3.0 / 10.0)) / 2.0;
    assert!(
        (gains.offset_db + 10.0 * ratio.log10()).abs() < 1e-10,
        "{gains:?}"
    );
    let [a, b] = gains.peak_db.unwrap();
    assert!((b - a - 6.0).abs() < 1e-10, "{gains:?}");
    // Without the responses the estimate cannot run the stage.
    assert!(AbChain::estimate_gains(&cfg, &cfg, 48_000, level).is_err());
}

/// A split stereo chassis on side A keeps the shared channel worker while
/// side B's per-channel lanes use it too: B's lanes go out after A's
/// chassis solve, so A solves on the worker as it would alone.
#[cfg(feature = "test-worker-sync")]
#[test]
fn ab_chassis_keeps_the_worker_beside_split_lanes() {
    use crate::chain::workers::LanePool;
    use std::sync::atomic::Ordering::Relaxed;
    let pool = LanePool::spawn(1, |_| ()).unwrap();
    assert!(pool.wait_started(std::time::Duration::from_secs(10)));
    pool.synchronize_test_workers();
    let side = |id| {
        let harmonics = audivane_protocol::harmonics_system(id).unwrap().to_config();
        let config = ChainConfig {
            harmonics: Some(harmonics),
            ..ChainConfig::neutral()
        };
        spec(config, 2, 256)
    };
    let mut ab = AbChain::new(
        side("set_amp_cathode_bias"),
        side("set_amp"),
        AbLevel::fixed(0.0),
    )
    .unwrap();
    assert!(ab.attach_workers(&pool));
    assert!(ab.a.has_chassis_worker() && ab.b.split.is_some() && !ab.b.has_chassis_worker());
    let x: Vec<f32> = (0..512).map(|i| (0.01 * i as f32).sin() * 0.5).collect();
    let mut out = vec![0; 512];
    for block in 1..=8 {
        ab.process_f32(&x, &mut out);
        let replies = pool.stats().test_feedback_replies.load(Relaxed);
        assert!(replies >= block, "block {block}: {replies} replies");
    }
}
