use super::*;
use audivane_protocol::{DitherKind, OutputConfig};

fn cfg(bits: u32, dither: DitherKind) -> OutputConfig {
    OutputConfig { bits, dither }
}

#[test]
fn tpdf_quantization_noise_has_no_dc_and_var_quarter_lsb() {
    // Quantizing silence with TPDF: q is -1, 0 or +1 with probabilities
    // 1/8, 3/4, 1/8, hence mean 0 and variance 1/4 LSB².
    let n = 1usize << 20;
    let zeros = vec![0.0f64; n];
    let mut q = Quantizer::new(&cfg(16, DitherKind::Tpdf), 1, 1234);
    let mut out = vec![0i32; n];
    let stats = q.process(&[&zeros], &mut out);
    assert_eq!(stats.clipped, 0);
    assert_eq!(stats.peak, 0.0);

    let lsb = 65_536.0; // 16-bit LSB in left-justified units
    let mut sum = 0.0;
    let mut sum_sq = 0.0;
    for &s in &out {
        let v = s as f64 / lsb;
        assert!(v == 0.0 || v == 1.0 || v == -1.0, "{v}");
        sum += v;
        sum_sq += v * v;
    }
    let mean = sum / n as f64;
    let var = sum_sq / n as f64 - mean * mean;
    assert!(mean.abs() < 2e-3, "dc {mean}");
    assert!((var - 0.25).abs() < 5e-3, "variance {var}");
}

#[test]
fn none_is_exact_on_grid() {
    for bits in [16u32, 24, 32] {
        let scale = 2f64.powi(bits as i32 - 1);
        let shift = 32 - bits;
        let max = (1i64 << (bits - 1)) - 1;
        let samples: Vec<i64> = vec![-max - 1, -max, -1, 0, 1, 12345.min(max), max];
        let xs: Vec<f64> = samples.iter().map(|&n| n as f64 / scale).collect();
        let mut q = Quantizer::new(&cfg(bits, DitherKind::None), 1, 0);
        let mut out = vec![0i32; xs.len()];
        let stats = q.process(&[&xs], &mut out);
        assert_eq!(stats.clipped, 0);
        for (i, &n) in samples.iter().enumerate() {
            let expected = (n * (1i64 << shift)) as i32;
            assert_eq!(out[i], expected, "bits {bits} n {n}");
        }
    }
}

#[test]
fn feedback5_positive_rail_never_packs_as_negative() {
    let input = vec![1.0; 65_536];
    for bits in [16, 24, 32] {
        for seed in [42, crate::chain::DEFAULT_SEED] {
            let mut q = Quantizer::new(&cfg(bits, DitherKind::Feedback5), 1, seed);
            let mut out = vec![0; input.len()];
            q.process(&[&input], &mut out);
            for (i, &packed) in out.iter().enumerate() {
                assert!(
                    packed >= 0,
                    "bits {bits}, seed {seed}, sample {i}: {packed}"
                );
            }
        }
    }
}

/// Quantization error `y - x` in LSB for `x` (full scale) at 16 bits.
fn quantization_error(kind: DitherKind, fs: u32, x: &[f64], seed: u64) -> Vec<f64> {
    let mut q = Quantizer::with_sample_rate(&cfg(16, kind), 1, seed, fs);
    let mut out = vec![0i32; x.len()];
    q.process(&[x], &mut out);
    out.iter()
        .zip(x)
        .map(|(&y, &x)| y as f64 / 65_536.0 - x * 32_768.0)
        .collect()
}

#[test]
fn shaped_is_stable_through_ten_seconds_of_full_scale_square() {
    for fs in [44_100u32, 48_000, 96_000, 192_000] {
        for amp in [1.0, 0.9995] {
            let n = 10 * fs as usize;
            let period = fs as usize / 1000;
            let mut x: Vec<f64> = (0..n)
                .map(|i| {
                    if (i / (period / 2)).is_multiple_of(2) {
                        amp
                    } else {
                        -amp
                    }
                })
                .collect();
            // Then two seconds of silence: the shaper must settle back.
            x.extend(std::iter::repeat_n(0.0, 2 * fs as usize));
            let mut q = Quantizer::with_sample_rate(&cfg(16, DitherKind::Shaped), 1, 21, fs);
            let h = q.shaper().unwrap().to_vec();
            let bound = MAX_ERROR_LSB * (1.0 + h.iter().map(|v| v.abs()).sum::<f64>());
            let mut out = vec![0i32; x.len()];
            let stats = q.process(&[&x], &mut out);
            if amp == 1.0 {
                // +1.0 is one LSB past the largest code: every positive
                // half-cycle saturates.
                assert!(
                    stats.clipped as usize >= n / 2,
                    "{fs} Hz: {} clips",
                    stats.clipped
                );
            }
            for (i, (&y, &xi)) in out.iter().zip(&x).enumerate() {
                let y = y as f64 / 65_536.0;
                let ideal = (xi * 32_768.0).clamp(-32_768.0, 32_767.0);
                assert!(
                    (y - ideal).abs() <= bound + 1.0,
                    "{fs} Hz amp {amp}: sample {i}: {y} vs {ideal}"
                );
            }
            assert!(
                q.error[0]
                    .iter()
                    .all(|e| e.is_finite() && e.abs() <= MAX_ERROR_LSB)
            );

            // The last second of silence has the steady-state shaped
            // noise of a fresh quantizer.
            let tail: Vec<f64> = out[x.len() - fs as usize..]
                .iter()
                .map(|&y| y as f64 / 65_536.0)
                .collect();
            let fresh = quantization_error(DitherKind::Shaped, fs, &vec![0.0; fs as usize], 5);
            let var = |e: &[f64]| e.iter().map(|v| v * v).sum::<f64>() / e.len() as f64;
            let ratio = var(&tail) / var(&fresh);
            assert!(
                (0.9..1.1).contains(&ratio),
                "{fs} Hz amp {amp}: tail/fresh {ratio}"
            );
        }
    }
}

#[test]
fn nan_input_is_silent_and_does_not_poison_shaping() {
    for kind in [DitherKind::None, DitherKind::Tpdf, DitherKind::Shaped] {
        let input = [f64::NAN, 0.25, f64::INFINITY, 0.25];
        let mut q = Quantizer::new(&cfg(24, kind), 1, 5);
        let mut out = [7i32; 4];
        let stats = q.process(&[&input], &mut out);
        assert_eq!(out[0], 0, "{kind:?}");
        // 0.25 full scale is on the 24-bit grid; dither may move it by an
        // LSB and the shaper's feedback by up to 1.5·Σ|h| (~32) more.
        let expected = (0.25 * 8_388_608.0) as i32 * 256;
        let tolerance = match kind {
            DitherKind::None => 0,
            DitherKind::Tpdf => 256,
            DitherKind::Shaped => 34 * 256,
            _ => unreachable!("only original modes in this test"),
        };
        assert!(
            (out[1] - expected).abs() <= tolerance,
            "{kind:?}: {}",
            out[1]
        );
        assert_eq!(out[2], i32::MAX & !0xff, "{kind:?}"); // +inf clamps
        assert!(
            (out[3] - expected).abs() <= tolerance,
            "{kind:?}: {}",
            out[3]
        );
        assert_eq!(stats.clipped, 1, "{kind:?}");
        assert_eq!(stats.peak, 0.25);
    }
}
