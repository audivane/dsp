use super::*;
use crate::chain::Chain;
use crate::level::gain::StereoGainRamp;
use audivane_protocol::ConvolutionConfig;

fn delayed(ratio: u32) -> ChainSpec {
    let mut s = spec(LINE, ratio);
    s.config.convolution = vec![ConvolutionConfig {
        name: None,
        enabled: true,
        ir_path: "unused.wav".into(),
        gain_db: 0.0,
        matrix: None,
        calibration: false,
        ir_lead: None,
    }];
    let mut ir = vec![0.0; 6144];
    ir[0] = 0.5;
    ir[4096] = 0.5;
    s.irs = Some(vec![ir.clone(), ir].into());
    s
}

fn parallel(main: &Arc<LanePool>, aux: &Arc<LanePool>) -> AbChain {
    let s = delayed(1);
    let mut ab = AbChain::new(s.clone(), s, AbLevel::fixed(0.0)).unwrap();
    assert!(ab.attach_parallel_workers(main, aux) && ab.parallel.is_some());
    ab
}

fn prime(ab: &mut AbChain) {
    let input: [f32; 512] = std::array::from_fn(|i| (i as f32 * 0.07).sin() * 0.6);
    for _ in 0..3 {
        ab.process_f32(&input, &mut [0; 512]);
    }
}

// Compare both channels through the entire delayed response. The healthy
// control must actually carry an audible tail on each channel.
fn tail_difference(ab: &mut AbChain, clean: &mut AbChain, side: Side) -> [f32; 2] {
    ab.select(side, 0);
    clean.select(side, 0);
    let mut gain = StereoGainRamp::unity(48_000);
    let mut peak = [0.0_f32; 2];
    let mut out = [0; 512];
    let mut tap = [0.0; 512];
    let mut reference = [0.0; 512];
    for _ in 0..32 {
        ab.process_f32_with_gain_tapped(&[0.0; 512], &mut out, &mut gain, Some(&mut tap));
        clean.process_f32_with_gain_tapped(&[0.0; 512], &mut out, &mut gain, Some(&mut reference));
        for i in 0..512 {
            peak[i % 2] = peak[i % 2].max((tap[i] - reference[i]).abs());
        }
    }
    peak
}

#[test]
fn nested_panic_rejects_both_sides_before_copying_either_tail() {
    let (main, aux) = (pool(1), pool(2));
    let build = || parallel(&main, &aux);
    let mut old = build();
    prime(&mut old);
    aux.panic_next(0);
    for _ in 0..24 {
        let mut out = [1; 512];
        old.process_f32(&[0.0; 512], &mut out);
        assert_eq!(out, [0; 512]);
    }
    assert_eq!(aux.stats().panics.load(Ordering::Relaxed), 1);
    assert!(!old.parallel.as_ref().unwrap().pending());
    let b = old.b.split.as_ref().unwrap();
    assert!(b.all_idle() && b.poisoned());

    for side in [Side::A, Side::B] {
        let mut rebuilt = build();
        assert!(!rebuilt.inherit_filter_state(&mut old, usize::MAX));
        assert_eq!(tail_difference(&mut rebuilt, &mut build(), side), [0.0; 2]);
    }

    let mut single = Chain::new(delayed(1));
    assert!(single.attach_workers(&main));
    assert!(!single.inherit_filter_state_from_ab(&mut old, usize::MAX));
    assert!(single.pipeline.conv_clean);

    // A poisoned destination must not take A's history either.
    old.reset();
    assert!(!old.inherit_filter_state_from_single(&mut single, usize::MAX));
    assert!(old.a.conv_clean);
    assert!(!old.inherit_filter_state(&mut build(), usize::MAX));
    assert!(old.a.conv_clean && old.b.conv_clean);
}

#[test]
fn healthy_pair_keeps_both_convolution_tails() {
    let (main, aux) = (pool(1), pool(2));
    let build = || parallel(&main, &aux);
    let mut old = build();
    prime(&mut old);
    for side in [Side::A, Side::B] {
        let mut rebuilt = build();
        assert!(rebuilt.inherit_filter_state(&mut old, usize::MAX));
        let peak = tail_difference(&mut rebuilt, &mut build(), side);
        assert!(peak.into_iter().all(|p| p > 0.1), "{side:?} {peak:?}");
    }
}

