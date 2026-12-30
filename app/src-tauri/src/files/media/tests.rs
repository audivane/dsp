use super::*;
static ACTIVE: AtomicBool = AtomicBool::new(false);
const RUN: &AtomicBool = &ACTIVE;

fn tools_present() -> bool {
    ["ffmpeg", "ffprobe"].iter().all(|name| {
        super::super::tool(name)
            .arg("-version")
            .stdout(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    })
}

fn fixture(rate: u32) -> NamedTempFile {
    let mut file = NamedTempFile::new().unwrap();
    file.as_file().set_len(u64::from(rate) * 4 * BYTES).unwrap();
    file.seek(SeekFrom::Start(u64::from(rate) * 2 * BYTES))
        .unwrap();
    file.write_all(&0.9f32.to_le_bytes().repeat(2)).unwrap();
    file
}

#[test]
fn bounds_bypass_and_cancel() {
    let mut file = fixture(48000);
    assert_eq!(
        passage(file.path(), 48000, 95999, 2, &[], RUN).unwrap(),
        [0., 0., 0.9, 0.9]
    );
    for (start, n) in [(0, 0), (192000, 1), (u64::MAX, 2), (1, usize::MAX)] {
        assert!(passage(file.path(), 48000, start, n, &[], RUN).is_err());
    }
    assert!(passage(file.path(), 48000, 0, 1, &[], &AtomicBool::new(true)).is_err());
    for (name, kbps) in [("opus", 31), ("aac;echo", 128)] {
        assert!(
            passage(
                file.path(),
                48000,
                0,
                1,
                &[Stage {
                    codec: name.into(),
                    kbps
                }],
                RUN
            )
            .is_err()
        );
    }
    file.rewind().unwrap();
    file.write_all(&f32::NAN.to_le_bytes()).unwrap();
    assert!(passage(file.path(), 48000, 0, 1, &[], RUN).is_err());
}

#[test]
fn exact_resampled_offset_and_tail() {
    if !tools_present() {
        return;
    }
    for rate in [8000, 44100, 96000, 192000, 384000] {
        let file = fixture(rate);
        let out = passage(file.path(), rate, 96000 - 137, 271, &[], RUN).unwrap();
        assert_eq!(out.len(), 542);
        assert_eq!(out[274], out.iter().copied().fold(0., f32::max));
        assert!(out[274] > 0.1);
        assert_eq!(
            passage(file.path(), rate, 191999, 1, &[], RUN).unwrap(),
            [0., 0.]
        );
    }
}

#[test]
fn available_codecs_preserve_alignment() {
    if !tools_present() {
        return;
    }
    let file = fixture(44100);
    for codec in codecs(RUN).unwrap() {
        let kbps = CODECS.iter().find(|c| c.id == codec).unwrap().probe_rate();
        let stage = Stage { codec, kbps };
        let out = passage(file.path(), 44100, 95981, 73, &[stage.clone(), stage], RUN).unwrap();
        assert_eq!(out.len(), 146);
        assert!(out[38] > 0.05);
        assert_eq!(out[38], out.iter().copied().step_by(2).fold(0., f32::max));
    }
}

#[test]
fn decode_mono_no_clobber_or_playlists() {
    if !tools_present() {
        return;
    }
    let dir = tempdir().unwrap();
    let input = dir.path().join("-file name.wav");
    let output = dir.path().join("decoded");
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: 44100,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut wav = hound::WavWriter::create(&input, spec).unwrap();
    for _ in 0..4410 {
        wav.write_sample(16384i16).unwrap();
    }
    wav.finalize().unwrap();
    assert_eq!(decode(&input, &output, RUN).unwrap(), (44100, 4410));
    assert_eq!(
        passage(&output, 44100, 100, 1, &[], RUN)
            .unwrap()
            .iter()
            .map(|v| (v * 100.).round() as i32)
            .collect::<Vec<_>>(),
        [50, 50]
    );
    assert!(decode(&input, &output, RUN).is_err());
    let list = dir.path().join("list.ffconcat");
    std::fs::write(&list, "ffconcat version 1.0\nfile '-file name.wav'\n").unwrap();
    let rejected = dir.path().join("rejected");
    assert!(decode(&list, &rejected, RUN).is_err());
    assert!(!rejected.exists());
}

#[test]
fn cancellation_does_not_cache_partial_discovery() {
    let cache = OnceLock::new();
    let cancel = AtomicBool::new(false);
    let result = discover(&cache, &cancel, |stage| {
        if stage.codec == CODECS[1].id {
            cancel.store(true, Ordering::Relaxed);
            return check(&cancel);
        }
        Ok(())
    });
    assert_eq!(result.unwrap_err().to_string(), "Cancelled");
    assert!(cache.get().is_none());
    assert_eq!(
        discover(&cache, RUN, |_| Ok(())).unwrap().len(),
        CODECS.len()
    );
    assert!(discover(&cache, &cancel, |_| unreachable!()).is_err());
}

#[test]
fn marker_requires_exact_alignment() {
    let mut file = tempfile().unwrap();
    file.set_len(BLOCK * BYTES).unwrap();
    assert!(verify_marker(&mut file, MARK, RUN).is_err());
    write_marker(&mut file, MARK).unwrap();
    verify_marker(&mut file, MARK, RUN).unwrap();
    for offset in [MARK - 1, MARK + 1, MARK + 1024] {
        assert!(verify_marker(&mut file, offset, RUN).is_err());
    }
}

#[test]
fn every_offered_bitrate_preserves_timing() {
    if !tools_present() {
        return;
    }
    let encoders = super::super::tool("ffmpeg")
        .args(["-v", "error", "-encoders"])
        .output()
        .unwrap();
    assert!(encoders.status.success());
    let names = String::from_utf8_lossy(&encoders.stdout);
    for codec in CODECS {
        if codec.id == "ldac" {
            if !super::super::tool("ldac_helper")
                .arg("--version")
                .output()
                .is_ok_and(|r| r.status.success())
            {
                continue;
            }
        } else if !names
            .lines()
            .any(|line| line.split_whitespace().nth(1) == Some(codec.encoder))
        {
            continue;
        }
        for &kbps in codec.rates {
            let stage = Stage {
                codec: codec.id.into(),
                kbps,
            };
            let lengths: &[u64] = if codec.id == "opus" && kbps == 24 {
                &[2, 5, 9]
            } else {
                &[5]
            };
            for &blocks in lengths {
                let mut file = tempfile().unwrap();
                file.set_len(blocks * BLOCK * BYTES).unwrap();
                let center = blocks * BLOCK / 2;
                write_marker(&mut file, center).unwrap();
                roundtrip(file, blocks * BLOCK, &stage, RUN)
                    .and_then(|mut out| verify_marker(&mut out, center, RUN))
                    .unwrap_or_else(|e| panic!("{stage:?} at {blocks} blocks: {e}"));
            }
        }
    }
}

#[test]
fn codec_catalog_and_guard_limits_are_strict() {
    assert_eq!(CODECS.len(), 11);
    assert_eq!(CODECS.iter().map(|c| c.rates.len()).sum::<usize>(), 64);
    for codec in CODECS {
        assert!(codec.rates.contains(&codec.probe_rate()));
        assert!(codec.rates.windows(2).all(|p| p[0] < p[1]));
    }
    let aptx = Stage {
        codec: "aptx".into(),
        kbps: 384,
    };
    assert!(validate_stages(&[aptx.clone(), aptx.clone()]).is_ok());
    assert!(validate_stages(&[aptx.clone(), aptx.clone(), aptx.clone()]).is_err());
    assert!(
        validate_stages(&[Stage {
            kbps: 352,
            ..aptx.clone()
        }])
        .is_err()
    );
    for frames in [0, BLOCK, BLOCK * 2 + 1, u64::MAX] {
        assert!(roundtrip(tempfile().unwrap(), frames, &aptx, RUN).is_err());
    }
    let cancelled = AtomicBool::new(true);
    let file = tempfile().unwrap();
    file.set_len(BLOCK * 2 * BYTES).unwrap();
    assert_eq!(
        roundtrip(file, BLOCK * 2, &aptx, &cancelled)
            .unwrap_err()
            .to_string(),
        "Cancelled"
    );
}

#[test]
fn passthrough_quantizes_to_pcm16_only() {
    if !tools_present() {
        return;
    }
    let mut file = fixture(48000);
    file.rewind().unwrap();
    let values = [-1.0_f32, 1.0, 0.125, -0.375, 0.000001, -0.000001];
    for x in values {
        file.write_all(&x.to_le_bytes()).unwrap();
    }
    let stage = Stage {
        codec: "noop_passthrough".into(),
        kbps: 0,
    };
    assert_eq!(
        passage(file.path(), 48000, 0, 3, &[stage], RUN).unwrap(),
        [-1., 32767. / 32768., 0.125, -0.375, 0., 0.]
    );
}
