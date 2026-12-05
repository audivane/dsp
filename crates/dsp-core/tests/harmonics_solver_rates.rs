//! Qualify the playback SRC and circuit together at a fixed DAC rate.

#[path = "common/harmonics_wiring.rs"]
mod wiring;

use audivane_dsp_core::Stage;
use audivane_dsp_core::harmonics::Harmonics;
use audivane_dsp_core::harmonics_circuit::SolveStats;
use audivane_dsp_core::resample::{Upsampler, UpsamplerDesign};
use audivane_protocol::{
    CircuitSolverRate, HarmonicsConfig, HarmonicsDeviceKind, circuit_preset, harmonics_system,
};
use rustfft::{FftPlanner, num_complex::Complex64};
use std::f64::consts::TAU;

const BLOCK: usize = 256;

#[derive(Clone, Copy, Debug)]
enum Signal {
    Tone,
    TwoTone,
    Music,
    Silence,
}

impl Signal {
    fn at(self, t: f64) -> f64 {
        let sin = |f: f64| (TAU * f * t).sin();
        match self {
            Self::Tone => sin(20_000.0),
            Self::TwoTone => 0.5 * (sin(9_700.0) + sin(19_100.0)),
            Self::Music => {
                // Deterministic music-like mix with a bass pulse, sustained
                // midrange partials and a decaying treble transient.
                let beat = (8.0 * t).fract();
                let bass = (0.29 * sin(55.0) + 0.13 * sin(110.0)) * (-3.0 * beat).exp();
                let mid = 0.15 * sin(440.0) + 0.08 * sin(1_310.0) + 0.04 * sin(3_170.0);
                let treble = (0.10 * sin(7_300.0) + 0.07 * sin(17_700.0)) * (-11.0 * beat).exp();
                let overload = if (0.25..0.38).contains(&t) { 4.0 } else { 1.0 };
                (overload * (bass + mid + treble)).clamp(-1.0, 1.0)
            }
            Self::Silence => 0.0,
        }
    }
}

fn config(preset: &str, tier: CircuitSolverRate) -> HarmonicsConfig {
    let system = if preset.starts_with("otl") {
        "tube_otl_headphone"
    } else {
        "tube_output_stage"
    };
    let mut config = harmonics_system(system).unwrap().to_config();
    let mut circuit = circuit_preset(preset).unwrap().circuit.clone();
    circuit.solver_rate = tier;
    for d in &mut config.devices {
        if let HarmonicsDeviceKind::Amplifier(amp) = &mut d.kind {
            amp.circuit = Some(Box::new(circuit.clone()));
        }
    }
    config
}

fn render(
    preset: &str,
    tier: CircuitSolverRate,
    source: usize,
    ratio: usize,
    leaky: bool,
    signal: Signal,
    keep: usize,
) -> (Vec<f64>, SolveStats) {
    let rate = source * ratio;
    // The leaky kernel leaves an image of the treble tone within the
    // low solver's input passband (e.g. 28 kHz at 48 kHz source).
    let design = if leaky {
        UpsamplerDesign::linear(ratio, 4 * ratio + 1, 5.0, 1.0)
    } else {
        UpsamplerDesign::linear(ratio, 1024 * ratio + 1, 14.0, 0.95)
    };
    let mut up = (ratio > 1).then(|| Upsampler::new(&design, 1, BLOCK));
    let mut circuit = Harmonics::try_new(&config(preset, tier), rate as f64, 1).unwrap();
    let delay = circuit.latency_frames() + up.as_ref().map_or(0, Upsampler::latency_out_frames);
    let frames = (delay + keep).div_ceil(BLOCK * ratio);
    let mut input = [0.0; BLOCK];
    let mut block = vec![0.0; BLOCK * ratio];
    let mut result = Vec::with_capacity(frames * BLOCK * ratio);
    for i in 0..frames {
        for (j, sample) in input.iter_mut().enumerate() {
            *sample = signal.at((i * BLOCK + j) as f64 / source as f64);
        }
        if let Some(up) = &mut up {
            up.process(&[&input], &mut [&mut block]);
        } else {
            block.copy_from_slice(&input);
        }
        circuit.process(&mut [&mut block]);
        result.extend(&block);
    }
    let stats = circuit.last_circuit().unwrap().solve_stats();
    (result[delay..delay + keep].to_vec(), stats)
}

fn spectrum(samples: &[f64]) -> Vec<Complex64> {
    let n = samples.len();
    let mut bins: Vec<_> = samples
        .iter()
        .map(|&x| Complex64::from(x / n as f64))
        .collect();
    FftPlanner::new().plan_fft_forward(n).process(&mut bins);
    bins
}

fn db(x: f64) -> f64 {
    20.0 * x.max(1e-15).log10()
}

fn diff(a: &[Complex64], b: &[Complex64], end: usize) -> f64 {
    let level = (1..=end).map(|k| a[k].norm_sqr()).sum::<f64>();
    let error = (1..=end).map(|k| (a[k] - b[k]).norm_sqr()).sum::<f64>();
    db((error / level).sqrt())
}

