use super::*;
use audivane_protocol::{ALLOWED_RATES, MAX_OUTPUT_RATE};

#[test]
fn engine_formats_map_to_windows_layouts_and_back() {
    let want = [
        (SampleFormat::S32, 32, 32, 4),
        (SampleFormat::S24, 32, 24, 4),
        (SampleFormat::S24_3, 24, 24, 3),
        (SampleFormat::S16, 16, 16, 2),
    ];
    for (fmt, container, valid, bytes) in want {
        let w = wire_format(fmt);
        assert_eq!(
            (w.container_bits, w.valid_bits),
            (container, valid),
            "{fmt:?}"
        );
        assert_eq!(bytes_per_sample(fmt), bytes, "{fmt:?}");
        assert_eq!(sample_format(container, valid), Some(fmt));
        // The dither target is the valid bits, as with ALSA sbits.
        assert_eq!(u32::from(valid), fmt.bits(), "{fmt:?}");
    }
    assert_eq!(sample_format(32, 20), None);
    assert_eq!(sample_format(24, 20), None);
}

#[test]
fn a_wave_format_has_the_windows_block_and_byte_rate() {
    let wf = WaveFormat::new(SampleFormat::S24, 96_000, 2, SPEAKERS_STEREO);
    assert_eq!(wf.block_align(), 8);
    assert_eq!(wf.avg_bytes_per_sec(), 768_000);
    assert_eq!(wf.sample_format(), Some(SampleFormat::S24));
    let packed = WaveFormat::new(SampleFormat::S24_3, 44_100, 2, SPEAKERS_STEREO);
    assert_eq!(packed.block_align(), 6);
    assert_eq!(packed.avg_bytes_per_sec(), 264_600);
}

#[test]
fn only_full_width_mono_and_stereo_have_a_plain_form() {
    let wf = |fmt, ch| WaveFormat::new(fmt, 48_000, ch, 0);
    assert!(wf(SampleFormat::S16, 2).has_plain_form());
    assert!(wf(SampleFormat::S24_3, 1).has_plain_form());
    assert!(wf(SampleFormat::S32, 2).has_plain_form());
    // 24 valid bits in 32 needs the extensible form to say so.
    assert!(!wf(SampleFormat::S24, 2).has_plain_form());
    // Beyond stereo the speaker mask needs it too.
    assert!(!wf(SampleFormat::S16, 4).has_plain_form());
}

#[test]
fn speaker_masks_follow_the_channel_count() {
    assert_eq!(channel_mask(2, None), SPEAKERS_STEREO);
    assert_eq!(channel_mask(2, Some((8, 0x63f))), SPEAKERS_STEREO);
    assert_eq!(channel_mask(1, None), SPEAKERS_MONO);
    assert_eq!(channel_mask(8, Some((8, 0x63f))), 0x63f);
    assert_eq!(channel_mask(4, Some((8, 0x63f))), 0);
}

/// 32/24 is left-justified on Windows: the top 24 bits in place, the low
/// byte zero. ALSA S24_LE would shift right instead.
#[test]
fn s24_in_32_keeps_the_top_24_bits_in_place() {
    let samples = [0x1234_56FF_i32, i32::MIN, -1];
    let mut out = [0xAAu8; 12];
    let n = pack(SampleFormat::S24, &samples, None, 2, &mut out);
    assert_eq!(n, 12);
    assert_eq!(&out[0..4], &[0x00, 0x56, 0x34, 0x12]);
    assert_eq!(&out[4..8], &[0x00, 0x00, 0x00, 0x80]);
    assert_eq!(&out[8..12], &[0x00, 0xFF, 0xFF, 0xFF]);
}

#[test]
fn the_other_formats_pack_as_their_bytes_on_the_wire() {
    let s = 0x1234_5678_i32;
    let mut out = [0u8; 4];
    assert_eq!(pack(SampleFormat::S32, &[s], None, 1, &mut out), 4);
    assert_eq!(out, [0x78, 0x56, 0x34, 0x12]);
    assert_eq!(pack(SampleFormat::S24_3, &[s], None, 1, &mut out), 3);
    assert_eq!(&out[..3], &[0x56, 0x34, 0x12]);
    assert_eq!(pack(SampleFormat::S16, &[s], None, 1, &mut out), 2);
    assert_eq!(&out[..2], &[0x34, 0x12]);
}

