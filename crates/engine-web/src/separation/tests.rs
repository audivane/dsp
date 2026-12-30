use super::*;
use crate::tensor::HOP;
use std::fs;

#[test]
fn only_known_tiers_and_six_bounded_gains() {
    let mut mix: Mix = serde_json::from_str(r#"{"tier":"small","gains":[0,0.5,1,2,3,4]}"#).unwrap();
    assert_eq!(mix.tier, Tier::Small);
    mix.validate().unwrap();
    for gain in [-0.1, 4.1, f32::NAN, f32::INFINITY] {
        mix.gains[4] = gain;
        assert!(mix.validate().is_err());
    }
    for json in [
        r#"{"tier":"../small","gains":[1,1,1,1,1,1]}"#,
        r#"{"tier":"quality","gains":[1,1,1,1,1]}"#,
        r#"{"tier":"medium","gains":[1,1,1,1,1,1],"path":"/data"}"#,
    ] {
        assert!(serde_json::from_str::<Mix>(json).is_err());
    }
}

#[test]
fn reject_wrong_tier_oversize_and_unsupported_rate_before_loading_weights() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let load = |rate| Separator::load(root, Tier::Small, rate).err().unwrap();
    assert!(load(32_000).contains("sample rate"));
    fs::create_dir(root.join("small")).unwrap();
    let json = root.join("small/model.json");
    fs::write(&json, r#"{"architecture":"R48B"}"#).unwrap();
    assert!(load(48_000).contains("tier"));
    File::create(json)
        .unwrap()
        .set_len(tensor::MAX_DIRECTORY + 1)
        .unwrap();
    assert!(load(44_100).contains("too large"));
}

#[test]
fn unity_retains_source_bits_and_solo_mute_drop_residual() {
    let source = [-0., 0.875];
    let frame = std::array::from_fn(|i| (i as f32 + 1.) / 16.);
    assert_eq!(
        remix(&source, &frame, [1.; 6]).map(f32::to_bits),
        source.map(f32::to_bits)
    );
    assert_eq!(remix(&source, &frame, [0.; 6]), [0.; 2]);
    for i in 0..6 {
        let mut solo = [0.; 6];
        solo[i] = 2.;
        assert_eq!(
            remix(&source, &frame, solo),
            [2. * frame[2 * i], 2. * frame[2 * i + 1]]
        );
    }
}

fn samples(path: &Path) -> Vec<f32> {
    fs::read(path)
        .unwrap()
        .as_chunks::<4>()
        .0
        .iter()
        .copied()
        .map(f32::from_le_bytes)
        .collect()
}

#[test]
#[ignore = "requires local R48 model exports and PyTorch references in target/r48"]
fn r48_isolated_matches_aligned_reference_and_ignores_gains() {
    let root = Path::new(MODELS);
    for tier in [Tier::Small, Tier::Medium, Tier::Quality] {
        let dir = root.join(tier.bundle().0);
        let mut sep = Separator::new(tier, 44_100).unwrap();
        let input: Vec<_> = samples(&dir.join("input.f32"))
            .as_chunks::<{ 2 * HOP }>()
            .0
            .iter()
            .flat_map(|hop| (0..HOP).flat_map(move |i| [hop[i], hop[i + HOP]]))
            .collect();
        let expected = samples(&dir.join("expected.f32"));
        let delay = if tier == Tier::Quality { 8 * HOP } else { HOP };
        let stem = 2;
        let mut out = Vec::new();
        for chunk in input.chunks(2 * 991) {
            sep.push(chunk, [0.; 6], Some(stem), &mut out).unwrap();
        }
        assert_eq!(out.len(), input.len() - 2 * delay);
        let mut signal = 0.;
        let mut error = 0.;
        for (i, sample) in out.iter().enumerate() {
            let t = i / 2 + delay;
            let index = ((t / HOP * 6 + stem) * 2 + i % 2) * HOP + t % HOP;
            signal += f64::from(expected[index]).powi(2);
            error += f64::from(expected[index] - sample).powi(2);
        }
        assert!(
            error < signal * 1e-9,
            "{tier:?} signal {signal} error {error}"
        );
        sep.finish([4.; 6], Some(stem), &mut out).unwrap();
        assert_eq!(out.len(), input.len());
    }
}

#[test]
#[ignore = "requires the local Small model export in target/r48"]
fn r48_partial_flush_exact_length_reuse_and_live_ramp() {
    let mut sep = Separator::new(Tier::Small, 44_100).unwrap();
    for rate in [
        44_100, 48_000, 88_200, 96_000, 176_400, 192_000, 352_800, 384_000,
    ] {
        sep.pipeline.reset(rate);
        let source: Vec<_> = (0..2 * 2051).map(|i| (i as f32 * 0.1).sin()).collect();
        let mut out = vec![-2.];
        for chunk in source.chunks(2 * 313) {
            sep.push(chunk, [1.; 6], None, &mut out).unwrap();
        }
        sep.finish([1.; 6], None, &mut out).unwrap();
        assert_eq!(out[0], -2.);
        assert_eq!(&out[1..], source);
        out.clear();
        sep.push(&source[..2], [0.; 6], None, &mut out).unwrap();
        sep.finish([0.; 6], None, &mut out).unwrap();
        assert_eq!(out, [0.; 2]);
    }
    sep.pipeline.reset(48_000);
    let mut out = Vec::new();
    sep.push(&[1.; 2048], [0.; 6], None, &mut out).unwrap();
    assert!(!out.is_empty() && out.iter().all(|v| *v == 0.));
    out.clear();
    for _ in 0..3 {
        sep.push(&[1.; 1024], [1.; 6], None, &mut out).unwrap();
    }
    assert!(out[0] > 0. && out[0] < 0.01);
    assert!((out[958] - 0.5).abs() < 1e-6);
    assert_eq!(out[1918], 1.);
}
