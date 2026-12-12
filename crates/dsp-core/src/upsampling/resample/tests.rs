use super::*;

use crate::math::fft::complex_mul_split;
use crate::math::fft::{RealFftPair, SplitSpectrum};
use audivane_protocol::ipc::UpsamplerResponse;
use audivane_protocol::{BandSpec, FilterPhase, RateRatio, UpsamplerConfig};
use rustfft::num_complex::Complex64;
use std::f64::consts::PI;

fn upsampler_response(cfg: &ManualConfig, source_rate: u32) -> Result<UpsamplerResponse, String> {
    let up = cfg
        .clone()
        .into_upsampler_config()
        .map_err(|e| e.to_string())?;
    super::upsampler_response(&up, source_rate)
}

fn measure_upsampler(cfg: &ManualConfig, source_rate: u32) -> Result<MeasuredUpsampler, String> {
    let up = cfg
        .clone()
        .into_upsampler_config()
        .map_err(|e| e.to_string())?;
    super::measure_upsampler(&up, source_rate)
}

use crate::math::db::lin_to_db;
use audivane_protocol::CutoffMode;

fn lcg(seed: &mut u64) -> f64 {
    *seed = seed
        .wrapping_mul(6364136223846793005)
        .wrapping_add(1442695040888963407);
    let bits = ((*seed >> 11) as f64) / ((1u64 << 53) as f64);
    bits * 2.0 - 1.0
}

fn naive_zero_stuff_convolve(x: &[f64], kernel: &[f64], ratio: usize) -> Vec<f64> {
    let out_len = x.len() * ratio;
    let mut up = vec![0.0; out_len];
    for (i, &v) in x.iter().enumerate() {
        up[i * ratio] = v;
    }
    let mut y = vec![0.0; out_len];
    for (n, yn) in y.iter_mut().enumerate() {
        let max_k = kernel.len().min(n + 1);
        let mut acc = 0.0;
        for k in 0..max_k {
            acc += kernel[k] * up[n - k];
        }
        *yn = acc;
    }
    y
}

fn magnitude_spectrum(h: &[f64], nfft: usize) -> Vec<f64> {
    let mut fft = RealFftPair::new(nfft);
    let mut spec = vec![Complex64::new(0.0, 0.0); fft.spec_len()];
    fft.forward_padded_complex(h, &mut spec);
    spec.iter().map(|c| c.norm()).collect()
}

#[test]
fn design_kernel_linear_symmetry_stopband_and_ripple() {
    let d = UpsamplerDesign {
        ratio: 4,
        taps: 1025,
        phase: FilterPhase::Linear,
        kaiser_beta: 14.0,
        cutoff: 1.0,
        phase_mix: 1.0,
        preserve_samples: false,
        window: audivane_protocol::WindowKind::Kaiser,
        taper: 0.25,
    };
    let h = design_kernel(&d);
    assert_eq!(h.len(), 1025);
    for k in 0..h.len() {
        assert_eq!(h[k], h[h.len() - 1 - k], "not symmetric at k={k}");
    }

    let nfft = 16_384;
    let mag = magnitude_spectrum(&h, nfft);
    let passband_end = (0.8 * (0.5 / 4.0) * nfft as f64) as usize;
    let stopband_start = (1.2 * (0.5 / 4.0) * nfft as f64) as usize;

    let mut max_ripple_db = 0.0_f64;
    for &m in &mag[..=passband_end] {
        let db = lin_to_db(m / 4.0).abs();
        max_ripple_db = max_ripple_db.max(db);
    }
    assert!(
        max_ripple_db < 0.001,
        "passband ripple too high: {max_ripple_db} dB"
    );

    let mut max_stop_db = f64::NEG_INFINITY;
    for &m in &mag[stopband_start..] {
        let db = lin_to_db((m / 4.0).max(1e-18));
        max_stop_db = max_stop_db.max(db);
    }
    assert!(
        max_stop_db <= -130.0,
        "stopband attenuation insufficient: {max_stop_db:.2} dB"
    );
}

/// Worst-case comparison of a minimum-phase kernel with its linear twin
/// on an FFT grid of at least `grid_per_tap * N` points.
#[derive(Debug)]
struct TwinReport {
    /// Max |dB difference| where the linear magnitude is >= -1 dB.
    passband_db: f64,
    /// Max |dB difference| where the linear magnitude is >= -100 dB.
    upper_db: f64,
    /// Max over f >= edge of (worst min level from f on) - (worst lin
    /// level from f on), where the latter is above `envelope_floor_db`.
    envelope_db: f64,
    /// Max over f >= edge of `| |H_min| - |H_lin| |`, dB re passband.
    stopband_error_db: f64,
    /// Min over m of (energy fraction of min in [0, m)) - (lin's).
    energy_lead: f64,
}

fn compare_twins(
    lin: &[f64],
    min: &[f64],
    ratio: usize,
    edge: f64,
    grid_per_tap: usize,
    envelope_floor_db: f64,
) -> TwinReport {
    let nfft = (lin.len() * grid_per_tap).next_power_of_two().max(1024);
    let gain = ratio as f64;
    let ma = magnitude_spectrum(lin, nfft);
    let mb = magnitude_spectrum(min, nfft);
    let la: Vec<f64> = ma
        .iter()
        .map(|m| lin_to_db((m / gain).max(1e-30)))
        .collect();
    let lb: Vec<f64> = mb
        .iter()
        .map(|m| lin_to_db((m / gain).max(1e-30)))
        .collect();
    let (mut passband_db, mut upper_db) = (0.0_f64, 0.0_f64);
    for (a, b) in la.iter().zip(&lb) {
        let d = (a - b).abs();
        if *a >= -1.0 {
            passband_db = passband_db.max(d);
        }
        if *a >= -100.0 {
            upper_db = upper_db.max(d);
        }
    }
    let first = ((edge * nfft as f64).ceil() as usize).min(la.len() - 1);
    let (mut ea, mut eb) = (f64::NEG_INFINITY, f64::NEG_INFINITY);
    let mut envelope_db = f64::NEG_INFINITY;
    let mut stopband_error = 0.0_f64;
    for k in (first..la.len()).rev() {
        ea = ea.max(la[k]);
        eb = eb.max(lb[k]);
        if ea >= envelope_floor_db {
            envelope_db = envelope_db.max(eb - ea);
        }
        stopband_error = stopband_error.max((ma[k] - mb[k]).abs() / gain);
    }
    let tl: f64 = lin.iter().map(|x| x * x).sum();
    let tm: f64 = min.iter().map(|x| x * x).sum();
    let (mut el, mut em, mut energy_lead) = (0.0, 0.0, f64::INFINITY);
    for (x, y) in lin.iter().zip(min) {
        el += x * x;
        em += y * y;
        energy_lead = energy_lead.min(em / tm - el / tl);
    }
    TwinReport {
        passband_db,
        upper_db,
        envelope_db,
        stopband_error_db: lin_to_db(stopband_error.max(1e-30)),
        energy_lead,
    }
}

