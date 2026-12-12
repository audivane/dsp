use super::super::*;
use audivane_dsp_core::chain::{Chain, ChainSpec};
use audivane_io_core::driver::EngineAudioProcessor;
use audivane_protocol::ipc::SinkChoice;
use audivane_protocol::{ChainConfig, RateTarget};
use std::f64::consts::PI;
use std::sync::Arc;
use std::sync::atomic::AtomicU8;

#[test]
fn push_pull_dsp_enable_keeps_resample_output_during_warmup() {
    use crate::engine::processor::tests::pp_swap::{CHANNELS, PERIOD, RATE};
    use audivane_protocol::{UpsamplerConfig, harmonics_system};

    let ratio = RateRatio::integer(2);
    let build = |harmonics| {
        Box::new(Chain::new(ChainSpec {
            config: ChainConfig {
                harmonics,
                upsampler: UpsamplerConfig {
                    target: RateTarget::Rate(2 * RATE),
                    ..Default::default()
                },
                ..Default::default()
            },
            sample_rate: RATE,
            channels: CHANNELS,
            max_block: PERIOD,
            irs: None,
        }))
    };
    let (_cmd_tx, cmd_rx) = rtrb::RingBuffer::new(8);
    let (_swap_tx, swap_rx) = rtrb::RingBuffer::new(8);
    let (recycle_tx, mut recycle_rx) = rtrb::RingBuffer::new(8);
    let mut proc = DaemonProcessor::new(
        ActiveChain::Resample(build(None)),
        true,
        CHANNELS,
        PERIOD,
        16,
        RATE,
        Arc::new(AtomicU8::new(0)),
        MeterBank::new(CHANNELS),
        cmd_rx,
        swap_rx,
        recycle_tx,
    );
    proc.hold_outgoing = true;
    let mut harmonics = harmonics_system("pp_triode_amp").unwrap().to_config();
    crate::harmonics_test_wiring::set_circuit(&mut harmonics, true);
    proc.begin_swap(
        ActiveChain::Single(build(Some(harmonics))),
        1,
        1,
        true,
        SinkChoice::Dsp,
        ratio,
        true,
    );
    assert!(matches!(proc.swap_phase, SwapPhase::Warming { .. }));
    assert!(proc.active_chain.is_resample());
    assert!(proc.plays_active(SinkChoice::Dsp, ratio));
    assert!(recycle_rx.pop().is_err());
}

#[test]
fn disabling_pp_triode_renders_a_single_chain_per_main_period() {
    check_pp_triode_swap(false);
}

#[test]
fn pp_triode_swap_keeps_the_main_room_history_over_the_copy_budget() {
    check_pp_triode_swap(true);
}

