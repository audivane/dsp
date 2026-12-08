//! Tests for single chains and A/B pairs.

use super::*;
use crate::ab_level::{AbLevel, AbOffset};
use crate::binaural::{BinauralPosition, BinauralSet};
use crate::db_to_lin;
use crate::dither::ClipStats;
use crate::gain::StereoGainRamp;
use audivane_protocol::{
    Band, CrossfeedMode, DitherKind, EqProfile, FilterType, OutputConfig, RateTarget,
};
use std::f64::consts::PI;

fn spec(config: ChainConfig, channels: usize, block: usize) -> ChainSpec {
    ChainSpec {
        config,
        sample_rate: 48_000,
        channels,
        max_block: block,
        irs: None,
    }
}

fn flat_profile(preamp_db: f64) -> EqProfile {
    EqProfile {
        name: "flat".into(),
        preamp_db,
        ..Default::default()
    }
}

fn quiet_output() -> OutputConfig {
    OutputConfig {
        bits: 32,
        dither: DitherKind::None,
    }
}

/// The planar f64 entry points (the processor's one-block handoff)
/// give bit for bit what the f32 ones give on the same samples, for a
/// passthrough chain, an EQ with dither, an integer and a rational
/// upsampler, and an A/B pair, over blocks of varying length, with the
/// taps compared too.
#[test]
fn planar_input_is_bit_identical_to_f32_input() {
    let eq = ChainConfig {
        eq: Some(EqProfile {
            name: "eq".into(),
            preamp_db: -3.0,
            bands: vec![Band {
                kind: FilterType::Peaking,
                freq_hz: 1000.0,
                gain_db: 2.0,
                q: 1.0,
                enabled: true,
            }],
            ..Default::default()
        }),
        output: OutputConfig {
            bits: 24,
            dither: DitherKind::Tpdf,
        },
        ..ChainConfig::neutral()
    };
    let mut up4 = eq.clone();
    up4.upsampler = crate::resample::ManualConfig {
        target: RateTarget::Ratio(4),
        taps: 256,
        ..Default::default()
    }
    .into_upsampler_config()
    .unwrap();
    let mut rational = eq.clone();
    rational.upsampler = crate::resample::ManualConfig {
        target: RateTarget::Rate(44_100),
        taps: 32,
        taps_unit: audivane_protocol::TapsUnit::Input,
        cutoff: 0.95,
        ..Default::default()
    }
    .into_upsampler_config()
    .unwrap();
    let configs = [ChainConfig::neutral(), eq.clone(), up4, rational];
    let blocks = [1usize, 7, 64, 333, 512, 0, 129];
    let channels = 2;
    let mut x = 0x1234_5678_u32;
    let mut noise = move || {
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        ((x as i32) >> 8) as f32 / 8_388_608.0 * 0.7
    };
    for config in configs {
        let mut a = Chain::new(spec(config.clone(), channels, 512));
        let mut b = Chain::new(spec(config.clone(), channels, 512));
        let mut ab_a = AbChain::new(
            spec(config.clone(), channels, 512),
            spec(eq.clone(), channels, 512),
            AbLevel::fixed(-1.0),
        )
        .ok();
        let mut ab_b = AbChain::new(
            spec(config.clone(), channels, 512),
            spec(eq.clone(), channels, 512),
            AbLevel::fixed(-1.0),
        )
        .ok();
        for (k, &n) in blocks.iter().cycle().take(40).enumerate() {
            let input: Vec<f32> = (0..n * channels).map(|_| noise()).collect();
            let planar: Vec<Vec<f64>> = (0..channels)
                .map(|c| (0..n).map(|i| f64::from(input[i * channels + c])).collect())
                .collect();
            let refs: Vec<&[f64]> = planar.iter().map(Vec::as_slice).collect();
            let n_out = a.output_frames(n);
            assert_eq!(n_out, b.output_frames(n));
            let (mut oa, mut ob) = (vec![0; n_out * channels], vec![0; n_out * channels]);
            let (mut ta, mut tb) = (vec![0.0; n_out * channels], vec![0.0; n_out * channels]);
            let mut ga = StereoGainRamp::unity(a.output_rate());
            let mut gb = StereoGainRamp::unity(b.output_rate());
            if k % 3 == 1 {
                ga.set_volume_targets(-6.0, 0.0, false, false, false, true);
                gb.set_volume_targets(-6.0, 0.0, false, false, false, true);
            }
            let sa = a.process_f32_with_gain_tapped(&input, &mut oa, &mut ga, Some(&mut ta));
            let sb =
                b.process_planar_with_gain_tapped(&refs, &mut ob, &mut gb, Some(&mut tb), true);
            assert_eq!(oa, ob, "block {k}");
            assert_eq!(
                ta.iter().map(|v| v.to_bits()).collect::<Vec<_>>(),
                tb.iter().map(|v| v.to_bits()).collect::<Vec<_>>()
            );
            assert_eq!(format!("{sa:?}"), format!("{sb:?}"));
            if let (Some(x), Some(y)) = (ab_a.as_mut(), ab_b.as_mut()) {
                let n_out = x.output_frames(n);
                let (mut oa, mut ob) = (vec![0; n_out * channels], vec![0; n_out * channels]);
                let mut ga = StereoGainRamp::unity(x.output_rate());
                let mut gb = StereoGainRamp::unity(y.output_rate());
                x.process_f32_with_gain_tapped(&input, &mut oa, &mut ga, None);
                y.process_planar_with_gain_tapped(&refs, &mut ob, &mut gb, None, true);
                assert_eq!(oa, ob, "A/B block {k}");
            }
        }
    }
}

#[test]
fn a_completed_late_follower_block_keeps_its_samples_and_history() {
    for expire_after_collection in [false, true] {
        check_late_follower_block(expire_after_collection);
    }
}

fn check_late_follower_block(expire_after_collection: bool) {
    use crate::workers::LanePool;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    const BLOCK: usize = 127;
    let mut config = ChainConfig {
        upsampler: crate::resample::ManualConfig {
            target: RateTarget::Rate(44_100),
            taps: 32,
            taps_unit: audivane_protocol::TapsUnit::Input,
            cutoff: 0.95,
            ..Default::default()
        }
        .into_upsampler_config()
        .unwrap(),
        output: quiet_output(),
        ..ChainConfig::neutral()
    };
    config
        .convolution
        .push(audivane_protocol::ConvolutionConfig {
            name: None,
            enabled: true,
            ir_path: "unused.wav".into(),
            gain_db: 0.0,
            matrix: None,
            calibration: false,
        });
    let mut ir = vec![0.0; BLOCK * 3];
    ir[0] = 0.5;
    ir[BLOCK + 11] = 0.25;
    ir[2 * BLOCK + 9] = 0.125;
    let spec = ChainSpec {
        irs: Some(vec![ir].into()),
        ..spec(config, 2, BLOCK)
    };
    let mut actual = Chain::new(spec.clone());
    let mut inline = Chain::new(spec);
    let pool = LanePool::spawn(1, |_| ()).unwrap();
    assert!(pool.wait_started(Duration::from_secs(2)));
    assert!(actual.attach_follower_workers(&pool, &Arc::new(AtomicBool::new(true))));

    let mut impulse = [0.0_f32; BLOCK * 2];
    impulse[..2].copy_from_slice(&[0.5, -0.25]);
    let mut first = vec![0; inline.output_frames(BLOCK) * 2];
    inline.process_f32(&impulse, &mut first);
    actual.process_f32(&impulse, &mut first);

    let window = Instant::now() + Duration::from_secs(5);
    actual.set_follower_worker_window(Some(window));
    for chain in [&mut inline, &mut actual] {
        for channel in &mut chain.pipeline.planar {
            channel[..BLOCK].fill(0.0);
        }
    }
    let want_frames = inline.pipeline.start(BLOCK, 0);
    let got_frames = actual.pipeline.start(BLOCK, actual.pipeline.idle_lanes());
    assert_eq!(got_frames, want_frames);
    let split = actual.pipeline.split.as_mut().unwrap();
    assert_eq!(split.submitted, 2, "the right lane was dispatched");
    assert!(pool.wait(0, &split.lanes[1], window));
    let expire_window = |split: &mut super::tail::SplitTail| {
        let expired = Instant::now() - Duration::from_millis(1);
        split.deadline = expired;
        split.follower.as_mut().unwrap().deadline = Some(expired);
    };
    if !expire_after_collection {
        expire_window(split);
    }

    let (want, _) = inline.pipeline.finish(BLOCK, want_frames).unwrap();
    let (got, _) = actual
        .pipeline
        .finish(BLOCK, got_frames)
        .expect("returned lanes still provide PCM after the soft deadline");
    assert!(want[0][..want_frames].iter().any(|&sample| sample != 0.0));
    for (want, got) in want.iter().zip(got) {
        assert_eq!(&want[..want_frames], &got[..got_frames]);
    }
    if expire_after_collection {
        assert_eq!(actual.worker_late_blocks(), 0);
        expire_window(actual.pipeline.split.as_mut().unwrap());
    }
    actual
        .pipeline
        .split
        .as_mut()
        .unwrap()
        .note_follower_overrun();
    assert_eq!(actual.input_pos(), inline.input_pos());
    assert!(actual.follower_render_complete());
    assert_eq!(actual.worker_late_blocks(), 1);
    assert_eq!(pool.stats().late_blocks.load(Ordering::Relaxed), 1);

    // With no further input, the following samples come from prior history.
    // A fresh window must still keep both lanes on the calling thread.
    actual.set_follower_worker_window(Some(Instant::now() + Duration::from_secs(5)));
    let mut want = vec![0; inline.output_frames(BLOCK) * 2];
    let mut got = want.clone();
    inline.process_f32(&[0.0; BLOCK * 2], &mut want);
    actual.process_f32(&[0.0; BLOCK * 2], &mut got);
    assert!(want.iter().any(|&sample| sample != 0));
    assert_eq!(got, want);
    assert_eq!(actual.input_pos(), inline.input_pos());
    assert_eq!(actual.pipeline.split.as_ref().unwrap().submitted, 0);
    assert_eq!(actual.worker_late_blocks(), 1);
}

