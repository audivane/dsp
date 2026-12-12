//! Sag and bias layers in the stage ([`crate::harmonics::layer::tube_dynamics`]).

use super::super::*;

use audivane_protocol::{HarmonicSign, HarmonicsBias, HarmonicsSag};

pub(super) fn cheb(levels: [Option<f64>; 8], signs: [HarmonicSign; 8]) -> ChebyshevLayer {
    ChebyshevLayer {
        enabled: true,
        preset: None,
        levels_db: levels,
        signs,
        invert_even: false,
        drive_db: 0.0,
        amount: 1.0,
        tilt: None,
        sag: None,
        shared_supply: None,
        bias: None,
        load_law: None,
        clip: None,
        crossover: None,
    }
}

pub(super) fn preset_layer(id: &str) -> HarmonicsLayer {
    HarmonicsAnalysisConfig::from_preset(id)
        .unwrap()
        .layers
        .remove(0)
}

pub(super) fn preset_cheb(id: &str) -> ChebyshevLayer {
    match preset_layer(id) {
        HarmonicsLayer::Chebyshev(l) => l,
        _ => panic!("{id} is not a Chebyshev preset"),
    }
}

pub(super) fn stage_of(layers: Vec<HarmonicsLayer>) -> HarmonicsAnalysisConfig {
    HarmonicsAnalysisConfig {
        output_stage: None,
        system: None,
        enabled: true,
        layers,
        dc_block: true,
        drive_follows_volume: None,
        volume_position: None,
    }
}

pub(super) fn sag(depth_db: f64, attack_ms: f64, release_ms: f64) -> Option<HarmonicsSag> {
    Some(HarmonicsSag::new(depth_db, attack_ms, release_ms))
}

pub(super) fn bias(depth: f64, attack_ms: f64, release_ms: f64) -> Option<HarmonicsBias> {
    Some(HarmonicsBias::new(depth, attack_ms, release_ms))
}

/// A sag of `plate_db` with a fast screen supply of `screen_db`.
pub(super) fn screened(plate_db: f64, screen_db: f64) -> Option<HarmonicsSag> {
    let mut s = HarmonicsSag::new(plate_db, 0.1, 1.0);
    s.screen = Some(audivane_protocol::HarmonicsScreen {
        depth_db: screen_db,
        attack_ms: 0.1,
        release_ms: 2.0,
    });
    Some(s)
}

/// `b` as a balanced push-pull pair's.
pub(super) fn pushed(b: Option<HarmonicsBias>) -> Option<HarmonicsBias> {
    b.map(|b| HarmonicsBias {
        topology: Some(audivane_protocol::HarmonicsTopology::PushPull),
        ..b
    })
}

pub(super) fn dynamic(
    mut l: ChebyshevLayer,
    s: Option<HarmonicsSag>,
    b: Option<HarmonicsBias>,
) -> HarmonicsLayer {
    l.sag = s;
    l.bias = b;
    HarmonicsLayer::Chebyshev(l)
}

/// Curves with strong terms, high orders and mixed signs, and a preset.
#[cfg(feature = "qualification")]
fn strong_curves() -> Vec<ChebyshevLayer> {
    use audivane_protocol::{
        HARMONICS_DEFAULT_SIGNS,
        HarmonicSign::{Negative as N, Positive as P},
    };

    vec![
        cheb([Some(-20.0); 8], [P, N, N, P, N, P, P, N]),
        cheb(
            [Some(-20.0), Some(-20.0), None, None, None, None, None, None],
            HARMONICS_DEFAULT_SIGNS,
        ),
        preset_cheb("se_triode_high_mu"),
    ]
}

pub(super) fn sine(rate: f64, freq: f64, amp: f64, seconds: f64) -> impl Iterator<Item = f64> {
    let n = (seconds * rate) as usize;
    (0..n).map(move |i| amp * (2.0 * PI * freq * i as f64 / rate).sin())
}

pub(super) fn silence(rate: f64, seconds: f64) -> impl Iterator<Item = f64> {
    std::iter::repeat_n(0.0, (seconds * rate) as usize)
}

