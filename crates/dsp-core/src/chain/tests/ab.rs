//! A/B gains, crossfades, taps and latency alignment.

use super::{AbChain, Chain, ChainConfig, RateRatio, Side, quiet_output, spec};
use crate::level::ab_level::AbLevel;
use audivane_protocol::RateTarget;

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
fn unselected_codec_fault_cancels_measurement_and_mutes_until_reset() {
    use crate::level::gain::StereoGainRamp;
    use audivane_protocol::{CodecConfig, DitherKind, LimiterMode};

    let mut a = ChainConfig::neutral();
    a.limiter.mode = LimiterMode::Limit;
    a.output.dither = DitherKind::Tpdf;
    let mut b = a.clone();
    b.output.bits = 16;
    b.output.dither = DitherKind::Shaped;
    b.codec = Some(CodecConfig {
        kind: audivane_protocol::LiveCodec::Opus,
        enabled: true,
        kbps: 128,
    });
    let mut pair = AbChain::new(spec(a, 2, 512), spec(b, 2, 512), AbLevel::fixed(0.)).unwrap();
    assert!(pair.compares_output());
    assert_eq!(pair.tail_out_frames(), pair.latency_out_frames());
    pair.set_measure_epoch(7);
    let mut out = [0; 1024];
    let mut tap = [0.; 1024];
    let mut gain = StereoGainRamp::unity(48_000);
    let mut input = [0.25; 1024];
    for _ in 0..24 {
        pair.process_f32(&input, &mut out);
    }
    assert!(out.iter().any(|&x| x != 0));
    assert!(pair.pop_measure_hop().is_some());
    input[1023] = f32::NAN;
    for side in [Side::A, Side::B] {
        pair.select(side, 0);
        tap.fill(1.);
        out.fill(1);
        pair.process_f32_with_gain_tapped(&input, &mut out, &mut gain, Some(&mut tap));
        assert!(pair.codec_fault());
        assert!(out.iter().all(|&x| x == 0));
        assert!(tap.iter().all(|&x| x == 0.));
        assert!(pair.pop_measure_hop().is_none());
        input.fill(0.25);
        pair.set_measure_epoch(8);
    }
    pair.reset_to(19);
    assert!(!pair.codec_fault());
    for _ in 0..12 {
        pair.process_f32(&input, &mut out);
    }
    assert!(out.iter().any(|&x| x != 0));
    assert!(pair.pop_measure_hop().is_none());
}

#[test]
fn new_codec_needs_warmup_on_either_side_of_a_single_handover() {
    let plain = spec(ChainConfig::neutral(), 2, 512);
    let mut opus = plain.clone();
    opus.config.codec = Some(audivane_protocol::CodecConfig {
        kind: audivane_protocol::LiveCodec::Opus,
        enabled: true,
        kbps: 96,
    });
    for (a, b) in [(plain.clone(), opus.clone()), (opus, plain.clone())] {
        let mut pair = AbChain::new(a, b, AbLevel::fixed(0.)).unwrap();
        let mut single = Chain::new(plain.clone());
        assert!(!pair.inherit_filter_state_from_single(&mut single, usize::MAX));
    }
}
