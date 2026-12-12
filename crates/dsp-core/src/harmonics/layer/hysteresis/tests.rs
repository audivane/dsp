mod machine;
mod support;
mod tape;

use self::support::Lone;
use super::*;

#[cfg(feature = "qualification")]
const ALL_RATES: [f64; 6] = [
    44_100.0, 48_000.0, 96_000.0, 192_000.0, 384_000.0, 768_000.0,
];

struct Measured {
    /// `[DC, H1, H2, H3, H4, H5]` linear amplitudes.
    amp: [f64; 6],
    /// The largest magnitude after the settling time.
    peak: f64,
}

impl Measured {
    fn dbc(&self, k: usize) -> f64 {
        lin_to_db(self.amp[k] / self.amp[1])
    }
}

/// Worst-case inputs at a low and a high rate for every kind of curve:
/// nothing scales the output, and it stays within the stage's bound.
/// One thread per rate and config.
#[test]
fn output_stays_within_full_scale_for_worst_case_inputs() {
    let configs = [
        HysteresisConfig {
            saturation: 0.5,
            width: 0.0,
            amount: 1.0,
            target_h3_db: -20.0,
            ..Default::default()
        },
        HysteresisConfig {
            saturation: 0.0,
            width: 0.5,
            amount: 1.0,
            target_h3_db: -25.0,
            ..Default::default()
        },
        HysteresisConfig {
            saturation: 0.5,
            width: 0.5,
            amount: 1.0,
            target_h3_db: -15.0,
            ..Default::default()
        },
        HysteresisConfig {
            saturation: 1.0,
            width: 1.0,
            amount: 1.0,
            target_h3_db: -15.0,
            ..Default::default()
        },
        HysteresisConfig {
            saturation: 0.5,
            width: 1.0,
            amount: 0.5,
            target_h3_db: -30.0,
            ..Default::default()
        },
    ];

    let jobs: Vec<(f64, &HysteresisConfig)> = [44_100.0, 192_000.0]
        .into_iter()
        .flat_map(|rate| configs.iter().map(move |cfg| (rate, cfg)))
        .collect();
    std::thread::scope(|scope| {
        for &(rate, cfg) in &jobs {
            scope.spawn(move || {
                // Nothing scales the output: it stays within the bound.
                let b = db_to_lin(Lone::try_new(cfg, rate, 1).unwrap().peak_gain_db());
                // 1. Full-scale sines across 20 Hz–20 kHz.
                for f in [20.0, 1_000.0, 20_000.0] {
                    let m = measure_sine(cfg, rate, f, 1.0, 0.15);
                    assert!(
                        m.peak <= b,
                        "rate={rate} {cfg:?} sine {f} Hz peak {} > {b}",
                        m.peak
                    );
                }

                // 2. Settled steps (+1 -> -1, -1 -> +1, 0 -> +1).
                let settle_n = (rate * 0.25) as usize;
                for (from, to) in [(1.0, -1.0), (-1.0, 1.0), (0.0, 1.0), (0.0, -1.0)] {
                    let mut st = Lone::try_new(cfg, rate, 1).unwrap();
                    let mut buf = vec![from; settle_n];
                    buf.extend(std::iter::repeat_n(to, 2048));
                    st.process(&mut [&mut buf]);
                    let peak = buf.iter().fold(0.0_f64, |m, x| m.max(x.abs()));
                    assert!(
                        peak <= b,
                        "rate={rate} {cfg:?} step {from}->{to} peak {peak} > {b}"
                    );
                }

                // 3. Alternating Nyquist pulses (+/-1).
                {
                    let mut st = Lone::try_new(cfg, rate, 1).unwrap();
                    let mut buf: Vec<f64> = (0..4096)
                        .map(|i| if i % 2 == 0 { 1.0 } else { -1.0 })
                        .collect();
                    st.process(&mut [&mut buf]);
                    let peak = buf.iter().fold(0.0_f64, |m, x| m.max(x.abs()));
                    assert!(
                        peak <= b,
                        "rate={rate} {cfg:?} Nyquist pulses peak {peak} > {b}"
                    );
                }

                // 4. Low-frequency full-scale square waves.
                for f_sq in [20.0, 100.0] {
                    let mut st = Lone::try_new(cfg, rate, 1).unwrap();
                    let period = (rate / f_sq).round() as usize;
                    let half = period / 2;
                    let mut buf: Vec<f64> = (0..(rate * 0.25) as usize)
                        .map(|i| if (i % period) < half { 1.0 } else { -1.0 })
                        .collect();
                    st.process(&mut [&mut buf]);
                    let peak = buf.iter().fold(0.0_f64, |m, x| m.max(x.abs()));
                    assert!(
                        peak <= b,
                        "rate={rate} {cfg:?} square {f_sq} Hz peak {peak} > {b}"
                    );
                }

                // 5. Adversarial AC-dithered DC ratchet -> opposite held DC -> opposite ratchet.
                {
                    let mut st = Lone::try_new(cfg, rate, 1).unwrap();
                    let mut buf = Vec::with_capacity(settle_n + 4500);
                    for i in 0..4000 {
                        buf.push(if i % 2 == 0 { -1.0 } else { -0.8 });
                    }
                    buf.extend(std::iter::repeat_n(1.0, settle_n));
                    for i in 0..500 {
                        buf.push(if i % 2 == 0 { 1.0 } else { 0.0 });
                    }
                    st.process(&mut [&mut buf]);
                    let peak = buf.iter().fold(0.0_f64, |m, x| m.max(x.abs()));
                    assert!(
                        peak <= b,
                        "rate={rate} {cfg:?} adversarial ratchet peak {peak} > {b}"
                    );
                }
            });
        }
    });
}