#[test]
fn pp_triode_ear_trim_uses_a_short_upstream_fade_for_a_simple_room_ir() {
    use crate::engine::processor::tests::pp_swap::{
        CHANNELS, PERIOD, RATE, RENDERED_FRAMES, SWAP_BLOCK,
    };
    use audivane_dsp_core::convolution::fade_bound::FADE_TRANSIENT_MAX;
    use audivane_dsp_core::stereo::binaural::{BinauralPosition, BinauralSet};
    use audivane_protocol::{ConvolutionConfig, CrossfeedConfig, CrossfeedMode, harmonics_system};

    let chain = |left_trim, right_trim| {
        let mut harmonics = harmonics_system("pp_triode_amp").unwrap().to_config();
        crate::harmonics_test_wiring::set_circuit(&mut harmonics, true);
        let config = ChainConfig {
            harmonics: Some(harmonics),
            crossfeed: Some(CrossfeedConfig {
                enabled: true,
                mode: CrossfeedMode::Binaural,
                binaural_left_trim_db: left_trim,
                binaural_right_trim_db: right_trim,
                ..Default::default()
            }),
            convolution: vec![ConvolutionConfig {
                enabled: true,
                ir_path: "synthetic-room.wav".into(),
                gain_db: 0.0,
                name: None,
                matrix: None,
                calibration: false,
                ir_lead: None,
            }],
            ..ChainConfig::neutral()
        };
        let speaker = |azimuth| BinauralPosition {
            azimuth_deg: azimuth,
            elevation_deg: 0.0,
            requested_azimuth_deg: azimuth,
            requested_elevation_deg: 0.0,
            distance_deg: 0.0,
            distance_m: 1.0,
        };
        ActiveChain::Single(Box::new(
            Chain::try_new_with_binaural(
                ChainSpec {
                    config,
                    sample_rate: RATE,
                    channels: CHANNELS,
                    max_block: PERIOD,
                    irs: Some(vec![vec![1.0]].into()),
                },
                Some(BinauralSet {
                    irs: [vec![1.0], vec![0.0], vec![0.0], vec![1.0]],
                    sample_rate: RATE,
                    left: speaker(30.0),
                    right: speaker(-30.0),
                    source: "test".into(),
                    note: None,
                }),
            )
            .unwrap(),
        ))
    };
    let (_cmd_tx, cmd_rx) = rtrb::RingBuffer::new(8);
    let (mut swap_tx, swap_rx) = rtrb::RingBuffer::new(8);
    let (recycle_tx, mut recycle_rx) = rtrb::RingBuffer::new(8);
    let mut proc = DaemonProcessor::new(
        chain(0.0, 0.0),
        true,
        CHANNELS,
        PERIOD,
        16,
        RATE,
        Arc::new(AtomicU8::new(0)),
        MeterBank::new(CHANNELS),
        cmd_rx,
        swap_rx,
        recycle_tx,
    );
    let input: [f32; CHANNELS * PERIOD] =
        std::array::from_fn(|i| (0.15 * (2.0 * PI * (i / CHANNELS) as f64 / 48.0).sin()) as f32);
    let mut output = [0; CHANNELS * PERIOD];
    for block in 0..SWAP_BLOCK + 2 {
        if block == SWAP_BLOCK {
            swap_tx
                .push(PendingSwap {
                    chain: chain(12.0, -3.0),
                    crossfade: true,
                    generation: 1,
                    swap_seq: 1,
                })
                .unwrap();
        }
        proc.poll_updates(SinkChoice::Dsp, RATE, RateRatio::ONE, true);
        if block == SWAP_BLOCK {
            assert_eq!(proc.active_generation(), 1);
            assert!(proc.chain_swapping());
            assert!(matches!(proc.swap_phase, SwapPhase::Idle));
            let ActiveChain::Single(next) = &proc.active_chain else {
                panic!("expected the incoming single chain");
            };
            let (len, bound) = next.upstream_fade().unwrap();
            assert_eq!(len, RATE as usize / 100);
            assert!(bound > 0.0 && bound <= FADE_TRANSIENT_MAX);
            assert_eq!(next.upstream_hold(), 0);
        }
        RENDERED_FRAMES.set(Some(0));
        proc.process_block(
            SinkChoice::Dsp,
            &input,
            &input,
            &mut output,
            CHANNELS,
            RateRatio::ONE,
            RATE,
            (block * PERIOD) as u64,
        );
        assert_eq!(RENDERED_FRAMES.replace(None), Some(PERIOD));
        if block >= SWAP_BLOCK {
            assert!(output.iter().any(|x| x.unsigned_abs() > 10_000_000));
        }
    }
    assert!(!proc.chain_swapping());
    assert!(recycle_rx.pop().unwrap().needs_serial_circuit_handover());
    assert!(recycle_rx.pop().is_err());
}

fn check_pp_triode_swap(room: bool) {
    use crate::engine::processor::tests::pp_swap::{
        CHANNELS, PERIOD, RATE, SWAP_BLOCK, chain, check_transition,
    };

    let (_cmd_tx, cmd_rx) = rtrb::RingBuffer::new(8);
    let (mut swap_tx, swap_rx) = rtrb::RingBuffer::new(8);
    let (recycle_tx, mut recycle_rx) = rtrb::RingBuffer::new(8);
    let mut proc = DaemonProcessor::new(
        chain("pp_triode_amp", room, true),
        true,
        CHANNELS,
        PERIOD,
        16,
        RATE,
        Arc::new(AtomicU8::new(0)),
        MeterBank::new(CHANNELS),
        cmd_rx,
        swap_rx,
        recycle_tx,
    );
    let next = chain("pp_triode_amp_mismatched", room, room);
    let warm = next.latency_out_frames() + 1024;
    let mut incoming = Some(next);
    check_transition("main", warm, SWAP_BLOCK, |block, input, out| {
        if block == SWAP_BLOCK {
            swap_tx
                .push(PendingSwap {
                    chain: incoming.take().unwrap(),
                    crossfade: true,
                    generation: 1,
                    swap_seq: 1,
                })
                .unwrap();
        }
        proc.poll_updates(SinkChoice::Dsp, RATE, RateRatio::ONE, true);
        proc.process_block(
            SinkChoice::Dsp,
            input,
            input,
            out,
            CHANNELS,
            RateRatio::ONE,
            RATE,
            (block * PERIOD) as u64,
        );
    });
    assert_eq!(proc.active_generation(), 1);
    assert!(matches!(proc.swap_phase, SwapPhase::Idle));
    assert!(recycle_rx.pop().unwrap().needs_serial_circuit_handover());
    assert!(recycle_rx.pop().is_err());
}

