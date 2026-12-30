//! Class AB worker continuity and overload work limits.

use super::{Chain, ChainConfig, quiet_output, spec};
use crate::math::db::db_to_lin;
use audivane_protocol::{EqProfile, RateTarget};
use std::f64::consts::PI;

fn flat_profile(preamp_db: f64) -> EqProfile {
    EqProfile {
        name: "flat".into(),
        preamp_db,
        ..Default::default()
    }
}

/// The feedback worker is held through every callback of blocks 12..84
/// (gated, not slept): each block that hands it the right lane times out and
/// recomputes the lane inline, bit for bit, and the mains stay continuous.
#[test]
fn late_feedback_workers_keep_playback_and_mains_continuous() {
    use crate::chain::workers::LanePool;
    use crate::worker_gate::{pausable_pool, worker_fence};
    use audivane_protocol::harmonics_system;
    use std::sync::Arc;
    use std::sync::atomic::Ordering::Relaxed;
    use std::time::Duration;

    const BLOCK: usize = 256;
    let config = ChainConfig {
        harmonics: Some(harmonics_system("class_ab_ss_amp").unwrap().to_config()),
        upsampler: crate::upsampling::resample::ManualConfig {
            target: RateTarget::Ratio(4),
            taps: 256,
            ..Default::default()
        }
        .into_upsampler_config()
        .unwrap(),
        output: quiet_output(),
        ..ChainConfig::neutral()
    };
    let mut actual = Chain::new(spec(config.clone(), 2, BLOCK));
    let mut reference = Chain::new(spec(config, 2, BLOCK));
    let make_pool = |workers| {
        let pool = LanePool::spawn(workers, |_| ()).unwrap();
        assert!(pool.wait_started(Duration::from_secs(1)));
        pool.set_min_wait(Duration::from_secs(1));
        pool
    };
    let (channel_pool, armed, release) = pausable_pool();
    channel_pool.set_min_wait(Duration::from_secs(1));
    let reference_pool = make_pool(1);
    let up_pool = make_pool(2);
    assert!(actual.attach_workers(&channel_pool));
    assert!(reference.attach_workers(&reference_pool));
    assert!(actual.enable_stage_overlap(&up_pool, BLOCK));
    assert!(reference.enable_stage_overlap(&up_pool, BLOCK));

    let supply = |chain: &Chain| {
        chain
            .pipeline
            .harmonics
            .as_ref()
            .unwrap()
            .last_circuit()
            .unwrap()
            .feedback_supply()
    };
    let fs = |pcm| f64::from(pcm) / 2_147_483_648.0;
    let mut input = [0.0_f32; BLOCK * 2];
    let mut got = vec![0; actual.output_frames(BLOCK) * 2];
    let mut want = got.clone();
    let mut previous_right = 0.0;
    let mut late_before_stalls = 0;
    for block in 0..100 {
        for (i, frame) in input.as_chunks_mut::<2>().0.iter_mut().enumerate() {
            let phase = std::f64::consts::TAU * 937.5 * (block * BLOCK + i) as f64 / 48_000.0;
            *frame = [(0.85 * phase.sin()) as f32, (0.85 * phase.cos()) as f32];
        }
        reference.process_f32(&input, &mut want);
        let held = (12..84).contains(&block);
        if held {
            // Earlier jobs are back; the worker holds until released.
            worker_fence(&channel_pool, 0, Some(Arc::clone(&armed)));
        }
        actual.process_f32(&input, &mut got);
        if held {
            release.send(()).unwrap();
        }
        // A late worker's lane is recomputed inline from its checkpoint.
        assert_eq!(got, want, "block {block}");
        if block >= 8 {
            for lane in 0..2 {
                let peak = got
                    .iter()
                    .skip(lane)
                    .step_by(2)
                    .map(|&v| fs(v).abs())
                    .fold(0.0, f64::max);
                assert!(peak > 0.8, "block {block}, lane {lane}, peak {peak}");
            }
            assert!((fs(got[1]) - previous_right).abs() < 0.04);
        }
        previous_right = fs(*got.last().unwrap());
        let (phase, rails) = supply(&actual);
        let (want_phase, want_rails) = supply(&reference);
        assert_eq!(phase, want_phase, "rectifier phase at block {block}");
        assert_eq!(rails, want_rails, "reservoir at block {block}");
        let late = actual.worker_late_blocks();
        assert_eq!(late, channel_pool.stats().late_blocks.load(Relaxed));
        if block == 11 {
            late_before_stalls = late;
        }
        if block == 83 {
            assert!(late >= late_before_stalls + 2, "repeated timeouts: {late}");
        }
    }

    // Give the accounting a known elapsed period independently of the
    // test runner's scheduling of the real inline solves above.
    use crate::harmonics::circuit::FeedbackWork;
    let late = actual.worker_late_blocks();
    let split = actual.pipeline.split.as_mut().unwrap();
    split.period_start -= Duration::from_secs(1);
    split.feedback_work = FeedbackWork::InlineFallback;
    actual.pipeline.complete_feedback_block(BLOCK);
    actual.pipeline.complete_feedback_block(BLOCK);
    assert_eq!(actual.worker_late_blocks(), late + 1);
    assert_eq!(channel_pool.stats().late_blocks.load(Relaxed), late + 1);
}

