use super::*;
use serde_json::{Value, json};

fn profile() -> Value {
    json!({
        "version":"speaker-physical-1", "factor":4, "rate":48000, "peak":1.,
        "amp":"ideal", "primary_h":9.92, "shared":false,
        "driver": {
            "re":6.4, "le":0.0007, "bl":6.103406219663595, "mass":0.005895084903270676,
            "k":704.004086464, "damping":0.7275696773872707, "sd":0.013300000000000001,
            "cab":1.4357871203233255e-7, "mp":135.92558202267585, "rp":4395.492405662592, "vented":true
        },
        "scales":[1.,1.,1.,1.,1.], "crossover_hz":2200., "tweeter":"flat"
    })
}

fn speaker(config: &Value) -> Result<PhysicalSpeaker, String> {
    PhysicalSpeaker::from_json(
        &serde_json::to_vec(config).unwrap(),
        &AtomicBool::new(false),
    )
}

#[test]
fn physical_chain_rejects_fitted_driver_gains() {
    use crate::chain::{Chain, ChainError, ChainSpec};
    for (woofer_db, tweeter_db) in [(1., 0.), (0., -1.)] {
        let mut config = audivane_protocol::ChainConfig::neutral();
        config.speaker = Some(audivane_protocol::SpeakerConfig {
            enabled: true,
            path: "physical.json".into(),
            drive_db: 0.,
            trim_db: 0.,
            woofer_db,
            tweeter_db,
            compensated: false,
        });
        let spec = ChainSpec {
            config,
            sample_rate: 48_000,
            channels: 2,
            max_block: 512,
            irs: None,
        };
        let result =
            Chain::try_new_with_physical(spec, None, Box::new(speaker(&profile()).unwrap()));
        assert!(
            matches!(result, Err(ChainError::Speaker(reason)) if reason.contains("Driver gains"))
        );
    }
}

fn render(stage: &mut PhysicalSpeaker, block: usize) -> Vec<[f64; 2]> {
    let latency = stage.latency_frames();
    assert_eq!(latency, 78);
    let mut left = vec![0.; 179 + latency];
    let mut right = left.clone();
    for i in 0..179 {
        left[i] = ((i * 37 % 103) as f64 - 51.) / 256.;
        right[i] = ((i * 13 % 71) as f64 - 35.) / 256.;
    }
    for (l, r) in left.chunks_mut(block).zip(right.chunks_mut(block)) {
        stage.process(&mut [l, r]);
        assert_eq!(stage.fault(), None);
        assert_eq!(stage.valid_frames, l.len());
    }
    assert!(
        left[..latency]
            .iter()
            .chain(&right[..latency])
            .all(|x| *x == 0.)
    );
    left.into_iter()
        .zip(right)
        .skip(latency)
        .map(|(l, r)| [l, r])
        .collect()
}

#[test]
fn lab_coupled_pressure_parity() {
    // Speaker Lab 2adf8525, physical.DEFAULTS and the input in render().
    // Independent references are separate coupled.render calls, shared
    // references use coupled.render_stereo. Sum both radiators in Pa.
    let cases = [
        (
            "ideal",
            4,
            false,
            "flat",
            [
                [-0.3647734771015781, -0.2508493527937145],
                [-0.052542363663882666, -0.1273413955513469],
                [0.0942130313477793, -0.01011956264708712],
                [-0.36978930312017905, -0.10171911920374804],
                [0.1307432914068184, 0.17268257500334144],
                [0.33470112811782343, 0.07195555177299404],
            ],
        ),
        (
            "ss",
            8,
            false,
            "physical",
            [
                [-1.0379984522035184, -0.7440551839050947],
                [-0.7609931745053347, -0.6660221337557488],
                [-0.5112631954751299, -0.019338180079803813],
                [-0.7546454156604081, -0.9055755773630207],
                [0.04852650639066136, 0.5667234497759349],
                [1.3589554581548966, 0.2860852563945067],
            ],
        ),
        (
            "ss",
            4,
            true,
            "physical",
            [
                [-1.0283066897687152, -0.7372593822954479],
                [-0.7681219686142116, -0.6715150304117852],
                [-0.5189055857540613, -0.02008822322909605],
                [-0.7393124239675393, -0.9126932119684047],
                [0.030298123808510824, 0.5687776471218412],
                [1.3509101765688014, 0.2851341287538572],
            ],
        ),
        (
            "set",
            4,
            false,
            "flat",
            [
                [-0.311404007152971, -0.22537595955633574],
                [-0.25948518066354626, -0.21512393122854223],
                [-0.15138595376560632, -0.033457737292934005],
                [-0.22459389066630486, -0.24400854324638355],
                [0.059461938152965924, 0.14446909106423994],
                [0.4156853872717361, 0.05275844821696071],
            ],
        ),
        (
            "pp",
            4,
            true,
            "flat",
            [
                [-0.939957954467307, -0.6788412984707106],
                [-0.742423742379802, -0.6261105646781334],
                [-0.42347158864516427, -0.09437094619515919],
                [-0.6990888066187363, -0.7151361887523943],
                [0.18163236980637248, 0.4375773602127572],
                [1.2370995551640778, 0.16958411768692794],
            ],
        ),
    ];
    for (amp, factor, shared, tweeter, want) in cases {
        let mut p = profile();
        p["amp"] = json!(amp);
        p["factor"] = json!(factor);
        p["shared"] = json!(shared);
        p["tweeter"] = json!(tweeter);
        let mut stage = speaker(&p).unwrap();
        let out = render(&mut stage, 17);
        for (idx, pair) in [0, 1, 35, 78, 130, 178].into_iter().zip(want) {
            for (a, b) in out[idx].iter().zip(pair) {
                assert!(
                    (a - b).abs() < 1e-8,
                    "{amp} {factor}x pressure at {idx}: {a} vs {b}"
                );
            }
        }
        stage.reset();
        assert_eq!(out, render(&mut stage, 256));
    }
}

