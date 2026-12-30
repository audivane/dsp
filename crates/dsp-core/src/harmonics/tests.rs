//! Unit tests of the harmonics stage.

#[cfg(feature = "qualification")]
mod clipping_sweep;
mod dynamic;
mod feedback_recovery;
#[cfg(feature = "qualification")]
mod music_corpus;
mod readout_sim;
mod series;

use super::*;
use audivane_protocol::{FluxLayer, HARMONICS_DEFAULT_SIGNS, HarmonicSign, HysteresisLayer};
use rustfft::FftPlanner;

const P: HarmonicSign = HarmonicSign::Positive;
const N: HarmonicSign = HarmonicSign::Negative;

/// The stage's certified peak bound for inputs within full scale
/// (linear): what its output may reach, nothing cutting it.
fn bound(cfg: &HarmonicsAnalysisConfig, rate: f64) -> f64 {
    db_to_lin(
        Harmonics::try_analysis(cfg, rate, 1)
            .unwrap()
            .peak_gain_db(),
    )
}

fn cheb(levels: [Option<f64>; 8], signs: [HarmonicSign; 8]) -> ChebyshevLayer {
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

fn stage_of(layers: Vec<HarmonicsLayer>) -> HarmonicsAnalysisConfig {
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

/// One Chebyshev layer with levels `[h2, …, h9]`.
fn orders(levels: [Option<f64>; 8], signs: [HarmonicSign; 8]) -> HarmonicsAnalysisConfig {
    stage_of(vec![HarmonicsLayer::Chebyshev(cheb(levels, signs))])
}

fn preset(id: &str) -> HarmonicsAnalysisConfig {
    HarmonicsAnalysisConfig::from_preset(id).unwrap()
}

fn flux(
    corner_hz: f64,
    max_boost_db: f64,
    target_h3_db: f64,
    calibration_hz: f64,
) -> HarmonicsLayer {
    HarmonicsLayer::Flux(FluxLayer {
        calibration_thd: false,
        calibration_level_db: 0.0,
        transformer: None,
        enabled: true,
        preset: None,
        corner_hz,
        max_boost_db,
        target_h3_db,
        calibration_hz,
        follow_output: None,
    })
}

fn hyst(
    saturation: f64,
    width: f64,
    amount: f64,
    target_h3_db: f64,
    calibration_hz: f64,
) -> HarmonicsLayer {
    HarmonicsLayer::Hysteresis(HysteresisLayer {
        enabled: true,
        preset: None,
        saturation,
        width,
        amount,
        target_h3_db,
        calibration_hz,
        bass_eq: None,
        asymmetry: None,
        machine: None,
    })
}

fn custom(h2: f64, h3: f64, h4: Option<f64>, h5: Option<f64>) -> HarmonicsAnalysisConfig {
    orders(
        [Some(h2), Some(h3), h4, h5, None, None, None, None],
        HARMONICS_DEFAULT_SIGNS,
    )
}

/// Every order at `db`, with `signs`.
fn all(db: f64, signs: [HarmonicSign; 8]) -> HarmonicsAnalysisConfig {
    orders([Some(db); 8], signs)
}

struct Measured {
    /// `[DC, H1..H9]` linear amplitudes (absolute).
    amp: [f64; 10],
    /// The same, signed (cosine phase: the real part of each bin).
    re: [f64; 10],
    peak: f64,
}

impl Measured {}

/// Coherent ~1 kHz sine at `amp` peak, measured after 0.5 s of settling.
fn measure(cfg: &HarmonicsAnalysisConfig, rate: f64, amp: f64) -> Measured {
    let mut stage = Harmonics::try_analysis(cfg, rate, 1).unwrap();
    let settle = (rate * 0.5) as usize;
    let n = 1 << 14;
    let bin = ((1000.0 * n as f64) / rate).round() as usize;
    let f = bin as f64 * rate / n as f64;
    let mut buf: Vec<f64> = (0..settle + n)
        .map(|i| amp * (2.0 * PI * f * (i as f64 - settle as f64) / rate).cos())
        .collect();
    // Odd block sizes.
    let mut i = 0;
    let mut b = 1;
    while i < buf.len() {
        let e = (i + b).min(buf.len());
        stage.process(&mut [&mut buf[i..e]]);
        i = e;
        b = b % 1021 + 31;
    }
    let tail = &buf[settle..];
    let peak = tail.iter().fold(0.0_f64, |m, x| m.max(x.abs()));
    let mut spec: Vec<crate::Complex64> = tail
        .iter()
        .map(|&s| crate::Complex64::new(s, 0.0))
        .collect();
    FftPlanner::new().plan_fft_forward(n).process(&mut spec);
    let mut amp_out = [0.0; 10];
    let mut re_out = [0.0; 10];
    // The input is a cosine at the window's start, so the real part of
    // each bin carries the harmonic's sign.
    amp_out[0] = spec[0].re.abs() / n as f64;
    re_out[0] = spec[0].re / n as f64;
    for k in 1..10 {
        amp_out[k] = 2.0 * spec[bin * k].norm() / n as f64;
        re_out[k] = 2.0 * spec[bin * k].re / n as f64;
    }
    Measured {
        amp: amp_out,
        re: re_out,
        peak,
    }
}

#[test]
fn spectra_follow_the_closed_form_with_signs_up_to_h9() {
    let rate = 192_000.0;
    let cases = [
        custom(-30.0, -40.0, Some(-50.0), Some(-60.0)),
        custom(-26.0, -24.0, Some(-22.0), Some(-20.0)),
        orders(
            [-30.0, -35.0, -40.0, -45.0, -24.0, -22.0, -26.0, -20.0].map(Some),
            [P, N, N, P, N, P, P, N],
        ),
        orders(
            [
                Some(-40.0),
                Some(-30.0),
                None,
                Some(-50.0),
                Some(-20.0),
                None,
                Some(-60.0),
                Some(-25.0),
            ],
            [N, P, P, N, P, P, N, P],
        ),
        all(-20.0, [N; 8]),
    ];
    for cfg in cases {
        let stage = Harmonics::try_analysis(&cfg, rate, 1).unwrap();
        for level_db in [0.0, -6.0, -20.0] {
            let a = db_to_lin(level_db);
            let m = measure(&cfg, rate, a);
            let want = harmonic_amplitudes(stage.amplitudes(), a);
            for k in 1..10 {
                // The 5 Hz DC blocker changes 2-9 kHz by < 1e-5 relative
                // (gain and the real part of a ~1 mrad phase).
                let tol = 1e-5 * want[1].abs() + 1e-12;
                let err = (m.amp[k] - want[k].abs()).abs();
                assert!(
                    err < tol,
                    "{cfg:?} {level_db} dBFS H{k}: {} vs {}",
                    m.amp[k],
                    want[k].abs()
                );
                let err = (m.re[k] - want[k]).abs();
                assert!(
                    err < tol,
                    "{cfg:?} {level_db} dBFS H{k} signed: {} vs {}",
                    m.re[k],
                    want[k]
                );
            }
            assert!(m.amp[0] < 1e-6, "DC {}", m.amp[0]);
        }
    }
}

#[test]
fn closed_form_is_exact_at_full_scale_and_signed() {
    let a = [0.01, -0.02, 0.03, -0.04, 0.05, -0.06, 0.07, -0.08];
    let h = harmonic_amplitudes(a, 1.0);
    assert!((h[1] - 1.0).abs() < 1e-13, "H1 {}", h[1]);
    for (i, ak) in a.iter().enumerate() {
        assert!((h[i + 2] - ak).abs() < 1e-13, "H{} {}", i + 2, h[i + 2]);
    }
    // DC of x + Σ a_k (T_k − T_k(0)) is −Σ_even a_k T_k(0).
    // T_2(0) = T_6(0) = −1, T_4(0) = T_8(0) = 1.
    let dc = 0.01 - 0.03 + 0.05 - 0.07;
    assert!((h[0] - dc).abs() < 1e-13, "DC {}", h[0]);
    // The top order scales as A^k: H9 = a9 A⁹ at any level.
    let h = harmonic_amplitudes([0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.1], 0.01);
    assert!((h[9] - 1e-19).abs() < 1e-30, "{}", h[9]);
}

/// Settles on `from`, then steps to `to`; returns the peak of the step.
fn step_peak(cfg: &HarmonicsAnalysisConfig, rate: f64, from: f64, to: f64) -> f64 {
    let mut st = Harmonics::try_analysis(cfg, rate, 1).unwrap();
    let mut buf = vec![from; rate as usize];
    buf.extend(std::iter::repeat_n(to, 64));
    st.process(&mut [&mut buf]);
    buf.iter().fold(0.0_f64, |m, x| m.max(x.abs()))
}

/// Grid arg-extrema of the even part `e` and of `o + b0 e` (b0 ≈ 1),
/// the worst settle-then-step pair for the DC-blocked bound.
fn worst_steps(cfg: &HarmonicsAnalysisConfig) -> Vec<(f64, f64)> {
    let st = Harmonics::try_analysis(cfg, 192_000.0, 1).unwrap();
    let a = st.amplitudes();
    let shaped = |x: f64, even: bool| -> f64 {
        let t = chebyshev_power_forms();
        let mut y = if even { 0.0 } else { x };
        for (i, ak) in a.iter().enumerate() {
            let k = i + 2;
            if (k % 2 == 0) == even || !even {
                y += ak * (eval(&t[k], x) - T_AT_0[k]);
            }
        }
        y
    };
    let xs: Vec<f64> = (0..=4096).map(|i| -1.0 + i as f64 / 2048.0).collect();
    let arg = |f: &dyn Fn(f64) -> f64, max: bool| -> f64 {
        *xs.iter()
            .max_by(|&&p, &&q| {
                let (fp, fq) = (f(p), f(q));
                if max {
                    fp.total_cmp(&fq)
                } else {
                    fq.total_cmp(&fp)
                }
            })
            .unwrap()
    };
    let e = |x: f64| shaped(x, true);
    let total = |x: f64| shaped(x, false);
    let (e_min, e_max) = (arg(&e, false), arg(&e, true));
    let (t_min, t_max) = (arg(&total, false), arg(&total, true));
    vec![(e_min, t_max), (e_max, t_min)]
}

#[test]
fn output_stays_within_the_bound_for_worst_case_inputs() {
    let rate = 192_000.0;
    let cases = [
        custom(-120.0, -120.0, Some(-20.0), None),
        custom(-20.0, -20.0, Some(-20.0), Some(-20.0)),
        custom(-20.0, -120.0, None, None),
        preset("pentode"),
        all(-20.0, HARMONICS_DEFAULT_SIGNS),
        all(-20.0, [P; 8]),
        all(-20.0, [N; 8]),
        all(-20.0, [P, N, N, P, N, P, P, N]),
        orders(
            [
                Some(-120.0),
                Some(-120.0),
                None,
                None,
                Some(-20.0),
                None,
                Some(-20.0),
                None,
            ],
            [P, P, P, P, N, P, P, P],
        ),
        orders(
            [
                Some(-120.0),
                Some(-120.0),
                None,
                None,
                None,
                Some(-20.0),
                None,
                Some(-20.0),
            ],
            [P, P, P, P, P, N, P, P],
        ),
    ];
    for cfg in cases {
        for dc_block in [true, false] {
            let cfg = HarmonicsAnalysisConfig {
                dc_block,
                ..cfg.clone()
            };
            let b = bound(&cfg, rate);
            let m = measure(&cfg, rate, 1.0);
            assert!(m.peak <= b, "{cfg:?}: sine peak {} > {b}", m.peak);
            let mut steps = vec![
                (1.0, -1.0),
                (-1.0, 1.0),
                (0.5f64.sqrt(), 1.0),
                (0.5f64.sqrt(), -1.0),
                (0.0, 1.0),
            ];
            steps.extend(worst_steps(&cfg));
            for (from, to) in steps {
                let peak = step_peak(&cfg, rate, from, to);
                assert!(peak <= b, "{cfg:?}: step {from}->{to} peak {peak} > {b}");
            }
        }
    }
}

#[test]
fn certified_range_contains_the_true_extrema() {
    let t = chebyshev_power_forms();
    // T4 - 1 has its minimum -2 at x² = 1/2, between grid points.
    let c = add(&t[4], &t[0], -1.0);
    let (lo, hi) = certified_range(&c);
    assert!(lo <= -2.0 && lo > -2.0 - 1e-5, "{lo}");
    assert!((0.0..1e-5).contains(&hi), "{hi}");
    // T8 - 1 and T9: extrema at cos(jπ/k), mostly off the grid. The
    // margin uses the power-form |f''| bound (as for H2-H5), about
    // 1.6e-3 for a bare T9, so 1.6e-4 at the -20 dB maximum.
    let c = add(&t[8], &t[0], -1.0);
    let (lo, hi) = certified_range(&c);
    assert!(lo <= -2.0 && lo > -2.0 - 2e-3, "{lo}");
    assert!((0.0..2e-3).contains(&hi), "{hi}");
    let (lo, hi) = certified_range(&t[9]);
    assert!(lo <= -1.0 && lo > -1.0 - 2e-3, "{lo}");
    assert!((1.0..1.0 + 2e-3).contains(&hi), "{hi}");
}

#[test]
fn non_finite_input_does_not_poison_state() {
    for cfg in [
        custom(-30.0, -40.0, Some(-50.0), None),
        all(-30.0, [P, N, N, P, N, P, P, N]),
    ] {
        let mut st = Harmonics::try_analysis(&cfg, 48_000.0, 1).unwrap();
        let mut fresh = st.clone();
        let mut a: Vec<f64> = (0..512).map(|i| (i as f64 * 0.05).sin() * 0.8).collect();
        let mut b = a.clone();
        a[7] = f64::NAN;
        a[9] = f64::NEG_INFINITY;
        a[11] = f64::INFINITY;
        b[7] = 0.0;
        b[9] = 0.0;
        b[11] = 0.0;
        st.process(&mut [&mut a]);
        fresh.process(&mut [&mut b]);
        assert!(a.iter().all(|x| x.is_finite()));
        assert_eq!(a, b);
    }
}

#[test]
fn silence_outputs_exact_zero() {
    for cfg in [HarmonicsAnalysisConfig::default(), all(-20.0, [N; 8])] {
        let mut stage = Harmonics::try_analysis(&cfg, 192_000.0, 2).unwrap();
        let mut l = vec![0.0; 256];
        let mut r = vec![0.0; 256];
        stage.process(&mut [&mut l, &mut r]);
        assert!(l.iter().all(|&x| x == 0.0));
        assert!(r.iter().all(|&x| x == 0.0));
    }
}

#[test]
fn combined_bound_holds_with_hysteresis_layers() {
    assert_combined_hysteresis_bound(false);
}

fn assert_combined_hysteresis_bound(full_matrix: bool) {
    let hot_cheb = HarmonicsLayer::Chebyshev(cheb(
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
    ));
    let cases = [
        // Single heavy hysteresis layer
        stage_of(vec![hyst(0.1, 0.5, 1.0, -15.0, 1_000.0)]),
        // Chebyshev + hysteresis
        stage_of(vec![hot_cheb.clone(), hyst(0.2, 0.5, 1.0, -18.0, 1_000.0)]),
        // Flux + hysteresis
        stage_of(vec![
            flux(100.0, 18.0, -18.0, 20.0),
            hyst(0.15, 0.45, 1.0, -20.0, 1_000.0),
        ]),
        // All three kinds together
        stage_of(vec![
            hot_cheb.clone(),
            flux(400.0, 12.0, -20.0, 100.0),
            hyst(0.1, 0.5, 1.0, -18.0, 1_000.0),
        ]),
        // Two stacked hysteresis layers (exercises greedy theta split)
        stage_of(vec![
            hyst(0.1, 0.5, 1.0, -18.0, 1_000.0),
            hyst(0.5, 0.4, 1.0, -20.0, 400.0),
        ]),
        // Three stacked hysteresis layers with dc_block off for Chebyshev
        HarmonicsAnalysisConfig {
            output_stage: None,
            system: None,
            enabled: true,
            layers: vec![
                hot_cheb,
                hyst(0.0, 1.0, 1.0, -20.0, 1_000.0),
                hyst(1.0, 0.25, 0.6, -24.0, 1_000.0),
            ],
            dc_block: false,
            drive_follows_volume: None,
            volume_position: None,
        },
    ];

    for rate in [44_100.0, 768_000.0] {
        // Keep sample counts reasonable at 768 kHz while still covering
        // full low-frequency periods and HPF time constants.
        let n_short = if rate > 100_000.0 { 65_536 } else { 24_000 };
        for (index, cfg) in cases.iter().enumerate() {
            // Retain the mixed curve/flux/tape path and the stacked tape
            // path with the Chebyshev DC blocker disabled.
            if !full_matrix && !matches!(index, 3 | 5) {
                continue;
            }
            let mut st = Harmonics::try_analysis(cfg, rate, 1).unwrap();
            let b = db_to_lin(st.peak_gain_db());

            // 1. Full-scale squares (slow and fast)
            let bass_half = (rate / 40.0).round() as usize;
            let squares: &[usize] = if full_matrix {
                &[1, 4, 64, bass_half]
            } else {
                &[bass_half]
            };
            for &half in squares {
                st.reset();
                let mut buf: Vec<f64> = (0..n_short)
                    .map(|i| {
                        if (i / half).is_multiple_of(2) {
                            1.0
                        } else {
                            -1.0
                        }
                    })
                    .collect();
                st.process(&mut [&mut buf]);
                let peak = buf.iter().fold(0.0_f64, |m, x| m.max(x.abs()));
                assert!(
                    peak <= b && buf.iter().all(|x| x.is_finite()),
                    "rate={rate} square half={half}: peak={peak} > {b}"
                );
            }

            // 2. Full-scale steps after holding opposite rails
            let steps: &[(f64, f64)] = if full_matrix {
                &[(1.0, -1.0), (-1.0, 1.0), (0.0, 1.0), (0.7, -1.0)]
            } else {
                &[(1.0, -1.0)]
            };
            for &(from, to) in steps {
                st.reset();
                let mut buf = vec![from; n_short / 2];
                buf.extend(std::iter::repeat_n(to, n_short / 2));
                st.process(&mut [&mut buf]);
                let peak = buf.iter().fold(0.0_f64, |m, x| m.max(x.abs()));
                assert!(
                    peak <= b && buf.iter().all(|x| x.is_finite()),
                    "rate={rate} step {from}->{to}: peak={peak} > {b}"
                );
            }

            // 3. Asymmetric ratchets (pumps magnetic remanence + HPF state).
            // Sines stay further under the bound than these worst inputs.
            st.reset();
            let mut ratchet = Vec::with_capacity(n_short);
            for i in 0..n_short {
                let phase = i % 256;
                let x = if phase < 200 {
                    // Ramp up slowly to +1, then slam to -1 and bounce
                    -0.2 + 1.2 * (phase as f64 / 199.0)
                } else if phase % 2 == 0 {
                    -1.0
                } else {
                    1.0
                };
                ratchet.push(x.clamp(-1.0, 1.0));
            }
            st.process(&mut [&mut ratchet]);
            let peak = ratchet.iter().fold(0.0_f64, |m, x| m.max(x.abs()));
            assert!(
                peak <= b && ratchet.iter().all(|x| x.is_finite()),
                "rate={rate} ratchet: peak={peak} > {b}"
            );
        }
    }
}

use audivane_protocol::{HarmonicsTilt, OrderTilt, TiltShelf};

fn shelf(hz: f64, db: f64) -> TiltShelf {
    TiltShelf::new(hz, db)
}

fn tilt(low: (f64, f64), high: (f64, f64), low_even: bool) -> HarmonicsTilt {
    HarmonicsTilt {
        low: shelf(low.0, low.1),
        high: shelf(high.0, high.1),
        low_even,
        ..HarmonicsTilt::default()
    }
}

/// One Chebyshev layer with `levels` (default signs) and tilt `t`.
fn tilted(levels: [Option<f64>; 8], t: HarmonicsTilt) -> HarmonicsAnalysisConfig {
    let mut l = cheb(levels, HARMONICS_DEFAULT_SIGNS);
    l.tilt = Some(Box::new(t));
    stage_of(vec![HarmonicsLayer::Chebyshev(l)])
}

const FIVE: [Option<f64>; 8] = [
    Some(-30.0),
    Some(-40.0),
    Some(-50.0),
    Some(-60.0),
    Some(-70.0),
    None,
    None,
    None,
];

/// [`tilt`] with both shelves at `slope` dB/oct.
fn steep(low: (f64, f64), high: (f64, f64), low_even: bool, slope: u8) -> HarmonicsTilt {
    let mut t = tilt(low, high, low_even);
    t.low.slope = Some(slope);
    t.high.slope = Some(slope);
    t
}

/// The strong-tilt cases of the joint bound's tests: every order at
/// -20 dB (default and alternating signs) under ±24 dB shelves, and a
/// per-order override.
fn strong_tilts() -> Vec<HarmonicsAnalysisConfig> {
    let hot = [Some(-20.0); 8];
    let mut overridden = tilt((50.0, 24.0), (500.0, 24.0), true);
    overridden.orders[1] = Some(OrderTilt {
        low: shelf(20.0, 24.0),
        high: shelf(200.0, -24.0),
    });
    let mut out = vec![tilted(hot, overridden)];
    for t in [
        tilt((20.0, 24.0), (200.0, 24.0), true),
        tilt((2_000.0, -24.0), (20_000.0, -24.0), true),
        tilt((2_000.0, 24.0), (20_000.0, 24.0), false),
        tilt((100.0, 24.0), (1_000.0, 24.0), true),
        steep((100.0, -24.0), (1_000.0, 24.0), true, 24),
        steep((300.0, 24.0), (3_000.0, -24.0), false, 6),
    ] {
        out.push(tilted(hot, t.clone()));
        let mut l = cheb(hot, [P, N, N, P, P, N, N, P]);
        l.tilt = Some(Box::new(t));
        out.push(stage_of(vec![HarmonicsLayer::Chebyshev(l)]));
    }
    // Few orders, one dominant: the joint bound is the per-term one.
    out.push(tilted(
        [None, Some(-20.0), None, Some(-26.0), None, None, None, None],
        tilt((100.0, 24.0), (1_000.0, 24.0), false),
    ));
    out
}

#[test]
fn the_joint_tilt_bound_is_reached_by_its_worst_input_and_never_exceeded() {
    // The worst input of the joint bound (each lag at its own maximum
    // of F_m, from rest) drives the real stage to its peak at the last
    // sample: within full scale, and within the grid margin and the
    // tail of it wherever the joint bound sets the trim.
    for rate in [44_100.0, 96_000.0] {
        for cfg in strong_tilts() {
            for dc_block in [true, false] {
                let cfg = HarmonicsAnalysisConfig {
                    dc_block,
                    ..cfg.clone()
                };
                let mut st = Harmonics::try_analysis(&cfg, rate, 1).unwrap();
                let (flat, filtered) = split_terms(&cfg, rate).unwrap();
                let mut a = [0.0; LEN];
                a[2..].copy_from_slice(&flat);
                let total = amplitudes(&cfg).unwrap();
                let linear = 1.0
                    + (3..LEN)
                        .step_by(2)
                        .map(|k| total[k - 2] * T_SLOPE_0[k])
                        .sum::<f64>();
                let (b0, a1) = (st.bank.hpf_b0, st.bank.hpf_a1);
                let terms = joint_terms(&a, &filtered, dc_block);
                let joint = JointBound::new(&terms, (b0, a1)).bound(linear);
                let own: f64 = filtered
                    .iter()
                    .map(|(k, f, w)| w.abs() * tilt_term_bound(*k, f, dc_block, b0))
                    .sum();
                let per_term = chebyshev_bound(&a, linear, dc_block, b0) + own;
                assert!(
                    joint <= per_term * (1.0 + 1e-6),
                    "{cfg:?}: {joint} > {per_term}"
                );
                let n = (0.75 * rate) as usize;
                let mut reached = 0.0_f64;
                for positive in [true, false] {
                    let mut v = JointBound::worst_input(&terms, (b0, a1), linear, n, positive);
                    st.reset();
                    st.process(&mut [&mut v]);
                    let peak = peak_of(&v);
                    let b = db_to_lin(st.peak_gain_db());
                    assert!(peak <= b, "{rate} {cfg:?}: {peak} > {b}");
                    reached = reached.max(v[v.len() - 1].abs());
                }
                eprintln!(
                    "{rate} dc {dc_block}: bound {:7.2} dB (per-term {:7.2}), worst input reaches {reached:.5}",
                    st.peak_gain_db(),
                    lin_to_db(per_term)
                );
                if joint > 1.0 {
                    assert!(
                        reached > 0.995 * joint,
                        "{rate} {cfg:?}: {reached} of {joint}"
                    );
                }
            }
        }
    }
}

/// Largest `|x|` of `v`.
fn peak_of(v: &[f64]) -> f64 {
    v.iter().fold(0.0, |m, x| m.max(x.abs()))
}

#[test]
fn dc_blocker_state_flushes_below_2_pow_minus_100() {
    for cfg in [
        custom(-30.0, -40.0, Some(-50.0), None),
        tilted(FIVE, tilt((100.0, 12.0), (2_000.0, 12.0), true)),
    ] {
        let mut st = Harmonics::try_analysis(&cfg, 48_000.0, 1).unwrap();
        let mut v = vec![0.9; 4096];
        // 5 Hz at 48 kHz: 2^-100 is reached after about 100 s of silence.
        v.extend(std::iter::repeat_n(0.0, 48_000 * 120));
        // In blocks, as the chain runs it (the tilt filters flush once
        // per block).
        for b in v.chunks_mut(1024) {
            st.process(&mut [b]);
        }
        assert_eq!(st.bank.dc_state[0], 0.0);
        assert_eq!(*v.last().unwrap(), 0.0);
    }
}

mod feedback_release {
    use super::*;
    use crate::chain::workers::LanePool;
    use std::f64::consts::{PI, TAU};
    use std::sync::Arc;
    use std::time::Duration;

    const BLOCK: usize = 128;
    // The overload budget can leave about 1.1e-4 FS of numerical settling
    // after 400 ms even after skips and misses end. Use 500 ms for the
    // 1e-4 FS null. The continuity test checks the release transition.
    const SETTLE_MS: usize = 500;

    fn ramp(progress: f64) -> f64 {
        0.5 - 0.5 * (PI * progress.clamp(0.0, 1.0)).cos()
    }

    fn stage(rate: usize, channels: usize, pool: Option<&Arc<LanePool>>) -> Harmonics {
        let cfg = crate::harmonics::calibration::class_ab_as_tuned();
        let mut stage = Harmonics::try_new(&cfg, rate as f64, channels).unwrap();
        if let Some(pool) = pool {
            stage.attach_feedback_workers(pool, BLOCK);
        }
        stage.set_master_volume_db(0.0);
        stage
    }

    #[test]
    fn each_callback_starts_with_an_empty_borrowing_ledger() {
        fn circuit(stage: &mut Harmonics) -> Option<&mut crate::harmonics::circuit::CircuitStage> {
            if stage.circuit.is_some() {
                return stage.circuit.as_deref_mut();
            }
            stage.series.iter_mut().find_map(circuit)
        }
        for channels in [1, 2] {
            let mut stage = stage(48_000, channels, None);
            let peak = 10_f64.powf(3.0 / 20.0);
            let mut audio: Vec<Vec<f64>> = (0..channels)
                .map(|c| {
                    (0..BLOCK)
                        .map(|i| {
                            peak * (TAU * (i * 10_000 % 48_000) as f64 / 48_000.0 + c as f64).sin()
                        })
                        .collect()
                })
                .collect();
            let mut blocks: Vec<&mut [f64]> = audio.iter_mut().map(Vec::as_mut_slice).collect();
            stage.process(&mut blocks);
            let circuit = circuit(&mut stage).expect("class AB circuit");
            let saved = circuit.feedback_borrow_ledgers();
            assert!(
                saved.iter().any(|&spare| spare > 0),
                "{channels}ch: {saved:?}"
            );
            let mut empty: Vec<&mut [f64]> = (0..channels).map(|_| &mut [][..]).collect();
            circuit.process(&mut empty);
            assert!(
                circuit
                    .feedback_borrow_ledgers()
                    .iter()
                    .all(|&spare| spare == 0)
            );
        }
    }

    /// The tests assert no misses or skips, so the exchange waits for the
    /// worker's real reply instead of the callback's deadline (in workspace
    /// runs, where the daemon's dev-dependency enables `test-worker-sync`; a
    /// crate-only run needs `--features test-worker-sync` for the same).
    fn pool() -> Arc<LanePool> {
        let pool = LanePool::spawn(1, |_| ()).unwrap();
        assert!(pool.wait_started(Duration::from_secs(1)));
        #[cfg(feature = "test-worker-sync")]
        pool.synchronize_test_workers();
        pool
    }

    fn settled_feedback_tail(
        rate: usize,
        frequency: usize,
        tail_gain: f64,
        pool: Option<&Arc<LanePool>>,
        channels: usize,
        observe: usize,
    ) -> f64 {
        let settle = ((100 + SETTLE_MS) * rate / 1000).div_ceil(BLOCK) * BLOCK;
        let mut amp = stage(rate, channels, pool);
        let render = |amp: &mut Harmonics, burst: bool| {
            amp.reset();
            let end = settle + observe;
            let signal = |i: usize, phase: f64| {
                let t = i as f64 / rate as f64;
                let mix = if burst {
                    1.0 - ramp((t - 0.090) / 0.010)
                } else {
                    0.0
                };
                let drive = tail_gain + (10_f64.powf(0.6) - tail_gain) * mix;
                let carrier = (TAU * ((i * frequency) % rate) as f64 / rate as f64 + phase).cos();
                drive * carrier * ramp(t / 0.035)
            };
            let mut left: Vec<_> = (0..end).map(|i| signal(i, 0.0)).collect();
            let mut right: Vec<_> = (0..end).map(|i| signal(i, PI / 2.0)).collect();
            let circuit = |amp: &Harmonics| amp.last_circuit().unwrap().solve_stats();
            let mut before = circuit(amp);
            for (block, (l, r)) in left
                .chunks_mut(BLOCK)
                .zip(right.chunks_mut(BLOCK))
                .enumerate()
            {
                if block * BLOCK >= settle {
                    assert!(
                        !amp.last_circuit().unwrap().feedback_overload_rendering(),
                        "{rate} Hz, {frequency} Hz, gain={tail_gain}, worker={}, burst={burst}: inline guard did not release",
                        pool.is_some()
                    );
                }
                if channels == 1 {
                    amp.process(&mut [l]);
                } else {
                    amp.process(&mut [l, r]);
                }
                if (block + 1) * BLOCK == settle {
                    before = circuit(amp);
                }
            }
            let after = circuit(amp);
            assert_eq!(
                (after.skipped - before.skipped, after.failed - before.failed),
                (0, 0),
                "{rate} Hz, {frequency} Hz, gain={tail_gain}, worker={}, burst={burst}",
                pool.is_some()
            );
            [left, right]
        };
        let control = render(&mut amp, false);
        let released = render(&mut amp, true);
        let error = control
            .iter()
            .zip(released)
            .take(channels)
            .flat_map(|(a, b)| b.into_iter().zip(a).skip(settle))
            .map(|(a, b)| (a - b).abs())
            .fold(0.0, f64::max);
        assert!(
            error <= 0.0001,
            "{rate} Hz, {frequency} Hz, gain={tail_gain}, worker={}: peak error {error}",
            pool.is_some()
        );
        error
    }

    /// Mono and stereo, inline and on a channel worker, at each rate
    /// family: the release returns to the uninterrupted render's tail.
    #[test]
    fn feedback_returns_to_the_steady_tail_after_overload() {
        let pool = pool();
        for (rate, channels, worker) in [
            (44_100, 1, None),
            (96_000, 2, Some(&pool)),
            (192_000, 2, None),
        ] {
            settled_feedback_tail(rate, 4000, 0.85, worker, channels, 4096);
        }
    }
}
