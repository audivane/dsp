use super::*;
use audivane_dsp_core::chain::{Chain, ChainSpec};
use audivane_dsp_core::coupled_fit::MAX_PROFILE_BYTES;
use audivane_dsp_core::harmonics::at_wiring_volume;
use audivane_dsp_core::level::gain::StereoGainRamp;
use audivane_protocol::{
    AmpGain, Band, CrossfeedConfig, EqProfile, FilterType, HarmonicsVolumePosition,
    harmonics_system,
};
use audivane_protocol::{CrossfeedMode, DitherKind, LimiterMode, RateTarget};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::fs;

fn run(
    samples: &[f32],
    config: ChainConfig,
    destination: bool,
    tail: bool,
) -> Result<(u32, Vec<f32>), String> {
    run_with_options(
        samples,
        config,
        destination,
        tail,
        &VolumeConfig::default(),
        None,
    )
}

fn run_with_options(
    samples: &[f32],
    config: ChainConfig,
    destination: bool,
    tail: bool,
    volume: &VolumeConfig,
    window: Option<(u64, u64)>,
) -> Result<(u32, Vec<f32>), String> {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("in");
    let output = dir.path().join("out");
    fs::write(
        &input,
        samples
            .iter()
            .flat_map(|x| x.to_le_bytes())
            .collect::<Vec<_>>(),
    )
    .unwrap();
    let rate = render(
        &input,
        &output,
        48_000,
        config,
        512,
        destination,
        tail,
        volume,
        Scope {
            window,
            ..Default::default()
        },
        &AtomicBool::new(false),
    )?;
    let bytes = fs::read(output).unwrap();
    assert!(bytes.len().is_multiple_of(8));
    Ok((
        rate,
        bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|b| f32::from_le_bytes(*b))
            .collect(),
    ))
}

fn wav(path: &Path, channels: u16, samples: &[f32]) {
    let mut writer = hound::WavWriter::create(
        path,
        hound::WavSpec {
            channels,
            sample_rate: 48_000,
            bits_per_sample: 32,
            sample_format: hound::SampleFormat::Float,
        },
    )
    .unwrap();
    for &x in samples {
        writer.write_sample(x).unwrap();
    }
    writer.finalize().unwrap();
}

#[test]
fn unity_tap_retains_float_headroom_and_sub_lsb_samples() {
    let mut config = ChainConfig::neutral();
    config.output.bits = 16;
    config.eq = Some(EqProfile {
        preamp_db: 20.0 * 2f64.log10(),
        ..Default::default()
    });
    let input = [0.875, -0.875, 1e-9, -1e-9];
    let volume = VolumeConfig {
        volume_db: -20.0,
        muted: true,
        balance_db: 6.0,
        ..Default::default()
    };
    let (rate, out) = run_with_options(&input, config, false, false, &volume, None).unwrap();
    assert_eq!(rate, 48_000);
    assert_eq!(out, input.map(|x| x * 2.0));
}

#[test]
fn auto_headroom_keeps_overs_like_off_but_explicit_limit_still_limits() {
    let mut config = ChainConfig::neutral();
    config.eq = Some(EqProfile {
        preamp_db: 20.0 * 2f64.log10(),
        ..Default::default()
    });
    config.output.dither = DitherKind::Integrator15;
    let mut input = vec![0.125; 2 * 8192];
    input[2048..8192].fill(0.875);
    let (_, off) = run(&input, config.clone(), false, false).unwrap();
    assert_eq!(off[4096], 1.75);
    assert_eq!(off.last(), Some(&0.25));
    config.limiter.mode = LimiterMode::AutoHeadroom;
    let (_, auto) = run(&input, config.clone(), false, false).unwrap();
    assert_eq!(auto, off);
    config.limiter.mode = LimiterMode::Limit;
    let (_, limited) = run(&input, config, false, false).unwrap();
    assert!((0.5..1.0).contains(&limited[4096]));
}

