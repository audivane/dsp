//! Measurement playback through the real master processor (a neutral
//! chain at x1 unless said, the DSP sink): where the file lands, the mute of
//! the other streams, the keepalive, the crossfades, the ceiling, the
//! drain, a stop and a fault.

use super::*;
use crate::engine::processor::{ActiveChain, DaemonProcessor, MeterBank};
use audivane_dsp_core::chain::{Chain, ChainSpec};
use audivane_io_core::driver::EngineAudioProcessor;
use audivane_protocol::ChainConfig;
use audivane_protocol::RateRatio;
use audivane_protocol::ipc::{
    EngineConfig, FollowerConfig, MeasureChain, OutputChannels, SinkChoice,
};
use std::f64::consts::PI;
use std::sync::Arc;
use std::sync::atomic::AtomicU8;
use std::sync::atomic::Ordering;

const CH: usize = 2;
const RATE: u32 = 48_000;
const BLOCK: usize = 512;
/// The simulated device queue the DAC readings report, frames.
const QUEUE: i64 = 1024;
const MASTER: &str = "hw:CARD=USB,DEV=0";
const FOLLOWER: &str = "hw:CARD=USB_1,DEV=0";

struct Proc {
    p: DaemonProcessor,
    ratio: RateRatio,
    source_gain: f32,
    slot: Arc<MeasureSlot>,
    /// The source position (and the processor's `in_pos`).
    src: u64,
    /// Every output frame (interleaved).
    out: Vec<i32>,
    /// The queue the DAC readings report (a step in it moves the DAC's
    /// position).
    queue: i64,
    output_device: &'static str,
    output_pair: OutputChannels,
    _keep: (
        rtrb::Producer<crate::engine::processor::RtDspCmd>,
        rtrb::Producer<crate::engine::processor::PendingSwap>,
        rtrb::Consumer<ActiveChain>,
    ),
}

/// The source: a 24-bit-exact tone on both channels, so a mute shows.
fn source(i: u64) -> f32 {
    let v = (0.25 * (2.0 * PI * 1000.0 * i as f64 / f64::from(RATE)).sin() * 8_388_608.0).round();
    (v / 8_388_608.0) as f32
}

impl Proc {
    fn new() -> Self {
        Self::with_chain(ChainConfig::neutral())
    }

    fn with_chain(config: ChainConfig) -> Self {
        Self::with_active(ActiveChain::Single(Box::new(chain(config))))
    }

    fn with_active(chain: ActiveChain) -> Self {
        Self::build(chain, None)
    }

    fn build(chain: ActiveChain, stems: Option<crate::engine::stems::StemsSlot>) -> Self {
        let (cmd_tx, cmd_rx) = rtrb::RingBuffer::new(8);
        let (swap_tx, swap_rx) = rtrb::RingBuffer::new(8);
        let (recycle_tx, recycle_rx) = rtrb::RingBuffer::new(8);
        let slot = Arc::new(MeasureSlot::default());
        let ratio = chain.ratio();
        let p = DaemonProcessor::new(
            chain,
            true,
            CH,
            BLOCK,
            16,
            RATE,
            Arc::new(AtomicU8::new(0)),
            MeterBank::new(CH),
            cmd_rx,
            swap_rx,
            recycle_tx,
        )
        .with_measure(Arc::clone(&slot), CH);
        let p = match stems {
            Some(s) => p.with_stems(s),
            None => p,
        };
        Self {
            p,
            ratio,
            source_gain: 1.0,
            slot,
            src: 0,
            out: Vec::new(),
            queue: QUEUE,
            output_device: MASTER,
            output_pair: OutputChannels::DEFAULT,
            _keep: (cmd_tx, swap_tx, recycle_rx),
        }
    }

    fn block_on(&mut self, sink: SinkChoice) {
        self.p.poll_updates(sink, RATE, self.ratio, true);
        self.p
            .note_output_route(self.output_device, self.output_pair);
        let input: Vec<f32> = (0..BLOCK as u64)
            .flat_map(|i| {
                let x = source(self.src + i) * self.source_gain;
                [x, x]
            })
            .collect();
        let mut out = vec![0i32; self.ratio.frames_out(self.src, BLOCK) * CH];
        self.p.process_block(
            sink, &input, &input, &mut out, CH, self.ratio, RATE, self.src,
        );
        self.src += BLOCK as u64;
        self.out.extend_from_slice(&out);
        // The DAC reads after each period, `queue` frames behind.
        self.p
            .dac_read(self.queue, self.src * 1_000_000_000 / u64::from(RATE));
    }

    fn blocks(&mut self, n: usize) {
        for _ in 0..n {
            self.block_on(SinkChoice::Dsp);
        }
    }

    fn frame(&self, f: usize, c: usize) -> i32 {
        self.out[f * CH + c]
    }
}

fn chain(config: ChainConfig) -> Chain {
    Chain::new(ChainSpec {
        config,
        sample_rate: RATE,
        channels: CH,
        max_block: BLOCK,
        irs: None,
    })
}

/// A file of 24-bit-exact values (a ramp of odd steps, never zero).
fn file(n: usize) -> Vec<f64> {
    (0..n)
        .map(|i| (((i * 7919) % 4_000_001) as f64 - 2_000_000.0 + 0.5).round() / 8_388_608.0)
        .collect()
}