#[test]
fn stereo_room_and_fault_prefix() {
    let mut p = profile();
    let dry = render(&mut speaker(&p).unwrap(), 1);
    p["destination"] = json!("neutral-roomcal");
    assert!(speaker(&p).is_err());
    p["room"] = json!({"woofer":[[0.5],[0.,1.]],"tweeter":[[0.5],[0.,1.]]});
    let mut wet = speaker(&p).unwrap();
    assert!(wet.has_destination());
    assert_eq!(wet.ir_tail_frames(), DELAY + 1);
    let out = render(&mut wet, 37);
    for (i, &[l, r]) in out.iter().enumerate() {
        assert_eq!(l, dry[i][0] * 0.5);
        assert_eq!(r, if i > 0 { dry[i - 1][1] } else { 0. });
    }
    let mut l = [0.1; 125];
    let mut r = l;
    r[87] = 1.01;
    wet.process(&mut [&mut l, &mut r]);
    assert_eq!(wet.fault(), Some(Fault::PeakExceeded));
    assert_eq!(wet.valid_frames, 87);
    assert!(l[87..].iter().chain(&r[87..]).all(|x| *x == 0.));
    wet.process(&mut [&mut l, &mut r]);
    assert_eq!(wet.valid_frames, 0);
    wet.reset();
    assert_eq!(out, render(&mut wet, 1));
}

#[test]
fn cancelled_and_invalid_models_fail_closed() {
    let p = profile();
    assert!(
        PhysicalSpeaker::from_json(&serde_json::to_vec(&p).unwrap(), &AtomicBool::new(true))
            .is_err()
    );
    for (key, value) in [
        ("factor", json!(3)),
        ("shared", json!(true)),
        ("version", json!("coupled-fit-1")),
        ("rate", json!(44100)),
        ("primary_h", json!(0)),
        ("room", json!({"woofer":[[],[]],"tweeter":[[],[]]})),
    ] {
        let mut invalid = p.clone();
        invalid[key] = value;
        assert!(speaker(&invalid).is_err(), "{key} should fail");
    }
}

#[test]
fn edits_match_a_lab_export_without_replacing_driver_room_or_destination() {
    let mut p = profile();
    p["driver"]["re"] = json!(7.5);
    p["destination"] = json!("neutral-roomcal");
    p["room"] = json!({"woofer":[[0.5],[0.,1.]],"tweeter":[[0.5],[0.,1.]]});
    let cancel = AtomicBool::new(false);
    let load = |p: &Value| {
        PhysicalProfile::read(serde_json::to_vec(p).unwrap().as_slice(), &cancel).unwrap()
    };
    let source = load(&p);
    let original = source.design();
    let mut edited = p.clone();
    for (k, v) in [
        ("amp", json!("ss")),
        ("shared", json!(true)),
        ("factor", json!(8)),
        ("crossover_hz", json!(1800.5)),
        ("tweeter", json!("physical")),
        ("scales", json!([0., 0.25, 0.75, 1.5, 2.])),
    ] {
        edited[k] = v;
    }
    let mut stage = source.build(Some(load(&edited).design()), &cancel).unwrap();
    assert!(stage.has_destination());
    assert_eq!(stage.ir_tail_frames(), DELAY + 1);
    let output = render(&mut stage, 17);
    assert_eq!(output, render(&mut speaker(&edited).unwrap(), 17));
    let reset = render(&mut load(&p).build(Some(original), &cancel).unwrap(), 17);
    assert_ne!(output, reset);
    assert_eq!(reset, render(&mut speaker(&p).unwrap(), 17));
}

#[test]
fn edits_cannot_repair_an_invalid_source_or_override_protected_fields() {
    let cancel = AtomicBool::new(false);
    let parse =
        |p: &Value| PhysicalProfile::read(serde_json::to_vec(p).unwrap().as_slice(), &cancel);
    let design = serde_json::to_value(parse(&profile()).unwrap().design()).unwrap();
    for (key, value) in [
        ("amp", json!("invalid")),
        ("shared", json!(true)),
        ("primary_h", json!(501.)),
        ("factor", json!(16)),
        ("scales", json!([0., 1., 2., 1., -0.1])),
        ("crossover_hz", json!(6001.)),
        ("tweeter", json!("invalid")),
    ] {
        let mut source = profile();
        source[key] = value.clone();
        assert!(parse(&source).is_err(), "source {key}");
        let mut edits = design.clone();
        edits[key] = value;
        if let Ok(edits) = serde_json::from_value::<PhysicalDesign>(edits) {
            assert!(
                parse(&profile())
                    .unwrap()
                    .build(Some(edits), &cancel)
                    .is_err(),
                "edits {key}"
            );
        }
    }
    for field in ["destination", "room", "driver", "rate", "peak"] {
        let mut edits = design.clone();
        edits[field] = json!(null);
        assert!(serde_json::from_value::<PhysicalDesign>(edits).is_err());
    }
}