#[test]
fn mid_track_window_replays_history_and_matches_full_render_at_double_rate() {
    let mut config = ChainConfig::neutral();
    config.upsampler.target = RateTarget::Ratio(2);
    config.eq = Some(EqProfile {
        bands: vec![Band {
            kind: FilterType::HighPass,
            freq_hz: 30.0,
            gain_db: 0.0,
            q: std::f64::consts::FRAC_1_SQRT_2,
            enabled: true,
        }],
        ..Default::default()
    });
    let mut input = vec![0.25; 2 * 96_000];
    // Silence beyond the end matches the window's zero-padded filter flush.
    input.resize(2 * 110_000, 0.0);
    input[2 * 47_999] = 0.875;
    let (rate, full) = run(&input, config.clone(), false, false).unwrap();
    assert_eq!(rate, 96_000);
    input[2 * 96_000] = f32::NAN; // The exclusive end must never be read.
    let (rate, window) = run_with_options(
        &input,
        config,
        false,
        false,
        &VolumeConfig::default(),
        Some((1, 2)),
    )
    .unwrap();
    assert_eq!(rate, 96_000);
    assert_eq!(window.len(), 2 * 96_000);
    assert!(window[..32].iter().any(|x| x.abs() > 0.01));
    assert_eq!(window, full[2 * 96_000..2 * 192_000]);
}

#[test]
fn driven_amp_matches_live_chain_at_minus_twenty_db_from_the_first_frame() {
    let mut amp = harmonics_system("set_amp").unwrap().to_config();
    amp.enabled = true;
    amp.amp_gain = AmpGain::Plus6;
    let mut config = ChainConfig::neutral();
    config.harmonics = Some(amp.clone());
    let input: Vec<_> = (0..512)
        .flat_map(|i| [(std::f32::consts::TAU * i as f32 / 48.0).cos(); 2])
        .collect();
    let volume = VolumeConfig {
        volume_db: -3.0,
        max_volume_db: Some(-20.0),
        muted: true,
        balance_db: 6.0,
        ..Default::default()
    };
    let (_, rendered) =
        run_with_options(&input, config.clone(), false, false, &volume, None).unwrap();

    // Daemon startup with the effective knob settled, before monitor mute/balance.
    config.harmonics = Some(at_wiring_volume(&amp, -20.0));
    let mut live = Chain::new(ChainSpec {
        config,
        sample_rate: 48_000,
        channels: 2,
        max_block: 512,
        irs: None,
    });
    assert!(live.volume_in_harmonics());
    live.set_harmonics_master_volume(-20.0);
    let mut gain = StereoGainRamp::unity(48_000);
    gain.set_volume_targets(-20.0, 0.0, false, false, false, false);
    let skip = 2 * live.latency_out_frames();
    let mut tap = vec![0.0; input.len() + skip];
    let mut padded = input;
    padded.resize(tap.len(), 0.0);
    for (block, out) in padded.chunks(1024).zip(tap.chunks_mut(1024)) {
        live.process_f32_with_gain_tapped(block, &mut [0; 1024], &mut gain, Some(out));
    }
    assert!(tap[skip..].iter().any(|x| x.abs() > 0.01));
    assert_eq!(rendered, tap[skip..]);
}

#[test]
fn after_harmonics_master_is_monitor_only() {
    let mut amp = harmonics_system("set_amp").unwrap().to_config();
    amp.enabled = true;
    amp.volume_position = HarmonicsVolumePosition::AfterHarmonics;
    let mut config = ChainConfig::neutral();
    config.harmonics = Some(amp);
    let input = [0.5; 512];
    let volume = VolumeConfig {
        volume_db: -20.0,
        ..Default::default()
    };
    let (_, reference) = run(&input, config.clone(), false, false).unwrap();
    let (_, rendered) = run_with_options(&input, config, false, false, &volume, None).unwrap();
    assert!(reference.iter().any(|x| x.abs() > 0.01));
    assert_eq!(rendered, reference);
}