/// Measure a coherent sine at `target_hz` at peak amplitude `amp` after
/// `settle_s` seconds of settling, processing in varying odd block sizes.
fn measure_sine(
    cfg: &HysteresisConfig,
    rate: f64,
    target_hz: f64,
    amp: f64,
    settle_s: f64,
) -> Measured {
    let mut stage = Lone::try_new(cfg, rate, 1).unwrap();
    let settle = (rate * settle_s).ceil() as usize;
    let cycles = (target_hz * 0.25).round().max(8.0) as usize;
    let n = ((cycles as f64) * rate / target_hz).round() as usize;
    let f = cycles as f64 * rate / n as f64;
    let mut buf: Vec<f64> = (0..settle + n)
        .map(|i| amp * (2.0 * PI * f * i as f64 / rate).cos())
        .collect();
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
    let mut out = [0.0; 6];
    out[0] = tail.iter().sum::<f64>().abs() / n as f64;
    for (k, slot) in out.iter_mut().enumerate().skip(1) {
        let bin = cycles * k;
        if bin * 2 < n {
            let w = 2.0 * PI * bin as f64 / n as f64;
            let (mut re, mut im) = (0.0, 0.0);
            for (idx, &s) in tail.iter().enumerate() {
                let (sin_a, cos_a) = (w * idx as f64).sin_cos();
                re += s * cos_a;
                im -= s * sin_a;
            }
            *slot = 2.0 * re.hypot(im) / n as f64;
        }
    }
    Measured { amp: out, peak }
}

#[test]
fn langevin_accuracy_and_continuity() {
    // Check exact values, derivative by central difference, and continuity
    // across both thresholds (3.0 Padé -> exp and 20.0 exp -> asymptotic),
    // plus huge inputs.
    assert_eq!(langevin_and_deriv(0.0), (0.0, 1.0 / 3.0));
    for &q in &[
        1e-12, 1e-6, 1e-3, 0.1, 0.5, 1.0, 2.5, 2.99, 3.0, 3.01, 5.0, 19.99, 20.0, 20.01, 1e4, 1e12,
    ] {
        let (l_pos, lp_pos) = langevin_and_deriv(q);
        let (l_neg, lp_neg) = langevin_and_deriv(-q);
        assert!(l_pos.is_finite() && lp_pos.is_finite());
        assert!((l_pos + l_neg).abs() < 1e-15, "odd symmetry at q={q}");
        assert!((lp_pos - lp_neg).abs() < 1e-15, "even symmetry at q={q}");
        assert!((0.0..=1.0).contains(&l_pos));
        assert!((0.0..=1.0 / 3.0 + 1e-15).contains(&lp_pos));
        if (1e-4..=100.0).contains(&q) {
            let eps = q * 1e-6;
            let fd = (langevin_and_deriv(q + eps).0 - langevin_and_deriv(q - eps).0) / (2.0 * eps);
            assert!(
                (lp_pos - fd).abs() < 1e-8 * lp_pos.max(1e-12),
                "deriv mismatch at q={q}: {lp_pos} vs {fd}"
            );
        }
    }
}

#[test]
fn calibration_h3_matches_target_within_0_1_db() {
    let cases = [
        (44_100.0, 0.5, 0.5, 1_000.0, -40.0),
        (48_000.0, 0.5, 0.5, 1_000.0, -30.0),
        (48_000.0, 0.0, 0.5, 400.0, -35.0),
        (48_000.0, 1.0, 0.5, 400.0, -35.0),
        (48_000.0, 0.5, 0.0, 1_000.0, -40.0),
        (48_000.0, 0.5, 1.0, 1_000.0, -25.0),
        (96_000.0, 0.5, 0.5, 1_000.0, -20.0),
        (192_000.0, 0.5, 0.5, 400.0, -50.0),
        (384_000.0, 0.5, 0.5, 1_000.0, -40.0),
        (768_000.0, 0.5, 0.5, 1_000.0, -40.0),
    ];
    for (rate, saturation, width, calibration_hz, target_h3_db) in cases {
        let cfg = HysteresisConfig {
            enabled: true,
            saturation,
            width,
            amount: 1.0,
            target_h3_db,
            calibration_hz,
            asymmetry: 0.0,
            bass_eq: None,
            machine: None,
        };
        let m = measure_sine(&cfg, rate, calibration_hz, 1.0, 0.5);
        let h3 = m.dbc(3);
        assert!(
            (h3 - target_h3_db).abs() < 0.1,
            "rate={rate} sat={saturation} width={width} cal={calibration_hz} target={target_h3_db}: got H3={h3:.4} dBc"
        );
        // Symmetric magnetic loop: even harmonics and DC stay at noise floor.
        assert!(
            m.dbc(2) < -100.0,
            "unexpected H2={:.2} dBc for {cfg:?}",
            m.dbc(2)
        );
        assert!(
            m.dbc(4) < -100.0,
            "unexpected H4={:.2} dBc for {cfg:?}",
            m.dbc(4)
        );
        assert!(m.amp[0] < 1e-6, "unexpected DC={:e} for {cfg:?}", m.amp[0]);
    }
}

