use super::*;
use std::process::Stdio;

#[test]
fn ownership_and_cancellation_are_scoped() {
    let deck = Arc::new(Deck::default());
    let job = deck.start("first".into()).unwrap();
    assert!(deck.start("second".into()).is_err());
    deck.close(Some("stale"));
    assert!(check(&job.cancel).is_ok());
    deck.cancel("first");
    assert!(check(&job.cancel).is_err());
    let next = deck.start("second".into()).unwrap();
    drop(job);
    assert!(deck.start("third".into()).is_err());
    assert!(check(&next.cancel).is_ok());
    deck.close(None);
    assert!(check(&next.cancel).is_err());
    assert!(deck.read("first", "bad", 0, 1).is_err());
}

#[test]
fn real_file_roundtrip() {
    if ["ffmpeg", "ffprobe"].iter().any(|exe| {
        tool(exe)
            .arg("-version")
            .stdout(Stdio::null())
            .status()
            .is_err()
    }) {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("original.wav");
    let spec = hound::WavSpec {
        channels: 2,
        sample_rate: 44100,
        bits_per_sample: 32,
        sample_format: hound::SampleFormat::Float,
    };
    let mut w = hound::WavWriter::create(&source, spec).unwrap();
    for i in 0..44100 * 4 {
        let x = (i as f32 * 0.07).sin() * 0.25;
        w.write_sample(x).unwrap();
        w.write_sample(-x).unwrap();
    }
    w.finalize().unwrap();
    let deck = Arc::new(Deck::default());
    let job = deck.start("test".into()).unwrap();
    let info = job.open(&source).unwrap();
    assert_eq!((info.rate, info.frames), (44100, 176400));
    assert!(info.peaks.iter().all(|v| *v > 0.24 && *v < 0.26));
    assert_eq!(
        deck.read("test", &info.digest, 176399, 32).unwrap().len(),
        8
    );
    assert!(deck.read("test", "stale", 0, 32).is_err());
    assert!(deck.read("test", &info.digest, 0, 88201).is_err());
    let config = EngineConfig {
        chain: ChainConfig::neutral(),
        ..Default::default()
    };
    let pair = Pair {
        start: 108000,
        frames: 48000,
        a: Side {
            mode: PathMode::Original,
            stages: vec![],
        },
        b: Side {
            mode: PathMode::Studio,
            stages: vec![],
        },
    };
    let ab = job.pair(&info.digest, pair, &config).unwrap();
    assert_eq!(ab.len(), 48000 * 16);
    assert!(ab[..48000 * 8] == ab[48000 * 8..]);
    let opts = || Export {
        stages: vec![],
        match_level: false,
        physical: None,
        physical_design: None,
        format: "wav32".into(),
        trim_db: 0.,
        dither: false,
        tail: false,
        mode: PathMode::Studio,
    };
    assert!(job.export(&info.digest, opts(), &config, &source).is_err());
    let target = dir.path().join("copy.wav");
    let report = job.export(&info.digest, opts(), &config, &target).unwrap();
    assert_eq!(report["verified"], true);
    let coded = dir.path().join("coded.wav");
    let mut roll = opts();
    roll.stages = vec![
        media::Stage {
            codec: "noop_passthrough".into(),
            kbps: 0
        };
        3
    ];
    assert!(job.export(&info.digest, roll, &config, &coded).is_err());
    assert!(!coded.exists());
    let mut roll = opts();
    roll.stages = vec![media::Stage {
        codec: "noop_passthrough".into(),
        kbps: 0,
    }];
    let report = job.export(&info.digest, roll, &config, &coded).unwrap();
    assert_eq!(report["rate"], 48000);
    assert_eq!(report["frames"], 192000);
    assert_eq!(report["verified"], true);
    let mut wav = hound::WavReader::open(&coded).unwrap();
    assert!(wav.samples::<f32>().any(|v| v.unwrap().abs() > 0.2));
    let copy = job.open(&target).unwrap();
    assert_eq!(copy.digest, info.digest);
    assert!(!info.rendered);
    assert!(copy.rendered);
    assert!(destination(config.chain.clone(), PathMode::Room).is_err());
    assert!(destination(config.chain, PathMode::Headphones).is_err());
}
