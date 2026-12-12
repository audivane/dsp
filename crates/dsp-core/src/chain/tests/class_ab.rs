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

/// The normal callback workload: clean tones up to 3 dB under the amp's
/// clip (full scale at the knob's top) keep the feedback amp's work per
/// block under a fixed ceiling once the attack settles (evaluation counts,
/// independent of wall time).
#[test]
fn feedback_clean_signals_keep_steady_work_per_block() {
    use audivane_protocol::{HarmonicsDeviceKind, HarmonicsModelKind, harmonics_system};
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
    // Measured at the Standard floor: 3.1 to 3.25 evaluations per solver
    // sample on both lanes once settled.
    const PER_SAMPLE: f64 = 3.5;
    for (hz, db) in [(100, -3.0), (1000, -9.0), (1000, -3.0), (10000, -3.0)] {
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
            (circuit.solve_stats().iters, circuit.circuit_rate())
        };
        let samples = 2 * BLOCK * power(&chain).1 as usize / RATE;
        let mut out = [0; BLOCK * 2];
        for block in 0..96 {
            let mut input = [0.0_f32; BLOCK * 2];
            for (i, frame) in input.as_chunks_mut::<2>().0.iter_mut().enumerate() {
                let at = block * BLOCK + i;
                let phase = TAU * (at * hz % RATE) as f64 / RATE as f64;
                let attack = (at as f64 / 1680.0).min(1.0);
                let gain = 10f64.powf(db / 20.0) * (0.5 - 0.5 * (0.5 * TAU * attack).cos());
                *frame = [(gain * phase.cos()) as f32, (-gain * phase.sin()) as f32];
            }
            let before = power(&chain).0;
            chain.process_f32(&input, &mut out);
            let evaluations = power(&chain).0 - before;
            if block >= 32 {
                assert!(
                    evaluations as f64 <= PER_SAMPLE * samples as f64,
                    "{hz} Hz {db:+} dBFS block {block}: {evaluations} for {samples} samples"
                );
            }
        }
    }
}

#[test]
fn feedback_overload_limits_power_stage_work_per_block() {
    assert_hot_power_stage_work(&[20, 10_000]);
}