#[test]
fn a_mapped_pack_places_channels_and_zeros_the_rest_in_every_format() {
    let samples = [0x1111_1100_i32, -0x2222_2200, 0x3333_3300, -0x4444_4400];
    for fmt in PROBE_FORMATS {
        let bps = bytes_per_sample(fmt);
        let mut plain = [0u8; 16];
        let n_plain = pack(fmt, &samples, None, 2, &mut plain);
        let mut wide = [0xAAu8; 2 * 6 * 4];
        let n = pack(fmt, &samples, Some(&[4, 1]), 6, &mut wide);
        assert_eq!(n, 2 * 6 * bps, "{fmt:?}");
        for frame in 0..2 {
            for ch in 0..6 {
                let got = &wide[(frame * 6 + ch) * bps..][..bps];
                let src = match ch {
                    4 => Some(2 * frame),
                    1 => Some(2 * frame + 1),
                    _ => None,
                };
                match src {
                    Some(i) => assert_eq!(got, &plain[i * bps..(i + 1) * bps], "{fmt:?}"),
                    None => assert!(got.iter().all(|&b| b == 0), "{fmt:?} ch {ch}"),
                }
            }
        }
        assert!(wide[n..].iter().all(|&b| b == 0xAA));
        assert_eq!(n_plain, 4 * bps);
    }
}

#[test]
fn the_output_map_is_plain_only_for_in_order_channels() {
    assert_eq!(output_map(2, 2, &[]), None);
    assert_eq!(output_map(2, 2, &[0, 1]), None);
    assert_eq!(output_map(2, 2, &[1, 0]), Some(vec![1, 0]));
    assert_eq!(output_map(2, 8, &[]), Some(vec![0, 1]));
    assert_eq!(output_map(2, 8, &[6, 7]), Some(vec![6, 7]));
}

#[test]
fn periods_convert_to_100ns_and_back() {
    // 480 frames at 48 kHz is 10 ms.
    assert_eq!(frames_to_hns(480, 48_000), 100_000);
    assert_eq!(hns_to_frames(100_000, 48_000), 480);
    // 441 at 44.1 kHz is 10 ms; 128 at 44.1 kHz rounds to nearest.
    assert_eq!(frames_to_hns(441, 44_100), 100_000);
    assert_eq!(frames_to_hns(128, 44_100), 29_025);
    for rate in [
        44_100, 48_000, 88_200, 96_000, 176_400, 192_000, 352_800, 384_000,
    ] {
        for frames in [32, 64, 128, 441, 480, 512, 1024, 2048, 4096] {
            assert_eq!(
                hns_to_frames(frames_to_hns(frames, rate), rate),
                frames,
                "{frames} @ {rate}"
            );
        }
    }
}

#[test]
fn the_period_is_clamped_to_the_device_minimum() {
    // 64 frames at 48 kHz is 1.33 ms; a 3 ms minimum wins.
    assert_eq!(period_hns(64, 48_000, 30_000), 30_000);
    assert_eq!(period_hns(1024, 48_000, 30_000), 213_333);
    assert_eq!(period_hns(0, 48_000, 0), frames_to_hns(1, 48_000));
}

#[test]
fn the_period_scales_with_the_ratio() {
    assert_eq!(scaled_period(1024, RateRatio::integer(4), 480), 4096);
    assert_eq!(scaled_period(1024, RateRatio::ONE, 480), 1024);
    // 147/160 (48 -> 44.1 kHz) rounds.
    assert_eq!(scaled_period(1024, RateRatio::new(147, 160), 480), 941);
    // A tiny quantum falls back to the configured period.
    assert_eq!(scaled_period(16, RateRatio::integer(4), 480), 480);
}

#[test]
fn the_open_tries_the_fewest_channels_then_the_devices_own() {
    assert_eq!(channel_counts(2, None), vec![2]);
    assert_eq!(channel_counts(2, Some(2)), vec![2]);
    assert_eq!(channel_counts(2, Some(8)), vec![2, 8]);
    assert_eq!(channel_counts(4, Some(2)), vec![4]);
    assert_eq!(channel_counts(2, Some(200)), vec![2]);
}

#[test]
fn candidate_formats_put_the_preferred_one_first() {
    assert_eq!(candidate_formats(None, false), FORMAT_PREFERENCE.to_vec());
    assert_eq!(
        candidate_formats(Some(SampleFormat::S16), false),
        vec![
            SampleFormat::S16,
            SampleFormat::S32,
            SampleFormat::S24,
            SampleFormat::S24_3
        ]
    );
    assert_eq!(
        candidate_formats(Some(SampleFormat::S24), true),
        vec![SampleFormat::S24]
    );
}

/// A typical USB Audio 2 DAC on the inbox driver: 32/24 and 16 up to
/// 384 kHz, 32/32 nowhere, packed 24 nowhere.
fn usb_dac(channels: u32, rate: u32, fmt: SampleFormat) -> bool {
    channels == 2
        && [
            44_100, 48_000, 88_200, 96_000, 176_400, 192_000, 352_800, 384_000,
        ]
        .contains(&rate)
        && matches!(fmt, SampleFormat::S24 | SampleFormat::S16)
}

