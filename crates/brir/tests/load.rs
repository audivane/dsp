//! Loader tests against the tiny synthetic SOFA files
//! (`crates/brir/tools/gen_fixtures.py` regenerates them) and generated WAVs.

use audivane_dsp_brir::{Angles, load, taps};
use audivane_dsp_core::convolution::conv::MAX_COMBINED_IR_TAPS;
use hound::{SampleFormat, WavSpec, WavWriter};
use std::path::Path;

fn fixture(name: &str) -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join(name)
}

/// The fixture IRs: `base = (tag + 1) * 0.02` (5% less on the right ear,
/// opposite in sign), sample `k` is `base * (0.5 + 0.01 k)`, 16 taps for the
/// HRIR files and 8 for the others.
fn pattern(tag: usize, ear: usize, len: usize) -> Vec<f64> {
    let sign = if ear == 0 { 1.0 } else { -1.0 };
    let base = (tag + 1) as f64 * 0.02 * if ear == 0 { 1.0 } else { 0.95 };
    (0..len)
        .map(|n| sign * base * (0.5 + n as f64 * 0.01))
        .collect()
}

fn close(a: &[f64], b: &[f64]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| (x - y).abs() < 1e-12)
}

#[test]
fn simple_free_field_hrir_picks_the_nearest_measurements() {
    let set = load(&fixture("simple_free_field_hrir.sofa"), Angles::default()).unwrap();
    assert_eq!(set.sample_rate, 48_000);
    assert_eq!(set.irs[0].len(), 16);
    assert!(set.source.contains("SimpleFreeFieldHRIR"));
    assert!((set.left.azimuth_deg - 30.0).abs() < 1e-9);
    assert!((set.right.azimuth_deg + 30.0).abs() < 1e-9);
    assert!(set.left.distance_deg < 1e-9 && set.right.distance_deg < 1e-9);
    // +30 is measurement 3, -30 measurement 1; receiver 0 is +y (left).
    assert!(close(&set.irs[0], &pattern(3, 0, 16)), "LL");
    assert!(close(&set.irs[1], &pattern(3, 1, 16)), "LR");
    assert!(close(&set.irs[2], &pattern(1, 0, 16)), "RL");
    assert!(close(&set.irs[3], &pattern(1, 1, 16)), "RR");

    // A requested angle between grid positions reports the angular miss.
    let set = load(
        &fixture("simple_free_field_hrir.sofa"),
        Angles {
            azimuth_deg: 40.0,
            elevation_deg: 0.0,
        },
    )
    .unwrap();
    assert!((set.left.azimuth_deg - 30.0).abs() < 1e-9);
    assert!((set.left.distance_deg - 10.0).abs() < 1e-9);
}

#[test]
fn multi_speaker_brir_uses_the_two_nearest_emitters() {
    let set = load(&fixture("multi_speaker_brir.sofa"), Angles::default()).unwrap();
    assert_eq!(set.irs[0].len(), 8);
    assert!(set.source.contains("MultiSpeakerBRIR"));
    assert!((set.left.azimuth_deg - 30.0).abs() < 1e-9);
    assert!((set.right.azimuth_deg + 30.0).abs() < 1e-9);
    // Measurement 0 (facing front), emitter 0 is the left one and 1 the
    // right one: IR layout (M, R, E, N).
    assert!(close(&set.irs[0], &pattern(0, 0, 8)), "LL");
    assert!(close(&set.irs[1], &pattern(0, 1, 8)), "LR");
    assert!(close(&set.irs[2], &pattern(1, 0, 8)), "RL");
    assert!(close(&set.irs[3], &pattern(1, 1, 8)), "RR");
}

#[test]
fn single_room_srir_uses_the_files_two_receivers() {
    let set = load(&fixture("single_room_srir.sofa"), Angles::default()).unwrap();
    assert_eq!(set.irs[0].len(), 8);
    assert!(set.source.contains("SingleRoomSRIR"));
    // Sources at +40/-40: the nearest to +/-30 is each one; exactly two
    // receivers, the two ears.
    assert!((set.left.azimuth_deg - 40.0).abs() < 1e-9);
    assert!((set.right.azimuth_deg + 40.0).abs() < 1e-9);
    assert!((set.left.distance_deg - 10.0).abs() < 1e-6);
    assert!(close(&set.irs[0], &pattern(2 * 2, 0, 8)), "LL");
    assert!(close(&set.irs[1], &pattern(2 * 2 + 1, 0, 8)), "LR");
    assert!(close(&set.irs[2], &pattern(0, 0, 8)), "RL");
    assert!(close(&set.irs[3], &pattern(1, 0, 8)), "RR");
}