/// Kaiser stopband edge estimate (cycles per output sample), with 20%
/// slack: where the "stopband" of the envelope comparison starts.
fn stopband_edge(d: &UpsamplerDesign) -> f64 {
    let a = kaiser_attenuation_db(d.kaiser_beta);
    let half = (a - 7.95) / (28.72 * (d.taps - 1) as f64);
    d.cutoff / (2.0 * d.ratio as f64) + 1.2 * half
}

/// Schur-Cohn step-down: true iff every zero of `sum b[n] z^-n` is
/// strictly inside the unit circle.
fn schur_cohn_stable(b: &[f64]) -> bool {
    let mut a = b.to_vec();
    while a.len() > 1 {
        let m = a.len() - 1;
        let k = a[m] / a[0];
        if k.is_nan() || k.abs() >= 1.0 {
            return false;
        }
        let d = 1.0 - k * k;
        a = (0..m).map(|i| (a[i] - k * a[m - i]) / d).collect();
    }
    true
}

fn design(ratio: usize, taps: usize, phase: FilterPhase, beta: f64, cutoff: f64) -> Vec<f64> {
    design_kernel(&UpsamplerDesign {
        ratio,
        taps,
        phase,
        kaiser_beta: beta,
        cutoff,
        phase_mix: 1.0,
        preserve_samples: false,
        window: audivane_protocol::WindowKind::Kaiser,
        taper: 0.25,
    })
}

/// `crate::upsampling::minphase` contract: the stopband error stays this far under
/// the Kaiser stopband specification `A`, and the envelope comparison
/// holds wherever the linear twin is above `-(A + 5)` dB (20 dB above
/// the error bound, where an error of that size moves a level by at most
/// 0.83 dB) and, on kernels up to 32k taps, down to -220 dB.
const STOPBAND_ERROR_MARGIN_DB: f64 = crate::upsampling::minphase::STOPBAND_ERROR_MARGIN_DB;

/// Every zero of the short minimum-phase kernel `b` outside the unit
/// circle sits where `|B|` on the circle at its angle is at the f64
/// rounding floor (under -250 dB re the DC gain), and, as an independent
/// algebraic check, Schur-Cohn puts every zero inside `e^{slack/N}`.
fn assert_zeros_inside(b: &[f64], slack: f64, what: &str) {
    let n = b.len();
    let dc: f64 = b.iter().sum::<f64>().abs();
    for z in crate::upsampling::minphase::zeros(b).unwrap_or_else(|| panic!("{what}: no zeros")) {
        if z.norm() > 1.0 {
            let f = z.arg().abs() / (2.0 * PI);
            let level = lin_to_db(dft_magnitudes(b, 1.0, &[f])[0] / dc);
            assert!(
                level < -250.0,
                "{what}: zero at radius 1 + {:.3e} where |B| is {level:.1} dB",
                z.norm() - 1.0
            );
        }
    }
    let scaled: Vec<f64> = b
        .iter()
        .enumerate()
        .map(|(i, &x)| x * (-slack * i as f64 / n as f64).exp())
        .collect();
    assert!(
        schur_cohn_stable(&scaled),
        "{what}: Schur-Cohn finds a zero outside e^({slack}/N)"
    );
}

/// The contract of `crate::upsampling::minphase` on one short design, plus its zeros.
fn assert_short_twin(ratio: usize, taps: usize, beta: f64, cutoff: f64, slack: f64) {
    let d = UpsamplerDesign {
        ratio,
        taps,
        phase: FilterPhase::Linear,
        kaiser_beta: beta,
        cutoff,
        phase_mix: 1.0,
        preserve_samples: false,
        window: audivane_protocol::WindowKind::Kaiser,
        taper: 0.25,
    };
    let what = format!("N={taps} x{ratio} beta={beta} cutoff={cutoff}");
    let lin = design_kernel(&d);
    let report = crate::upsampling::minphase::minimum_phase(&lin, &minimum_phase_contract(&d))
        .unwrap_or_else(|e| panic!("{what}: {e}"));
    assert_eq!(
        report.method,
        crate::upsampling::minphase::Method::Roots,
        "{what}"
    );
    let check = report.check.expect("checked");
    assert!(check.max_zero_excess.unwrap() <= 1.0, "{what}: {check:?}");
    let min = design(ratio, taps, FilterPhase::Minimum, beta, cutoff);
    let t = compare_twins(&lin, &min, ratio, stopband_edge(&d), 32, -220.0);
    assert!(
        t.passband_db <= 1e-4,
        "{what}: passband {} dB",
        t.passband_db
    );
    assert!(
        t.upper_db <= 0.01,
        "{what}: >= -100 dB region {} dB",
        t.upper_db
    );
    assert!(
        t.envelope_db <= 1.0,
        "{what}: stopband envelope +{} dB",
        t.envelope_db
    );
    let bound = -(kaiser_attenuation_db(beta) + STOPBAND_ERROR_MARGIN_DB);
    assert!(
        t.stopband_error_db <= bound,
        "{what}: stopband error {} dB",
        t.stopband_error_db
    );
    assert!(
        t.energy_lead >= -1e-12,
        "{what}: energy lead {}",
        t.energy_lead
    );
    if taps >= 2 {
        assert_zeros_inside(&min, slack, &what);
    }
}

#[test]
fn minimum_phase_review_counterexamples() {
    // The scaled cepstrum left the 15-tap pair at |z| = 1.035 outside
    // and reported success; the other two silently fell back and missed
    // the magnitude tolerances.
    let cases = [
        (16usize, 15usize, 14.0_f64, 1.0_f64),
        (2, 36, 20.0, 1.0),
        (8, 35, 19.817_216_698_664_79, 0.333_086_506_655_635_2),
    ];
    for &(ratio, taps, beta, cutoff) in &cases {
        // Tighter than the general contract: these zeros are all within
        // 1e-6 of the circle (measured: 2.5e-9).
        assert_short_twin(ratio, taps, beta, cutoff, 1.0e-6 * taps as f64);
    }
    let lin = design(16, 15, FilterPhase::Linear, 14.0, 1.0);
    let outside = crate::upsampling::minphase::zeros(&lin)
        .unwrap()
        .into_iter()
        .filter(|z| (z.norm() - 1.034_996_6).abs() < 1e-6)
        .count();
    assert_eq!(outside, 2, "the conjugate pair at 1.035");
    let min = design(16, 15, FilterPhase::Minimum, 14.0, 1.0);
    let worst = crate::upsampling::minphase::zeros(&min)
        .unwrap()
        .iter()
        .map(|z| z.norm())
        .fold(0.0, f64::max);
    assert!(
        worst < 1.0 + 1e-8,
        "15-tap result: largest zero radius {worst}"
    );
}

