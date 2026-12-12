use super::super::*;
use crate::api::StageLoad;
use crate::control::overload::class_ab::CapLanding;
use crate::control::overload::{Landing, Sample, Step, Supervisor};
use audivane_dsp_core::chain::workers::LanePool;
use audivane_dsp_core::chain::{Chain, ChainSpec};
use audivane_io_core::driver::EngineAudioProcessor;
use audivane_protocol::ipc::{ClassAbWorkCap, EngineConfig, SinkChoice};
use audivane_protocol::{ChainConfig, CircuitSolverRate, EqProfile, harmonics_system};
use std::f64::consts::TAU;
use std::time::Duration;

const RATE: u32 = 48_000;
const PERIOD: usize = 128;

fn playback(
    channels: usize,
    pool: Option<&Arc<LanePool>>,
    over_db: f64,
) -> (EngineConfig, DaemonProcessor) {
    let mut h = harmonics_system("class_ab_ss_amp").unwrap().to_config();
    for output in &mut h.devices[0].outputs {
        output.nominal_peak_v *= 10f64.powf(over_db / 20.0);
    }
    h.active_circuits_mut().next().unwrap().solver_rate = CircuitSolverRate::Standard;
    let config = ChainConfig {
        harmonics: Some(h),
        eq: Some(EqProfile::default()),
        ..ChainConfig::neutral()
    };
    build_playback(config, channels, pool, RATE, PERIOD)
}

fn build_playback(
    config: ChainConfig,
    channels: usize,
    pool: Option<&Arc<LanePool>>,
    rate: u32,
    period: usize,
) -> (EngineConfig, DaemonProcessor) {
    let mut chain = Chain::new(ChainSpec {
        config: config.clone(),
        sample_rate: rate,
        channels,
        max_block: period,
        irs: None,
    });
    if let Some(pool) = pool {
        assert!(chain.attach_workers(pool));
    }
    let (_cmd, cmd_rx) = rtrb::RingBuffer::new(2);
    let (_swap, swap_rx) = rtrb::RingBuffer::new(2);
    let (recycle_tx, _recycle) = rtrb::RingBuffer::new(2);
    let processor = DaemonProcessor::new(
        ActiveChain::Single(Box::new(chain)),
        true,
        channels,
        period,
        1,
        rate,
        Arc::new(AtomicU8::new(0)),
        MeterBank::new(channels),
        cmd_rx,
        swap_rx,
        recycle_tx,
    );
    (
        EngineConfig {
            chain: config,
            ..EngineConfig::default()
        },
        processor,
    )
}

fn input(block: usize, channels: usize, amplitude: f64) -> [f32; 2 * PERIOD] {
    std::array::from_fn(|i| {
        let phase = TAU * ((block * PERIOD + i / channels) % 48) as f64 / 48.0;
        (amplitude
            * if i % channels == 0 {
                phase.sin()
            } else {
                phase.cos()
            }) as f32
    })
}

fn render(
    processor: &mut DaemonProcessor,
    block: usize,
    channels: usize,
    amplitude: f64,
) -> [i32; 2 * PERIOD] {
    let signal = input(block, channels, amplitude);
    let signal = &signal[..PERIOD * channels];
    let mut out = [0; 2 * PERIOD];
    processor.process_block(
        SinkChoice::Dsp,
        signal,
        signal,
        &mut out[..PERIOD * channels],
        channels,
        RateRatio::ONE,
        RATE,
        (block * PERIOD) as u64,
    );
    out
}

#[test]
fn class_ab_cap_switches_at_a_block_without_a_gain_step() {
    for (channels, worker) in [(1, false), (2, false), (2, true)] {
        let make_pool = || {
            worker.then(|| {
                let pool = LanePool::spawn(1, |_| {}).unwrap();
                assert!(pool.wait_started(Duration::from_secs(1)));
                pool.synchronize_test_workers();
                pool
            })
        };
        let adaptive_pool = make_pool();
        let (_, mut adaptive) = playback(channels, adaptive_pool.as_ref(), 1.0);
        let fixed_pool = make_pool();
        let (_, mut fixed) = playback(channels, fixed_pool.as_ref(), 1.0);
        let mut previous_replies = [0; 2];
        let landing = CapLanding::main(0, RATE, RATE);
        let stale = CapLanding::main(1, RATE, RATE);
        adaptive
            .meters
            .class_ab_cap
            .request(stale, ClassAbWorkCap::Reduced);
        for block in 0..36 {
            if block == 12 {
                adaptive
                    .meters
                    .class_ab_cap
                    .request(landing, ClassAbWorkCap::Reduced);
            }
            if block == 24 {
                adaptive
                    .meters
                    .class_ab_cap
                    .request(landing, ClassAbWorkCap::Extended);
            }
            let a = render(&mut adaptive, block, channels, 0.1);
            let b = render(&mut fixed, block, channels, 0.1);
            // Two builds can have independent quantizer state. Allow the last
            // few bits of quantization while ruling out gain or signal resets.
            assert!(
                a.iter()
                    .zip(b)
                    .all(|(&a, b)| (i64::from(a) - i64::from(b)).abs() < 16),
                "{channels} ch, worker={worker}, block {block}"
            );
            let expected = if (12..24).contains(&block) {
                ClassAbWorkCap::Reduced
            } else {
                ClassAbWorkCap::Extended
            };
            assert_eq!(
                adaptive.meters.class_ab_cap.applied(landing),
                Some(expected)
            );
            assert_eq!(adaptive.active_chain.worker_late_blocks(), 0);
            assert_eq!(fixed.active_chain.worker_late_blocks(), 0);
            if (block + 1).is_multiple_of(12) {
                for (pool, previous) in [adaptive_pool.as_ref(), fixed_pool.as_ref()]
                    .into_iter()
                    .zip(&mut previous_replies)
                {
                    if let Some(pool) = pool {
                        let replies = pool.stats().test_feedback_replies.load(Ordering::Relaxed);
                        assert!(
                            replies > *previous,
                            "no feedback replies through block {block}"
                        );
                        *previous = replies;
                    }
                }
            }
        }
    }
}

