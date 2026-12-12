use super::{assert_no_alloc, make_eq_chain};
use audivane_dsp_core::chain::{Chain, ChainSpec};
use audivane_dsp_daemon::engine::processor::{ActiveChain, DaemonProcessor, MeterBank, RtDspCmd};
use audivane_io_core::driver::EngineAudioProcessor;
use audivane_protocol::ipc::SinkChoice;
use audivane_protocol::{ChainConfig, RateRatio};
use std::sync::Arc;
use std::sync::atomic::AtomicU8;

/// The tee rings, the alignment delay and its fades, the master's map and
/// published position, the command log, and the follower's reads of all three,
/// around the varispeed stage, through Direct, a reset and a follower leaving.
#[test]
fn rt_tee_position_log_and_alignment_never_allocate() {
    use audivane_dsp_core::time::varispeed::{Varispeed, VarispeedSpec};
    use audivane_dsp_daemon::engine::tee::TeeHost;
    use audivane_dsp_daemon::engine::varispeed::VarispeedRtCmd;
    use audivane_protocol::ipc::EngineConfig;

    let (_cmd_tx, cmd_rx) = rtrb::RingBuffer::new(16);
    let (_swap_tx, swap_rx) = rtrb::RingBuffer::new(8);
    let (recycle_tx, _recycle_rx) = rtrb::RingBuffer::new(8);
    let (mut vs_tx, vs_rx) = rtrb::RingBuffer::new(8);
    let (vs_recycle_tx, _vs_recycle_rx) = rtrb::RingBuffer::<Box<Varispeed>>::new(4);
    let (mut host, tee_rt) = TeeHost::pair(2);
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
    .with_varispeed(vs_rx, vs_recycle_tx, 2)
    .with_tee(tee_rt);
    let cfg = EngineConfig::default();
    host.add_follower("hw:CARD=A,DEV=0", &cfg).unwrap();
    host.add_follower("hw:CARD=B,DEV=0", &cfg).unwrap();
    let mut readers: Vec<_> = ["hw:CARD=A,DEV=0", "hw:CARD=B,DEV=0"]
        .iter()
        .map(|d| host.slots_mut().get_mut(d).unwrap().reader.take().unwrap())
        .collect();
    let shared = host.shared().clone();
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
    let input: Vec<f32> = (0..2 * (2 * 8192 + 4))
        .map(|i| (0.3 * (i as f64 * 0.01).sin()) as f32)
        .collect();
    let mut out = vec![0_i32; 2 * 8192];
    let (mut a, mut b) = (vec![0.0f64; 8192], vec![0.0f64; 8192]);
    let one = RateRatio::ONE;
    let mut pos = 0u64;
    let mut entry = 0u64;
    let mut run = |proc: &mut DaemonProcessor,
                   host: &mut TeeHost,
                   readers: &mut [audivane_dsp_daemon::engine::tee::TeeReader],
                   blocks: std::ops::Range<u64>| {
        for k in blocks {
            let sink = if (60..66).contains(&k) {
                SinkChoice::Direct
            } else {
                SinkChoice::Dsp
            };
            if k % 40 == 10 {
                let _ = host.set_alignment_ms([12.0, 0.0, 30.0, 45.0][(k / 40) as usize % 4]);
            }
            if k == 120 {
                proc.reset_dsp_state();
            }
            if k == 90 {
                proc.stream_prepared();
            }
            proc.poll_updates(sink, 48_000, one, true);
            let n = [256usize, 1024, 64, 2048, 1, 511][k as usize % 6];
            let mut len = n * 2;
            if let Some(port) = proc.varispeed(sink, one, 48_000, 2) {
                let n_src = port.plan(n);
                port.set_fill(n_src, false);
                port.set_speed_limit(if k > 150 { 1.3 } else { 2.0 });
                // Up, then below unity (the alignment cap follows it down,
                // and back up once settled).
                let speed = match k {
                    0..=30 => 1.0,
                    96..=130 => 0.6,
                    _ => 1.7,
                };
                port.set_speed(speed, 40.0);
                port.pulled();
                len = n_src * 2;
            }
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
            pos += n as u64;
            proc.dac_read(512, k * 1_000_000);
            let _ = proc.latency_out_frames(sink);
            // The followers' side.
            for r in readers.iter_mut() {
                while r.read(&mut [&mut a[..], &mut b[..]]).is_some() {}
            }
            std::hint::black_box(shared.position.read());
            std::hint::black_box(shared.state.read());
            std::hint::black_box(proc.alignment_frames(sink));
            while let audivane_dsp_daemon::engine::tee::LogRead::Entry(_) = shared.log.get(entry) {
                entry += 1;
            }
        }
    };
    assert_no_alloc("tee, alignment, position and log", || {
        run(&mut proc, &mut host, &mut readers, 0..140);
    });
    // A follower leaves (the slot map is the control side's), then the
    // last: the delay fades out and retires.
    host.remove_follower("hw:CARD=A,DEV=0").unwrap();
    assert_no_alloc("one follower left", || {
        run(&mut proc, &mut host, &mut readers[1..], 140..200);
    });
    host.remove_follower("hw:CARD=B,DEV=0").unwrap();
    assert_no_alloc("no follower", || {
        run(&mut proc, &mut host, &mut readers[..0], 200..240);
    });
    assert!(entry > 3, "{entry} log entries");
    // The second follower's ring and the delay line (the first ring went
    // with the second removal's own reap).
    assert_eq!(host.reap(), 2);
}