#[test]
fn single_room_srir_needs_exactly_two_receivers() {
    let err = load(
        &fixture("single_room_srir_4receivers.sofa"),
        Angles::default(),
    )
    .unwrap_err()
    .to_string();
    assert!(
        err.contains("4 receivers") && err.contains("exactly 2"),
        "{err}"
    );
}

#[test]
fn a_pick_too_far_from_the_angle_is_refused() {
    // The fixture's sources stop at +60: 90 degrees is 30 off.
    let err = load(
        &fixture("simple_free_field_hrir.sofa"),
        Angles {
            azimuth_deg: 90.0,
            elevation_deg: 0.0,
        },
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("30.0") && err.contains("15"), "{err}");
}

#[test]
fn a_pair_that_picks_one_measurement_is_refused() {
    // One degree each side of the centre is the 0 degree source twice.
    let err = load(
        &fixture("simple_free_field_hrir.sofa"),
        Angles {
            azimuth_deg: 1.0,
            elevation_deg: 0.0,
        },
    )
    .unwrap_err()
    .to_string();
    assert!(
        err.contains("same position") && err.contains("mono"),
        "{err}"
    );
}

fn write_wav(name: &str, channels: usize) -> std::path::PathBuf {
    write_wav_with(name, channels, |_, _| None)
}

/// [`write_wav`] with a sample (channel, frame) replaced when `swap` says
/// so: `Some(value)` writes `value` instead.
fn write_wav_with(
    name: &str,
    channels: usize,
    swap: impl Fn(usize, usize) -> Option<f32>,
) -> std::path::PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("brir");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(name);
    let spec = WavSpec {
        channels: channels as u16,
        sample_rate: 48_000,
        bits_per_sample: 32,
        sample_format: SampleFormat::Float,
    };
    let mut w = WavWriter::create(&path, spec).unwrap();
    for n in 0..16 {
        for c in 0..channels {
            let v = swap(c, n).unwrap_or(c as f32 + 0.01 * n as f32);
            w.write_sample(v).unwrap();
        }
    }
    w.finalize().unwrap();
    path
}

#[test]
fn four_path_wav_preserves_source_then_ear_order_and_delay() {
    let impulses = [(1, 0.75), (5, -0.25), (8, 0.125), (2, -0.5)];
    let path = write_wav_with("pair.wav", 4, |c, n| {
        let (delay, gain) = impulses[c];
        Some(if n == delay { gain } else { 0.0 })
    });
    let set = load(&path, Angles::default()).unwrap();
    assert_eq!(taps(&path).unwrap(), (48_000, 16));
    assert_eq!(set.sample_rate, 48_000);
    assert!(set.source.contains("LL, LR, RL, RR"));
    for (ir, (delay, gain)) in set.irs.iter().zip(impulses) {
        let mut expected = [0.0; 16];
        expected[delay] = f64::from(gain);
        assert_eq!(ir.as_slice(), expected);
    }
}

#[test]
fn four_path_pcm_wav_uses_signed_full_scale() {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("brir");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("pair_pcm.wav");
    let spec = WavSpec {
        channels: 4,
        sample_rate: 44_100,
        bits_per_sample: 16,
        sample_format: SampleFormat::Int,
    };
    let mut writer = WavWriter::create(&path, spec).unwrap();
    for sample in [i16::MIN, 8192, -4096, 16384] {
        writer.write_sample(sample).unwrap();
    }
    writer.finalize().unwrap();
    let set = load(&path, Angles::default()).unwrap();
    assert_eq!(taps(&path).unwrap(), (44_100, 1));
    assert_eq!(set.irs.map(|ir| ir[0]), [-1.0, 0.25, -0.125, 0.5]);
}

