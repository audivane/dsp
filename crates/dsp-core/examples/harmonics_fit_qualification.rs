//! Compare the fitted device chain and original circuits on each stock load.
//! Run under `rigpace run --`, or `rigpace exclusive --` with `--timing`.

#[path = "../../../test-support/callback_signal.rs"]
mod callback_signal;

use audivane_dsp_core::harmonics::Harmonics;
use audivane_dsp_core::{Stage, math::db::lin_to_db};
use audivane_protocol::{
    AmpGain, AmpProtection, HarmonicsConfig, HarmonicsDeviceKind, HarmonicsModelKind,
    harmonics_systems,
};
use rustfft::{FftPlanner, num_complex::Complex};
use std::f64::consts::TAU;
use std::hint::black_box;
use std::time::Instant;

const RATE: f64 = 48_000.0;
const BLOCK: usize = 128;
const WINDOW: usize = RATE as usize;
const PRE_ROLL: usize = WINDOW / 2;
const LATENCY_PAD: usize = 4096;
const SMPTE: [f64; 8] = [
    6760.0, 6820.0, 6880.0, 6940.0, 7060.0, 7120.0, 7180.0, 7240.0,
];
const CCIF: [f64; 3] = [1000.0, 18_000.0, 21_000.0];

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let timing = args.iter().any(|arg| arg == "--timing");
    let selected: Vec<_> = args.iter().filter(|arg| *arg != "--timing").collect();
    let drives = [-20.0, -6.0, 0.0, 3.0];
    let frames = PRE_ROLL + WINDOW + LATENCY_PAD;
    let mut music = callback_signal::music(RATE, frames);
    let peak = music.iter().map(|v| v.abs()).fold(0.0, f64::max);
    for sample in &mut music {
        *sample /= peak;
    }
    let stereo_music = callback_signal::quadrature(&music);
    let smpte = two_tone(frames, 60.0, 7000.0, 4.0);
    let ccif = two_tone(frames, 19_000.0, 20_000.0, 1.0);
    let mid = two_tone(frames, 1000.0, 1000.0, 1.0);
    let fft = FftPlanner::new().plan_fft_forward(WINDOW);
    let window: Vec<_> = (0..WINDOW)
        .map(|i| 0.5 - 0.5 * (TAU * i as f64 / WINDOW as f64).cos())
        .collect();

    if timing {
        println!(
            "48 kHz stereo, 128 frames, synthetic music in quadrature. Drive is the circuit marker. The table times the Harmonics stage per callback, with a half-second warmup.\n"
        );
        println!("| System | Circuit median / p95 (µs) | Fit median / p95 (µs) |");
        println!("| --- | ---: | ---: |");
    } else {
        println!(
            "Stereo in phase at 48 kHz, Gain 0, protection off. Drive is relative to the circuit marker. Systems without a measured crossing use knob 0 dB as the anchor. The clip probe compares 1 kHz fundamental gain to the gain at knob −36 dB.\n"
        );
        println!(
            "| System | Circuit clip (knob dB) | Fit clip (knob dB) | Difference (dB) | Steady compression at circuit marker, circuit / fit (dB) |"
        );
        println!("| --- | ---: | ---: | ---: | ---: |");
    }
    let mut readings = Vec::new();
    for system in harmonics_systems() {
        if !selected.is_empty() && !selected.contains(&&system.id) {
            continue;
        }
        if !system.config.devices.iter().any(|device| {
            matches!(&device.kind, HarmonicsDeviceKind::Amplifier(amp) if amp.circuit.is_some())
        }) {
            continue;
        }
        let configs = [
            config(&system.config, HarmonicsModelKind::Circuit),
            config(&system.config, HarmonicsModelKind::Approximation),
        ];
        let stages = [
            Harmonics::try_new(&configs[0], RATE, 2)?,
            Harmonics::try_new(&configs[1], RATE, 2)?,
        ];
        let [reference, fitted] = stages.each_ref().map(Harmonics::measure_amp_clip_db);
        let anchor = reference.unwrap_or(0.0);
        if timing {
            let [circuit, approximation] =
                stages.map(|stage| callback_timing(stage, anchor, &music, &stereo_music));
            println!(
                "| {} | {:.1} / {:.1} | {:.1} / {:.1} |",
                system.id, circuit[0], circuit[1], approximation[0], approximation[1]
            );
            continue;
        }
        let compression = reference.map(|drive| {
            stages
                .clone()
                .map(|stage| steady_compression(stage, drive, &mid))
        });
        println!(
            "| {} | {} | {} | {} | {} |",
            system.id,
            clip(reference),
            clip(fitted),
            clip(reference.zip(fitted).map(|(a, b)| b - a)),
            compression.map_or_else(|| "n/a".into(), |[a, b]| format!("{a:+.2} / {b:+.2}"))
        );
        for relative in drives {
            if reference.is_none() && relative > 0.0 {
                continue;
            }
            let drive = anchor + relative;
            let imd_smpte = stages.clone().map(|stage| {
                let audio = render(stage, drive, &smpte);
                imd(&audio, &SMPTE, &[7000.0])
            });
            let imd_ccif = stages.clone().map(|stage| {
                let audio = render(stage, drive, &ccif);
                imd(&audio, &CCIF, &[19_000.0, 20_000.0])
            });
            let [circuit, approximation] = stages.clone().map(|stage| render(stage, drive, &music));
            let null = music_null(&circuit, &approximation, &window, fft.as_ref());
            readings.push((system.id.as_str(), relative, imd_smpte, imd_ccif, null));
        }
    }
    if !timing {
        println!(
            "\nTwo-tone levels use a unity peak before the knob. SMPTE sums the first four sideband pairs around 7 kHz relative to 7 kHz. CCIF sums 1, 18 and 21 kHz relative to 19 and 20 kHz. Δ is fit minus circuit."
        );
        println!(
            "The synthetic music is peak-matched to the tone drive. The outputs are aligned by reported processing latency and matched by a least-squares scalar. The 20 Hz to 20 kHz null uses the same gain match and Hann-windowed spectral power. The worst band ranks octave bands by residual power.\n"
        );
        println!(
            "| System | dB re circuit clip | SMPTE circuit / fit / Δ (dB) | CCIF circuit / fit / Δ (dB) | Music full / 20 Hz–20 kHz (dB) / band (Hz) |"
        );
        println!("| --- | ---: | ---: | ---: | ---: |");
        for (system, relative, smpte, ccif, null) in readings {
            println!(
                "| {system} | {relative:+.0} | {:.1} / {:.1} / {:+.1} | {:.1} / {:.1} / {:+.1} | {} |",
                smpte[0],
                smpte[1],
                smpte[1] - smpte[0],
                ccif[0],
                ccif[1],
                ccif[1] - ccif[0],
                format_args!(
                    "{:.1} / {:.1} / {}–{}",
                    null.full_db, null.audible_db, null.band[0], null.band[1]
                )
            );
        }
    }
    Ok(())
}