fn post(
    p: &Proc,
    chain: MeasureChain,
    keepalive: f64,
    lead: u64,
    samples: Vec<f64>,
) -> Arc<MeasureJob> {
    post_with(p, chain, true, keepalive, lead, samples)
}

fn post_with(
    p: &Proc,
    chain: MeasureChain,
    mute_others: bool,
    keepalive: f64,
    lead: u64,
    samples: Vec<f64>,
) -> Arc<MeasureJob> {
    let job = Arc::new(MeasureJob::new(
        chain,
        mute_others,
        keepalive,
        lead,
        RATE,
        vec![MeasureDevice::new(None, RATE, RATE, vec![(1, samples)], lead).with_readings(4096)],
    ));
    p.slot.post(Some((Arc::clone(&job), 0)));
    job
}

/// The crossfade, frames at the test rate.
fn xfade() -> usize {
    (XFADE_MS * 1e-3 * f64::from(RATE)) as usize
}

fn to_i32(x: f64) -> i32 {
    (x * 2_147_483_648.0).round() as i32
}

/// The file reaches only its routed channel, sample for sample (bypass at
/// unity volume), after exactly the lead-in; the other channel is muted
/// while it plays and comes back after the release.
#[test]
fn bypass_plays_the_file_exactly_on_the_routed_channel_only() {
    let mut p = Proc::new();
    p.blocks(4);
    let lead = 4_800u64;
    let f = file(20_000);
    let job = post(&p, MeasureChain::Bypass, 0.0, lead, f.clone());
    let arm_block = p.src as usize;
    p.blocks(60);
    let d = &job.devices[0];
    assert!(d.done.load(Ordering::Acquire));
    let s0 = job.s0().unwrap();
    assert_eq!(s0, arm_block as u64 + lead);
    let start = d.start_frame().unwrap() as usize;
    assert_eq!(start, arm_block + lead as usize);
    for (k, v) in f.iter().enumerate() {
        assert_eq!(p.frame(start + k, 1), to_i32(*v), "file frame {k}");
    }
    // The lead-in (no keepalive): silence on the routed channel, after
    // the crossfade from the (muting) source.
    for fr in arm_block + xfade()..start {
        assert_eq!(p.frame(fr, 1), 0, "lead-in frame {fr}");
    }
    // Drained: the queue played past the crossfade after the file.
    assert!(d.last_frame().unwrap() as usize >= start + f.len() + xfade() - 1);
    assert!(
        !job.released.load(Ordering::Acquire),
        "the mute waits for the release"
    );
    // The other channel: muted after the 10 ms ramp, for the whole file.
    let ramp = (MUTE_RAMP_MS * 1e-3 * f64::from(RATE)) as usize;
    for fr in arm_block + ramp + 1..start + f.len() {
        assert_eq!(p.frame(fr, 0), 0, "muted frame {fr}");
    }
    // Released: the source comes back (ramped), the job reports it.
    job.release.store(true, Ordering::Release);
    let before = p.out.len() / CH;
    p.blocks(4);
    assert!(job.released.load(Ordering::Acquire));
    let after = before + ramp + BLOCK;
    for fr in after..p.out.len() / CH {
        assert_eq!(
            p.frame(fr, 0),
            to_i32(f64::from(source(fr as u64))),
            "frame {fr}"
        );
        assert_eq!(
            p.frame(fr, 1),
            to_i32(f64::from(source(fr as u64))),
            "frame {fr}"
        );
    }
    // Taken back: the processor hands its box back, the control side
    // frees it.
    p.slot.post(None);
    p.blocks(1);
    assert_eq!(
        Arc::strong_count(&job),
        2,
        "never freed on the audio thread"
    );
    p.slot.reclaim();
    assert_eq!(Arc::strong_count(&job), 1);
}

/// A stop fades the file out; the device drains; the mute lifts on the
/// release.
#[test]
fn a_stop_fades_out_and_drains() {
    let mut p = Proc::new();
    p.blocks(2);
    let job = post(&p, MeasureChain::Bypass, 0.0, 2_400, vec![0.5; 96_000]);
    p.blocks(20);
    assert!(!job.devices[0].done.load(Ordering::Acquire));
    let at = p.out.len() / CH;
    assert_eq!(p.frame(at - 1, 1), to_i32(0.5));
    assert_eq!(p.frame(at - 1, 0), 0);
    job.cancel.store(true, Ordering::Release);
    p.blocks(2);
    let d = &job.devices[0];
    assert!(d.fed.load(Ordering::Acquire));
    assert!(!d.done.load(Ordering::Acquire), "still in the queue");
    p.blocks(2);
    assert!(d.done.load(Ordering::Acquire));
    // The file faded over 5 ms (no step), then the muted source.
    let fade = (STOP_FADE_MS * 1e-3 * f64::from(RATE)) as usize;
    let x: Vec<i32> = (at..at + fade + 2).map(|fr| p.frame(fr, 1)).collect();
    assert!(x.windows(2).all(|w| w[1] <= w[0]), "fades down");
    assert_eq!(*x.last().unwrap(), 0);
    let end = p.out.len() / CH - 1;
    assert_eq!(p.frame(end, 0), 0, "muted until the release");
    job.release.store(true, Ordering::Release);
    p.blocks(4);
    assert!(job.released.load(Ordering::Acquire));
    let end = p.out.len() / CH - 1;
    assert_eq!(p.frame(end, 0), to_i32(f64::from(source(end as u64))));
}