#[test]
fn minimum_phase_failures_are_errors_not_fallbacks() {
    use crate::upsampling::minphase::{Contract, MinimumPhaseError, minimum_phase};
    let contract = Contract {
        kaiser_beta: 8.0,
        stopband_edge: 0.3,
    };
    assert_eq!(
        minimum_phase(&[f64::NAN, 1.0], &contract).unwrap_err(),
        MinimumPhaseError::BadInput
    );
    assert_eq!(
        minimum_phase(&[0.0; 8], &contract).unwrap_err(),
        MinimumPhaseError::BadInput
    );
    // Beta 40 is outside the supported range (the daemon rejects it): the
    // twin cannot be 25 dB under A = 371.7 dB in f64, on either path.
    for taps in [512usize, 4096] {
        let d = UpsamplerDesign {
            ratio: 4,
            taps,
            phase: FilterPhase::Minimum,
            kaiser_beta: 40.0,
            cutoff: 1.0,
            phase_mix: 1.0,
            preserve_samples: false,
            window: audivane_protocol::WindowKind::Kaiser,
            taper: 0.25,
        };
        let err = try_design_kernel(&d).unwrap_err();
        assert!(
            err.to_string()
                .contains("could not be designed to tolerance"),
            "{taps}: {err}"
        );
        assert!(Upsampler::try_new(&d, 2, 256).is_err());
        let cfg = ManualConfig {
            target: audivane_protocol::RateTarget::Ratio(4),
            taps,
            phase: FilterPhase::Minimum,
            kaiser_beta: 40.0,
            cutoff: 1.0,
            cutoff_mode: CutoffMode::Fraction,
            ..Default::default()
        };
        let msg = measure_upsampler(&cfg, 48_000).unwrap_err();
        assert!(msg.contains("minimum-phase"), "{msg}");
    }
}

#[test]
fn upsampler_ratio_1_is_bit_exact() {
    let d = UpsamplerDesign {
        ratio: 1,
        taps: 256,
        phase: FilterPhase::Linear,
        kaiser_beta: 14.0,
        cutoff: 1.0,
        phase_mix: 1.0,
        preserve_samples: false,
        window: audivane_protocol::WindowKind::Kaiser,
        taper: 0.25,
    };
    let mut up = Upsampler::new(&d, 2, 128);
    assert_eq!(up.ratio(), 1);
    assert_eq!(up.latency_out_frames(), 0);

    let mut seed = 11u64;
    let in0: Vec<f64> = (0..73).map(|_| lcg(&mut seed)).collect();
    let in1: Vec<f64> = (0..73).map(|_| lcg(&mut seed)).collect();
    let mut out0 = vec![0.0; 73];
    let mut out1 = vec![0.0; 73];
    up.process(&[&in0, &in1], &mut [&mut out0, &mut out1]);
    assert_eq!(out0, in0);
    assert_eq!(out1, in1);
}

/// Zero-stuff `x` by `ratio` and convolve with `kernel` through one big
/// real FFT (first `x.len() * ratio` samples).
fn fft_zero_stuff_convolve(x: &[f64], kernel: &[f64], ratio: usize) -> Vec<f64> {
    let out_len = x.len() * ratio;
    let mut up = vec![0.0; out_len];
    for (i, &v) in x.iter().enumerate() {
        up[i * ratio] = v;
    }
    let nfft = (out_len + kernel.len()).next_power_of_two();
    let mut fft = RealFftPair::new(nfft);
    let sx = fft.forward_padded_scaled(&up, 1.0);
    let sh = fft.forward_padded_scaled(kernel, 1.0 / nfft as f64);
    let mut prod = SplitSpectrum::new(fft.spec_len());
    complex_mul_split(&mut prod, &sx, &sh);
    let mut y = vec![0.0; nfft];
    fft.inverse_from_split(&prod, &mut y);
    y.truncate(out_len);
    y
}

#[test]
fn upsampler_long_kernels_match_fft_reference() {
    // Polyphase branches longer than 65536 taps (where the convolver's
    // tail schedule has to be right), up to a 1.1M-tap kernel at 16x. The
    // upsampler is uniformly partitioned, so every partition must land
    // exactly `p * block_in` input frames late.
    for (ratio, taps, max_block, frames) in [
        (2usize, 140_001usize, 1000usize, 75_000usize),
        (16, 1_100_000, 512, 72_000),
    ] {
        let d = UpsamplerDesign {
            ratio,
            taps,
            phase: FilterPhase::Linear,
            kaiser_beta: 12.0,
            cutoff: 0.95,
            phase_mix: 1.0,
            preserve_samples: false,
            window: audivane_protocol::WindowKind::Kaiser,
            taper: 0.25,
        };
        let kernel = design_kernel(&d);
        assert!(kernel.len().div_ceil(ratio) > 65_536);
        let mut up = Upsampler::new(&d, 1, max_block);
        let lat = up.block_latency_out_frames();
        let mut seed = taps as u64;
        let mut x: Vec<f64> = (0..frames).map(|_| lcg(&mut seed)).collect();
        x.resize(frames + lat / ratio + 1, 0.0);

        let mut y = Vec::with_capacity(x.len() * ratio);
        let mut out = vec![0.0; max_block * ratio];
        let mut offset = 0;
        let mut step = 0usize;
        while offset < x.len() {
            let chunk = [max_block, 1, 333, max_block / 2 + 1][step % 4].min(x.len() - offset);
            step += 1;
            up.process(
                &[&x[offset..offset + chunk]],
                &mut [&mut out[..chunk * ratio]],
            );
            y.extend_from_slice(&out[..chunk * ratio]);
            offset += chunk;
        }

        let expected = fft_zero_stuff_convolve(&x[..frames], &kernel, ratio);
        let peak = expected.iter().fold(1.0f64, |m, v| m.max(v.abs()));
        let mut max_err = y[..lat].iter().fold(0.0f64, |m, v| m.max(v.abs()));
        for i in 0..frames * ratio {
            max_err = max_err.max((y[i + lat] - expected[i]).abs());
        }
        assert!(
            max_err <= 1e-12 * peak,
            "ratio {ratio}, taps {taps}: max_err {max_err:.3e} (peak {peak:.2})"
        );
    }
}

