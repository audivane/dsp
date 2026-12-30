use super::*;
use crate::player::model::Command;
use audivane_protocol::RateTarget;
use serde_json::{Value, json};
use std::fs;

fn write_settings(dir: &Path, chain: ChainConfig, destination: bool, tail: bool) {
    let opts = json!({
        "chain":chain, "quantum":512, "volume":VolumeConfig {
            volume_db:-30., muted:true, ..Default::default()
        }, "destination":destination, "tail":tail,
    });
    fs::write(
        dir.join("settings.json"),
        serde_json::to_vec(&opts).unwrap(),
    )
    .unwrap();
}

fn wav(path: &Path, rate: u32, data: &[f32]) {
    let mut out = hound::WavWriter::create(
        path,
        hound::WavSpec {
            channels: 1,
            sample_rate: rate,
            bits_per_sample: 32,
            sample_format: hound::SampleFormat::Float,
        },
    )
    .unwrap();
    for &sample in data {
        out.write_sample(sample).unwrap();
    }
    out.finalize().unwrap();
}

fn read_output(dir: &Path, rate: u32) -> Vec<f32> {
    let mut wav = hound::WavReader::open(dir.join("output.wav")).unwrap();
    assert_eq!(wav.spec().sample_rate, rate);
    assert_eq!(wav.spec().channels, 2);
    assert_eq!(wav.spec().sample_format, hound::SampleFormat::Float);
    wav.samples::<f32>().collect::<Result<_, _>>().unwrap()
}

#[test]
fn job_paths_and_commands_are_scoped() {
    let id = "a0123456789bcdefa0123456789bcdef";
    assert!(valid_id(id));
    assert!(!valid_id(&id.to_uppercase()));
    assert!(!valid_id(&id[1..]));
    assert!(music_path("/music/2"));
    for path in ["/music/", "/music/../config", "/music/2/", "/data/0"] {
        assert!(!music_path(path));
    }
    let command = serde_json::from_value::<Command>(json!({
        "cmd":"render","path":"/music/2","id":id
    }))
    .unwrap();
    assert!(matches!(command,Command::Render{id: n, path} if n == id && path == "/music/2"));
    let cancel = serde_json::from_value::<Command>(json!({"cmd":"cancel_render","id":id})).unwrap();
    assert!(matches!(cancel,Command::CancelRender{id: n} if n == id));
    let dir = tempfile::tempdir().unwrap();
    write_settings(
        dir.path(),
        speaker_chain(Path::new("/data/render/other")),
        true,
        false,
    );
    assert!(settings(dir.path()).is_err());
}

#[test]
fn bounded_stereo_render_ignores_monitor_gain_and_handles_partial_blocks() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let source = dir.join("input");
    let output = dir.join("output.wav");
    wav(&source, 48_000, &[0.125; 2051]);
    let mut chain = ChainConfig::neutral();
    chain.upsampler.target = RateTarget::Rate(44_100);
    write_settings(dir, chain, false, false);
    assert!(run(dir, &source, &AtomicBool::new(true)).is_err());
    assert!(!output.exists());
    run(dir, &source, &AtomicBool::new(false)).unwrap();
    let samples = read_output(dir, 44_100);
    assert_eq!(samples.len(), 2 * (2051usize * 147).div_ceil(160));
    assert!(samples.as_chunks::<2>().0.iter().all(|lr| lr[0] == lr[1]));
    assert!((samples[1200] - 0.125).abs() < 1e-4);
    assert!(run(dir, &source, &AtomicBool::new(false)).is_err());
    assert_eq!(read_output(dir, 44_100), samples);
    assert_eq!(output_frames(MAX_FRAMES, 1, 1, 0).unwrap(), MAX_FRAMES);
    assert!(output_frames(MAX_FRAMES, 1, 1, 1).is_err());
    assert!(output_frames(u64::MAX, 32, 1, 0).is_err());
}