#[test]
fn discarded_sibling_blocks_handover_until_reset() {
    let (main, aux) = (pool(1), pool(2));
    let mut old = parallel(&main, &aux);
    prime(&mut old);
    old.b.discard_block();
    assert_eq!(old.b.ready(), Readiness::Recovered);
    let mut rebuilt = parallel(&main, &aux);
    assert!(!rebuilt.inherit_filter_state(&mut old, usize::MAX));
    assert!(rebuilt.a.conv_clean && rebuilt.b.conv_clean);
    old.process_f32(&[0.0; 512], &mut [0; 512]);
    assert!(rebuilt.inherit_filter_state(&mut old, usize::MAX));
}

#[test]
fn poisoned_single_and_overlap_jobs_cannot_transfer_filter_history() {
    let (main, up) = (pool(1), pool(2));
    for ratio in [1, 2] {
        let build = || {
            let mut c = Chain::new(delayed(ratio));
            assert!(c.attach_workers(&main));
            if ratio == 2 {
                assert!(c.enable_stage_overlap(&up, 256));
            }
            c
        };
        let (mut old, mut new) = (build(), build());
        let mut out = [0; 1024];
        old.process_f32(&[0.2; 512], &mut out);
        main.panic_next(0);
        old.process_f32(&[0.0; 512], &mut out);
        let split = old.pipeline.split.as_ref().unwrap();
        assert!(split.all_idle() && split.poisoned());
        if let Some(overlap) = &split.overlap {
            assert!(overlap.poisoned());
        }
        assert!(!new.inherit_filter_state(&mut old, usize::MAX));
        assert!(new.pipeline.conv_clean);
        assert!(!new.take_input_filter_state(&mut old));
        assert!(!old.inherit_filter_state(&mut new, usize::MAX));
    }
}

#[test]
fn missed_block_keeps_both_high_passes_at_the_pre_dispatch_boundary() {
    use audivane_protocol::{HarmonicsDeviceKind, HarmonicsModelKind};

    for ratio in [1, 2] {
        let mut s = spec(LINE, ratio);
        let h = s.config.harmonics.as_mut().unwrap();
        h.system = Some(LINE.into());
        for device in &mut h.devices {
            if let HarmonicsDeviceKind::Amplifier(amp) = &mut device.kind {
                amp.active_model = HarmonicsModelKind::Approximation;
            }
        }
        let (main, armed, release) = pausable_pool();
        let up = pool(2);
        let mut old = Chain::new(s.clone());
        let mut before = Chain::new(s.clone());
        let mut after = Chain::new(s);
        assert!(old.attach_workers(&main));
        if ratio == 2 {
            assert!(old.enable_stage_overlap(&up, 256));
        }
        let mut out = vec![0; 512 * ratio as usize];
        let held = [0.1, -0.2].repeat(256);
        for _ in 0..16 {
            old.process_f32(&held, &mut out);
        }
        // Reverse the offset for the block that only the inline channel
        // will finish. Overlap queues that signal one callback earlier.
        let step = [-0.3, 0.4].repeat(256);
        if ratio == 2 {
            old.process_f32(&step, &mut out);
        }
        assert!(before.inherit_filter_state(&mut old, usize::MAX));
        worker_fence(&main, 0, Some(armed));
        main.set_min_wait(Duration::from_millis(50));
        old.process_f32(&step, &mut out);
        assert_eq!(old.worker_late_blocks(), 1);
        assert!(after.inherit_filter_state(&mut old, usize::MAX));
        assert!(!main.is_idle(0));
        drop(release);

        let mut expected = out.clone();
        before.process_f32(&[0.0; 512], &mut expected);
        after.process_f32(&[0.0; 512], &mut out);
        for c in 0..2 {
            assert!(expected[c..].iter().step_by(2).any(|v| v.abs() > 100_000));
        }
        assert_eq!(out, expected, "ratio {ratio}");
    }
}