/// Run `x` through `up` (one channel) in calls of varying size: full
/// blocks, 1, odd, 0, random.
fn run_varying(up: &mut Upsampler, x: &[f64], max_block: usize, seed: u64) -> Vec<f64> {
    let r = up.ratio;
    let mut seed = seed;
    let mut y = Vec::with_capacity(x.len() * r);
    let mut out = vec![0.0; max_block * r];
    let (mut offset, mut step) = (0, 0usize);
    while offset < x.len() {
        let n = match step % 6 {
            0 => max_block,
            1 => 1,
            2 => 0,
            3 => (max_block / 2) | 1,
            _ => (((lcg(&mut seed) + 1.0) * 0.5 * max_block as f64) as usize).clamp(1, max_block),
        }
        .min(x.len() - offset);
        step += 1;
        up.process(&[&x[offset..offset + n]], &mut [&mut out[..n * r]]);
        y.extend_from_slice(&out[..n * r]);
        offset += n;
    }
    y
}

/// A kernel short enough for one stage runs the uniformly partitioned
/// engine unchanged, bit for bit (its latency too).
#[test]
fn short_kernels_run_the_uniform_engine_bit_for_bit() {
    let mut seed = 21u64;
    for (ratio, per_branch, max_block) in [
        (2usize, 8192usize, 512usize),
        (16, 8192, 1024),
        (64, 4096, 512),
        (3, 20 * 1024, 1024),
    ] {
        let kernel: Vec<f64> = (0..per_branch * ratio)
            .map(|_| lcg(&mut seed) * 0.01)
            .collect();
        let mut up = Upsampler::from_kernel(&kernel, ratio, 17, 1, max_block);
        let mut uni = Upsampler::from_kernel_uniform(&kernel, ratio, 17, 1, max_block);
        assert_eq!(
            up.stages().len(),
            1,
            "x{ratio} {per_branch}: {:?}",
            up.stages()
        );
        assert_eq!(up.latency_out_frames(), uni.latency_out_frames());
        let x: Vec<f64> = (0..3 * per_branch).map(|_| lcg(&mut seed)).collect();
        let a = run_varying(&mut up, &x, max_block, 1);
        let b = run_varying(&mut uni, &x, max_block, 1);
        assert!(a.iter().zip(&b).all(|(p, q)| p.to_bits() == q.to_bits()));
    }
}

/// Sparse inputs around the callback boundary have an independent
/// scalar-convolution reference through the complete long tail.
#[test]
fn long_kernels_on_tail_stages_match_the_reference() {
    let mut seed = 77u64;
    for (ratio, per_branch, max_block) in [
        (16usize, 70_000usize, 512usize),
        (3, 300_000, 1024),
        (64, 40_000, 1024),
        (4, 140_000, 2048),
    ] {
        let taps = per_branch * ratio;
        let kernel = (0..taps)
            .map(|i| lcg(&mut seed) * (-(i as f64) / taps as f64 * 3.0).exp())
            .collect::<Vec<_>>();
        let mut up = Upsampler::from_kernel(&kernel, ratio, 0, 1, max_block);
        let uniform = Upsampler::from_kernel_uniform(&kernel, ratio, 0, 1, max_block);
        assert!(up.stages().len() > 1, "{:?}", up.stages());
        assert_eq!(up.latency_out_frames(), uniform.latency_out_frames());
        let delay = up.block_latency_out_frames();
        let frames = per_branch + 2 * max_block + delay.div_ceil(ratio);
        let mut input = vec![0.0; frames];
        let mut expected = vec![0.0; frames * ratio];
        for (frame, amplitude) in [(0, 0.8), (max_block - 1, -0.6), (max_block + 1, 0.4)] {
            input[frame] = amplitude;
            let first = delay + frame * ratio;
            for (&tap, sample) in kernel.iter().zip(&mut expected[first..first + taps]) {
                *sample += amplitude * tap;
            }
        }
        let actual = run_varying(&mut up, &input, max_block, ratio as u64);
        assert_eq!(actual.len(), expected.len());
        let peak = expected.iter().fold(0.0_f64, |peak, x| peak.max(x.abs()));
        assert!(peak > 0.1);
        let error = actual.iter().zip(&expected).fold(0.0_f64, |error, (a, b)| {
            assert!(a.is_finite());
            error.max((a - b).abs())
        });
        assert!(
            error <= 1e-12 * peak,
            "x{ratio}: {error:.3e} of peak {peak:.3}"
        );
    }
}

/// Long kernels on non-uniform partitions against one big FFT
/// convolution of the zero-stuffed input: at most 1e-12 of the output
/// peak (-240 dB; measured about -290 dB), with the latency of the
/// uniform engine. Covers a non-power-of-two ratio, the output buffer
/// cap at x64, every chunk size and both base blocks.
#[cfg(feature = "qualification")]
#[test]
fn qualification_long_kernels_match_dense_fft_convolution() {
    let mut seed = 77u64;
    for (ratio, per_branch, max_block, frames) in [
        (16usize, 70_000usize, 512usize, 150_000usize),
        (3, 300_000, 1024, 330_000),
        (64, 40_000, 1024, 60_000),
        (4, 140_000, 2048, 170_000),
    ] {
        let kernel: Vec<f64> = (0..per_branch * ratio)
            .map(|i| lcg(&mut seed) * (-(i as f64) / (per_branch * ratio) as f64 * 3.0).exp())
            .collect();
        let mut up = Upsampler::from_kernel(&kernel, ratio, 0, 1, max_block);
        let uni = Upsampler::from_kernel_uniform(&kernel, ratio, 0, 1, max_block);
        assert!(up.stages().len() > 1, "{:?}", up.stages());
        assert_eq!(up.latency_out_frames(), uni.latency_out_frames());
        let lat = up.block_latency_out_frames();
        let mut x: Vec<f64> = (0..frames).map(|_| lcg(&mut seed)).collect();
        x.resize(frames + lat / ratio + 1, 0.0);
        let y = run_varying(&mut up, &x, max_block, ratio as u64);
        let expected = fft_zero_stuff_convolve(&x[..frames], &kernel, ratio);
        let peak = expected.iter().fold(1e-30f64, |m, v| m.max(v.abs()));
        let mut err = y[..lat].iter().fold(0.0f64, |m, v| m.max(v.abs()));
        for i in 0..frames * ratio {
            err = err.max((y[i + lat] - expected[i]).abs());
        }
        let db = 20.0 * (err / peak).max(1e-30).log10();
        eprintln!(
            "x{ratio} {per_branch}/branch, block {max_block}, {:?}: {db:.1} dB",
            up.stages()
        );
        assert!(err <= 1e-12 * peak, "x{ratio}: {err:.3e} of peak {peak:.3}");
    }
}

