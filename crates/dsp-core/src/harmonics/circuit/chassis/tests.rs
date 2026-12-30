use super::super::{HarmonicsCircuit, ss_feedback};
use super::exchange::{TEST_WAIT, TestWait};
use super::*;
use audivane_protocol::circuit::{PP_TRIODE_REFERENCE, SS_FEEDBACK_VINTAGE, circuit_preset};
use audivane_protocol::{CircuitModel, CircuitSolverRate, LoadRef, ipc::ClassAbWorkCap};
use std::f64::consts::TAU;
use std::sync::atomic::Ordering;
use std::time::Instant;

const RATE: f64 = 48_000.0;

fn stereo_class_ab(rate: f64, tier: CircuitSolverRate) -> CircuitStage {
    class_ab(rate, tier, CircuitModel::SsFeedback(ss_feedback::REFERENCE))
}

fn class_ab(rate: f64, tier: CircuitSolverRate, model: CircuitModel) -> CircuitStage {
    let model = HarmonicsCircuit {
        solver_rate: tier,
        line_input: None,
        input_network: None,
        model,
    };
    CircuitStage::new_wired(
        &model,
        &LoadRef::Resistor { ohm: 4.0 },
        None,
        None,
        rate,
        2,
        2,
    )
    .unwrap()
}

/// Identical channels, then a quadrature pair that ramps through the
/// clip, then identical channels again on different lane states.
fn signal(frames: usize, rate: f64, level: f64) -> [Vec<f64>; 2] {
    let tone = |n: usize, phase: f64| {
        let ramp = (n as f64 / (0.02 * rate)).min(1.0);
        level * ramp * (TAU * 1_000.0 * n as f64 / rate + phase).sin()
    };
    let split = 301;
    let rejoin = frames * 3 / 4;
    let left = (0..frames).map(|n| tone(n, 0.0)).collect();
    let right = (0..frames)
        .map(|n| {
            let phase = if (split..rejoin).contains(&n) {
                1.3
            } else {
                0.0
            };
            tone(n, phase)
        })
        .collect();
    [left, right]
}

/// A stereo tube chassis on one shared supply.
fn stereo_tube(model: CircuitModel, rate: f64) -> CircuitStage {
    let model = HarmonicsCircuit {
        solver_rate: CircuitSolverRate::Standard,
        line_input: None,
        input_network: None,
        model,
    };
    CircuitStage::new_wired(
        &model,
        &LoadRef::Resistor { ohm: 8.0 },
        None,
        None,
        rate,
        2,
        2,
    )
    .unwrap()
}

fn preset(id: &str) -> CircuitModel {
    circuit_preset(id).unwrap().circuit.model.clone()
}

fn cathode_set() -> CircuitStage {
    stereo_tube(preset("se_triode_cathode_bias_resistor"), RATE)
}

fn pp_triode() -> CircuitStage {
    stereo_tube(CircuitModel::PpTriode(PP_TRIODE_REFERENCE), RATE)
}

fn chassis_rail(stage: &CircuitStage) -> Rails {
    stage.chassis_rail()
}

/// Each lane's solve counters, recovery and held output.
fn lane_bits(lane: &SolverLane) -> [u64; 11] {
    let s = lane.amp.stats();
    [
        s.full,
        s.halves,
        s.quarters,
        s.iters,
        s.clipped,
        s.held,
        lane.skipped,
        lane.failed,
        lane.resets,
        lane.rendered.to_bits(),
        u64::from(lane.recovery.is_some()),
    ]
}

/// The exchange state of a sub-block chassis.
fn blocks(stage: &CircuitStage) -> &SubBlocks {
    stage.chassis.as_deref().unwrap().blocks.as_ref().unwrap()
}

impl CircuitStage {
    /// Couple the lanes every sample instead.
    fn couple_every_sample(&mut self) {
        let steps = self.built.rest_rs.max_solver_steps(CHUNK);
        let state = Scheduler::new(&mut self.chans[0].solver, steps, Coupling::EverySample);
        self.chassis = Some(Box::new(state));
    }
}