#[test]
fn stable_and_finite_at_native_and_highest_rates_with_extreme_inputs() {
    assert_finite_with_extreme_input(&[48_000.0, 768_000.0]);
}

#[cfg(feature = "qualification")]
#[test]
fn qualification_stable_and_finite_across_all_rates_and_extreme_inputs() {
    assert_finite_with_extreme_input(&ALL_RATES);
}

fn assert_finite_with_extreme_input(rates: &[f64]) {
    let cfg = HysteresisConfig {
        saturation: 1.0,
        width: 1.0,
        amount: 1.0,
        target_h3_db: -15.0,
        calibration_hz: 1_000.0,
        asymmetry: 0.0,
        bass_eq: None,
        machine: None,
        enabled: true,
    };
    for &rate in rates {
        let mut st = Lone::try_new(&cfg, rate, 2).unwrap();
        let mut l = vec![0.0; 2048];
        let mut r = vec![0.0; 2048];
        for i in 0..2048 {
            l[i] = match i % 7 {
                0 => 1.0,
                1 => -1.0,
                2 => f64::NAN,
                3 => f64::INFINITY,
                4 => f64::NEG_INFINITY,
                5 => 2.5,
                _ => -2.5,
            };
            r[i] = if (i / 16) % 2 == 0 { 1.0 } else { -1.0 };
        }
        st.process(&mut [&mut l, &mut r]);
        assert!(
            l.iter().all(|x| x.is_finite()),
            "non-finite output at {rate} Hz"
        );
        assert!(
            r.iter().all(|x| x.is_finite() && x.abs() <= 1.0),
            "out-of-bound square output at {rate} Hz"
        );
    }
}

#[test]
fn non_finite_input_maps_to_zero_without_poisoning_state() {
    let cfg = HysteresisConfig::default();
    let mut st = Lone::try_new(&cfg, 48_000.0, 1).unwrap();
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

#[test]
fn silence_after_impulse_decays_to_exact_zero_with_no_subnormals() {
    for rate in [48_000.0, 768_000.0] {
        let mut st = Lone::try_new(&HysteresisConfig::default(), rate, 1).unwrap();
        let mut sample = [0.0];
        // 3 seconds is > 90 time constants of the 5 Hz DC blocker
        // (exp(-90) < 1e-39 < FLUSH_BELOW).
        for frame in 0..(rate * 3.0) as usize {
            sample[0] = f64::from(frame == 0);
            st.process(&mut [&mut sample]);
            let ch = st.core_state(0);
            if frame == 8191 {
                assert_ne!(
                    ch.dc_y1, 0.0,
                    "impulse left no DC blocker tail at {rate} Hz"
                );
            }
            for v in [ch.h_prev, ch.m, ch.dc_x1, ch.dc_y1, sample[0]] {
                assert!(
                    !v.is_subnormal(),
                    "subnormal {v:e} at {rate} Hz frame {frame}"
                );
            }
        }
        // The output settles to zero despite any magnetic remanence.
        assert_eq!(sample[0], 0.0, "output did not settle to 0 at {rate} Hz");
        assert_eq!(st.core_state(0).dc_y1, 0.0);
    }
}

#[test]
fn disabled_or_zero_amount_is_passthrough() {
    for cfg in [
        HysteresisConfig {
            enabled: false,
            ..Default::default()
        },
        HysteresisConfig {
            amount: 0.0,
            ..Default::default()
        },
    ] {
        let mut st = Lone::try_new(&cfg, 48_000.0, 1).unwrap();
        assert_eq!(st.peak_gain_db(), 0.0);
        assert_eq!(st.small_signal_gain_db(), 0.0);
        assert_eq!(Lone::loudness_change_db(&cfg).unwrap(), 0.0);
        let orig = vec![0.1, -0.7, 1.3];
        let mut buf = orig.clone();
        st.process(&mut [&mut buf]);
        assert_eq!(buf, orig);
    }
}