#[test]
fn matrix_delay_survives_block_boundary_and_tail_is_optional() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("matrix.wav");
    wav(&path, 2, &[0., 0.5, 0., 0., 0., -0.25]);
    let mut config = ChainConfig::neutral();
    config.convolution.push(
        serde_json::from_value(json!({
            "matrix":[{"in":0,"out":1,"ir_path":path,"channel":1}]
        }))
        .unwrap(),
    );
    let mut input = vec![0f32; 514 * 2];
    input[511 * 2] = 1.;
    input[513 * 2] = -1.;
    let (_, full) = run(&input, config.clone(), false, true).unwrap();
    let (_, trimmed) = run(&input, config, false, false).unwrap();
    assert_eq!(trimmed.len(), input.len());
    assert_eq!(full.len(), input.len() + 4);
    assert_eq!(trimmed, full[..input.len()]);
    for (i, frame) in full.as_chunks::<2>().0.iter().enumerate() {
        let expected = match i {
            511 => 0.5,
            513 => -0.75,
            515 => 0.25,
            _ => 0.,
        };
        assert!(
            frame[0].abs() < 1e-6 && (frame[1] - expected).abs() < 1e-6,
            "{i}: {frame:?}"
        );
    }
}

#[test]
fn shared_matrix_ir_routes_repeated_channels_and_keeps_paths_out_of_errors() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("private-room.wav");
    wav(&path, 2, &[0.25, -0.5]);
    let mut config = ChainConfig::neutral();
    config.convolution.push(
        serde_json::from_value(json!({
            "matrix":[
                {"in":0,"out":0,"ir_path":path,"channel":0},
                {"in":1,"out":0,"ir_path":path,"channel":1},
                {"in":1,"out":1,"ir_path":path,"channel":0}
            ]
        }))
        .unwrap(),
    );
    let input = [1., 0.25];
    let (_, out) = run(&input, config.clone(), false, false).unwrap();
    assert!((out[0] - 0.125).abs() < 1e-6 && (out[1] - 0.0625).abs() < 1e-6);
    config.convolution[0].matrix.as_mut().unwrap()[2].channel = Some(2);
    let error = run(&input, config, false, false).unwrap_err();
    assert!(error.contains("channel") && !error.contains("private-room"));
}

#[test]
fn destination_filters_require_opt_in_and_verified_calibration_source() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cal.wav");
    wav(&path, 1, &[0., 0.25]);
    let mut config = ChainConfig::neutral();
    config.convolution.push(
        serde_json::from_value(json!({
            "calibration":true, "ir_lead":{"frames":1,"rate":48000},
            "matrix":[{"in":0,"out":1,"ir_path":path,"ir_digest":"stale"}]
        }))
        .unwrap(),
    );
    let input = [1., 0.];
    assert_eq!(run(&input, config.clone(), false, true).unwrap().1, input);
    assert!(
        run(&input, config.clone(), true, false)
            .unwrap_err()
            .contains("source changed")
    );
    let bytes = [
        48_000u32.to_le_bytes().as_slice(),
        &1u16.to_le_bytes(),
        &2u64.to_le_bytes(),
        &0f64.to_le_bytes(),
        &0.25f64.to_le_bytes(),
    ]
    .concat();
    config.convolution[0].matrix.as_mut().unwrap()[0].ir_digest =
        Some(format!("{:x}", Sha256::digest(bytes)));
    let out = run(&input, config, true, false).unwrap().1;
    assert!(out[0].abs() < 1e-6 && (out[1] - 0.25).abs() < 1e-6);
}

#[test]
fn binaural_is_opt_in_and_a_missing_file_never_silently_bypasses() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = ChainConfig::neutral();
    config.crossfeed = Some(CrossfeedConfig {
        enabled: true,
        mode: CrossfeedMode::Binaural,
        binaural_path: dir.path().join("private-room.wav"),
        ..Default::default()
    });
    let input = [0.125, -0.75];
    assert_eq!(run(&input, config.clone(), false, false).unwrap().1, input);
    assert!(
        !run(&input, config, true, false)
            .unwrap_err()
            .contains("private-room")
    );
}

#[test]
fn fractional_grid_rounds_once_and_flushes_short_final_block() {
    let mut config = ChainConfig::neutral();
    config.upsampler.target = RateTarget::Rate(44_100);
    let input = vec![0.25; (48_000 + 2051) * 2];
    let (rate, out) = run_with_options(
        &input,
        config,
        false,
        false,
        &VolumeConfig::default(),
        Some((1, u64::MAX)),
    )
    .unwrap();
    assert_eq!(rate, 44_100);
    assert_eq!(out.len(), 2 * (2051usize * 147).div_ceil(160));
    assert!(out[out.len() - 2].abs() > 0.05);
}