fn config(template: &HarmonicsConfig, active_model: HarmonicsModelKind) -> HarmonicsConfig {
    let mut config = template.clone();
    config.enabled = true;
    config.amp_gain = AmpGain::Unity;
    config.amp_protection = AmpProtection::Off;
    config.volume_db = Some(0.0);
    for device in &mut config.devices {
        if let HarmonicsDeviceKind::Amplifier(amp) = &mut device.kind
            && amp.circuit.is_some()
        {
            amp.active_model = active_model;
        }
    }
    config
}

fn clip(value: Option<f64>) -> String {
    value.map_or_else(|| "No crossing".into(), |db| format!("{db:+.2}"))
}

fn two_tone(frames: usize, lo: f64, hi: f64, ratio: f64) -> Vec<f64> {
    (0..frames)
        .map(|i| {
            let phase = TAU * i as f64 / RATE;
            (ratio * (phase * lo).cos() + (phase * hi).cos()) / (ratio + 1.0)
        })
        .collect()
}

fn render(mut stage: Harmonics, drive: f64, input: &[f64]) -> Vec<f64> {
    stage.set_qualification_drive_db(drive);
    let start = PRE_ROLL + stage.latency_frames();
    let mut left = input[..start + WINDOW].to_vec();
    let mut right = left.clone();
    for (a, b) in left.chunks_mut(BLOCK).zip(right.chunks_mut(BLOCK)) {
        stage.process(&mut [a, b]);
    }
    left.drain(..start);
    left
}