#[test]
fn auto_circuit_swap_stays_at_the_dac_rate_and_times_only_the_steady_chain() {
    check_auto_circuit_swap(false, true);
}

#[test]
fn auto_circuit_swap_keeps_long_room_history_with_a_different_latency() {
    check_auto_circuit_swap(true, false);
    check_auto_circuit_swap(true, true);
}

fn check_auto_circuit_swap(room: bool, split: bool) {
    use crate::engine::processor::tests::pp_swap::{
        CHANNELS, PERIOD, RATE, RENDERED_FRAMES, SWAP_BLOCK,
    };
    use audivane_dsp_core::chain::workers::LanePool;
    use audivane_protocol::{CircuitSolverRate, ConvolutionConfig, harmonics_system};

    let ratio = RateRatio::integer(4);
    let build = |solver_rate| {
        let mut harmonics = harmonics_system("tube_output_stage").unwrap().to_config();
        let circuit = harmonics.active_circuits_mut().next().unwrap();
        circuit.solver_rate = solver_rate;
        let mut convolution = Vec::new();
        let irs = room.then(|| {
            convolution.push(ConvolutionConfig {
                enabled: true,
                ir_path: "test-room.wav".into(),
                gain_db: 0.0,
                name: None,
                matrix: None,
                calibration: false,
                ir_lead: None,
            });
            let mut ir = vec![0.0; 131_072];
            ir[0] = 0.8;
            *ir.last_mut().unwrap() = 0.05;
            vec![ir.clone(), ir].into()
        });
        Chain::new(ChainSpec {
            config: ChainConfig {
                harmonics: Some(harmonics),
                convolution,
                upsampler: audivane_dsp_core::upsampling::resample::ManualConfig {
                    target: RateTarget::Ratio(4),
                    taps: 16_384,
                    ..Default::default()
                }
                .into_upsampler_config()
                .unwrap(),
                ..ChainConfig::neutral()
            },
            sample_rate: RATE,
            channels: CHANNELS,
            max_block: PERIOD,
            irs,
        })
    };
    let mut auto = build(CircuitSolverRate::Auto);
    let mut reduced = build(CircuitSolverRate::Reduced);
    let fixed = build(CircuitSolverRate::Standard);
    assert!(fixed.stage_timing().is_none());
    if room {
        assert!(auto.conv_state_bytes() > handover_budget(PERIOD, RATE, 0.0));
    }
    let workers = split.then(|| LanePool::spawn(1, |_| {}).unwrap());
    if let Some(workers) = &workers {
        assert!(workers.wait_started(std::time::Duration::from_secs(1)));
        workers.synchronize_test_workers();
        assert!(auto.attach_workers(workers) && reduced.attach_workers(workers));
    }
    let auto = ActiveChain::Single(Box::new(auto));
    let reduced = ActiveChain::Single(Box::new(reduced));
    assert_eq!(auto.ratio(), ratio);
    assert_eq!(reduced.ratio(), ratio);
    assert_eq!(
        reduced.latency_out_frames() - auto.latency_out_frames(),
        156
    );
    let max_silent_blocks = reduced.cold_warm_frames(0).div_ceil(4 * PERIOD) + 1;

    let (_cmd_tx, cmd_rx) = rtrb::RingBuffer::new(8);
    let (mut swap_tx, swap_rx) = rtrb::RingBuffer::new(8);
    let (recycle_tx, mut recycle_rx) = rtrb::RingBuffer::new(8);
    let meters = MeterBank::new(CHANNELS);
    let mut proc = DaemonProcessor::new(
        auto,
        true,
        CHANNELS,
        PERIOD,
        16,
        RATE,
        Arc::new(AtomicU8::new(0)),
        Arc::clone(&meters),
        cmd_rx,
        swap_rx,
        recycle_tx,
    );
    let mut reduced = Some(reduced);
    let input: [f32; PERIOD * CHANNELS] =
        std::array::from_fn(|i| (0.1 * (2.0 * PI * (i / CHANNELS) as f64 / 48.0).sin()) as f32);
    let mut out = [0; PERIOD * CHANNELS * 4];
    let mut saw_silence = false;
    let mut silent_blocks = 0;
    let mut saw_reduced_playing = false;
    let mut saw_upsampler_timing = false;
    for block in 0..100 {
        if block == SWAP_BLOCK {
            swap_tx
                .push(PendingSwap {
                    chain: reduced.take().unwrap(),
                    crossfade: true,
                    generation: 1,
                    swap_seq: 1,
                })
                .unwrap();
        }
        proc.poll_updates(SinkChoice::Dsp, RATE, ratio, true);
        let stable = matches!(proc.swap_phase, SwapPhase::Idle);
        RENDERED_FRAMES.set(Some(0));
        proc.process_block(
            SinkChoice::Dsp,
            &input,
            &input,
            &mut out,
            CHANNELS,
            ratio,
            RATE,
            (block * PERIOD) as u64,
        );
        assert_eq!(RENDERED_FRAMES.replace(None), Some(PERIOD));
        let measurement = meters.take_stage_load(proc.active_swap_seq());
        if !stable {
            assert!(measurement.is_none());
            let silent = out.iter().all(|&x| x == 0);
            saw_silence |= silent;
            silent_blocks += usize::from(silent);
        } else if let Some(timing) = measurement {
            assert!(timing.circuit > 0.0, "{timing:?}");
            saw_upsampler_timing |= timing.upsampler > 0.0;
            assert!(meters.take_stage_load(proc.active_swap_seq()).is_none());
            saw_reduced_playing |= proc.active_generation() == 1 && out.iter().any(|&x| x != 0);
        }
    }
    assert!(saw_silence && saw_reduced_playing && saw_upsampler_timing);
    assert!(
        silent_blocks <= max_silent_blocks,
        "{silent_blocks} silent blocks, expected at most {max_silent_blocks} without a cold room ring"
    );
    assert_eq!(proc.active_chain.ratio(), ratio);
    assert!(recycle_rx.pop().is_ok());
    if let Some(workers) = workers {
        assert_eq!(workers.stats().late_blocks.load(Ordering::Relaxed), 0);
        assert_eq!(workers.stats().inline_runs.load(Ordering::Relaxed), 0);
    }
}