#[test]
fn invalid_cancelled_or_oversized_renders_leave_no_partial_output() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("in");
    let output = dir.path().join("out");
    let attempt = |cancelled, window| {
        render(
            &input,
            &output,
            48_000,
            ChainConfig::neutral(),
            512,
            false,
            false,
            &VolumeConfig::default(),
            Scope {
                window,
                ..Default::default()
            },
            &AtomicBool::new(cancelled),
        )
    };
    fs::write(&input, [0; 7]).unwrap();
    assert!(attempt(false, None).is_err());
    fs::write(&input, [0; 8]).unwrap();
    assert!(attempt(true, None).is_err());
    assert!(attempt(false, Some((1, 2))).is_err());
    let mut bytes = vec![0; 513 * 8];
    bytes[4096..4100].copy_from_slice(&f32::NAN.to_le_bytes());
    fs::write(&input, bytes).unwrap();
    assert!(attempt(false, None).is_err());
    assert!(!output.exists());
    File::options()
        .write(true)
        .open(&input)
        .unwrap()
        .set_len((MAX_FRAMES + 1) * 8)
        .unwrap();
    assert!(attempt(false, None).unwrap_err().contains("too large"));
    // A short retained window passes the size check, then encounters the
    // NaN in the replayed prefix without reading the whole sparse file.
    let last = MAX_FRAMES / 48_000;
    assert_eq!(
        attempt(false, Some((last, last + 1))).unwrap_err(),
        "Non-finite input sample"
    );
    assert!(!output.exists());
    fs::write(&input, [0; 8]).unwrap();
    fs::write(&output, b"existing").unwrap();
    assert!(attempt(false, None).is_err());
    assert_eq!(fs::read(output).unwrap(), b"existing");
}

#[test]
fn measured_binaural_routes_left_speaker_into_both_ears() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hrir.wav");
    let mut ir = [0f32; 16 * 3];
    ir[0] = 1.;
    ir[16 + 1] = 0.25;
    ir[16 + 2] = 0.25;
    ir[3] = 1.;
    wav(&path, 16, &ir);
    let mut config = ChainConfig::neutral();
    config.crossfeed = Some(CrossfeedConfig {
        enabled: true,
        mode: CrossfeedMode::Binaural,
        binaural_path: path,
        ..Default::default()
    });
    let (_, out) = run(&[1., 0.], config, true, true).unwrap();
    assert!(out[0] > 0.1);
    assert!(out[1].abs() < 1e-6);
    assert!((out[3] - out[0] * 0.25).abs() < 1e-6);
}

#[test]
fn invalid_rate_targets_fail_before_building_a_chain() {
    for target in [
        RateTarget::Ratio(0),
        RateTarget::Ratio(65),
        RateTarget::Rate(0),
        RateTarget::MaxRate(u32::MAX),
    ] {
        let mut config = ChainConfig::neutral();
        config.upsampler.target = target;
        assert!(run(&[0., 0.], config, false, false).is_err());
    }
}

fn speaker_config(path: &Path, compensated: bool) -> ChainConfig {
    ChainConfig {
        speaker: Some(audivane_protocol::SpeakerConfig {
            enabled: true,
            path: path.to_str().unwrap().into(),
            drive_db: 0.,
            trim_db: 0.,
            woofer_db: 0.0,
            tweeter_db: 0.0,
            compensated,
        }),
        ..ChainConfig::neutral()
    }
}

fn speaker_profile() -> serde_json::Value {
    let mut ir = vec![0; 128 + 16384];
    ir[128] = 1;
    let mode = json!({
        "gain":[1,0], "feedback":[0,0],
        "inputs":[[1,0],[0,0],[0,0]],
        "outputs":[[1,0],[0,0],[0,0],[0,0],[0,0]]
    });
    let mut pair = mode.clone();
    pair["gain"] = json!([0, 0]);
    pair["feedback"] = json!([0.95, 0.1]);
    json!({
        "version":"coupled-fit-1", "rate":48000, "peak":0.5,
        "fir":{"woofer":ir,"tweeter":ir,"volts":ir},
        "weights":{"woofer":vec![0;19]},
        "modes":[mode,pair], "feed":[0,1,0]
    })
}

