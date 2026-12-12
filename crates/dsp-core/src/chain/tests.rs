//! General chain rendering tests and shared fixtures.

mod ab;
mod class_ab;
mod dc_handover;
mod rational_grid;

use super::*;
use crate::level::ab_level::AbLevel;
use crate::level::gain::StereoGainRamp;
use crate::math::db::db_to_lin;
use crate::output::dither::ClipStats;
use audivane_protocol::{Band, DitherKind, EqProfile, FilterType, OutputConfig, RateTarget};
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
    up4.upsampler = crate::upsampling::resample::ManualConfig {
        target: RateTarget::Ratio(4),
        taps: 256,
        ..Default::default()
    }
    .into_upsampler_config()
    .unwrap();
    let mut rational = eq.clone();
    rational.upsampler = crate::upsampling::resample::ManualConfig {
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
    use crate::chain::workers::LanePool;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    const BLOCK: usize = 127;
    let mut config = ChainConfig {
        upsampler: crate::upsampling::resample::ManualConfig {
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
            ir_lead: None,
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
        upsampler: crate::upsampling::resample::ManualConfig {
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
        crate::math::db::lin_to_db(peak) > 2.5,
        "true peak {:.2} dBFS",
        crate::math::db::lin_to_db(peak)
    );
    assert!(clipped > 0);
    for mode in [LimiterMode::Limit, LimiterMode::AutoHeadroom] {
        let (peak, clipped) = intersample_over(mode);
        assert!(
            crate::math::db::lin_to_db(peak) <= -0.5 + 1e-6,
            "{mode:?}: true peak {:.2} dBFS",
            crate::math::db::lin_to_db(peak)
        );
        assert_eq!(clipped, 0, "{mode:?}");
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

    let pool = crate::chain::workers::LanePool::spawn(1, |_| {}).unwrap();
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
    crate::output::bypass::i32_to_f32(&ints, &mut samples);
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
