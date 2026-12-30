//! Rational resampling and frame grid continuity.

use super::{Chain, ChainConfig, ChainSpec, RateRatio, quiet_output};
use crate::level::gain::StereoGainRamp;
use audivane_protocol::RateTarget;
use std::f64::consts::PI;

fn rational_spec(target: RateTarget, rate: u32, taps: usize, block: usize) -> ChainSpec {
    ChainSpec {
        config: ChainConfig {
            upsampler: crate::upsampling::resample::ManualConfig {
                target,
                taps,
                taps_unit: audivane_protocol::TapsUnit::Input,
                cutoff: 0.95,
                ..Default::default()
            }
            .into_upsampler_config()
            .unwrap(),
            output: quiet_output(),
            ..ChainConfig::neutral()
        },
        sample_rate: rate,
        channels: 2,
        max_block: block,
        irs: None,
    }
}

/// Feed `input` (interleaved stereo) through `chain` in varying blocks;
/// return the f32 tap of everything it wrote.
fn run_tapped(chain: &mut Chain, input: &[f32], blocks: &[usize]) -> Vec<f32> {
    let mut out = vec![0i32; chain.max_output_frames() * 2];
    let mut tap = vec![0f32; chain.max_output_frames() * 2];
    let mut all = Vec::new();
    let mut pos = 0;
    let mut i = 0;
    let mut unity = StereoGainRamp::unity(chain.output_rate());
    while pos < input.len() / 2 {
        let n = blocks[i % blocks.len()].min(input.len() / 2 - pos);
        i += 1;
        let n_out = chain.output_frames(n);
        assert!(n_out <= chain.max_output_frames());
        chain.process_f32_with_gain_tapped(
            &input[pos * 2..(pos + n) * 2],
            &mut out,
            &mut unity,
            Some(&mut tap),
        );
        all.extend_from_slice(&tap[..n_out * 2]);
        pos += n;
    }
    all
}

fn stereo_sine(freq: f64, rate: f64, frames: usize, amp: f64) -> Vec<f32> {
    (0..frames)
        .flat_map(|i| {
            let v = (amp * (2.0 * PI * freq * i as f64 / rate).sin()) as f32;
            [v, v]
        })
        .collect()
}

fn rms_after(x: &[f32], skip: usize) -> f64 {
    let mono: Vec<f64> = x.iter().step_by(2).map(|&v| f64::from(v)).collect();
    let tail = &mono[skip.min(mono.len())..];
    (tail.iter().map(|v| v * v).sum::<f64>() / tail.len().max(1) as f64).sqrt()
}

#[test]
fn rational_upsampling_writes_the_grid_count_and_passes_the_band() {
    let mut chain = Chain::new(rational_spec(RateTarget::Rate(48_000), 44_100, 64, 512));
    assert_eq!(chain.ratio(), RateRatio::new(160, 147));
    assert_eq!(chain.output_rate(), 48_000);
    assert!(!chain.is_bit_transparent());
    // Linear phase: half the kernel (64 input frames) at the output rate.
    let lat = chain.latency_out_frames();
    assert!(
        (lat as f64 - 32.0 * 48_000.0 / 44_100.0).abs() <= 1.0,
        "{lat}"
    );

    let frames = 44_100 / 2;
    let x = stereo_sine(1_000.0, 44_100.0, frames, 0.5);
    let y = run_tapped(&mut chain, &x, &[512, 1, 300, 0, 77, 441]);
    assert_eq!(
        y.len() / 2,
        chain.ratio().frames_out_total(frames as u64) as usize
    );
    let rms = rms_after(&y, 2 * lat);
    assert!((rms - 0.5 / 2f64.sqrt()).abs() < 1e-3, "1 kHz rms {rms}");
}

#[test]
fn decimation_removes_what_the_output_cannot_carry() {
    let mut chain = Chain::new(rational_spec(RateTarget::Rate(48_000), 96_000, 128, 256));
    assert_eq!(chain.ratio(), RateRatio::new(1, 2));
    let frames = 96_000 / 4;
    // 30 kHz is above the 24 kHz output Nyquist: it must not alias in.
    let x = stereo_sine(30_000.0, 96_000.0, frames, 0.5);
    let y = run_tapped(&mut chain, &x, &[256, 13, 100]);
    assert_eq!(y.len() / 2, frames / 2);
    let rms = rms_after(&y, 2 * chain.latency_out_frames());
    assert!(rms < 1e-5, "30 kHz leaked at {rms}");
    // 5 kHz passes at unity.
    chain.reset();
    let x = stereo_sine(5_000.0, 96_000.0, frames, 0.5);
    let y = run_tapped(&mut chain, &x, &[256]);
    let rms = rms_after(&y, 2 * chain.latency_out_frames());
    assert!((rms - 0.5 / 2f64.sqrt()).abs() < 1e-3, "5 kHz rms {rms}");
}

#[test]
fn reset_to_puts_a_new_chain_on_a_running_chain_grid() {
    let spec = || rational_spec(RateTarget::Rate(48_000), 44_100, 16, 256);
    let mut running = Chain::new(spec());
    let x = vec![0.0f32; 2 * 1000];
    run_tapped(&mut running, &x, &[123]);
    let mut fresh = Chain::new(spec());
    fresh.reset_to(running.input_pos());
    for n in [0usize, 1, 2, 17, 147, 256] {
        assert_eq!(fresh.output_frames(n), running.output_frames(n), "n {n}");
    }
}

#[test]
fn missed_required_worker_rephases_the_rational_grid() {
    use crate::chain::workers::LanePool;
    use std::time::Duration;
    let pool = LanePool::spawn(1, |_| {}).unwrap();
    assert!(pool.wait_started(Duration::from_secs(1)));
    pool.set_min_wait(Duration::from_secs(1));
    let mut spec = rational_spec(RateTarget::Rate(48_000), 44_100, 16, 128);
    spec.config.eq = Some(audivane_protocol::EqProfile::default());
    let mut chain = Chain::new(spec);
    assert!(chain.attach_workers(&pool));
    // A split without Harmonics exercises the required-worker skip.
    chain.require_custom_worker();
    assert_eq!(chain.output_frames(128), 140);
    let mut out = [1; 280];
    chain.process_f32(&[0.1; 256], &mut out);
    assert_eq!(out, [0; 280]);
    assert!(chain.pipeline.split.as_ref().unwrap().stalled);
    chain.require_custom_worker = false;
    assert_eq!(chain.output_frames(128), 139);
    chain.process_f32(&[0.1; 256], &mut out);
    assert!(!chain.pipeline.split.as_ref().unwrap().stalled);
}