#[test]
fn rt_tee_saturation_replacement_and_retirement_never_allocate_or_free() {
    use audivane_dsp_daemon::engine::tee::{TeeChunk, TeeHost};
    use audivane_protocol::ipc::EngineConfig;

    let (mut host, mut rt) = TeeHost::pair(1);
    let cfg = EngineConfig::default();
    let add = |host: &mut TeeHost, id: usize| {
        let name = format!("hw:CARD=USB,DEV={id}");
        host.add_follower(&name, &cfg).unwrap();
        host.slots_mut()
            .get_mut(&name)
            .unwrap()
            .reader
            .take()
            .unwrap()
    };
    let remove = |host: &mut TeeHost, id: usize| {
        host.remove_follower(&format!("hw:CARD=USB,DEV={id}"))
            .unwrap();
    };
    // Direct calls exceed the FIFO before the first poll. Replace both a
    // submitted writer and an unsent one while there is no room.
    let mut readers: Vec<_> = (0..20).map(|i| add(&mut host, i)).collect();
    remove(&mut host, 1);
    let old = std::mem::replace(&mut readers[1], add(&mut host, 1));
    remove(&mut host, 19);
    let cancelled = std::mem::replace(&mut readers[19], add(&mut host, 19));
    host.set_alignment_ms(10.0).unwrap();
    assert_no_alloc("fill tee recycle queue", || rt.poll_cmds(48_000));
    // Publish the coalesced set without draining the full return queue.
    host.set_comp_frames(48).unwrap();
    assert_no_alloc("stalled tee recycling", || {
        rt.poll_cmds(48_000);
        rt.write(72, &[0.25], 1);
    });
    assert!(host.has_pending_commands());
    assert_eq!(old.available(), 1);
    assert_eq!(readers[1].available(), 0);
    assert_eq!(host.reap(), 16);
    assert_no_alloc("transfer survivors and retire previous storage", || {
        rt.poll_cmds(48_000);
        rt.write(73, &[-0.5], 1);
        let mut line = rt.take_delay().unwrap();
        line.process(&[0.25; 1024], 1, true);
        rt.put_delay(Some(line));
    });
    assert_eq!(rt.delay_frames(), 528);
    assert_eq!(old.available(), 1);
    assert_eq!(cancelled.available(), 0);
    for (i, reader) in readers.iter_mut().enumerate() {
        let mut block = [0.0; 2];
        let chunk = reader.read(&mut [&mut block]).unwrap();
        if i < 16 && i != 1 {
            assert_eq!(
                chunk,
                TeeChunk {
                    index: 72,
                    frames: 2,
                    gap: false
                }
            );
            assert_eq!(block, [0.25, -0.5]);
        } else {
            assert_eq!(
                chunk,
                TeeChunk {
                    index: 73,
                    frames: 1,
                    gap: false
                }
            );
            assert_eq!(block[0], -0.5);
        }
    }

    for i in 0..20 {
        remove(&mut host, i);
    }
    assert_no_alloc("bulk removals", || rt.poll_cmds(48_000));
    host.reap();
    let line = assert_no_alloc("fade the final delay", || {
        rt.poll_cmds(48_000);
        let mut line = rt.take_delay().unwrap();
        line.process(&[0.0; 64], 1, true);
        let address = std::ptr::from_ref(line.as_ref());
        rt.put_delay(Some(line));
        address
    });
    assert!(!rt.is_active() && rt.delay_fading());
    let _reader = add(&mut host, 1);
    assert_no_alloc("reuse fading delay", || {
        rt.poll_cmds(48_000);
        let delay = rt.take_delay().unwrap();
        assert_eq!(std::ptr::from_ref(delay.as_ref()), line);
        rt.put_delay(Some(delay));
    });
    assert!(rt.is_active() && rt.delay_fading());
    remove(&mut host, 1);
    assert_no_alloc("retire faded delay", || {
        rt.poll_cmds(48_000);
        let mut delay = rt.take_delay().unwrap();
        delay.process(&[0.0; 256], 1, true);
        rt.put_delay(Some(delay));
        rt.poll_cmds(48_000);
    });
    assert!(!rt.is_active() && !rt.has_delay());
    assert_eq!(host.reap(), 2);
}