#[test]
fn reset_and_split_channels_keep_tail_stages_exact() {
    let mut seed = 8u64;
    let ratio = 4;
    let kernel: Vec<f64> = (0..ratio * 100_000)
        .map(|_| lcg(&mut seed) * 1e-2)
        .collect();
    let x: Vec<f64> = (0..140_000).map(|_| lcg(&mut seed)).collect();
    let mut fresh = Upsampler::from_kernel(&kernel, ratio, 0, 1, 512);
    let reference = run_varying(&mut fresh, &x, 512, 3);
    // Stopped mid-period of every stage, then reset.
    let mut up = Upsampler::from_kernel(&kernel, ratio, 0, 2, 512);
    let junk: Vec<f64> = (0..23_456).map(|_| lcg(&mut seed)).collect();
    let mut o = vec![0.0; 512 * ratio];
    let mut o2 = vec![0.0; 512 * ratio];
    for c in junk.chunks(500) {
        let n = c.len();
        up.process(&[c, c], &mut [&mut o[..n * ratio], &mut o2[..n * ratio]]);
    }
    up.reset();
    let mut lanes = up.split_channels();
    let again = run_varying(&mut lanes[1], &x, 512, 3);
    assert!(
        reference
            .iter()
            .zip(&again)
            .all(|(a, b)| a.to_bits() == b.to_bits())
    );
    // After a reset, zeros in give exact zeros out.
    lanes[0].reset();
    let z = run_varying(&mut lanes[0], &vec![0.0; 70_000], 512, 4);
    assert!(z.iter().all(|&v| v == 0.0));
}

#[test]
fn upsampler_matches_naive_zero_stuff_random_blocks() {
    for (ratio, taps, phase, max_block) in [
        (4, 300, FilterPhase::Linear, 64),
        (7, 513, FilterPhase::Minimum, 50),
        (16, 1200, FilterPhase::Linear, 128),
        (32, 1024, FilterPhase::Linear, 64),
    ] {
        let d = UpsamplerDesign {
            ratio,
            taps,
            phase,
            kaiser_beta: 12.0,
            cutoff: 0.95,
            phase_mix: 1.0,
            preserve_samples: false,
            window: audivane_protocol::WindowKind::Kaiser,
            taper: 0.25,
        };
        let kernel = design_kernel(&d);
        let mut up = Upsampler::new(&d, 2, max_block);
        let block_lat = up.block_latency_out_frames();
        let peak = kernel
            .iter()
            .enumerate()
            .fold(0, |b, (i, v)| if v.abs() > kernel[b].abs() { i } else { b });
        let expected_lat = match phase {
            FilterPhase::Linear => block_lat + (taps - 1) / 2,
            FilterPhase::Minimum | FilterPhase::Intermediate => block_lat + peak,
        };
        assert_eq!(up.latency_out_frames(), expected_lat);

        let total_in = 800usize;
        let pad_in = block_lat / ratio + 2;
        let mut seed = 500 + ratio as u64;
        let mut x0: Vec<f64> = (0..total_in).map(|_| lcg(&mut seed)).collect();
        let mut x1: Vec<f64> = (0..total_in).map(|_| lcg(&mut seed)).collect();
        x0.resize(total_in + pad_in, 0.0);
        x1.resize(total_in + pad_in, 0.0);

        let mut y0 = Vec::with_capacity((total_in + pad_in) * ratio);
        let mut y1 = Vec::with_capacity((total_in + pad_in) * ratio);

        let mut offset = 0usize;
        let mut step = 0usize;
        while offset < x0.len() {
            let rem = x0.len() - offset;
            let chunk = match step % 5 {
                0 => 0,
                1 => max_block.min(rem),
                2 => 1.min(rem),
                _ => (((lcg(&mut seed) + 1.0) * 0.5 * max_block as f64) as usize)
                    .clamp(1, max_block)
                    .min(rem),
            };
            step += 1;
            let mut o0 = vec![0.0; chunk * ratio];
            let mut o1 = vec![0.0; chunk * ratio];
            up.process(
                &[&x0[offset..offset + chunk], &x1[offset..offset + chunk]],
                &mut [&mut o0, &mut o1],
            );
            y0.extend_from_slice(&o0);
            y1.extend_from_slice(&o1);
            offset += chunk;
        }

        let exp0 = naive_zero_stuff_convolve(&x0[..total_in], &kernel, ratio);
        let exp1 = naive_zero_stuff_convolve(&x1[..total_in], &kernel, ratio);
        let mut max_err = 0.0_f64;
        for i in 0..block_lat {
            max_err = max_err.max(y0[i].abs()).max(y1[i].abs());
        }
        for i in 0..total_in * ratio {
            max_err = max_err
                .max((y0[i + block_lat] - exp0[i]).abs())
                .max((y1[i + block_lat] - exp1[i]).abs());
        }
        assert!(
            max_err <= 1e-12,
            "ratio={ratio}, taps={taps}: max_err={max_err:.3e}"
        );

        // Reset clears state.
        up.reset();
        let zeros = vec![0.0; max_block];
        let mut out0 = vec![0.0; max_block * ratio];
        let mut out1 = vec![0.0; max_block * ratio];
        for _ in 0..10 {
            up.process(&[&zeros, &zeros], &mut [&mut out0, &mut out1]);
            for &v in out0.iter().chain(out1.iter()) {
                assert_eq!(v, 0.0);
            }
        }
    }
}