/// Everything that decides the stage's future output.
fn fingerprint(stage: &CircuitStage) -> Vec<u64> {
    let state = blocks(stage);
    let [a, b] = stage.chans.as_slice() else {
        unreachable!()
    };
    let phase = if state.joins {
        assert!(a.solver.same_feedback_state(&a.solver.clone()));
        stage.feedback_supply().0
    } else {
        0.0
    };
    let mut bits = vec![phase.to_bits(), state.pos as u64, u64::from(state.split)];
    bits.extend(chassis_rail(stage).map(f64::to_bits));
    bits.extend(state.local.iter().flat_map(|s| s.rail()).map(f64::to_bits));
    bits.extend(
        state
            .mean
            .iter()
            .chain(&state.sum)
            .flatten()
            .map(|x| x.to_bits()),
    );
    bits.push(state.count as u64);
    bits.extend(lane_bits(&a.solver));
    bits.extend(lane_bits(&b.solver));
    let stats = |lane: &SolverLane| {
        let s = lane.amp.stats();
        [
            s.full,
            s.halves,
            s.quarters,
            s.iters,
            s.clipped,
            lane.skipped,
            lane.failed,
        ]
    };
    bits.extend(stats(&a.solver));
    bits.extend(stats(&b.solver));
    bits.extend([a.solver.credit.to_bits(), b.solver.credit.to_bits()]);
    bits.push(stage.solve_stats().clipped);
    bits
}

#[derive(Clone, Copy)]
enum Mode {
    Inline,
    Worker,
    /// Hold the first reply on selected callbacks until the normal stall deadline.
    Stalled,
    /// Abandon the worker at different exchanges within a callback.
    Hurried,
    /// Keep the lane on the worker after some callbacks, so the next
    /// callback finds its hand-back pending.
    HeldHandback,
}

fn render(
    mut stage: CircuitStage,
    input: &[Vec<f64>; 2],
    block: usize,
    mode: Mode,
) -> ([Vec<f64>; 2], Vec<u64>, usize) {
    if !matches!(mode, Mode::Inline) {
        let pool = LanePool::spawn(1, |_| ()).unwrap();
        assert!(pool.wait_started(TEST_WAIT));
        stage.attach_feedback_worker(&pool);
    }
    let mut out = input.clone();
    let mut misses = 0;
    let [left, right] = &mut out;
    for (i, (l, r)) in left
        .chunks_mut(block)
        .zip(right.chunks_mut(block))
        .enumerate()
    {
        if let Some(worker) = stage.feedback_worker.0.as_deref_mut() {
            let wait = match mode {
                Mode::Stalled if i % 5 == 2 => TestWait::Stall,
                Mode::Hurried => TestWait::Abandon {
                    seq: [1, 2, 3, 5, 6, 7][i % 6],
                    after_reply: i % 12 >= 6,
                },
                _ => TestWait::Healthy,
            };
            let held = match wait {
                TestWait::Stall => 1,
                TestWait::Abandon {
                    seq,
                    after_reply: false,
                } => seq,
                _ => 0,
            };
            worker.exchange.hold_reply_at.store(held, Ordering::Relaxed);
            if matches!(mode, Mode::HeldHandback) && i % 4 == 1 {
                worker.exchange.hold_lane.store(true, Ordering::Release);
            }
            worker.test_wait = Some(wait);
            // Each scheduled miss must exercise the exchange, even if
            // the previous callback missed.
            worker.admission.clear_cooldown();
        }

        stage.process(&mut [l, r]);
        let outcome = stage.take_feedback_work();
        if outcome != FeedbackWork::Normal {
            assert!(
                matches!(
                    (mode, outcome),
                    (Mode::Stalled, FeedbackWork::TimedOut)
                        | (Mode::Hurried, FeedbackWork::InlineFallback)
                ) || (matches!(mode, Mode::HeldHandback)
                    && outcome == FeedbackWork::InlineFallback
                    && i % 4 == 2),
                "unexpected worker outcome on callback {i}"
            );
            misses += 1;
        }
        if let Some(worker) = stage.feedback_worker.0.as_deref() {
            if matches!(mode, Mode::HeldHandback) && i % 4 == 1 {
                // Leave the lane out for the next callback.
                continue;
            }
            worker.exchange.hold_lane.store(false, Ordering::Release);
            // Queue idleness is published before ownership of the lane.
            assert!(
                worker
                    .pool
                    .wait(0, &worker.lane, Instant::now() + TEST_WAIT),
                "callback {i}: worker did not return its lane"
            );
        }
    }
    if let Some(worker) = stage.feedback_worker.0.as_deref() {
        worker.exchange.hold_lane.store(false, Ordering::Release);
        if matches!(mode, Mode::HeldHandback) {
            let pending = &worker.pool.stats().pending_handbacks;
            assert_eq!(pending.load(Ordering::Relaxed), misses as u64);
        }
    }
    let bits = fingerprint(&stage);
    (out, bits, misses)
}

