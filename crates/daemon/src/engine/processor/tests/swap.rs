use super::super::*;
use audivane_dsp_core::chain::{Chain, ChainSpec};
use audivane_io_core::driver::EngineAudioProcessor;
use audivane_protocol::ipc::SinkChoice;
use audivane_protocol::{Band, ChainConfig, EqProfile, FilterType, RateTarget};
use std::f64::consts::PI;
use std::sync::Arc;
use std::sync::atomic::AtomicU8;

#[test]
fn processor_swaps_chain_lockfree_and_returns_old_to_recycle() {
    let (_cmd_tx, cmd_rx) = rtrb::RingBuffer::new(8);
    let (mut swap_tx, swap_rx) = rtrb::RingBuffer::new(8);
    let (recycle_tx, mut recycle_rx) = rtrb::RingBuffer::new(8);
    let ab_side = Arc::new(AtomicU8::new(0));
    let meters = MeterBank::new(2);

    let chain1 = ActiveChain::Single(Box::new(Chain::new(ChainSpec {
        config: ChainConfig::neutral(),
        sample_rate: 48_000,
        channels: 2,
        max_block: 1024,
        irs: None,
    })));

    let mut proc = DaemonProcessor::new(
        chain1, true, 2, 1024, 16, 48_000, ab_side, meters, cmd_rx, swap_rx, recycle_tx,
    );

    let cfg2 = ChainConfig {
        eq: Some(EqProfile {
            name: "boost".into(),
            preamp_db: 0.0,
            bands: vec![Band {
                kind: FilterType::Peaking,
                freq_hz: 1000.0,
                gain_db: 3.0,
                q: 1.0,
                enabled: true,
            }],
            ..Default::default()
        }),
        ..ChainConfig::neutral()
    };
    let chain2 = ActiveChain::Single(Box::new(Chain::new(ChainSpec {
        config: cfg2,
        sample_rate: 48_000,
        channels: 2,
        max_block: 1024,
        irs: None,
    })));

    swap_tx
        .push(PendingSwap {
            chain: chain2,
            crossfade: true,
            generation: 2,
            swap_seq: 1,
        })
        .unwrap();
    proc.poll_updates(SinkChoice::Dsp, 48_000, RateRatio::integer(1), true);
    assert_eq!(proc.active_generation(), 2);
    assert_eq!(proc.active_swap_seq(), 1);

    let inp = vec![0.1f32; 512 * 2];
    let mut out = vec![0i32; 512 * 2];
    use crate::engine::processor::tests::pp_swap::RENDERED_FRAMES;
    RENDERED_FRAMES.set(Some(0));
    proc.process_block(
        SinkChoice::Dsp,
        &inp,
        &inp,
        &mut out,
        2,
        RateRatio::integer(1),
        48_000,
        0,
    );
    assert_eq!(RENDERED_FRAMES.replace(None), Some(2 * 512));
    assert!(
        recycle_rx.pop().is_ok(),
        "old chain must be recycled off-RT"
    );
}