#[test]
fn class_ab_cap_retires_even_if_a_new_chain_has_the_same_config_generation() {
    let (_, mut proc) = playback(2, None, 1.0);
    let landing = CapLanding::main(0, RATE, RATE);
    proc.meters
        .class_ab_cap
        .request(landing, ClassAbWorkCap::Reduced);
    render(&mut proc, 0, 2, 0.1);
    assert_eq!(
        proc.meters.class_ab_cap.applied(landing),
        Some(ClassAbWorkCap::Reduced)
    );
    let (_, fresh) = playback(2, None, 1.0);
    proc.install_chain(fresh.active_chain);
    proc.set_active_swap(0, 1);
    let incoming = CapLanding::main(proc.active_swap_seq(), RATE, RATE);
    assert_eq!(proc.meters.class_ab_cap.applied(incoming), None);
    render(&mut proc, 1, 2, 0.1);
    assert_eq!(
        proc.meters.class_ab_cap.applied(incoming),
        Some(ClassAbWorkCap::Extended)
    );
}

#[test]
fn class_ab_cap_supervisor_recovers_only_after_thirty_fresh_denial_free_polls() {
    use crate::control::overload::class_ab::CapFeedback;
    let (config, mut proc) = playback(2, None, 1.0);
    let mut supervisor = Supervisor::default();
    let landing = CapLanding::main(0, RATE, RATE);
    let mut sample = Sample {
        running: true,
        wanted: true,
        source_rate: RATE,
        output_rate: RATE,
        load: 1.05,
        ..Sample::default()
    };
    let mut periods = 0;
    let mut poll = |supervisor: &mut Supervisor, sample: &mut Sample, mode, denials, stages| {
        periods += 1;
        sample.periods = periods;
        sample.class_ab_cap = Some(CapFeedback {
            landing,
            mode,
            periods,
            denials,
            worker_misses: 0,
        });
        sample.stage_load = Some(stages);
        supervisor.observe(*sample, &config, &|_| Landing::Plays)
    };
    let hot = StageLoad {
        circuit: 0.85,
        class_ab: 0.82,
        upsampler: 0.05,
    };
    let other = StageLoad {
        circuit: 0.9,
        class_ab: 0.2,
        upsampler: 0.05,
    };
    for _ in 0..7 {
        assert_eq!(
            poll(
                &mut supervisor,
                &mut sample,
                ClassAbWorkCap::Extended,
                0,
                other
            ),
            Step::Nothing
        );
    }
    // Start a fresh window after testing that pressure outside Class AB
    // fails attribution even when the aggregate circuit load dominates.
    assert!(!crate::control::overload::class_ab::hot(other));
    supervisor = Supervisor::default();
    for _ in 0..7 {
        assert_eq!(
            poll(
                &mut supervisor,
                &mut sample,
                ClassAbWorkCap::Extended,
                0,
                hot
            ),
            Step::Nothing
        );
    }
    assert_eq!(
        poll(
            &mut supervisor,
            &mut sample,
            ClassAbWorkCap::Extended,
            0,
            hot
        ),
        Step::ClassAbWorkCap {
            landing,
            mode: ClassAbWorkCap::Reduced
        }
    );
    proc.meters
        .class_ab_cap
        .request(landing, ClassAbWorkCap::Reduced);
    render(&mut proc, 0, 2, 0.1);
    assert_eq!(
        proc.meters.class_ab_cap.applied(landing),
        Some(ClassAbWorkCap::Reduced)
    );
    sample.load = 0.6;
    // A calm load alone cannot restore the cap when solves remain denied.
    for denials in 1..=60 {
        assert_eq!(
            poll(
                &mut supervisor,
                &mut sample,
                ClassAbWorkCap::Reduced,
                denials,
                hot
            ),
            Step::Nothing
        );
    }
    for _ in 0..10 {
        assert_eq!(
            poll(
                &mut supervisor,
                &mut sample,
                ClassAbWorkCap::Reduced,
                60,
                hot
            ),
            Step::Nothing
        );
    }
    // Repeating the last poll breaks the streak even though its load is calm.
    assert_eq!(
        supervisor.observe(sample, &config, &|_| Landing::Plays),
        Step::Nothing
    );
    for _ in 0..29 {
        assert_eq!(
            poll(
                &mut supervisor,
                &mut sample,
                ClassAbWorkCap::Reduced,
                60,
                hot
            ),
            Step::Nothing
        );
    }
    assert_eq!(
        poll(
            &mut supervisor,
            &mut sample,
            ClassAbWorkCap::Reduced,
            60,
            hot
        ),
        Step::ClassAbWorkCap {
            landing,
            mode: ClassAbWorkCap::Extended
        }
    );
    proc.meters
        .class_ab_cap
        .request(landing, ClassAbWorkCap::Extended);
    render(&mut proc, 1, 2, 0.1);
    assert_eq!(
        proc.meters.class_ab_cap.applied(landing),
        Some(ClassAbWorkCap::Extended)
    );
}