/// `active` with a +12 dB preamp and no limiter: a -6 dBFS file would
/// reach +6 dBFS; the output stays at the ceiling, and counts it.
#[test]
fn active_without_a_limiter_stays_under_the_ceiling() {
    let mut cfg = ChainConfig::neutral();
    cfg.eq = Some(audivane_protocol::EqProfile {
        preamp_db: 12.0,
        ..Default::default()
    });
    let mut p = Proc::with_chain(cfg);
    p.blocks(2);
    let f = vec![0.5; 9_600];
    let job = post(&p, MeasureChain::Active, 1e-5, 2_400, f);
    p.blocks(40);
    let ceiling = (CEILING * 2_147_483_648.0) as i32;
    let start = job.devices[0].start_frame().unwrap() as usize;
    let peak = (start..start + 9_600)
        .flat_map(|fr| [p.frame(fr, 0).abs(), p.frame(fr, 1).abs()])
        .max()
        .unwrap();
    assert_eq!(peak, ceiling);
    assert!(job.devices[0].clamped.load(Ordering::Relaxed) >= 9_600);
    assert!(job.devices[0].done.load(Ordering::Acquire));
}

/// `bypass` with the music on (no mute) through a +12 dB preamp and no
/// limiter: while the measurement runs, the master's whole output stays
/// at the ceiling, the unrouted channel included.
#[test]
fn bypass_clamps_the_whole_output_while_it_runs() {
    let mut cfg = ChainConfig::neutral();
    cfg.eq = Some(audivane_protocol::EqProfile {
        preamp_db: 12.0,
        ..Default::default()
    });
    let mut p = Proc::with_chain(cfg);
    p.blocks(2);
    let job = post_with(
        &p,
        MeasureChain::Bypass,
        false,
        0.0,
        2_400,
        vec![0.25; 4_800],
    );
    let arm = p.src as usize;
    p.blocks(20);
    let d = &job.devices[0];
    assert!(d.done.load(Ordering::Acquire));
    let ceiling = (CEILING * 2_147_483_648.0) as i32;
    let last = d.last_frame().unwrap() as usize;
    let peak = (arm..last).map(|fr| p.frame(fr, 0).abs()).max().unwrap();
    assert_eq!(peak, ceiling, "the music on channel 0 (0.25 at +12 dB)");
    assert!(d.clamped.load(Ordering::Relaxed) > 0);
}

#[test]
fn calibration_change_between_post_and_arm_refuses_playback() {
    use std::sync::atomic::AtomicBool;

    let mut p = Proc::new();
    p.blocks(2);
    let revision = Arc::new(Revision::default());
    let job = Arc::new(MeasureJob::new(
        MeasureChain::Active,
        true,
        0.0,
        2_400,
        RATE,
        vec![MeasureDevice::new(
            None,
            RATE,
            RATE,
            vec![(1, vec![0.5; 9_600])],
            2_400,
        )],
    ));
    job.arm_guard
        .set(ArmGuard {
            epoch: revision.epoch(),
            revision: Arc::clone(&revision),
            pending_main_swap: Arc::new(AtomicBool::new(false)),
            calibration: true,
        })
        .unwrap();
    p.slot.post(Some((Arc::clone(&job), 0)));
    let before = revision.begin();
    p.blocks(2);
    assert!(job.s0().is_none());
    revision.end(before, Some(RevisionChange::Gain));
    p.blocks(4);
    assert_eq!(job.any_fault(), MeasureFault::Precondition);
    assert!(job.s0().is_none());
    assert!(!job.devices[0].started.load(Ordering::Acquire));
}

#[test]
fn output_pair_edit_between_post_and_arm_refuses_playback() {
    let mut p = Proc::new();
    let revision = Revision::default();
    let job = output_guarded_job(None);
    revision.track_output_pairs(Some(&job));
    p.slot.post(Some((Arc::clone(&job), 0)));

    let cfg = EngineConfig {
        device: MASTER.into(),
        output_channels: Some(OutputChannels([2, 3])),
        ..EngineConfig::default()
    };
    let edit = revision.begin_output_pair_edit(&cfg).unwrap();
    p.blocks(1);
    assert!(job.s0().is_none());
    edit.accept();
    p.blocks(1);
    assert_eq!(job.any_fault(), MeasureFault::OutputPair);
    assert!(job.s0().is_none());
    assert!(!job.devices[0].started.load(Ordering::Acquire));
}

