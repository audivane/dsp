use super::*;
use crate::chain::{ChainSpec, Side, workers::WorkerHook};
use crate::level::ab_level::AbLevel;
use crate::worker_gate::{WORKER_WAIT, pausable_pool, worker_fence};
use audivane_protocol::{RateTarget, circuit_preset, harmonics_system, ipc::AbHeadroom};
use std::sync::{
    Mutex,
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use std::time::Duration;

mod handover;

fn spec(system: &str, ratio: u32) -> ChainSpec {
    let mut config = ChainConfig::neutral();
    config.upsampler.target = RateTarget::Ratio(ratio);
    let mut h = harmonics_system(system).unwrap().to_config();
    if system == "tube_pre_ss_power" {
        *h.active_circuits_mut().last().unwrap() = circuit_preset("mosfet_class_a_unregulated")
            .unwrap()
            .circuit
            .clone();
    }
    config.harmonics = Some(h);
    ChainSpec {
        config,
        sample_rate: 48_000,
        channels: 2,
        max_block: 256,
        irs: None,
    }
}

const LINE: &str = "tube_output_stage";
fn pair(a: &str, b: &str, ratio: u32) -> AbChain {
    AbChain::new(
        spec(a, ratio),
        spec(b, ratio),
        AbLevel {
            headroom: AbHeadroom::Auto,
            ..AbLevel::fixed(-1.0)
        },
    )
    .unwrap()
}

fn pool(n: usize) -> Arc<LanePool> {
    let p = LanePool::spawn(n, |_| ()).unwrap();
    assert!(p.wait_started(WORKER_WAIT));
    p.set_min_wait(WORKER_WAIT);
    p
}

#[test]
fn parallel_ab_matches_two_workers_including_taps() {
    for (system, ratio) in [(LINE, 1), (LINE, 2), ("tube_pre_ss_power", 1)] {
        let main = pool(1);
        let aux = pool(2);
        let mut reference = pair(LINE, system, ratio);
        let mut parallel = pair(LINE, system, ratio);
        assert!(reference.attach_workers(&main));
        assert!(parallel.attach_parallel_workers(&main, &aux));
        assert!(parallel.parallel.is_some());
        let mut expected = [0; 1024];
        let mut actual = expected;
        for (i, frames) in [256, 13, 255, 128, 256, 256, 1, 256]
            .into_iter()
            .enumerate()
        {
            let input: [f32; 512] =
                std::array::from_fn(|j| (0.17 * (i * 512 + j) as f32).sin() * 0.4);
            for ab in [&mut reference, &mut parallel] {
                ab.set_harmonics_tap(true);
                ab.set_harmonics_master_volume(-3.0 - i as f64);
                if i == 2 {
                    ab.select(Side::B, 114);
                }
                if i == 5 {
                    ab.set_level_offset_db(1.0);
                }
            }
            reference.process_f32(&input[..frames * 2], &mut expected);
            parallel.process_f32(&input[..frames * 2], &mut actual);
            assert_eq!(actual, expected, "{system} x{ratio} block {i}");
            assert_eq!(parallel.headroom_db(), reference.headroom_db());
            let a = reference.harmonics_tap().unwrap();
            let b = parallel.harmonics_tap().unwrap();
            assert_eq!((a.side, a.input, a.output), (b.side, b.input, b.output));
        }
    }
}

#[test]
fn deferred_b_rechecks_worker_after_a_line_timeout() {
    let (main, armed, release) = pausable_pool();
    let mut ab = pair("tube_pre_ss_power", LINE, 1);
    let mut serial = pair("tube_pre_ss_power", LINE, 1);
    assert!(ab.attach_workers(&main));
    assert!(ab.a.has_chassis_worker() && ab.b.split.is_some());
    ab.select(Side::B, 0);
    serial.select(Side::B, 0);
    let mut expected = [0; 512];
    let mut actual = expected;
    serial.process_f32(&[0.1; 512], &mut expected);
    worker_fence(&main, 0, Some(armed));
    main.set_min_wait(Duration::from_millis(10));
    ab.process_f32(&[0.1; 512], &mut actual);
    assert!(!main.is_idle(0));
    release.send(()).unwrap();
    assert!(expected.iter().any(|&x| x != 0));
    assert_eq!(actual, expected);
}

// Record actual job handbacks on both auxiliary workers while A-right
// is held. Serial execution would never return either before release.
struct Observe(usize, mpsc::Sender<usize>);
impl WorkerHook for Observe {
    fn after_handback(&mut self) {
        let _ = self.1.send(self.0);
    }
}

#[test]
fn parallel_ab_both_auxiliary_jobs_run_while_a_waits() {
    let (main, armed, release) = pausable_pool();
    let (tx, rx) = mpsc::channel();
    let aux = LanePool::spawn(2, move |k| Observe(k, tx.clone())).unwrap();
    assert!(aux.wait_started(WORKER_WAIT));
    aux.set_min_wait(WORKER_WAIT);
    let mut ab = pair(LINE, LINE, 1);
    assert!(ab.attach_parallel_workers(&main, &aux));
    // Only B's two jobs use this pool. Idle wakes and startup cannot
    // signal a handback. Exercise both cold and reused lanes.
    for _ in 0..8 {
        worker_fence(&main, 0, Some(armed.clone()));
        std::thread::scope(|scope| {
            let render = scope.spawn(|| ab.process_f32(&[0.1; 512], &mut [0; 512]));
            let mut seen = [false; 2];
            for _ in 0..2 {
                seen[rx.recv_timeout(WORKER_WAIT).unwrap()] = true;
            }
            assert_eq!(seen, [true, true]);
            assert!(!main.is_idle(0));
            release.send(()).unwrap();
            render.join().unwrap();
        });
        assert_eq!(ab.worker_late_blocks(), 0);
        assert_eq!(aux.stats().panics.load(Ordering::Relaxed), 0);
    }
}

struct Gate(Arc<AtomicBool>, mpsc::Receiver<()>);
impl WorkerHook for Gate {
    fn between_jobs(&mut self) {
        if self.0.swap(false, Ordering::Relaxed) {
            let _ = self.1.recv_timeout(WORKER_WAIT);
        }
    }
}

fn gated_aux(index: usize) -> (Arc<LanePool>, mpsc::Sender<()>) {
    let (aux, armed, release) = pausable_aux(index);
    worker_fence(&aux, index, Some(armed));
    (aux, release)
}

fn pausable_aux(index: usize) -> (Arc<LanePool>, Arc<AtomicBool>, mpsc::Sender<()>) {
    let armed = Arc::new(AtomicBool::new(false));
    let flag = armed.clone();
    let (release, rx) = mpsc::channel();
    let rx = Mutex::new(Some(rx));
    let aux = LanePool::spawn(2, move |k| {
        Gate(
            if k == index {
                flag.clone()
            } else {
                Arc::default()
            },
            if k == index {
                rx.lock().unwrap().take().unwrap()
            } else {
                mpsc::channel().1
            },
        )
    })
    .unwrap();
    assert!(aux.wait_started(WORKER_WAIT));
    (aux, armed, release)
}

#[test]
fn parallel_ab_busy_coordinator_renders_inline_before_dispatch() {
    struct Marker;
    impl LaneWork for Marker {
        fn run(&mut self) {}
    }
    let main = pool(1);
    let mut ab = pair(LINE, LINE, 1);
    let (aux, release) = gated_aux(1);
    aux.set_min_wait(WORKER_WAIT);
    assert!(ab.attach_parallel_workers(&main, &aux));
    let mut busy = Lane::new(Marker);
    assert!(aux.submit(1, &mut busy));
    let mut out = [0; 512];
    ab.process_f32(&[0.1; 512], &mut out);
    assert!(!busy.is_idle());
    release.send(()).unwrap();
    assert!(out.iter().any(|&x| x != 0));
    assert_eq!(ab.worker_late_blocks(), 0);
}

#[test]
fn parallel_ab_timeout_defers_reset_until_handback() {
    let main = pool(1);
    let mut ab = pair(LINE, LINE, 1);
    let (aux, release) = gated_aux(1);
    assert!(ab.attach_parallel_workers(&main, &aux));
    let mut out = [42; 512];
    ab.process_f32(&[0.2; 512], &mut out);
    assert_eq!(out, [0; 512]);
    assert!(ab.parallel.as_ref().unwrap().pending);
    ab.reset_to(911);
    ab.select(Side::B, 0);
    ab.set_harmonics_tap(true);
    out.fill(42);
    ab.process_f32(&[0.3; 512], &mut out);
    assert_eq!(out, [0; 512]);
    assert_eq!(ab.worker_late_blocks(), 1);
    release.send(()).unwrap();
    aux.set_min_wait(WORKER_WAIT);
    worker_fence(&aux, 1, None);
    worker_fence(&aux, 0, None);
    let mut clean = pair(LINE, LINE, 1);
    clean.select(Side::B, 0);
    clean.reset_to(ab.input_pos());
    let mut expected = [0; 512];
    clean.process_f32(&[0.1; 512], &mut expected);
    ab.process_f32(&[0.1; 512], &mut out);
    assert_eq!(out, expected);
    assert!(out.iter().any(|&x| x != 0));
}

#[test]
fn parallel_ab_panicked_coordinator_stays_silent_for_rebuild() {
    let main = pool(1);
    let aux = pool(2);
    let mut ab = pair(LINE, LINE, 1);
    assert!(ab.attach_parallel_workers(&main, &aux));
    aux.panic_next(1);
    for _ in 0..2 {
        let mut out = [1; 512];
        ab.process_f32(&[0.1; 512], &mut out);
        assert_eq!(out, [0; 512]);
        ab.reset();
    }
    assert_eq!(aux.stats().panics.load(Ordering::Relaxed), 1);
}

#[test]
fn parallel_ab_nested_right_timeout_counts_one_silent_block() {
    let main = pool(1);
    let mut ab = pair(LINE, LINE, 1);
    let (aux, release) = gated_aux(0);
    assert!(ab.attach_parallel_workers(&main, &aux));
    let mut out = [1; 512];
    ab.process_f32(&[0.1; 512], &mut out);
    assert_eq!(out, [0; 512]);
    assert_eq!(ab.worker_late_blocks(), 1);
    worker_fence(&aux, 1, None);
    ab.process_f32(&[0.1; 512], &mut out);
    assert_eq!(out, [0; 512]);
    release.send(()).unwrap();
    worker_fence(&aux, 0, None);
    aux.set_min_wait(WORKER_WAIT);
    ab.process_f32(&[0.1; 512], &mut out);
    assert!(out.iter().any(|&x| x != 0));
    assert_eq!(aux.stats().late_blocks.load(Ordering::Relaxed), 1);
    assert_eq!(ab.worker_late_blocks(), 1);
}

fn recovery_input() -> [f32; 512] {
    std::array::from_fn(|i| (i as f32 * 0.07).sin() * 0.5)
}

#[test]
fn ab_recovers_with_the_latest_knob_and_discards_the_other_sides_tap() {
    use crate::level::gain::StereoGainRamp;
    let (aux, armed, release) = pausable_aux(1);
    aux.set_min_wait(WORKER_WAIT);
    let mut ab = pair(LINE, LINE, 1);
    assert!(ab.attach_parallel_workers(&pool(1), &aux));
    assert!(ab.parallel.is_some());
    ab.set_harmonics_tap(true);
    ab.set_harmonics_master_volume(0.);
    let input = recovery_input();
    let mut out = [0; 512];
    let mut tap = [0.; 512];
    let mut gain = StereoGainRamp::unity(48_000);
    ab.process_f32_with_gain_tapped(&input, &mut out, &mut gain, Some(&mut tap));
    assert_eq!(ab.harmonics_tap().unwrap().side, 0);
    assert!(tap.iter().any(|x| x.abs() > 0.1));

    // B stalls while the selected A completes, including its live tap.
    worker_fence(&aux, 1, Some(armed));
    aux.set_min_wait(Duration::from_millis(2));
    ab.process_f32_with_gain_tapped(&input, &mut out, &mut gain, Some(&mut tap));
    assert_eq!(out, [0; 512]);
    assert_eq!(tap, [0.; 512]);
    assert!(ab.harmonics_tap().is_none());
    ab.select(Side::B, 0);
    ab.set_harmonics_master_volume(-60.);
    gain.set_volume_targets(-60., 0., false, false, false, true);
    for _ in 0..2 {
        ab.process_f32_with_gain_tapped(&input, &mut out, &mut gain, Some(&mut tap));
        assert_eq!(out, [0; 512]);
    }
    assert!(!gain.is_ramping());
    release.send(()).unwrap();
    worker_fence(&aux, 1, None);
    worker_fence(&aux, 0, None);
    aux.set_min_wait(WORKER_WAIT);
    ab.process_f32(&[], &mut out);

    let mut clean = pair(LINE, LINE, 1);
    clean.select(Side::B, 0);
    clean.set_harmonics_master_volume(-60.);
    let mut expected = [0.; 512];
    for _ in 0..4 {
        ab.process_f32_with_gain_tapped(&input, &mut out, &mut gain, Some(&mut tap));
        clean.process_f32_with_gain_tapped(&input, &mut out, &mut gain, Some(&mut expected));
        assert!(expected.iter().any(|x| x.abs() > 0.0001));
        assert_eq!(tap, expected);
    }
}

#[test]
fn ab_mute_advances_on_both_sides_during_worker_silence() {
    use crate::level::gain::StereoGainRamp;
    // Zero skipped blocks means the mute snaps on the recovery block.
    // With one, the physical knob rises while a mute is still ramping.
    for (side, parallel, skipped) in [
        (Side::A, true, 2),
        (Side::B, true, 2),
        (Side::B, false, 2),
        (Side::B, true, 0),
        (Side::B, true, 1),
    ] {
        let (aux, armed, release) = if parallel {
            pausable_aux(0)
        } else {
            pausable_pool()
        };
        aux.set_min_wait(WORKER_WAIT);
        let mut ab = pair(LINE, LINE, 1);
        if parallel {
            assert!(ab.attach_parallel_workers(&pool(1), &aux));
            assert!(ab.parallel.is_some());
        } else {
            assert!(ab.attach_workers(&aux));
        }
        ab.select(side, 0);
        let initial = if skipped == 1 { -60. } else { 0. };
        ab.set_harmonics_master_volume(initial);
        let input = recovery_input();
        let mut out = [0; 512];
        let mut tap = [0.; 512];
        let mut gain = StereoGainRamp::unity(48_000);
        gain.set_volume_targets(initial, 0., false, false, false, false);
        ab.process_f32_with_gain_tapped(&input, &mut out, &mut gain, Some(&mut tap));
        assert!(tap.iter().any(|x| x.abs() > 0.0001));
        worker_fence(&aux, 0, Some(armed));
        aux.set_min_wait(Duration::from_millis(2));
        ab.process_f32_with_gain_tapped(&input, &mut out, &mut gain, Some(&mut tap));
        assert_eq!(out, [0; 512]);
        ab.set_harmonics_master_volume(0.);
        gain.set_volume_targets(0., 0., true, false, false, skipped != 0);
        for i in 0..skipped {
            ab.process_f32_with_gain_tapped(&input, &mut out, &mut gain, Some(&mut tap));
            assert_eq!(gain.is_ramping(), i == 0);
            for side in ab.vol.as_ref().unwrap().side.iter().flatten() {
                assert_eq!(side.end.current(), gain.current());
            }
        }
        release.send(()).unwrap();
        if parallel {
            worker_fence(&aux, 1, None);
        }
        worker_fence(&aux, 0, None);
        aux.set_min_wait(WORKER_WAIT);
        for i in 0..3 {
            ab.process_f32_with_gain_tapped(&input, &mut out, &mut gain, Some(&mut tap));
            // The limiter can hold the partially muted tail into the next block.
            if i < 2 && skipped == 1 {
                assert!(tap.iter().all(|x| x.abs() < 0.001));
            } else {
                assert_eq!(tap, [0.; 512]);
            }
        }
    }
}

#[test]
fn single_chain_recovers_at_the_changed_knob_or_mute() {
    use crate::chain::Chain;
    use crate::level::gain::StereoGainRamp;
    for (muted, skipped) in [(true, 2), (false, 2), (true, 0)] {
        let (main, armed, release) = pausable_pool();
        let mut chain = Chain::new(spec(LINE, 1));
        assert!(chain.attach_workers(&main));
        chain.set_harmonics_master_volume(0.);
        let input = recovery_input();
        let mut out = [0; 512];
        let mut tap = [0.; 512];
        let mut gain = StereoGainRamp::unity(48_000);
        chain.process_f32_with_gain_tapped(&input, &mut out, &mut gain, Some(&mut tap));
        assert!(tap.iter().any(|x| x.abs() > 0.1));
        worker_fence(&main, 0, Some(armed));
        main.set_min_wait(Duration::from_millis(2));
        chain.process_f32_with_gain_tapped(&input, &mut out, &mut gain, Some(&mut tap));
        assert_eq!(out, [0; 512]);
        let db = if muted { 0. } else { -60. };
        gain.set_volume_targets(db, 0., muted, false, false, skipped != 0);
        chain.set_harmonics_master_volume(db);
        for _ in 0..skipped {
            chain.process_f32_with_gain_tapped(&input, &mut out, &mut gain, Some(&mut tap));
            assert_eq!(out, [0; 512]);
            if muted {
                assert_eq!(chain.end_gain.unwrap().0.current(), gain.current());
            }
        }
        assert!(!gain.is_ramping());
        release.send(()).unwrap();
        worker_fence(&main, 0, None);
        main.set_min_wait(WORKER_WAIT);
        // Even an explicit reset after handback must not forget the change.
        chain.reset_to(0);
        for _ in 0..3 {
            chain.process_f32_with_gain_tapped(&input, &mut out, &mut gain, Some(&mut tap));
            if muted {
                assert_eq!(tap, [0.; 512]);
            } else {
                assert!(tap.iter().any(|x| x.abs() > 0.0001));
                assert!(tap.iter().all(|x| x.abs() < 0.001));
            }
        }
    }
}

#[test]
fn rising_knob_and_balance_keep_the_left_channel_at_minus_24_db_on_recovery() {
    use crate::chain::Chain;
    use crate::level::gain::StereoGainRamp;

    for ratio in [1, 2] {
        let (aux, armed, release) = pausable_aux(1);
        aux.set_min_wait(WORKER_WAIT);
        let mut ab = pair(LINE, LINE, ratio);
        assert!(ab.attach_parallel_workers(&pool(1), &aux));
        ab.select(Side::B, 0);
        ab.set_harmonics_master_volume(-24.);
        let (main, single_armed, single_release) = pausable_pool();
        let mut chain = Chain::new(spec(LINE, ratio));
        assert!(chain.attach_workers(&main));
        chain.set_harmonics_master_volume(-24.);
        let input = recovery_input();
        let mut out = vec![0; 512 * ratio as usize];
        let mut tap = vec![0.; out.len()];
        let mut gain = StereoGainRamp::unity(48_000 * ratio);
        gain.set_volume_targets(-24., 0., false, false, false, false);
        ab.process_f32_with_gain(&input, &mut out, &mut gain);
        chain.process_f32_with_gain(&input, &mut out, &mut gain);
        worker_fence(&aux, 1, Some(armed));
        worker_fence(&main, 0, Some(single_armed));
        aux.set_min_wait(Duration::from_millis(2));
        main.set_min_wait(Duration::from_millis(2));
        ab.process_f32_with_gain(&input, &mut out, &mut gain);
        assert!(out.iter().all(|&x| x == 0));
        chain.process_f32_with_gain(&input, &mut out, &mut gain);
        assert!(out.iter().all(|&x| x == 0));
        release.send(()).unwrap();
        single_release.send(()).unwrap();
        worker_fence(&aux, 1, None);
        worker_fence(&aux, 0, None);
        worker_fence(&main, 0, None);
        aux.set_min_wait(WORKER_WAIT);
        main.set_min_wait(WORKER_WAIT);

        // The left total gain is unchanged. The right follows its existing
        // 10 ms ramp, even though the knob is settled on the first sample.
        ab.set_harmonics_master_volume(0.);
        chain.set_harmonics_master_volume(0.);
        gain.set_volume_targets(0., 24., false, false, false, true);
        let mut single_gain = gain;
        for _ in 0..6 {
            ab.process_f32_with_gain_tapped(&input, &mut out, &mut gain, Some(&mut tap));
            assert!(tap.iter().step_by(2).all(|x| x.abs() < 0.064));
            for side in ab.vol.as_ref().unwrap().side.iter().flatten() {
                assert_eq!(side.end.current(), gain.current());
            }
            chain.process_f32_with_gain_tapped(&input, &mut out, &mut single_gain, Some(&mut tap));
            assert!(tap.iter().step_by(2).all(|x| x.abs() < 0.064));
            assert_eq!(chain.end_gain.unwrap().0.current(), gain.current());
        }
        assert!(tap.iter().skip(1).step_by(2).any(|x| x.abs() > 0.1));
    }
}