fn assert_same(
    name: &str,
    got: &([Vec<f64>; 2], Vec<u64>, usize),
    want: &([Vec<f64>; 2], Vec<u64>, usize),
) {
    for lane in 0..2 {
        for (n, (a, b)) in got.0[lane].iter().zip(&want.0[lane]).enumerate() {
            assert_eq!(
                a.to_bits(),
                b.to_bits(),
                "{name}: lane {lane}, frame {n}: {a} vs {b}"
            );
        }
    }
    assert_eq!(got.1, want.1, "{name}: final state");
}

/// The worker, an inline render, a late worker and workers abandoned at
/// any point in the exchange give the same bits, at both work caps.
/// Different callback sizes match here too, but not in general: the
/// borrowing allowance resets every callback, so where borrowing binds
/// at a rail step the output can depend on where callbacks fall.
#[test]
fn lanes_match_across_threads_timeouts_and_callback_sizes() {
    for (cap, level) in [
        (ClassAbWorkCap::Extended, 1.5),
        (ClassAbWorkCap::Reduced, 2.2),
    ] {
        let mut stage = stereo_class_ab(RATE, CircuitSolverRate::Standard);
        stage.set_class_ab_work_cap(cap);
        let input = signal(9_600, RATE, level);
        let want = render(stage.clone(), &input, 128, Mode::Inline);
        assert!(want.1[2] == 1, "the lanes split");
        assert!(*want.1.last().unwrap() > 0, "the test clips");
        let worker = render(stage.clone(), &input, 128, Mode::Worker);
        assert_same("worker", &worker, &want);
        assert_eq!(worker.2, 0);
        let stalled = render(stage.clone(), &input, 128, Mode::Stalled);
        assert_same("stalled", &stalled, &want);
        assert!(stalled.2 > 0, "the stalls time out");
        let hurried = render(stage.clone(), &input, 128, Mode::Hurried);
        assert_same("hurried", &hurried, &want);
        assert!(hurried.2 > 0, "the worker is abandoned");
        for block in [131, 1024, 2048] {
            let name = format!("{block} frames");
            assert_same(
                &name,
                &render(stage.clone(), &input, block, Mode::Inline),
                &want,
            );
            assert_same(
                &name,
                &render(stage.clone(), &input, block, Mode::Worker),
                &want,
            );
        }
    }
}