#[test]
fn feedback_overload_limits_power_stage_work_per_block() {
    assert_hot_power_stage_work(&[20, 10_000]);
}

fn assert_hot_power_stage_work(frequencies: &[usize]) {
    use audivane_protocol::{
        CircuitSolverRate, HarmonicsDeviceKind, HarmonicsModelKind, harmonics_system,
    };
    use std::f64::consts::TAU;

    const BLOCK: usize = 128;
    const RATE: usize = 48_000;
    let mut config = harmonics_system("tube_pre_ss_power").unwrap().to_config();
    for device in &mut config.devices {
        if let HarmonicsDeviceKind::Amplifier(amp) = &mut device.kind
            && amp.circuit.is_some()
        {
            amp.active_model = HarmonicsModelKind::Circuit;
        }
    }
    // A Source edited 24 dB hotter: far past what the knob and the gain
    // switch reach (6 dB over the power amp's clip), where every frequency
    // settles under the cap.
    scale_device(&mut config, "source", 24.0);
    for tier in [CircuitSolverRate::Standard, CircuitSolverRate::High] {
        for circuit in config.active_circuits_mut() {
            circuit.solver_rate = tier;
        }
        for &hz in frequencies {
            let mut chain = Chain::new(spec(
                ChainConfig {
                    harmonics: Some(config.clone()),
                    eq: Some(flat_profile(0.001)),
                    ..ChainConfig::neutral()
                },
                2,
                BLOCK,
            ));
            let power = |chain: &Chain| {
                let circuit = chain
                    .pipeline
                    .harmonics
                    .as_ref()
                    .unwrap()
                    .last_circuit()
                    .unwrap();
                circuit.solve_stats().iters
            };
            // Same work per output period at both solver rates. Allow a
            // little more than the 1186 evaluations the stereo credit refills
            // in one block for the lane reserves.
            const MAX_EVALS: u64 = 1_222;
            let mut out = [0; BLOCK * 2];
            for block in 0..64 {
                let mut input = [0.0_f32; BLOCK * 2];
                for (i, frame) in input.as_chunks_mut::<2>().0.iter_mut().enumerate() {
                    let at = block * BLOCK + i;
                    let phase = TAU * (at * hz % RATE) as f64 / RATE as f64;
                    let attack = (at as f64 / 1680.0).min(1.0);
                    let gain = 10f64.powf(-0.001 / 20.0) * (0.5 - 0.5 * (0.5 * TAU * attack).cos());
                    *frame = [(gain * phase.cos()) as f32, (-gain * phase.sin()) as f32];
                }
                let before = power(&chain);
                chain.process_f32(&input, &mut out);
                let evaluations = power(&chain) - before;
                if block >= 38 {
                    assert!(
                        evaluations <= MAX_EVALS,
                        "{tier:?}, {hz} Hz block {block}: {evaluations}"
                    );
                }
            }
        }
    }
}

