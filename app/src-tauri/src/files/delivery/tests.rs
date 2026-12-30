use super::*;
use std::fs;
use tempfile::tempdir;

fn raw(path: &Path, samples: &[f32]) {
    fs::write(
        path,
        samples
            .iter()
            .flat_map(|x| x.to_le_bytes())
            .collect::<Vec<_>>(),
    )
    .unwrap();
}

#[test]
fn float_keeps_overs_and_measures_intersample_peaks() {
    let dir = tempdir().unwrap();
    let input = dir.path().join("in");
    let output = dir.path().join("out");
    let wave = [1.25, 0.0, 1.25, 0.0, -1.25, 0.0, -1.25, 0.0].repeat(64);
    raw(&input, &wave);
    let report = save(
        &input,
        &output,
        1_536_000,
        "wav32",
        0.0,
        false,
        &AtomicBool::new(false),
    )
    .unwrap();
    assert!(report.verified);
    assert!(marked(&output));
    assert_eq!(report.frames, 256);
    assert_eq!(report.rate, 1_536_000);
    assert_eq!(report.peak, 1.25);
    assert!(report.true_peak > 1.74 && report.true_peak < 2.0);
    assert_eq!(
        WavReader::open(output)
            .unwrap()
            .into_samples::<f32>()
            .collect::<Result<Vec<_>, _>>()
            .unwrap(),
        wave
    );
}

#[test]
fn integer_requires_headroom_and_applies_trim() {
    let dir = tempdir().unwrap();
    let input = dir.path().join("in");
    let output = dir.path().join("out");
    let cancel = AtomicBool::new(false);
    raw(&input, &[1.5, -1.5]);
    assert!(
        save(&input, &output, 48000, "wav24", 0.0, false, &cancel)
            .unwrap_err()
            .contains("clip")
    );
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    let report = save(&input, &output, 48000, "wav24", -20.0, false, &cancel).unwrap();
    assert!((report.peak - 0.15).abs() < 0.5 / SCALE);
    let mut reader = WavReader::open(&output).unwrap();
    assert_eq!(reader.spec().bits_per_sample, 24);
    let codes = reader
        .samples::<i32>()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(codes, [1258291, -1258291]);
}

#[test]
fn tpdf_is_present_on_integer_output() {
    let dir = tempdir().unwrap();
    let input = dir.path().join("in");
    let output = dir.path().join("out");
    raw(&input, &[0.0; 1024]);
    let report = save(
        &input,
        &output,
        44100,
        "wav24",
        -60.0,
        true,
        &AtomicBool::new(false),
    )
    .unwrap();
    assert_eq!(report.peak, 1.0 / SCALE);
}

#[test]
fn flac_roundtrip_at_high_rate() {
    if ffmpeg().arg("-version").output().is_err() {
        return;
    }
    let dir = tempdir().unwrap();
    let input = dir.path().join("in");
    let output = dir.path().join("out");
    raw(&input, &[0.625, -0.375, 0.0123, -0.1234].repeat(16385));
    let report = save(
        &input,
        &output,
        768000,
        "flac24",
        0.0,
        true,
        &AtomicBool::new(false),
    )
    .unwrap();
    assert!(report.verified);
    assert!(marked(&output));
    assert_eq!(report.frames, 32770);
    assert_eq!(report.rate, 768000);
    assert!((report.peak - 0.625).abs() <= 1.0 / SCALE);
    assert!(fs::read(output).unwrap().starts_with(b"fLaC"));
}

#[test]
fn rejects_invalid_requests_and_preserves_existing_files() {
    let dir = tempdir().unwrap();
    let input = dir.path().join("in");
    let output = dir.path().join("out");
    let cancel = AtomicBool::new(false);
    let attempt =
        |rate, format, trim, dither| save(&input, &output, rate, format, trim, dither, &cancel);
    for bytes in [vec![], vec![0; 9], f32::NAN.to_le_bytes().repeat(2)] {
        fs::write(&input, bytes).unwrap();
        assert!(attempt(48000, "wav32", 0.0, false).is_err());
    }
    raw(&input, &[0.0, 0.0]);
    for trim in [f64::NAN, -60.1, 0.1] {
        assert!(attempt(48000, "wav24", trim, false).is_err());
    }
    assert!(attempt(0, "wav32", 0.0, false).is_err());
    assert!(attempt(u32::MAX, "wav32", 0.0, false).is_err());
    assert!(attempt(1_536_000, "flac24", 0.0, false).is_err());
    assert!(attempt(48000, "wav32", 0.0, true).is_err());
    assert!(attempt(48000, "mp3", 0.0, false).is_err());
    cancel.store(true, Ordering::Relaxed);
    assert_eq!(
        attempt(48000, "wav24", 0.0, false).unwrap_err(),
        "Cancelled"
    );
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    cancel.store(false, Ordering::Relaxed);
    fs::write(&output, b"keep").unwrap();
    assert!(attempt(48000, "wav24", 0.0, false).is_err());
    assert_eq!(fs::read(&output).unwrap(), b"keep");
}

