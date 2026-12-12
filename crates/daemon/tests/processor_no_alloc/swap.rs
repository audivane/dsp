use super::{WORKER, WORKER_COUNT, assert_no_alloc, make_eq_chain};
use audivane_dsp_core::chain::{Chain, ChainSpec};
use audivane_dsp_daemon::engine::processor::{
    ActiveChain, DaemonProcessor, MeterBank, PendingSwap, RtDspCmd,
};
use audivane_dsp_daemon::engine::spectrum::SpectrumRt;
use audivane_io_core::driver::EngineAudioProcessor;
use audivane_protocol::ipc::{AbSide, SinkChoice};
use audivane_protocol::{ChainConfig, EqProfile, RateRatio, RateTarget};
use std::f64::consts::PI;
use std::sync::Arc;
use std::sync::atomic::AtomicU8;

#[test]
fn rt_processor_never_allocates_or_drops_chains_when_recycle_queue_is_full() {
    let (_cmd_tx, cmd_rx) = rtrb::RingBuffer::new(16);
    let (mut swap_tx, swap_rx) = rtrb::RingBuffer::new(32);
    // Intentionally tiny recycle queue (cap = 2) with reaper "paused" (not draining).
    let (recycle_tx, mut recycle_rx) = rtrb::RingBuffer::new(2);
    let ab_side = Arc::new(AtomicU8::new(0));
    let meters = MeterBank::new(2);

    let mut proc = DaemonProcessor::new(
        make_eq_chain(0.0, 1, 16, false),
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

    // Build 10 replacement chains off-RT before arming the RT allocator check.
    let mut queued = Vec::new();
    for i in 0..10 {
        queued.push(PendingSwap {
            chain: make_eq_chain(-(i as f64) * 0.5, 1, 16, false),
            crossfade: true,
            generation: (i + 1) as u64,
            swap_seq: (i + 1) as u64,
        });
    }
    for swap in queued {
        swap_tx.push(swap).unwrap();
    }

    let inp = vec![0.1_f32; 512 * 2];
    let mut out = vec![0_i32; 512 * 2];

    // Reaper is PAUSED (`recycle_rx` not popped). Spam RT processing across all swaps.
    // Once `recycle_tx` (2) and bounded RT `recycle_stash` (3 used, 1 reserve) fill,
    // RT stops popping `swap_rx` rather than dropping any `ActiveChain`.
    assert_no_alloc("paused-reaper spammed swaps", || {
        for _ in 0..40 {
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
    });

    assert_eq!(
        proc.recycle_stash_len(),
        3,
        "RT stash should hold rejected chains while reserving 1 emergency slot"
    );
    assert!(
        swap_tx.slots() < 32,
        "remaining swaps must stay paused safely in swap_rx until recycle capacity frees (slots={})",
        swap_tx.slots()
    );

    // Unpause reaper off-RT in rounds and confirm every remaining swap finishes with 0 RT alloc/dealloc.
    let mut reaped = 0usize;
    for _ in 0..12 {
        while let Ok(old) = recycle_rx.pop() {
            drop(old);
            reaped += 1;
        }
        assert_no_alloc("unpaused-reaper drain cycles", || {
            for _ in 0..4 {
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
        });
    }
    while let Ok(old) = recycle_rx.pop() {
        drop(old);
        reaped += 1;
    }

    assert_eq!(
        reaped, 10,
        "every replaced chain must be retired off-RT without dropping on RT"
    );
    assert_eq!(proc.recycle_stash_len(), 0);
}

#[test]
fn rt_warmup_and_latency_mismatch_swaps_never_allocate_or_deallocate() {
    let (mut cmd_tx, cmd_rx) = rtrb::RingBuffer::new(16);
    let (mut swap_tx, swap_rx) = rtrb::RingBuffer::new(16);
    let (recycle_tx, mut recycle_rx) = rtrb::RingBuffer::new(8);
    let ab_side = Arc::new(AtomicU8::new(0));
    let meters = MeterBank::new(2);

    let mut proc = DaemonProcessor::new(
        make_eq_chain(0.0, 4, 8192, false),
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

    // Prepare equal-latency 4x chain and mismatched-latency (+conv) 4x chain off-RT.
    let swap_same_lat = PendingSwap {
        chain: make_eq_chain(-3.0, 4, 8192, false),
        crossfade: true,
        generation: 1,
        swap_seq: 1,
    };
    let swap_diff_lat = PendingSwap {
        chain: make_eq_chain(-6.0, 4, 8192, true),
        crossfade: true,
        generation: 2,
        swap_seq: 2,
    };
    swap_tx.push(swap_same_lat).unwrap();

    let block_in = 512usize;
    let mut phase = 0.0_f64;
    let step = 2.0 * PI * 1000.0 / 48_000.0;
    let mut gen_block = || {
        let mut buf = Vec::with_capacity(block_in * 2);
        for _ in 0..block_in {
            let s = (phase.sin() * 0.4) as f32;
            buf.push(s);
            buf.push(s);
            phase += step;
        }
        buf
    };
    let mut blocks = Vec::new();
    for _ in 0..80 {
        blocks.push(gen_block());
    }
    let mut out = vec![0_i32; block_in * 4 * 2];

    assert_no_alloc("4x long-filter warm-up crossfade", || {
        for inp in &blocks[..35] {
            proc.poll_updates(SinkChoice::Dsp, 48_000, RateRatio::integer(4), true);
            proc.process_block(
                SinkChoice::Dsp,
                inp,
                inp,
                &mut out,
                2,
                RateRatio::integer(4),
                48_000,
                0,
            );
        }
        let _ = proc.latency_out_frames(SinkChoice::Dsp);
    });
    assert!(recycle_rx.pop().is_ok());

    // Now test mismatched-latency FadeOutOld -> FadeInNew + reset_dsp_state off-heap check.
    swap_tx.push(swap_diff_lat).unwrap();
    cmd_tx
        .push(RtDspCmd::AbSelect {
            side: AbSide::A,
            crossfade_ms: 10.0,
        })
        .unwrap();

    assert_no_alloc("mismatched-latency fade-out/fade-in + reset", || {
        for inp in &blocks[35..75] {
            proc.poll_updates(SinkChoice::Dsp, 48_000, RateRatio::integer(4), true);
            proc.process_block(
                SinkChoice::Dsp,
                inp,
                inp,
                &mut out,
                2,
                RateRatio::integer(4),
                48_000,
                0,
            );
        }
        proc.reset_dsp_state();
    });
    assert!(recycle_rx.pop().is_ok());

    // An EQ edit before the convolution: the incoming chain takes the
    // playing one over in place (moves) and fades the edit in before the
    // convolution.
    swap_tx
        .push(PendingSwap {
            chain: make_eq_chain(-5.0, 4, 8192, true),
            crossfade: true,
            generation: 3,
            swap_seq: 3,
        })
        .unwrap();
    let more: Vec<_> = (0..40).map(|_| gen_block()).collect();
    let mut first = 0;
    assert_no_alloc("an upstream edit taken over in place", || {
        for inp in &more {
            proc.poll_updates(SinkChoice::Dsp, 48_000, RateRatio::integer(4), true);
            if first == 0 {
                first = proc.active_generation();
            }
            proc.process_block(
                SinkChoice::Dsp,
                inp,
                inp,
                &mut out,
                2,
                RateRatio::integer(4),
                48_000,
                0,
            );
        }
    });
    assert_eq!(first, 3, "taken over at the first poll");
    assert_eq!(proc.active_generation(), 3);
    assert!(recycle_rx.pop().is_ok());
}

/// The warm-up and fade swaps above with chains on channel workers: the
/// audio thread and the worker allocate nothing.
#[test]
fn rt_swaps_of_chains_on_channel_workers_never_allocate() {
    use audivane_dsp_core::chain::workers::LanePool;
    use std::sync::atomic::Ordering;
    let pool = LanePool::spawn(1, |_| WORKER.with(|w| w.set(true))).unwrap();
    assert!(pool.wait_started(std::time::Duration::from_secs(10)));
    let on_workers = |mut chain: ActiveChain| {
        let ActiveChain::Single(c) = &mut chain else {
            unreachable!()
        };
        assert!(c.attach_workers(&pool));
        chain
    };
    let (_cmd_tx, cmd_rx) = rtrb::RingBuffer::new(16);
    let (mut swap_tx, swap_rx) = rtrb::RingBuffer::new(16);
    let (recycle_tx, mut recycle_rx) = rtrb::RingBuffer::new(8);
    let mut proc = DaemonProcessor::new(
        on_workers(make_eq_chain(0.0, 4, 8192, false)),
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
    swap_tx
        .push(PendingSwap {
            chain: on_workers(make_eq_chain(-3.0, 4, 8192, false)),
            crossfade: true,
            generation: 1,
            swap_seq: 1,
        })
        .unwrap();
    let inp: Vec<f32> = (0..512 * 2)
        .map(|i| ((i / 2) as f64 * 0.05).sin() as f32 * 0.4)
        .collect();
    let mut out = vec![0_i32; 512 * 4 * 2];
    let worker_before = WORKER_COUNT.load(Ordering::SeqCst);
    let mut run = |proc: &mut DaemonProcessor, blocks: usize| {
        for _ in 0..blocks {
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
        }
    };
    assert_no_alloc("swap between chains on workers", || run(&mut proc, 35));
    assert!(recycle_rx.pop().is_ok());
    swap_tx
        .push(PendingSwap {
            chain: on_workers(make_eq_chain(-6.0, 4, 8192, true)),
            crossfade: true,
            generation: 2,
            swap_seq: 2,
        })
        .unwrap();
    assert_no_alloc("mismatched-latency swap on workers + reset", || {
        run(&mut proc, 40);
        proc.reset_dsp_state();
        run(&mut proc, 5);
    });
    assert!(recycle_rx.pop().is_ok());
    // An EQ edit before the convolution (in the lanes): taken over in place,
    // the fade before the convolution in each lane.
    swap_tx
        .push(PendingSwap {
            chain: on_workers(make_eq_chain(-5.0, 4, 8192, true)),
            crossfade: true,
            generation: 3,
            swap_seq: 3,
        })
        .unwrap();
    assert_no_alloc("an upstream edit taken over on workers", || {
        run(&mut proc, 10)
    });
    assert_eq!(proc.active_generation(), 3);
    assert!(recycle_rx.pop().is_ok());
    assert_eq!(
        WORKER_COUNT.load(Ordering::SeqCst) - worker_before,
        0,
        "heap operations on the channel worker"
    );
}

fn make_rate_chain(source_rate: u32, output_rate: u32, preamp_db: f64) -> ActiveChain {
    ActiveChain::Single(Box::new(
        Chain::try_new(ChainSpec {
            config: ChainConfig {
                eq: Some(EqProfile {
                    name: "test".into(),
                    preamp_db,
                    ..Default::default()
                }),
                upsampler: audivane_dsp_core::upsampling::resample::ManualConfig {
                    target: RateTarget::Rate(output_rate),
                    taps: 512,
                    ..Default::default()
                }
                .into_upsampler_config()
                .unwrap(),
                ..ChainConfig::neutral()
            },
            sample_rate: source_rate,
            channels: 2,
            max_block: 1024,
            irs: None,
        })
        .unwrap(),
    ))
}

/// Fractional and decimating chains: variable block sizes, a crossfaded
/// swap that must join the frame grid off-grid, DSP off and Direct (which
/// refuses the full chain) at the fractional ratio, then a DSP reset.
#[test]
fn rt_rational_ratio_blocks_and_swaps_never_allocate() {
    for (source_rate, output_rate) in [(44_100u32, 48_000u32), (96_000, 44_100)] {
        let ratio = RateRatio::from_rates(source_rate, output_rate);
        let (mut cmd_tx, cmd_rx) = rtrb::RingBuffer::new(16);
        let (mut swap_tx, swap_rx) = rtrb::RingBuffer::new(16);
        let (recycle_tx, mut recycle_rx) = rtrb::RingBuffer::new(8);
        let mut proc = DaemonProcessor::new(
            make_rate_chain(source_rate, output_rate, 0.0),
            true,
            2,
            1024,
            16,
            source_rate,
            Arc::new(AtomicU8::new(0)),
            MeterBank::new(2),
            cmd_rx,
            swap_rx,
            recycle_tx,
        );
        let swap = PendingSwap {
            chain: make_rate_chain(source_rate, output_rate, -3.0),
            crossfade: true,
            generation: 1,
            swap_seq: 1,
        };
        let sizes: Vec<usize> = (0..120).map(|b| 37 + (b * 211) % 980).collect();
        let blocks: Vec<Vec<f32>> = sizes
            .iter()
            .map(|&n| {
                (0..n * 2)
                    .map(|i| ((i as f64) * 0.01).sin() as f32 * 0.4)
                    .collect()
            })
            .collect();
        let mut out = vec![0_i32; ratio.max_frames_out(1024) * 2];
        let mut pos = 0u64;
        let mut swap = Some(swap);
        assert_no_alloc(&format!("{ratio} blocks, swap, DSP off and reset"), || {
            for (b, inp) in blocks.iter().enumerate() {
                if b == 7 {
                    swap_tx.push(swap.take().unwrap()).ok();
                }
                // DSP off and on again while the device stays at the
                // fractional ratio: the chain keeps running.
                if b == 60 || b == 90 {
                    cmd_tx.push(RtDspCmd::SetDspEnabled(b == 90)).ok();
                }
                // Direct away from x1 (before its x1 reopen) plays no
                // chain: silence, reported.
                let sink = if (100..110).contains(&b) {
                    SinkChoice::Direct
                } else {
                    SinkChoice::Dsp
                };
                let n = inp.len() / 2;
                let n_out = ratio.frames_out(pos, n);
                proc.poll_updates(sink, source_rate, ratio, true);
                proc.process_block(
                    sink,
                    inp,
                    inp,
                    &mut out[..n_out * 2],
                    2,
                    ratio,
                    source_rate,
                    pos,
                );
                pos += n as u64;
            }
            let _ = proc.latency_out_frames(SinkChoice::Dsp);
            let _ = proc.latency_out_frames(SinkChoice::Direct);
            proc.reset_dsp_state();
        });
        assert_eq!(proc.active_generation(), 1, "{ratio}: swap never finished");
        while recycle_rx.pop().is_ok() {}
    }
}

/// The engine bypass resampler's chain (the fixed design alone) for
/// `source_rate -> output_rate`.
fn make_resample_chain(source_rate: u32, output_rate: u32) -> ActiveChain {
    let ratio = RateRatio::from_rates(source_rate, output_rate);
    ActiveChain::Resample(Box::new(
        Chain::try_new(ChainSpec {
            config: audivane_dsp_daemon::control::config::bypass_chain_config(
                Default::default(),
                source_rate,
                ratio,
            ),
            sample_rate: source_rate,
            channels: 2,
            max_block: 1024,
            irs: None,
        })
        .unwrap(),
    ))
}

/// The resample-only mode (Direct and DSP off away from x1): DSP toggles
/// whose outgoing chain holds until the incoming one installs, its chain
/// installed and crossfaded, Direct takeovers and a reset, at variable
/// block sizes, without the heap.
#[test]
fn rt_resample_only_mode_never_allocates() {
    let (source_rate, output_rate) = (44_100u32, 48_000u32);
    let ratio = RateRatio::from_rates(source_rate, output_rate);
    let (mut cmd_tx, cmd_rx) = rtrb::RingBuffer::new(16);
    let (mut swap_tx, swap_rx) = rtrb::RingBuffer::new(16);
    let (recycle_tx, mut recycle_rx) = rtrb::RingBuffer::new(8);
    let mut proc = DaemonProcessor::new(
        make_rate_chain(source_rate, output_rate, 0.0),
        true,
        2,
        1024,
        16,
        source_rate,
        Arc::new(AtomicU8::new(0)),
        MeterBank::new(2),
        cmd_rx,
        swap_rx,
        recycle_tx,
    );
    let mut swaps: Vec<Option<PendingSwap>> = (1..=3)
        .map(|seq| {
            Some(PendingSwap {
                chain: if seq == 3 {
                    make_rate_chain(source_rate, output_rate, -3.0)
                } else {
                    make_resample_chain(source_rate, output_rate)
                },
                crossfade: true,
                generation: seq,
                swap_seq: seq,
            })
        })
        .collect();
    let sizes: Vec<usize> = (0..140).map(|b| 29 + (b * 197) % 990).collect();
    let blocks: Vec<Vec<f32>> = sizes
        .iter()
        .map(|&n| {
            (0..n * 2)
                .map(|i| ((i as f64) * 0.013).sin() as f32 * 0.4)
                .collect()
        })
        .collect();
    let mut out = vec![0_i32; ratio.max_frames_out(1024) * 2];
    let mut pos = 0u64;
    let mut played = 0usize;
    let mut held = 0usize;
    assert_no_alloc("resample-only blocks, swaps, DSP off/on, Direct", || {
        for (b, inp) in blocks.iter().enumerate() {
            match b {
                // DSP off with the resample-only chain on its way (as the
                // engine sends it): the DSP chain holds until it installs.
                10 => {
                    cmd_tx.push(RtDspCmd::SetDspEnabledHolding(false)).ok();
                }
                20 => {
                    swap_tx.push(swaps[0].take().unwrap()).ok();
                }
                // A rebuilt resample-only chain: warmed and crossfaded.
                50 => {
                    swap_tx.push(swaps[1].take().unwrap()).ok();
                }
                // DSP on, its chain on its way: the resample-only chain
                // holds until it installs.
                110 => {
                    cmd_tx.push(RtDspCmd::SetDspEnabledHolding(true)).ok();
                }
                120 => {
                    swap_tx.push(swaps[2].take().unwrap()).ok();
                }
                _ => {}
            }
            // Direct takes over in the middle: the same chain plays it.
            let sink = if (70..100).contains(&b) {
                SinkChoice::Direct
            } else {
                SinkChoice::Dsp
            };
            let n = inp.len() / 2;
            let n_out = ratio.frames_out(pos, n);
            proc.poll_updates(sink, source_rate, ratio, true);
            proc.process_block(
                sink,
                inp,
                inp,
                &mut out[..n_out * 2],
                2,
                ratio,
                source_rate,
                pos,
            );
            let sounds = out[..n_out * 2].iter().any(|&v| v != 0);
            if (75..100).contains(&b) && sounds {
                played += 1;
            }
            if (11..20).contains(&b) && sounds {
                held += 1;
            }
            let _ = proc.is_chain_ready(sink, ratio, None);
            let _ = proc.has_chain_for(SinkChoice::Dsp, ratio);
            pos += n as u64;
        }
        let _ = proc.latency_out_frames(SinkChoice::Direct);
        proc.reset_dsp_state();
    });
    assert!(played > 20, "Direct played {played} blocks");
    assert_eq!(held, 9, "the DSP chain held {held} blocks after DSP off");
    assert_eq!(proc.active_generation(), 3, "the last swap never finished");
    while recycle_rx.pop().is_ok() {}
}

/// The top ratio (48 kHz x64 = 3.072 MHz) with the spectrum taps on: the
/// processor's scratch (sized for the engine's largest ratio) takes a whole
/// x64 period, a warm-up crossfade swap and a DSP reset without the heap.
#[test]
fn rt_x64_blocks_swaps_and_taps_never_allocate() {
    let ratio = RateRatio::integer(64);
    let (_cmd_tx, cmd_rx) = rtrb::RingBuffer::new(16);
    let (mut swap_tx, swap_rx) = rtrb::RingBuffer::new(16);
    let (recycle_tx, mut recycle_rx) = rtrb::RingBuffer::new(8);
    let ab_side = Arc::new(AtomicU8::new(0));
    let meters = MeterBank::new(2);
    let (spectrum, worker) = SpectrumRt::create(2).expect("spectrum rings");
    worker.set_enabled(true);
    let mut proc = DaemonProcessor::new(
        make_eq_chain(0.0, 64, 16_384, false),
        true,
        2,
        1024,
        audivane_dsp_daemon::engine::MAX_DSP_RATIO,
        48_000,
        ab_side,
        meters,
        cmd_rx,
        swap_rx,
        recycle_tx,
    )
    .with_spectrum(spectrum);
    swap_tx
        .push(PendingSwap {
            chain: make_eq_chain(-3.0, 64, 16_384, false),
            crossfade: true,
            generation: 1,
            swap_seq: 1,
        })
        .unwrap();

    let block_in = 1024usize;
    let inp: Vec<f32> = (0..block_in * 2)
        .map(|i| ((i / 2) as f64 * 2.0 * PI * 1000.0 / 48_000.0).sin() as f32 * 0.4)
        .collect();
    // One period of the default quantum at 48 kHz, as output frames.
    let mut out = vec![0_i32; block_in * 64 * 2];
    assert_no_alloc("x64 blocks, warm-up crossfade and spectrum taps", || {
        for _ in 0..40 {
            proc.poll_updates(SinkChoice::Dsp, 48_000, ratio, true);
            proc.process_block(SinkChoice::Dsp, &inp, &inp, &mut out, 2, ratio, 48_000, 0);
        }
        let _ = proc.latency_out_frames(SinkChoice::Dsp);
        proc.reset_dsp_state();
    });
    assert!(recycle_rx.pop().is_ok(), "the old chain was swapped out");
    assert!(out.iter().any(|&s| s != 0), "the x64 chain plays");
}