#[test]
fn routing_edit_between_check_and_claim_blocks_the_arm_cas() {
    let revision = Revision::default();
    let job = output_guarded_job(None);
    revision.track_output_pairs(Some(&job));
    let cfg = EngineConfig {
        device: MASTER.into(),
        output_channels: Some(OutputChannels([1, 0])),
        ..EngineConfig::default()
    };

    // The master's earlier read passed. The control side publishes its
    // route edit before the master reaches the arm CAS.
    assert_eq!(job.accepted_output_pairs(), OutputPairState::Matching);
    let edit = revision.begin_output_pair_edit(&cfg).unwrap();
    assert!(!job.try_arm());
    edit.accept();
    assert!(!job.try_arm());
    assert!(job.disarm_unstarted());
    assert!(job.s0().is_none());
}

#[test]
fn same_pair_on_another_endpoint_cannot_arm_under_the_same_selector() {
    let mut p = Proc::new();
    let mut job = Arc::into_inner(output_guarded_job(None)).unwrap();
    job.master_device = Some("USB Audio".into());
    job.output_pairs = Some(OutputPairGuard::new(
        Some(("{endpoint-a}".into(), OutputChannels::DEFAULT)),
        Default::default(),
    ));
    let cfg = EngineConfig {
        device: "USB Audio".into(),
        ..EngineConfig::default()
    };
    assert!(
        job.output_pairs
            .as_ref()
            .unwrap()
            .check_config(&cfg, job.master_device.as_deref())
            .is_ok()
    );
    let job = Arc::new(job);
    p.slot.post(Some((Arc::clone(&job), 0)));
    p.output_device = "{endpoint-b}";
    p.blocks(1);
    assert!(job.s0().is_none());
    assert_eq!(job.any_fault(), MeasureFault::OutputPair);
}

#[test]
fn matching_pair_arms_after_an_eq_edit_and_a_reverted_pair_edit() {
    let mut p = Proc::new();
    let revision = Revision::default();
    let job = output_guarded_job(None);
    revision.track_output_pairs(Some(&job));
    p.slot.post(Some((Arc::clone(&job), 0)));

    let mut cfg = EngineConfig {
        device: MASTER.into(),
        ..EngineConfig::default()
    };
    cfg.chain.eq = Some(audivane_protocol::EqProfile {
        preamp_db: -6.0,
        ..Default::default()
    });
    assert!(revision.begin_output_pair_edit(&cfg).is_none());
    cfg.output_channels = Some(OutputChannels([2, 3]));
    revision.begin_output_pair_edit(&cfg).unwrap().accept();
    cfg.output_channels = None;
    revision.begin_output_pair_edit(&cfg).unwrap().accept();

    p.blocks(1);
    assert!(job.s0().is_some());
    assert_eq!(job.any_fault(), MeasureFault::None);
}

#[test]
fn live_master_pair_must_match_even_when_accepted_config_matches() {
    let mut p = Proc::new();
    let job = output_guarded_job(None);
    p.slot.post(Some((Arc::clone(&job), 0)));
    p.output_pair = OutputChannels([1, 0]);
    p.blocks(1);
    assert!(job.s0().is_none());
    assert_eq!(job.any_fault(), MeasureFault::OutputPair);
}

#[test]
fn follower_only_waits_for_the_live_pair_and_refuses_a_mismatch() {
    let expected = OutputChannels([2, 3]);
    for live in [expected, OutputChannels([3, 2])] {
        let mut p = Proc::new();
        let slot = Arc::new(MeasureSlot::default());
        let mut follower = FollowerMeasure::new(Arc::clone(&slot), CH, BLOCK);
        follower.output_pair = live;
        let job = output_guarded_job(Some(expected));
        p.slot.post(Some((Arc::clone(&job), NO_DEVICE)));
        slot.post(Some((Arc::clone(&job), 0)));

        p.blocks(1);
        assert!(job.s0().is_none());
        follower.poll();
        follower.check_guard(false, false);
        p.blocks(1);
        assert_eq!(job.s0().is_some(), live == expected);
        assert_eq!(
            job.any_fault(),
            if live == expected {
                MeasureFault::None
            } else {
                MeasureFault::OutputPair
            },
        );
    }
}

#[test]
fn follower_pair_edit_after_confirmation_invalidates_the_pending_arm() {
    let expected = OutputChannels([2, 3]);
    let mut cfg = EngineConfig::default();
    cfg.outputs.followers.push(FollowerConfig::new(FOLLOWER));
    cfg.outputs.followers[0].output_channels = Some(expected);
    let revision = Revision::default();
    let job = output_guarded_job(Some(expected));
    assert!(
        job.output_pairs
            .as_ref()
            .unwrap()
            .check_config(&cfg, job.master_device.as_deref())
            .is_ok()
    );
    revision.track_output_pairs(Some(&job));
    let mut parked = cfg.clone();
    parked.outputs.max_followers = 0;
    assert!(
        job.output_pairs
            .as_ref()
            .unwrap()
            .check_config(&parked, job.master_device.as_deref())
            .is_err()
    );
    cfg.outputs.followers[0].output_channels = Some(OutputChannels([3, 2]));
    revision.begin_output_pair_edit(&cfg).unwrap().accept();
    let mut p = Proc::new();
    p.slot.post(Some((Arc::clone(&job), NO_DEVICE)));
    p.blocks(1);
    assert!(job.s0().is_none());
    assert_eq!(job.any_fault(), MeasureFault::OutputPair);
}