#[test]
fn upsampler_4x_sine_spectral_images_below_minus_130_dbfs() {
    let d = UpsamplerDesign {
        ratio: 4,
        taps: 2048,
        phase: FilterPhase::Linear,
        kaiser_beta: 14.0,
        cutoff: 1.0,
        phase_mix: 1.0,
        preserve_samples: false,
        window: audivane_protocol::WindowKind::Kaiser,
        taper: 0.25,
    };
    let mut up = Upsampler::new(&d, 1, 512);
    let fs_in = 44_100.0;
    let fs_out = fs_in * 4.0;
    let n_fft = 16_384usize;
    // Coherent bin near 1 kHz inside the 16384-sample output FFT window.
    let bin = ((1000.0 * n_fft as f64) / fs_out).round() as usize;
    let f_tone = bin as f64 * fs_out / n_fft as f64;

    let settle_in = up.latency_out_frames() / 4 + 2048;
    let total_in = settle_in + n_fft / 4;
    let input: Vec<f64> = (0..total_in)
        .map(|n| (2.0 * PI * f_tone * (n as f64) / fs_in).sin())
        .collect();

    let mut output = vec![0.0; total_in * 4];
    for (in_chunk, out_chunk) in input.chunks(512).zip(output.chunks_mut(512 * 4)) {
        up.process(&[in_chunk], &mut [out_chunk]);
    }

    let start = output.len() - n_fft;
    let segment = &output[start..];
    let mut fft = RealFftPair::new(n_fft);
    let mut spec = vec![Complex64::new(0.0, 0.0); fft.spec_len()];
    fft.forward_padded_complex(segment, &mut spec);

    let fund_mag = spec[bin].norm();
    let mut max_spur_db = f64::NEG_INFINITY;
    for (k, c) in spec.iter().enumerate() {
        if k == bin {
            continue;
        }
        let rel_db = lin_to_db((c.norm() / fund_mag).max(1e-18));
        max_spur_db = max_spur_db.max(rel_db);
    }
    assert!(
        max_spur_db <= -130.0,
        "spectral image too high: {max_spur_db:.2} dBFS"
    );
}

fn response_config(ratio: u32, taps: usize, phase: FilterPhase) -> ManualConfig {
    ManualConfig {
        target: audivane_protocol::RateTarget::Ratio(ratio),
        taps,
        phase,
        kaiser_beta: 14.0,
        cutoff: 1.0,
        cutoff_mode: CutoffMode::Fraction,
        ..Default::default()
    }
}

#[test]
fn upsampler_response_matches_the_design() {
    let cfg = response_config(4, 4096, FilterPhase::Linear);
    let response = upsampler_response(&cfg, 44_100).expect("response");
    assert_eq!(response.source_rate, 44_100);
    assert_eq!(response.output_rate, 176_400);
    assert_eq!(response.ratio, 4);
    assert_eq!(response.taps, 4096);
    assert_eq!(response.phase, FilterPhase::Linear);
    assert!(
        response.passband_ripple_db < 0.01,
        "passband ripple {} dB",
        response.passband_ripple_db
    );
    // With cutoff 1.0 the -3 dB point sits at the source Nyquist.
    let nyquist = 44_100.0 / 2.0;
    assert!(
        (response.minus_3_db_hz - nyquist).abs() < 250.0,
        "-3 dB at {} Hz, expected ~{nyquist} Hz",
        response.minus_3_db_hz
    );
    assert!(response.minus_0_1_db_hz < response.minus_3_db_hz);
    assert!(
        response.stopband_atten_db > 100.0,
        "stopband only {:.1} dB",
        response.stopband_atten_db
    );
    assert!(response.stopband_start_hz >= nyquist - 1.0);
    assert!(response.stopband_start_hz <= response.output_rate as f64 / 2.0);
    assert!(!response.impulse.is_empty() && response.impulse.len() <= 256);
    assert!(response.impulse_peak < response.impulse.len());
    assert_eq!(response.impulse.len(), 256);
    assert!(response.latency_samples > 0);

    // The -3 dB point follows the cutoff fraction.
    let mut apodized = cfg.clone();
    apodized.cutoff = 0.95;
    let response = upsampler_response(&apodized, 44_100).expect("response");
    let expected = 0.95 * nyquist;
    assert!(
        (response.minus_3_db_hz - expected).abs() < 300.0,
        "cutoff 0.95: -3 dB at {} Hz, expected ~{expected} Hz",
        response.minus_3_db_hz
    );
    assert_eq!(response.freqs_hz.len(), response.magnitude_db.len());
    assert!(response.freqs_hz.windows(2).all(|w| w[0] < w[1]));
    assert!(response.freqs_hz.iter().all(|f| f.is_finite() && *f >= 0.0));
}

#[test]
fn stopband_attenuation_is_an_envelope_of_a_dense_search() {
    assert_stopband_envelope(16, 65_536, FilterPhase::Minimum, 20.0);
}

#[cfg(feature = "qualification")]
#[test]
fn qualification_stopband_attenuation_envelopes_dense_searches() {
    assert_stopband_envelope(16, 65_536, FilterPhase::Minimum, 20.0);
    assert_stopband_envelope(4, 16_385, FilterPhase::Linear, 14.0);
    assert_stopband_envelope(2, 4_097, FilterPhase::Minimum, 8.0);
}

fn assert_stopband_envelope(ratio: u32, taps: usize, phase: FilterPhase, beta: f64) {
    // Review finding: the 16k-point stats grid missed sidelobe peaks, so
    // the summary claimed ~2 dB more than the response's own direct
    // evaluation. Now the summary must bound a dense direct search.
    let cfg = ManualConfig {
        target: audivane_protocol::RateTarget::Ratio(ratio),
        taps,
        phase,
        kaiser_beta: beta,
        cutoff: 1.0,
        cutoff_mode: CutoffMode::NyquistStop,
        ..Default::default()
    };
    let m = measure_upsampler(&cfg, 48_000).expect("measure");
    let rate = f64::from(m.output_rate());
    let start = m.response.stopband_start_hz / rate;
    let (f, db) = dense_peak_above(&m.impulse, m.gain, start);
    assert!(
        db <= -m.response.stopband_atten_db + 1.0e-4,
        "x{ratio} {taps} {phase:?} beta {beta}: {db:.5} dB at {:.4} Hz above the \
             reported -{:.5} dB",
        f * rate,
        m.response.stopband_atten_db
    );
}

#[test]
fn block_fft_stopband_is_the_image_band_not_the_passband_edge() {
    // A block FFT's brick wall keeps the source Nyquist bin at passband
    // level, so the measured response there is only about 1 dB down. Its
    // stopband starts where the images do, 1.1x the source Nyquist, and
    // the images are 70 dB down there (95 for the large block), not 1 dB.
    for preset in ["block_fft", "block_fft_fast"] {
        let cfg = UpsamplerConfig {
            target: audivane_protocol::RateTarget::Ratio(4),
            preset: Some(preset.into()),
            design: None,
        };
        let response = super::upsampler_response(&cfg, 44_100).expect("response");
        assert!(
            (response.stopband_start_hz - 1.1 * 22_050.0).abs() < 1.0,
            "{preset}: stopband starts at {} Hz",
            response.stopband_start_hz
        );
        assert!(
            (65.0..80.0).contains(&response.stopband_atten_db),
            "{preset}: stopband attenuation {:.1} dB",
            response.stopband_atten_db
        );
    }
}