#[test]
fn stage_overlap_splits_a_large_rational_callback_without_changing_its_length() {
    use audivane_dsp_core::chain::workers::LanePool;
    use audivane_dsp_core::level::gain::StereoGainRamp;
    use audivane_dsp_core::upsampling::resample::ManualConfig;
    use audivane_protocol::{DitherKind, HarmonicsConfig};

    let rate = 44_100;
    let block = 257;
    let mut config = ChainConfig::neutral();
    config.output.dither = DitherKind::None;
    config.harmonics = Some(HarmonicsConfig::from_preset("pentode").unwrap());
    config.upsampler = ManualConfig {
        target: RateTarget::Rate(192_000),
        taps: 1024,
        ..Default::default()
    }
    .into_upsampler_config()
    .unwrap();
    let make = || {
        Box::new(Chain::new(ChainSpec {
            config: config.clone(),
            sample_rate: rate,
            channels: 2,
            max_block: block,
            irs: None,
        }))
    };
    let pool = |workers| {
        let pool = LanePool::spawn(workers, |_| {}).unwrap();
        let wait = std::time::Duration::from_secs(10);
        assert!(pool.wait_started(wait));
        pool.set_min_wait(wait);
        pool
    };
    let channels = pool(1);
    let upsamplers = pool(2);
    let mut stereo = make();
    let serial = make();
    assert!(stereo.attach_workers(&channels));
    assert!(stereo.enable_stage_overlap(&upsamplers, 97));
    let delay = stereo.latency_out_frames() - serial.latency_out_frames();
    let mut delayed = ActiveChain::Single(stereo);
    let mut reference = ActiveChain::Single(serial);
    assert!(delayed.needs_serial_circuit_handover());

    let mut original = Vec::new();
    let mut shifted = Vec::new();
    let mut gain = StereoGainRamp::unity(192_000);
    for i in 0..20 {
        let frames = if i % 3 == 0 { block } else { block / 2 };
        let input: Vec<_> = (0..frames * 2)
            .map(|n| (0.13 * (i * block + n) as f64).sin() as f32 * 0.2)
            .collect();
        for (chain, all_samples) in [
            (&mut reference, &mut original),
            (&mut delayed, &mut shifted),
        ] {
            let n = chain.output_frames(frames) * 2;
            let mut output = vec![0; n];
            chain.process_in_with_gain(DspIn::F32(&input), &mut output, 2, block, &mut gain, None);
            all_samples.extend(output);
        }
        assert_eq!(original.len(), shifted.len());
    }
    assert_eq!(
        &shifted[delay * 2..],
        &original[..original.len() - delay * 2]
    );

    let ratio = delayed.ratio();
    let (_cmd_tx, cmd_rx) = rtrb::RingBuffer::new(8);
    let (_swap_tx, swap_rx) = rtrb::RingBuffer::new(8);
    let (recycle_tx, _recycle_rx) = rtrb::RingBuffer::new(8);
    let meters = MeterBank::new(2);
    let mut proc = DaemonProcessor::new(
        delayed,
        true,
        2,
        block,
        16,
        rate,
        Arc::new(AtomicU8::new(0)),
        Arc::clone(&meters),
        cmd_rx,
        swap_rx,
        recycle_tx,
    );
    proc.poll_updates(SinkChoice::Dsp, rate, ratio, true);
    assert_eq!(meters.stage_overlap_delay() as usize, delay);
    proc.poll_updates(SinkChoice::Direct, rate, ratio, true);
    assert_eq!(meters.stage_overlap_delay(), 0);
}