fn tone_power(audio: &[f64], hz: f64) -> f64 {
    let dt = TAU * hz / RATE;
    let (re, im) = audio
        .iter()
        .enumerate()
        .fold((0.0, 0.0), |(re, im), (i, x)| {
            let (sin, cos) = (dt * i as f64).sin_cos();
            (re + x * cos, im + x * sin)
        });
    re * re + im * im
}

fn steady_compression(stage: Harmonics, drive: f64, signal: &[f64]) -> f64 {
    const BASELINE: f64 = -36.0;
    let low = tone_power(&render(stage.clone(), BASELINE, signal), 1000.0);
    let high = tone_power(&render(stage, drive, signal), 1000.0);
    lin_to_db((low / high.max(1e-30)).sqrt()) + drive - BASELINE
}

fn imd(audio: &[f64], products: &[f64], carriers: &[f64]) -> f64 {
    let power = |frequencies: &[f64]| {
        frequencies
            .iter()
            .map(|&hz| tone_power(audio, hz))
            .sum::<f64>()
    };
    lin_to_db(
        (power(products) / power(carriers).max(1e-30))
            .sqrt()
            .max(1e-12),
    )
}

fn energy(audio: &[f64]) -> f64 {
    audio.iter().map(|x| x * x).sum()
}

struct MusicNull {
    full_db: f64,
    audible_db: f64,
    band: [usize; 2],
}

fn music_null(
    circuit: &[f64],
    approximation: &[f64],
    window: &[f64],
    fft: &dyn rustfft::Fft<f64>,
) -> MusicNull {
    let scale = circuit
        .iter()
        .zip(approximation)
        .map(|(a, b)| a * b)
        .sum::<f64>()
        / energy(approximation).max(1e-30);
    let residual: Vec<_> = circuit
        .iter()
        .zip(approximation)
        .map(|(a, b)| a - scale * b)
        .collect();
    let ratio_db = |residual: f64, reference: f64| {
        lin_to_db((residual / reference.max(1e-30)).sqrt().max(1e-12))
    };
    let spectrum = |audio: &[f64]| {
        let mut bins: Vec<_> = audio
            .iter()
            .zip(window)
            .map(|(&sample, &w)| Complex::new(sample * w, 0.0))
            .collect();
        fft.process(&mut bins);
        bins
    };
    // The one-second window at RATE makes each bin exactly 1 Hz.
    let residual_bins = spectrum(&residual);
    let circuit_bins = spectrum(circuit);
    let audible = |bins: &[Complex<f64>]| bins[20..=20_000].iter().map(Complex::norm_sqr).sum();
    MusicNull {
        full_db: ratio_db(energy(&residual), energy(circuit)),
        audible_db: ratio_db(audible(&residual_bins), audible(&circuit_bins)),
        band: loudest_octave(&residual_bins),
    }
}

fn loudest_octave(spectrum: &[Complex<f64>]) -> [usize; 2] {
    let power = |[low, high]: [usize; 2]| {
        spectrum[low..high]
            .iter()
            .map(Complex::norm_sqr)
            .sum::<f64>()
    };
    [
        20, 40, 80, 160, 320, 640, 1280, 2560, 5120, 10240, 20480, 24000,
    ]
    .windows(2)
    .map(|band| [band[0], band[1]])
    .max_by(|&a, &b| power(a).total_cmp(&power(b)))
    .unwrap()
}

fn callback_timing(mut stage: Harmonics, drive: f64, left: &[f64], right: &[f64]) -> [f64; 2] {
    stage.set_qualification_drive_db(drive);
    let mut times = Vec::new();
    let (left, _) = left.as_chunks::<BLOCK>();
    let (right, _) = right.as_chunks::<BLOCK>();
    for (i, (input_l, input_r)) in left.iter().zip(right).enumerate() {
        let mut a = *input_l;
        let mut b = *input_r;
        let start = Instant::now();
        stage.process(&mut [black_box(&mut a), black_box(&mut b)]);
        if i * BLOCK >= PRE_ROLL {
            times.push(start.elapsed().as_secs_f64() * 1e6);
        }
    }
    times.sort_by(f64::total_cmp);
    [times[times.len() / 2], times[times.len() * 95 / 100]]
}