#[test]
fn long_filter_warmup_prevents_silence_gap_on_swap() {
    let (_cmd_tx, cmd_rx) = rtrb::RingBuffer::new(8);
    let (mut swap_tx, swap_rx) = rtrb::RingBuffer::new(8);
    let (recycle_tx, mut recycle_rx) = rtrb::RingBuffer::new(8);
    let ab_side = Arc::new(AtomicU8::new(0));
    let meters = MeterBank::new(2);

    let make_4x = |preamp_db: f64| {
        ActiveChain::Single(Box::new(Chain::new(ChainSpec {
            config: ChainConfig {
                eq: Some(EqProfile {
                    name: "g".into(),
                    preamp_db,
                    bands: vec![],
                    ..Default::default()
                }),
                upsampler: audivane_dsp_core::upsampling::resample::ManualConfig {
                    target: RateTarget::Ratio(4),
                    taps: 8192,
                    ..Default::default()
                }
                .into_upsampler_config()
                .unwrap(),
                ..ChainConfig::neutral()
            },
            sample_rate: 48_000,
            channels: 2,
            max_block: 512,
            irs: None,
        })))
    };

    let mut proc = DaemonProcessor::new(
        make_4x(0.0),
        true,
        2,
        512,
        16,
        48_000,
        ab_side,
        meters,
        cmd_rx,
        swap_rx,
        recycle_tx,
    );

    let block_in = 512usize;
    let block_out = block_in * 4;
    let mut phase = 0.0_f64;
    let step = 2.0 * PI * 1000.0 / 48_000.0;
    let mut gen_block = || {
        let mut buf = Vec::with_capacity(block_in * 2);
        for _ in 0..block_in {
            let s = (phase.sin() * 0.5) as f32;
            buf.push(s);
            buf.push(s);
            phase += step;
        }
        buf
    };

    let mut out = vec![0i32; block_out * 2];
    // Pre-warm chain 1 cleanly.
    for _ in 0..16 {
        let inp = gen_block();
        proc.process_block(
            SinkChoice::Dsp,
            &inp,
            &inp,
            &mut out,
            2,
            RateRatio::integer(4),
            48_000,
            0,
        );
    }

    // Swap to chain 2 (-3 dB preamp). Old chain keeps serving until new chain warms up.
    swap_tx
        .push(PendingSwap {
            chain: make_4x(-3.0),
            crossfade: true,
            generation: 2,
            swap_seq: 1,
        })
        .unwrap();
    proc.poll_updates(SinkChoice::Dsp, 48_000, RateRatio::integer(4), true);

    let mut min_block_rms = f64::MAX;
    let mut seen_warming = false;
    for _ in 0..30 {
        proc.poll_updates(SinkChoice::Dsp, 48_000, RateRatio::integer(4), true);
        // While chain 2 warms up next to chain 1, it is the one running
        // (an overload demotion is published with it).
        if proc.active_generation() != 2 {
            seen_warming |= proc.running_generation() == 2;
        }
        let inp = gen_block();
        proc.process_block(
            SinkChoice::Dsp,
            &inp,
            &inp,
            &mut out,
            2,
            RateRatio::integer(4),
            48_000,
            0,
        );
        let sum_sq: f64 = out
            .iter()
            .step_by(2)
            .map(|&s| {
                let v = (s as f64) / 2_147_483_648.0;
                v * v
            })
            .sum();
        let rms = (sum_sq / (block_out as f64)).sqrt();
        min_block_rms = min_block_rms.min(rms);
    }

    assert!(
        min_block_rms > 0.22,
        "expected continuous level without gap during warm-up+crossfade, got min_rms={min_block_rms:.4}"
    );
    assert_eq!(proc.active_generation(), 2);
    assert!(seen_warming, "the warm-up was not counted as running");
    assert_eq!(proc.running_generation(), 2);
    assert!(
        recycle_rx.pop().is_ok(),
        "old chain should be recycled after swap"
    );
}

#[test]
fn mismatched_latency_swap_transitions_through_fade_out_fade_in() {
    let (_cmd_tx, cmd_rx) = rtrb::RingBuffer::new(8);
    let (mut swap_tx, swap_rx) = rtrb::RingBuffer::new(8);
    let (recycle_tx, mut recycle_rx) = rtrb::RingBuffer::new(8);
    let ab_side = Arc::new(AtomicU8::new(0));
    let meters = MeterBank::new(2);

    let chain_no_lat = ActiveChain::Single(Box::new(Chain::new(ChainSpec {
        config: ChainConfig::neutral(),
        sample_rate: 48_000,
        channels: 2,
        max_block: 512,
        irs: None,
    })));
    let chain_with_conv = ActiveChain::Single(Box::new(Chain::new(ChainSpec {
        config: ChainConfig {
            convolution: vec![audivane_protocol::ConvolutionConfig {
                name: None,
                enabled: true,
                ir_path: "unused".into(),
                gain_db: 0.0,
                matrix: None,
                calibration: false,
                ir_lead: None,
            }],
            ..ChainConfig::neutral()
        },
        sample_rate: 48_000,
        channels: 2,
        max_block: 512,
        irs: Some(vec![vec![1.0; 2048]].into()),
    })));
    assert_ne!(
        chain_no_lat.latency_out_frames(),
        chain_with_conv.latency_out_frames()
    );

    let mut proc = DaemonProcessor::new(
        chain_no_lat,
        true,
        2,
        512,
        16,
        48_000,
        ab_side,
        meters,
        cmd_rx,
        swap_rx,
        recycle_tx,
    );
    swap_tx
        .push(PendingSwap {
            chain: chain_with_conv,
            crossfade: true,
            generation: 2,
            swap_seq: 1,
        })
        .unwrap();
    proc.poll_updates(SinkChoice::Dsp, 48_000, RateRatio::integer(1), true);

    let inp = vec![0.25f32; 512 * 2];
    let mut out = vec![0i32; 512 * 2];
    for _ in 0..10 {
        proc.poll_updates(SinkChoice::Dsp, 48_000, RateRatio::integer(1), true);
        proc.process_block(
            SinkChoice::Dsp,
            &inp,
            &inp,
            &mut out,
            2,
            RateRatio::integer(1),
            48_000,
            0,
        );
    }
    assert_eq!(proc.active_generation(), 2);
    assert!(recycle_rx.pop().is_ok());
}