fn tone_metrics(a: &[Complex64], b: &[Complex64], signal: Signal) -> (f64, f64, f64) {
    // One tenth of a second, so each bin is 10 Hz. Compare fundamentals
    // and signed products, and measure the largest other in-band bin.
    let (f1, f2, products): (_, _, &[usize]) = match signal {
        Signal::Tone => (2000, 2000, &[]),
        Signal::TwoTone => (970, 1910, &[30, 940, 1940]),
        _ => unreachable!(),
    };
    let peak = a[f1].norm().max(a[f2].norm());
    let gain = [f1, f2]
        .into_iter()
        .map(|f| db(b[f].norm() / a[f].norm()).abs())
        .fold(0.0, f64::max);
    let signed_delta = products
        .iter()
        .map(|&f| (a[f] - b[f]).norm())
        .fold(0.0, f64::max);
    let fold = (1..=2000)
        .filter(|k| *k != f1 && *k != f2 && !products.contains(k))
        .map(|k| b[k].norm())
        .fold(0.0, f64::max);
    (gain, db(signed_delta / peak), db(fold / peak))
}

/// Every DAC ratio and image filter of the qualification. The native
/// rate (x1) comes first: the other variants are compared with it.
#[cfg(feature = "qualification")]
const ALL_VARIANTS: [(usize, bool); 6] = [
    (1, false),
    (2, true),
    (4, true),
    (8, true),
    (16, false),
    (16, true),
];

fn qualify(preset: &str, source: usize, variants: &[(usize, bool)], stationary_tone_only: bool) {
    use CircuitSolverRate::{Low, Standard};
    assert_eq!(variants[0], (1, false), "the native rate comes first");
    let mut native = Vec::new();
    for &(ratio, leaky) in variants {
        let rate = source * ratio;
        let (keep, signals): (usize, &[Signal]) = if stationary_tone_only {
            (rate * 3 / 5, &[Signal::Tone])
        } else {
            (
                rate * 4 / 5,
                &[Signal::Tone, Signal::TwoTone, Signal::Music],
            )
        };
        let (qa, _) = render(
            preset,
            Standard,
            source,
            ratio,
            leaky,
            Signal::Silence,
            keep,
        );
        let (qb, _) = render(preset, Low, source, ratio, leaky, Signal::Silence, keep);
        for (i, &signal) in signals.iter().enumerate() {
            let (a, sa) = render(preset, Standard, source, ratio, leaky, signal, keep);
            let (b, sb) = render(preset, Low, source, ratio, leaky, signal, keep);
            assert!(a.iter().chain(&b).all(|x| x.is_finite()));
            let start = rate / 2;
            let mut a: Vec<_> = a.iter().zip(&qa).map(|(x, q)| x - q).collect();
            let mut b: Vec<_> = b.iter().zip(&qb).map(|(x, q)| x - q).collect();
            if matches!(signal, Signal::Music) {
                // Use a linear taper for the finite-time mix. The spectral
                // residual includes the overload and subsequent recovery.
                a.iter_mut()
                    .chain(b.iter_mut())
                    .enumerate()
                    .for_each(|(k, x)| {
                        let k = k % keep;
                        *x *= (k.min(keep - 1 - k) as f64 / (rate / 50) as f64).min(1.0);
                    });
            }
            let (saud, baud, end) = if matches!(signal, Signal::Music) {
                (spectrum(&a), spectrum(&b), 16_000)
            } else {
                let window = start..start + rate / 10;
                (spectrum(&a[window.clone()]), spectrum(&b[window]), 2000)
            };
            let delta = diff(&saud, &baud, end);
            let (gain, signed, fold) = if matches!(signal, Signal::Music) {
                (0.0, -300.0, -300.0)
            } else {
                tone_metrics(&saud, &baud, signal)
            };
            let image = (ratio > 1 && matches!(signal, Signal::Tone)).then(|| {
                let bin = (source - 20_000) / 10;
                let image = |bins: &[Complex64]| db(bins[bin].norm() / bins[2000].norm());
                (image(&saud), image(&baud))
            });
            let native_delta = if ratio == 1 {
                native.push((saud, baud));
                -300.0
            } else {
                let (std_native, low_native) = &native[i];
                diff(std_native, &saud, end).max(diff(low_native, &baud, end))
            };
            println!(
                "{preset} {source} x{ratio} leaky={leaky} {signal:?} gain={gain:.3} signed={signed:.2} fold={fold:.2} delta={delta:.2} native={native_delta:.2} image={image:?} holds={}/{}",
                sa.failed + sa.skipped,
                sb.failed + sb.skipped,
            );
            assert_eq!(
                sa.failed + sb.failed + sa.skipped + sb.skipped + sa.resets + sb.resets,
                0
            );
            if preset.starts_with("line_stage") {
                assert!(delta < -95.0 && gain < 0.01 && signed < -100.0);
                if !leaky {
                    assert!(native_delta < -75.0 && fold < -85.0);
                }
                if let Some((image_std, image_low)) = image {
                    if leaky {
                        assert!(image_std > -40.0 && image_low > -40.0);
                        assert!((image_std - image_low).abs() < 0.05);
                    } else {
                        assert!(image_std < -95.0 && image_low < -95.0);
                    }
                }
            }
        }
    }
}

/// One hard case per sample family: the rectified line stage at x16
/// without the leaky image filter (fold and native comparison), the plain
/// one at x4 with it (image level). The full matrix is a qualification
/// run (DEV.md).
#[test]
fn line_stage_441() {
    qualify(
        "line_stage_tube_clc",
        44_100,
        &[(1, false), (16, false)],
        true,
    );
}

#[test]
fn line_stage_48() {
    qualify("line_stage", 48_000, &[(1, false), (4, true)], false);
}

#[cfg(feature = "qualification")]
#[test]
fn line_stage_full_qualification() {
    for source in [44_100, 48_000] {
        for preset in ["line_stage", "line_stage_tube_clc"] {
            qualify(preset, source, &ALL_VARIANTS, false);
        }
    }
}