/// Compare the scheduler with the split-lane algorithm at 445c9779.
/// That loop advanced each local supply even on the last sample, then
/// replaced both copies with the shared replay at the boundary.
#[test]
fn partial_carry_and_reconciliation_match_original_exchange() {
    let vintage = class_ab(
        RATE,
        CircuitSolverRate::Standard,
        CircuitModel::SsFeedback(SS_FEEDBACK_VINTAGE),
    );
    for stage in [
        stereo_class_ab(RATE, CircuitSolverRate::Standard),
        vintage,
        cathode_set(),
        pp_triode(),
    ] {
        let mut state = *blocks(&stage);
        let mut a = stage.chans[0].solver.clone();
        let mut b = stage.chans[1].solver.clone();
        let mut shared = Supply::of(&mut a);
        if !state.split {
            state.begin_split(&a, &mut b, shared);
        }
        let mut lanes = [a.clone(), b.clone()];
        let mut local = state.local;
        let mut mean = state.mean;
        let mut sums = [[0.0; 2]; 2];
        let mut pos = 0;
        let size = state.exchange();
        let bits = |rails: Rails| rails.map(f64::to_bits);
        let mut worker = Worker::default();
        // A partial start, one-sample finish, uninterrupted exchange,
        // then a partial run using the newly reconciled supply.
        for len in [size - 1, 1, size, 1] {
            let staged = [0.7, -0.3].map(|input| vec![Staged { input, drive: None }; len]);
            let mut solved = [(); 2].map(|_| vec![0.0; len]);
            let mut run = Exchanged::begin(
                &mut state,
                &mut a,
                &mut b,
                &mut worker,
                0,
                len,
                Duration::ZERO,
            );
            run.solve(&mut a, &mut b, &staged, &mut solved);

            for c in 0..2 {
                for (i, entry) in staged[c].iter().enumerate() {
                    let y = lanes[c].sample_at_rail(entry.input, Some(local[c].rail()));
                    assert_eq!(solved[c][i].to_bits(), y.to_bits());
                    let draw = lanes[c].amp.shared_draw().0;
                    assert_eq!(bits(run.draws[c][i]), bits(draw));
                    local[c].advance(total(draw, mean[1 - c], [0.0; 2]));
                    sums[c] = total(sums[c], draw, [0.0; 2]);
                }
            }
            // Replay only after both lanes' draws have matched the reference.
            for (&left, &right) in run.draws[0][..len].iter().zip(&run.draws[1]) {
                shared.advance(total(left, right, [0.0; 2]));
            }
            pos += len;
            if pos == size {
                local = [shared; 2];
                mean = sums.map(|sum| sum.map(|x| x / size as f64));
                sums = [[0.0; 2]; 2];
                pos = 0;
            }
            run.end(&mut a, &mut b);
            assert_eq!(bits(Supply::of(&mut a).rail()), bits(shared.rail()));
            assert_eq!((state.pos, state.count), (pos, pos));
            assert_eq!(state.mean.map(bits), mean.map(bits));
            assert_eq!(state.sum.map(bits), sums.map(bits));
            assert_eq!(
                state.local.map(|s| bits(s.rail())),
                local.map(|s| bits(s.rail()))
            );
        }
    }
}

#[test]
fn vintage_worker_matches_inline_across_partial_callbacks_and_timeouts() {
    let stage = class_ab(
        RATE,
        CircuitSolverRate::Standard,
        CircuitModel::SsFeedback(SS_FEEDBACK_VINTAGE),
    );
    // Leave a partial exchange at the end too, so the fingerprint checks
    // both local supplies before reconciliation.
    let input = signal(29 * 131, RATE, 1.5);
    let want = render(stage.clone(), &input, 131, Mode::Inline);
    assert_ne!(want.1[1], 0, "partial exchange");
    assert_eq!(want.1[2], 1, "lanes split");
    for (name, mode) in [
        ("healthy", Mode::Worker),
        ("stall", Mode::Stalled),
        ("abandon", Mode::Hurried),
        ("pending hand-back", Mode::HeldHandback),
    ] {
        let got = render(stage.clone(), &input, 131, mode);
        assert_same(name, &got, &want);
        assert_eq!(got.2 == 0, matches!(mode, Mode::Worker), "{name}");
    }
}

/// Reset returns the coupling to the joined state of a fresh build.
#[test]
fn reset_restores_a_fresh_build() {
    let fresh = stereo_class_ab(RATE, CircuitSolverRate::Standard);
    let input = signal(4_800, RATE, 1.2);
    let mut used = fresh.clone();
    let [mut l, mut r] = input.clone();
    used.process(&mut [&mut l, &mut r]);
    used.reset();
    // Solver statistics are cumulative; compare the output.
    let want = render(fresh, &input, 128, Mode::Inline).0;
    assert_eq!(render(used, &input, 128, Mode::Inline).0, want);
}