fn probe_usb_dac() -> DeviceCapabilities {
    let rates = audivane_io_core::output_plan::probe_rates(ALLOWED_RATES, 64, MAX_OUTPUT_RATE);
    build_caps("{0.0.0.00000000}.{test}", &[2, 8], &rates, usb_dac)
}

#[test]
fn the_probe_reports_rates_formats_and_valid_bits() {
    let caps = probe_usb_dac();
    assert_eq!(caps.channels, 2);
    assert_eq!(caps.rate_min, 44_100);
    assert_eq!(caps.rate_max, 384_000);
    assert_eq!(caps.formats, vec![SampleFormat::S16, SampleFormat::S24]);
    assert_eq!(caps.supported_rates().len(), 8);
    let at = caps.rates.iter().find(|r| r.rate == 96_000).unwrap();
    let s24 = at
        .formats
        .iter()
        .find(|f| f.format == SampleFormat::S24)
        .unwrap();
    assert_eq!(s24.sbits, Some(24));
    assert!(!caps.supports(705_600, SampleFormat::S24));
    // The 8-channel mode is there and empty.
    assert_eq!(caps.modes.len(), 2);
    assert!(caps.modes[1].rates.is_empty());
}

#[test]
fn the_ladder_plans_from_the_probe() {
    let caps = probe_usb_dac();
    let plan = |rate: u32, ratio: u32| {
        plan_modes(
            &caps,
            2,
            rate,
            &ratio_ladder(RateRatio::integer(ratio)),
            &FORMAT_PREFERENCE,
        )
        .unwrap()
        .map(|(view, r, f)| (view.channels, r.up, f))
    };
    // x8 of 44.1 kHz (352.8 kHz) is there; S24 is the best format.
    assert_eq!(plan(44_100, 8).unwrap(), (2, 8, SampleFormat::S24));
    // x16 (705.6 kHz) is not: the ladder halves to x8.
    assert_eq!(plan(44_100, 16).unwrap(), (2, 8, SampleFormat::S24));
    // x3 of 48 kHz (144 kHz) is not: x2.
    assert_eq!(plan(48_000, 3).unwrap(), (2, 2, SampleFormat::S24));
    // A graph rate the device cannot play at any ratio is a refusal.
    let refused = plan(705_600, 1).unwrap_err();
    assert!(refused.rejected.contains("705600"), "{refused}");
}

#[test]
fn an_empty_probe_leaves_the_open_blind() {
    let caps = build_caps("x", &[2], &[44_100, 48_000], |_, _, _| false);
    assert!(plan_modes(&caps, 2, 44_100, &[RateRatio::ONE], &FORMAT_PREFERENCE).is_none());
}

#[derive(Debug, PartialEq)]
enum Fake {
    Refused,
    Busy,
}

#[test]
fn a_blind_walk_steps_down_refused_ratios() {
    let ladder = ratio_ladder(RateRatio::integer(8));
    let mut tried = Vec::new();
    let (taken, refused, transient) = walk_ladder(
        &[2],
        &ladder,
        44_100,
        |e: &Fake| *e == Fake::Refused,
        |ch, r| {
            tried.push((ch, r.up));
            if r.up > 2 {
                Err(Fake::Refused)
            } else {
                Ok(r.up)
            }
        },
    );
    assert_eq!(taken.unwrap(), (RateRatio::integer(2), 2));
    assert_eq!(tried, vec![(2, 8), (2, 4), (2, 2)]);
    assert_eq!(refused, vec![RateRatio::integer(8), RateRatio::integer(4)]);
    assert!(transient.is_empty());
}

#[test]
fn a_blind_walk_widens_only_after_refusals() {
    // Refused at 2 channels everywhere: the 8-channel count opens.
    let (taken, _, _) = walk_ladder(
        &[2, 8],
        &[RateRatio::integer(2), RateRatio::ONE],
        48_000,
        |e: &Fake| *e == Fake::Refused,
        |ch, r| {
            if ch == 2 {
                Err(Fake::Refused)
            } else {
                Ok((ch, r.up))
            }
        },
    );
    assert_eq!(taken.unwrap().1, (8, 2));
    // A busy device at 2 channels stops the walk: no wider count.
    let mut tried = Vec::new();
    let (taken, refused, transient) = walk_ladder(
        &[2, 8],
        &[RateRatio::integer(2), RateRatio::ONE],
        48_000,
        |e: &Fake| *e == Fake::Refused,
        |ch, r| {
            tried.push(ch);
            if r.up == 2 {
                Err::<(), _>(Fake::Refused)
            } else {
                Err(Fake::Busy)
            }
        },
    );
    assert_eq!(taken.unwrap_err(), Some(Fake::Busy));
    assert_eq!(tried, vec![2, 2]);
    assert_eq!(refused, vec![RateRatio::integer(2)]);
    assert_eq!(transient, vec![RateRatio::ONE]);
}