fn output_guarded_job(follower_pair: Option<OutputChannels>) -> Arc<MeasureJob> {
    let mut job = MeasureJob::new(
        MeasureChain::Bypass,
        true,
        0.0,
        2_400,
        RATE,
        vec![MeasureDevice::new(
            follower_pair.map(|_| FOLLOWER.into()),
            RATE,
            RATE,
            vec![(0, vec![0.5; 9_600])],
            2_400,
        )],
    );
    job.master_device = Some(MASTER.into());
    job.output_pairs = Some(if let Some(pair) = follower_pair {
        OutputPairGuard::new(None, [(FOLLOWER.into(), pair)].into())
    } else {
        OutputPairGuard::new(
            Some((MASTER.into(), OutputChannels::DEFAULT)),
            Default::default(),
        )
    });
    Arc::new(job)
}

#[test]
fn capped_bypass_waits_for_eq_ringing_on_the_unrouted_channel() {
    let mut p = Proc::with_chain(ChainConfig {
        eq: Some(audivane_protocol::EqProfile {
            bands: vec![audivane_protocol::Band {
                kind: audivane_protocol::FilterType::Notch,
                freq_hz: 1000.0,
                gain_db: 0.0,
                q: 30.0,
                enabled: true,
            }],
            ..Default::default()
        }),
        ..ChainConfig::neutral()
    });
    p.blocks(16);
    let job = Arc::new(
        MeasureJob::new(
            MeasureChain::Bypass,
            true,
            1e-5,
            2400,
            RATE,
            vec![MeasureDevice::new(
                None,
                RATE,
                RATE,
                vec![(0, vec![0.005; 512])],
                2400,
            )],
        )
        .with_ceiling_dbfs(-40.0),
    );
    p.slot.post(Some((Arc::clone(&job), 0)));
    p.blocks(2);
    assert!(job.s0().is_none());
    assert!(
        p.out[p.out.len() - BLOCK * CH..]
            .as_chunks::<CH>()
            .0
            .iter()
            .any(|frame| { frame[1].unsigned_abs() > job.ceiling.unwrap() as u32 })
    );
    p.blocks(32);
    assert_eq!(job.any_fault(), MeasureFault::None);
    assert!(job.devices[0].done.load(Ordering::Acquire));
    assert_eq!(job.devices[0].clamped.load(Ordering::Relaxed), 0);
}

/// Roomcal plays a -40 dBFS burst after 1.5 s of keepalive. Music at
/// -26.7 dBFS used to trip the output guard on the first frame of the fade.
#[test]
fn capped_measurement_fades_music_before_the_full_lead_in() {
    use crate::engine::processor::VolumeTarget;
    use audivane_dsp_core::upsampling::resample::ManualConfig;
    use audivane_protocol::RateTarget;

    for (mode, up) in [(MeasureChain::Bypass, 4), (MeasureChain::Active, 1)] {
        let mut cfg = ChainConfig::neutral();
        if up > 1 {
            cfg.upsampler = ManualConfig {
                target: RateTarget::Ratio(up),
                taps: 8192,
                ..Default::default()
            }
            .into_upsampler_config()
            .unwrap();
        }
        let mut p = Proc::with_chain(cfg);
        p.source_gain = 4.0 * 10f32.powf(-23.7 / 20.0);
        p.p.volume_handle().store(VolumeTarget {
            volume_db: -3.0,
            ..VolumeTarget::default()
        });
        p.blocks(20);
        let music = p.out[p.out.len() - BLOCK * CH..]
            .iter()
            .map(|x| x.unsigned_abs())
            .max()
            .unwrap();
        assert!((20.0 * (f64::from(music) / 2_147_483_648.0).log10() + 26.7).abs() < 0.1);
        let posted = p.out.len() / CH;
        let lead = 72_000;
        let rate = RATE * up;
        let d = MeasureDevice::new(
            None,
            rate,
            rate,
            vec![(0, vec![0.00975; rate as usize])],
            lead * u64::from(up),
        );
        let job = Arc::new(
            MeasureJob::new(mode, true, 1e-5, lead, RATE, vec![d]).with_ceiling_dbfs(-40.0),
        );
        p.slot.post(Some((Arc::clone(&job), 0)));
        let d = &job.devices[0];
        p.blocks(1);
        assert!(job.s0().is_none() && !d.started.load(Ordering::Acquire));
        assert_eq!(d.pos.load(Ordering::Acquire), i64::MIN);
        p.blocks(175);
        p.p.meters().read_and_reset(0, 0.0);
        p.blocks(1);
        let meters = p.p.meters().read_and_reset(0, 0.0);
        let measured = &p.out[p.out.len() - BLOCK * up as usize * CH..];
        let peak = measured
            .iter()
            .step_by(CH)
            .map(|s| s.unsigned_abs())
            .max()
            .unwrap();
        let db = 20.0 * (f64::from(peak) / 2_147_483_648.0).log10();
        assert!(db > -48.0 && db <= -40.0);
        assert!((meters.peak_db[0] - db).abs() < 0.01);
        assert!((meters.rms_db[0] - db).abs() < 0.1);
        assert!(meters.peak_db[1] < -75.0);
        p.blocks(84);
        assert_eq!(job.any_fault(), MeasureFault::None);
        assert!(d.done.load(Ordering::Acquire));
        assert_eq!(d.clamped.load(Ordering::Relaxed), 0);
        let first = d.first_output.load(Ordering::Acquire) as usize;
        let start = d.start_frame().unwrap() as usize;
        assert!(first >= posted + BLOCK * up as usize);
        assert_eq!(start - first, d.lead as usize);
        assert_eq!(job.s0().unwrap() * u64::from(up), start as u64);
        assert!(
            p.out[first * CH..]
                .iter()
                .all(|v| v.unsigned_abs() <= job.ceiling.unwrap() as u32)
        );
        assert!(p.frame(start + 128, 0) > to_i32(0.006));
        assert!(p.frame(start + 128, 1).abs() < to_i32(0.0001));
    }
}

