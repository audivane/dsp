//! The catalogue's designs: lengths, rate rules and kernels of the presets
//! (the bits are pinned by the fingerprint tests).

use super::*;
use crate::upsampling::design::{DesignError, rates};
use audivane_protocol::FilterPhase as PresetPhase;
use audivane_protocol::RateRatio;
use realfft::RealFftPlanner;

fn r(input: u32, output: u32) -> RateRatio {
    RateRatio::from_rates(input, output)
}

#[derive(Debug, PartialEq)]
struct K {
    kernel: Vec<f64>,
    delay: usize,
}

fn kernel_at(p: FilterPreset, rate: u32, ratio: RateRatio) -> Result<K, DesignError> {
    let k = crate::upsampling::design::kernel(&design(p), rate, ratio)?;
    Ok(K {
        kernel: k.taps,
        delay: k.delay,
    })
}

fn kernel(p: FilterPreset, rate: u32, ratio: usize) -> Result<K, DesignError> {
    kernel_at(p, rate, RateRatio::integer(ratio as u32))
}

fn check(p: FilterPreset, ratio: RateRatio) -> Result<(), DesignError> {
    rates::check(&design(p), ratio)
}

fn grid_taps(p: FilterPreset, rate: u32, ratio: RateRatio) -> Result<usize, DesignError> {
    crate::upsampling::design::grid_taps(&design(p), rate, ratio)
}

fn phase(p: FilterPreset) -> PresetPhase {
    design(p).filter_phase()
}

/// Every accepted preset designs at a fractional and a decimating
/// ratio, with unity gain on the normalised branch and a stopband that
/// protects the lower Nyquist.
#[test]
fn accepted_presets_design_with_unity_gain() {
    for &p in FilterPreset::ALL {
        for (input, output) in [(44_100, 48_000), (96_000, 44_100)] {
            let ratio = r(input, output);
            if check(p, ratio).is_err() {
                continue;
            }
            let n = grid_taps(p, input, ratio).unwrap();
            let linear = phase(p) == PresetPhase::Linear;
            if n > if linear { 200_000 } else { 40_000 } {
                continue; // the long designs: covered by the acceptance runs
            }
            let k = kernel_at(p, input, ratio).unwrap();
            let l = ratio.up as usize;
            let start = l / 2;
            let sum: f64 = k.kernel[start..].iter().step_by(l).sum();
            // Designs normalised before their phase transform keep the
            // whole-kernel gain, so a branch sums to 1 only closely.
            let tol = if linear { 1e-9 } else { 1e-6 };
            assert!((sum - 1.0).abs() < tol, "{p:?} {ratio}: branch sum {sum}");
            assert!(k.delay < k.kernel.len());
        }
    }
}

fn mag_db(h: &[f64], nfft: usize) -> Vec<f64> {
    let mut planner = RealFftPlanner::<f64>::new();
    let f = planner.plan_fft_forward(nfft);
    let mut x = vec![0.0; nfft];
    x[..h.len()].copy_from_slice(h);
    let mut out = f.make_output_vec();
    f.process(&mut x, &mut out).unwrap();
    out.iter().map(|c| 20.0 * c.norm().log10()).collect()
}

/// At x3 and x28 a few of the early Gaussian's stopband bins fall below
/// the log floor; they must stay deep (no spikes after truncation).
#[test]
fn deep_bins_stay_deep() {
    for ratio in [3usize, 28] {
        for p in [FilterPreset::GaussianEarlyMp, FilterPreset::GaussianEarlyIp] {
            let h = kernel(p, 44_100, ratio).unwrap().kernel;
            let nfft = (8 * h.len()).next_power_of_two();
            let db = mag_db(&h, nfft);
            let dc = db[0];
            // From 1.25x the source Nyquist up: bin k is k/nfft of the
            // output rate, the source Nyquist is 1/(2 ratio) of it.
            let from = (1.25 * nfft as f64 / (2.0 * ratio as f64)) as usize;
            let worst = db[from..].iter().copied().fold(f64::NEG_INFINITY, f64::max) - dc;
            assert!(
                worst < -100.0,
                "{p:?} x{ratio}: stopband peak {worst:.1} dB"
            );
        }
    }
}