fn speaker_chain(dir: &Path) -> ChainConfig {
    let mut chain = ChainConfig::neutral();
    chain.speaker = Some(
        serde_json::from_value(json!({
            "enabled":true,"drive_db":0,"trim_db":0,"path":dir.join("speaker.json")
        }))
        .unwrap(),
    );
    chain
}

fn profile() -> Value {
    let mut ir = vec![0; 16512];
    ir[128] = 1;
    let mode = json!({
        "gain":[1,0], "feedback":[0,0], "inputs":[[1,0],[0,0],[0,0]],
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
fn uploaded_fit_metadata_controls_baked_and_separate_roomcal() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let source = dir.join("source");
    let cal = dir.join("cal.wav");
    let speaker = dir.join("speaker.json");
    let output = dir.join("output.wav");
    let mut fit = profile();
    let mut chain = speaker_chain(dir);
    wav(&source, 48_000, &[1.]);
    wav(&cal, 48_000, &[0.5, 0.25]);
    fs::write(&speaker, fit.to_string()).unwrap();
    chain
        .convolution
        .push(serde_json::from_value(json!({"calibration":true,"ir_path":cal})).unwrap());
    write_settings(dir, chain.clone(), true, true);
    let attempt = || run(dir, &source, &AtomicBool::new(false));
    attempt().unwrap();
    let external = read_output(dir, 48_000);
    assert_eq!(external.len(), 2 * (1 + 16383 + 1));
    assert_eq!(&external[..4], &[0.25, 0.25, 0.125, 0.125]);
    fs::remove_file(&output).unwrap();
    fit["destination"] = json!("neutral-roomcal");
    fit["room"] = json!({"woofer":[[0.5,0.25],[0.5,0.25]],"tweeter":[[1],[1]]});
    fs::write(&speaker, fit.to_string()).unwrap();
    assert!(attempt().unwrap_err().contains("already includes"));
    chain.convolution.clear();
    write_settings(dir, chain.clone(), false, false);
    assert!(attempt().unwrap_err().contains("destination"));
    write_settings(dir, chain, true, true);
    attempt().unwrap();
    let baked = read_output(dir, 48_000);
    assert_eq!(baked.len(), external.len());
    assert!(
        baked
            .iter()
            .zip(external)
            .all(|(a, b)| (a - b).abs() < 1e-6)
    );
}

#[test]
fn speaker_fault_in_flush_removes_partial_wav() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let source = dir.join("track");
    let mut fit = profile();
    fit["feed"][1] = json!(1e308);
    fit["weights"]["woofer"][17] = json!(10);
    fs::write(dir.join("speaker.json"), fit.to_string()).unwrap();
    write_settings(dir, speaker_chain(dir), false, false);
    let mut input = vec![0.; 513];
    input[512] = 1.;
    wav(&source, 48_000, &input);
    let err = run(dir, &source, &AtomicBool::new(false)).unwrap_err();
    assert!(err.contains("NonfiniteOutput"), "{err}");
    assert!(!dir.join("output.wav").exists());
}

#[test]
fn export_physical_with_live_opus_keeps_input_length() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let path = dir.join("track.wav");
    let mut samples = vec![0.0; 1493];
    samples[219] = 0.125;
    wav(&path, 48000, &samples);
    fs::write(
        dir.join("speaker.json"),
        include_bytes!("../../../../../test-support/fixtures/physical.json"),
    )
    .unwrap();
    let mut cfg = speaker_chain(dir);
    cfg.codec = Some(audivane_protocol::CodecConfig {
        kind: audivane_protocol::LiveCodec::Opus,
        enabled: true,
        kbps: 96,
    });
    write_settings(dir, cfg, false, false);
    run(dir, &path, &AtomicBool::new(false)).unwrap();
    let y = read_output(dir, 48000);
    assert_eq!(y.len(), samples.len() * 2);
    assert!(y.iter().all(|s| s.is_finite()) && y.iter().any(|v| v.abs() > 1e-5));
}

