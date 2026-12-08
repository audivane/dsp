use super::*;
use audivane_dsp_core::chain::Chain;
use audivane_dsp_core::chain::ChainSpec;
use audivane_dsp_core::dither::ClipStats;
use audivane_io_core::driver::EngineAudioProcessor;
use audivane_protocol::RateRatio;
use audivane_protocol::ipc::SinkChoice;
use std::f64::consts::PI;
use std::sync::Arc;
use std::sync::atomic::AtomicU8;

use audivane_protocol::{Band, ChainConfig, EqProfile, FilterType, RateTarget};

#[test]
fn meters_measure_sine_and_reset_window() {
    let meters = MeterBank::new(2);
    let frames = 4800usize;
    let mut out = Vec::with_capacity(frames * 2);
    let amp = 0.5_f64;
    for i in 0..frames {
        let l = ((i as f64 * 0.1).sin() * amp * 2_147_483_648.0).round() as i32;
        let r = 0i32;
        out.push(l);
        out.push(r);
    }
    meters.record_i32_output(
        &out,
        2,
        ClipStats {
            clipped: 2,
            peak: 0.5,
            clipped_ch: [1, 1, 0, 0, 0, 0, 0, 0],
            ..ClipStats::default()
        },
    );
    let mut input = vec![0.0_f32; frames * 2];
    for frame in input.as_chunks_mut::<2>().0 {
        frame[0] = -0.25;
        frame[1] = 0.5;
    }
    meters.record_input_peaks(&input, 2);

    let m1 = meters.read_and_reset(1, 0.12);
    assert_eq!(m1.clipped, 2);
    assert_eq!(m1.clipped_ch, vec![1, 1]);
    assert!(
        (m1.input_peak_db[0] - (-12.04)).abs() < 0.1,
        "got {}",
        m1.input_peak_db[0]
    );
    assert!(
        (m1.input_peak_db[1] - (-6.02)).abs() < 0.1,
        "got {}",
        m1.input_peak_db[1]
    );
    assert_eq!(m1.xruns, 1);
    assert!(
        (m1.peak_db[0] - (-6.02)).abs() < 0.1,
        "got {}",
        m1.peak_db[0]
    );
    assert!(
        (m1.rms_db[0] - (-9.03)).abs() < 0.15,
        "got {}",
        m1.rms_db[0]
    );
    assert!(m1.peak_db[1] <= -150.0);

    let m2 = meters.read_and_reset(1, 0.0);
    assert!(m2.peak_db[0] <= -150.0);
    assert!(m2.rms_db[0] <= -150.0);
    assert!(m2.input_peak_db[0] <= -150.0);
    assert_eq!(m2.clipped, 2);
    assert_eq!(m2.clipped_ch, vec![1, 1]);
}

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
    use crate::engine::pp_swap_tests::RENDERED_FRAMES;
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
                upsampler: audivane_dsp_core::resample::ManualConfig {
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
                upsampler: audivane_dsp_core::resample::ManualConfig {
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

#[test]
fn ratio_mismatch_mutes_dsp_output_and_blocks_chain_ready_while_drain_paused() {
    let (_cmd_tx, cmd_rx) = rtrb::RingBuffer::new(8);
    let (mut swap_tx, swap_rx) = rtrb::RingBuffer::new(8);
    let (recycle_tx, mut recycle_rx) = rtrb::RingBuffer::new(8);
    let ab_side = Arc::new(AtomicU8::new(0));
    let meters = MeterBank::new(2);

    let make_chain = |ratio: u32, preamp_db: f64| {
        ActiveChain::Single(Box::new(Chain::new(ChainSpec {
            config: ChainConfig {
                eq: Some(EqProfile {
                    name: "eq".into(),
                    preamp_db,
                    bands: vec![],
                    ..Default::default()
                }),
                upsampler: audivane_dsp_core::resample::ManualConfig {
                    target: if ratio <= 1 {
                        RateTarget::Off
                    } else {
                        RateTarget::Ratio(ratio)
                    },
                    taps: if ratio <= 1 { 16 } else { 8192 },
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
        make_chain(1, -3.0),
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
    // Pause RT swap drain and push a 4x swap with swap_seq = 5.
    proc.set_swap_drain_paused(true);
    swap_tx
        .push(PendingSwap {
            chain: make_chain(4, -6.0),
            crossfade: false,
            generation: 2,
            swap_seq: 5,
        })
        .unwrap();

    // Even after poll_updates, paused RT keeps the old 1x chain; is_chain_ready must be false.
    proc.poll_updates(SinkChoice::Dsp, 48_000, RateRatio::integer(4), false);
    assert!(!proc.is_chain_ready(SinkChoice::Dsp, RateRatio::integer(4), Some(5)));
    assert!(!proc.is_chain_ready(SinkChoice::Dsp, RateRatio::integer(4), None));
    // Direct at x1 bypasses chain readiness: it plays no chain. Away
    // from x1 it waits for the resample-only chain (a DSP chain for the
    // ratio is not it).
    assert!(proc.is_chain_ready(SinkChoice::Direct, RateRatio::ONE, Some(5)));
    assert!(!proc.is_chain_ready(SinkChoice::Direct, RateRatio::integer(4), Some(5)));

    // A block rendered while the 1x chain is active for a 4x ALSA output is
    // muted (all zeros), never un-EQ'd passthrough.
    let inp = vec![0.5f32; 512 * 2];
    let mut out = vec![123_i32; 512 * 4 * 2];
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
    assert!(
        out.iter().all(|&s| s == 0),
        "mismatched DSP chain ratio must output silence instead of passthrough"
    );

    // Unpause drain -> poll installs swap_seq = 5 and makes chain ready for 4x.
    proc.set_swap_drain_paused(false);
    proc.poll_updates(SinkChoice::Dsp, 48_000, RateRatio::integer(4), false);
    assert!(proc.is_chain_ready(SinkChoice::Dsp, RateRatio::integer(4), Some(5)));
    assert_eq!(proc.active_generation(), 2);
    assert_eq!(proc.active_swap_seq(), 5);
    while recycle_rx.pop().is_ok() {}
}

#[test]
fn dsp_path_applies_digital_volume_and_balance_and_hardware_stays_bit_exact() {
    let (_cmd_tx, cmd_rx) = rtrb::RingBuffer::new(8);
    let (_swap_tx, swap_rx) = rtrb::RingBuffer::new(8);
    let (recycle_tx, _recycle_rx) = rtrb::RingBuffer::new(8);
    let ab_side = Arc::new(AtomicU8::new(0));
    let meters = MeterBank::new(2);

    let chain = ActiveChain::Single(Box::new(Chain::new(ChainSpec {
        config: ChainConfig::neutral(),
        sample_rate: 48_000,
        channels: 2,
        max_block: 512,
        irs: None,
    })));
    let mut proc = DaemonProcessor::new(
        chain, true, 2, 512, 16, 48_000, ab_side, meters, cmd_rx, swap_rx, recycle_tx,
    );
    let vol = proc.volume_handle();

    // Digital -12 dB + balance -6 dB (attenuates right by 6 dB -> L=-12 dB, R=-18 dB).
    vol.store(VolumeTarget {
        volume_db: -12.0,
        balance_db: -6.0,
        muted: false,
        knob_db: -12.0,
    });
    let inp = vec![0.5_f32; 512 * 2];
    let mut out = vec![0_i32; 512 * 2];
    // First streaming block completes the 480-frame ramp; second is settled.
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
    let l = (out[0] as f64) / 2_147_483_648.0;
    let r = (out[1] as f64) / 2_147_483_648.0;
    let exp_l = 0.5 * 10.0_f64.powf(-12.0 / 20.0);
    let exp_r = 0.5 * 10.0_f64.powf(-18.0 / 20.0);
    assert!((l - exp_l).abs() < 1e-4, "L={l} expected {exp_l}");
    assert!((r - exp_r).abs() < 1e-4, "R={r} expected {exp_r}");

    // Unity volume with balance == 0 keeps the DSP path bit-exact.
    let mut expected_i32 = Vec::with_capacity(512 * 2);
    for f in 0..512 {
        let l_s = (((f * 9_973 - 200_000) & 0x007f_ffff) - (1 << 22)) << 8;
        let r_s = (((-f * 15_485 + 300_000) & 0x007f_ffff) - (1 << 22)) << 8;
        expected_i32.push(l_s);
        expected_i32.push(r_s);
    }
    let mut exact_inp = vec![0.0_f32; 512 * 2];
    audivane_dsp_core::bypass::i32_to_f32(&expected_i32, &mut exact_inp);

    vol.store(VolumeTarget::default());
    proc.poll_updates(SinkChoice::Dsp, 48_000, RateRatio::integer(1), false);
    proc.process_block(
        SinkChoice::Dsp,
        &exact_inp,
        &exact_inp,
        &mut out,
        2,
        RateRatio::integer(1),
        48_000,
        0,
    );
    assert_eq!(out, expected_i32);
}

#[test]
fn direct_never_plays_a_chain_even_mid_fade() {
    // DSP chain swaps (a crossfade, then a warm-up and a fade out and
    // in) run through
    // their phases while blocks alternate between the sinks: every Direct block is the
    // samples unchanged, never either chain of the fade.
    let chain_db = |preamp_db: f64, pitch: bool| {
        ActiveChain::Single(Box::new(Chain::new(ChainSpec {
            config: ChainConfig {
                eq: Some(EqProfile {
                    name: "eq".into(),
                    preamp_db,
                    ..Default::default()
                }),
                // Pitch adds latency: that swap fades out and in.
                pitch: audivane_protocol::PitchConfig {
                    enabled: pitch,
                    cents: 100.0,
                    ..Default::default()
                },
                ..ChainConfig::neutral()
            },
            sample_rate: 48_000,
            channels: 2,
            max_block: 1024,
            irs: None,
        })))
    };
    let (_cmd_tx, cmd_rx) = rtrb::RingBuffer::new(8);
    let (recycle_tx, mut recycle_rx) = rtrb::RingBuffer::new(8);
    let (mut swap_tx, swap_rx) = rtrb::RingBuffer::new(8);
    let mut proc = DaemonProcessor::new(
        chain_db(-6.0, false),
        true,
        2,
        1024,
        16,
        48_000,
        Arc::new(AtomicU8::new(0)),
        MeterBank::new(2),
        cmd_rx,
        swap_rx,
        recycle_tx,
    );
    let one = RateRatio::ONE;
    let inp = vec![0.25_f32; 2 * 256];
    let mut out = vec![0_i32; 2 * 256];
    let mut pos = 0u64;
    let mut phases = std::collections::HashSet::new();
    for round in 0..2 {
        swap_tx
            .push(PendingSwap {
                chain: chain_db(-12.0, round == 1),
                crossfade: true,
                generation: round + 1,
                swap_seq: round + 1,
            })
            .ok()
            .unwrap();
        for b in 0..400 {
            let sink = if b % 2 == 0 {
                SinkChoice::Dsp
            } else {
                SinkChoice::Direct
            };
            proc.poll_updates(sink, 48_000, one, true);
            phases.insert(std::mem::discriminant(&proc.swap_phase));
            proc.process_block(sink, &inp, &inp, &mut out, 2, one, 48_000, pos);
            pos += 256;
            if sink == SinkChoice::Direct {
                assert!(
                    out.iter().all(|&v| v == 1 << 29),
                    "round {round} block {b}: {}",
                    out[0]
                );
            }
        }
        while recycle_rx.pop().is_ok() {}
        assert_eq!(proc.active_generation(), round + 1);
    }
    // A crossfade, and a fade out and in (with Idle between).
    assert!(phases.len() >= 3, "{phases:?}");
}

#[test]
fn a_chain_built_for_another_input_rate_never_plays() {
    // Its filters are tuned for 96 kHz; the device runs 44.1 kHz. It is
    // not the chain for this stream: silence and not ready (a resume
    // waits for the right one), never the wrong response.
    let chain_at = |rate: u32| {
        ActiveChain::Single(Box::new(Chain::new(ChainSpec {
            config: ChainConfig::neutral(),
            sample_rate: rate,
            channels: 2,
            max_block: 1024,
            irs: None,
        })))
    };
    let (_cmd_tx, cmd_rx) = rtrb::RingBuffer::new(8);
    let (recycle_tx, _recycle_rx) = rtrb::RingBuffer::new(8);
    let (mut swap_tx, swap_rx) = rtrb::RingBuffer::new(8);
    let mut proc = DaemonProcessor::new(
        chain_at(44_100),
        true,
        2,
        1024,
        16,
        44_100,
        Arc::new(AtomicU8::new(0)),
        MeterBank::new(2),
        cmd_rx,
        swap_rx,
        recycle_tx,
    );
    let inp = vec![0.25_f32; 2 * 441];
    let mut out = vec![0_i32; 2 * 441];
    proc.poll_updates(SinkChoice::Dsp, 44_100, RateRatio::ONE, true);
    proc.process_block(
        SinkChoice::Dsp,
        &inp,
        &inp,
        &mut out,
        2,
        RateRatio::ONE,
        44_100,
        0,
    );
    assert!(out.iter().any(|&v| v != 0));
    assert!(proc.is_chain_ready(SinkChoice::Dsp, RateRatio::ONE, None));
    swap_tx
        .push(PendingSwap {
            chain: chain_at(96_000),
            crossfade: false,
            generation: 1,
            swap_seq: 1,
        })
        .ok()
        .unwrap();
    proc.poll_updates(SinkChoice::Dsp, 44_100, RateRatio::ONE, true);
    proc.process_block(
        SinkChoice::Dsp,
        &inp,
        &inp,
        &mut out,
        2,
        RateRatio::ONE,
        44_100,
        441,
    );
    assert!(out.iter().all(|&v| v == 0));
    assert!(!proc.is_chain_ready(SinkChoice::Dsp, RateRatio::ONE, None));
    // Once the graph is at 96 kHz it is the right one.
    proc.poll_updates(SinkChoice::Dsp, 96_000, RateRatio::ONE, true);
    assert!(proc.is_chain_ready(SinkChoice::Dsp, RateRatio::ONE, None));
}

#[test]
fn bypass_runs_only_at_x1_never_repeating_samples() {
    // 48 kHz into a 96 kHz-only DAC with DSP off: until the x1 reopen
    // the device stays at x2. Neither sink repeats each sample twice or
    // plays the x2 chain: silence, reported.
    let x2 = RateRatio::integer(2);
    let chain = ActiveChain::Single(Box::new(
        Chain::try_new(ChainSpec {
            config: ChainConfig {
                upsampler: audivane_dsp_core::resample::ManualConfig {
                    target: RateTarget::Ratio(2),
                    taps: 256,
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
        })
        .unwrap(),
    ));
    let (_cmd_tx, cmd_rx) = rtrb::RingBuffer::new(8);
    let (recycle_tx, _recycle_rx) = rtrb::RingBuffer::new(8);
    let (_swap_tx, swap_rx) = rtrb::RingBuffer::new(8);
    let mut proc = DaemonProcessor::new(
        chain,
        false,
        2,
        1024,
        16,
        48_000,
        Arc::new(AtomicU8::new(0)),
        MeterBank::new(2),
        cmd_rx,
        swap_rx,
        recycle_tx,
    );
    // A 1 kHz tone: a sample-and-hold output repeats every frame.
    let inp: Vec<f32> = (0..2 * 480)
        .map(|i| (((i / 2) as f64) * 2.0 * std::f64::consts::PI / 48.0).sin() as f32 * 0.5)
        .collect();
    let mut out = vec![0_i32; 2 * 960];
    for pos in 0..4u64 {
        proc.poll_updates(SinkChoice::Dsp, 48_000, x2, true);
        proc.process_block(
            SinkChoice::Dsp,
            &inp,
            &inp,
            &mut out,
            2,
            x2,
            48_000,
            pos * 480,
        );
    }
    assert!(out.iter().all(|&v| v == 0), "DSP off played");
    assert!(proc.meters.bypass_muted());
    for pos in 4..8u64 {
        proc.poll_updates(SinkChoice::Direct, 48_000, x2, true);
        proc.process_block(
            SinkChoice::Direct,
            &inp,
            &inp,
            &mut out,
            2,
            x2,
            48_000,
            pos * 480,
        );
    }
    assert!(out.iter().all(|&v| v == 0));
    assert!(proc.meters.bypass_muted());
}

#[test]
fn push_pull_dsp_enable_keeps_resample_output_during_warmup() {
    use crate::engine::pp_swap_tests::{CHANNELS, PERIOD, RATE};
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
    use crate::engine::pp_swap_tests::{CHANNELS, PERIOD, RATE, RENDERED_FRAMES, SWAP_BLOCK};
    use audivane_dsp_core::binaural::{BinauralPosition, BinauralSet};
    use audivane_dsp_core::fade_bound::FADE_TRANSIENT_MAX;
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
    use crate::engine::pp_swap_tests::{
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
    use crate::engine::pp_swap_tests::{CHANNELS, PERIOD, RATE, RENDERED_FRAMES, SWAP_BLOCK};
    use audivane_dsp_core::workers::LanePool;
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
                upsampler: audivane_dsp_core::resample::ManualConfig {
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
        assert!(auto.conv_state_bytes() > handover_budget(PERIOD, RATE));
    }
    let workers = split.then(|| LanePool::spawn(1, |_| {}).unwrap());
    if let Some(workers) = &workers {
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
}

#[test]
fn ab_warmup_includes_the_slower_eq_settle_before_the_room_ring() {
    use audivane_dsp_core::ab_level::AbLevel;
    use audivane_dsp_core::chain::AbChain;
    use audivane_protocol::ConvolutionConfig;

    const RATE: u32 = 48_000;
    let spec = |q| {
        let mut ir = vec![0.0; RATE as usize / 2 + 1];
        ir[0] = 0.5;
        *ir.last_mut().unwrap() = -0.5;
        ChainSpec {
            config: ChainConfig {
                eq: Some(EqProfile {
                    bands: vec![Band {
                        kind: FilterType::Notch,
                        freq_hz: 100.0,
                        gain_db: 0.0,
                        q,
                        enabled: true,
                    }],
                    ..Default::default()
                }),
                convolution: vec![ConvolutionConfig {
                    enabled: true,
                    name: None,
                    ir_path: "synthetic-room.wav".into(),
                    gain_db: 0.0,
                    calibration: false,
                    matrix: None,
                }],
                ..ChainConfig::neutral()
            },
            sample_rate: RATE,
            channels: 2,
            max_block: 256,
            irs: Some(vec![ir].into()),
        }
    };
    let slow = Chain::new(spec(22.0)).settle_out_frames() as usize;
    assert!(slow > 0);
    let pair = AbChain::new(spec(2.0), spec(22.0), AbLevel::fixed(0.0)).unwrap();
    let mut incoming = ActiveChain::Ab(Box::new(pair));
    let ring_cap = RATE as usize;
    let room_only = incoming.cold_warm_frames(ring_cap);
    let warm = incoming.handover_warm_frames(&mut ActiveChain::Bypass, 0, ring_cap, RATE, true);
    assert_eq!(warm, room_only + slow);
}

#[test]
fn ab_splits_a_rational_period_that_exceeds_its_chain_block() {
    use audivane_dsp_core::ab_level::AbLevel;
    use audivane_dsp_core::chain::AbChain;
    use audivane_dsp_core::gain::StereoGainRamp;
    use audivane_dsp_core::resample::ManualConfig;

    let rate = 44_100;
    let out_rate = 48_000;
    let block = audivane_protocol::chain_max_block(1024, rate);
    let mut config = ChainConfig::neutral();
    config.upsampler = ManualConfig {
        target: RateTarget::Rate(out_rate),
        taps: 1024,
        ..Default::default()
    }
    .into_upsampler_config()
    .unwrap();

    // The third 1115-frame PCM period at 160/147 needs one more source
    // frame than the nominal quantum. Leave scratch space for all of it.
    let pos = 2 * block as u64;
    let spec = || ChainSpec {
        config: config.clone(),
        sample_rate: rate,
        channels: 2,
        max_block: block,
        irs: None,
    };
    let make = || {
        let ab = AbChain::new(spec(), spec(), AbLevel::fixed(0.0)).unwrap();
        let mut chain = ActiveChain::Ab(Box::new(ab));
        chain.align_to(pos);
        chain
    };
    let mut chain = make();
    let mut reference = make();
    let frames = chain.ratio().frames_in_for(pos, 1115);
    assert_eq!(frames, block + 1);
    let input: Vec<_> = (0..frames * 2)
        .map(|i| (i as f32 * 0.13).sin() * 0.2)
        .collect();
    let mut output = vec![0; chain.output_frames(frames) * 2];
    let mut expected = output.clone();

    for (chain, out, scratch) in [
        (&mut reference, &mut expected, block),
        (&mut chain, &mut output, frames),
    ] {
        let mut gain = StereoGainRamp::unity(out_rate);
        chain.process_in_with_gain(DspIn::F32(&input), out, 2, scratch, &mut gain, None);
    }
    assert_eq!(output, expected);
    assert_eq!(chain.input_pos(), reference.input_pos());
}

#[test]
fn stage_overlap_splits_a_large_rational_callback_without_changing_its_length() {
    use audivane_dsp_core::gain::StereoGainRamp;
    use audivane_dsp_core::resample::ManualConfig;
    use audivane_dsp_core::workers::LanePool;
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
    use audivane_dsp_core::resample::ManualConfig;
    use audivane_dsp_core::workers::LanePool;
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
fn standard_buffered_circuit_pad_edit_uses_one_render_and_resumes_at_the_same_rate() {
    wired_circuit_pad_edit_uses_one_render(true);
}

#[test]
fn standard_line_pad_edit_uses_one_render_and_resumes_at_the_same_rate() {
    wired_circuit_pad_edit_uses_one_render(false);
}

fn wired_circuit_pad_edit_uses_one_render(buffered: bool) {
    use crate::engine::pp_swap_tests::RENDERED_FRAMES;
    use audivane_dsp_core::{resample::ManualConfig, workers::LanePool};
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

/// A device reopen at the same rate starts a new stream (re-check 4, P2:
/// the previous stream's learned cut stayed): the output forgets the
/// music's need. An xrun recovery (the PCM prepared again, no reopen)
/// keeps it, so the level never jumps up after an xrun.
#[test]
fn a_device_reopen_forgets_the_need_and_a_recovery_keeps_it() {
    let (_cmd_tx, cmd_rx) = rtrb::RingBuffer::new(8);
    let (_swap_tx, swap_rx) = rtrb::RingBuffer::new(8);
    let (recycle_tx, _recycle_rx) = rtrb::RingBuffer::new(8);
    let mut cfg = ChainConfig::neutral();
    cfg.limiter.mode = audivane_protocol::LimiterMode::AutoHeadroom;
    cfg.eq = Some(EqProfile {
        name: "boost".into(),
        preamp_db: 6.0,
        ..Default::default()
    });
    let chain = ActiveChain::Single(Box::new(Chain::new(ChainSpec {
        config: cfg,
        sample_rate: 48_000,
        channels: 2,
        max_block: 512,
        irs: None,
    })));
    let mut proc = DaemonProcessor::new(
        chain,
        true,
        2,
        512,
        16,
        48_000,
        Arc::new(AtomicU8::new(0)),
        MeterBank::new(2),
        cmd_rx,
        swap_rx,
        recycle_tx,
    );
    let inp: Vec<f32> = (0..512)
        .flat_map(|i| [0.9 * (2.0 * PI * i as f64 / 48.0).sin() as f32; 2])
        .collect();
    let mut out = vec![0_i32; 512 * 2];
    for _ in 0..20 {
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
    let learned = proc.dac_headroom.max_need_db(2);
    assert!(learned >= 5.0, "learned {learned} dB");
    proc.stream_prepared();
    assert_eq!(
        proc.dac_headroom.max_need_db(2),
        learned,
        "a recovery forgot it"
    );
    proc.device_reopened();
    assert_eq!(proc.dac_headroom.max_need_db(2), 0.0, "a reopen kept it");
}