#[test]
fn default_chain_is_bit_transparent() {
    let chain = Chain::new(spec(ChainConfig::neutral(), 2, 64));
    assert!(chain.is_bit_transparent());
    assert_eq!(chain.ratio(), RateRatio::integer(1));
    assert_eq!(chain.output_rate(), 48_000);
    assert_eq!(chain.latency_out_frames(), 0);
    assert_eq!(chain.channels(), 2);
}

/// Peak before quantization and clipped samples for an fs/4 sine at 45
/// degrees whose samples peak at -0.1 dBFS (its true peak is ~+2.9 dBFS),
/// upsampled 4x, with the output limiter in `limiter`.
fn intersample_over(limiter: audivane_protocol::LimiterMode) -> (f64, u64) {
    let mut config = ChainConfig {
        upsampler: crate::resample::ManualConfig {
            target: RateTarget::Ratio(4),
            taps: 4096,
            ..Default::default()
        }
        .into_upsampler_config()
        .unwrap(),
        output: quiet_output(),
        ..ChainConfig::neutral()
    };
    config.limiter.mode = limiter;
    let mut chain = Chain::new(spec(config, 1, 256));
    let amp = db_to_lin(-0.1);
    let x: Vec<f32> = (0..256)
        .map(|n| (amp * (PI / 2.0 * n as f64 + PI / 4.0).sin() / (PI / 4.0).sin().abs()) as f32)
        .map(|v| v.clamp(-amp as f32, amp as f32))
        .collect();
    let mut out = vec![0i32; 256 * 4];
    let (mut peak, mut clipped) = (0.0_f64, 0u64);
    for _ in 0..64 {
        let stats = chain.process_f32(&x, &mut out);
        peak = peak.max(stats.peak);
        clipped += stats.clipped;
    }
    (peak, clipped)
}

/// Without a fixed output headroom, the output limiter keeps the peaks the
/// upsampler reconstructs between samples under its ceiling.
#[test]
fn the_output_limiter_keeps_intersample_overs_from_clipping() {
    use audivane_protocol::LimiterMode;
    let (peak, clipped) = intersample_over(LimiterMode::Off);
    assert!(
        crate::lin_to_db(peak) > 2.5,
        "true peak {:.2} dBFS",
        crate::lin_to_db(peak)
    );
    assert!(clipped > 0);
    for mode in [LimiterMode::Limit, LimiterMode::AutoHeadroom] {
        let (peak, clipped) = intersample_over(mode);
        assert!(
            crate::lin_to_db(peak) <= -0.5 + 1e-6,
            "{mode:?}: true peak {:.2} dBFS",
            crate::lin_to_db(peak)
        );
        assert_eq!(clipped, 0, "{mode:?}");
    }
}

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
fn harmonics_tap_captures_the_loaded_output_on_each_render_path() {
    use crate::Stage;
    use crate::harmonics::Harmonics;
    let h = audivane_protocol::harmonics_system("set_amp")
        .unwrap()
        .to_config();
    let input: Vec<f32> = (0..128).map(|i| 0.2 * (i as f32 * 0.13).sin()).collect();
    let mut expected = input.iter().map(|&x| f64::from(x)).collect::<Vec<_>>();
    let mut harmonics = Harmonics::try_new(&h, 48_000.0, 1).unwrap();
    let aligned: Vec<_> = std::iter::repeat_n(0.0, harmonics.latency_frames())
        .chain(input.iter().copied())
        .take(input.len())
        .collect();
    harmonics.process(&mut [&mut expected]);
    let expected: Vec<f32> = expected.into_iter().map(|x| x as f32).collect();
    assert_ne!(expected, input);

    let pool = crate::workers::LanePool::spawn(1, |_| {}).unwrap();
    let wait = std::time::Duration::from_secs(5);
    assert!(pool.wait_started(wait));
    pool.set_min_wait(wait);
    let stereo: Vec<_> = input.iter().flat_map(|&x| [x, x]).collect();
    for workers in [false, true] {
        let mut chain = Chain::new(spec(
            ChainConfig {
                harmonics: Some(h.clone()),
                output: quiet_output(),
                ..ChainConfig::neutral()
            },
            2,
            128,
        ));
        if workers {
            assert!(chain.attach_workers(&pool));
        }
        chain.set_harmonics_tap(true);
        let mut output = [0; 256];
        chain.process_f32(&stereo, &mut output);
        let tap = chain.harmonics_tap().unwrap();
        assert_eq!(tap.input, aligned);
        assert_eq!(tap.input0, aligned);
        assert_eq!(tap.input1, aligned);
        assert!(tap.output.iter().zip(&expected).all(|(a, b)| a == b));
        for (&sample, pcm) in tap.output.iter().zip(output.as_chunks::<2>().0) {
            assert_eq!(pcm[0], pcm[1]);
            let normalized = (f64::from(pcm[0]) / 2f64.powi(31)) as f32;
            assert!((normalized - sample).abs() <= f32::EPSILON);
        }
    }
}

#[test]
fn passthrough_is_bit_exact_and_reports_zero_latency() {
    let ints: Vec<i32> = (0..256)
        .map(|i| {
            let v = (i as i64 * 2_000_003) % (1 << 23);
            ((v - (1 << 22)) << 8) as i32
        })
        .collect();
    let mut samples = vec![0.0f32; ints.len()];
    crate::bypass::i32_to_f32(&ints, &mut samples);
    let mut chain = Chain::new(spec(ChainConfig::neutral(), 1, 64));
    let mut out = vec![0i32; ints.len()];
    // Odd partial blocks, as the audio thread may deliver.
    for (i, chunk) in samples.chunks(37).enumerate() {
        let start = i * 37;
        let stats = chain.process_f32(chunk, &mut out[start..start + chunk.len()]);
        assert_eq!(stats, ClipStats::default());
    }
    assert_eq!(out, ints);
    assert_eq!(chain.latency_out_frames(), 0);
}

#[test]
#[should_panic(expected = "max_block")]
fn rejects_blocks_larger_than_max_block() {
    let mut chain = Chain::new(spec(ChainConfig::neutral(), 1, 4));
    let mut out = vec![0i32; 8];
    chain.process_f32(&[0.0; 8], &mut out);
}