#[test]
fn cancel_or_changed_route_during_pre_mute_never_injects_and_restores_music() {
    for stop in [true, false] {
        let mut p = Proc::new();
        p.blocks(2);
        let job = Arc::new(
            Arc::into_inner(output_guarded_job(None))
                .unwrap()
                .with_ceiling_dbfs(-40.0),
        );
        p.slot.post(Some((Arc::clone(&job), 0)));
        p.blocks(1);
        assert!(job.s0().is_none());
        if stop {
            job.cancel.store(true, Ordering::Release);
            assert!(job.disarm_unstarted());
        } else {
            p.output_pair = OutputChannels([1, 0]);
        }
        p.blocks(5);
        assert_eq!(
            job.any_fault(),
            if stop {
                MeasureFault::None
            } else {
                MeasureFault::OutputPair
            }
        );
        assert!(job.s0().is_none());
        assert!(!job.devices[0].started.load(Ordering::Acquire));
        assert!(job.released.load(Ordering::Acquire));
        let end = p.src as usize - 1;
        assert_eq!(p.frame(end, 0), to_i32(f64::from(source(end as u64))));
    }
}

#[test]
fn an_explicit_cap_without_mute_still_faults_on_loud_music_immediately() {
    let mut p = Proc::new();
    p.blocks(2);
    let job = Arc::new(
        MeasureJob::new(
            MeasureChain::Bypass,
            false,
            1e-5,
            2400,
            RATE,
            vec![MeasureDevice::new(
                None,
                RATE,
                RATE,
                vec![(0, vec![0.005; 512])],
                2400,
            )],
        )
        .with_ceiling_dbfs(-40.0),
    );
    p.slot.post(Some((Arc::clone(&job), 0)));
    let first = p.out.len();
    p.blocks(1);
    assert_eq!(job.any_fault(), MeasureFault::OverCeiling);
    assert_eq!(job.devices[0].over_ceiling(Some(-40.0)).unwrap().at_s, 0.0);
    assert!(
        p.out[first..]
            .iter()
            .all(|v| v.unsigned_abs() <= job.ceiling.unwrap() as u32)
    );
}

#[test]
fn explicit_ceiling_fault_fades_and_drains() {
    for mode in [MeasureChain::Bypass, MeasureChain::Active] {
        let mut p = Proc::new();
        p.blocks(2);
        let job = Arc::new(
            MeasureJob::new(
                mode,
                true,
                0.0,
                2_400,
                RATE,
                vec![MeasureDevice::new(
                    None,
                    RATE,
                    RATE,
                    vec![(1, vec![0.5; 9_600])],
                    2_400,
                )],
            )
            .with_ceiling_dbfs(-12.0),
        );
        let first = p.src as usize;
        p.slot.post(Some((Arc::clone(&job), 0)));
        p.blocks(20);
        let d = &job.devices[0];
        assert_eq!(job.any_fault(), MeasureFault::OverCeiling);
        assert!(d.done.load(Ordering::Acquire));
        assert!(d.pos.load(Ordering::Acquire) < 9_600);
        assert!(d.over_ceiling(Some(-12.0)).unwrap().pre_cap_peak_dbfs > -12.0);
        let last = d.last_frame().unwrap() as usize;
        let cap = job.ceiling.unwrap() as u32;
        assert!(
            p.out[first * CH..last * CH]
                .iter()
                .all(|x| x.unsigned_abs() <= cap)
        );
    }
}

#[test]
fn an_active_run_faults_if_live_volume_pushes_the_pcm_over_the_cap() {
    use crate::engine::processor::VolumeTarget;

    let mut p = Proc::new();
    let volume = p.p.volume_handle();
    volume.store(VolumeTarget {
        volume_db: -24.0,
        ..VolumeTarget::default()
    });
    p.blocks(4);
    let job = Arc::new(
        MeasureJob::new(
            MeasureChain::Active,
            true,
            0.0,
            2_400,
            RATE,
            vec![MeasureDevice::new(
                None,
                RATE,
                RATE,
                vec![(1, vec![0.5; 48_000])],
                2_400,
            )],
        )
        .with_ceiling_dbfs(-12.0),
    );
    let first = p.src as usize;
    p.slot.post(Some((Arc::clone(&job), 0)));
    p.blocks(12);
    assert_eq!(job.any_fault(), MeasureFault::None);
    let d = &job.devices[0];
    assert!(d.pos.load(Ordering::Acquire) > 0);
    assert!(d.peak_dbfs().unwrap() < -12.0);

    volume.store(VolumeTarget::default());
    p.blocks(20);
    assert_eq!(job.any_fault(), MeasureFault::OverCeiling);
    assert!(d.done.load(Ordering::Acquire));
    assert!(d.over_ceiling(Some(-12.0)).unwrap().at_s > 0.1);
    let last = d.last_frame().unwrap() as usize;
    let cap = job.ceiling.unwrap() as u32;
    assert!(
        p.out[first * CH..last * CH]
            .iter()
            .all(|x| x.unsigned_abs() <= cap)
    );
}

