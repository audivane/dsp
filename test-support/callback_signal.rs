use rustfft::{FftPlanner, num_complex::Complex};
use std::f64::consts::TAU;

// Same generator and RMS scaling as bench_harmonics_circuit.
pub fn music(rate: f64, frames: usize) -> Vec<f64> {
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    let (mut a, mut b, mut c) = (0.0, 0.0, 0.0);
    let [ka, kb, kc] = [40.0, 400.0, 4000.0].map(|hz| 1.0 - (-TAU * hz / rate).exp());
    let mut samples: Vec<_> = (0..frames)
        .map(|_| {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            let white = ((seed >> 11) as f64 / (1u64 << 53) as f64) * 2.0 - 1.0;
            a += ka * (white - a);
            b += kb * (white - b);
            c += kc * (white - c);
            4.0 * a + 1.3 * b + 0.4 * c + 0.05 * white
        })
        .collect();
    let rms = (samples.iter().map(|v| v * v).sum::<f64>() / frames as f64).sqrt();
    let gain = 10f64.powf(-14.0 / 20.0) / rms;
    for sample in &mut samples {
        *sample = (*sample * gain).clamp(-1.0, 1.0);
    }
    samples
}

// Advance every positive frequency by 90 degrees, with the conjugate rotation
// on negative frequencies to keep the signal real. Zero-pad the FFT so the
// end of the record is separated from the start in the circular transform.
pub fn quadrature(samples: &[f64]) -> Vec<f64> {
    let len = (samples.len() + 1).next_power_of_two() * 2;
    let mut spectrum = vec![Complex::default(); len];
    for (bin, &sample) in spectrum.iter_mut().zip(samples) {
        bin.re = sample;
    }
    let mut fft = FftPlanner::new();
    fft.plan_fft_forward(len).process(&mut spectrum);
    spectrum[0] = Complex::default();
    spectrum[len / 2] = Complex::default();
    for (k, bin) in spectrum.iter_mut().enumerate().skip(1) {
        *bin *= Complex::new(0.0, if k < len / 2 { 1.0 } else { -1.0 });
    }
    fft.plan_fft_inverse(len).process(&mut spectrum);
    spectrum[..samples.len()]
        .iter()
        .map(|bin| bin.re / len as f64)
        .collect()
}