#[test]
fn quantizer_counts_clips_on_the_f64_path() {
    let mut config = ChainConfig::neutral();
    config.upsampler.target = RateTarget::Ratio(1); // not passthrough
    config.output = OutputConfig {
        bits: 16,
        dither: DitherKind::None,
    };
    let mut chain = Chain::new(spec(config, 1, 8));
    let input = [1.5f32, -1.5, 0.0, 0.25, -0.25, 0.5, -0.5, 0.0];
    let mut out = vec![0i32; input.len()];
    let stats = chain.process_f32(&input, &mut out);
    assert_eq!(stats.clipped, 2, "1.5 and -1.5 saturate");
    assert!((stats.peak - 1.5).abs() < 1e-12);
    // 16-bit target: the low 16 bits of the left-justified output are zero.
    assert!(out[2..].iter().all(|s| s & 0xffff == 0));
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
        upsampler: crate::resample::ManualConfig {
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
        upsampler: crate::resample::ManualConfig {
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
fn eq_stage_runs_before_the_quantizer() {
    let config = ChainConfig {
        eq: Some(EqProfile {
            name: "boost".into(),
            preamp_db: 0.0,
            bands: vec![Band {
                kind: FilterType::Peaking,
                freq_hz: 1000.0,
                gain_db: 6.0,
                q: 1.0,
                enabled: true,
            }],
            ..Default::default()
        }),
        output: quiet_output(),
        ..ChainConfig::neutral()
    };
    let mut chain = Chain::new(spec(config, 1, 4096));
    assert!(!chain.is_bit_transparent());
    let frames = 4096;
    let rate = 48_000.0;
    let input: Vec<f32> = (0..frames)
        .map(|i| (0.25 * (2.0 * std::f64::consts::PI * 1000.0 * i as f64 / rate).sin()) as f32)
        .collect();
    let mut out = vec![0i32; frames];
    chain.process_f32(&input, &mut out);
    // Sine at the +6 dB band centre settles to about 2x amplitude.
    let tail = &out[frames / 2..];
    let peak = tail.iter().map(|&s| (s as f64).abs()).fold(0.0, f64::max) / 2_147_483_648.0;
    assert!((peak - 0.5).abs() < 0.02, "expected ~0.5 peak, got {peak}");
}

fn rational_spec(target: RateTarget, rate: u32, taps: usize, block: usize) -> ChainSpec {
    ChainSpec {
        config: ChainConfig {
            upsampler: crate::resample::ManualConfig {
                target,
                taps,
                taps_unit: audivane_protocol::TapsUnit::Input,
                cutoff: 0.95,
                ..Default::default()
            }
            .into_upsampler_config()
            .unwrap(),
            output: quiet_output(),
            ..ChainConfig::neutral()
        },
        sample_rate: rate,
        channels: 2,
        max_block: block,
        irs: None,
    }
}

/// Feed `input` (interleaved stereo) through `chain` in varying blocks;
/// return the f32 tap of everything it wrote.
fn run_tapped(chain: &mut Chain, input: &[f32], blocks: &[usize]) -> Vec<f32> {
    let mut out = vec![0i32; chain.max_output_frames() * 2];
    let mut tap = vec![0f32; chain.max_output_frames() * 2];
    let mut all = Vec::new();
    let mut pos = 0;
    let mut i = 0;
    let mut unity = StereoGainRamp::unity(chain.output_rate());
    while pos < input.len() / 2 {
        let n = blocks[i % blocks.len()].min(input.len() / 2 - pos);
        i += 1;
        let n_out = chain.output_frames(n);
        assert!(n_out <= chain.max_output_frames());
        chain.process_f32_with_gain_tapped(
            &input[pos * 2..(pos + n) * 2],
            &mut out,
            &mut unity,
            Some(&mut tap),
        );
        all.extend_from_slice(&tap[..n_out * 2]);
        pos += n;
    }
    all
}

fn stereo_sine(freq: f64, rate: f64, frames: usize, amp: f64) -> Vec<f32> {
    (0..frames)
        .flat_map(|i| {
            let v = (amp * (2.0 * PI * freq * i as f64 / rate).sin()) as f32;
            [v, v]
        })
        .collect()
}

fn rms_after(x: &[f32], skip: usize) -> f64 {
    let mono: Vec<f64> = x.iter().step_by(2).map(|&v| f64::from(v)).collect();
    let tail = &mono[skip.min(mono.len())..];
    (tail.iter().map(|v| v * v).sum::<f64>() / tail.len().max(1) as f64).sqrt()
}

#[test]
fn rational_upsampling_writes_the_grid_count_and_passes_the_band() {
    let mut chain = Chain::new(rational_spec(RateTarget::Rate(48_000), 44_100, 64, 512));
    assert_eq!(chain.ratio(), RateRatio::new(160, 147));
    assert_eq!(chain.output_rate(), 48_000);
    assert!(!chain.is_bit_transparent());
    // Linear phase: half the kernel (64 input frames) at the output rate.
    let lat = chain.latency_out_frames();
    assert!(
        (lat as f64 - 32.0 * 48_000.0 / 44_100.0).abs() <= 1.0,
        "{lat}"
    );

    let frames = 44_100 / 2;
    let x = stereo_sine(1_000.0, 44_100.0, frames, 0.5);
    let y = run_tapped(&mut chain, &x, &[512, 1, 300, 0, 77, 441]);
    assert_eq!(
        y.len() / 2,
        chain.ratio().frames_out_total(frames as u64) as usize
    );
    let rms = rms_after(&y, 2 * lat);
    assert!((rms - 0.5 / 2f64.sqrt()).abs() < 1e-3, "1 kHz rms {rms}");
}

#[test]
fn decimation_removes_what_the_output_cannot_carry() {
    let mut chain = Chain::new(rational_spec(RateTarget::Rate(48_000), 96_000, 128, 256));
    assert_eq!(chain.ratio(), RateRatio::new(1, 2));
    let frames = 96_000 / 4;
    // 30 kHz is above the 24 kHz output Nyquist: it must not alias in.
    let x = stereo_sine(30_000.0, 96_000.0, frames, 0.5);
    let y = run_tapped(&mut chain, &x, &[256, 13, 100]);
    assert_eq!(y.len() / 2, frames / 2);
    let rms = rms_after(&y, 2 * chain.latency_out_frames());
    assert!(rms < 1e-5, "30 kHz leaked at {rms}");
    // 5 kHz passes at unity.
    chain.reset();
    let x = stereo_sine(5_000.0, 96_000.0, frames, 0.5);
    let y = run_tapped(&mut chain, &x, &[256]);
    let rms = rms_after(&y, 2 * chain.latency_out_frames());
    assert!((rms - 0.5 / 2f64.sqrt()).abs() < 1e-3, "5 kHz rms {rms}");
}

#[test]
fn reset_to_puts_a_new_chain_on_a_running_chain_grid() {
    let spec = || rational_spec(RateTarget::Rate(48_000), 44_100, 16, 256);
    let mut running = Chain::new(spec());
    let x = vec![0.0f32; 2 * 1000];
    run_tapped(&mut running, &x, &[123]);
    let mut fresh = Chain::new(spec());
    fresh.reset_to(running.input_pos());
    for n in [0usize, 1, 2, 17, 147, 256] {
        assert_eq!(fresh.output_frames(n), running.output_frames(n), "n {n}");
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
        offset: AbOffset::Analytic(crate::loudness::Weighting::A),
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

#[test]
fn late_feedback_workers_keep_playback_and_mains_continuous() {
    use crate::workers::LanePool;
    use audivane_protocol::harmonics_system;
    use std::sync::atomic::Ordering::Relaxed;
    use std::time::Duration;

    const BLOCK: usize = 256;
    let config = ChainConfig {
        harmonics: Some(harmonics_system("class_ab_ss_amp").unwrap().to_config()),
        upsampler: crate::resample::ManualConfig {
            target: RateTarget::Ratio(4),
            taps: 256,
            ..Default::default()
        }
        .into_upsampler_config()
        .unwrap(),
        output: quiet_output(),
        ..ChainConfig::neutral()
    };
    let mut actual = Chain::new(spec(config.clone(), 2, BLOCK));
    let mut reference = Chain::new(spec(config, 2, BLOCK));
    let make_pool = |workers| {
        let pool = LanePool::spawn(workers, |_| ()).unwrap();
        assert!(pool.wait_started(Duration::from_secs(1)));
        pool.set_min_wait(Duration::from_secs(1));
        pool
    };
    let channel_pool = make_pool(1);
    let reference_pool = make_pool(1);
    let up_pool = make_pool(2);
    assert!(actual.attach_workers(&channel_pool));
    assert!(reference.attach_workers(&reference_pool));
    assert!(actual.enable_stage_overlap(&up_pool, BLOCK));
    assert!(reference.enable_stage_overlap(&up_pool, BLOCK));

    let supply = |chain: &Chain| {
        chain
            .pipeline
            .harmonics
            .as_ref()
            .unwrap()
            .last_circuit()
            .unwrap()
            .feedback_supply()
    };
    let fs = |pcm| f64::from(pcm) / 2_147_483_648.0;
    let mut input = [0.0_f32; BLOCK * 2];
    let mut got = vec![0; actual.output_frames(BLOCK) * 2];
    let mut want = got.clone();
    let mut previous_right = 0.0;
    let mut late_before_stalls = 0;
    for block in 0..100 {
        for (i, frame) in input.as_chunks_mut::<2>().0.iter_mut().enumerate() {
            let phase = std::f64::consts::TAU * 937.5 * (block * BLOCK + i) as f64 / 48_000.0;
            *frame = [(0.85 * phase.sin()) as f32, (0.85 * phase.cos()) as f32];
        }
        reference.process_f32(&input, &mut want);
        if (12..84).contains(&block) {
            channel_pool.stall_next(0, Duration::from_millis(12));
        }
        actual.process_f32(&input, &mut got);
        channel_pool.stall_next(0, Duration::ZERO);
        // A late worker's lane is recomputed inline from its checkpoint.
        assert_eq!(got, want, "block {block}");
        if block >= 8 {
            for lane in 0..2 {
                let peak = got
                    .iter()
                    .skip(lane)
                    .step_by(2)
                    .map(|&v| fs(v).abs())
                    .fold(0.0, f64::max);
                assert!(peak > 0.8, "block {block}, lane {lane}, peak {peak}");
            }
            assert!((fs(got[1]) - previous_right).abs() < 0.04);
        }
        previous_right = fs(*got.last().unwrap());
        let (phase, rails) = supply(&actual);
        let (want_phase, want_rails) = supply(&reference);
        assert_eq!(phase, want_phase, "rectifier phase at block {block}");
        assert_eq!(rails, want_rails, "reservoir at block {block}");
        let late = actual.worker_late_blocks();
        assert_eq!(late, channel_pool.stats().late_blocks.load(Relaxed));
        if block == 11 {
            late_before_stalls = late;
        }
        if block == 83 {
            assert!(late >= late_before_stalls + 2, "repeated timeouts: {late}");
        }
    }

    // Give the accounting a known elapsed period independently of the
    // test runner's scheduling of the real inline solves above.
    use crate::harmonics_circuit::FeedbackWork;
    let late = actual.worker_late_blocks();
    let split = actual.pipeline.split.as_mut().unwrap();
    split.period_start -= Duration::from_secs(1);
    split.feedback_work = FeedbackWork::InlineFallback;
    actual.pipeline.complete_feedback_block(BLOCK);
    actual.pipeline.complete_feedback_block(BLOCK);
    assert_eq!(actual.worker_late_blocks(), late + 1);
    assert_eq!(channel_pool.stats().late_blocks.load(Relaxed), late + 1);
}

/// The normal callback workload: clean tones up to 3 dB under the amp's
/// clip (full scale at the knob's top) keep the feedback amp's work per
/// block under a fixed ceiling once the attack settles (evaluation counts,
/// independent of wall time).
#[test]
fn feedback_clean_signals_keep_steady_work_per_block() {
    use audivane_protocol::{HarmonicsDeviceKind, HarmonicsModelKind, harmonics_system};
    use std::f64::consts::TAU;

    const BLOCK: usize = 128;
    const RATE: usize = 48_000;
    let mut config = harmonics_system("tube_pre_ss_power").unwrap().to_config();
    for device in &mut config.devices {
        if let HarmonicsDeviceKind::Amplifier(amp) = &mut device.kind
            && amp.circuit.is_some()
        {
            amp.active_model = HarmonicsModelKind::Circuit;
        }
    }
    // Measured at the Standard floor: 3.1 to 3.25 evaluations per solver
    // sample on both lanes once settled.
    const PER_SAMPLE: f64 = 3.5;
    for (hz, db) in [(100, -3.0), (1000, -9.0), (1000, -3.0), (10000, -3.0)] {
        let mut chain = Chain::new(spec(
            ChainConfig {
                harmonics: Some(config.clone()),
                eq: Some(flat_profile(0.001)),
                ..ChainConfig::neutral()
            },
            2,
            BLOCK,
        ));
        let power = |chain: &Chain| {
            let circuit = chain
                .pipeline
                .harmonics
                .as_ref()
                .unwrap()
                .last_circuit()
                .unwrap();
            (circuit.solve_stats().iters, circuit.circuit_rate())
        };
        let samples = 2 * BLOCK * power(&chain).1 as usize / RATE;
        let mut out = [0; BLOCK * 2];
        for block in 0..96 {
            let mut input = [0.0_f32; BLOCK * 2];
            for (i, frame) in input.as_chunks_mut::<2>().0.iter_mut().enumerate() {
                let at = block * BLOCK + i;
                let phase = TAU * (at * hz % RATE) as f64 / RATE as f64;
                let attack = (at as f64 / 1680.0).min(1.0);
                let gain = 10f64.powf(db / 20.0) * (0.5 - 0.5 * (0.5 * TAU * attack).cos());
                *frame = [(gain * phase.cos()) as f32, (-gain * phase.sin()) as f32];
            }
            let before = power(&chain).0;
            chain.process_f32(&input, &mut out);
            let evaluations = power(&chain).0 - before;
            if block >= 32 {
                assert!(
                    evaluations as f64 <= PER_SAMPLE * samples as f64,
                    "{hz} Hz {db:+} dBFS block {block}: {evaluations} for {samples} samples"
                );
            }
        }
    }
}

#[test]
fn feedback_overload_limits_power_stage_work_per_block() {
    assert_hot_power_stage_work(&[20, 10_000]);
}

#[cfg(feature = "qualification")]
#[test]
fn qualification_feedback_overload_limits_power_stage_work_across_tones() {
    assert_hot_power_stage_work(&[20, 100, 400, 1_000, 4_000, 10_000]);
}

fn assert_hot_power_stage_work(frequencies: &[usize]) {
    use audivane_protocol::{
        CircuitSolverRate, HarmonicsDeviceKind, HarmonicsModelKind, harmonics_system,
    };
    use std::f64::consts::TAU;

    const BLOCK: usize = 128;
    const RATE: usize = 48_000;
    let mut config = harmonics_system("tube_pre_ss_power").unwrap().to_config();
    for device in &mut config.devices {
        if let HarmonicsDeviceKind::Amplifier(amp) = &mut device.kind
            && amp.circuit.is_some()
        {
            amp.active_model = HarmonicsModelKind::Circuit;
        }
    }
    // A Source edited 24 dB hotter: far past what the knob and the gain
    // switch reach (6 dB over the power amp's clip), where every frequency
    // settles under the cap.
    scale_device(&mut config, "source", 24.0);
    for tier in [CircuitSolverRate::Standard, CircuitSolverRate::High] {
        for circuit in config.active_circuits_mut() {
            circuit.solver_rate = tier;
        }
        for &hz in frequencies {
            let mut chain = Chain::new(spec(
                ChainConfig {
                    harmonics: Some(config.clone()),
                    eq: Some(flat_profile(0.001)),
                    ..ChainConfig::neutral()
                },
                2,
                BLOCK,
            ));
            let power = |chain: &Chain| {
                let circuit = chain
                    .pipeline
                    .harmonics
                    .as_ref()
                    .unwrap()
                    .last_circuit()
                    .unwrap();
                circuit.solve_stats().iters
            };
            // Same work per output period at both solver rates. Allow a
            // little more than the 1186 evaluations the stereo credit refills
            // in one block for the lane reserves.
            const MAX_EVALS: u64 = 1_222;
            let mut out = [0; BLOCK * 2];
            for block in 0..64 {
                let mut input = [0.0_f32; BLOCK * 2];
                for (i, frame) in input.as_chunks_mut::<2>().0.iter_mut().enumerate() {
                    let at = block * BLOCK + i;
                    let phase = TAU * (at * hz % RATE) as f64 / RATE as f64;
                    let attack = (at as f64 / 1680.0).min(1.0);
                    let gain = 10f64.powf(-0.001 / 20.0) * (0.5 - 0.5 * (0.5 * TAU * attack).cos());
                    *frame = [(gain * phase.cos()) as f32, (-gain * phase.sin()) as f32];
                }
                let before = power(&chain);
                chain.process_f32(&input, &mut out);
                let evaluations = power(&chain) - before;
                if block >= 38 {
                    assert!(
                        evaluations <= MAX_EVALS,
                        "{tier:?}, {hz} Hz block {block}: {evaluations}"
                    );
                }
            }
        }
    }
}

#[test]
fn feedback_overload_holds_between_bass_excursions_at_standard() {
    use audivane_protocol::CircuitSolverRate;
    assert_bass_overload_hold(
        CircuitSolverRate::Standard,
        &[(44_100, 64), (192_000, 64)],
        4,
    );
}

#[test]
fn feedback_overload_holds_between_bass_excursions_at_high() {
    use audivane_protocol::CircuitSolverRate;
    assert_bass_overload_hold(CircuitSolverRate::High, &[(48_000, 128), (768_000, 32)], 4);
}

#[cfg(feature = "qualification")]
#[test]
fn qualification_feedback_overload_holds_over_more_bass_excursions() {
    use audivane_protocol::CircuitSolverRate;
    assert_bass_overload_hold(
        CircuitSolverRate::Standard,
        &[(44_100, 64), (192_000, 64)],
        5,
    );
    assert_bass_overload_hold(CircuitSolverRate::High, &[(48_000, 128), (768_000, 32)], 5);
}

fn assert_bass_overload_hold(
    tier: audivane_protocol::CircuitSolverRate,
    geometries: &[(usize, usize)],
    periods: usize,
) {
    use crate::{Stage, harmonics::Harmonics};
    use audivane_protocol::harmonics_system;
    use std::f64::consts::TAU;

    let mut config = harmonics_system("tube_pre_ss_power").unwrap().to_config();
    for circuit in config.active_circuits_mut() {
        circuit.solver_rate = tier;
    }
    for &(rate, frames) in geometries {
        let mut stage = Harmonics::try_new(&config, rate as f64, 2).unwrap();
        stage.set_master_volume_db(0.0);
        let limit = (2.0 * 0.4 / 1.8e-6 * frames as f64 / rate as f64).ceil() as u64 + 32;
        let mut before = stage.last_circuit().unwrap().solve_stats();
        let mut skips = 0;
        for start in (0..rate * periods / 20).step_by(frames) {
            let mut left = [0.0; 128];
            let mut right = [0.0; 128];
            for (i, (l, r)) in left.iter_mut().zip(&mut right).take(frames).enumerate() {
                *l = 3.98 * (TAU * ((start + i) * 20 % rate) as f64 / rate as f64).cos();
                *r = -*l;
            }
            stage.process(&mut [&mut left[..frames], &mut right[..frames]]);
            let after = stage.last_circuit().unwrap().solve_stats();
            // Check every callback over multiple cycles of the steady tone.
            if start >= rate / 10 {
                let evaluations = after.iters - before.iters;
                assert!(
                    evaluations <= limit,
                    "{tier:?}, {rate} Hz, {frames} frames at {start}: {evaluations} > {limit}"
                );
                skips += after.skipped - before.skipped;
            }
            before = after;
        }
        assert!(skips > 0, "{tier:?}, {rate} Hz, {frames} frames");
    }
}

#[test]
fn feedback_overload_preserves_ordinary_credit_after_brief_peak() {
    use crate::{Stage, harmonics::Harmonics};
    use audivane_protocol::{CircuitSolverRate, harmonics_system};
    use std::f64::consts::TAU;

    const RATE: isize = 48_000;
    const BLOCK: usize = 128;
    let mut config = harmonics_system("class_ab_ss_amp").unwrap().to_config();
    config.active_circuits_mut().next().unwrap().solver_rate = CircuitSolverRate::Standard;
    for peak in [1.40, 2.0] {
        let mut stage = Harmonics::try_new(&config, RATE as f64, 1).unwrap();
        stage.set_master_volume_db(0.0);
        for start in (0..RATE as usize / 10).step_by(BLOCK) {
            let mut input: [f64; BLOCK] = std::array::from_fn(|i| {
                let t = (start + i) as isize - 2048;
                let tone = (TAU * (t * 1000).rem_euclid(RATE) as f64 / RATE as f64).cos();
                let gain = if t.abs() <= 2 { peak } else { 0.25 };
                tone * gain
            });
            stage.process(&mut [&mut input]);
            let stats = stage.last_circuit().unwrap().solve_stats();
            assert_eq!(stats.skipped, 0, "{peak} FS, block at {start}");
            assert_eq!(stats.failed, 0, "{peak} FS, block at {start}");
        }
    }
}

#[test]
fn feedback_overload_bounds_bass_with_treble_between_rail_excursions() {
    use crate::{Stage, harmonics::Harmonics};
    use audivane_protocol::{CircuitSolverRate, harmonics_system};
    use std::f64::consts::TAU;

    const RATE: usize = 48_000;
    const BLOCK: usize = 128;
    const LIMIT: u64 = 1_218;
    let mut config = harmonics_system("class_ab_ss_amp").unwrap().to_config();
    for tier in [CircuitSolverRate::Standard, CircuitSolverRate::High] {
        config.active_circuits_mut().next().unwrap().solver_rate = tier;
        let mut stage = Harmonics::try_new(&config, RATE as f64, 2).unwrap();
        stage.set_master_volume_db(0.0);
        let mut before = stage.last_circuit().unwrap().solve_stats();
        for start in (0..RATE / 5).step_by(BLOCK) {
            let mut left = [0.0; BLOCK];
            let mut right = [0.0; BLOCK];
            for (i, (left, right)) in left.iter_mut().zip(&mut right).enumerate() {
                let t = start + i;
                let tone =
                    |offset, hz| (TAU * ((t + offset) * hz % RATE) as f64 / RATE as f64).cos();
                let treble = 0.25 * tone(0, 4_000);
                *left = 3.7 * tone(0, 20) + treble;
                *right = 3.7 * tone(RATE / (20 * 4), 20) + treble;
            }
            stage.process(&mut [&mut left, &mut right]);
            let after = stage.last_circuit().unwrap().solve_stats();
            if start >= RATE / 10 {
                let evaluations = after.iters - before.iters;
                assert!(
                    evaluations <= LIMIT,
                    "{tier:?} at {start}: {evaluations} > {LIMIT}"
                );
            }
            before = after;
        }
    }
}

#[test]
fn feedback_overload_late_crest_preserves_the_earlier_callback_audio() {
    use crate::{Stage, harmonics::Harmonics};
    use audivane_protocol::{CircuitSolverRate, harmonics_system};
    use std::f64::consts::TAU;

    const RATE: usize = 48_000;
    const BLOCK: usize = 1_024;
    const FIRST: usize = 4_096;
    const SECOND_START: usize = FIRST + 1_000 - 188 + 1;
    let mut config = harmonics_system("class_ab_ss_amp").unwrap().to_config();
    for tier in [CircuitSolverRate::Standard, CircuitSolverRate::High] {
        config.active_circuits_mut().next().unwrap().solver_rate = tier;
        let mut prepared = Harmonics::try_new(&config, RATE as f64, 1).unwrap();
        prepared.set_master_volume_db(0.0);
        let render = |late, frames| {
            let mut stage = prepared.clone();
            let mut samples: Vec<f64> = (0..frames)
                .map(|i: usize| {
                    let t = i.saturating_sub(FIRST);
                    let tone = |hz| (TAU * (i * hz % RATE) as f64 / RATE as f64).cos();
                    let backing = 0.22 * tone(37) + 0.02 * tone(335);
                    let shape = |center, half: usize| {
                        let distance = t.abs_diff(center).min(half);
                        0.5 + 0.5 * (PI * distance as f64 / half as f64).cos()
                    };
                    let crest = shape(75, 48) + if late { shape(1_000, 188) } else { 0.0 };
                    let peak = if t < 256 { 1.995 } else { -1.995 };
                    backing + (peak - backing) * crest
                })
                .collect();
            for block in samples.chunks_mut(BLOCK) {
                stage.process(&mut [block]);
            }
            (samples, stage.last_circuit().unwrap().solve_stats().skipped)
        };
        let (both, late_skips) = render(true, 6 * BLOCK);
        let (early_only, early_skips) = render(false, 6 * BLOCK);
        let (prefix, skipped) = render(true, SECOND_START);
        let matches_prefix = |samples: &[f64]| {
            both[..SECOND_START]
                .iter()
                .map(|x| x.to_bits())
                .eq(samples[..SECOND_START].iter().map(|x| x.to_bits()))
        };

        assert_eq!(skipped, 0, "{tier:?} before the second crest");
        assert!(
            late_skips > early_skips,
            "{tier:?} late crest must spend the budget"
        );
        assert!(
            matches_prefix(&early_only),
            "{tier:?} late crest changed earlier audio"
        );
        assert!(
            matches_prefix(&prefix),
            "{tier:?} callback size changed earlier audio"
        );
    }
}

#[test]
fn feedback_overload_caps_hard_drive_from_the_first_callback() {
    use audivane_protocol::{CircuitSolverRate, harmonics_system};
    use std::f64::consts::TAU;

    const RATE: usize = 48_000;
    const BLOCK: usize = 128;
    // 40% of one 128-frame period at 1.8 us per evaluation, plus
    // one 16-evaluation carry, gives 609 evaluations per lane.
    const LIMIT: u64 = 609;
    let mut harmonics = harmonics_system("class_ab_ss_amp").unwrap().to_config();
    harmonics.active_circuits_mut().next().unwrap().solver_rate = CircuitSolverRate::Standard;
    // 12 dB over the amp's clip: the gain switch at +6 and the amp's input
    // gain (its sensitivity) 6 dB up.
    harmonics.amp_gain = audivane_protocol::AmpGain::Plus6;
    for device in &mut harmonics.devices {
        if let audivane_protocol::HarmonicsDeviceKind::Amplifier(amp) = &mut device.kind {
            amp.input_gain_db += 6.0;
        }
    }
    let spec = spec(
        ChainConfig {
            harmonics: Some(harmonics),
            eq: Some(EqProfile::default()),
            ..ChainConfig::neutral()
        },
        2,
        BLOCK,
    );
    let gain = 10.0_f64.powf(-0.001 / 20.0);
    let mut input = [0.0; BLOCK * 2];
    for (i, frame) in input.as_chunks_mut::<2>().0.iter_mut().enumerate() {
        let phase = TAU * (i * 10_000 % RATE) as f64 / RATE as f64;
        let (sin, cos) = phase.sin_cos();
        *frame = [(gain * sin) as f32, (gain * cos) as f32];
    }
    for worker in [false, true] {
        let mut chain = Chain::new(spec.clone());
        chain.set_harmonics_master_volume(0.0);
        if worker {
            let pool = crate::workers::LanePool::spawn(1, |_| ()).unwrap();
            assert!(pool.wait_started(std::time::Duration::from_secs(10)));
            // The first callback must reach the solver even if this test's
            // worker is descheduled. This case measures evaluation counts.
            pool.set_min_wait(std::time::Duration::from_secs(30));
            assert!(chain.attach_workers(&pool));
        }
        chain.process_f32(&input, &mut [0; BLOCK * 2]);
        let circuit = chain
            .pipeline
            .harmonics
            .as_ref()
            .unwrap()
            .last_circuit()
            .unwrap();
        for (lane, evaluations) in circuit.solve_iters_by_lane().enumerate() {
            assert!(
                evaluations > 0 && evaluations <= LIMIT,
                "worker={worker}, lane {lane}: {evaluations} evaluations, bound {LIMIT}"
            );
        }
    }
}

// List the geometry explicitly so splitting the timing units cannot
// change the tier/channel assignment inherited from the original matrix.
macro_rules! feedback_rate_cases {
    ($($name:ident: $rate:literal, $tier:ident, $channels:literal;)*) => {
        $(
            #[test]
            fn $name() {
                assert_feedback_overload_callback_bound(
                    $rate, audivane_protocol::CircuitSolverRate::$tier, $channels,
                );
            }
        )*
    };
}

feedback_rate_cases! {
    feedback_overload_callback_bound_44k1: 44_100, Standard, 1;
    feedback_overload_callback_bound_88k2: 88_200, High, 1;
    feedback_overload_callback_bound_176k4: 176_400, Standard, 2;
    feedback_overload_callback_bound_352k8: 352_800, High, 2;
    feedback_overload_callback_bound_705k6: 705_600, Standard, 1;
    feedback_overload_callback_bound_48k: 48_000, High, 1;
    feedback_overload_callback_bound_96k: 96_000, Standard, 2;
    feedback_overload_callback_bound_192k: 192_000, High, 2;
    feedback_overload_callback_bound_384k: 384_000, Standard, 1;
    feedback_overload_callback_bound_768k: 768_000, High, 1;
}

fn assert_feedback_overload_callback_bound(
    rate: usize,
    tier: audivane_protocol::CircuitSolverRate,
    channels: usize,
) {
    use crate::{Stage, harmonics::Harmonics};
    use audivane_protocol::harmonics_system;
    use std::f64::consts::TAU;

    let mut config = harmonics_system("class_ab_ss_amp").unwrap().to_config();
    for circuit in config.active_circuits_mut() {
        circuit.solver_rate = tier;
    }
    let mut stage = Harmonics::try_new(&config, rate as f64, channels).unwrap();
    stage.set_master_volume_db(0.0);
    let mut frame = 0;
    let mut render = |frames: usize| {
        let mut left = [0.0; 1024];
        let mut right = [0.0; 1024];
        for i in 0..frames {
            let phase = TAU * ((frame + i) * 4_000 % rate) as f64 / rate as f64;
            let (sin, cos) = phase.sin_cos();
            left[i] = 3.98 * cos;
            right[i] = 3.98 * sin;
        }
        frame += frames;
        let before = stage.last_circuit().unwrap().solve_stats();
        stage.process(&mut [&mut left[..frames], &mut right[..frames]][..channels]);
        let after = stage.last_circuit().unwrap().solve_stats();
        (after.iters - before.iters, after.skipped - before.skipped)
    };
    for _ in 0..(rate / 50).div_ceil(1024) {
        render(1024);
    }
    for frames in [32, 64, 127, 128, 256, 512, 1024] {
        // At most one 16-evaluation attempt carries across
        // the boundary. A downsampled callback can also get
        // one extra solver sample when its length is odd.
        let allowance = 0.4 / 1.8e-6 * frames as f64 / rate as f64;
        let limit = (allowance.ceil() as u64 + 18) * channels as u64;
        let (mut total, mut skips) = (0, 0);
        for _ in 0..8 {
            let (iters, skipped) = render(frames);
            assert!(
                iters <= limit,
                "{tier:?}, {rate} Hz, {channels}ch, {frames} frames: {iters} > {limit}"
            );
            total += iters;
            skips += skipped;
        }
        assert!(total > 0 && skips > 0);
    }
}

// Recurring brief peaks: the quiet backing between them recovers.
#[test]
fn feedback_overload_callback_bound_between_recurring_crests() {
    use crate::{Stage, harmonics::Harmonics};
    use audivane_protocol::{CircuitSolverRate, harmonics_system};
    use std::f64::consts::TAU;

    const RATE: usize = 48_000;
    const BLOCK: usize = 128;
    const PERIOD: usize = 1_536;
    const CREST: usize = 512;
    let mut config = harmonics_system("class_ab_ss_amp").unwrap().to_config();
    config.active_circuits_mut().next().unwrap().solver_rate = CircuitSolverRate::High;
    let mut stage = Harmonics::try_new(&config, RATE as f64, 1).unwrap();
    stage.set_master_volume_db(0.0);
    let mut before = stage.last_circuit().unwrap().solve_stats();
    let mut quiet_skips = 0;
    for start in (0..4 * PERIOD).step_by(BLOCK) {
        let mut input: [f64; BLOCK] = std::array::from_fn(|i| {
            let t = start + i;
            let tone = |hz| (TAU * (t * hz % RATE) as f64 / RATE as f64).cos();
            let backing = 0.22 * tone(37) + 0.02 * tone(335);
            let distance = (t % PERIOD).abs_diff(CREST);
            let shape = 0.5 + 0.5 * (0.5 * TAU * distance.min(48) as f64 / 48.0).cos();
            backing + (1.75 * backing.signum() - backing) * shape
        });
        stage.process(&mut [&mut input]);
        let after = stage.last_circuit().unwrap().solve_stats();
        // Observe the quiet backing from 10.7 ms after each crest center.
        if start % PERIOD >= CREST + 512 {
            quiet_skips += after.skipped - before.skipped;
            assert_eq!(after.failed, before.failed, "quiet block at {start}");
        }
        before = after;
    }
    // Keep the quiet-window allowance from before the fixed 60 ms hold.
    assert!(
        quiet_skips <= 695,
        "{quiet_skips} skips in the quiet windows"
    );
}

#[test]
fn circuit_totals_count_the_clip_and_stay_zero_on_a_clean_tone() {
    use audivane_protocol::harmonics_system;

    const BLOCK: usize = 256;
    // Gain +6: full scale drives the amp 6 dB past its clip (at 0 dB on
    // the knob at Gain 0).
    let mut harmonics = harmonics_system("class_ab_ss_amp").unwrap().to_config();
    harmonics.amp_gain = audivane_protocol::AmpGain::Plus6;
    let config = ChainConfig {
        harmonics: Some(harmonics),
        output: quiet_output(),
        ..ChainConfig::neutral()
    };
    let mut chain = Chain::new(spec(config, 2, BLOCK));
    assert_eq!(chain.circuit_totals(), Some(Default::default()));
    let mut out = vec![0i32; 2 * BLOCK];
    let mut play = |chain: &mut Chain, gain: f64| {
        for block in 0..150 {
            let x: Vec<f32> = (0..BLOCK)
                .flat_map(|n| {
                    let t = (block * BLOCK + n) as f64 / 48_000.0;
                    let v = (gain * (2.0 * PI * 1000.0 * t).sin()) as f32;
                    [v, v]
                })
                .collect();
            chain.process_f32(&x, &mut out);
        }
        chain.circuit_totals().unwrap()
    };
    let clean = play(&mut chain, db_to_lin(-18.0));
    assert_eq!(clean, Default::default());
    let hot = play(&mut chain, db_to_lin(-0.001));
    assert!(hot.clipped > 0, "{hot:?}");
    let reset = chain.circuit_totals().unwrap();
    chain.reset();
    let after = play(&mut chain, db_to_lin(-18.0));
    assert_eq!(after.since(reset).fallback, 0, "{after:?}");
}

/// One overload matrix row: per frequency, the most evaluations the feedback
/// amp used in any 128-frame block, and in the settled blocks (from 38 on).
#[cfg(test)]
fn overload_matrix_row(
    config: &audivane_protocol::HarmonicsConfig,
    input_db: f64,
    knob_db: f64,
) -> String {
    overload_matrix_frequencies(
        config,
        input_db,
        knob_db,
        &[20, 100, 400, 1_000, 4_000, 10_000],
    )
}

fn overload_matrix_frequencies(
    config: &audivane_protocol::HarmonicsConfig,
    input_db: f64,
    knob_db: f64,
    frequencies: &[usize],
) -> String {
    use std::f64::consts::TAU;
    const BLOCK: usize = 128;
    const RATE: usize = 48_000;
    let mut row = String::new();
    for &hz in frequencies {
        let mut chain = Chain::new(spec(
            ChainConfig {
                harmonics: Some(config.clone()),
                eq: Some(flat_profile(0.001)),
                ..ChainConfig::neutral()
            },
            2,
            BLOCK,
        ));
        chain.set_harmonics_master_volume(knob_db);
        let power = |chain: &Chain| {
            let circuit = chain
                .pipeline
                .harmonics
                .as_ref()
                .unwrap()
                .last_circuit()
                .unwrap();
            circuit.solve_stats().iters
        };
        let mut out = [0; BLOCK * 2];
        let (mut all, mut settled, mut limited) = (0, 0, 0);
        for block in 0..64 {
            let mut input = [0.0_f32; BLOCK * 2];
            for (i, frame) in input.as_chunks_mut::<2>().0.iter_mut().enumerate() {
                let at = block * BLOCK + i;
                let phase = TAU * (at * hz % RATE) as f64 / RATE as f64;
                let attack = (at as f64 / 1680.0).min(1.0);
                let gain = 10f64.powf(input_db / 20.0) * (0.5 - 0.5 * (0.5 * TAU * attack).cos());
                *frame = [(gain * phase.cos()) as f32, (-gain * phase.sin()) as f32];
            }
            let before = power(&chain);
            chain.process_f32(&input, &mut out);
            let evaluations = power(&chain) - before;
            all = all.max(evaluations);
            if block >= 38 {
                settled = settled.max(evaluations);
            }
            let c = chain
                .pipeline
                .harmonics
                .as_ref()
                .unwrap()
                .last_circuit()
                .unwrap();
            limited += usize::from(c.feedback_overload_rendering());
        }
        row += &format!(" {hz:>5}: {all:>5}/{settled:>5} L{limited:<2}");
    }
    row
}

#[cfg(test)]
fn matrix_config(
    id: &str,
    tier: audivane_protocol::CircuitSolverRate,
) -> audivane_protocol::HarmonicsConfig {
    use audivane_protocol::{HarmonicsDeviceKind, HarmonicsModelKind, harmonics_system};
    let mut config = harmonics_system(id).unwrap().to_config();
    for device in &mut config.devices {
        if let HarmonicsDeviceKind::Amplifier(amp) = &mut device.kind
            && amp.circuit.is_some()
        {
            amp.active_model = HarmonicsModelKind::Circuit;
        }
    }
    for circuit in config.active_circuits_mut() {
        circuit.solver_rate = tier;
    }
    config
}

#[cfg(test)]
fn scale_device(config: &mut audivane_protocol::HarmonicsConfig, id: &str, db: f64) {
    for d in &mut config.devices {
        if d.id == id {
            d.outputs
                .iter_mut()
                .for_each(|o| o.nominal_peak_v *= 10f64.powf(db / 20.0));
        }
    }
}

/// A hybrid system whose Source is raised far in the editor drives its
/// power amp hard through the preamp: the budget engages and holds the
/// settled work under the per-callback cap at Standard and High.
#[test]
fn feedback_overload_sees_an_edited_hot_source() {
    use audivane_protocol::CircuitSolverRate;
    for tier in [CircuitSolverRate::Standard, CircuitSolverRate::High] {
        let config = matrix_config("tube_pre_ss_power", tier);
        let mut hot = config.clone();
        scale_device(&mut hot, "source", 24.0);
        let clean = overload_matrix_frequencies(&config, -0.001, -3.0, &[10_000]);
        let driven = overload_matrix_frequencies(&hot, -0.001, -3.0, &[10_000]);
        let [(clean_work, clean_limited)] = matrix_cells(&clean)[..] else {
            panic!("{tier:?}: expected a clean control");
        };
        let [(work, limited)] = matrix_cells(&driven)[..] else {
            panic!("{tier:?}: expected an edited-Source witness");
        };
        assert!(clean_work > 0 && clean_limited == 0, "{tier:?}: {clean}");
        assert!(
            work > 0 && work <= 1_222 && limited > 0,
            "{tier:?}: {driven}"
        );
    }
}

#[cfg(feature = "qualification")]
#[test]
fn qualification_feedback_overload_caps_an_edited_source_across_tones() {
    use audivane_protocol::CircuitSolverRate;
    for tier in [CircuitSolverRate::Standard, CircuitSolverRate::High] {
        let mut config = matrix_config("tube_pre_ss_power", tier);
        scale_device(&mut config, "source", 24.0);
        let row = overload_matrix_row(&config, -0.001, 0.0);
        for cell in row.split(':').skip(1) {
            let settled: u64 = cell
                .split('/')
                .nth(1)
                .unwrap()
                .split_whitespace()
                .next()
                .unwrap()
                .parse()
                .unwrap();
            assert!(settled <= 1_222, "{tier:?}: {row}");
        }
    }
}

/// Clean playback below the amp's clip (full scale clips at the knob's top
/// at Gain 0) never engages the budget, at any gain switch, with the knob
/// 3 dB under the clip (treble reaches the rails a little before 1 kHz).
#[test]
fn feedback_overload_stays_off_below_the_power_amp_clip() {
    assert_overload_stays_off_below_clip("class_ab_ss_amp", &[20, 10_000]);
}

#[test]
fn feedback_overload_stays_off_below_the_tube_preamp_clip() {
    assert_overload_stays_off_below_clip("tube_pre_ss_power", &[20, 10_000]);
}

#[cfg(feature = "qualification")]
#[test]
fn qualification_feedback_overload_stays_off_below_the_clip() {
    for id in ["class_ab_ss_amp", "tube_pre_ss_power"] {
        assert_overload_stays_off_below_clip(id, &[20, 100, 400, 1_000, 4_000, 10_000]);
    }
}

fn assert_overload_stays_off_below_clip(id: &str, frequencies: &[usize]) {
    use audivane_protocol::{AmpGain, CircuitSolverRate};
    for (gain, knob) in [
        (AmpGain::Unity, -3.0),
        (AmpGain::Plus3, -6.0),
        (AmpGain::Plus6, -9.0),
    ] {
        let mut config = matrix_config(id, CircuitSolverRate::Standard);
        config.amp_gain = gain;
        let row = overload_matrix_frequencies(&config, -0.001, knob, frequencies);
        let cells = matrix_cells(&row);
        assert_eq!(cells.len(), frequencies.len());
        assert!(
            cells.iter().all(|&(_, limited)| limited == 0),
            "{id} {gain:?}: {row}"
        );
    }
}

/// Stereo program for the overload tests (no corpus in the repo): a
/// decaying kick on every beat, a bass line, a midrange chord and bright
/// noise (hi-hats), each channel its own mix, scaled to `peak` over the
/// whole excerpt. `treble` weights the bright part.
#[cfg(test)]
fn program(rate: usize, frames: usize, peak: f64, treble: f64) -> Vec<[f64; 2]> {
    use std::f64::consts::TAU;
    let mut seed = 0x2545_f491_4f6c_dd1du64;
    let mut noise = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed >> 11) as f64 / (1u64 << 52) as f64 - 1.0
    };
    let (mut last, mut bright) = ([0.0; 2], [0.0; 2]);
    let mut out: Vec<[f64; 2]> = (0..frames)
        .map(|n| {
            let t = n as f64 / rate as f64;
            let beat = t % 0.5;
            let kick =
                (-beat / 0.08).exp() * (TAU * (50.0 + 60.0 * (-beat / 0.02).exp()) * beat).sin();
            let bass = (TAU * [55.0, 73.4, 65.4, 49.0][(t / 1.0) as usize % 4] * t).sin();
            let chord: f64 = [261.6, 329.6, 392.0, 523.3]
                .iter()
                .map(|hz| (TAU * hz * t).sin())
                .sum();
            let hat = (-(t % 0.125) / 0.03).exp();
            std::array::from_fn(|c| {
                // A first difference makes the noise bright.
                let white = noise();
                bright[c] = white - last[c];
                last[c] = white;
                let pan = [0.8, 1.2][c];
                0.9 * kick + 0.5 * bass * pan + 0.12 * chord / pan + treble * hat * bright[c] * 0.35
            })
        })
        .collect();
    let top = out.iter().flatten().fold(0.0_f64, |a, v| a.max(v.abs()));
    for frame in &mut out {
        *frame = frame.map(|v| v * peak / top);
    }
    out
}

/// The realism bar: the stock class AB amp at Standard solves program 2 dB
/// over its clip (its crests may fall back for at most 0.1% of the samples,
/// none failed), and every sample of full-scale tones as far as they fit
/// the work cap, with the budget idle (100 Hz 1 dB under the clip, 1 kHz
/// 2 dB under: steady tones at the clip cost more than real time on the
/// reference laptop and may fall back); a tone 3.5 dB over the clip engages
/// the budget. The drive is placed from the amp's measured clip (the knob
/// level where a full-scale sine reaches it, with the gain switch), not an
/// assumed one. The corpus check is `qualification`'s
/// `music_corpus::class_ab_solves_cleanly_2_db_over_its_clip`.
#[test]
fn feedback_amp_solves_cleanly_to_2_db_over_its_clip() {
    use crate::harmonics::Harmonics;
    use audivane_protocol::{AmpGain, CircuitSolverRate};
    use std::f64::consts::TAU;
    const BLOCK: usize = 128;
    const RATE: usize = 48_000;
    const FRAMES: usize = RATE / 2;
    let config = |gain: AmpGain| {
        let mut config = matrix_config("class_ab_ss_amp", CircuitSolverRate::Standard);
        config.amp_gain = gain;
        config
    };
    // The knob that drives a full-scale sine `over_db` over the clip, with
    // the gain switch that keeps it under the knob's top.
    let knob_over = |gain: AmpGain, over_db: f64| {
        let clip = Harmonics::try_new(&config(gain), RATE as f64, 2)
            .unwrap()
            .measure_amp_clip_db()
            .expect("the class AB amp clips");
        let knob = clip + over_db;
        assert!(knob <= 0.0, "{gain:?}: clip at {clip:.2} dB on the knob");
        knob
    };
    let music = program(RATE, FRAMES, 1.0, 1.0);
    let run = |gain: AmpGain, knob_db: f64, hz: Option<usize>| {
        let mut chain = Chain::new(spec(
            ChainConfig {
                harmonics: Some(config(gain)),
                eq: Some(flat_profile(0.001)),
                ..ChainConfig::neutral()
            },
            2,
            BLOCK,
        ));
        chain.set_harmonics_master_volume(knob_db);
        let mut out = [0; BLOCK * 2];
        let mut limited = 0;
        for block in 0..FRAMES / BLOCK {
            let mut input = [0.0_f32; BLOCK * 2];
            for (i, frame) in input.as_chunks_mut::<2>().0.iter_mut().enumerate() {
                let at = block * BLOCK + i;
                let Some(hz) = hz else {
                    *frame = music[at].map(|v| v as f32);
                    continue;
                };
                let phase = TAU * (at * hz % RATE) as f64 / RATE as f64;
                let attack = (at as f64 / 1680.0).min(1.0);
                let g = 0.5 - 0.5 * (0.5 * TAU * attack).cos();
                *frame = [(g * phase.cos()) as f32, (-g * phase.sin()) as f32];
            }
            chain.process_f32(&input, &mut out);
            let circuit = chain.pipeline.harmonics.as_ref().unwrap().last_circuit();
            limited += usize::from(circuit.unwrap().feedback_overload_rendering());
        }
        let harmonics = chain.pipeline.harmonics.as_ref().unwrap();
        let stats = harmonics.last_circuit().unwrap().solve_stats();
        (stats.skipped, stats.failed, limited)
    };
    let (skipped, failed, _) = run(AmpGain::Plus3, knob_over(AmpGain::Plus3, 2.0), None);
    // Two lanes at the Standard tier's 192 kHz.
    let samples = 2 * FRAMES as u64 * 4;
    assert!(
        failed == 0 && skipped * 1_000 <= samples,
        "program 2 dB over the clip: {skipped} skipped, {failed} failed"
    );
    let over = knob_over(AmpGain::Plus6, 3.5);
    for (hz, over_db) in [(Some(100), -1.0), (Some(1_000), -2.0)] {
        let knob = knob_over(AmpGain::Plus3, over_db);
        assert_eq!(
            run(AmpGain::Plus3, knob, hz),
            (0, 0, 0),
            "{hz:?} Hz, {over_db} dB over the clip (knob {knob:.2} dB)"
        );
    }
    for hz in [100, 1_000] {
        let (skipped, _, limited) = run(AmpGain::Plus6, over, Some(hz));
        assert!(
            limited > 0 && skipped > 0,
            "{hz} Hz, 3.5 dB over the clip (knob {over:.2} dB): the budget never acted"
        );
    }
}

/// The hard cap on the class AB amp ([`crate::harmonics_circuit::work_cap`]),
/// whatever the drive, at 48 and 176.4 kHz with 128-frame callbacks: no
/// lane spends more than the span's share per solver sample of a callback
/// (plus one admitted solve per span), nor more than the sustained rate
/// over a run (plus the bucket). The signals need more than that without
/// the cap (checked on an uncapped copy): a steady 1 kHz tone 2 dB over the
/// clip (sustained), a tone 12 dB over it, and a burst of program with a
/// bright lead (a full-scale 3 kHz square) after quiet callbacks (span).
#[test]
fn every_callback_stays_under_the_evaluation_cap_at_48k() {
    assert_callback_evaluation_cap(48_000, 192_000);
}

#[test]
fn every_callback_stays_under_the_evaluation_cap_at_176k4() {
    assert_callback_evaluation_cap(176_400, 176_400);
}

fn assert_callback_evaluation_cap(rate: usize, solver_rate: usize) {
    use crate::harmonics_circuit::work_cap::{
        CAP_SAMPLES, FEEDBACK_CLIP_UNITS, FEEDBACK_DEPTH, FEEDBACK_SPAN_QUARTERS,
        FEEDBACK_SUSTAINED,
    };
    use crate::{Stage, harmonics::Harmonics};
    use audivane_protocol::{CircuitSolverRate, harmonics_system};
    use std::f64::consts::TAU;
    const BLOCK: usize = 128;
    let share = f64::from(FEEDBACK_SPAN_QUARTERS) / 4.0;
    let mut config = harmonics_system("class_ab_ss_amp").unwrap().to_config();
    config.active_circuits_mut().next().unwrap().solver_rate = CircuitSolverRate::Standard;
    let samples = BLOCK * solver_rate / rate;
    let spans = (samples / CAP_SAMPLES) as f64;
    let tone = |db: f64, blocks: usize| -> Vec<[f64; 2]> {
        (0..blocks * BLOCK)
            .map(|n| {
                let phase = TAU * (n * 1_000 % rate) as f64 / rate as f64;
                let g = db_to_lin(db) * (n as f64 / 768.0).min(1.0);
                [g * phase.cos(), -g * phase.sin()]
            })
            .collect()
    };
    // Program with a full-scale 3 kHz square on top: the costliest stress.
    let loud = |blocks: usize| {
        program(rate, blocks * BLOCK, 0.3, 1.0)
            .into_iter()
            .enumerate()
            .map(|(n, [l, r])| {
                let phase = TAU * (n * 3_000 % rate) as f64 / rate as f64;
                [l + phase.cos().signum(), r - phase.sin().signum()]
            })
            .collect::<Vec<_>>()
    };
    let quiet = program(rate, 24 * BLOCK, 0.1, 1.0);
    let burst: Vec<[f64; 2]> = quiet.into_iter().chain(loud(48)).collect();
    // The stock amp clips at 0 dB at Gain 0; a bare stage passes overs
    // as given. A steady tone at any drive now fits under the sustained rate
    // (its free work peaks near the clip at about 5.4 a sample), so the
    // steady case holds the costliest stress for the whole run.
    for (name, signal) in [
        ("steady", loud(160 * 4 * BLOCK / samples)),
        ("tone", tone(12.0, 48)),
        ("burst", burst),
    ] {
        // The busiest callback and the whole run, per solver sample.
        let play = |capped: bool| {
            let mut stage = Harmonics::try_new(&config, rate as f64, 2).unwrap();
            stage.set_master_volume_db(0.0);
            if !capped {
                stage.lift_work_cap();
            }
            let mut before: Vec<u64> = vec![0; 2];
            let mut busiest = 0.0_f64;
            for chunk in signal.as_chunks::<BLOCK>().0 {
                let mut left: [f64; BLOCK] = std::array::from_fn(|i| chunk[i][0]);
                let mut right: [f64; BLOCK] = std::array::from_fn(|i| chunk[i][1]);
                stage.process(&mut [&mut left, &mut right]);
                let circuit = stage.last_circuit().unwrap();
                let overrun =
                    (circuit.solve_stats().max_iter as usize + FEEDBACK_CLIP_UNITS) as f64;
                for (lane, now) in circuit.work_units_by_lane().enumerate() {
                    let spent = (now - before[lane]) as f64;
                    assert!(
                        !capped || spent <= share * samples as f64 + spans * overrun,
                        "{rate} Hz {name}, lane {lane}: {spent} weighted units"
                    );
                    busiest = busiest.max(spent / samples as f64);
                    before[lane] = now;
                }
            }
            let circuit = stage.last_circuit().unwrap();
            let run = (signal.len() / BLOCK * samples) as f64;
            let overrun = (circuit.solve_stats().max_iter as usize + FEEDBACK_CLIP_UNITS) as f64;
            let whole = circuit
                .work_units_by_lane()
                .map(|n| (n as f64 - FEEDBACK_DEPTH - overrun) / run)
                .fold(0.0, f64::max);
            (busiest, whole)
        };
        let (busiest, whole) = play(true);
        assert!(
            whole <= FEEDBACK_SUSTAINED,
            "{rate} Hz {name}: {whole} per sample sustained"
        );
        let (free_busiest, free_whole) = play(false);
        match name {
            "steady" => assert!(free_whole > FEEDBACK_SUSTAINED, "{rate} Hz: {free_whole}"),
            "burst" if samples == BLOCK => {
                assert!(
                    free_busiest > share && busiest <= share + 1.0,
                    "{rate} Hz: {free_busiest}"
                );
            }
            _ => {}
        }
    }
}

/// Each cell of an overload matrix row: the settled work and the blocks
/// the budget rendered.
#[cfg(test)]
fn matrix_cells(row: &str) -> Vec<(u64, u64)> {
    row.split(':')
        .skip(1)
        .map(|cell| {
            let settled = cell.split('/').nth(1).unwrap().split_whitespace().next();
            let limited = cell.split(" L").nth(1).unwrap().split_whitespace().next();
            (
                settled.unwrap().parse().unwrap(),
                limited.unwrap().parse().unwrap(),
            )
        })
        .collect()
}

/// The same drive at the amp, 6 dB over its clip, made with a hotter
/// Source, a hotter Source turned down at the knob, or the gain switch:
/// the budget sees it alike (it reads the drive against the amp's own
/// measured clip), so the caps and the work match.
#[test]
fn feedback_overload_caps_equal_drive_alike() {
    assert_equal_drive_overload_cap(&[1_000, 10_000], false);
}

#[cfg(feature = "qualification")]
#[test]
fn qualification_equal_drive_overload_caps_across_factoring_and_tones() {
    assert_equal_drive_overload_cap(&[20, 100, 400, 1_000, 4_000, 10_000], true);
}

fn assert_equal_drive_overload_cap(frequencies: &[usize], full_matrix: bool) {
    use audivane_protocol::{AmpGain, CircuitSolverRate};
    let base = matrix_config("tube_pre_ss_power", CircuitSolverRate::Standard);
    let mut gain = base.clone();
    gain.amp_gain = AmpGain::Plus6;
    let mut source = base.clone();
    scale_device(&mut source, "source", 6.0);
    let mut knob = base;
    scale_device(&mut knob, "source", 12.0);
    let mut rows = vec![
        (
            "gain",
            matrix_cells(&overload_matrix_frequencies(
                &gain,
                -0.001,
                0.0,
                frequencies,
            )),
        ),
        (
            "knob",
            matrix_cells(&overload_matrix_frequencies(
                &knob,
                -0.001,
                -6.0,
                frequencies,
            )),
        ),
    ];
    if full_matrix {
        rows.push((
            "source",
            matrix_cells(&overload_matrix_frequencies(
                &source,
                -0.001,
                0.0,
                frequencies,
            )),
        ));
    }
    let (_, reference) = &rows[0];
    assert_eq!(reference.len(), frequencies.len());
    assert!(reference.iter().any(|&(_, limited)| limited > 0));
    for (name, cells) in &rows[1..] {
        for (hz, ((work, limited), (want_work, want_limited))) in
            frequencies.iter().zip(cells.iter().zip(reference))
        {
            assert!(
                limited.abs_diff(*want_limited) <= 2,
                "{name} {hz} Hz: {limited} budget blocks against {want_limited} with the gain"
            );
            assert!(
                (*work as f64 - *want_work as f64).abs() <= 0.15 * *want_work as f64,
                "{name} {hz} Hz: settled work {work} against {want_work} with the gain"
            );
        }
    }
}

/// The blocks the budget rendered, for a 1 kHz tone at `input` (linear,
/// per frame) through `config`. The work cap is lifted: a steady tone at
/// the clip outruns it and falls back by design, which this does not read.
#[cfg(test)]
fn budget_blocks(
    config: &audivane_protocol::HarmonicsConfig,
    input: impl Fn(usize) -> f64,
) -> Vec<bool> {
    use std::f64::consts::TAU;
    const BLOCK: usize = 128;
    let mut chain = Chain::new(spec(
        ChainConfig {
            harmonics: Some(config.clone()),
            eq: Some(flat_profile(0.001)),
            ..ChainConfig::neutral()
        },
        2,
        BLOCK,
    ));
    chain.pipeline.harmonics.as_mut().unwrap().lift_work_cap();
    let mut out = [0; BLOCK * 2];
    (0..40)
        .map(|block| {
            let mut x = [0.0_f32; BLOCK * 2];
            for (i, frame) in x.as_chunks_mut::<2>().0.iter_mut().enumerate() {
                let at = block * BLOCK + i;
                let phase = TAU * (at * 1_000 % 48_000) as f64 / 48_000.0;
                let g = input(at);
                *frame = [(g * phase.cos()) as f32, (-g * phase.sin()) as f32];
            }
            chain.process_f32(&x, &mut out);
            let circuit = chain.pipeline.harmonics.as_ref().unwrap().last_circuit();
            circuit.unwrap().feedback_overload_rendering()
        })
        .collect()
}

/// A knob turned up: the budget reads the drive through the knob's ramp
/// frame by frame (as the stage plays it), never charging a whole block at
/// the ramp's end.
#[test]
fn feedback_overload_follows_a_knob_ramp() {
    use crate::Stage;
    let config = matrix_config(
        "class_ab_ss_amp",
        audivane_protocol::CircuitSolverRate::Standard,
    );
    let mut stage = crate::harmonics::Harmonics::try_new(&config, 48_000.0, 1).unwrap();
    stage.set_master_volume_db(-30.0);
    stage.process(&mut [&mut [0.0; 128][..]]);
    let quiet = stage.feedback_source_scale().apply(1.0);
    stage.set_master_volume_db(0.0);
    let mut scale = stage.feedback_source_scale();
    let read: Vec<f64> = (0..480).map(|_| scale.step(1.0)).collect();
    let full = scale.apply(1.0);
    assert!((quiet / full - crate::db_to_lin(-30.0)).abs() < 1e-9);
    for (i, &r) in read.iter().enumerate() {
        let t = i as f64 / 480.0;
        let k = quiet + (full - quiet) * (0.5 - 0.5 * (std::f64::consts::PI * t).cos());
        assert!(
            (r - k).abs() < 1e-9 * full,
            "frame {i}: read {r}, the ramp plays {k}"
        );
    }
}

/// With amp protection on, the protection holds the amp under its clip:
/// the budget never engages, however far the gain switch and the Source
/// push the drive.
#[test]
fn feedback_overload_stays_off_under_amp_protection() {
    use audivane_protocol::{AmpGain, AmpProtection, CircuitSolverRate};
    let mut config = matrix_config("class_ab_ss_amp", CircuitSolverRate::Standard);
    config.amp_gain = AmpGain::Plus6;
    config.amp_protection = AmpProtection::Limiter;
    scale_device(&mut config, "source", 6.0);
    let blocks = budget_blocks(&config, |_| 1.0);
    assert!(blocks.iter().all(|&l| !l), "{blocks:?}");
}

#[test]
#[ignore = "report: cargo nextest run -p audivane-dsp-core --lib --run-ignored only --no-capture -E 'test(overload_work_matrix)'"]
fn overload_work_matrix() {
    use audivane_protocol::{AmpGain, CircuitSolverRate};
    for id in ["class_ab_ss_amp", "tube_pre_ss_power"] {
        for tier in [CircuitSolverRate::Standard, CircuitSolverRate::High] {
            for db in [0.0, 1.5, 3.0, 6.0, 12.0] {
                // Over full scale as a hotter Source (the chain clips its
                // Source point at full scale).
                let mut config = matrix_config(id, tier);
                scale_device(&mut config, "source", db);
                println!(
                    "{id} {tier:?} source {db:+}{}",
                    overload_matrix_row(&config, -0.001, 0.0)
                );
            }
            for (gain, knob, name) in [
                (AmpGain::Plus3, 0.0, "gain +3 knob 0"),
                (AmpGain::Plus6, -3.1, "gain +6 knob -3.1"),
            ] {
                let mut config = matrix_config(id, tier);
                config.amp_gain = gain;
                println!(
                    "{id} {tier:?} {name}{}",
                    overload_matrix_row(&config, -0.001, knob)
                );
            }
            for db in [12.0, 15.0, 18.0] {
                let mut config = matrix_config(id, tier);
                scale_device(&mut config, "source", db);
                println!(
                    "{id} {tier:?} edit src {db:+}{}",
                    overload_matrix_row(&config, -0.001, 0.0)
                );
            }
        }
    }
}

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
fn handed_over_peak(
    playing: &audivane_protocol::HarmonicsConfig,
    next: &audivane_protocol::HarmonicsConfig,
    mode: &str,
    split: bool,
) -> f64 {
    use crate::workers::LanePool;
    use std::time::Duration;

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
    let input: Vec<f32> = [0.1_f32, -0.2].repeat(BLOCK);
    let run = |chain: &mut Chain, blocks: usize| {
        let mut out = vec![0; chain.output_frames(BLOCK) * 2];
        let mut peak = 0.0_f64;
        for _ in 0..blocks {
            chain.process_f32(&input, &mut out);
            for v in &out {
                peak = peak.max((f64::from(*v) / 2_147_483_648.0).abs());
            }
        }
        peak
    };
    let (mut old, mut new) = (build(playing), build(next));
    let pool = split.then(|| {
        let pool = LanePool::spawn(1, |_| ()).unwrap();
        assert!(pool.wait_started(Duration::from_secs(1)));
        // Either may decline (its Harmonics then runs whole).
        old.attach_workers(&pool);
        new.attach_workers(&pool);
        pool
    });
    run(&mut old, 1_200);
    assert!(run(&mut old, 1) < 1e-3, "the playing chain has settled");
    // A loaded test host can miss a worker deadline, leaving a lane out at
    // the handover, which then starts that filter at rest. Wait it back.
    let until = std::time::Instant::now() + Duration::from_secs(2);
    while !old.pipeline.split.as_ref().is_none_or(|s| s.all_idle()) {
        assert!(std::time::Instant::now() < until, "lanes came back");
        std::thread::sleep(Duration::from_micros(200));
    }
    match mode {
        "warm" => assert!(new.inherit_filter_state(&mut old, usize::MAX)),
        "take" => assert!(new.take_input_filter_state(&mut old)),
        "overlap" => assert!(new.take_stage_overlap_input_state(&mut old).is_some()),
        "cold" => {}
        _ => unreachable!(),
    }
    let peak = run(&mut new, 50);
    drop(pool);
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

/// An edit that moves Harmonics between the whole stage and per-channel
/// workers keeps an unchanged device's state (review: the power amp's sag
/// in `tube_pre_ss_power` switches the placement, and the preamp lost its
/// settled offset).
#[test]
fn a_placement_change_keeps_the_input_high_pass() {
    use audivane_protocol::{HarmonicsDeviceKind, HarmonicsLayer};

    let with_sag = approximations("tube_pre_ss_power", |_| {});
    let without = approximations("tube_pre_ss_power", |h| {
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
    // The silent take-overs refuse a placement change: it warms up.
    for (playing, next) in [(&with_sag, &without), (&without, &with_sag)] {
        let peak = handed_over_peak(playing, next, "warm", true);
        assert!(peak < 2e-3, "{peak}");
    }
    assert!(handed_over_peak(&with_sag, &without, "cold", true) > 0.05);
}