/// Adversarial inputs for the bound with envelope times `(sag attack,
/// sag release, bias attack, bias release)` in seconds (lengths capped
/// so the 768 kHz cases stay short).
pub(super) fn adversarial(rate: f64, (sa, sr, ba, br): (f64, f64, f64, f64)) -> Vec<Vec<f64>> {
    let mut out = Vec::new();
    // Bursts after silence.
    let mut v: Vec<f64> = silence(rate, 0.05).collect();
    for f in [1_000.0, 100.0, 5_000.0] {
        v.extend(sine(rate, f, 1.0, 0.03));
        v.extend(silence(rate, 0.03));
    }
    v.extend([1.0, -1.0, 1.0, -1.0]);
    out.push(v);
    // Sustained full scale (every envelope up), then silence (the fast
    // one falls, the slow one stays), then full-scale steps and a low
    // tone.
    let hold = (5.0 * ba.max(sa)).clamp(0.02, 0.4);
    let mut v: Vec<f64> = sine(rate, 1_000.0, 1.0, hold).collect();
    v.extend(silence(rate, (3.0 * sr.min(br)).clamp(0.001, 0.2)));
    v.extend([1.0, -1.0, 1.0]);
    v.extend(sine(rate, 40.0, 1.0, 0.05));
    v.extend(std::iter::repeat_n(-1.0, 200));
    v.extend(std::iter::repeat_n(1.0, 200));
    out.push(v);
    // Loud and quiet in turn at the envelopes' time scales.
    for (on, off) in [(sa, sr), (ba, br), (sr, sa)] {
        let (on, off) = (on.clamp(0.002, 0.1), off.clamp(0.002, 0.1));
        let mut v = Vec::new();
        for _ in 0..3 {
            v.extend(sine(rate, 700.0, 1.0, on));
            v.extend(sine(rate, 700.0, 0.03, off));
        }
        out.push(v);
    }
    // Sines 20 Hz to 20 kHz at full scale.
    let mut v = Vec::new();
    for f in [20.0, 50.0, 200.0, 1_000.0, 5_000.0, 12_000.0, 20_000.0] {
        if f < 0.45 * rate {
            v.extend(sine(rate, f, 1.0, 0.06));
        }
    }
    out.push(v);
    out
}

/// Process `buf` in odd block sizes.
pub(super) fn run(stage: &mut Harmonics, buf: &mut [f64]) {
    let mut i = 0;
    let mut b = 1;
    while i < buf.len() {
        let e = (i + b).min(buf.len());
        stage.process(&mut [&mut buf[i..e]]);
        i = e;
        b = b % 1021 + 31;
    }
}

pub(super) fn peak(buf: &[f64]) -> f64 {
    buf.iter().fold(0.0_f64, |m, x| m.max(x.abs()))
}

#[test]
fn sag_and_bias_stay_within_the_stage_bound_across_a_drive_change() {
    use audivane_protocol::DriveFollow;

    let layers = vec![
        dynamic(
            preset_cheb("pp_triode"),
            sag(6.0, 0.1, 1.0),
            bias(0.25, 0.1, 5.0),
        ),
        dynamic(
            preset_cheb("pp_pentode_feedback"),
            screened(1.0, 6.0),
            pushed(bias(-0.25, 0.1, 5.0)),
        ),
    ];
    let rate = 48_000.0;
    let mut config = stage_of(layers);
    config.drive_follows_volume = Some(DriveFollow::new(-20.0));
    let mut stage = Harmonics::try_analysis(&config, rate, 1).unwrap();
    let bound = db_to_lin(stage.peak_gain_db());
    stage.set_master_volume_db(-5.0);
    let mut before: Vec<_> = sine(rate, 100.0, 1.0, 0.1).collect();
    run(&mut stage, &mut before);
    let mut live = [LiveLayer::default(); 4];
    let len = stage.live_layers(&mut live);
    assert!(live[..len].iter().any(|l| l.sag_db > 0.1));
    assert!(live[..len].iter().any(|l| l.bias.abs() > 0.001));
    assert!(before.iter().all(|s| s.is_finite() && s.abs() <= bound));

    // Reverse polarity through the same energized layers while drive
    // falls, then hold the opposite rail before switching again.
    stage.set_master_volume_db(-60.0);
    let mut after: Vec<_> = (0..4_800_usize)
        .map(|i| {
            if (i / 480).is_multiple_of(2) {
                1.0
            } else {
                -1.0
            }
        })
        .collect();
    run(&mut stage, &mut after);
    assert!(after.iter().all(|s| s.is_finite() && s.abs() <= bound));
}