#[test]
fn feedback_overload_late_crest_preserves_the_earlier_callback_audio() {
    use crate::{Stage, harmonics::Harmonics};
    use audivane_protocol::{CircuitSolverRate, harmonics_system};
    use std::f64::consts::TAU;

    const RATE: usize = 48_000;
    const BLOCK: usize = 1_024;
    const FIRST: usize = 4_096;
    const SECOND_START: usize = FIRST + 1_000 - 188 + 1;
    let mut config = harmonics_system("class_ab_ss_amp").unwrap().to_config();
    for tier in [CircuitSolverRate::Standard, CircuitSolverRate::High] {
        config.active_circuits_mut().next().unwrap().solver_rate = tier;
        let mut prepared = Harmonics::try_new(&config, RATE as f64, 1).unwrap();
        prepared.set_master_volume_db(0.0);
        let render = |late, frames| {
            let mut stage = prepared.clone();
            let mut samples: Vec<f64> = (0..frames)
                .map(|i: usize| {
                    let t = i.saturating_sub(FIRST);
                    let tone = |hz| (TAU * (i * hz % RATE) as f64 / RATE as f64).cos();
                    let backing = 0.22 * tone(37) + 0.02 * tone(335);
                    let shape = |center, half: usize| {
                        let distance = t.abs_diff(center).min(half);
                        0.5 + 0.5 * (PI * distance as f64 / half as f64).cos()
                    };
                    let crest = shape(75, 48) + if late { shape(1_000, 188) } else { 0.0 };
                    let peak = if t < 256 { 1.995 } else { -1.995 };
                    backing + (peak - backing) * crest
                })
                .collect();
            for block in samples.chunks_mut(BLOCK) {
                stage.process(&mut [block]);
            }
            (samples, stage.last_circuit().unwrap().solve_stats().skipped)
        };
        let (both, late_skips) = render(true, 6 * BLOCK);
        let (early_only, early_skips) = render(false, 6 * BLOCK);
        let (prefix, skipped) = render(true, SECOND_START);
        let matches_prefix = |samples: &[f64]| {
            both[..SECOND_START]
                .iter()
                .map(|x| x.to_bits())
                .eq(samples[..SECOND_START].iter().map(|x| x.to_bits()))
        };

        assert_eq!(skipped, 0, "{tier:?} before the second crest");
        assert!(
            late_skips > early_skips,
            "{tier:?} late crest must spend the budget"
        );
        assert!(
            matches_prefix(&early_only),
            "{tier:?} late crest changed earlier audio"
        );
        assert!(
            matches_prefix(&prefix),
            "{tier:?} callback size changed earlier audio"
        );
    }
}

#[test]
fn feedback_overload_caps_hard_drive_from_the_first_callback() {
    use audivane_protocol::{CircuitSolverRate, harmonics_system};
    use std::f64::consts::TAU;

    const RATE: usize = 48_000;
    const BLOCK: usize = 128;
    // 40% of one 128-frame period at 1.8 us per evaluation, plus
    // one 16-evaluation carry, gives 609 evaluations per lane.
    const LIMIT: u64 = 609;
    let mut harmonics = harmonics_system("class_ab_ss_amp").unwrap().to_config();
    harmonics.active_circuits_mut().next().unwrap().solver_rate = CircuitSolverRate::Standard;
    // 12 dB over the amp's clip: the gain switch at +6 and the amp's input
    // gain (its sensitivity) 6 dB up.
    harmonics.amp_gain = audivane_protocol::AmpGain::Plus6;
    for device in &mut harmonics.devices {
        if let audivane_protocol::HarmonicsDeviceKind::Amplifier(amp) = &mut device.kind {
            amp.input_gain_db += 6.0;
        }
    }
    let spec = spec(
        ChainConfig {
            harmonics: Some(harmonics),
            eq: Some(EqProfile::default()),
            ..ChainConfig::neutral()
        },
        2,
        BLOCK,
    );
    let gain = 10.0_f64.powf(-0.001 / 20.0);
    let mut input = [0.0; BLOCK * 2];
    for (i, frame) in input.as_chunks_mut::<2>().0.iter_mut().enumerate() {
        let phase = TAU * (i * 10_000 % RATE) as f64 / RATE as f64;
        let (sin, cos) = phase.sin_cos();
        *frame = [(gain * sin) as f32, (gain * cos) as f32];
    }
    for worker in [false, true] {
        let mut chain = Chain::new(spec.clone());
        chain.set_harmonics_master_volume(0.0);
        if worker {
            let pool = crate::chain::workers::LanePool::spawn(1, |_| ()).unwrap();
            assert!(pool.wait_started(std::time::Duration::from_secs(10)));
            // The first callback must reach the solver even if this test's
            // worker is descheduled. This case measures evaluation counts.
            pool.set_min_wait(std::time::Duration::from_secs(30));
            assert!(chain.attach_workers(&pool));
        }
        chain.process_f32(&input, &mut [0; BLOCK * 2]);
        let circuit = chain
            .pipeline
            .harmonics
            .as_ref()
            .unwrap()
            .last_circuit()
            .unwrap();
        for (lane, evaluations) in circuit.solve_iters_by_lane().enumerate() {
            assert!(
                evaluations > 0 && evaluations <= LIMIT,
                "worker={worker}, lane {lane}: {evaluations} evaluations, bound {LIMIT}"
            );
        }
    }
}

