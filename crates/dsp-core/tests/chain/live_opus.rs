#[path = "../common/live_ab.rs"]
mod live_ab;

use audivane_dsp_core::chain::{AbChain, Chain, ChainSpec};
use audivane_dsp_core::level::ab_level::AbLevel;
use audivane_protocol::{ChainConfig, CodecConfig, DitherKind, OutputConfig};

fn spec(rate: Option<u32>) -> ChainSpec {
    ChainSpec {
        config: ChainConfig {
            codec: rate.map(|kbps| CodecConfig {
                kind: audivane_protocol::LiveCodec::Opus,
                enabled: true,
                kbps,
            }),
            output: OutputConfig {
                bits: 32,
                dither: DitherKind::None,
            },
            ..ChainConfig::neutral()
        },
        sample_rate: 48_000,
        channels: 2,
        max_block: 257,
        irs: None,
    }
}

fn compare(a: Option<u32>, b: Option<u32>) {
    let pair = AbChain::new(spec(a), spec(b), AbLevel::fixed(0.)).unwrap();
    live_ab::check_flips(pair, Chain::new(spec(a)), Chain::new(spec(b)), 360);
}

#[test]
fn one_opus_side_delays_the_dry_side_once() {
    compare(Some(64), None);
    compare(None, Some(192));
}

#[test]
fn simultaneous_opus_rates_keep_independent_packet_history() {
    compare(Some(64), Some(192));
}

#[test]
fn mixed_codecs_align_to_the_longer_side_without_losing_state() {
    use audivane_protocol::LiveCodec::*;
    let profiles = [
        (Opus, 128, 360),
        (Lc3, 128, 600),
        (Pcm16, 1536, 0),
        (Sbc, 320, 201),
        (Aptx, 384, 94),
        (AptxHd, 576, 94),
        (Ldac, 990, 256),
    ];
    for (i, &(kind, kbps, latency)) in profiles.iter().enumerate() {
        let (other, rate, delay) = profiles[(i + 1) % profiles.len()];
        let mut a = spec(Some(kbps));
        a.config.codec.as_mut().unwrap().kind = kind;
        let mut b = spec(Some(rate));
        b.config.codec.as_mut().unwrap().kind = other;
        let pair = AbChain::new(a.clone(), b.clone(), AbLevel::fixed(0.)).unwrap();
        live_ab::check_flips(pair, Chain::new(a), Chain::new(b), latency.max(delay));
    }
}

#[test]
fn pcm16_rounds_and_saturates_without_packet_delay() {
    let mut s = spec(Some(1536));
    s.config.codec.as_mut().unwrap().kind = audivane_protocol::LiveCodec::Pcm16;
    let mut c = Chain::new(s);
    let mut output = [0; 6];
    c.process_f32(
        &[1., -1., 0.5 / 32768., 1.5 / 32768., -0.51 / 32768., -0.5],
        &mut output,
    );
    assert_eq!(
        output,
        [32767 << 16, i32::MIN, 0, 2 << 16, -65536, -(1 << 30)]
    );
    assert_eq!(c.latency_out_frames(), 0);
}

/// Run from a staged Linux bin/ to use the same library discovery as the
/// installed daemon. Pace silent in-memory processing like the 48 kHz host.
#[cfg(target_os = "linux")]
#[test]
fn packaged_worker_pairs_match_offline_references_at_live_switches() {
    use audivane_dsp_core::chain::{Side, codec_workers_available};
    use audivane_protocol::LiveCodec::*;
    use std::time::{Duration, Instant};
    if std::env::var_os("AUDIVANE_TEST_CODEC_BUNDLE").is_none() {
        return;
    }
    assert!(codec_workers_available());
    let configured = |kind, kbps| {
        let mut s = spec(Some(kbps));
        s.config.codec.as_mut().unwrap().kind = kind;
        s
    };
    let exercise = |a: ChainSpec, b: ChainSpec| {
        #[cfg(feature = "coupled-fit")]
        let (mut pair, [left, right]) = (
            AbChain::new_for_period(
                a.clone(),
                b.clone(),
                AbLevel::fixed(0.),
                [None, None],
                [None, None],
                Some(256),
            )
            .unwrap(),
            [a, b].map(|s| Chain::try_new_for_period(s, None, None, Some(256)).unwrap()),
        );
        #[cfg(not(feature = "coupled-fit"))]
        let (mut pair, [left, right]) = (
            AbChain::new(a.clone(), b.clone(), AbLevel::fixed(0.)).unwrap(),
            [a, b].map(Chain::new),
        );
        let delays = [left.latency_out_frames(), right.latency_out_frames()];
        let delay = delays[0].max(delays[1]);
        assert_eq!(pair.latency_out_frames(), delay);
        let input: Vec<_> = (0..256 * 2 * 160)
            .map(|i| (i as f32 * 0.061).sin() * 0.2)
            .collect();
        let reference = |mut chain: Chain| {
            chain.prepare_file_codec();
            let pad = 2 * (delay - chain.latency_out_frames());
            let mut out = vec![0; input.len() + pad];
            for (src, dst) in input.chunks(512).zip(out[pad..].chunks_mut(512)) {
                chain.process_f32(src, dst);
            }
            assert!(!chain.codec_fault());
            assert!(out.iter().any(|v| *v != 0));
            out
        };
        let refs = [reference(left), reference(right)];
        let start = Instant::now();
        let pace = |frames: usize| {
            let target = start + Duration::from_secs_f64(frames as f64 / 48_000.);
            std::thread::sleep(target.saturating_duration_since(Instant::now()));
        };

        // Leave decoded audio and a partial worker packet from a different
        // stream. The restart must match fresh offline chains from frame zero.
        let preroll = delay + 137;
        let mut frames = 0;
        for src in input[input.len() - 2 * preroll..].chunks(512) {
            pair.process_f32(src, &mut [0; 512][..src.len()]);
            assert!(!pair.codec_fault(), "preroll frame {frames}");
            frames += src.len() / 2;
            pace(frames);
        }
        pair.reset();
        assert_eq!(pair.latency_out_frames(), delay);
        for (block, src) in input.chunks(512).enumerate() {
            let side = (block / 13) % 2;
            if block % 13 == 0 {
                pair.select([Side::A, Side::B][side], 0);
            }
            let mut dst = [0; 512];
            pair.process_f32(src, &mut dst);
            assert!(!pair.codec_fault(), "block {block}");
            assert_eq!(
                dst,
                refs[side][block * 512..(block + 1) * 512],
                "block {block}"
            );
            pace(preroll + (block + 1) * 256);
        }
        delays
    };

    let [aac, mp3_64] = exercise(configured(Aac, 128), configured(Mp3, 64));
    let [mp2, vorbis] = exercise(configured(Mp2, 192), configured(OggVorbis, 128));
    let [mp3_192, mp3_128] = exercise(configured(Mp3, 192), configured(Mp3, 128));

    // The former fixed delays are regression ceilings only.
    for delay in [aac, mp2, vorbis] {
        assert!((1..8192).contains(&delay), "worker delay {delay}");
    }
    assert!(mp3_64 <= 12_288);
    assert!(0 < mp3_192 && mp3_192 < mp3_128 && mp3_128 < mp3_64);
}