#[cfg(feature = "qualification")]
#[test]
fn qualification_sag_and_bias_bounds_across_envelopes_and_layers() {
    // Fast envelopes (the bound must hold whatever they do) and slow ones.
    let envelopes = [
        (
            sag(6.0, 0.1, 1.0),
            bias(0.25, 0.1, 5.0),
            (1e-4, 1e-3, 1e-4, 5e-3),
        ),
        (
            sag(6.0, 0.1, 1.0),
            bias(-0.25, 0.1, 5.0),
            (1e-4, 1e-3, 1e-4, 5e-3),
        ),
        (
            sag(6.0, 20.0, 200.0),
            bias(0.25, 300.0, 2_000.0),
            (0.02, 0.2, 0.3, 2.0),
        ),
    ];
    let mut worst: f64 = 0.0;
    for l in strong_curves() {
        for (s, b, times) in &envelopes {
            let dyn_layer = dynamic(l.clone(), *s, *b);
            let mixes: Vec<(&str, Vec<HarmonicsLayer>)> = vec![
                ("alone", vec![dyn_layer.clone()]),
                (
                    "with a static curve",
                    vec![preset_layer("pentode"), dyn_layer.clone()],
                ),
                (
                    "with tilt",
                    vec![preset_layer("pp_pentode_feedback"), dyn_layer.clone()],
                ),
                (
                    "with flux and tape",
                    vec![
                        dyn_layer.clone(),
                        preset_layer("output_transformer"),
                        preset_layer("tape_vintage"),
                    ],
                ),
                (
                    "two dynamic",
                    vec![
                        dyn_layer.clone(),
                        dynamic(
                            preset_cheb("pp_triode"),
                            sag(2.0, 5.0, 50.0),
                            bias(-0.1, 1.0, 10.0),
                        ),
                    ],
                ),
                (
                    "three on one supply, with a static curve",
                    vec![
                        dyn_layer.clone(),
                        preset_layer("pentode"),
                        dynamic(preset_cheb("pp_triode"), sag(6.0, 0.1, 2.0), None),
                        dynamic(
                            preset_cheb("se_pentode"),
                            sag(4.0, 0.5, 3.0),
                            bias(0.2, 0.2, 4.0),
                        ),
                    ],
                ),
                (
                    "a pentode's screen and a push-pull pair on one supply",
                    vec![
                        dyn_layer.clone(),
                        dynamic(
                            preset_cheb("pp_pentode_feedback"),
                            screened(1.0, 6.0),
                            pushed(bias(-0.25, 0.1, 5.0)),
                        ),
                    ],
                ),
            ];
            for (name, layers) in mixes {
                for rate in [44_100.0, 768_000.0] {
                    // The slow envelopes only at 44.1 kHz (lengths).
                    if times.3 > 1.0 && rate > 100_000.0 {
                        continue;
                    }
                    let cfg = stage_of(layers.clone());
                    let st = Harmonics::try_analysis(&cfg, rate, 1).unwrap();
                    // Peaks as a fraction of the stage's bound.
                    let bound = db_to_lin(st.peak_gain_db());
                    for (i, mut v) in adversarial(rate, *times).into_iter().enumerate() {
                        let mut st = st.clone();
                        run(&mut st, &mut v);
                        let p = peak(&v) / bound;
                        worst = worst.max(p);
                        assert!(
                            p <= 1.0,
                            "{name} {s:?} {b:?} {rate}: signal {i} peak {p} ({:?})",
                            &l.levels_db[..3]
                        );
                    }
                }
            }
        }
    }
    eprintln!("worst adversarial peak with sag/bias layers: {worst:.4}");
}