#[test]
fn class_ab_cap_steps_at_the_rail_stay_within_the_signal_envelope() {
    let (_, mut proc) = playback(2, None, 1.0);
    let landing = CapLanding::main(0, RATE, RATE);
    let mut rendered = Vec::new();
    for block in 0..96 {
        if block == 36 {
            proc.meters
                .class_ab_cap
                .request(landing, ClassAbWorkCap::Reduced);
        }
        if block == 72 {
            proc.meters
                .class_ab_cap
                .request(landing, ClassAbWorkCap::Extended);
        }
        rendered.extend(
            render(&mut proc, block, 2, 1.0)
                .as_chunks::<2>()
                .0
                .iter()
                .map(|frame| frame[0] as f64 / 2_147_483_648.0),
        );
    }
    let window = 3 * PERIOD;
    let rms = |x: &[f64]| (x.iter().map(|&x| x * x).sum::<f64>() / x.len() as f64).sqrt();
    let peak_delta = |x: &[f64]| {
        x.windows(2)
            .map(|w| (w[1] - w[0]).abs())
            .fold(0.0, f64::max)
    };
    for step in [36 * PERIOD, 72 * PERIOD] {
        let before = &rendered[step - window..step];
        let after = &rendered[step..step + window];
        let ratio = rms(after) / rms(before);
        assert!(
            (0.85..1.15).contains(&ratio),
            "step {step}, RMS ratio {ratio}"
        );
        let boundary = (after[0] - before[before.len() - 1]).abs();
        assert!(
            boundary <= 1.15 * peak_delta(before).max(peak_delta(after)),
            "step {step}, boundary delta {boundary}"
        );
    }
}

/// Block 0 renders; the worker is then held through block 1's deadline,
/// which goes silent and counts one miss. The Class AB exchange waits a
/// share of the callback period whatever the pool's floor, so on a loaded
/// machine the warm-up block can miss too; that attempt starts over.
/// Qualification only: with the cores oversubscribed (another workspace
/// build beside the suite) block 0 misses in every attempt. Run it on a
/// quiet machine after a change to the Class AB worker exchange or its
/// overload feedback.
#[cfg(feature = "qualification")]
#[test]
fn qualification_class_ab_worker_timeout_is_reported_without_a_circuit_render() {
    use crate::engine::worker_gate::{pausable_pool, worker_fence};

    let landing = CapLanding::main(0, RATE, RATE);
    for _attempt in 0..8 {
        let (_, mut proc) = playback(2, None, 1.0);
        let (pool, armed, release) = pausable_pool();
        let ActiveChain::Single(chain) = &mut proc.active_chain else {
            unreachable!()
        };
        assert!(chain.attach_workers(&pool));
        proc.meters
            .class_ab_cap
            .request(landing, ClassAbWorkCap::Reduced);
        render(&mut proc, 0, 2, 0.1);
        let before = proc.meters.class_ab_cap.feedback(landing).unwrap();
        let late = proc.active_chain.worker_late_blocks();
        if late != 0 {
            continue;
        }
        worker_fence(&pool, 0, Some(armed));
        pool.set_min_wait(Duration::ZERO);
        assert!(render(&mut proc, 1, 2, 0.1).iter().all(|&x| x == 0));
        assert_eq!(proc.active_chain.worker_late_blocks(), late + 1);
        drop(release);
        let after = proc.meters.class_ab_cap.feedback(landing).unwrap();
        assert_eq!(after.periods, before.periods);
        assert_eq!(after.worker_misses, before.worker_misses + 1);
        assert_eq!(after.denials, before.denials);
        return;
    }
    panic!("block 0 missed its deadline in every attempt");
}

