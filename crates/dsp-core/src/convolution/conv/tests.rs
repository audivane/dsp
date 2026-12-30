use super::*;

fn lcg(seed: &mut u64) -> f64 {
    *seed = seed
        .wrapping_mul(6364136223846793005)
        .wrapping_add(1442695040888963407);
    let bits = ((*seed >> 11) as f64) / ((1u64 << 53) as f64);
    bits * 2.0 - 1.0
}

fn naive_convolve(x: &[f64], h: &[f64]) -> Vec<f64> {
    let mut y = vec![0.0; x.len()];
    for (n, yn) in y.iter_mut().enumerate() {
        let max_k = h.len().min(n + 1);
        let mut acc = 0.0;
        for k in 0..max_k {
            acc += h[k] * x[n - k];
        }
        *yn = acc;
    }
    y
}

/// Reference linear convolution (first `x.len()` samples) through one
/// big real FFT.
fn fft_convolve(x: &[f64], h: &[f64]) -> Vec<f64> {
    if h.is_empty() {
        return vec![0.0; x.len()];
    }
    let nfft = (x.len() + h.len()).next_power_of_two().max(2);
    let mut fft = RealFftPair::new(nfft);
    let spec_x = fft.forward_padded_scaled(x, 1.0);
    let spec_h = fft.forward_padded_scaled(h, 1.0 / nfft as f64);
    let mut prod = SplitSpectrum::new(fft.spec_len());
    complex_mul_split(&mut prod, &spec_x, &spec_h);
    let mut y = vec![0.0; nfft];
    fft.inverse_from_split(&prod, &mut y);
    y.truncate(x.len());
    y
}

/// Feed `inputs` through `conv` in chunks of varying size (0, 1, odd,
/// `max_block`, random) and return the outputs.
fn run_chunks(
    conv: &mut Convolver,
    inputs: &[Vec<f64>],
    max_block: usize,
    seed: u64,
) -> Vec<Vec<f64>> {
    let channels = inputs.len();
    let total = inputs[0].len();
    let mut seed = seed;
    let mut outputs = vec![vec![0.0; total]; channels];
    let mut work = vec![vec![0.0; max_block]; channels];
    let mut offset = 0;
    let mut step = 0usize;
    while offset < total {
        let rem = total - offset;
        let chunk = match step % 7 {
            0 => 0,
            1 => max_block,
            2 => 1,
            3 => (max_block / 2) | 1,
            _ => {
                let r = ((lcg(&mut seed) + 1.0) * 0.5 * max_block as f64) as usize;
                r.clamp(1, max_block)
            }
        }
        .min(rem);
        step += 1;
        for c in 0..channels {
            work[c][..chunk].copy_from_slice(&inputs[c][offset..offset + chunk]);
        }
        {
            let mut slices: Vec<&mut [f64]> = work.iter_mut().map(|v| &mut v[..chunk]).collect();
            conv.process(&mut slices);
        }
        for c in 0..channels {
            outputs[c][offset..offset + chunk].copy_from_slice(&work[c][..chunk]);
        }
        offset += chunk;
    }
    outputs
}

/// Run random input through a convolver and compare against the
/// reference. Returns the worst error relative to the output peak.
fn check_against_reference(
    irs: &[Vec<f64>],
    channels: usize,
    max_block: usize,
    input_frames: usize,
    seed: u64,
) -> f64 {
    let mut s = seed;
    let mut conv = Convolver::new(irs, channels, max_block);
    let lat = conv.latency_frames();
    let inputs: Vec<Vec<f64>> = (0..channels)
        .map(|_| {
            let mut x: Vec<f64> = (0..input_frames).map(|_| lcg(&mut s)).collect();
            x.resize(input_frames + lat, 0.0);
            x
        })
        .collect();
    let outputs = run_chunks(&mut conv, &inputs, max_block, seed ^ 0x55);
    let mut worst = 0.0f64;
    for c in 0..channels {
        let ir = if irs.len() == 1 { &irs[0] } else { &irs[c] };
        let expected = if input_frames * ir.len() <= 20_000_000 {
            naive_convolve(&inputs[c][..input_frames], ir)
        } else {
            fft_convolve(&inputs[c][..input_frames], ir)
        };
        let peak = expected.iter().fold(1e-30f64, |m, v| m.max(v.abs()));
        let mut err = outputs[c][..lat].iter().fold(0.0f64, |m, v| m.max(v.abs()));
        for i in 0..input_frames {
            err = err.max((outputs[c][i + lat] - expected[i]).abs());
        }
        let rel = err / peak.max(1.0);
        assert!(
            rel <= 1e-12,
            "ir_len={}, ch={c}, max_block={max_block}: max_err={err:.3e} (peak {peak:.3})",
            ir.len()
        );
        worst = worst.max(rel);
    }
    worst
}