#[test]
fn hesuvi_14_channel_order_is_the_documented_one() {
    let path = write_wav("hesuvi14.wav", 14);
    let set = load(&path, Angles::default()).unwrap();
    assert!(set.source.contains("HeSuVi"));
    assert_eq!(set.irs[0].len(), 16);
    // FL-L, FL-R, FR-L, FR-R are channels 0, 1, 8, 7.
    let sample = |c: usize, n: usize| c as f64 + 0.01 * n as f64;
    for n in 0..16 {
        assert!((set.irs[0][n] - sample(0, n)).abs() < 1e-6, "LL");
        assert!((set.irs[1][n] - sample(1, n)).abs() < 1e-6, "LR");
        assert!((set.irs[2][n] - sample(8, n)).abs() < 1e-6, "RL");
        assert!((set.irs[3][n] - sample(7, n)).abs() < 1e-6, "RR");
    }
}

#[test]
fn impulcifer_16_channel_order_is_the_front_pair() {
    let path = write_wav("hrir16.wav", 16);
    let set = load(&path, Angles::default()).unwrap();
    assert!(set.source.contains("Impulcifer"));
    let sample = |c: usize, n: usize| c as f64 + 0.01 * n as f64;
    for n in 0..16 {
        assert!((set.irs[0][n] - sample(0, n)).abs() < 1e-6, "LL");
        assert!((set.irs[1][n] - sample(1, n)).abs() < 1e-6, "LR");
        assert!((set.irs[2][n] - sample(2, n)).abs() < 1e-6, "RL");
        assert!((set.irs[3][n] - sample(3, n)).abs() < 1e-6, "RR");
    }
}

#[test]
fn taps_reads_a_header_without_the_samples() {
    assert_eq!(
        taps(&fixture("simple_free_field_hrir.sofa")).unwrap(),
        (48_000, 16)
    );
    assert_eq!(
        taps(&fixture("multi_speaker_brir.sofa")).unwrap(),
        (48_000, 8)
    );
    let path = write_wav("taps16.wav", 16);
    assert_eq!(taps(&path).unwrap(), (48_000, 16));
}

#[test]
fn a_wav_of_another_channel_count_is_refused() {
    let path = write_wav("stereo.wav", 2);
    let err = load(&path, Angles::default()).unwrap_err().to_string();
    assert!(
        err.contains("4 (LL, LR, RL, RR)") && err.contains("14") && err.contains("16"),
        "{err}"
    );
}

#[test]
fn a_wav_with_a_non_finite_sample_is_refused() {
    for channels in [4, 16] {
        let path = write_wav_with(&format!("nan{channels}.wav"), channels, |c, n| {
            (c == 3 && n == 2).then_some(f32::NAN)
        });
        let err = load(&path, Angles::default()).unwrap_err().to_string();
        assert!(err.contains("non-finite"), "{err}");
    }
}

#[test]
fn wav_duration_is_checked_before_allocating_responses() {
    for (name, bytes, reason) in [
        ("empty.wav", 0_u32, "no samples"),
        ("partial_frame.wav", 12, "data chunk"),
        (
            "oversize.wav",
            (MAX_COMBINED_IR_TAPS as u32 + 1) * 16,
            "limit",
        ),
    ] {
        let path = write_wav(name, 4);
        let mut wav = std::fs::read(&path).unwrap();
        let offset = wav.windows(4).position(|w| w == b"data").unwrap() + 4;
        wav[offset..offset + 4].copy_from_slice(&bytes.to_le_bytes());
        std::fs::write(&path, wav).unwrap();
        for error in [
            taps(&path).unwrap_err(),
            load(&path, Angles::default()).unwrap_err(),
        ] {
            assert!(error.message.contains(reason), "{error}");
        }
    }
}

#[test]
fn wav_checks_even_discarded_channels_for_truncation_and_nonfinite_values() {
    let path = write_wav_with("discarded.wav", 16, |c, n| {
        (c == 15 && n == 15).then_some(f32::INFINITY)
    });
    let err = load(&path, Angles::default()).unwrap_err();
    assert!(err.message.contains("non-finite"), "{err}");
    let mut bytes = std::fs::read(&path).unwrap();
    bytes.pop();
    std::fs::write(&path, bytes).unwrap();
    let err = load(&path, Angles::default()).unwrap_err();
    assert!(err.message.contains("could not read"), "{err}");
}