#[test]
fn stage_overlap_edits_keep_pitch_program_and_a_pre_edit_room_reflection() {
    use audivane_dsp_core::chain::workers::LanePool;
    use audivane_dsp_core::upsampling::resample::ManualConfig;
    use audivane_protocol::{ConvolutionConfig, DitherKind, HarmonicsConfig, PitchConfig};

    const RATE: u32 = 48_000;
    const PERIOD: usize = 256;
    const CHANNELS: usize = 2;
    const UP: usize = 4;
    const OUT: usize = PERIOD * UP * CHANNELS;
    const SWAP: usize = 220;
    const ECHO: usize = 192 * PERIOD;
    const MARKER: usize = (SWAP + 8) * PERIOD - ECHO;

    let pool = |workers| {
        let pool = LanePool::spawn(workers, |_| {}).unwrap();
        let wait = std::time::Duration::from_secs(10);
        assert!(pool.wait_started(wait));
        pool.set_min_wait(wait);
        pool
    };
    let channels = pool(1);
    let upsamplers = pool(2);

    let build = |(overlap, preset): (bool, &str)| {
        let mut config = ChainConfig::neutral();
        config.output.dither = DitherKind::None;
        config.pitch = PitchConfig {
            enabled: true,
            cents: 73.0,
            ..PitchConfig::default()
        };
        config.upsampler = ManualConfig {
            target: RateTarget::Ratio(UP as u32),
            taps: 32_768,
            ..Default::default()
        }
        .into_upsampler_config()
        .unwrap();
        config.harmonics = Some(HarmonicsConfig::from_preset(preset).unwrap());
        config.convolution.push(ConvolutionConfig {
            ir_path: "long-room.wav".into(),
            enabled: true,
            name: None,
            gain_db: 0.0,
            matrix: None,
            calibration: false,
            ir_lead: None,
        });
        let mut ir = vec![0.0; ECHO + 1];
        ir[0] = 0.65;
        ir[ECHO] = 0.4;
        let mut chain = Chain::new(ChainSpec {
            config,
            sample_rate: RATE,
            channels: CHANNELS,
            max_block: PERIOD,
            irs: Some(vec![ir].into()),
        });
        assert!(chain.attach_workers(&channels));
        if overlap {
            assert!(chain.enable_stage_overlap(&upsamplers, PERIOD));
        }
        ActiveChain::Single(Box::new(chain))
    };

    let render = |target, from, marker| {
        let target = build(target);
        let latency = target.latency_out_frames();
        let (initial, mut next) = if let Some(from) = from {
            (build(from), Some(target))
        } else {
            (target, None)
        };
        let (_cmd_tx, cmd_rx) = rtrb::RingBuffer::new(8);
        let (mut swap_tx, swap_rx) = rtrb::RingBuffer::new(8);
        let (recycle_tx, _recycle_rx) = rtrb::RingBuffer::new(8);
        let mut proc = DaemonProcessor::new(
            initial,
            true,
            CHANNELS,
            PERIOD,
            16,
            RATE,
            Arc::new(AtomicU8::new(0)),
            MeterBank::new(CHANNELS),
            cmd_rx,
            swap_rx,
            recycle_tx,
        );
        let ratio = proc.active_chain.ratio();
        let blocks = SWAP + 32 + latency.div_ceil(PERIOD * UP);
        let mut audio = Vec::with_capacity(blocks * OUT);
        let mut output = [0; OUT];
        for block in 0..blocks {
            if block == SWAP
                && let Some(chain) = next.take()
            {
                swap_tx
                    .push(PendingSwap {
                        chain,
                        crossfade: true,
                        generation: 1,
                        swap_seq: 1,
                    })
                    .unwrap();
            }
            let input: [f32; PERIOD * CHANNELS] = std::array::from_fn(|i| {
                let frame = block * PERIOD + i / CHANNELS;
                let t = 2.0 * PI * frame as f64 / f64::from(RATE);
                let program =
                    0.16 * (371.0 * t).sin() + 0.09 * (937.0 * t + (i % CHANNELS) as f64).sin();
                let excite = if marker && (MARKER..MARKER + 3 * PERIOD).contains(&frame) {
                    let phase = PI * (frame - MARKER) as f64 / (3 * PERIOD) as f64;
                    0.40 * phase.sin().powi(2) * (2210.0 * t).sin()
                } else {
                    0.0
                };
                (program + excite) as f32
            });
            proc.poll_updates(SinkChoice::Dsp, RATE, ratio, true);
            proc.process_block(
                SinkChoice::Dsp,
                &input,
                &input,
                &mut output,
                CHANNELS,
                ratio,
                RATE,
                (block * PERIOD) as u64,
            );
            audio.extend_from_slice(&output);
        }
        assert_eq!(proc.active_generation(), u64::from(from.is_some()));
        assert!(matches!(proc.swap_phase, SwapPhase::Idle));
        assert_eq!(proc.active_chain.worker_late_blocks(), 0);
        (audio, latency)
    };

    for (old, new, allowed_silent) in [
        ((false, "pentode"), (true, "pentode"), 1),
        ((true, "pentode"), (false, "pentode"), 0),
        ((true, "pentode"), (true, "se_triode_high_mu"), 0),
    ] {
        let (actual, latency) = render(new, Some(old), true);
        let (reference, _) = render(new, None, true);
        let (no_marker, _) = render(new, None, false);
        let silent = actual[SWAP * OUT..(SWAP + 8) * OUT]
            .as_chunks::<OUT>()
            .0
            .iter()
            .filter(|block| block.iter().all(|s| s.unsigned_abs() < (1 << 23)))
            .count();
        assert!(
            silent <= allowed_silent,
            "{old:?} -> {new:?} silenced {silent} programme blocks"
        );

        // Once clear of the fade, the old room history must produce the
        // marked reflection where an uninterrupted target chain plays it.
        let echo = ((MARKER + ECHO) * UP + latency) * CHANNELS;
        let window = echo - 2 * OUT..echo + 8 * OUT;
        let energy = |a: &[i32], b: &[i32]| {
            a.iter()
                .zip(b)
                .map(|(&x, &y)| (f64::from(x) - f64::from(y)).powi(2))
                .sum::<f64>()
        };
        let reflection = energy(&reference[window.clone()], &no_marker[window.clone()]);
        let error = energy(&actual[window.clone()], &reference[window]);
        assert!(reflection > 1e18, "the control must have a measurable echo");
        assert!(
            error < reflection * 0.04,
            "{old:?} -> {new:?} lost or moved the echo: error {error}, echo {reflection}"
        );
    }
}