fn rational(mut s: ChainSpec) -> ChainSpec {
    use audivane_dsp_core::upsampling::resample::ManualConfig;
    s.config.upsampler = ManualConfig {
        target: audivane_protocol::RateTarget::Rate(44_100),
        taps: 32,
        taps_unit: audivane_protocol::TapsUnit::Input,
        cutoff: 0.95,
        ..Default::default()
    }
    .into_upsampler_config()
    .unwrap();
    s
}

#[test]
fn dry_side_is_padded_before_fractional_rate_conversion() {
    let dry = rational(spec(None));
    let wet = rational(spec(Some(96)));
    let mut reference = Chain::new(dry.clone());
    let mut ab = AbChain::new(dry, wet, AbLevel::fixed(0.)).unwrap();
    assert!(!reference.inherit_filter_state_from_ab(&mut ab, usize::MAX));
    for phase in [0, 97] {
        ab.reset_to(phase);
        reference.reset_to(phase);
        let input: Vec<_> = (0..8192).map(|i| (i as f32 * 0.071).sin() * 0.2).collect();
        let padded: Vec<_> = std::iter::repeat_n(0., 720)
            .chain(input.iter().copied())
            .collect();
        for (x, y) in input.chunks(362).zip(padded.chunks(362)) {
            let n = ab.output_frames(x.len() / 2) * 2;
            let mut actual = vec![0; n];
            let mut expected = vec![0; n];
            ab.process_f32(x, &mut actual);
            reference.process_f32(&y[..x.len()], &mut expected);
            assert_eq!(actual, expected);
        }
    }
}

#[cfg(all(target_os = "linux", feature = "coupled-fit"))]
#[test]
fn packaged_worker_rational_pair_aligns_before_resampling_across_chunks() {
    use audivane_protocol::LiveCodec::*;
    use std::time::{Duration, Instant};
    if std::env::var_os("AUDIVANE_TEST_CODEC_BUNDLE").is_none() {
        return;
    }
    let make = |kind| {
        let mut s = rational(spec(Some(128)));
        s.config.codec.as_mut().unwrap().kind = kind;
        s
    };
    // The callback spans two DSP chunks. With a 512-frame allowance
    // Vorbis trails AAC by 768 input frames, 705.6 output frames.
    let mut pair = AbChain::new_for_period(
        make(Aac),
        make(OggVorbis),
        AbLevel::fixed(0.),
        [None, None],
        [None, None],
        Some(512),
    )
    .unwrap();
    // The same AAC stream with 768 extra frames is the exact reference.
    let mut reference = Chain::try_new_for_period(make(Aac), None, None, Some(896)).unwrap();
    reference.prepare_file_codec();
    assert_eq!(pair.latency_out_frames(), reference.latency_out_frames());
    let input: Vec<_> = (0..512 * 2 * 80)
        .map(|i| (i as f32 * 0.061).sin() * 0.2)
        .collect();
    let start = Instant::now();
    let mut heard = false;
    for (block, period) in input.chunks(1024).enumerate() {
        for src in period.chunks(512) {
            let n = pair.output_frames(src.len() / 2) * 2;
            let mut expected = vec![0; n];
            let mut got = vec![0; n];
            reference.process_f32(src, &mut expected);
            pair.process_f32(src, &mut got);
            assert!(!pair.codec_fault() && !reference.codec_fault());
            assert_eq!(got, expected, "block {block}");
            heard |= got.iter().any(|&s| s != 0);
        }
        let target = start + Duration::from_secs_f64((block + 1) as f64 * 512. / 48000.);
        std::thread::sleep(target.saturating_duration_since(Instant::now()));
    }
    assert!(heard);
}