#[test]
fn upsampler_response_minimum_phase_has_the_same_magnitude() {
    let linear = upsampler_response(&response_config(4, 4096, FilterPhase::Linear), 48_000)
        .expect("linear response");
    let minimum = upsampler_response(&response_config(4, 4096, FilterPhase::Minimum), 48_000)
        .expect("minimum response");
    assert_eq!(linear.freqs_hz, minimum.freqs_hz);
    // The two phases share the passband magnitude. Deep in the stopband
    // the f64 noise floors differ, so compare the audible range and the
    // stopband attenuation rather than individual -150 dB bins.
    let passband_top = 0.9 * 48_000.0 / 2.0;
    let max_pass_diff = linear
        .freqs_hz
        .iter()
        .zip(&linear.magnitude_db)
        .zip(&minimum.magnitude_db)
        .filter(|((freq, _), _)| **freq <= passband_top)
        .map(|((_, a), b)| (a - b).abs())
        .fold(0.0_f64, f64::max);
    assert!(
        max_pass_diff < 0.01,
        "min-phase passband magnitude differs by {max_pass_diff:.6} dB"
    );
    assert!(
        (minimum.passband_ripple_db - linear.passband_ripple_db).abs() < 0.01,
        "ripple {} vs {}",
        minimum.passband_ripple_db,
        linear.passband_ripple_db
    );
    assert!(
        minimum.stopband_atten_db > 100.0,
        "min-phase stopband {:.1} dB",
        minimum.stopband_atten_db
    );
    assert!(
        (minimum.stopband_atten_db - linear.stopband_atten_db).abs() < 3.0,
        "stopband {} vs {} dB",
        minimum.stopband_atten_db,
        linear.stopband_atten_db
    );
}

/// Worst level (dB re `gain`) of `h` from `f_lo` (cycles per sample) to
/// half the sample rate, independently of the production summary: every
/// local maximum of a 16x oversampled FFT (8x from 256k taps, 4x from 1M)
/// within 20 dB of the highest (at most 256, 64 from 256k taps) is
/// refined by golden-section search on direct evaluations over its two
/// neighbouring bins, and `f_lo` itself is evaluated. Returns `(f, dB)`.
fn dense_peak_above(h: &[f64], gain: f64, f_lo: f64) -> (f64, f64) {
    let (oversample, max_cands) = match h.len() {
        0..=262_143 => (16, 256),
        262_144..=1_048_575 => (8, 64),
        _ => (4, 64),
    };
    let nfft = (h.len() * oversample).next_power_of_two().max(4096);
    let mag = magnitude_spectrum(h, nfft);
    let max_bin = mag.len() - 1;
    let first = ((f_lo * nfft as f64).ceil() as usize).min(max_bin);
    let top = mag[first..].iter().copied().fold(0.0_f64, f64::max);
    let mut cands: Vec<usize> = (first..=max_bin)
        .filter(|&k| {
            mag[k] >= top * 0.1
                && (k == first || mag[k] >= mag[k - 1])
                && (k == max_bin || mag[k] >= mag[k + 1])
        })
        .collect();
    cands.sort_by(|a, b| mag[*b].total_cmp(&mag[*a]));
    cands.truncate(max_cands);
    let db = |m: f64| lin_to_db((m / gain).max(1.0e-30));
    let mut best = (f_lo, db(dft_magnitudes(h, 1.0, &[f_lo])[0]));
    for k in cands {
        let mut lo = ((k as f64 - 1.0) / nfft as f64).max(f_lo);
        let mut hi = ((k as f64 + 1.0) / nfft as f64).min(0.5);
        // 16 iterations narrow the bin to 8.5e-4 of it, far under the
        // 0.02 dB tolerances.
        for _ in 0..16 {
            let a = lo + (hi - lo) * 0.381_966_011_250_105_1;
            let b = lo + (hi - lo) * 0.618_033_988_749_894_9;
            let v = dft_magnitudes(h, 1.0, &[a, b]);
            if v[0] > v[1] {
                hi = b;
            } else {
                lo = a;
            }
        }
        let f = 0.5 * (lo + hi);
        let v = db(dft_magnitudes(h, 1.0, &[f])[0]);
        if v > best.1 {
            best = (f, v);
        }
    }
    best
}

#[test]
fn nyquist_stop_feasibility_and_shift() {
    assert_eq!(nyquist_stop_cutoff(16_384, 1, 14.0), 1.0);
    assert_eq!(nyquist_stop_check(16_384, 1, 14.0), Ok(1.0));
    // A clamp example: 64 taps x16 beta 20 cannot stop at Nyquist
    // (cutoff 0.5 would leave -6.96 dB there).
    let err = nyquist_stop_check(64, 16, 20.0).unwrap_err();
    let min = nyquist_stop_min_taps(16, 20.0).unwrap();
    assert_eq!(
        err,
        NyquistStopError::TooShort {
            taps: 64,
            min_taps: min,
            ratio: 16
        }
    );
    assert!(err.to_string().contains("only guaranteed from"), "{err}");
    assert!(nyquist_stop_check(min, 16, 20.0).unwrap() >= NYQUIST_STOP_MIN_CUTOFF);
    assert!(nyquist_stop_check(min - 1, 16, 20.0).is_err());
    assert!(err.to_string().contains(&min.to_string()));
    assert!(matches!(
        nyquist_stop_check(65_536, 4, 4.0),
        Err(NyquistStopError::Beta(_))
    ));
    assert!(matches!(
        nyquist_stop_check(65_536, 4, 25.0),
        Err(NyquistStopError::Beta(_))
    ));
    assert_eq!(nyquist_stop_min_taps(4, 30.0), None);
    // Shared with app/src/lib/upsampling/upsamplerLimits.ts (see its test).
    for &(ratio, beta, expect) in &[
        (2usize, 8.0_f64, 32usize),
        (16, 14.0, 433),
        (32, 20.0, 1254),
        (32, 24.0, 1653),
        (16, 5.0, 157),
    ] {
        assert_eq!(
            nyquist_stop_min_taps(ratio, beta),
            Some(expect),
            "x{ratio} beta {beta}"
        );
    }

    // 1M taps at 48 kHz, beta 14: the cutoff shift below Nyquist.
    let c16 = nyquist_stop_cutoff(1_048_576, 16, 14.0);
    let c2 = nyquist_stop_cutoff(1_048_576, 2, 14.0);
    assert!(c16 > 0.99 && c16 < 1.0 && c2 > c16 && c2 < 1.0);
    let shift16_hz = (1.0 - c16) * 24_000.0;
    assert!((shift16_hz - 3.88).abs() < 0.01, "shift16={shift16_hz}");
}