#[test]
fn ordinary_approximation_edits_crossfade_without_serial_fade() {
    use audivane_protocol::{
        CircuitSolverRate, HarmonicsApproximation, harmonics_preset, harmonics_system,
    };

    const RATE: u32 = 48_000;
    const PERIOD: usize = 128;
    let build = |system, approximation_active: bool, loss_db: f64| {
        let mut harmonics = harmonics_system(system).unwrap().to_config();
        harmonics.active_circuits_mut().next().unwrap().solver_rate = CircuitSolverRate::Output;
        if approximation_active {
            crate::harmonics_test_wiring::amplifier(&mut harmonics).approximation =
                Some(HarmonicsApproximation {
                    layers: vec![harmonics_preset("se_triode_line").unwrap().to_layer()],
                    output_network: None,
                    pp_supply: None,
                    circuit_fit: None,
                    input_gain_db: None,
                    input_high_pass: None,
                });
            crate::harmonics_test_wiring::set_circuit(&mut harmonics, false);
        }
        crate::harmonics_test_wiring::adjust_source(
            &mut harmonics,
            0.5 * 10f64.powf(-loss_db / 20.0),
        );
        ActiveChain::Single(Box::new(Chain::new(ChainSpec {
            config: ChainConfig {
                harmonics: Some(harmonics),
                ..ChainConfig::neutral()
            },
            sample_rate: RATE,
            channels: 2,
            max_block: PERIOD,
            irs: None,
        })))
    };
    assert!(build("tube_output_stage", false, 1.0).needs_serial_circuit_handover());
    assert!(build("set_amp_rectified", false, 1.0).needs_serial_circuit_handover());

    let initial = build("tube_output_stage", true, 1.0);
    let edited = build("tube_output_stage", true, 2.0);
    assert_eq!(initial.latency_out_frames(), 0);
    assert_eq!(edited.latency_out_frames(), 0);
    let (_cmd_tx, cmd_rx) = rtrb::RingBuffer::new(8);
    let (mut swap_tx, swap_rx) = rtrb::RingBuffer::new(8);
    let (recycle_tx, _recycle_rx) = rtrb::RingBuffer::new(8);
    let mut proc = DaemonProcessor::new(
        initial,
        true,
        2,
        PERIOD,
        16,
        RATE,
        Arc::new(AtomicU8::new(0)),
        MeterBank::new(2),
        cmd_rx,
        swap_rx,
        recycle_tx,
    );
    swap_tx
        .push(PendingSwap {
            chain: edited,
            crossfade: true,
            generation: 2,
            swap_seq: 1,
        })
        .unwrap();
    proc.poll_updates(SinkChoice::Dsp, RATE, RateRatio::ONE, true);
    assert_eq!(proc.active_generation(), 2);
    assert!(matches!(proc.swap_phase, SwapPhase::Crossfading { .. }));
}