#[test]
fn idle_eq_swap_followed_by_4x_reopen_never_deadlocks_and_applies_eq() {
    // Exact sequence from tests/daemon/daemon_ctl_e2e.sh:
    // 1. Engine idle (`is_streaming = false`) with Bypass at 1x.
    // 2. Apply EQ (-3 dB preamp, -2 dB @ 1 kHz PK) -> swap queued & polled while idle.
    // 3. Reopen to 4x upsampling (65536 taps -> high latency) with same EQ -> polled on Resume (`is_streaming = false`).
    // 4. Play -6 dBFS 1 kHz sine -> output level must be -11.0 dBFS, NOT -6.0 dBFS!
    let (_cmd_tx, cmd_rx) = rtrb::RingBuffer::new(8);
    let (mut swap_tx, swap_rx) = rtrb::RingBuffer::new(8);
    let (recycle_tx, mut recycle_rx) = rtrb::RingBuffer::new(8);
    let ab_side = Arc::new(AtomicU8::new(0));
    let meters = MeterBank::new(2);

    let eq = EqProfile {
        name: "e2e".into(),
        preamp_db: -3.0,
        bands: vec![Band {
            kind: FilterType::Peaking,
            freq_hz: 1000.0,
            gain_db: -2.0,
            q: 2.0,
            enabled: true,
        }],
        ..Default::default()
    };

    let make_chain = |ratio: u32, taps: usize| {
        ActiveChain::Single(Box::new(Chain::new(ChainSpec {
            config: ChainConfig {
                eq: Some(eq.clone()),
                upsampler: audivane_dsp_core::upsampling::resample::ManualConfig {
                    target: if ratio <= 1 {
                        RateTarget::Off
                    } else {
                        RateTarget::Ratio(ratio)
                    },
                    taps,
                    ..Default::default()
                }
                .into_upsampler_config()
                .unwrap(),
                ..ChainConfig::neutral()
            },
            sample_rate: 48_000,
            channels: 2,
            max_block: 1024,
            irs: None,
        })))
    };

    let mut proc = DaemonProcessor::new(
        ActiveChain::Bypass,
        true,
        2,
        1024,
        16,
        48_000,
        ab_side,
        meters,
        cmd_rx,
        swap_rx,
        recycle_tx,
    );

    // Step 2: EQ set while idle (`is_streaming = false`).
    swap_tx
        .push(PendingSwap {
            chain: make_chain(1, 16),
            crossfade: true,
            generation: 1,
            swap_seq: 1,
        })
        .unwrap();
    proc.poll_updates(SinkChoice::Dsp, 48_000, RateRatio::integer(1), false);
    assert_eq!(proc.active_generation(), 1);
    assert!(matches!(proc.swap_phase, SwapPhase::Idle));

    // Step 3: Upsample 4x reopen (`on_negotiated` pushes 4x EQ chain, `Resume` calls `poll_updates(..., false)`).
    swap_tx
        .push(PendingSwap {
            chain: make_chain(4, 65_536),
            crossfade: false,
            generation: 2,
            swap_seq: 2,
        })
        .unwrap();
    proc.poll_updates(SinkChoice::Dsp, 48_000, RateRatio::integer(4), false);
    assert_eq!(proc.active_generation(), 2);
    assert_eq!(proc.active_chain.ratio(), RateRatio::integer(4));
    assert!(matches!(proc.swap_phase, SwapPhase::Idle));

    while recycle_rx.pop().is_ok() {}

    // Step 4: Play -6 dBFS 1 kHz sine and measure steady-state RMS/peak.
    let block_in = 1024usize;
    let amp = 10.0_f64.powf(-6.0 / 20.0);
    let step = 2.0 * PI * 1000.0 / 48_000.0;
    let mut phase = 0.0_f64;
    let mut out = vec![0i32; block_in * 4 * 2];
    let mut last_peak = 0.0_f64;
    for b in 0..40 {
        let mut inp = Vec::with_capacity(block_in * 2);
        for _ in 0..block_in {
            let s = (phase.sin() * amp) as f32;
            inp.push(s);
            inp.push(s);
            phase += step;
        }
        proc.poll_updates(SinkChoice::Dsp, 48_000, RateRatio::integer(4), true);
        proc.process_block(
            SinkChoice::Dsp,
            &inp,
            &inp,
            &mut out,
            2,
            RateRatio::integer(4),
            48_000,
            0,
        );
        if b == 39 {
            for &s in out.iter().step_by(2) {
                last_peak = last_peak.max((s as f64).abs() / 2_147_483_648.0);
            }
        }
    }
    let peak_db = 20.0 * last_peak.log10();
    assert!(
        (peak_db - (-11.0)).abs() < 0.2,
        "expected -11.0 dBFS with EQ+4x active, got {peak_db:.3} dBFS"
    );
}

