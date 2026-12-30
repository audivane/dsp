use super::{assert_no_alloc, make_eq_chain};
use audivane_dsp_daemon::engine::processor::{DaemonProcessor, MeterBank};
use audivane_io_core::driver::EngineAudioProcessor;
use audivane_protocol::RateRatio;
use audivane_protocol::ipc::SinkChoice;
use std::sync::Arc;
use std::sync::atomic::AtomicU8;

/// Measurement playback on the RT threads: the master takes the job, arms,
/// mutes the source, plays the file after its chain (`bypass`) or at its
/// input (`active`, with the keepalive again after the chain), and a
/// follower plays its part at its stage input (and around its chain for
/// `bypass`); both record their DAC readings; a stop fades out and the
/// mute lifts, and the job goes back. None of it allocates.
#[test]
fn rt_measurement_playback_never_allocates() {
    use audivane_dsp_daemon::engine::follower::{
        FollowerControls, FollowerParams, FollowerPcm, FollowerRt, FollowerStatus, PcmFault,
        prime_device, step_device,
    };
    use audivane_dsp_daemon::engine::measure::{MeasureDevice, MeasureJob, MeasureSlot};
    use audivane_dsp_daemon::engine::tee::TeeHost;
    use audivane_protocol::ipc::{EngineConfig, MeasureChain};
    use std::sync::atomic::Ordering;

    struct Fake {
        written: u64,
        played: f64,
        period: usize,
        buffer: usize,
        t_ns: i64,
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
            Ok(())
        }
        fn wait(&mut self, _timeout_ms: u32) -> Result<bool, PcmFault> {
            self.played += self.period as f64;
            self.t_ns += (self.period as f64 / 48_000.0 * 1e9) as i64;
            Ok(true)
        }
        fn needs_restart(&self) -> bool {
            false
        }
    }

    let (_cmd_tx, cmd_rx) = rtrb::RingBuffer::new(16);
    let (_swap_tx, swap_rx) = rtrb::RingBuffer::new(8);
    let (recycle_tx, _recycle_rx) = rtrb::RingBuffer::new(8);
    let (mut host, tee_rt) = TeeHost::pair(2);
    let slot = Arc::new(MeasureSlot::default());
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
    .with_tee(tee_rt)
    .with_measure(Arc::clone(&slot), 2);
    host.add_follower("hw:CARD=A,DEV=0", &EngineConfig::default())
        .unwrap();
    host.set_alignment_ms(60.0).unwrap();
    let reader = host
        .slots_mut()
        .get_mut("hw:CARD=A,DEV=0")
        .unwrap()
        .reader
        .take()
        .unwrap();
    let status = Arc::new(FollowerStatus::default());
    let controls = Arc::new(FollowerControls::new(0.0, -3.0));
    let p = FollowerParams {
        graph_rate: 48_000,
        channels: 2,
        device_rate: 48_000,
        period: 512,
        buffer: 1536,
        ratio: RateRatio::ONE,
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
    let mut pcm = Fake {
        written: 0,
        played: 0.0,
        period: 512,
        buffer: 1536,
        t_ns: 1_000_000_000,
    };
    let input: Vec<f32> = (0..2 * 1024)
        .map(|i| (0.3 * (i as f64 * 0.01).sin()) as f32)
        .collect();
    let mut out = vec![0_i32; 2 * 1024];
    let mut pos = 0u64;
    let mut master_block = |proc: &mut DaemonProcessor, t_ns: i64| {
        proc.poll_updates(SinkChoice::Dsp, 48_000, RateRatio::ONE, true);
        proc.dac_read(1024, t_ns as u64);
        proc.process_block(
            SinkChoice::Dsp,
            &input,
            &input,
            &mut out,
            2,
            RateRatio::ONE,
            48_000,
            pos,
        );
        pos += 1024;
    };
    for _ in 0..4 {
        master_block(&mut proc, pcm.t_ns);
    }
    prime_device(&mut pcm, &mut rt).unwrap();
    // Match the daemon's readiness gate. An unlocked follower would
    // fault before the over-level file reaches the output guard.
    for i in 0..1000 {
        if i % 2 == 0 {
            if status.snapshot().audible {
                break;
            }
            master_block(&mut proc, pcm.t_ns);
        }
        assert!(step_device(&mut pcm, &mut rt, &controls).is_none());
    }
    assert!(status.snapshot().audible);
    let job = |chain, ceiling| {
        let job = MeasureJob::new(
            chain,
            true,
            1e-5,
            4_800,
            48_000,
            vec![
                MeasureDevice::new(None, 48_000, 48_000, vec![(1, vec![0.25; 9_600])], 4_800)
                    .with_readings(4096),
                MeasureDevice::new(
                    Some("hw:CARD=A,DEV=0".into()),
                    48_000,
                    48_000,
                    vec![(0, vec![0.25; 9_600])],
                    4_800,
                )
                .with_readings(4096),
            ],
        );
        Arc::new(match ceiling {
            Some(db) => job.with_ceiling_dbfs(db),
            None => job,
        })
    };
    let jobs = [
        job(MeasureChain::Bypass, None),
        job(MeasureChain::Active, None),
        job(MeasureChain::Active, Some(-24.0)),
    ];
    for (n, j) in jobs.iter().enumerate() {
        // The control side's posts (they box the job) stay outside.
        controls.measure_slot().post(Some((Arc::clone(j), 1)));
        slot.post(Some((Arc::clone(j), 0)));
        assert_no_alloc("a measurement", || {
            for i in 0..120u64 {
                if i % 2 == 0 {
                    master_block(&mut proc, pcm.t_ns);
                }
                if n == 1 && i == 40 {
                    j.cancel.store(true, Ordering::Release);
                }
                if i == 90 {
                    // Every device drained by now.
                    assert!(j.devices.iter().all(|d| d.done.load(Ordering::Acquire)));
                    j.release.store(true, Ordering::Release);
                }
                assert!(step_device(&mut pcm, &mut rt, &controls).is_none());
            }
        });
        slot.post(None);
        controls.measure_slot().post(None);
        assert_no_alloc("taking a measurement back", || {
            for i in 0..4u64 {
                if i % 2 == 0 {
                    master_block(&mut proc, pcm.t_ns);
                }
                assert!(step_device(&mut pcm, &mut rt, &controls).is_none());
            }
        });
        slot.reclaim();
        controls.measure_slot().reclaim();
        assert!(j.s0().is_some(), "armed");
        if n == 2 {
            assert_eq!(
                j.any_fault(),
                audivane_dsp_daemon::engine::measure::MeasureFault::OverCeiling
            );
        }
        // The master's DAC readings were taken (into the buffer built on
        // the control side).
        assert!(!j.devices[0].readings.snapshot().is_empty());
        assert!(j.devices[0].done.load(Ordering::Acquire));
        assert!(j.released.load(Ordering::Acquire));
        assert_eq!(Arc::strong_count(j), 1, "the threads let go of the job");
    }

    let job = Arc::new(MeasureJob::new(
        MeasureChain::Active,
        true,
        1e-5,
        4_800,
        48_000,
        vec![MeasureDevice::new(
            None,
            48_000,
            48_000,
            vec![(1, vec![0.25; 48_000])],
            4_800,
        )],
    ));
    slot.post(Some((Arc::clone(&job), 0)));
    assert_no_alloc("restarting a measurement output", || {
        for i in 0..8 {
            master_block(&mut proc, pcm.t_ns + i * 21_333_333);
        }
        let device = &job.devices[0];
        assert!(device.pos.load(Ordering::Acquire) > 0 && !device.finished(false));
        proc.stream_prepared();
        assert!(device.finished(false));
    });
    slot.post(None);
    proc.poll_updates(SinkChoice::Dsp, 48_000, RateRatio::ONE, true);
    slot.reclaim();
    assert_eq!(Arc::strong_count(&job), 1);
}