#[test]
fn flat_load_drive_edit_at_768k_fades_serially() {
    use crate::engine::chain_build::price_built_chain;
    use audivane_protocol::ipc::EngineConfig;
    use audivane_protocol::{
        HarmonicsLayer, HarmonicsLoadLaw, HarmonicsLoadReference, harmonics_system,
    };

    const RATE: u32 = 768_000;
    const PERIOD: u32 = 128;
    let mut harmonics = harmonics_system("set_amp").unwrap().to_config();
    crate::harmonics_test_wiring::set_circuit(&mut harmonics, false);
    let build = |harmonics| {
        let config = EngineConfig {
            dsp_enabled: true,
            channel_workers: false,
            chain: ChainConfig {
                harmonics: Some(harmonics),
                ..ChainConfig::neutral()
            },
            ..EngineConfig::default()
        };
        // Construct a zero-latency inline chain and price it with the
        // same estimator used by the builder.
        let mut chain = ActiveChain::Single(Box::new(Chain::new(ChainSpec {
            config: config.chain.clone(),
            sample_rate: RATE,
            channels: 2,
            max_block: PERIOD as usize,
            irs: None,
        })));
        assert!(price_built_chain(&mut chain, &config, RATE, RateRatio::ONE, Some(PERIOD)).is_ok());
        chain
    };

    let initial = build(harmonics.clone());
    let layer = &mut crate::harmonics_test_wiring::layers(&mut harmonics)[0];
    let HarmonicsLayer::Chebyshev(layer) = layer else {
        panic!("SET power layer must be Chebyshev");
    };
    layer.load_law = Some(HarmonicsLoadLaw {
        reference: Some(HarmonicsLoadReference::FlatNominal),
        ..HarmonicsLoadLaw::new(0.75)
    });
    let edited = build(harmonics);
    assert_eq!(initial.latency_out_frames(), 0);
    assert_eq!(edited.latency_out_frames(), 0);

    let (_cmd_tx, cmd_rx) = rtrb::RingBuffer::new(8);
    let (_swap_tx, swap_rx) = rtrb::RingBuffer::new(8);
    let (recycle_tx, _recycle_rx) = rtrb::RingBuffer::new(8);
    let mut proc = DaemonProcessor::new(
        initial,
        true,
        2,
        PERIOD as usize,
        16,
        RATE,
        Arc::new(AtomicU8::new(0)),
        MeterBank::new(2),
        cmd_rx,
        swap_rx,
        recycle_tx,
    );
    proc.set_device_period(PERIOD);
    // The measured stock callback was about 80 us in a 167 us period.
    proc.processing_load = Some(0.48);
    proc.begin_swap(edited, 1, 1, true, SinkChoice::Dsp, RateRatio::ONE, true);
    assert!(matches!(proc.swap_phase, SwapPhase::SerialFadeOut { .. }));
}

#[test]
fn standard_buffered_circuit_pad_edit_uses_one_render_and_resumes_at_the_same_rate() {
    wired_circuit_pad_edit_uses_one_render(true);
}

#[test]
fn standard_line_pad_edit_uses_one_render_and_resumes_at_the_same_rate() {
    wired_circuit_pad_edit_uses_one_render(false);
}