#[test]
fn active_keepalive_is_included_in_the_explicit_ceiling() {
    use crate::engine::processor::VolumeTarget;

    let mut p = Proc::new();
    p.p.volume_handle().store(VolumeTarget {
        muted: true,
        ..VolumeTarget::default()
    });
    p.blocks(4);
    let job = Arc::new(
        MeasureJob::new(
            MeasureChain::Active,
            true,
            0.001,
            4_800,
            RATE,
            vec![MeasureDevice::new(
                None,
                RATE,
                RATE,
                vec![(1, vec![0.0; 9_600])],
                4_800,
            )],
        )
        .with_ceiling_dbfs(-58.0),
    );
    p.slot.post(Some((Arc::clone(&job), 0)));
    p.blocks(20);
    let d = &job.devices[0];
    assert_eq!(job.any_fault(), MeasureFault::OverCeiling);
    assert!(d.done.load(Ordering::Acquire));
    assert!(d.over_ceiling(Some(-58.0)).unwrap().at_s < 0.1);
    assert!(d.peak_dbfs().unwrap() <= -58.0);
}

#[test]
fn a_new_master_queue_never_continues_the_old_measurement() {
    for (mode, parked) in [
        (MeasureChain::Bypass, false),
        (MeasureChain::Active, false),
        (MeasureChain::Bypass, true),
        (MeasureChain::Active, true),
    ] {
        let mut cfg = ChainConfig::neutral();
        cfg.output.dither = audivane_protocol::DitherKind::None;
        if mode == MeasureChain::Active {
            cfg.eq = Some(audivane_protocol::EqProfile {
                bands: vec![audivane_protocol::Band {
                    kind: audivane_protocol::FilterType::LowPass,
                    freq_hz: 200.0,
                    gain_db: 0.0,
                    q: 0.7,
                    enabled: true,
                }],
                ..Default::default()
            });
        }
        let mut p = Proc::with_chain(cfg);
        p.blocks(2);
        let stimulus = vec![0.5; 48_000];
        let job = Arc::new(
            MeasureJob::new(
                mode,
                true,
                0.001,
                2_400,
                RATE,
                vec![MeasureDevice::new(
                    None,
                    RATE,
                    RATE,
                    vec![(1, stimulus)],
                    2_400,
                )],
            )
            .with_ceiling_dbfs(-1.0),
        );
        p.slot.post(Some((Arc::clone(&job), 0)));
        p.blocks(16);
        let d = &job.devices[0];
        assert!(d.live() && d.pos.load(Ordering::Acquire) > 0);
        if parked {
            p.p.reset_dsp_state();
            assert!(
                !d.finished(false),
                "reset alone cannot confirm that the PCM queue is gone"
            );
            p.p.output_queue_discarded();
        } else {
            p.p.stream_prepared();
        }
        assert!(d.finished(false));
        assert_eq!(job.any_fault(), MeasureFault::Interrupted);

        let silence = [0.0; BLOCK * CH];
        let mut out = [0; BLOCK * CH];
        let pos = d.pos.load(Ordering::Acquire);
        p.p.process_block(
            SinkChoice::Dsp,
            &silence,
            &silence,
            &mut out,
            CH,
            RateRatio::ONE,
            RATE,
            p.src,
        );
        assert!(
            out.iter().all(|&x| x == 0),
            "{mode:?}: old samples reached the new queue"
        );
        assert_eq!(d.pos.load(Ordering::Acquire), pos);
    }
}

#[test]
fn a_measurement_waits_for_the_required_calibration_build() {
    use crate::engine::processor::PendingSwap;
    use std::sync::atomic::AtomicBool;

    let mut p = Proc::new();
    p.blocks(2);
    let revision = Arc::new(Revision::default());
    revision.require_main_generation(1);
    let job = Arc::new(MeasureJob::new(
        MeasureChain::Active,
        true,
        0.0,
        2_400,
        RATE,
        vec![MeasureDevice::new(
            None,
            RATE,
            RATE,
            vec![(1, vec![0.1; 9_600])],
            2_400,
        )],
    ));
    job.arm_guard
        .set(ArmGuard {
            epoch: revision.epoch(),
            revision,
            pending_main_swap: Arc::new(AtomicBool::new(false)),
            calibration: true,
        })
        .unwrap();
    p.slot.post(Some((Arc::clone(&job), 0)));
    p.blocks(3);
    assert!(job.s0().is_none(), "the old chain was still playing");

    assert!(
        p._keep
            .1
            .push(PendingSwap {
                chain: ActiveChain::Single(Box::new(chain(ChainConfig::neutral()))),
                crossfade: false,
                generation: 1,
                swap_seq: 1,
            })
            .is_ok()
    );
    p.blocks(12);
    assert_eq!(p.p.active_generation(), 1);
    assert!(
        job.s0().is_some(),
        "the job armed after the replacement landed"
    );
}

