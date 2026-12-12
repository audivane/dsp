//! The harmonics stage's layer chain ([`super`], "Series").

use super::super::*;
use super::dynamic::{
    bias, cheb, dynamic, peak, preset_cheb, preset_layer, run, sag, sine, tilted_cheb,
    with_sign_flips,
};
use audivane_protocol::{HARMONICS_DEFAULT_SIGNS, HarmonicSign};

const P: HarmonicSign = HarmonicSign::Positive;
#[cfg(feature = "qualification")]
const N: HarmonicSign = HarmonicSign::Negative;

fn series(layers: Vec<HarmonicsLayer>) -> HarmonicsAnalysisConfig {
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

/// H2-H5 at -20 dB: a strong static curve.
fn hot_cheb() -> HarmonicsLayer {
    HarmonicsLayer::Chebyshev(cheb(
        [
            Some(-20.0),
            Some(-20.0),
            Some(-20.0),
            Some(-20.0),
            None,
            None,
            None,
            None,
        ],
        HARMONICS_DEFAULT_SIGNS,
    ))
}

/// Every order at -20 dB, mixed signs.
#[cfg(feature = "qualification")]
fn every_order() -> HarmonicsLayer {
    HarmonicsLayer::Chebyshev(cheb([Some(-20.0); 8], [P, N, N, P, N, P, P, N]))
}

fn off(mut l: HarmonicsLayer) -> HarmonicsLayer {
    match &mut l {
        HarmonicsLayer::Chebyshev(c) => c.enabled = false,
        HarmonicsLayer::Flux(f) => f.enabled = false,
        HarmonicsLayer::Hysteresis(h) => h.enabled = false,
        HarmonicsLayer::RectifiedSet(r) => r.enabled = false,
    }
    l
}

fn silent(mut l: HarmonicsLayer) -> HarmonicsLayer {
    *l.amount_mut().expect("a layer with an amount") = 0.0;
    l
}

fn noise(len: usize, seed: u64) -> Vec<f64> {
    let mut s = seed;
    (0..len)
        .map(|_| {
            s = s
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            ((s >> 11) as f64 / (1u64 << 53) as f64 * 2.0 - 1.0) * 0.9
        })
        .collect()
}

/// Held DC then release (tape remanence, the high-passes' charge), and DC
/// then a low full-scale tone.
fn held_dc(rate: f64) -> Vec<Vec<f64>> {
    let hold = (0.4 * rate) as usize;
    let gap = |s: f64| std::iter::repeat_n(0.0, (s * rate) as usize);
    let mut a = vec![1.0; hold];
    a.extend(gap(0.05));
    a.extend(std::iter::repeat_n(-1.0, 64));
    a.extend(gap(0.02));
    let mut b = vec![-1.0; hold];
    b.extend(std::iter::repeat_n(1.0, (0.01 * rate) as usize));
    b.extend(gap(0.05));
    let mut c = vec![0.5; hold];
    c.extend(sine(rate, 40.0, 1.0, 0.05));
    c.extend(gap(0.02));
    vec![a, b, c]
}

/// The series test chains: name, layers, the envelope times the signals
/// alternate at (sag attack, sag release, bias attack, bias release; s).
type TestChain = (&'static str, Vec<HarmonicsLayer>, (f64, f64, f64, f64));

#[cfg(feature = "qualification")]
fn chains() -> Vec<TestChain> {
    let fast = (1e-4, 1e-3, 1e-4, 5e-3);
    let slow = (0.02, 0.2, 0.03, 0.3);
    vec![
        (
            "chebyshev H2-H5 -20 dB -> tape_vintage",
            vec![hot_cheb(), preset_layer("tape_vintage")],
            slow,
        ),
        (
            "se_triode_high_mu -> tape_master",
            vec![
                preset_layer("se_triode_high_mu"),
                preset_layer("tape_master"),
            ],
            slow,
        ),
        (
            "tape_master -> tape_vintage",
            vec![preset_layer("tape_master"), preset_layer("tape_vintage")],
            slow,
        ),
        (
            "tilted sag/bias (fast) -> flux -> tape",
            vec![
                dynamic(
                    preset_cheb("pp_pentode_feedback"),
                    sag(6.0, 0.1, 1.0),
                    bias(0.25, 0.1, 5.0),
                ),
                preset_layer("output_transformer"),
                preset_layer("tape_studio"),
            ],
            fast,
        ),
        (
            "tilted sag/bias (slow) -> flux -> tape",
            vec![
                dynamic(
                    tilted_cheb(
                        preset_cheb("se_pentode"),
                        (60.0, 6.0),
                        (5_000.0, -6.0),
                        false,
                    ),
                    sag(3.0, 20.0, 200.0),
                    bias(-0.1, 30.0, 300.0),
                ),
                preset_layer("tape"),
                preset_layer("tape_vintage"),
            ],
            slow,
        ),
        (
            "five mixed: sag/bias, pentode, flux, tape, tilt",
            vec![
                dynamic(
                    preset_cheb("se_triode_high_mu"),
                    sag(3.0, 5.0, 50.0),
                    bias(0.1, 20.0, 200.0),
                ),
                preset_layer("pentode"),
                preset_layer("output_transformer"),
                preset_layer("tape_studio"),
                preset_layer("solid_state_feedback"),
            ],
            (0.005, 0.05, 0.02, 0.2),
        ),
        (
            "three strong curves",
            vec![hot_cheb(), every_order(), hot_cheb()],
            slow,
        ),
    ]
}

/// A config with one active layer builds the single-layer stage, and the
/// chain runtime with that one layer runs it bit for bit too.
#[test]
fn one_active_layer_is_the_single_layer_stage_bit_for_bit() {
    let cases = vec![
        vec![preset_layer("se_triode_high_mu")],
        vec![preset_layer("tape_vintage"), off(preset_layer("pentode"))],
        vec![
            silent(preset_layer("pentode")),
            dynamic(
                preset_cheb("pp_triode"),
                sag(3.0, 5.0, 50.0),
                bias(0.1, 20.0, 200.0),
            ),
            off(preset_layer("tape_master")),
        ],
        vec![off(hot_cheb()), preset_layer("output_transformer")],
        vec![
            preset_layer("pp_pentode_feedback"),
            silent(preset_layer("tape_master")),
        ],
    ];
    let mut input = noise(30_000, 7);
    input[100] = f64::NAN;
    input[200] = 1.3;
    input[201] = -1.7;
    input[300] = f64::INFINITY;
    for layers in cases {
        for rate in [44_100.0, 192_000.0] {
            let cfg = series(layers.clone());
            let mut a = Harmonics::try_analysis(&cfg, rate, 2).unwrap();
            assert!(!a.is_series());
            let one = Harmonics::series_layers(&cfg, rate, 2, false).unwrap();
            assert_eq!(one.len(), 1);
            let mut c = Harmonics::try_series(&cfg, rate, 2, one).unwrap();
            assert!(c.is_series());
            assert_eq!(a.peak_gain_db(), c.peak_gain_db());
            assert_eq!(a.small_signal_gain_db(), c.small_signal_gain_db());
            let mut out = Vec::new();
            for st in [&mut a, &mut c] {
                let (mut l, mut r) = (input.clone(), noise(30_000, 9));
                let mut i = 0;
                let mut blk = 1;
                while i < l.len() {
                    let e = (i + blk).min(l.len());
                    st.process(&mut [&mut l[i..e], &mut r[i..e]]);
                    i = e;
                    blk = blk % 1021 + 31;
                }
                out.push((l, r));
            }
            let bits = |v: &[f64]| v.iter().map(|x| x.to_bits()).collect::<Vec<_>>();
            for o in &out[1..] {
                assert_eq!(bits(&o.0), bits(&out[0].0), "{layers:?} at {rate}");
                assert_eq!(bits(&o.1), bits(&out[0].1), "{layers:?} at {rate}");
            }
        }
    }
}

#[test]
fn series_keeps_silence_non_finite_input_and_overs() {
    let cfg = series(vec![
        preset_layer("se_triode_high_mu"),
        preset_layer("tape_studio"),
        preset_layer("output_transformer"),
    ]);
    let st = Harmonics::try_analysis(&cfg, 96_000.0, 1).unwrap();
    // Silence stays exactly zero.
    let mut s = st.clone();
    let mut buf = vec![0.0; 10_000];
    s.process(&mut [&mut buf]);
    assert!(buf.iter().all(|&x| x == 0.0));
    // After music, the tail never goes subnormal between or after the
    // layers, and settles to exact zero.
    let mut s = st.clone();
    let mut buf = noise(20_000, 12);
    buf.extend(std::iter::repeat_n(0.0, 400_000));
    let mut x = buf.clone();
    for layer in &st.series {
        let mut layer = layer.clone();
        layer.process(&mut [&mut x]);
        assert!(!x.iter().any(|v| v.is_subnormal()));
    }
    s.process(&mut [&mut buf]);
    assert!(!buf.iter().any(|v| v.is_subnormal()));
    assert!(buf[buf.len() - 1_000..].iter().all(|&v| v == 0.0));
    // Non-finite samples are zeros.
    let src = noise(20_000, 11);
    let mut with_nan = src.clone();
    let mut with_zero = src.clone();
    for i in [10, 500, 501, 9_000] {
        with_nan[i] = [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, f64::NAN][i % 4];
        with_zero[i] = 0.0;
    }
    let (mut a, mut b) = (st.clone(), st.clone());
    a.process(&mut [&mut with_nan]);
    b.process(&mut [&mut with_zero]);
    assert!(with_nan.iter().all(|x| x.is_finite()));
    assert_eq!(
        with_nan.iter().map(|x| x.to_bits()).collect::<Vec<_>>(),
        with_zero.iter().map(|x| x.to_bits()).collect::<Vec<_>>()
    );
    // An over still comes out above the full-scale sample's output (the
    // tape layers' latency later).
    let lat = st.latency_frames();
    let out_at = |v: f64| {
        let mut s = st.clone();
        let mut buf = vec![0.0; 100 + lat];
        buf[50] = v;
        s.process(&mut [&mut buf]);
        buf[50 + lat]
    };
    assert!(
        out_at(1.5) > out_at(1.0) + 0.1,
        "{} {}",
        out_at(1.5),
        out_at(1.0)
    );
}

#[test]
fn series_magnetic_layers_drive_and_recover_past_full_scale() {
    let rate = 48_000.0;
    // The first layer's H2 pushes a legal full-scale source to 1.1 at
    // the positive peaks. The second layer gets the over internally.
    let prefix = HarmonicsLayer::Chebyshev(cheb(
        [Some(-26.0), None, None, None, None, None, None, None],
        [P; 8],
    ));
    let linked = crate::harmonics::fitted_system("set_amp");
    let linked_core = linked
        .layers
        .into_iter()
        .find(|l| matches!(l, HarmonicsLayer::Flux(_)))
        .unwrap();
    for (id, hz, device, output, continues) in [
        (
            "winding",
            25.0,
            preset_layer("interstage_transformer"),
            None,
            true,
        ),
        ("linked", 25.0, linked_core, linked.output_stage, false),
        ("tape", 1_000.0, preset_layer("tape_master"), None, true),
    ] {
        let mut cfg = series(vec![prefix.clone(), device.clone()]);
        cfg.dc_block = false;
        cfg.output_stage = output;
        let stage = Harmonics::try_analysis(&cfg, rate, 2).unwrap();
        cfg.layers = vec![device];
        let lone = Harmonics::try_analysis(&cfg, rate, 2).unwrap();
        let latency = stage.latency_frames();
        assert_eq!(latency, lone.latency_frames(), "{id}");
        let n = (rate * 0.1) as usize;
        for drive in [0.75, 1.0] {
            let mut left: Vec<_> = sine(rate, hz, drive, 0.1).collect();
            left.resize(2 * n, 0.0);
            let mut right: Vec<_> = left.iter().map(|x| -x).collect();
            let (mut old_l, mut old_r) = (left.clone(), right.clone());
            stage.series[0]
                .clone()
                .process(&mut [&mut old_l, &mut old_r]);
            assert_eq!(peak(&old_l) > 1.0, drive > 0.9);
            lone.clone().process_layers(&mut [&mut old_l, &mut old_r]);
            let mut running = stage.clone();
            running.process_layers(&mut [&mut left, &mut right]);
            let bound = peak_reach(&stage.peak_bounds(), 1.0);
            assert!(peak(&left).max(peak(&right)) <= bound, "{id}: {bound}");
            if drive < 1.0 || !continues {
                let exact =
                    |a: &[f64], b: &[f64]| a.iter().zip(b).all(|(a, b)| a.to_bits() == b.to_bits());
                assert!(exact(&left, &old_l), "{id}: left at drive {drive}");
                assert!(exact(&right, &old_r), "{id}: right at drive {drive}");
            } else {
                let difference = |start: usize, end: usize| {
                    left[start..end]
                        .iter()
                        .zip(&old_l[start..end])
                        .map(|(a, b)| (a - b).abs())
                        .fold(0.0, f64::max)
                };
                assert!(difference(latency, n + latency) > 1e-4, "{id}: burst");
                assert!(difference(n + latency, 2 * n) > 1e-6, "{id}: state tail");
            }
        }
    }
}

#[test]
fn fixed_winding_continuation_keeps_its_recovery_with_drive_follow() {
    let mut cfg = series(vec![
        HarmonicsLayer::Chebyshev(cheb(
            [Some(-20.0), None, None, None, None, None, None, None],
            [P; 8],
        )),
        preset_layer("interstage_transformer"),
        preset_layer("se_triode_high_mu"),
    ]);
    cfg.dc_block = false;
    cfg.volume_position = Some(VolumePosition { first_following: 2 });
    let rate = 48_000.0;
    let fixed = Harmonics::try_analysis(&cfg, rate, 1).unwrap();
    cfg.drive_follows_volume = Some(audivane_protocol::DriveFollow::new(-12.0));
    let mut followed = Harmonics::try_analysis(&cfg, rate, 1).unwrap();
    followed.set_master_volume_db(-35.0);
    assert!(followed.series[2].follow.is_some());
    assert_eq!(followed.series[1].bank.edge, fixed.series[1].bank.edge);
    assert!(followed.series[1].bank.edge > 0.0);
    let mut a: Vec<_> = sine(rate, 40.0, 1.0, 0.125).collect();
    let burst = a.len();
    a.resize(burst + 1_200, 0.0);
    a.extend(sine(rate, 40.0, 0.01, 0.1));
    fixed.series[0].clone().process(&mut [&mut a]);
    assert!(peak(&a[..burst]) > 1.0);
    let mut b = a.clone();
    let mut winding = fixed.series[1].clone();
    winding.process(&mut [&mut a[..burst]]);
    followed.series[1].process(&mut [&mut b[..burst]]);
    // The winding stays before the master even with stored flux and with
    // a moving drive in the stage after it.
    followed.set_master_volume_db(-4.0);
    winding.process(&mut [&mut a[burst..]]);
    followed.series[1].process(&mut [&mut b[burst..]]);
    assert_eq!(a, b, "the full winding burst and recovery must match");
}

#[test]
fn tape_series_dry_excess_keeps_the_existing_latency() {
    let prefix = HarmonicsLayer::Chebyshev(cheb(
        [Some(-20.0), None, None, None, None, None, None, None],
        [P; 8],
    ));
    let mut cfg = series(vec![prefix, preset_layer("tape_master")]);
    cfg.dc_block = false;
    let mut stage = Harmonics::try_analysis(&cfg, 48_000.0, 1).unwrap();
    let latency = stage.latency_frames();
    let mut tape = stage.series[1].clone();
    let mut input = vec![0.0; 256 + latency];
    input[13] = 1.0;
    let mut capped = input.clone();
    stage.series[0].clone().process(&mut [&mut capped]);
    let edge = 1.0 + tape.bank.edge;
    let excess = capped[13] - edge;
    assert!(latency > 0 && edge > 1.0 && excess > 0.05);
    capped[13] = edge;
    tape.process(&mut [&mut capped]);
    stage.process(&mut [&mut input]);
    capped[13 + latency] += excess;
    assert!(input.iter().zip(capped).all(|(a, b)| (a - b).abs() < 1e-12));
}

/// A Chebyshev layer with every order at -20 dB under ±24 dB shelves: a
/// peak gain near +20 dB.
fn strong_tilt() -> HarmonicsLayer {
    HarmonicsLayer::Chebyshev(tilted_cheb(
        cheb([Some(-20.0); 8], HARMONICS_DEFAULT_SIGNS),
        (20.0, 24.0),
        (200.0, 24.0),
        true,
    ))
}

/// The worst inputs of the first layer's joint tilt bound (both signs,
/// [`JointBound::worst_input`]) followed by a held extreme and a jump: the
/// first layer's output at its largest, then what follows it.
fn first_layer_worst(cfg: &HarmonicsAnalysisConfig, rate: f64) -> Vec<Vec<f64>> {
    let first = HarmonicsAnalysisConfig {
        layers: cfg.layers[..1].to_vec(),
        ..cfg.clone()
    };
    let (flat, filtered) = split_terms(&first, rate).unwrap();
    if filtered.is_empty() {
        return Vec::new();
    }
    let mut a = [0.0; LEN];
    a[2..].copy_from_slice(&flat);
    let total = amplitudes(&first).unwrap();
    let linear = 1.0
        + (3..LEN)
            .step_by(2)
            .map(|k| total[k - 2] * T_SLOPE_0[k])
            .sum::<f64>();
    let st = Harmonics::try_analysis(&first, rate, 1).unwrap();
    let hpf = (st.bank.hpf_b0, st.bank.hpf_a1);
    let terms = joint_terms(&a, &filtered, cfg.dc_block);
    let n = (0.5 * rate) as usize;
    [true, false]
        .into_iter()
        .map(|positive| {
            let mut v = JointBound::worst_input(&terms, hpf, linear, n, positive);
            let last = v[v.len() - 1];
            v.extend(std::iter::repeat_n(last, (0.01 * rate) as usize));
            v.extend(std::iter::repeat_n(-last.signum(), (0.01 * rate) as usize));
            v
        })
        .collect()
}

/// The bound battery: every chain (and a strongly tilted layer into tape)
/// within its certified bound at both rate extremes, on the adversarial
/// signals and the first layer's own worst inputs; each layer's output
/// within the range the stage hands on (module docs, "Series", "Bound").
#[test]
fn hostile_series_outputs_stay_within_the_bound() {
    assert_series_peak_bounds(hostile_series());
}

#[cfg(feature = "qualification")]
#[test]
fn qualification_series_output_stays_within_the_bound() {
    let mut all = chains();
    all.extend(hostile_series());
    assert_series_peak_bounds(all);
}

fn hostile_series() -> Vec<TestChain> {
    vec![
        (
            "strong tilt -> tape_vintage",
            vec![strong_tilt(), preset_layer("tape_vintage")],
            (0.02, 0.2, 0.03, 0.3),
        ),
        (
            "strong tilt -> hot curve -> flux",
            vec![
                strong_tilt(),
                hot_cheb(),
                preset_layer("output_transformer"),
            ],
            (0.02, 0.2, 0.03, 0.3),
        ),
    ]
}
fn assert_series_peak_bounds(all: Vec<TestChain>) {
    let mut report = Vec::new();
    for (name, layers, times) in all {
        let cfg = series(layers);
        for rate in [44_100.0, 768_000.0] {
            let st = Harmonics::try_analysis(&cfg, rate, 1).unwrap();
            assert!(st.is_series(), "{name}");
            let n = st.series.len();
            // The ranges each layer hands on.
            let bounds = st.peak_bounds();
            let ranges: Vec<f64> = (1..=n).map(|j| peak_reach(&bounds[..j], 1.0)).collect();
            let total = db_to_lin(st.peak_gain_db());
            assert!(
                (ranges[n - 1] / total - 1.0).abs() < 1e-12,
                "{name}: {ranges:?}"
            );
            let mut signals = with_sign_flips(rate, times);
            signals.extend(held_dc(rate));
            signals.extend(first_layer_worst(&cfg, rate));
            let mut worst: f64 = 0.0;
            let mut worst_layer = vec![0.0_f64; n];
            for (i, v) in signals.into_iter().enumerate() {
                let mut x = v.clone();
                for (j, layer) in st.series.iter().enumerate() {
                    let mut layer = layer.clone();
                    run(&mut layer, &mut x);
                    let p = peak(&x);
                    assert!(
                        p <= ranges[j],
                        "{name} at {rate}: layer {j} on signal {i}: {p} > {}",
                        ranges[j]
                    );
                    worst_layer[j] = worst_layer[j].max(p);
                }
                // The stage runs its layers in order, unscaled: its output
                // is the last layer's (checked on the first signal).
                if i == 0 {
                    let mut y = v;
                    let mut whole = st.clone();
                    run(&mut whole, &mut y);
                    assert_eq!(
                        y.iter().map(|s| s.to_bits()).collect::<Vec<_>>(),
                        x.iter().map(|s| s.to_bits()).collect::<Vec<_>>(),
                        "{name}: the stage runs its layers in order, unscaled"
                    );
                }
                let p = peak(&x);
                assert!(
                    p <= total,
                    "{name} at {rate}: signal {i} peak {p} > {total}"
                );
                worst = worst.max(p);
            }
            let layers: Vec<String> = worst_layer.iter().map(|p| format!("{p:.3}")).collect();
            report.push(format!(
                "{name} @ {rate}: peak gain {:+.2} dB; worst peak \
                 {worst:.4} ({:.2} dB under the bound); per layer [{}]",
                st.peak_gain_db(),
                lin_to_db(total / worst),
                layers.join(", ")
            ));
        }
    }
    eprintln!("{}", report.join("\n"));
}