/// The cathode-bias SET and push-pull triode chassis split by
/// [`TUBE_SUB_BLOCK`]. Coupled every sample, the split lanes reproduce
/// the sample-synchronous chassis bit for bit, on the worker too: the
/// replayed draws, the local supplies and the staging add nothing.
#[test]
fn tube_lanes_at_one_sample_match_the_sample_synchronous_chassis() {
    let input = signal(2_400, RATE, 1.6);
    for (name, mut stage) in [
        ("cathode SET", cathode_set()),
        ("push-pull triode", pp_triode()),
    ] {
        assert_eq!(blocks(&stage).exchange, TUBE_SUB_BLOCK, "{name}");
        stage.chassis.as_deref_mut().unwrap().set_exchange(1);
        let mut synchronous = stage.clone();
        synchronous.couple_every_sample();
        let run = |mut stage: CircuitStage| {
            let mut out = input.clone();
            let [left, right] = &mut out;
            for (l, r) in left.chunks_mut(128).zip(right.chunks_mut(128)) {
                stage.process(&mut [l, r]);
            }
            (out, stage)
        };
        let (want, synchronous) = run(synchronous);
        let mut coarser = stage.clone();
        let state = coarser.chassis.as_deref_mut().unwrap();
        state.set_exchange(TUBE_SUB_BLOCK);
        assert_ne!(
            run(coarser).0,
            want,
            "{name}: sub-blocks couple differently"
        );
        let (inline, split) = run(stage.clone());
        let (worker, _, _) = render(stage, &input, 128, Mode::Worker);
        for (mode, got) in [("inline", inline), ("worker", worker)] {
            for lane in 0..2 {
                for (n, (a, b)) in got[lane].iter().zip(&want[lane]).enumerate() {
                    assert_eq!(
                        a.to_bits(),
                        b.to_bits(),
                        "{name}, {mode}: lane {lane}, frame {n}"
                    );
                }
            }
        }
        assert_eq!(chassis_rail(&split), chassis_rail(&synchronous), "{name}");
        for (x, y) in split.chans.iter().zip(&synchronous.chans) {
            assert_eq!(lane_bits(&x.solver), lane_bits(&y.solver), "{name}");
        }
    }
}

/// Tube lanes split by [`TUBE_SUB_BLOCK`] give the same bits inline, on
/// the worker, with a late worker, abandoned anywhere in the exchange,
/// with a pending hand-back and at another callback size, through a
/// budget recovery and overdrive.
#[test]
fn tube_lanes_match_across_threads_and_timeouts() {
    for (name, mut stage) in [
        ("cathode SET", cathode_set()),
        ("push-pull triode", pp_triode()),
    ] {
        // An empty budget at the start: both lanes skip, then recover.
        for lane in &mut stage.chans {
            lane.solver.credit = -40.0;
        }
        let input = signal(2_400, RATE, 2.0);
        let mut probe = stage.clone();
        let [mut l, mut r] = input.clone();
        probe.process(&mut [&mut l, &mut r]);
        let stats = probe.solve_stats();
        assert!(stats.resets >= 2 && stats.skipped > 0, "{name}: {stats:?}");
        if name == "cathode SET" {
            // An edit that keeps the circuit's build hands the playing
            // supply to the lanes, and its exchange with it.
            let exchange = |stage: &CircuitStage| {
                let state = blocks(stage);
                let bits = |r: [[f64; 2]; 2]| r.map(|r| r[0].to_bits());
                let local = state.local.map(|s| s.rail()[0].to_bits());
                (state.pos, local, bits(state.mean), bits(state.sum))
            };
            let mut edited = cathode_set();
            edited.inherit_rectified_state(&probe);
            assert_eq!(chassis_rail(&edited), chassis_rail(&probe));
            assert_eq!(exchange(&edited), exchange(&probe));
        }
        let want = render(stage.clone(), &input, 128, Mode::Inline);
        assert!(want.1[2] == 1, "{name}: the lanes stay split");
        let worker = render(stage.clone(), &input, 128, Mode::Worker);
        assert_same(name, &worker, &want);
        assert_eq!(worker.2, 0);
        let stalled = render(stage.clone(), &input, 128, Mode::Stalled);
        assert_same(&format!("{name}, stalled"), &stalled, &want);
        assert!(stalled.2 > 0, "{name}: the stalls time out");
        let hurried = render(stage.clone(), &input, 128, Mode::Hurried);
        assert_same(&format!("{name}, hurried"), &hurried, &want);
        assert!(hurried.2 > 0, "{name}: the worker is abandoned");
        // A callback that finds the lane still on the worker solves
        // inline and counts the pending hand-back.
        let held = render(stage.clone(), &input, 128, Mode::HeldHandback);
        assert_same(&format!("{name}, held hand-back"), &held, &want);
        assert!(held.2 > 0, "{name}: hand-backs were pending");
        let odd = render(stage.clone(), &input, 131, Mode::Worker);
        assert_same(&format!("{name}, 131 frames"), &odd, &want);
    }
}

mod coverage;