#[cfg(feature = "stems")]
mod stems {
    use super::*;
    use crate::engine::stems::StemsHost;
    use audivane_protocol::ipc::{StemControl, StemName, StemsConfig, StemsLayout};
    use audivane_stems::fixtures::{TempDir, write_package};

    struct Stems {
        _dirs: (TempDir, TempDir),
        host: StemsHost,
    }

    /// A master with a stem stage (vocals muted) that has played long
    /// enough to have history at its delay. Returns it and the delay.
    fn with_stems() -> (Proc, Stems, usize) {
        let src = TempDir::new("measure-stems-src");
        write_package(src.path(), true, false, false, false);
        let root = TempDir::new("measure-stems-root");
        let m = audivane_stems::import::import_dir(src.path(), root.path(), &|_| {}).unwrap();
        let (mut host, slot) = StemsHost::pair(
            audivane_stems::catalog::Models {
                user: Some(root.path().to_path_buf()),
                bundled: None,
            },
            RATE,
        );
        let mut cfg = StemsConfig {
            enabled: true,
            model: Some(m.id),
            layout: StemsLayout::Four,
            ..StemsConfig::default()
        };
        cfg.four.insert(
            StemName::Vocals,
            StemControl {
                muted: true,
                ..StemControl::default()
            },
        );
        host.apply(&cfg, 1024, false);
        let mut p = Proc::build(
            ActiveChain::Single(Box::new(chain(ChainConfig::neutral()))),
            Some(slot),
        );
        let t0 = std::time::Instant::now();
        while p.p.alignment_frames(SinkChoice::Dsp) == 0 {
            assert!(
                t0.elapsed() < std::time::Duration::from_secs(20),
                "no stage"
            );
            host.tick();
            p.blocks(1);
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        let d = p.p.alignment_frames(SinkChoice::Dsp);
        assert_eq!(d, host.planned_delay(RATE));
        // History at the delay, and the fade in done.
        p.blocks(d / BLOCK + 4);
        let s = Stems {
            _dirs: (src, root),
            host,
        };
        (p, s, d)
    }

    /// With stems on, the file lands where it would without them and the
    /// other streams' mute applies after the stage, so neither waits for
    /// its delay; a delay change waits until the measurement ends.
    #[test]
    fn stems_delay_neither_the_file_nor_the_mute() {
        let (mut p, mut s, d) = with_stems();
        let lead = 4_800u64;
        let f = file(20_000);
        let job = post(&p, MeasureChain::Bypass, 0.0, lead, f.clone());
        let arm_block = p.src as usize;
        // The runtime guard adds a quantum while it runs: the delay holds.
        s.host.overload_for_test();
        assert!(s.host.tick(), "the step goes out");
        for _ in 0..60 {
            s.host.tick();
            p.blocks(1);
            assert_eq!(p.p.alignment_frames(SinkChoice::Dsp), d, "held");
        }
        let dev = &job.devices[0];
        assert!(dev.done.load(Ordering::Acquire));
        assert_eq!(job.s0().unwrap(), arm_block as u64 + lead);
        let start = dev.start_frame().unwrap() as usize;
        assert_eq!(start, arm_block + lead as usize);
        for (k, v) in f.iter().enumerate() {
            assert_eq!(p.frame(start + k, 1), to_i32(*v), "file frame {k}");
        }
        let ramp = (MUTE_RAMP_MS * 1e-3 * f64::from(RATE)) as usize;
        for fr in arm_block + ramp + 1..start + f.len() {
            assert_eq!(p.frame(fr, 0), 0, "muted frame {fr}");
        }
        // Released: the new delay applies.
        job.release.store(true, Ordering::Release);
        p.blocks(4);
        assert!(job.released.load(Ordering::Acquire));
        p.slot.post(None);
        for _ in 0..8 {
            s.host.tick();
            p.blocks(1);
        }
        assert_eq!(
            p.p.alignment_frames(SinkChoice::Dsp),
            s.host.planned_delay(RATE)
        );
        assert!(s.host.planned_delay(RATE) > d);
    }

    /// The other streams play on (no mute): the stage plays the source
    /// delayed by its delay, bit for bit, though a stem is muted.
    #[test]
    fn stems_play_the_delayed_source_during_a_measurement() {
        let (mut p, mut s, d) = with_stems();
        let lead = 4_800u64;
        let job = post_with(&p, MeasureChain::Bypass, false, 0.0, lead, file(20_000));
        let post_block = p.src as usize;
        for _ in 0..40 {
            s.host.tick();
            p.blocks(1);
        }
        assert!(job.s0().is_some());
        let guard = (RATE as usize * 5).div_ceil(1000);
        for fr in post_block + guard..p.out.len() / CH {
            assert_eq!(
                p.frame(fr, 0),
                to_i32(f64::from(source((fr - d) as u64))),
                "frame {fr}"
            );
        }
    }
}