#[test]
fn speaker_compensation_is_opt_in_and_applied_once_with_aligned_tail() {
    use crate::files::{PathMode, destination};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("speaker.json");
    let cal = dir.path().join("cal.wav");
    wav(&cal, 1, &[0.5, 0.25]);
    let input = [1., -0.5];
    let mut profile = speaker_profile();
    fs::write(&path, serde_json::to_vec(&profile).unwrap()).unwrap();
    let mut config = speaker_config(&path, false);
    assert!(destination(config.clone(), PathMode::Room).is_err());
    config.convolution.push(
        serde_json::from_value(json!({
            "calibration":true, "ir_path":cal
        }))
        .unwrap(),
    );
    let (_, studio) = run(&input, config.clone(), false, false).unwrap();
    assert_eq!(studio, [0.5, -0.25]);
    let (_, external) = run(&input, config.clone(), true, true).unwrap();
    assert_eq!(external.len(), 2 * (1 + 16383 + 1));
    assert_eq!(&external[..4], &[0.25, -0.125, 0.125, -0.0625]);

    // A replacement at the original path must match the saved compensation.
    profile["destination"] = json!("neutral-roomcal");
    profile["room"] = json!({"woofer":[[0.5,0.25],[0.5,0.25]],"tweeter":[[1],[1]]});
    fs::write(&path, serde_json::to_vec(&profile).unwrap()).unwrap();
    assert!(
        run(&input, config.clone(), false, false)
            .unwrap_err()
            .contains("destination")
    );
    config.speaker.as_mut().unwrap().compensated = true;
    assert!(
        run(&input, config.clone(), true, false)
            .unwrap_err()
            .contains("already includes")
    );
    config.convolution.clear();
    let room = destination(config, PathMode::Room).unwrap();
    assert!(
        run(&input, room.clone(), false, false)
            .unwrap_err()
            .contains("DSP + destination")
    );
    let (_, baked) = run(&input, room, true, true).unwrap();
    assert_eq!(baked.len(), external.len());
    assert!(
        baked
            .iter()
            .zip(external)
            .all(|(a, b)| (a - b).abs() < 1e-6)
    );
}

#[test]
fn speaker_requires_a_48k_source_and_an_enabled_readable_profile() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("private-speaker.json");
    let mut config = speaker_config(&path, false);
    config.upsampler.target = RateTarget::Rate(48_000);
    let err = build(
        config.clone(),
        44_100,
        512,
        false,
        &VolumeConfig::default(),
        Default::default(),
        &AtomicBool::new(false),
    )
    .err()
    .unwrap();
    assert!(err.contains("48 kHz"));
    let input = [0.125, -0.25];
    let err = run(&input, config.clone(), false, false).unwrap_err();
    assert!(err.contains("Speaker Lab") && !err.contains("private-speaker"));
    fs::write(&path, b"{}").unwrap();
    assert!(
        run(&input, config.clone(), false, false)
            .unwrap_err()
            .contains("Invalid Speaker Lab")
    );
    File::create(&path)
        .unwrap()
        .set_len(MAX_PROFILE_BYTES as u64 + 1)
        .unwrap();
    assert!(
        run(&input, config.clone(), false, false)
            .unwrap_err()
            .contains("at most")
    );
    config.speaker.as_mut().unwrap().enabled = false;
    assert_eq!(run(&input, config, false, false).unwrap().1, input);
}