#[test]
fn impulse_taps_at_every_partition_boundary() {
    for max_block in [1024usize, 64, 256, 100, 512] {
        let base = Convolver::base_block_for(max_block);
        let plan = plan_schedule(base, 300_000);
        // Taps at every partition boundary of every stage (±1), plus
        // fixed positions around and beyond 65536.
        let mut positions = vec![
            0usize, 1, 65_535, 65_536, 65_537, 98_303, 98_304, 131_071, 131_072, 131_073, 200_000,
            262_143,
        ];
        for st in &plan {
            let end = st.end.min(270_000);
            let mut p = st.offset;
            while p < end {
                positions.extend([p.saturating_sub(1), p, p + 1]);
                p += st.block;
            }
        }
        positions.sort_unstable();
        positions.dedup();
        let len = positions.last().unwrap() + 1;
        let mut ir = vec![0.0; len];
        for (i, &p) in positions.iter().enumerate() {
            ir[p] = if i % 2 == 0 { 1.0 } else { -0.5 } * (1.0 - 1e-4 * i as f64);
        }

        let mut conv = Convolver::new(std::slice::from_ref(&ir), 1, max_block);
        let lat = conv.latency_frames();
        // Two impulses at different block phases: y = ir + 0.25 ir[n-777].
        let total = len + 2000 + lat;
        let mut x = vec![0.0; total];
        x[0] = 1.0;
        x[777] = 0.25;
        let out = run_chunks(&mut conv, &[x], max_block, max_block as u64)
            .pop()
            .unwrap();
        let tap = |n: isize| {
            if n >= 0 && (n as usize) < len {
                ir[n as usize]
            } else {
                0.0
            }
        };
        for (i, &y) in out.iter().enumerate() {
            let n = i as isize - lat as isize;
            let expected = tap(n) + 0.25 * tap(n - 777);
            assert!(
                (y - expected).abs() < 1e-12,
                "max_block {max_block}: output {i} (IR index {n}) = {y}, expected {expected}"
            );
        }
    }
}

#[test]
fn convolver_matches_naive_various_ir_lengths_and_chunks() {
    let mut seed = 42u64;
    for ir_len in [1, 7, 1000] {
        let ir: Vec<f64> = (0..ir_len).map(|_| lcg(&mut seed) * 0.1).collect();
        check_against_reference(&[ir], 2, 128, 4500, 100 + ir_len as u64);
    }
}

#[test]
fn random_200k_ir_matches_fft_reference() {
    let mut seed = 777u64;
    let ir: Vec<f64> = (0..200_000).map(|_| lcg(&mut seed) * 0.02).collect();
    for max_block in [64, 1000] {
        check_against_reference(
            std::slice::from_ref(&ir),
            1,
            max_block,
            230_000,
            max_block as u64,
        );
    }
}

#[test]
fn convolver_reset_clears_state() {
    let mut seed = 77u64;
    let ir: Vec<f64> = (0..40_000).map(|_| lcg(&mut seed) * 0.1).collect();
    let n = 50_000;
    let x: Vec<f64> = (0..n).map(|_| lcg(&mut seed)).collect();
    let mut fresh = Convolver::new(std::slice::from_ref(&ir), 1, 256);
    let reference = run_chunks(&mut fresh, std::slice::from_ref(&x), 256, 5);

    let mut conv = Convolver::new(std::slice::from_ref(&ir), 1, 256);
    // Stop mid-period of every stage, then reset.
    let junk: Vec<f64> = (0..12_345).map(|_| lcg(&mut seed)).collect();
    run_chunks(&mut conv, &[junk], 256, 6);
    conv.reset();
    let again = run_chunks(&mut conv, std::slice::from_ref(&x), 256, 5);
    assert_eq!(reference, again);

    // After reset, zeros in give exact zeros out.
    conv.reset();
    let z = run_chunks(&mut conv, &[vec![0.0; 70_000]], 256, 7);
    assert!(z[0].iter().all(|&v| v == 0.0));
}