fn priced_processor(chain: ActiveChain, rate: u32) -> DaemonProcessor {
    let (_, cmd_rx) = rtrb::RingBuffer::new(8);
    let (_, swap_rx) = rtrb::RingBuffer::new(8);
    let (recycle_tx, _) = rtrb::RingBuffer::new(8);
    DaemonProcessor::new(
        chain,
        true,
        2,
        128,
        16,
        rate,
        Arc::new(AtomicU8::new(0)),
        MeterBank::new(2),
        cmd_rx,
        swap_rx,
        recycle_tx,
    )
}

#[test]
fn single_and_unheard_codec_faults_silence_swaps_and_retire_the_outgoing_chain() {
    use audivane_dsp_core::chain::AbChain;
    use audivane_dsp_core::level::ab_level::AbLevel;
    use audivane_protocol::{CodecConfig, LimiterMode};

    const RATE: u32 = 48_000;
    let spec = |config| ChainSpec {
        config,
        sample_rate: RATE,
        channels: 2,
        max_block: 128,
        irs: None,
    };
    let render = |proc: &mut DaemonProcessor, invalid: bool| {
        let mut input = [0.25; 256];
        if invalid {
            input[255] = f32::NAN;
        }
        let mut out = [1; 256];
        proc.process_block(
            SinkChoice::Dsp,
            &input,
            &input,
            &mut out,
            2,
            RateRatio::ONE,
            RATE,
            proc.next_pos,
        );
        out
    };

    // A 7.5 ms limiter matches Opus's 360 frames, but stays audible
    // when the last sample faults the unheard B codec. A shorter limiter
    // exercises the fade through silence as well.
    for (lookahead, during_warmup, paired) in [
        (7.5, true, true),
        (7.5, false, true),
        (5.0, false, true),
        (7.5, true, false),
        (7.5, false, false),
        (5.0, false, false),
    ] {
        let mut old = ChainConfig::neutral();
        old.limiter.mode = LimiterMode::Limit;
        old.limiter.lookahead_ms = lookahead;
        let mut proc = priced_processor(ActiveChain::Single(Box::new(Chain::new(spec(old)))), RATE);
        for _ in 0..4 {
            render(&mut proc, false);
        }
        assert!(render(&mut proc, false).iter().all(|&x| x > 0));

        let a = ChainConfig::neutral();
        let mut b = a.clone();
        b.codec = Some(CodecConfig {
            kind: audivane_protocol::LiveCodec::Opus,
            enabled: true,
            kbps: 128,
        });
        let incoming = if paired {
            ActiveChain::Ab(Box::new(
                AbChain::new(spec(a), spec(b), AbLevel::fixed(0.0)).unwrap(),
            ))
        } else {
            ActiveChain::Single(Box::new(Chain::new(spec(b))))
        };
        proc.begin_swap(incoming, 2, 1, true, SinkChoice::Dsp, RateRatio::ONE, true);
        assert!(matches!(proc.swap_phase, SwapPhase::Warming { .. }));
        if !during_warmup {
            for _ in 0..32 {
                if !matches!(proc.swap_phase, SwapPhase::Warming { .. }) {
                    break;
                }
                assert!(render(&mut proc, false).iter().all(|&x| x > 0));
            }
            if lookahead == 7.5 {
                assert!(matches!(proc.swap_phase, SwapPhase::Crossfading { .. }));
            } else {
                assert!(matches!(proc.swap_phase, SwapPhase::FadeOutOld { .. }));
            }
        }

        for invalid in [true, false, false] {
            assert_eq!(render(&mut proc, invalid), [0; 256]);
            assert!(proc.meters().codec_fault().is_some());
            assert_eq!(matches!(proc.active_chain, ActiveChain::Ab(_)), paired);
            assert!(matches!(proc.swap_phase, SwapPhase::Idle));
            assert_eq!(proc.active_swap_seq(), 1);
        }
        proc.reset_dsp_state();
        assert!(proc.meters().codec_fault().is_none());
        for _ in 0..4 {
            render(&mut proc, false);
        }
        assert!(render(&mut proc, false).iter().all(|&x| x > 0));
    }
}