#[test]
fn class_ab_regression_outgoing_request_cannot_reach_same_format_reopen() {
    let (_, mut proc) = playback(2, None, 1.0);
    let outgoing = CapLanding::main(0, RATE, RATE);
    render(&mut proc, 0, 2, 0.1);
    let sampled = proc.meters.class_ab_cap.feedback(outgoing).unwrap();

    let (_, fresh) = playback(2, None, 1.0);
    proc.install_chain(fresh.active_chain);
    proc.set_active_swap(0, 1);
    proc.meters
        .class_ab_cap
        .request(sampled.landing, ClassAbWorkCap::Reduced);

    render(&mut proc, 1, 2, 0.1);
    let replacement = CapLanding::main(proc.active_swap_seq(), RATE, RATE);
    assert_eq!(
        proc.meters.class_ab_cap.applied(replacement),
        Some(ClassAbWorkCap::Extended)
    );
}

#[test]
fn class_ab_regression_same_format_reopen_clears_floor_warning() {
    let (config, mut proc) = playback(2, None, 1.0);
    let mut supervisor = Supervisor::default();
    let outgoing = CapLanding::main(0, RATE, RATE);
    proc.meters
        .class_ab_cap
        .request(outgoing, ClassAbWorkCap::Reduced);
    render(&mut proc, 0, 2, 0.1);
    let feedback = proc.meters.class_ab_cap.feedback(outgoing).unwrap();
    let mut sample = Sample {
        running: true,
        wanted: true,
        source_rate: RATE,
        output_rate: RATE,
        load: 1.1,
        stage_load: Some(StageLoad {
            class_ab: 0.9,
            circuit: 0.9,
            upsampler: 0.0,
        }),
        ..Sample::default()
    };
    for poll in 1..=32 {
        sample.periods = poll;
        sample.class_ab_cap = Some(crate::control::overload::class_ab::CapFeedback {
            periods: poll,
            ..feedback
        });
        supervisor.observe(sample, &config, &|_| Landing::Plays);
    }
    assert!(supervisor.floor_report().is_some());

    let (_, fresh) = playback(2, None, 1.0);
    proc.install_chain(fresh.active_chain);
    proc.set_active_swap(0, 1);
    render(&mut proc, 1, 2, 0.1);
    let replacement = CapLanding::main(proc.active_swap_seq(), RATE, RATE);
    assert_eq!(
        proc.meters.class_ab_cap.applied(replacement),
        Some(ClassAbWorkCap::Extended)
    );
    assert!(supervisor.floor_report_at(&config, replacement).is_none());
    sample.load = 0.6;
    sample.periods += 1;
    sample.chain_swap_seq = proc.active_swap_seq();
    sample.class_ab_cap = proc.meters.class_ab_cap.feedback(replacement);
    supervisor.observe(sample, &config, &|_| Landing::Plays);
    assert!(supervisor.floor_report().is_none());
}

#[test]
fn class_ab_recovery_ignores_unattributed_misses_and_load_above_eighty_percent() {
    use crate::control::overload::class_ab::CapFeedback;
    let (config, _) = playback(2, None, 1.0);
    let landing = CapLanding::main(0, RATE, RATE);
    let mut sample = Sample {
        running: true,
        wanted: true,
        source_rate: RATE,
        output_rate: RATE,
        load: 0.88,
        stage_load: Some(StageLoad {
            circuit: 0.78,
            class_ab: 0.77,
            upsampler: 0.0,
        }),
        ..Sample::default()
    };
    for attributed_miss in [None, Some(49)] {
        let mut supervisor = Supervisor::default();
        let end = attributed_miss.map_or(50, |poll| poll + 30);
        for poll in 0..=end {
            sample.periods += 37;
            sample.xrun_events += u64::from(poll % 3 == 0);
            sample.load = if Some(poll) == attributed_miss {
                1.01
            } else {
                0.88
            };
            sample.class_ab_cap = Some(CapFeedback {
                landing,
                mode: ClassAbWorkCap::Reduced,
                periods: sample.periods,
                denials: 0,
                worker_misses: poll,
            });
            let expected = if poll == end {
                Step::ClassAbWorkCap {
                    landing,
                    mode: ClassAbWorkCap::Extended,
                }
            } else {
                Step::Nothing
            };
            assert_eq!(
                supervisor.observe(sample, &config, &|_| Landing::Plays),
                expected,
                "poll {poll}, attributed miss {attributed_miss:?}"
            );
        }
    }
}
