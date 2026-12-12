use super::{assert_no_alloc, make_eq_chain};
use audivane_dsp_daemon::engine::processor::{DaemonProcessor, MeterBank, PendingSwap, RtDspCmd};
use audivane_io_core::driver::EngineAudioProcessor;
use audivane_protocol::RateRatio;
use audivane_protocol::ipc::SinkChoice;
use std::sync::Arc;
use std::sync::atomic::AtomicU8;

/// Varispeed on the RT thread, through a reopen: the stage installed and
/// retired (with the recycle queue full, so the stash takes them), the
/// enable and disable fades, Direct takeover and the restart after it, an
/// underfeed, a swap warming a second chain on the stage's output, the
/// reopen's stage reset and DSP reset, and the driver's side of each
/// (`VarispeedDriver`: start, pulls, command forwarding, polls, a live
/// quantum change, the load budget, the hand back).
#[test]
fn rt_varispeed_stage_and_reopen_never_allocate() {
    use audivane_dsp_core::time::varispeed::{Varispeed, VarispeedSpec};
    use audivane_dsp_daemon::engine::varispeed::VarispeedRtCmd;
    use audivane_io_core::varispeed::rt::{
        VarispeedCommandSlot, VarispeedDriver, VarispeedDriverStatus,
    };
    use audivane_io_core::varispeed::sched::{PullKind, Timing};

    let (_cmd_tx, cmd_rx) = rtrb::RingBuffer::new(16);
    let (mut swap_tx, swap_rx) = rtrb::RingBuffer::new(8);
    let (recycle_tx, mut recycle_rx) = rtrb::RingBuffer::new(8);
    let (mut vs_tx, vs_rx) = rtrb::RingBuffer::new(8);
    // A one-slot stage recycle queue nobody drains until the end.
    let (vs_recycle_tx, mut vs_recycle_rx) = rtrb::RingBuffer::<Box<Varispeed>>::new(1);
    let mut proc = DaemonProcessor::new(
        make_eq_chain(-1.0, 1, 16, false),
        true,
        2,
        8192,
        16,
        48_000,
        Arc::new(AtomicU8::new(0)),
        MeterBank::new(2),
        cmd_rx,
        swap_rx,
        recycle_tx,
    )
    .with_varispeed(vs_rx, vs_recycle_tx, 2);
    let stage = || {
        Box::new(
            Varispeed::new(VarispeedSpec {
                sample_rate: 48_000,
                channels: 2,
                max_frames: 8192,
                speed: 1.0,
            })
            .unwrap(),
        )
    };
    for _ in 0..3 {
        vs_tx.push(VarispeedRtCmd::Install(stage())).ok().unwrap();
    }
    swap_tx
        .push(PendingSwap {
            chain: make_eq_chain(-3.0, 1, 16, false),
            crossfade: true,
            generation: 1,
            swap_seq: 1,
        })
        .ok()
        .unwrap();
    let slot = VarispeedCommandSlot::default();
    let status = VarispeedDriverStatus::default();
    let mut drv = VarispeedDriver::new();
    let input: Vec<f32> = (0..2 * 2 * 8192 + 4)
        .map(|i| (0.3 * (i as f64 * 0.01).sin()) as f32)
        .collect();
    let mut out = vec![0_i32; 2 * 8192];
    slot.send(1.5, 50.0);
    let one = RateRatio::ONE;
    let mut pos = 0u64;
    let mut fill = 100_000usize;

    assert_no_alloc("varispeed stage, schedule and reopen", || {
        let mut started = false;
        for b in 0..240u64 {
            let sink = if (100..110).contains(&b) {
                SinkChoice::Direct
            } else {
                SinkChoice::Dsp
            };
            let n = [256usize, 1024, 64, 8192, 0, 511][b as usize % 6];
            proc.poll_updates(sink, 48_000, one, true);
            if b == 150 {
                // A reopen: the stage resets, the schedule primes again.
                if let Some(port) = proc.varispeed(sink, one, 48_000, 2) {
                    port.reset();
                }
                drv.stop();
                started = false;
            }
            if b == 200 {
                proc.reset_dsp_state();
            }
            let mut len = n * 2;
            if let Some(port) = proc.varispeed(sink, one, 48_000, 2) {
                if !started {
                    drv.start(Timing::new(48_000, 1024, 1024), b == 150, port);
                    drv.finish_priming();
                    started = true;
                }
                if b % 37 == 5 {
                    drv.update_quantum(if b % 2 == 0 { 256 } else { 1024 }, port);
                }
                let kind = if b % 50 == 49 {
                    PullKind::Drain
                } else {
                    PullKind::Play
                };
                // An underfeed every 23 blocks.
                let ring = if b % 23 == 7 { n / 3 } else { fill };
                let pull = drv.pull(port, b * 5_000_000, n, ring, kind);
                drv.after_pull(port, &slot);
                len = (pull.take + pull.pad) * 2;
                let p = drv.poll(b * 5_000_000 + 1, fill, b / 2);
                drv.note_load(b * 5_000_000 + 2, 0.1, Some(port));
                std::hint::black_box(p);
            } else if started {
                drv.stop();
                started = false;
            }
            drv.publish(&status);
            proc.process_block(
                sink,
                &input[..len],
                &input[..len],
                &mut out[..n * 2],
                2,
                one,
                48_000,
                pos,
            );
            let _ = proc.latency_out_frames(sink);
            pos += n as u64;
            fill = fill.wrapping_add(1);
            match b {
                60 => {
                    let _ = vs_tx.push(VarispeedRtCmd::Disable);
                }
                120 => {
                    let _ = vs_tx.push(VarispeedRtCmd::Disable);
                }
                _ => {}
            }
        }
    });
    let s = status.snapshot();
    assert!(s.underfeed_events > 0, "{s:?}");
    let applied = proc.varispeed_applied().snapshot();
    assert!(applied.retired >= 3, "{applied:?}");
    // Everything retired reaches the reaper.
    let mut reaped = 0;
    for _ in 0..8 {
        while vs_recycle_rx.pop().is_ok() {
            reaped += 1;
        }
        proc.poll_updates(SinkChoice::Dsp, 48_000, one, true);
    }
    while recycle_rx.pop().is_ok() {}
    assert_eq!(reaped, applied.retired);
}

