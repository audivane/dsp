//! A Harmonics-only chain hands off the preamp before the power solve.
//! Only the line job records an inline run here. Both workers report
//! their worst outcome through FeedbackWork.

use super::{Chain, ChainConfig, quiet_output, spec};
use crate::Stage;
use crate::harmonics::circuit::{FeedbackWork, custom};
use crate::worker_gate::{pausable_pool, worker_fence};
use audivane_protocol::{RateTarget, circuit_preset, harmonics_system};
use std::sync::atomic::Ordering::Relaxed;

fn mixed_chain(power: &str, custom_line: bool) -> Chain {
    let mut h = harmonics_system("tube_pre_ss_power").unwrap().to_config();
    *h.active_circuits_mut().last().unwrap() = circuit_preset(power).unwrap().circuit.clone();
    if custom_line {
        let deck = custom::fixtures::tube_output_stage().unwrap();
        let (circuit, jacks) = custom::wire_from_deck(&deck).unwrap();
        let pre = h.devices.iter_mut().find(|d| d.id == "preamp").unwrap();
        custom::install(pre, circuit, &jacks).unwrap();
    }
    let mut config = ChainConfig {
        harmonics: Some(h),
        output: quiet_output(),
        ..ChainConfig::neutral()
    };
    config.upsampler.target = RateTarget::Ratio(1);
    Chain::new(spec(config, 2, 256))
}

#[test]
fn mixed_workers_charge_a_line_timeout_once() {
    // No chassis job can contribute to late accounting in this graph.
    let mut chain = mixed_chain("mosfet_class_a_unregulated", false);
    let (pool, armed, release) = pausable_pool();
    assert!(chain.attach_workers(&pool));
    worker_fence(&pool, 0, Some(armed));
    let mut output = [0; 512];
    chain.process_f32(&[0.1; 512], &mut output);
    assert!(!pool.is_idle(0));
    release.send(()).unwrap();
    worker_fence(&pool, 0, None);
    assert_eq!(pool.stats().inline_runs.load(Relaxed), 1);
    assert_eq!(chain.worker_late_blocks(), 1);
    assert_eq!(pool.stats().late_blocks.load(Relaxed), 1);

    // Below the admission threshold there is no fallback or new timeout.
    chain.process_f32(&[0.1; 64], &mut output[..64]);
    assert_eq!(chain.worker_late_blocks(), 1);
    assert_eq!(pool.stats().late_blocks.load(Relaxed), 1);
}

#[test]
fn mixed_workers_dispatch_and_match_inline() {
    for (power, custom_line) in [
        ("pp_pentode_silicon", false),
        ("pp_triode_reference", true),
        ("mosfet_class_a_unregulated", false),
    ] {
        let mut chain = mixed_chain(power, custom_line);
        let mut serial = chain.pipeline.harmonics.clone().unwrap();
        if power == "mosfet_class_a_unregulated" {
            // This supply cannot split. The line alone warrants attachment.
            assert!(!serial.has_split_chassis());
        }
        let (pool, armed, release) = pausable_pool();
        assert!(!chain.pipeline.has_chassis_worker());
        assert!(chain.attach_workers(&pool));
        assert!(chain.pipeline.has_chassis_worker());
        let parallel = chain.pipeline.harmonics.as_mut().unwrap();
        // Hold the worker before its first job. A short callback stays
        // inline. A full one must enqueue the preamp and replay it locally.
        worker_fence(&pool, 0, Some(armed));
        for block in 0..16 {
            let n = if block == 0 { 32 } else { 256 };
            let mut left: Vec<_> = (0..n)
                .map(|i| 0.1 * ((block * 256 + i) as f64 * 0.13).sin())
                .collect();
            let mut right: Vec<_> = left.iter().map(|x| -0.7 * x).collect();
            let (mut a, mut b) = (left.clone(), right.clone());
            serial.process(&mut [&mut a, &mut b]);
            parallel.process(&mut [&mut left, &mut right]);
            assert!(
                left.iter()
                    .chain(&right)
                    .zip(a.iter().chain(&b))
                    .all(|(x, y)| x.to_bits() == y.to_bits())
            );
            match block {
                0 => assert!(pool.is_idle(0)),
                1 => {
                    assert!(!pool.is_idle(0));
                    assert_eq!(parallel.take_feedback_work(), FeedbackWork::TimedOut);
                    assert_eq!(parallel.take_feedback_work(), FeedbackWork::Normal);
                    assert_eq!(pool.stats().inline_runs.load(Relaxed), 1);
                    release.send(()).unwrap();
                    worker_fence(&pool, 0, None);
                }
                _ => {}
            }
        }
    }
}