#[test]
fn uploaded_physical_edits_apply_to_the_original_source_only() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let source = dir.join("source");
    let model = dir.join("speaker.json");
    let output = dir.join("output.wav");
    let settings = dir.join("settings.json");
    wav(&source, 48_000, &[0.01; 300]);
    let mut data: Value = serde_json::from_str(include_str!(
        "../../../../../test-support/fixtures/physical.json"
    ))
    .unwrap();
    fs::write(&model, data.to_string()).unwrap();
    write_settings(dir, speaker_chain(dir), false, false);
    let attempt = || run(dir, &source, &AtomicBool::new(false));
    attempt().unwrap();
    let baseline = read_output(dir, 48_000);
    fs::remove_file(&output).unwrap();
    let mut opts: Value = serde_json::from_slice(&fs::read(&settings).unwrap()).unwrap();
    opts["physical_design"] = json!({
        "amp":"ideal", "shared":false, "factor":8, "primary_h":12.,
        "crossover_hz":0., "tweeter":"flat", "scales":[1.,1.,1.,1.,1.]
    });
    fs::write(&settings, opts.to_string()).unwrap();
    attempt().unwrap();
    assert_ne!(read_output(dir, 48_000), baseline);
    assert_eq!(fs::read_to_string(&model).unwrap(), data.to_string());
    fs::remove_file(&output).unwrap();
    data["destination"] = json!("neutral-roomcal");
    fs::write(&model, data.to_string()).unwrap();
    assert!(attempt().unwrap_err().contains("destination"));
    data["factor"] = json!(32);
    fs::write(&model, data.to_string()).unwrap();
    assert!(attempt().is_err());
    fs::write(&model, profile().to_string()).unwrap();
    assert!(attempt().unwrap_err().contains("fitted"));
    assert!(!output.exists());
}

#[test]
fn isolation_requires_a_tier_and_an_in_range_output() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let path = dir.join("track.wav");
    wav(&path, 48000, &[0.125; 257]);
    write_settings(dir, ChainConfig::neutral(), false, false);
    let settings = dir.join("settings.json");
    let mut opts: Value = serde_json::from_slice(&fs::read(&settings).unwrap()).unwrap();
    for index in [0, 6] {
        opts["stem_index"] = json!(index);
        fs::write(&settings, opts.to_string()).unwrap();
        assert!(
            run(dir, &path, &AtomicBool::new(false))
                .unwrap_err()
                .contains("isolated stem")
        );
        assert!(!dir.join("output.wav").exists());
        opts["stems"] = json!({"tier":"small","gains":[1,1,1,1,1,1]});
    }
}

#[test]
fn dry_vocals_match_solo_and_ignore_processing_at_partial_eof() {
    if !Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/r48/small/weights.bin")
        .exists()
    {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let path = dir.join("track.wav");
    let samples: Vec<_> = (0..2051).map(|n| 0.12 * (n as f32 * 0.054).sin()).collect();
    wav(&path, 48000, &samples);
    let render = |chain, dry: bool| {
        write_settings(dir, chain, false, dry);
        let settings = dir.join("settings.json");
        let mut opts: Value = serde_json::from_slice(&fs::read(&settings).unwrap()).unwrap();
        opts["stems"] = json!({"tier":"small","gains":[0,0,1,0,0,0]});
        if dry {
            opts["stem_index"] = json!(2);
            opts["stems"]["gains"] = json!([0, 0, 0, 0, 0, 0]);
        }
        fs::write(&settings, opts.to_string()).unwrap();
        run(dir, &path, &AtomicBool::new(false)).unwrap();
        let out = read_output(dir, 48000);
        fs::remove_file(dir.join("output.wav")).unwrap();
        assert_eq!(out.len(), 2 * samples.len());
        assert!(out.iter().any(|v| v.abs() > 1e-6));
        out
    };
    let solo = render(ChainConfig::neutral(), false);
    let mut chain = ChainConfig::neutral();
    chain.codec = Some(audivane_protocol::CodecConfig {
        kind: audivane_protocol::LiveCodec::Opus,
        enabled: true,
        kbps: 96,
    });
    assert_ne!(solo, render(chain.clone(), false));
    chain.upsampler.target = RateTarget::Rate(44_100);
    assert_eq!(solo, render(chain, true));
}
