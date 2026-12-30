use audivane_dsp_core::{
    chain::workers::LanePool,
    chain::{Chain, ChainSpec},
    level::gain::StereoGainRamp,
};
use audivane_protocol::{
    ChainConfig, EqProfile, HarmonicsConfig, HarmonicsDeviceKind, HarmonicsModelKind,
};
use sha2::{Digest, Sha256};
use std::{f64::consts::TAU, sync::Arc, time::Instant};

/// Keep the parts the playback builder uses. The amp gain selects both the
/// drive after the virtual DAC and, for an edge layer, the rendering path.
/// Runtime volume moves without rebuilding the path.
pub(super) fn effective(config: &HarmonicsConfig) -> (String, HarmonicsConfig) {
    let mut config = config.clone();
    config.system = None;
    config.volume_db = Some(0.0);
    for device in &mut config.devices {
        let HarmonicsDeviceKind::Amplifier(amp) = &mut device.kind else {
            continue;
        };
        amp.preset = None;
        match amp.active_model {
            HarmonicsModelKind::Circuit => amp.approximation = None,
            HarmonicsModelKind::Approximation => amp.circuit = None,
        }
    }
    // Reduced's internal enum value is omitted by the config serializer.
    let tiers: Vec<_> = config
        .active_circuits()
        .map(|(_, circuit)| format!("{:?}", circuit.solver_rate))
        .collect();
    let encoded = serde_json::to_vec(&(&config, tiers)).expect("Harmonics config serializes");
    let digest = Sha256::digest(encoded);
    (format!("{:x}", digest), config)
}

/// Build, warm and time the normal stereo playback path, including any
/// shared stages and worker dispatch/wait. Subtract the inline unity EQ and
/// chain plumbing so the caller can price the other stages separately.
pub(super) fn measure(
    config: &HarmonicsConfig,
    rate: u32,
    block: usize,
    worker: Option<&Arc<LanePool>>,
    deadline: Instant,
) -> Result<f64, Missed> {
    let spec = |harmonics| ChainSpec {
        config: ChainConfig {
            harmonics,
            // Leave a per-channel tail even when Harmonics is entirely shared.
            eq: Some(EqProfile::default()),
            ..ChainConfig::neutral()
        },
        sample_rate: rate,
        channels: 2,
        max_block: block,
        irs: None,
    };
    let build = |harmonics| Chain::try_new(spec(harmonics)).map_err(|_| Missed::Unbuildable);
    let mut chain = build(Some(config.clone()))?;
    chain.set_heard(false);
    let mut baseline = build(None)?;
    if let Some(worker) = worker
        && !chain.attach_workers(worker)
    {
        return Err(Missed::Timeout);
    }

    const WINDOW: usize = 24;
    let mut input = vec![0.0; 2 * block * WINDOW];
    let mut output = vec![0; 2 * block];
    let mut gain = StereoGainRamp::unity(rate);
    let mut times = [0.0_f64; WINDOW];
    let mut slowest = 0.0_f64;
    let mut baseline_us = 0.0;
    let mut phase = 0;
    let mut noise = [0.0; 2];
    let mut seed = 0x9e37_79b9_7f4a_7c15_u64;

    // Music-shaped noise, then drive below and at full scale, a clipped
    // source, and recovery. The built gain switch drives the amp after the
    // virtual DAC. Unequal channels exercise the slower lane and shared state.
    for (window, drive) in [0.0, 0.5, 1.0, 2.0, 0.0].into_iter().enumerate() {
        for frame in input.as_chunks_mut::<2>().0 {
            let t = phase as f64 * (TAU / f64::from(rate));
            for (lane, sample) in frame.iter_mut().enumerate() {
                seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
                let white = (seed >> 32) as i32 as f64 / f64::from(i32::MAX);
                noise[lane] += (7_000.0 / f64::from(rate)) * (white - noise[lane]);
                let t = t + lane as f64 * 0.0007;
                let tone = 0.64 * (223.0 * t).sin()
                    + 0.18 * (421.0 * t).sin()
                    + 0.11 * (1_541.0 * t).sin()
                    + 0.07 * (5_503.0 * t).sin();
                *sample = if drive == 0.0 {
                    (0.26 * tone + 0.6 * noise[lane]) as f32
                } else {
                    (drive * tone) as f32
                };
            }
            phase += 1;
        }

        for (i, samples) in input.chunks_exact(2 * block).enumerate() {
            if Instant::now() >= deadline {
                return Err(Missed::Timeout);
            }
            let start = Instant::now();
            chain.process_f32_with_gain_tapped(samples, &mut output, &mut gain, None);
            times[i] = start.elapsed().as_secs_f64() * 1e6;
        }
        // The beginning of the first window warms cold instructions and state.
        let samples = if window == 0 {
            &mut times[8..]
        } else {
            &mut times[..]
        };
        slowest = slowest.max(p95(samples));

        if window == 0 {
            for (i, samples) in input.chunks_exact(2 * block).enumerate() {
                let start = Instant::now();
                baseline.process_f32_with_gain_tapped(samples, &mut output, &mut gain, None);
                times[i] = start.elapsed().as_secs_f64() * 1e6;
            }
            baseline_us = p95(&mut times[8..]);
        }
    }
    if Instant::now() >= deadline {
        return Err(Missed::Timeout);
    }
    // A worker that missed a deadline may have left blocks silent, which
    // would time as nearly free.
    if chain.worker_late_blocks() > 0 {
        return Err(Missed::Late);
    }
    Ok((slowest - baseline_us).max(0.0))
}

/// Why a probe has no price.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Missed {
    /// Out of time (a busy machine) or no worker: try again later.
    Timeout,
    /// The worker missed a deadline during the run.
    Late,
    /// The graph does not build here; retrying cannot help.
    Unbuildable,
}

fn p95(times: &mut [f64]) -> f64 {
    times.sort_unstable_by(f64::total_cmp);
    times[(95 * times.len()).div_ceil(100) - 1]
}