#[test]
fn verification_rejects_wrong_or_nonfinite_audio() {
    let mut meter = Meter::new();
    assert!(meter.verify(0.0, 1.0 / SCALE as f32).is_err());
    assert!(meter.verify(0.0, f32::NAN).is_err());
}

fn blocked_encoder() -> Option<Child> {
    let mut command = ffmpeg();
    match command
        .args([
            "-f", "s24le", "-ar", "48000", "-ac", "2", "-i", "pipe:0", "-f", "flac", "pipe:1",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
    {
        Ok(child) => Some(child),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => panic!("{e}"),
    }
}

#[test]
fn cancel_reaps_encoder_even_when_pipe_is_blocked() {
    let Some(mut child) = blocked_encoder() else {
        return;
    };
    // Keep stdin open and send no audio. Only killing the child can give EOF.
    let _stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let cancel = AtomicBool::new(false);
    let result = transfer(child, &cancel, FLAC_STALL, |_| {
        cancel.store(true, Ordering::Relaxed);
        std::io::copy(&mut stdout, &mut std::io::sink())?;
        Ok(())
    });
    assert_eq!(result.unwrap_err().to_string(), "Cancelled");
}

#[test]
fn mirrored_history_matches_rotation_for_both_channels_and_tail() {
    let mut meter = Meter::new();
    let mut history = [[0.0; TAPS]; 2];
    let mut peak = 0.0_f64;
    for i in 0..400 + 2 * (TAPS - 1) {
        let x = if i < 400 {
            (i as f64 * 1.27).sin()
        } else {
            0.0
        };
        let channel = &mut history[i % 2];
        channel.rotate_left(1);
        channel[TAPS - 1] = x;
        meter.push(x);
        for phase in &meter.phases {
            let y = channel.iter().zip(phase).map(|(x, h)| x * h).sum::<f64>();
            peak = peak.max(y.abs());
        }
        assert_eq!(meter.interpolated, peak);
    }
}

#[test]
fn intersample_over_in_tail_blocks_integer_publication_until_trimmed() {
    let dir = tempdir().unwrap();
    let input = dir.path().join("in");
    let output = dir.path().join("out");
    let cancel = AtomicBool::new(false);
    raw(&input, &[0.0, 0.9, 0.0, 0.9]);
    let err = save(&input, &output, 48000, "wav24", 0.0, false, &cancel).unwrap_err();
    assert!(
        err.contains("true peak") && err.contains("Reduce trim"),
        "{err}"
    );
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    let report = save(&input, &output, 48000, "wav24", -3.0, false, &cancel).unwrap();
    assert!(report.true_peak <= 1.0);
    assert!(marked(&output));
}

#[test]
fn full_scale_negative_sample_is_allowed() {
    let dir = tempdir().unwrap();
    let input = dir.path().join("in");
    raw(&input, &[-1.0, 0.0]);
    let report = save(
        &input,
        &dir.path().join("out"),
        48000,
        "wav24",
        0.0,
        false,
        &AtomicBool::new(false),
    )
    .unwrap();
    assert_eq!(report.true_peak, 1.0);
}

#[test]
fn stalled_pipe_times_out_and_reaps_encoder() {
    let Some(mut child) = blocked_encoder() else {
        return;
    };
    let _stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let err = transfer(
        child,
        &AtomicBool::new(false),
        Duration::from_millis(40),
        |_| {
            std::io::copy(&mut stdout, &mut std::io::sink())?;
            Ok(())
        },
    )
    .unwrap_err();
    assert!(err.to_string().contains("timed out"));
}