fn overload_matrix_frequencies(
    config: &audivane_protocol::HarmonicsConfig,
    input_db: f64,
    knob_db: f64,
    frequencies: &[usize],
) -> String {
    use std::f64::consts::TAU;
    const BLOCK: usize = 128;
    const RATE: usize = 48_000;
    let mut row = String::new();
    for &hz in frequencies {
        let mut chain = Chain::new(spec(
            ChainConfig {
                harmonics: Some(config.clone()),
                eq: Some(flat_profile(0.001)),
                ..ChainConfig::neutral()
            },
            2,
            BLOCK,
        ));
        chain.set_harmonics_master_volume(knob_db);
        let power = |chain: &Chain| {
            let circuit = chain
                .pipeline
                .harmonics
                .as_ref()
                .unwrap()
                .last_circuit()
                .unwrap();
            circuit.solve_stats().iters
        };
        let mut out = [0; BLOCK * 2];
        let (mut all, mut settled, mut limited) = (0, 0, 0);
        for block in 0..64 {
            let mut input = [0.0_f32; BLOCK * 2];
            for (i, frame) in input.as_chunks_mut::<2>().0.iter_mut().enumerate() {
                let at = block * BLOCK + i;
                let phase = TAU * (at * hz % RATE) as f64 / RATE as f64;
                let attack = (at as f64 / 1680.0).min(1.0);
                let gain = 10f64.powf(input_db / 20.0) * (0.5 - 0.5 * (0.5 * TAU * attack).cos());
                *frame = [(gain * phase.cos()) as f32, (-gain * phase.sin()) as f32];
            }
            let before = power(&chain);
            chain.process_f32(&input, &mut out);
            let evaluations = power(&chain) - before;
            all = all.max(evaluations);
            if block >= 38 {
                settled = settled.max(evaluations);
            }
            let c = chain
                .pipeline
                .harmonics
                .as_ref()
                .unwrap()
                .last_circuit()
                .unwrap();
            limited += usize::from(c.feedback_overload_rendering());
        }
        row += &format!(" {hz:>5}: {all:>5}/{settled:>5} L{limited:<2}");
    }
    row
}

fn matrix_config(
    id: &str,
    tier: audivane_protocol::CircuitSolverRate,
) -> audivane_protocol::HarmonicsConfig {
    use audivane_protocol::{HarmonicsDeviceKind, HarmonicsModelKind, harmonics_system};
    let mut config = harmonics_system(id).unwrap().to_config();
    for device in &mut config.devices {
        if let HarmonicsDeviceKind::Amplifier(amp) = &mut device.kind
            && amp.circuit.is_some()
        {
            amp.active_model = HarmonicsModelKind::Circuit;
        }
    }
    for circuit in config.active_circuits_mut() {
        circuit.solver_rate = tier;
    }
    config
}

fn scale_device(config: &mut audivane_protocol::HarmonicsConfig, id: &str, db: f64) {
    for d in &mut config.devices {
        if d.id == id {
            d.outputs
                .iter_mut()
                .for_each(|o| o.nominal_peak_v *= 10f64.powf(db / 20.0));
        }
    }
}

/// Clean playback below the amp's clip (full scale clips at the knob's top
/// at Gain 0) never engages the budget, at any gain switch, with the knob
/// 3 dB under the clip (treble reaches the rails a little before 1 kHz).
#[test]
fn feedback_overload_stays_off_below_the_power_amp_clip() {
    assert_overload_stays_off_below_clip("class_ab_ss_amp", &[20, 10_000]);
}