/// `(sag dB, bias)` each layer reads live after a second of a loud tone
/// (config order).
fn live_after_tone(layers: Vec<HarmonicsLayer>) -> Vec<(f64, f64)> {
    let rate = 48_000.0;
    let mut st = Harmonics::try_analysis(&stage_of(layers), rate, 1).unwrap();
    let mut x: Vec<f64> = sine(rate, 100.0, 0.9, 1.0).collect();
    run(&mut st, &mut x);
    let mut out = [LiveLayer::default(); 4];
    let n = st.live_layers(&mut out);
    let mut live = out[..n].to_vec();
    live.sort_by_key(|l| l.layer);
    live.iter().map(|l| (l.sag_db, l.bias)).collect()
}

#[test]
fn a_pentode_screen_sags_only_its_own_curve_and_the_readout_is_what_plays() {
    // A triode at -20 dB of drive with 3 dB of plate sag, beside a
    // pentode at full drive with 3 dB of screen sag and no plate sag:
    // the screen's dropping resistor is the pentode's own, so the
    // triode keeps its own rail.
    let mut t = preset_cheb("pp_triode");
    t.drive_db = -20.0;
    let triode = dynamic(t.clone(), sag(3.0, 20.0, 200.0), None);
    let mut s = HarmonicsSag::new(0.0, 20.0, 200.0);
    s.screen = Some(audivane_protocol::HarmonicsScreen {
        depth_db: 3.0,
        attack_ms: 47.0,
        release_ms: 47.0,
    });
    let pentode = dynamic(preset_cheb("se_pentode"), Some(s), None);
    let alone = live_after_tone(vec![triode.clone()]);
    let pentode_alone = live_after_tone(vec![pentode.clone()]);
    let both = live_after_tone(vec![triode.clone(), pentode]);
    eprintln!("triode alone {alone:?}, pentode alone {pentode_alone:?}, both {both:?}");
    assert!(alone[0].0 > 0.05 && alone[0].0 < 0.3, "{alone:?}");
    assert!((both[0].0 - alone[0].0).abs() < 1e-9, "{both:?} {alone:?}");
    assert!(pentode_alone[0].0 > 1.0, "{pentode_alone:?}");
    // In the chain the pentode sees the triode's output, so its own screen
    // rail moves with it by a hair.
    assert!(
        (both[1].0 - pentode_alone[0].0).abs() < 1e-3,
        "{both:?} {pentode_alone:?}"
    );
}

pub(super) fn tilted_cheb(
    mut l: ChebyshevLayer,
    low: (f64, f64),
    high: (f64, f64),
    even: bool,
) -> ChebyshevLayer {
    l.tilt = Some(Box::new(audivane_protocol::HarmonicsTilt {
        low: audivane_protocol::TiltShelf {
            hz: low.0,
            db: low.1,
            slope: None,
        },
        high: audivane_protocol::TiltShelf {
            hz: high.0,
            db: high.1,
            slope: None,
        },
        low_even: even,
        ..Default::default()
    }));
    l
}

/// [`adversarial`] plus sign flips after settling at full scale.
pub(super) fn with_sign_flips(rate: f64, times: (f64, f64, f64, f64)) -> Vec<Vec<f64>> {
    let mut out = adversarial(rate, times);
    let hold = (5.0 * times.2.max(times.0)).clamp(0.02, 0.3);
    for (from, to) in [(1.0, -1.0), (-1.0, 1.0), (1.0, 0.0)] {
        let mut v = vec![from; (hold * rate) as usize];
        v.extend(std::iter::repeat_n(to, (0.01 * rate) as usize));
        v.extend(std::iter::repeat_n(from, 64));
        out.push(v);
    }
    out
}