/// A follower's per-period path (its reading, the loop, the log replay with the
/// master's speed changes and restarts, the stage in follower mode, its chain,
/// skips, fades, a re-prime after an xrun) never allocates, with the master
/// playing Direct for a while, its alignment changing and the follower's trim
/// and lateness changing (known steps).
#[test]
fn rt_follower_period_never_allocates() {
    use audivane_dsp_core::time::varispeed::{Varispeed, VarispeedSpec};
    use audivane_dsp_daemon::engine::follower::{
        FollowerControls, FollowerParams, FollowerPcm, FollowerRt, FollowerStatus, OfferedChain,
        PcmFault, RunExit, chain_swaps, prime_device, step_device,
    };
    use audivane_dsp_daemon::engine::tee::TeeHost;
    use audivane_dsp_daemon::engine::varispeed::VarispeedRtCmd;
    use audivane_protocol::ipc::EngineConfig;

    /// A device that plays a period per wait, on an exact clock 50 ppm
    /// fast, and underruns now and then.
    struct Fake {
        written: u64,
        played: f64,
        period: usize,
        buffer: usize,
        t_ns: i64,
        waits: u64,
        restart: bool,
        /// The errno every call fails with from here on (unplugged,
        /// suspended).
        fault: Option<i32>,
    }
    impl FollowerPcm for Fake {
        fn status(&mut self) -> Result<(i64, i64), PcmFault> {
            Ok((self.written as i64 - self.played as i64, self.t_ns))
        }
        fn avail(&mut self) -> Result<usize, PcmFault> {
            let queued = (self.written as i64 - self.played as i64).max(0) as usize;
            Ok(self.buffer.saturating_sub(queued))
        }
        fn write(&mut self, samples: &[i32]) -> Result<usize, PcmFault> {
            let n = (samples.len() / 2).min(self.avail()?);
            self.written += n as u64;
            Ok(n)
        }
        fn start(&mut self) -> Result<(), PcmFault> {
            self.restart = false;
            Ok(())
        }
        fn wait(&mut self, _timeout_ms: u32) -> Result<bool, PcmFault> {
            if let Some(e) = self.fault {
                return Err(PcmFault::Lost(e));
            }
            self.waits += 1;
            self.played += self.period as f64 * (1.0 + 50e-6);
            self.t_ns += (self.period as f64 / 48_000.0 * 1e9) as i64;
            if self.waits % 400 == 399 {
                self.restart = true;
                self.played = self.written as f64;
            }
            Ok(true)
        }
        fn needs_restart(&self) -> bool {
            self.restart
        }
    }

    let (_cmd_tx, cmd_rx) = rtrb::RingBuffer::new(16);
    let (_swap_tx, swap_rx) = rtrb::RingBuffer::new(8);
    let (recycle_tx, _recycle_rx) = rtrb::RingBuffer::new(8);
    let (mut vs_tx, vs_rx) = rtrb::RingBuffer::new(8);
    let (vs_recycle_tx, _vs_recycle_rx) = rtrb::RingBuffer::<Box<Varispeed>>::new(4);
    let (mut host, tee_rt) = TeeHost::pair(2);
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
    .with_varispeed(vs_rx, vs_recycle_tx, 2)
    .with_tee(tee_rt);
    host.add_follower("hw:CARD=A,DEV=0", &EngineConfig::default())
        .unwrap();
    let reader = host
        .slots_mut()
        .get_mut("hw:CARD=A,DEV=0")
        .unwrap()
        .reader
        .take()
        .unwrap();
    let new_stage = || {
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
    vs_tx
        .push(VarispeedRtCmd::Install(new_stage()))
        .ok()
        .unwrap();
    let input: Vec<f32> = (0..2 * (2 * 8192 + 4))
        .map(|i| (0.3 * (i as f64 * 0.01).sin()) as f32)
        .collect();
    let mut out = vec![0_i32; 2 * 1024];
    let one = RateRatio::ONE;
    let status = Arc::new(FollowerStatus::default());
    let controls = Arc::new(FollowerControls::new(1.5, -3.0));
    let p = FollowerParams {
        graph_rate: 48_000,
        channels: 2,
        device_rate: 48_000,
        period: 512,
        buffer: 1536,
        ratio: one,
    };
    let mut rt = FollowerRt::new(
        p,
        reader,
        host.shared().clone(),
        make_eq_chain(-1.0, 1, 16, false),
        Arc::clone(&status),
        Arc::clone(&controls),
    )
    .unwrap();
    // Chain swaps: an edit of the same latency (a crossfade) and one with
    // a limiter's look-ahead (a fade through silence), built here.
    let (mut swap_host, swaps) = chain_swaps();
    rt.set_swaps(Some(swaps));
    let limited = {
        let mut c = ChainConfig::default();
        c.limiter.mode = audivane_protocol::LimiterMode::Limit;
        ActiveChain::Single(Box::new(Chain::new(ChainSpec {
            config: c,
            sample_rate: 48_000,
            channels: 2,
            max_block: 1024,
            irs: None,
        })))
    };
    let mut edits = [Some(make_eq_chain(-4.0, 1, 16, false)), Some(limited)];
    let mut pcm = Fake {
        written: 0,
        played: 0.0,
        period: 512,
        buffer: 1536,
        t_ns: 1_000_000_000,
        waits: 0,
        restart: false,
        fault: None,
    };
    let mut pos = 0u64;
    let mut m_written = 0u64;
    let mut cuts = 0u64;
    // The master's first blocks, outside the check (the tee's commands).
    let mut master_block = |proc: &mut DaemonProcessor, k: u64, t_ns: i64| {
        let sink = if (300..340).contains(&k) {
            SinkChoice::Direct
        } else {
            SinkChoice::Dsp
        };
        proc.poll_updates(sink, 48_000, one, true);
        let n = 1024;
        proc.dac_read(1024, t_ns as u64);
        // The calls end where the stage asks (a scheduled command).
        let mut off = 0;
        while off < n {
            let mut m = n - off;
            let mut len = m * 2;
            if let Some(port) = proc.varispeed(sink, one, 48_000, 2) {
                let due = port.frames_until_stop();
                cuts += u64::from(due.is_some());
                m = due.map_or(m, |u| m.min(u.max(1)));
                let n_src = port.plan(m);
                port.set_fill(n_src, false);
                if off + m >= n {
                    port.set_speed_limit(1.996);
                    let speed = match k {
                        0..=150 => 1.0,
                        151..=450 => 1.4,
                        _ => 0.8,
                    };
                    port.set_speed(speed, 100.0);
                    let _ = port.peak_until_settled();
                    port.pulled();
                }
                len = n_src * 2;
            }
            proc.process_block(
                sink,
                &input[..len],
                &input[..len],
                &mut out[..m * 2],
                2,
                one,
                48_000,
                pos,
            );
            pos += m as u64;
            off += m;
        }
        m_written += n as u64;
    };
    // The master holds speed commands back for the follower (logged
    // ahead, applied at a cut call).
    host.set_command_lead_ms(20.0);
    for k in 0..4 {
        master_block(&mut proc, k, pcm.t_ns);
    }
    prime_device(&mut pcm, &mut rt).unwrap();
    let mut k = 4u64;
    assert_no_alloc("follower periods", || {
        for i in 0..1400u64 {
            if i % 2 == 0 {
                master_block(&mut proc, k, pcm.t_ns);
                k += 1;
            }
            if i == 500 || i == 900 {
                let _ = host.set_alignment_ms(if i == 500 { 20.0 } else { 26.0 });
            }
            // Known steps: the trim, the lateness, and the alignment's
            // above (the master's).
            if i == 700 {
                controls.retrim(-2.0);
            }
            if i == 800 {
                controls.set_lag_ms(3.0);
            }
            if i == 300 || i == 1000 {
                let c = edits[usize::from(i == 1000)].take().unwrap();
                assert!(
                    swap_host
                        .incoming
                        .push(OfferedChain::new(c, Default::default()))
                        .is_ok()
                );
            }
            assert!(step_device(&mut pcm, &mut rt, &controls).is_none());
        }
        // A fault leaves the loop as its errno: nothing formatted, nothing
        // recovered here (a suspend resumes by the reopen, demoted).
        for e in [libc::ENODEV, libc::ESTRPIPE] {
            pcm.fault = Some(e);
            assert_eq!(
                step_device(&mut pcm, &mut rt, &controls),
                Some(RunExit::Lost(e))
            );
        }
    });
    let s = status.snapshot();
    assert!(s.skips >= 1, "{s:?}");
    assert!(s.known_steps >= 3, "{s:?}");
    assert!(s.xruns >= 2, "{s:?}");
    assert!(cuts > 0, "no command was scheduled");
    assert_eq!(rt.swaps_done, 2);
    let mut retired = 0;
    while swap_host.retired.pop().is_ok() {
        retired += 1;
    }
    assert_eq!(retired, 2);
}

/// Keep pitch on the RT thread. The stretch replaces a playing varispeed stage
/// under the switch's fade and back, plays the tee (its output, at nominal
/// speed) through the alignment delay to two followers' rings, rides speed
/// commands, and goes through DSP off and on, Direct, a reset and its
/// retirement, with no allocation.
#[test]
fn rt_keep_pitch_switches_and_stretched_tee_never_allocate() {
    use audivane_dsp_core::time::tempo::{TempoSpec, TempoStretch};
    use audivane_dsp_core::time::varispeed::{Varispeed, VarispeedSpec};
    use audivane_dsp_daemon::engine::tee::TeeHost;
    use audivane_dsp_daemon::engine::varispeed::VarispeedRtCmd;
    use audivane_protocol::ipc::EngineConfig;

    let (mut cmd_tx, cmd_rx) = rtrb::RingBuffer::new(16);
    let (_swap_tx, swap_rx) = rtrb::RingBuffer::new(8);
    let (recycle_tx, _recycle_rx) = rtrb::RingBuffer::new(8);
    let (mut vs_tx, vs_rx) = rtrb::RingBuffer::new(8);
    let (vs_recycle_tx, mut vs_recycle_rx) = rtrb::RingBuffer::<Box<Varispeed>>::new(8);
    let (stretch_recycle_tx, mut stretch_recycle_rx) =
        rtrb::RingBuffer::<Box<TempoStretch>>::new(8);
    let (mut host, tee_rt) = TeeHost::pair(2);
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
    .with_varispeed(vs_rx, vs_recycle_tx, 2)
    .with_stretch_recycle(stretch_recycle_tx)
    .with_tee(tee_rt);
    let cfg = EngineConfig::default();
    host.add_follower("hw:CARD=A,DEV=0", &cfg).unwrap();
    host.add_follower("hw:CARD=B,DEV=0", &cfg).unwrap();
    host.set_alignment_ms(12.0).unwrap();
    let mut readers: Vec<_> = ["hw:CARD=A,DEV=0", "hw:CARD=B,DEV=0"]
        .iter()
        .map(|d| host.slots_mut().get_mut(d).unwrap().reader.take().unwrap())
        .collect();
    let shared = host.shared().clone();
    let core = || {
        VarispeedRtCmd::Install(Box::new(
            Varispeed::new(VarispeedSpec {
                sample_rate: 48_000,
                channels: 2,
                max_frames: 8192,
                speed: 1.0,
            })
            .unwrap(),
        ))
    };
    let stretch = || {
        VarispeedRtCmd::InstallStretch(Box::new(
            TempoStretch::new(TempoSpec {
                sample_rate: 48_000,
                channels: 2,
                max_frames: 8192,
                speed: 1.0,
            })
            .unwrap(),
        ))
    };
    // Built off the RT thread; sent at the block numbers below.
    let mut sends: Vec<(u64, VarispeedRtCmd)> = vec![
        (0, core()),
        (20, stretch()),
        (60, core()),
        (61, stretch()),
        (100, core()),
        (150, stretch()),
        (230, VarispeedRtCmd::Disable),
    ];
    sends.reverse();
    let input: Vec<f32> = (0..2 * (2 * 8192 + 4))
        .map(|i| (0.3 * (i as f64 * 0.01).sin()) as f32)
        .collect();
    let mut out = vec![0_i32; 2 * 8192];
    let (mut a, mut b) = (vec![0.0f64; 8192], vec![0.0f64; 8192]);
    let one = RateRatio::ONE;
    let mut pos = 0u64;
    let mut entry = 0u64;
    let mut stretched = 0;
    assert_no_alloc("keep pitch switches and the stretched tee", || {
        for k in 0..260u64 {
            while sends.last().is_some_and(|s| s.0 == k) {
                let (_, cmd) = sends.pop().unwrap();
                let _ = vs_tx.push(cmd);
            }
            match k {
                120 => {
                    let _ = cmd_tx.push(RtDspCmd::SetDspEnabled(false));
                }
                135 => {
                    let _ = cmd_tx.push(RtDspCmd::SetDspEnabled(true));
                }
                200 => proc.reset_dsp_state(),
                _ => {}
            }
            let sink = if (180..186).contains(&k) {
                SinkChoice::Direct
            } else {
                SinkChoice::Dsp
            };
            proc.poll_updates(sink, 48_000, one, true);
            let n = [256usize, 1024, 64, 2048, 1, 511][k as usize % 6];
            let mut len = n * 2;
            if let Some(port) = proc.varispeed(sink, one, 48_000, 2) {
                let n = port.frames_until_stop().map_or(n, |u| n.min(u.max(1)));
                let n_src = port.plan(n);
                port.set_fill(n_src, false);
                port.set_speed(if (40..90).contains(&k) { 1.3 } else { 0.9 }, 40.0);
                port.pulled();
                len = n_src * 2;
            }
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
            pos += n as u64;
            if proc.varispeed_applied().snapshot().stretch {
                stretched += 1;
            }
            proc.dac_read(512, k * 1_000_000);
            let _ = proc.latency_out_frames(sink);
            for r in readers.iter_mut() {
                while r.read(&mut [&mut a[..], &mut b[..]]).is_some() {}
            }
            std::hint::black_box(shared.position.read());
            std::hint::black_box(shared.state.read());
            while let audivane_dsp_daemon::engine::tee::LogRead::Entry(_) = shared.log.get(entry) {
                entry += 1;
            }
        }
    });
    assert!(sends.is_empty());
    assert!(stretched > 60, "{stretched} blocks with the stretch");
    let applied = proc.varispeed_applied().snapshot();
    assert!(!applied.enabled && !applied.stretch, "{applied:?}");
    assert_eq!(applied.refused_plans, 0);
    let (mut cores, mut stretches) = (0, 0);
    while vs_recycle_rx.pop().is_ok() {
        cores += 1;
    }
    while stretch_recycle_rx.pop().is_ok() {
        stretches += 1;
    }
    assert_eq!(
        (cores, stretches),
        (3, 3),
        "every stage retired to its queue"
    );
}