#[test]
fn speaker_fault_during_flush_removes_partial_output() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("speaker.json");
    let input = dir.path().join("in");
    let output = dir.path().join("out");
    let mut profile = speaker_profile();
    profile["feed"][1] = json!(1e308);
    profile["weights"]["woofer"][17] = json!(10);
    fs::write(&path, serde_json::to_vec(&profile).unwrap()).unwrap();
    // The final input frame reaches the driver only during the zero flush.
    let mut bytes = vec![0; 512 * 8];
    bytes.extend_from_slice(&1f32.to_le_bytes());
    bytes.extend_from_slice(&0f32.to_le_bytes());
    fs::write(&input, bytes).unwrap();
    let error = render(
        &input,
        &output,
        48_000,
        speaker_config(&path, false),
        512,
        false,
        false,
        &VolumeConfig::default(),
        Scope::default(),
        &AtomicBool::new(false),
    )
    .unwrap_err();
    assert!(error.contains("NonfiniteOutput"), "{error}");
    assert!(!output.exists());
}

#[test]
fn full_physical_model_survives_partial_packets_and_checks_destination() {
    let dir = tempfile::tempdir().unwrap();
    let model = dir.path().join("speaker.json");
    let mut data: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../../test-support/fixtures/physical.json"
    ))
    .unwrap();
    fs::write(&model, data.to_string()).unwrap();
    let mut cfg = speaker_config(&model, false);
    let mut x = vec![0f32; 2 * 1249];
    x[0] = 0.04;
    x[2 * 1248] = 0.1;
    let (_, y) = run(&x, cfg.clone(), false, false).unwrap();
    assert_eq!(x.len(), y.len());
    assert!(y.iter().all(|s| s.is_finite()) && y.iter().any(|v| v.abs() > 1e-5));
    let (_, tail) = run(&x, cfg.clone(), false, true).unwrap();
    assert_eq!(&tail[..y.len()], y);
    assert!(tail.len() > y.len());
    cfg.codec = Some(audivane_protocol::CodecConfig {
        kind: audivane_protocol::LiveCodec::Opus,
        enabled: true,
        kbps: 128,
    });
    let (_, coded) = run(&x, cfg.clone(), false, false).unwrap();
    assert_eq!(x.len(), coded.len());
    assert_ne!(y, coded);
    data["destination"] = json!("neutral-roomcal");
    fs::write(&model, data.to_string()).unwrap();
    assert!(
        run(&x, cfg.clone(), false, false)
            .unwrap_err()
            .contains("Roomcal")
    );
    assert_eq!(run(&x, cfg, true, false).unwrap().1, coded);
}

#[test]
fn full_physical_library_snapshot_uses_edits_and_source_compensation() {
    use audivane_dsp_core::coupled_fit::physical::PhysicalProfile;

    let dir = tempfile::tempdir().unwrap();
    let model = dir.path().join("speaker.json");
    let input = dir.path().join("input");
    let output = dir.path().join("output");
    let mut data: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../../test-support/fixtures/physical.json"
    ))
    .unwrap();
    data["destination"] = json!("neutral-roomcal");
    let cancel = AtomicBool::new(false);
    let mut audio = vec![0.0f32; 256];
    audio[0] = 0.125;
    fs::write(
        &input,
        audio
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect::<Vec<_>>(),
    )
    .unwrap();
    let cfg = speaker_config(&model, false);
    let original = data.to_string();
    data["crossover_hz"] = json!(0.);
    let edits = PhysicalProfile::read(data.to_string().as_bytes(), &cancel)
        .unwrap()
        .design();
    let attempt = |destination| {
        let profile = PhysicalProfile::read(original.as_bytes(), &cancel).unwrap();
        render(
            &input,
            &output,
            48000,
            cfg.clone(),
            512,
            destination,
            false,
            &VolumeConfig::default(),
            Scope {
                window: None,
                speaker: build::SpeakerInput {
                    profile: Some(profile),
                    design: Some(edits),
                    ..Default::default()
                },
            },
            &cancel,
        )
    };
    assert!(attempt(false).unwrap_err().contains("Roomcal"));
    attempt(true).unwrap();
    // The checked profile is consumed directly. There was no second path read.
    assert!(!model.exists());
    fs::write(&model, data.to_string()).unwrap();
    let (_, expected) = run(&audio, cfg, true, false).unwrap();
    assert_eq!(
        fs::read(output).unwrap(),
        expected
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect::<Vec<_>>()
    );
}
