//! A rebuild between a plain chain (the volume at its end) and a Harmonics
//! chain (the volume at its Volume device) never plays louder than either
//! side settled, whatever level the new chain was built at.

use super::super::*;
use audivane_dsp_core::chain::{Chain, ChainSpec};
use audivane_io_core::driver::EngineAudioProcessor;
use audivane_protocol::ipc::SinkChoice;
use audivane_protocol::{ChainConfig, DitherKind, EqProfile, RateRatio, harmonics_system};
use std::f64::consts::PI;
use std::sync::Arc;
use std::sync::atomic::AtomicU8;

const RATE: u32 = 48_000;
const BLOCK: usize = 512;

fn config(harmonics: Option<Option<f64>>) -> ChainConfig {
    let mut c = ChainConfig::neutral();
    c.output.dither = DitherKind::None;
    if let Some(built_db) = harmonics {
        let mut h = harmonics_system("set_amp").unwrap().to_config();
        h.enabled = true;
        h.volume_db = built_db;
        c.harmonics = Some(h);
    }
    c
}

fn chain(config: ChainConfig) -> ActiveChain {
    ActiveChain::Single(Box::new(Chain::new(ChainSpec {
        config,
        sample_rate: RATE,
        channels: 2,
        max_block: BLOCK,
        irs: None,
    })))
}

struct Rig {
    proc: DaemonProcessor,
    swap_tx: rtrb::Producer<PendingSwap>,
    _recycle_rx: rtrb::Consumer<ActiveChain>,
    _cmd_tx: rtrb::Producer<RtDspCmd>,
    at: usize,
    seq: u64,
}

impl Rig {
    fn new(first: ChainConfig, volume_db: f64) -> Self {
        let (cmd_tx, cmd_rx) = rtrb::RingBuffer::new(8);
        let (swap_tx, swap_rx) = rtrb::RingBuffer::new(8);
        let (recycle_tx, recycle_rx) = rtrb::RingBuffer::new(8);
        let proc = DaemonProcessor::new(
            chain(first),
            true,
            2,
            BLOCK,
            16,
            RATE,
            Arc::new(AtomicU8::new(0)),
            MeterBank::new(2),
            cmd_rx,
            swap_rx,
            recycle_tx,
        );
        proc.volume_handle().store(VolumeTarget {
            volume_db,
            balance_db: 0.0,
            muted: false,
            knob_db: volume_db,
        });
        Self {
            proc,
            swap_tx,
            _recycle_rx: recycle_rx,
            _cmd_tx: cmd_tx,
            at: 0,
            seq: 0,
        }
    }

    /// Per-block output peaks of a 1 kHz tone at -6 dBFS.
    fn play(&mut self, blocks: usize) -> Vec<f64> {
        let w = std::f64::consts::TAU * 1000.0 / f64::from(RATE);
        let mut out = vec![0i32; BLOCK * 2];
        (0..blocks)
            .map(|_| {
                let inp: Vec<f32> = (0..BLOCK)
                    .flat_map(|i| {
                        let x = (0.5 * (w * (self.at + i) as f64).sin()) as f32;
                        [x, x]
                    })
                    .collect();
                self.at += BLOCK;
                self.proc
                    .poll_updates(SinkChoice::Dsp, RATE, RateRatio::integer(1), true);
                self.proc.process_block(
                    SinkChoice::Dsp,
                    &inp,
                    &inp,
                    &mut out,
                    2,
                    RateRatio::integer(1),
                    RATE,
                    0,
                );
                out.iter()
                    .map(|&s| (f64::from(s) / 2f64.powi(31)).abs())
                    .fold(0.0, f64::max)
            })
            .collect()
    }

    fn swap(&mut self, to: ChainConfig) {
        self.seq += 1;
        self.swap_tx
            .push(PendingSwap {
                chain: chain(to),
                crossfade: true,
                generation: self.seq + 1,
                swap_seq: self.seq,
            })
            .unwrap();
    }
}

fn max(v: &[f64]) -> f64 {
    v.iter().copied().fold(0.0, f64::max)
}

#[test]
fn a_rebuild_into_and_out_of_the_amp_is_never_louder_than_either_side() {
    // The incoming amp was built at unity and must immediately inherit the
    // current -30 dB knob when it becomes audible.
    assert_amp_swap_envelope(Some(0.0));
}

#[cfg(feature = "qualification")]
#[test]
fn qualification_amp_swaps_with_other_initial_knob_settings() {
    for built in [Some(-30.0), None] {
        assert_amp_swap_envelope(built);
    }
}

fn assert_amp_swap_envelope(built: Option<f64>) {
    let mut rig = Rig::new(config(None), -30.0);
    let plain = max(&rig.play(15)[12..]);
    assert!(plain > 0.0);

    let play_through_install = |rig: &mut Rig| {
        let mut peaks = Vec::new();
        for _ in 0..100 {
            peaks.extend(rig.play(1));
            if rig.proc.active_swap_seq() == rig.seq
                && matches!(rig.proc.swap_phase, SwapPhase::Idle)
            {
                peaks.extend(rig.play(15));
                return peaks;
            }
        }
        panic!("swap {} never installed and completed", rig.seq);
    };

    rig.swap(config(Some(built)));
    let into = play_through_install(&mut rig);
    let amp = max(&into[into.len() - 3..]);
    rig.swap(config(None));
    let back = play_through_install(&mut rig);
    let plain_again = max(&back[back.len() - 3..]);
    let bound = plain.max(amp) * 1.06;
    assert!(amp > 0.0, "{built:?}: the installed amp plays");
    assert!(max(&into) <= bound, "{built:?}: into the amp");
    assert!(max(&back) <= bound, "{built:?}: back to plain");
    assert!((plain_again - plain).abs() < 1e-3 * plain);
}

#[test]
fn a_volume_step_through_the_amp_never_overshoots() {
    let mut rig = Rig::new(config(Some(Some(-40.0))), -40.0);
    let quiet = max(&rig.play(24)[21..]);
    rig.proc.volume_handle().store(VolumeTarget {
        volume_db: -20.0,
        balance_db: 0.0,
        muted: false,
        knob_db: -20.0,
    });
    let up = rig.play(32);
    let settled = max(&up[29..]);
    println!(
        "-40 dB {quiet:.4}, -20 dB {settled:.4}, rise {:.4}",
        max(&up[..20])
    );
    assert!(max(&up) <= settled * 1.06);
    assert!(settled > quiet * 5.0);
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
    audivane_dsp_core::output::bypass::i32_to_f32(&expected_i32, &mut exact_inp);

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