fn priced_chain(cfg: &audivane_protocol::ipc::EngineConfig, rate: u32) -> ActiveChain {
    crate::engine::chain_build::build_active_chain_for_period(
        cfg,
        &mut crate::engine::ir::IrCache::new(),
        rate,
        RateRatio::ONE,
        audivane_protocol::ipc::AbSide::A,
        Some(128),
    )
    .unwrap()
    .0
}

fn cathode_set(circuit: bool) -> audivane_protocol::ipc::EngineConfig {
    use audivane_protocol::{AmpGain, harmonics_system};
    let mut harmonics = harmonics_system("set_amp_cathode_bias")
        .unwrap()
        .to_config();
    harmonics.amp_gain = AmpGain::Plus3;
    crate::harmonics_test_wiring::set_circuit(&mut harmonics, circuit);
    audivane_protocol::ipc::EngineConfig {
        dsp_enabled: true,
        channel_workers: false,
        chain: ChainConfig {
            harmonics: Some(harmonics),
            ..ChainConfig::neutral()
        },
        ..Default::default()
    }
}

/// Price the test's Harmonics graph as if a probe measured `micros` per
/// callback, so swap decisions do not depend on this machine.
fn seed_harmonics(cfg: &audivane_protocol::ipc::EngineConfig, micros: f64) {
    crate::control::cpu_budget::seed_harmonics_price(cfg.chain.harmonics.as_ref().unwrap(), micros);
}

/// Most of a 128-frame callback at 48 kHz.
const HEAVY_HARMONICS_US: f64 = 1_500.0;

#[test]
fn heavy_harmonics_edit_selects_serial() {
    for circuit in [true, false] {
        let cfg = cathode_set(circuit);
        seed_harmonics(&cfg, HEAVY_HARMONICS_US);
        let old = priced_chain(&cfg, 48_000);
        let mut edit = cfg.clone();
        edit.chain.eq = Some(EqProfile {
            preamp_db: -1.0,
            ..Default::default()
        });
        let next = priced_chain(&edit, 48_000);
        let sum = old.swap_load() + next.swap_load();
        assert!(sum.is_finite() && sum > 0.9, "projected overlap: {sum}");
        let mut proc = priced_processor(old, 48_000);
        proc.begin_swap(next, 1, 1, true, SinkChoice::Dsp, RateRatio::ONE, true);
        assert!(matches!(proc.swap_phase, SwapPhase::SerialFadeOut { .. }));
    }
}

#[test]
fn a_measured_harmonics_price_leads_the_projection() {
    let cfg = cathode_set(true);
    seed_harmonics(&cfg, HEAVY_HARMONICS_US);
    let projection = priced_chain(&cfg, 48_000).callback_projection(0.0).unwrap();
    assert_eq!(
        projection.dominant_stage,
        audivane_protocol::ipc::CpuStage::Harmonics
    );
    let load = projection.load.expect("seeded price");
    assert!(load.is_finite() && load > 0.5, "{projection:?}");
}

#[test]
fn ab_swap_prices_harmonics_on_both_sides() {
    use audivane_protocol::ipc::AbConfig;
    let mut cfg = cathode_set(true);
    seed_harmonics(&cfg, HEAVY_HARMONICS_US);
    let one = priced_chain(&cfg, 48_000).swap_load();
    cfg.ab = Some(AbConfig::chain(cfg.chain.clone()));
    let old = priced_chain(&cfg, 48_000);
    let pair = old.swap_load();
    assert!(
        pair.is_finite() && (pair - 2.0 * one).abs() < 1e-9,
        "single {one}, pair {pair}"
    );
    let mut proc = priced_processor(old, 48_000);
    proc.begin_swap(
        priced_chain(&cfg, 48_000),
        1,
        1,
        true,
        SinkChoice::Dsp,
        RateRatio::ONE,
        true,
    );
    assert!(matches!(proc.swap_phase, SwapPhase::SerialFadeOut { .. }));
}