fn wired_circuit_pad_edit_uses_one_render(buffered: bool) {
    use crate::engine::processor::tests::pp_swap::RENDERED_FRAMES;
    use audivane_dsp_core::{chain::workers::LanePool, upsampling::resample::ManualConfig};
    use audivane_protocol::circuit::LINE_STAGE_REFERENCE;
    use audivane_protocol::{CircuitModel, CircuitSolverRate, harmonics_preset, harmonics_system};

    const RATE: u32 = 48_000;
    const FRAMES: usize = 128;
    const CHANNELS: usize = 2;
    const EDIT: usize = 24;
    let ratio = RateRatio::integer(4);
    let pool = LanePool::spawn(1, |_| {}).unwrap();
    let wait = std::time::Duration::from_secs(5);
    assert!(pool.wait_started(wait));
    pool.set_min_wait(wait);
    let build = |loss_db| {
        let mut harmonics = harmonics_system("class_a_ss_amp").unwrap().to_config();
        crate::harmonics_test_wiring::adjust_source(&mut harmonics, 0.1);
        let target = harmonics
            .devices
            .iter()
            .find(|d| d.active_circuit().is_some())
            .unwrap()
            .id
            .clone();
        let tape = audivane_protocol::HarmonicsDevice::fitted_line(
            "tape",
            vec![harmonics_preset("tape_studio").unwrap().to_layer()],
        );
        crate::harmonics_test_wiring::insert_before(&mut harmonics, &target, tape, None);
        let line = audivane_protocol::HarmonicsDevice::with_circuit(
            "line",
            audivane_protocol::HarmonicsCircuitModel {
                model: CircuitModel::LineStage(LINE_STAGE_REFERENCE),
                solver_rate: CircuitSolverRate::Standard,
                input_network: None,
            },
            2.8,
        );
        // The tape stays in the Recording slot: the line stage plays
        // after it.
        crate::harmonics_test_wiring::insert_before(
            &mut harmonics,
            &target,
            line,
            Some(100_000.0 * (10f64.powf(loss_db / 20.0) - 1.0)),
        );
        if buffered {
            let fit = audivane_protocol::HarmonicsDevice::fitted_line(
                "triode",
                vec![harmonics_preset("triode").unwrap().to_layer()],
            );
            crate::harmonics_test_wiring::insert_before(&mut harmonics, &target, fit, None);
        }
        let mut chain = Chain::new(ChainSpec {
            config: ChainConfig {
                harmonics: Some(harmonics),
                upsampler: ManualConfig {
                    target: RateTarget::Ratio(4),
                    taps: 1024,
                    ..Default::default()
                }
                .into_upsampler_config()
                .unwrap(),
                ..ChainConfig::neutral()
            },
            sample_rate: RATE,
            channels: CHANNELS,
            max_block: FRAMES,
            irs: None,
        });
        assert!(chain.attach_workers(&pool));
        ActiveChain::Single(Box::new(chain))
    };
    let mut next = Some(build(18.5));
    let (_cmd_tx, cmd_rx) = rtrb::RingBuffer::new(8);
    let (mut swap_tx, swap_rx) = rtrb::RingBuffer::new(8);
    let (recycle_tx, mut recycle_rx) = rtrb::RingBuffer::new(8);
    let mut proc = DaemonProcessor::new(
        build(19.0),
        true,
        CHANNELS,
        FRAMES,
        16,
        RATE,
        Arc::new(AtomicU8::new(0)),
        MeterBank::new(CHANNELS),
        cmd_rx,
        swap_rx,
        recycle_tx,
    );
    let mut out = [0; FRAMES * CHANNELS * 4];
    let mut resumed = false;
    let mut saw_fade = false;
    for block in 0..64 {
        if block == EDIT {
            swap_tx
                .push(PendingSwap {
                    chain: next.take().unwrap(),
                    crossfade: true,
                    generation: 1,
                    swap_seq: 1,
                })
                .unwrap();
        }
        proc.poll_updates(SinkChoice::Dsp, RATE, ratio, true);
        let stable = matches!(proc.swap_phase, SwapPhase::Idle);
        saw_fade |= block >= EDIT && !stable;
        let input: [f32; FRAMES * CHANNELS] = std::array::from_fn(|i| {
            let t = (block * FRAMES + i / CHANNELS) as f64 / f64::from(RATE);
            (0.2 * (std::f64::consts::TAU * 997.0 * t).sin()) as f32
        });
        RENDERED_FRAMES.set(Some(0));
        proc.process_block(
            SinkChoice::Dsp,
            &input,
            &input,
            &mut out,
            CHANNELS,
            ratio,
            RATE,
            (block * FRAMES) as u64,
        );
        assert_eq!(RENDERED_FRAMES.replace(None), Some(FRAMES), "block {block}");
        if stable && proc.active_generation() == 1 {
            resumed |= out.iter().any(|x| x.unsigned_abs() > 100_000);
        }
    }
    assert!(saw_fade && resumed);
    assert_eq!(proc.active_chain.ratio(), ratio);
    assert!(matches!(proc.swap_phase, SwapPhase::Idle));
    assert!(recycle_rx.pop().is_ok());
}