/// The driver's varispeed steps (`varispeed::r#loop`) around the processor:
/// split periods, the hand-back with its refill, a disable's and a DSP
/// toggle's fades (the deferred toggle, the raw fade-in), the delay at each
/// trigger. The graph stand-in completes each cycle at its trigger.
#[test]
fn rt_varispeed_driver_steps_never_allocate() {
    use audivane_dsp_core::time::varispeed::{Varispeed, VarispeedSpec};
    use audivane_dsp_daemon::engine::varispeed::VarispeedRtCmd;
    use audivane_io_core::varispeed::r#loop::{
        self as vsl, PeriodBufs, PeriodPlan, VsDelay, VsGraph,
    };
    use audivane_io_core::varispeed::rt::{Pull, VarispeedCommandSlot, VarispeedDriver};
    use audivane_io_core::varispeed::sched::{PullKind, RING_ALLOC_FRAMES, Timing};

    struct Graph {
        now: u64,
        completed: u64,
        prod: rtrb::Producer<f32>,
        i: u64,
    }
    impl VsGraph for Graph {
        fn now_ns(&self) -> u64 {
            self.now
        }
        fn completed(&self) -> u64 {
            self.completed
        }
        fn trigger(&mut self, _rate: u32, quantum: u64, _delay: i64, _speed: f64) {
            for _ in 0..quantum {
                if self.prod.slots() < 2 {
                    break;
                }
                let x = (0.3 * (self.i as f64 * 0.01).sin()) as f32;
                let _ = self.prod.push(x);
                let _ = self.prod.push(x);
                self.i += 1;
            }
            self.completed += 1;
        }
        fn wait_until(&mut self, until_ns: u64) {
            self.now = self.now.max(until_ns);
        }
    }

    let (mut cmd_tx, cmd_rx) = rtrb::RingBuffer::new(16);
    let (_swap_tx, swap_rx) = rtrb::RingBuffer::new(8);
    let (recycle_tx, mut recycle_rx) = rtrb::RingBuffer::new(8);
    let (mut vs_tx, vs_rx) = rtrb::RingBuffer::new(8);
    let (vs_recycle_tx, mut vs_recycle_rx) = rtrb::RingBuffer::<Box<Varispeed>>::new(4);
    let mut proc = DaemonProcessor::new(
        make_eq_chain(-1.0, 1, 16, false),
        true,
        2,
        16_384,
        16,
        48_000,
        Arc::new(AtomicU8::new(0)),
        MeterBank::new(2),
        cmd_rx,
        swap_rx,
        recycle_tx,
    )
    .with_varispeed(vs_rx, vs_recycle_tx, 2);
    for _ in 0..2 {
        vs_tx
            .push(VarispeedRtCmd::Install(Box::new(
                Varispeed::new(VarispeedSpec {
                    sample_rate: 48_000,
                    channels: 2,
                    max_frames: 8192,
                    speed: 1.0,
                })
                .unwrap(),
            )))
            .ok()
            .unwrap();
    }
    let (prod, mut ring) = rtrb::RingBuffer::new(RING_ALLOC_FRAMES * 2);
    let mut graph = Graph {
        now: 1_000_000_000,
        completed: 0,
        prod,
        i: 0,
    };
    for _ in 0..24 {
        graph.trigger(48_000, 1024, 0, 1.0);
    }
    let slot = VarispeedCommandSlot::default();
    slot.send(1.25, 50.0);
    let mut drv = VarispeedDriver::new();
    let mut delay = VsDelay::new(RateRatio::ONE, 48_000);
    let mut dsp_in = vec![0.0_f32; (2 * 8192 + 2) * 2];
    let direct_in = vec![0.0_f32; (2 * 8192 + 2) * 2];
    let mut out = vec![0_i32; 16_384 * 2];
    let one = RateRatio::ONE;
    let mut pos = 0u64;
    let mut ran_split = false;

    assert_no_alloc("varispeed driver steps", || {
        proc.poll_updates(SinkChoice::Dsp, 48_000, one, false);
        if let Some(port) = proc.varispeed(SinkChoice::Dsp, one, 48_000, 2) {
            drv.start_priming(Timing::new(48_000, 8195, 1024), port, &slot);
            drv.finish_priming();
        }
        for b in 0..160u64 {
            match b {
                30 => {
                    let _ = cmd_tx.push(RtDspCmd::SetDspEnabled(false));
                }
                60 => {
                    let _ = cmd_tx.push(RtDspCmd::SetDspEnabled(true));
                }
                100 => {
                    let _ = vs_tx.push(VarispeedRtCmd::Disable);
                }
                _ => {}
            }
            let n = if b % 4 == 0 { 8194 } else { 1024 };
            proc.poll_updates(SinkChoice::Dsp, 48_000, one, true);
            delay.dac_read(graph.now, 2048, true);
            delay.clear_pending();
            delay.set_latency(proc.latency_out_frames(SinkChoice::Dsp));
            let port = proc.varispeed(SinkChoice::Dsp, one, 48_000, 2);
            vsl::handover(
                &mut drv, &mut graph, &ring, port, 2, 48_000, 8195, 1024, n, &delay, 1_000_000,
            );
            let ran = if drv.is_active() {
                vsl::run_period(
                    &mut drv,
                    &mut graph,
                    &mut proc,
                    PeriodBufs {
                        ring: &mut ring,
                        dsp_in: &mut dsp_in,
                        direct_in: &direct_in,
                        out: &mut out[..n * 2],
                    },
                    &slot,
                    PeriodPlan {
                        sink: SinkChoice::Dsp,
                        ratio: one,
                        graph_rate: 48_000,
                        channels: 2,
                        pos,
                        n_in: n,
                        n_out: n,
                        kind: PullKind::Play,
                        source_limit: None,
                        prime_wait_ns: None,
                        poll: true,
                        quantum: 1024,
                    },
                    &mut delay,
                )
            } else {
                None
            };
            match ran {
                Some(run) => ran_split |= run.calls > 1,
                None => {
                    let have = (ring.slots() / 2).min(n);
                    let pull = Pull {
                        take: have,
                        pad: n - have,
                        underfeed: false,
                    };
                    let len = vsl::take(&mut ring, &mut dsp_in, pull, 2);
                    proc.process_block(
                        SinkChoice::Dsp,
                        &dsp_in[..len],
                        &direct_in[..len],
                        &mut out[..n * 2],
                        2,
                        one,
                        48_000,
                        pos,
                    );
                    for _ in 0..(n as u64).div_ceil(1024) {
                        graph.trigger(48_000, 1024, 0, 1.0);
                    }
                }
            }
            delay.wrote(n, n);
            pos += n as u64;
            graph.now += n as u64 * 1_000_000_000 / 48_000;
            while recycle_rx.pop().is_ok() {}
        }
    });
    assert!(ran_split);
    let applied = proc.varispeed_applied().snapshot();
    assert!(!applied.enabled, "{applied:?}");
    assert!(applied.retired >= 2, "{applied:?}");
    assert_eq!(applied.refused_plans, 0);
    while vs_recycle_rx.pop().is_ok() {}
}