fn assert_overload_stays_off_below_clip(id: &str, frequencies: &[usize]) {
    use audivane_protocol::{AmpGain, CircuitSolverRate};
    for (gain, knob) in [
        (AmpGain::Unity, -3.0),
        (AmpGain::Plus3, -6.0),
        (AmpGain::Plus6, -9.0),
    ] {
        let mut config = matrix_config(id, CircuitSolverRate::Standard);
        config.amp_gain = gain;
        let row = overload_matrix_frequencies(&config, -0.001, knob, frequencies);
        let cells = matrix_cells(&row);
        assert_eq!(cells.len(), frequencies.len());
        assert!(
            cells.iter().all(|&(_, limited)| limited == 0),
            "{id} {gain:?}: {row}"
        );
    }
}

/// Stereo program for the overload tests (no corpus in the repo): a
/// decaying kick on every beat, a bass line, a midrange chord and bright
/// noise (hi-hats), each channel its own mix, scaled to `peak` over the
/// whole excerpt. `treble` weights the bright part.
fn program(rate: usize, frames: usize, peak: f64, treble: f64) -> Vec<[f64; 2]> {
    use std::f64::consts::TAU;
    let mut seed = 0x2545_f491_4f6c_dd1du64;
    let mut noise = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed >> 11) as f64 / (1u64 << 52) as f64 - 1.0
    };
    let (mut last, mut bright) = ([0.0; 2], [0.0; 2]);
    let mut out: Vec<[f64; 2]> = (0..frames)
        .map(|n| {
            let t = n as f64 / rate as f64;
            let beat = t % 0.5;
            let kick =
                (-beat / 0.08).exp() * (TAU * (50.0 + 60.0 * (-beat / 0.02).exp()) * beat).sin();
            let bass = (TAU * [55.0, 73.4, 65.4, 49.0][(t / 1.0) as usize % 4] * t).sin();
            let chord: f64 = [261.6, 329.6, 392.0, 523.3]
                .iter()
                .map(|hz| (TAU * hz * t).sin())
                .sum();
            let hat = (-(t % 0.125) / 0.03).exp();
            std::array::from_fn(|c| {
                // A first difference makes the noise bright.
                let white = noise();
                bright[c] = white - last[c];
                last[c] = white;
                let pan = [0.8, 1.2][c];
                0.9 * kick + 0.5 * bass * pan + 0.12 * chord / pan + treble * hat * bright[c] * 0.35
            })
        })
        .collect();
    let top = out.iter().flatten().fold(0.0_f64, |a, v| a.max(v.abs()));
    for frame in &mut out {
        *frame = frame.map(|v| v * peak / top);
    }
    out
}

/// The hard cap on the class AB amp ([`crate::harmonics::circuit::solver::work_cap`]),
/// whatever the drive, at 48 and 176.4 kHz with 128-frame callbacks: no
/// lane spends more than the span's share per solver sample of a callback
/// (plus one admitted solve per span), nor more than the sustained rate
/// over a run (plus the bucket). The signals need more than that without
/// the cap (checked on an uncapped copy): a steady 1 kHz tone 2 dB over the
/// clip (sustained), a tone 12 dB over it, and a burst of program with a
/// bright lead (a full-scale 3 kHz square) after quiet callbacks (span).
#[test]
fn every_callback_stays_under_the_evaluation_cap_at_48k() {
    assert_callback_evaluation_cap(48_000, 192_000);
}