#[test]
fn light_eq_edit_crossfades_with_the_callback_estimate() {
    let mut cfg = audivane_protocol::ipc::EngineConfig {
        chain: ChainConfig::neutral(),
        dsp_enabled: true,
        channel_workers: false,
        ..Default::default()
    };
    cfg.chain.eq = Some(EqProfile {
        preamp_db: -1.0,
        ..Default::default()
    });
    let mut proc = priced_processor(priced_chain(&cfg, 48_000), 48_000);
    cfg.chain.eq.as_mut().unwrap().preamp_db = -2.0;
    proc.begin_swap(
        priced_chain(&cfg, 48_000),
        1,
        1,
        true,
        SinkChoice::Dsp,
        RateRatio::ONE,
        true,
    );
    for _ in 0..32 {
        if !matches!(proc.swap_phase, SwapPhase::Warming { .. }) {
            break;
        }
        proc.process_block(
            SinkChoice::Dsp,
            &[0.1; 256],
            &[0.1; 256],
            &mut [0; 256],
            2,
            RateRatio::ONE,
            48_000,
            0,
        );
    }
    assert!(matches!(proc.swap_phase, SwapPhase::Crossfading { .. }));
}

#[test]
fn measured_overload_warns_without_changing_the_applied_solver_pin() {
    use audivane_protocol::CircuitSolverRate;
    let mut cfg = cathode_set(true);
    for tier in [CircuitSolverRate::High, CircuitSolverRate::Highest] {
        cfg.chain
            .harmonics
            .as_mut()
            .unwrap()
            .active_circuits_mut()
            .next()
            .unwrap()
            .solver_rate = tier;
        let mut proc = priced_processor(priced_chain(&cfg, 48_000), 48_000);
        assert!(
            !proc
                .active_chain
                .callback_projection(0.5)
                .unwrap()
                .pinned_solver_overload
        );
        proc.note_processing_load(1.02);
        proc.process_block(
            SinkChoice::Dsp,
            &[0.1; 256],
            &[0.1; 256],
            &mut [0; 256],
            2,
            RateRatio::ONE,
            48_000,
            0,
        );
        assert!(
            proc.meters
                .cpu_projection
                .read(proc.active_swap_seq)
                .unwrap()
                .pinned_solver_overload
        );
        let ActiveChain::Single(chain) = &proc.active_chain else {
            panic!("expected single chain")
        };
        assert_eq!(
            chain
                .config()
                .harmonics
                .as_ref()
                .unwrap()
                .active_circuit()
                .unwrap()
                .solver_rate,
            tier
        );
    }
}

#[test]
fn codec_swap_requires_fresh_eq_history() {
    let build = |kbps: Option<u32>| {
        ActiveChain::Single(Box::new(Chain::new(ChainSpec {
            config: ChainConfig {
                codec: kbps.map(|kbps| audivane_protocol::CodecConfig {
                    kind: audivane_protocol::LiveCodec::Opus,
                    enabled: true,
                    kbps,
                }),
                eq: Some(EqProfile {
                    bands: vec![Band {
                        kind: FilterType::Notch,
                        freq_hz: 100.0,
                        gain_db: 0.0,
                        q: 4.0,
                        enabled: true,
                    }],
                    ..Default::default()
                }),
                convolution: vec![audivane_protocol::ConvolutionConfig {
                    name: None,
                    enabled: true,
                    ir_path: "unused".into(),
                    gain_db: 0.0,
                    matrix: None,
                    calibration: false,
                    ir_lead: None,
                }],
                ..ChainConfig::neutral()
            },
            sample_rate: 48000,
            channels: 2,
            max_block: 128,
            irs: Some(vec![vec![1.0, 0.1]].into()),
        })))
    };
    let mut plain = build(None);
    assert!(plain.settle_out_frames(48_000) > 0);
    assert!(plain.inherit_filter_state(&mut build(None), usize::MAX));
    assert_eq!(plain.settle_out_frames(48_000), 0);
    for (old, new) in [(None, Some(96)), (Some(96), None), (Some(96), Some(128))] {
        let mut incoming = build(new);
        let settle = incoming.settle_out_frames(48_000);
        assert!(settle > 0);
        assert!(!incoming.inherit_filter_state(&mut build(old), usize::MAX));
        assert_eq!(incoming.settle_out_frames(48_000), settle);
    }
}