#[test]
fn combine_irs_matches_serial_convolution_null_test() {
    let mut seed = 0xCAFE_BABEu64;
    // Mix of stereo + mono + stereo IRs with non-trivial lengths and gains.
    let ir1 = vec![
        (0..311)
            .map(|i| lcg(&mut seed) * (-0.01 * i as f64).exp())
            .collect::<Vec<_>>(),
        (0..311)
            .map(|i| lcg(&mut seed) * (-0.012 * i as f64).exp())
            .collect::<Vec<_>>(),
    ];
    let ir2 = vec![
        (0..517)
            .map(|i| lcg(&mut seed) * (-0.006 * i as f64).exp())
            .collect::<Vec<_>>(),
    ];
    let ir3 = vec![
        (0..129)
            .map(|i| lcg(&mut seed) * (-0.02 * i as f64).exp())
            .collect::<Vec<_>>(),
        (0..129)
            .map(|i| lcg(&mut seed) * (-0.015 * i as f64).exp())
            .collect::<Vec<_>>(),
    ];

    let gains = [-2.5, 1.25, -0.75];
    let combined = combine_irs(&[(&ir1, gains[0]), (&ir2, gains[1]), (&ir3, gains[2])], 2).unwrap();
    assert_eq!(combined.len(), 2);
    let expected_len = 311 + 517 + 129 - 2;
    assert_eq!(combined[0].len(), expected_len);
    assert_eq!(combined[1].len(), expected_len);

    // Build test signal (padded by latency + IR tails).
    let max_block = 128;
    let frames = 4096;
    let in_l: Vec<f64> = (0..frames)
        .map(|i| if i < 2048 { lcg(&mut seed) } else { 0.0 })
        .collect();
    let in_r: Vec<f64> = (0..frames)
        .map(|i| if i < 2048 { lcg(&mut seed) } else { 0.0 })
        .collect();

    // Path A: single Convolver running the combined IR.
    let mut conv_combined = Convolver::new(&combined, 2, max_block);
    let out_combined = run_chunks(
        &mut conv_combined,
        &[in_l.clone(), in_r.clone()],
        max_block,
        11,
    );

    // Path B: three Convolvers in series, each IR scaled by its own gain_db.
    let scale_ir = |ir: &[Vec<f64>], db: f64| -> Vec<Vec<f64>> {
        let g = crate::math::db::db_to_lin(db);
        ir.iter()
            .map(|c| c.iter().map(|&v| v * g).collect())
            .collect()
    };
    let mut c1 = Convolver::new(&scale_ir(&ir1, gains[0]), 2, max_block);
    let mut c2 = Convolver::new(&scale_ir(&ir2, gains[1]), 2, max_block);
    let mut c3 = Convolver::new(&scale_ir(&ir3, gains[2]), 2, max_block);
    let s1 = run_chunks(&mut c1, &[in_l, in_r], max_block, 12);
    let s2 = run_chunks(&mut c2, &s1, max_block, 13);
    let out_serial = run_chunks(&mut c3, &s2, max_block, 14);

    // Serial adds 3 * lat latency vs 1 * lat for combined, so shift by 2 * lat.
    let lat = conv_combined.latency_frames();
    assert_eq!(c1.latency_frames(), lat);
    let extra_lat = 2 * lat;
    for ch in 0..2 {
        let valid_len = frames - extra_lat;
        let peak = out_serial[ch][extra_lat..]
            .iter()
            .fold(0.0f64, |m, v| m.max(v.abs()));
        let max_err = (0..valid_len)
            .map(|i| (out_combined[ch][i] - out_serial[ch][i + extra_lat]).abs())
            .fold(0.0f64, f64::max);
        let rel = max_err / peak.max(1e-12);
        assert!(rel <= 1e-12, "ch {ch} serial vs combined rel err {rel:e}");
    }
}