// ------------------------------------------------------------ band mode

fn band(pe: f64, se: f64, a: f64) -> BandSpec {
    BandSpec {
        passband_end: pe,
        passband_end_hz: None,
        stopband_start: se,
        attenuation_db: a,
    }
}

#[test]
fn band_design_scales_with_the_ratio_and_rejects_bad_specs() {
    let spec = band(0.9, 1.0, 140.0);
    let t2 = band_design(&spec, 2).unwrap().taps as f64;
    let t16 = band_design(&spec, 16).unwrap().taps as f64;
    // Same duration at every ratio: 8x the taps for 8x the rate.
    assert!((t16 / t2 - 8.0).abs() < 0.05, "{t2} {t16}");
    assert!(band_design(&band(0.9, 0.9, 140.0), 4).is_err());
    // Under 0.5 only while the half transition stays calibrated (a
    // resolved passband end in Hz; the field bounds keep fractions at
    // 0.5 and up).
    assert!(band_design(&band(0.4, 1.5, 140.0), 4).is_err());
    assert!(band_design(&band(0.4, 0.9, 140.0), 4).is_ok());
    assert!(band_design(&band(1.01, 1.2, 140.0), 4).is_err());
    assert!(band_design(&band(0.9, 1.6, 140.0), 4).is_err());
    assert!(band_design(&band(0.9, 1.0, 40.0), 4).is_err());
    assert!(band_design(&band(0.9, 1.0, 230.0), 4).is_err());
    assert!(band_design(&band(f64::NAN, 1.0, 140.0), 4).is_err());
    let cfg = ManualConfig {
        target: audivane_protocol::RateTarget::Ratio(4),
        cutoff_mode: CutoffMode::Band,
        band: spec,
        ..Default::default()
    };
    let d = UpsamplerDesign::try_from_config(&cfg, 4).unwrap();
    let b = band_design(&spec, 4).unwrap();
    assert_eq!(
        (d.taps, d.kaiser_beta, d.cutoff),
        (b.taps, b.kaiser_beta, b.cutoff)
    );
}

// ---------------------------------------------------- intermediate phase

// ---------------------------------------------------- keep the samples

#[test]
fn preserve_samples_passes_the_input_through() {
    for (ratio, taps) in [(2usize, 4096usize), (8, 65_536), (16, 8191), (3, 1000)] {
        let d = UpsamplerDesign {
            preserve_samples: true,
            ..UpsamplerDesign::linear(ratio, taps, 14.0, 1.0)
        };
        let h = design_kernel(&d);
        assert_eq!(h.len() % 2, 1, "odd length");
        assert_eq!(h.len(), if taps % 2 == 0 { taps - 1 } else { taps });
        let c = (h.len() - 1) / 2;
        assert_eq!(h[c], 1.0);
        for k in (ratio..=c).step_by(ratio) {
            assert_eq!((h[c - k], h[c + k]), (0.0, 0.0));
        }
        // Through the real (FFT) upsampler, the input samples come back.
        let mut up = Upsampler::new(&d, 1, 512);
        let delay = up.latency_out_frames();
        let mut seed = 11u64;
        let n_in = 512 * 8 + delay / ratio + 2;
        let x: Vec<f64> = (0..n_in).map(|_| lcg(&mut seed)).collect();
        let mut y = vec![0.0; n_in * ratio];
        for (xi, yi) in x.chunks(512).zip(y.chunks_mut(512 * ratio)) {
            up.process(&[xi], &mut [yi]);
        }
        let mut worst = 0.0_f64;
        for (n, &xn) in x.iter().enumerate() {
            if let Some(&yn) = y.get(n * ratio + delay) {
                worst = worst.max((yn - xn).abs());
            }
        }
        assert!(worst < 1e-12, "x{ratio} {taps} taps: worst {worst:e}");
    }
}

// ------------------------------------------------------ Gaussian window

use audivane_protocol::RateTarget;

fn rational_cfg(target: RateTarget, taps: usize, mode: CutoffMode) -> ManualConfig {
    ManualConfig {
        target,
        taps,
        taps_unit: audivane_protocol::TapsUnit::Input,
        kaiser_beta: 14.0,
        cutoff: 0.95,
        cutoff_mode: mode,
        ..ManualConfig::default()
    }
}

#[test]
fn rational_designs_put_the_band_edge_at_the_lower_nyquist() {
    // Upsampling 44.1k -> 48k: the edge is the source Nyquist.
    let up = UpsamplerDesign::try_for_ratio(
        &rational_cfg(RateTarget::Rate(48_000), 100, CutoffMode::Fraction),
        RateRatio::new(160, 147),
    )
    .unwrap();
    assert_eq!((up.ratio, up.taps), (160, 16_000));
    // Decimation 96k -> 48k: the same shape as x2 from 48k, `taps`
    // input frames long.
    let cfg = rational_cfg(RateTarget::Rate(48_000), 100, CutoffMode::NyquistStop);
    let down = UpsamplerDesign::try_for_ratio(&cfg, RateRatio::new(1, 2)).unwrap();
    let x2 = UpsamplerDesign::try_from_config(
        &ManualConfig {
            taps: 100,
            taps_unit: audivane_protocol::TapsUnit::Output,
            ..cfg.clone()
        },
        2,
    )
    .unwrap();
    assert_eq!((down.ratio, down.taps), (2, 100));
    assert_eq!(down.cutoff, x2.cutoff);
    // The decimation kernel is the x2 kernel at half the gain (one
    // branch).
    let k = try_design_kernel_for(&down, RateRatio::new(1, 2)).unwrap();
    let k2 = try_design_kernel(&x2).unwrap();
    for (a, b) in k.iter().zip(&k2) {
        assert!((a - 0.5 * b).abs() < 1e-15);
    }
    assert!((k.iter().sum::<f64>() - 1.0).abs() < 1e-12);
    // Integer ratios are untouched.
    let cfg = rational_cfg(RateTarget::Ratio(4), 100, CutoffMode::Fraction);
    assert_eq!(
        UpsamplerDesign::try_for_ratio(&cfg, RateRatio::integer(4)).unwrap(),
        UpsamplerDesign::try_from_config(&cfg, 4).unwrap()
    );
}