#[cfg(feature = "qualification")]
#[test]
fn qualification_feedback_overload_limits_power_stage_work_across_tones() {
    assert_hot_power_stage_work(&[20, 100, 400, 1_000, 4_000, 10_000]);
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
fn feedback_overload_holds_between_bass_excursions_at_standard() {
    use audivane_protocol::CircuitSolverRate;
    assert_bass_overload_hold(
        CircuitSolverRate::Standard,
        &[(44_100, 64), (192_000, 64)],
        4,
    );
}

#[cfg(feature = "qualification")]
#[test]
fn qualification_feedback_overload_holds_over_more_bass_excursions() {
    use audivane_protocol::CircuitSolverRate;
    assert_bass_overload_hold(
        CircuitSolverRate::Standard,
        &[(44_100, 64), (192_000, 64)],
        5,
    );
    assert_bass_overload_hold(CircuitSolverRate::High, &[(48_000, 128), (768_000, 32)], 5);
}

fn assert_bass_overload_hold(
    tier: audivane_protocol::CircuitSolverRate,
    geometries: &[(usize, usize)],
    periods: usize,
) {
    use crate::{Stage, harmonics::Harmonics};
    use audivane_protocol::harmonics_system;
    use std::f64::consts::TAU;

    let mut config = harmonics_system("tube_pre_ss_power").unwrap().to_config();
    for circuit in config.active_circuits_mut() {
        circuit.solver_rate = tier;
    }
    for &(rate, frames) in geometries {
        let mut stage = Harmonics::try_new(&config, rate as f64, 2).unwrap();
        stage.set_master_volume_db(0.0);
        let limit = (2.0 * 0.4 / 1.8e-6 * frames as f64 / rate as f64).ceil() as u64 + 32;
        let mut before = stage.last_circuit().unwrap().solve_stats();
        let mut skips = 0;
        for start in (0..rate * periods / 20).step_by(frames) {
            let mut left = [0.0; 128];
            let mut right = [0.0; 128];
            for (i, (l, r)) in left.iter_mut().zip(&mut right).take(frames).enumerate() {
                *l = 3.98 * (TAU * ((start + i) * 20 % rate) as f64 / rate as f64).cos();
                *r = -*l;
            }
            stage.process(&mut [&mut left[..frames], &mut right[..frames]]);
            let after = stage.last_circuit().unwrap().solve_stats();
            // Check every callback over multiple cycles of the steady tone.
            if start >= rate / 10 {
                let evaluations = after.iters - before.iters;
                assert!(
                    evaluations <= limit,
                    "{tier:?}, {rate} Hz, {frames} frames at {start}: {evaluations} > {limit}"
                );
                skips += after.skipped - before.skipped;
            }
            before = after;
        }
        assert!(skips > 0, "{tier:?}, {rate} Hz, {frames} frames");
    }
}

#[test]
fn feedback_overload_preserves_ordinary_credit_after_brief_peak() {
    use crate::{Stage, harmonics::Harmonics};
    use audivane_protocol::{CircuitSolverRate, harmonics_system};
    use std::f64::consts::TAU;

    const RATE: isize = 48_000;
    const BLOCK: usize = 128;
    let mut config = harmonics_system("class_ab_ss_amp").unwrap().to_config();
    config.active_circuits_mut().next().unwrap().solver_rate = CircuitSolverRate::Standard;
    for peak in [1.40, 2.0] {
        let mut stage = Harmonics::try_new(&config, RATE as f64, 1).unwrap();
        stage.set_master_volume_db(0.0);
        for start in (0..RATE as usize / 10).step_by(BLOCK) {
            let mut input: [f64; BLOCK] = std::array::from_fn(|i| {
                let t = (start + i) as isize - 2048;
                let tone = (TAU * (t * 1000).rem_euclid(RATE) as f64 / RATE as f64).cos();
                let gain = if t.abs() <= 2 { peak } else { 0.25 };
                tone * gain
            });
            stage.process(&mut [&mut input]);
            let stats = stage.last_circuit().unwrap().solve_stats();
            assert_eq!(stats.skipped, 0, "{peak} FS, block at {start}");
            assert_eq!(stats.failed, 0, "{peak} FS, block at {start}");
        }
    }
}

#[test]
fn feedback_overload_bounds_bass_with_treble_between_rail_excursions() {
    use crate::{Stage, harmonics::Harmonics};
    use audivane_protocol::{CircuitSolverRate, harmonics_system};
    use std::f64::consts::TAU;

    const RATE: usize = 48_000;
    const BLOCK: usize = 128;
    const LIMIT: u64 = 1_218;
    let mut config = harmonics_system("class_ab_ss_amp").unwrap().to_config();
    for tier in [CircuitSolverRate::Standard, CircuitSolverRate::High] {
        config.active_circuits_mut().next().unwrap().solver_rate = tier;
        let mut stage = Harmonics::try_new(&config, RATE as f64, 2).unwrap();
        stage.set_master_volume_db(0.0);
        let mut before = stage.last_circuit().unwrap().solve_stats();
        for start in (0..RATE / 5).step_by(BLOCK) {
            let mut left = [0.0; BLOCK];
            let mut right = [0.0; BLOCK];
            for (i, (left, right)) in left.iter_mut().zip(&mut right).enumerate() {
                let t = start + i;
                let tone =
                    |offset, hz| (TAU * ((t + offset) * hz % RATE) as f64 / RATE as f64).cos();
                let treble = 0.25 * tone(0, 4_000);
                *left = 3.7 * tone(0, 20) + treble;
                *right = 3.7 * tone(RATE / (20 * 4), 20) + treble;
            }
            stage.process(&mut [&mut left, &mut right]);
            let after = stage.last_circuit().unwrap().solve_stats();
            if start >= RATE / 10 {
                let evaluations = after.iters - before.iters;
                assert!(
                    evaluations <= LIMIT,
                    "{tier:?} at {start}: {evaluations} > {LIMIT}"
                );
            }
            before = after;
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

// List the geometry explicitly so splitting the timing units cannot
// change the tier/channel assignment inherited from the original matrix.
macro_rules! feedback_rate_cases {
    ($($name:ident: $rate:literal, $tier:ident, $channels:literal;)*) => {
        $(
            #[test]
            fn $name() {
                assert_feedback_overload_callback_bound(
                    $rate, audivane_protocol::CircuitSolverRate::$tier, $channels,
                );
            }
        )*
    };
}

// The default sweep covers all six solver-to-DAC ratios in this matrix.
feedback_rate_cases! {
    feedback_overload_callback_bound_44k1: 44_100, Standard, 1;
    feedback_overload_callback_bound_176k4: 176_400, Standard, 2;
    feedback_overload_callback_bound_705k6: 705_600, Standard, 1;
    feedback_overload_callback_bound_48k: 48_000, High, 1;
    feedback_overload_callback_bound_96k: 96_000, Standard, 2;
    feedback_overload_callback_bound_384k: 384_000, Standard, 1;
}

// Qualification adds the High-tier counterparts for ratios covered above.
#[cfg(feature = "qualification")]
feedback_rate_cases! {
    feedback_overload_callback_bound_88k2: 88_200, High, 1;
    feedback_overload_callback_bound_352k8: 352_800, High, 2;
    feedback_overload_callback_bound_192k: 192_000, High, 2;
    feedback_overload_callback_bound_768k: 768_000, High, 1;
}

fn assert_feedback_overload_callback_bound(
    rate: usize,
    tier: audivane_protocol::CircuitSolverRate,
    channels: usize,
) {
    use crate::{Stage, harmonics::Harmonics};
    use audivane_protocol::harmonics_system;
    use std::f64::consts::TAU;

    let mut config = harmonics_system("class_ab_ss_amp").unwrap().to_config();
    for circuit in config.active_circuits_mut() {
        circuit.solver_rate = tier;
    }
    let mut stage = Harmonics::try_new(&config, rate as f64, channels).unwrap();
    stage.set_master_volume_db(0.0);
    let mut frame = 0;
    let mut render = |frames: usize| {
        let mut left = [0.0; 1024];
        let mut right = [0.0; 1024];
        for i in 0..frames {
            let phase = TAU * ((frame + i) * 4_000 % rate) as f64 / rate as f64;
            let (sin, cos) = phase.sin_cos();
            left[i] = 3.98 * cos;
            right[i] = 3.98 * sin;
        }
        frame += frames;
        let before = stage.last_circuit().unwrap().solve_stats();
        stage.process(&mut [&mut left[..frames], &mut right[..frames]][..channels]);
        let after = stage.last_circuit().unwrap().solve_stats();
        (after.iters - before.iters, after.skipped - before.skipped)
    };
    for _ in 0..(rate / 50).div_ceil(1024) {
        render(1024);
    }
    for frames in [32, 64, 127, 128, 256, 512, 1024] {
        // At most one 16-evaluation attempt carries across
        // the boundary. A downsampled callback can also get
        // one extra solver sample when its length is odd.
        let allowance = 0.4 / 1.8e-6 * frames as f64 / rate as f64;
        let limit = (allowance.ceil() as u64 + 18) * channels as u64;
        let (mut total, mut skips) = (0, 0);
        for _ in 0..8 {
            let (iters, skipped) = render(frames);
            assert!(
                iters <= limit,
                "{tier:?}, {rate} Hz, {channels}ch, {frames} frames: {iters} > {limit}"
            );
            total += iters;
            skips += skipped;
        }
        assert!(total > 0 && skips > 0);
    }
}

// Recurring brief peaks: the quiet backing between them recovers.
#[test]
fn feedback_overload_callback_bound_between_recurring_crests() {
    use crate::{Stage, harmonics::Harmonics};
    use audivane_protocol::{CircuitSolverRate, harmonics_system};
    use std::f64::consts::TAU;

    const RATE: usize = 48_000;
    const BLOCK: usize = 128;
    const PERIOD: usize = 1_536;
    const CREST: usize = 512;
    let mut config = harmonics_system("class_ab_ss_amp").unwrap().to_config();
    config.active_circuits_mut().next().unwrap().solver_rate = CircuitSolverRate::High;
    let mut stage = Harmonics::try_new(&config, RATE as f64, 1).unwrap();
    stage.set_master_volume_db(0.0);
    let mut before = stage.last_circuit().unwrap().solve_stats();
    let mut quiet_skips = 0;
    for start in (0..4 * PERIOD).step_by(BLOCK) {
        let mut input: [f64; BLOCK] = std::array::from_fn(|i| {
            let t = start + i;
            let tone = |hz| (TAU * (t * hz % RATE) as f64 / RATE as f64).cos();
            let backing = 0.22 * tone(37) + 0.02 * tone(335);
            let distance = (t % PERIOD).abs_diff(CREST);
            let shape = 0.5 + 0.5 * (0.5 * TAU * distance.min(48) as f64 / 48.0).cos();
            backing + (1.75 * backing.signum() - backing) * shape
        });
        stage.process(&mut [&mut input]);
        let after = stage.last_circuit().unwrap().solve_stats();
        // Observe the quiet backing from 10.7 ms after each crest center.
        if start % PERIOD >= CREST + 512 {
            quiet_skips += after.skipped - before.skipped;
            assert_eq!(after.failed, before.failed, "quiet block at {start}");
        }
        before = after;
    }
    // Keep the quiet-window allowance from before the fixed 60 ms hold.
    assert!(
        quiet_skips <= 695,
        "{quiet_skips} skips in the quiet windows"
    );
}

#[test]
fn circuit_totals_count_the_clip_and_stay_zero_on_a_clean_tone() {
    use audivane_protocol::harmonics_system;

    const BLOCK: usize = 256;
    // Gain +6: full scale drives the amp 6 dB past its clip (at 0 dB on
    // the knob at Gain 0).
    let mut harmonics = harmonics_system("class_ab_ss_amp").unwrap().to_config();
    harmonics.amp_gain = audivane_protocol::AmpGain::Plus6;
    let config = ChainConfig {
        harmonics: Some(harmonics),
        output: quiet_output(),
        ..ChainConfig::neutral()
    };
    let mut chain = Chain::new(spec(config, 2, BLOCK));
    assert_eq!(chain.circuit_totals(), Some(Default::default()));
    let mut out = vec![0i32; 2 * BLOCK];
    let mut play = |chain: &mut Chain, gain: f64| {
        for block in 0..150 {
            let x: Vec<f32> = (0..BLOCK)
                .flat_map(|n| {
                    let t = (block * BLOCK + n) as f64 / 48_000.0;
                    let v = (gain * (2.0 * PI * 1000.0 * t).sin()) as f32;
                    [v, v]
                })
                .collect();
            chain.process_f32(&x, &mut out);
        }
        chain.circuit_totals().unwrap()
    };
    let clean = play(&mut chain, db_to_lin(-18.0));
    assert_eq!(clean, Default::default());
    let hot = play(&mut chain, db_to_lin(-0.001));
    assert!(hot.clipped > 0, "{hot:?}");
    let reset = chain.circuit_totals().unwrap();
    chain.reset();
    let after = play(&mut chain, db_to_lin(-18.0));
    assert_eq!(after.since(reset).fallback, 0, "{after:?}");
}

/// One overload matrix row: per frequency, the most evaluations the feedback
/// amp used in any 128-frame block, and in the settled blocks (from 38 on).
#[cfg(feature = "qualification")]
fn overload_matrix_row(
    config: &audivane_protocol::HarmonicsConfig,
    input_db: f64,
    knob_db: f64,
) -> String {
    overload_matrix_frequencies(
        config,
        input_db,
        knob_db,
        &[20, 100, 400, 1_000, 4_000, 10_000],
    )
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

#[cfg(test)]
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

#[cfg(test)]
fn scale_device(config: &mut audivane_protocol::HarmonicsConfig, id: &str, db: f64) {
    for d in &mut config.devices {
        if d.id == id {
            d.outputs
                .iter_mut()
                .for_each(|o| o.nominal_peak_v *= 10f64.powf(db / 20.0));
        }
    }
}

/// A hybrid system whose Source is raised far in the editor drives its
/// power amp hard through the preamp: the budget engages and holds the
/// settled work under the per-callback cap at Standard and High.
#[test]
fn feedback_overload_sees_an_edited_hot_source() {
    use audivane_protocol::CircuitSolverRate;
    for tier in [CircuitSolverRate::Standard, CircuitSolverRate::High] {
        let config = matrix_config("tube_pre_ss_power", tier);
        let mut hot = config.clone();
        scale_device(&mut hot, "source", 24.0);
        let clean = overload_matrix_frequencies(&config, -0.001, -3.0, &[10_000]);
        let driven = overload_matrix_frequencies(&hot, -0.001, -3.0, &[10_000]);
        let [(clean_work, clean_limited)] = matrix_cells(&clean)[..] else {
            panic!("{tier:?}: expected a clean control");
        };
        let [(work, limited)] = matrix_cells(&driven)[..] else {
            panic!("{tier:?}: expected an edited-Source witness");
        };
        assert!(clean_work > 0 && clean_limited == 0, "{tier:?}: {clean}");
        assert!(
            work > 0 && work <= 1_222 && limited > 0,
            "{tier:?}: {driven}"
        );
    }
}

#[cfg(feature = "qualification")]
#[test]
fn qualification_feedback_overload_caps_an_edited_source_across_tones() {
    use audivane_protocol::CircuitSolverRate;
    for tier in [CircuitSolverRate::Standard, CircuitSolverRate::High] {
        let mut config = matrix_config("tube_pre_ss_power", tier);
        scale_device(&mut config, "source", 24.0);
        let row = overload_matrix_row(&config, -0.001, 0.0);
        for cell in row.split(':').skip(1) {
            let settled: u64 = cell
                .split('/')
                .nth(1)
                .unwrap()
                .split_whitespace()
                .next()
                .unwrap()
                .parse()
                .unwrap();
            assert!(settled <= 1_222, "{tier:?}: {row}");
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

#[cfg(feature = "qualification")]
#[test]
fn qualification_feedback_overload_stays_off_below_the_clip() {
    for id in ["class_ab_ss_amp", "tube_pre_ss_power"] {
        assert_overload_stays_off_below_clip(id, &[20, 100, 400, 1_000, 4_000, 10_000]);
    }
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
#[cfg(test)]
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

/// The realism bar: the stock class AB amp at Standard solves program 2 dB
/// over its clip (its crests may fall back for at most 0.1% of the samples,
/// none failed), and every sample of full-scale tones as far as they fit
/// the work cap, with the budget idle (100 Hz 1 dB under the clip, 1 kHz
/// 2 dB under: steady tones at the clip cost more than real time on the
/// reference laptop and may fall back); a tone 3.5 dB over the clip engages
/// the budget. The drive is placed from the amp's measured clip (the knob
/// level where a full-scale sine reaches it, with the gain switch), not an
/// assumed one. The corpus check is `qualification`'s
/// `music_corpus::class_ab_solves_cleanly_2_db_over_its_clip`.
#[cfg(feature = "qualification")]
#[test]
fn qualification_feedback_amp_solves_cleanly_to_2_db_over_its_clip() {
    use crate::harmonics::Harmonics;
    use audivane_protocol::{AmpGain, CircuitSolverRate};
    use std::f64::consts::TAU;
    const BLOCK: usize = 128;
    const RATE: usize = 48_000;
    const FRAMES: usize = RATE / 2;
    let config = |gain: AmpGain| {
        let mut config = matrix_config("class_ab_ss_amp", CircuitSolverRate::Standard);
        config.amp_gain = gain;
        config
    };
    // The knob that drives a full-scale sine `over_db` over the clip, with
    // the gain switch that keeps it under the knob's top.
    let knob_over = |gain: AmpGain, over_db: f64| {
        let clip = Harmonics::try_new(&config(gain), RATE as f64, 2)
            .unwrap()
            .measure_amp_clip_db()
            .expect("the class AB amp clips");
        let knob = clip + over_db;
        assert!(knob <= 0.0, "{gain:?}: clip at {clip:.2} dB on the knob");
        knob
    };
    let music = program(RATE, FRAMES, 1.0, 1.0);
    let run = |gain: AmpGain, knob_db: f64, hz: Option<usize>| {
        let mut chain = Chain::new(spec(
            ChainConfig {
                harmonics: Some(config(gain)),
                eq: Some(flat_profile(0.001)),
                ..ChainConfig::neutral()
            },
            2,
            BLOCK,
        ));
        chain.set_harmonics_master_volume(knob_db);
        let mut out = [0; BLOCK * 2];
        let mut limited = 0;
        for block in 0..FRAMES / BLOCK {
            let mut input = [0.0_f32; BLOCK * 2];
            for (i, frame) in input.as_chunks_mut::<2>().0.iter_mut().enumerate() {
                let at = block * BLOCK + i;
                let Some(hz) = hz else {
                    *frame = music[at].map(|v| v as f32);
                    continue;
                };
                let phase = TAU * (at * hz % RATE) as f64 / RATE as f64;
                let attack = (at as f64 / 1680.0).min(1.0);
                let g = 0.5 - 0.5 * (0.5 * TAU * attack).cos();
                *frame = [(g * phase.cos()) as f32, (-g * phase.sin()) as f32];
            }
            chain.process_f32(&input, &mut out);
            let circuit = chain.pipeline.harmonics.as_ref().unwrap().last_circuit();
            limited += usize::from(circuit.unwrap().feedback_overload_rendering());
        }
        let harmonics = chain.pipeline.harmonics.as_ref().unwrap();
        let stats = harmonics.last_circuit().unwrap().solve_stats();
        (stats.skipped, stats.failed, limited)
    };
    let (skipped, failed, _) = run(AmpGain::Plus3, knob_over(AmpGain::Plus3, 2.0), None);
    // Two lanes at the Standard tier's 192 kHz.
    let samples = 2 * FRAMES as u64 * 4;
    assert!(
        failed == 0 && skipped * 1_000 <= samples,
        "program 2 dB over the clip: {skipped} skipped, {failed} failed"
    );
    let over = knob_over(AmpGain::Plus6, 3.5);
    for (hz, over_db) in [(Some(100), -1.0), (Some(1_000), -2.0)] {
        let knob = knob_over(AmpGain::Plus3, over_db);
        assert_eq!(
            run(AmpGain::Plus3, knob, hz),
            (0, 0, 0),
            "{hz:?} Hz, {over_db} dB over the clip (knob {knob:.2} dB)"
        );
    }
    for hz in [100, 1_000] {
        let (skipped, _, limited) = run(AmpGain::Plus6, over, Some(hz));
        assert!(
            limited > 0 && skipped > 0,
            "{hz} Hz, 3.5 dB over the clip (knob {over:.2} dB): the budget never acted"
        );
    }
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

#[cfg(feature = "qualification")]
#[test]
fn qualification_every_callback_stays_under_the_evaluation_cap_at_176k4() {
    assert_callback_evaluation_cap(176_400, 176_400);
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
#[cfg(test)]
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

/// The same drive at the amp, 6 dB over its clip, made with a hotter
/// Source, a hotter Source turned down at the knob, or the gain switch:
/// the budget sees it alike (it reads the drive against the amp's own
/// measured clip), so the caps and the work match.
#[test]
fn feedback_overload_caps_equal_drive_alike() {
    assert_equal_drive_overload_cap(&[1_000, 10_000], false);
}

#[cfg(feature = "qualification")]
#[test]
fn qualification_equal_drive_overload_caps_across_factoring_and_tones() {
    assert_equal_drive_overload_cap(&[20, 100, 400, 1_000, 4_000, 10_000], true);
}

fn assert_equal_drive_overload_cap(frequencies: &[usize], full_matrix: bool) {
    use audivane_protocol::{AmpGain, CircuitSolverRate};
    let base = matrix_config("tube_pre_ss_power", CircuitSolverRate::Standard);
    let mut gain = base.clone();
    gain.amp_gain = AmpGain::Plus6;
    let mut source = base.clone();
    scale_device(&mut source, "source", 6.0);
    let mut knob = base;
    scale_device(&mut knob, "source", 12.0);
    let mut rows = vec![
        (
            "gain",
            matrix_cells(&overload_matrix_frequencies(
                &gain,
                -0.001,
                0.0,
                frequencies,
            )),
        ),
        (
            "knob",
            matrix_cells(&overload_matrix_frequencies(
                &knob,
                -0.001,
                -6.0,
                frequencies,
            )),
        ),
    ];
    if full_matrix {
        rows.push((
            "source",
            matrix_cells(&overload_matrix_frequencies(
                &source,
                -0.001,
                0.0,
                frequencies,
            )),
        ));
    }
    let (_, reference) = &rows[0];
    assert_eq!(reference.len(), frequencies.len());
    assert!(reference.iter().any(|&(_, limited)| limited > 0));
    for (name, cells) in &rows[1..] {
        for (hz, ((work, limited), (want_work, want_limited))) in
            frequencies.iter().zip(cells.iter().zip(reference))
        {
            assert!(
                limited.abs_diff(*want_limited) <= 2,
                "{name} {hz} Hz: {limited} budget blocks against {want_limited} with the gain"
            );
            assert!(
                (*work as f64 - *want_work as f64).abs() <= 0.15 * *want_work as f64,
                "{name} {hz} Hz: settled work {work} against {want_work} with the gain"
            );
        }
    }
}

/// The blocks the budget rendered, for a 1 kHz tone at `input` (linear,
/// per frame) through `config`. The work cap is lifted: a steady tone at
/// the clip outruns it and falls back by design, which this does not read.
#[cfg(test)]
fn budget_blocks(
    config: &audivane_protocol::HarmonicsConfig,
    input: impl Fn(usize) -> f64,
) -> Vec<bool> {
    use std::f64::consts::TAU;
    const BLOCK: usize = 128;
    let mut chain = Chain::new(spec(
        ChainConfig {
            harmonics: Some(config.clone()),
            eq: Some(flat_profile(0.001)),
            ..ChainConfig::neutral()
        },
        2,
        BLOCK,
    ));
    chain.pipeline.harmonics.as_mut().unwrap().lift_work_cap();
    let mut out = [0; BLOCK * 2];
    (0..40)
        .map(|block| {
            let mut x = [0.0_f32; BLOCK * 2];
            for (i, frame) in x.as_chunks_mut::<2>().0.iter_mut().enumerate() {
                let at = block * BLOCK + i;
                let phase = TAU * (at * 1_000 % 48_000) as f64 / 48_000.0;
                let g = input(at);
                *frame = [(g * phase.cos()) as f32, (-g * phase.sin()) as f32];
            }
            chain.process_f32(&x, &mut out);
            let circuit = chain.pipeline.harmonics.as_ref().unwrap().last_circuit();
            circuit.unwrap().feedback_overload_rendering()
        })
        .collect()
}

/// A knob turned up: the budget reads the drive through the knob's ramp
/// frame by frame (as the stage plays it), never charging a whole block at
/// the ramp's end.
#[test]
fn feedback_overload_follows_a_knob_ramp() {
    use crate::Stage;
    let config = matrix_config(
        "class_ab_ss_amp",
        audivane_protocol::CircuitSolverRate::Standard,
    );
    let mut stage = crate::harmonics::Harmonics::try_new(&config, 48_000.0, 1).unwrap();
    stage.set_master_volume_db(-30.0);
    stage.process(&mut [&mut [0.0; 128][..]]);
    let quiet = stage.feedback_source_scale().apply(1.0);
    stage.set_master_volume_db(0.0);
    let mut scale = stage.feedback_source_scale();
    let read: Vec<f64> = (0..480).map(|_| scale.step(1.0)).collect();
    let full = scale.apply(1.0);
    assert!((quiet / full - crate::math::db::db_to_lin(-30.0)).abs() < 1e-9);
    for (i, &r) in read.iter().enumerate() {
        let t = i as f64 / 480.0;
        let k = quiet + (full - quiet) * (0.5 - 0.5 * (std::f64::consts::PI * t).cos());
        assert!(
            (r - k).abs() < 1e-9 * full,
            "frame {i}: read {r}, the ramp plays {k}"
        );
    }
}

/// With amp protection on, the protection holds the amp under its clip:
/// the budget never engages, however far the gain switch and the Source
/// push the drive.
#[test]
fn feedback_overload_stays_off_under_amp_protection() {
    use audivane_protocol::{AmpGain, AmpProtection, CircuitSolverRate};
    let mut config = matrix_config("class_ab_ss_amp", CircuitSolverRate::Standard);
    config.amp_gain = AmpGain::Plus6;
    config.amp_protection = AmpProtection::Limiter;
    scale_device(&mut config, "source", 6.0);
    let blocks = budget_blocks(&config, |_| 1.0);
    assert!(blocks.iter().all(|&l| !l), "{blocks:?}");
}