fn assert_callback_evaluation_cap(rate: usize, solver_rate: usize) {
    use crate::harmonics::circuit::solver::work_cap::{
        CAP_SAMPLES, FEEDBACK_CLIP_UNITS, FEEDBACK_DEPTH, FEEDBACK_SPAN_QUARTERS,
        FEEDBACK_SUSTAINED,
    };
    use crate::{Stage, harmonics::Harmonics};
    use audivane_protocol::{CircuitSolverRate, harmonics_system};
    use std::f64::consts::TAU;
    const BLOCK: usize = 128;
    let share = f64::from(FEEDBACK_SPAN_QUARTERS) / 4.0;
    let mut config = harmonics_system("class_ab_ss_amp").unwrap().to_config();
    config.active_circuits_mut().next().unwrap().solver_rate = CircuitSolverRate::Standard;
    let samples = BLOCK * solver_rate / rate;
    let spans = (samples / CAP_SAMPLES) as f64;
    let tone = |db: f64, blocks: usize| -> Vec<[f64; 2]> {
        (0..blocks * BLOCK)
            .map(|n| {
                let phase = TAU * (n * 1_000 % rate) as f64 / rate as f64;
                let g = db_to_lin(db) * (n as f64 / 768.0).min(1.0);
                [g * phase.cos(), -g * phase.sin()]
            })
            .collect()
    };
    // Program with a full-scale 3 kHz square on top: the costliest stress.
    let loud = |blocks: usize| {
        program(rate, blocks * BLOCK, 0.3, 1.0)
            .into_iter()
            .enumerate()
            .map(|(n, [l, r])| {
                let phase = TAU * (n * 3_000 % rate) as f64 / rate as f64;
                [l + phase.cos().signum(), r - phase.sin().signum()]
            })
            .collect::<Vec<_>>()
    };
    let quiet = program(rate, 24 * BLOCK, 0.1, 1.0);
    let burst: Vec<[f64; 2]> = quiet.into_iter().chain(loud(48)).collect();
    // The stock amp clips at 0 dB at Gain 0; a bare stage passes overs
    // as given. A steady tone at any drive now fits under the sustained rate
    // (its free work peaks near the clip at about 5.4 a sample), so the
    // steady case holds the costliest stress for the whole run.
    for (name, signal) in [
        ("steady", loud(160 * 4 * BLOCK / samples)),
        ("tone", tone(12.0, 48)),
        ("burst", burst),
    ] {
        // The busiest callback and the whole run, per solver sample.
        let play = |capped: bool| {
            let mut stage = Harmonics::try_new(&config, rate as f64, 2).unwrap();
            stage.set_master_volume_db(0.0);
            if !capped {
                stage.lift_work_cap();
            }
            let mut before: Vec<u64> = vec![0; 2];
            let mut busiest = 0.0_f64;
            for chunk in signal.as_chunks::<BLOCK>().0 {
                let mut left: [f64; BLOCK] = std::array::from_fn(|i| chunk[i][0]);
                let mut right: [f64; BLOCK] = std::array::from_fn(|i| chunk[i][1]);
                stage.process(&mut [&mut left, &mut right]);
                let circuit = stage.last_circuit().unwrap();
                let overrun =
                    (circuit.solve_stats().max_iter as usize + FEEDBACK_CLIP_UNITS) as f64;
                for (lane, now) in circuit.work_units_by_lane().enumerate() {
                    let spent = (now - before[lane]) as f64;
                    assert!(
                        !capped || spent <= share * samples as f64 + spans * overrun,
                        "{rate} Hz {name}, lane {lane}: {spent} weighted units"
                    );
                    busiest = busiest.max(spent / samples as f64);
                    before[lane] = now;
                }
            }
            let circuit = stage.last_circuit().unwrap();
            let run = (signal.len() / BLOCK * samples) as f64;
            let overrun = (circuit.solve_stats().max_iter as usize + FEEDBACK_CLIP_UNITS) as f64;
            let whole = circuit
                .work_units_by_lane()
                .map(|n| (n as f64 - FEEDBACK_DEPTH - overrun) / run)
                .fold(0.0, f64::max);
            (busiest, whole)
        };
        let (busiest, whole) = play(true);
        assert!(
            whole <= FEEDBACK_SUSTAINED,
            "{rate} Hz {name}: {whole} per sample sustained"
        );
        let (free_busiest, free_whole) = play(false);
        match name {
            "steady" => assert!(free_whole > FEEDBACK_SUSTAINED, "{rate} Hz: {free_whole}"),
            "burst" if samples == BLOCK => {
                assert!(
                    free_busiest > share && busiest <= share + 1.0,
                    "{rate} Hz: {free_busiest}"
                );
            }
            _ => {}
        }
    }
}

/// Each cell of an overload matrix row: the settled work and the blocks
/// the budget rendered.
fn matrix_cells(row: &str) -> Vec<(u64, u64)> {
    row.split(':')
        .skip(1)
        .map(|cell| {
            let settled = cell.split('/').nth(1).unwrap().split_whitespace().next();
            let limited = cell.split(" L").nth(1).unwrap().split_whitespace().next();
            (
                settled.unwrap().parse().unwrap(),
                limited.unwrap().parse().unwrap(),
            )
        })
        .collect()
}
