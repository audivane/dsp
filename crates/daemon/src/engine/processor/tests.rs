mod ab;
mod class_ab_cap;
mod conv_swap;
mod harmonics_handover;
mod load_handover;
pub(in crate::engine) mod pp_swap;
mod swap;
mod volume_swap;

use super::*;
use audivane_dsp_core::chain::{Chain, ChainSpec};
use audivane_dsp_core::output::dither::ClipStats;
use audivane_io_core::driver::EngineAudioProcessor;
use audivane_protocol::ipc::SinkChoice;
use audivane_protocol::{ChainConfig, EqProfile, RateTarget};
use std::sync::Arc;
use std::sync::atomic::AtomicU8;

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
                upsampler: audivane_dsp_core::upsampling::resample::ManualConfig {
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
                upsampler: audivane_dsp_core::upsampling::resample::ManualConfig {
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
