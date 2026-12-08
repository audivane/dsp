//! A rebuild between a plain chain (the volume at its end) and a Harmonics
//! chain (the volume at its Volume device) never plays louder than either
//! side settled, whatever level the new chain was built at.

use super::*;
use audivane_dsp_core::chain::{Chain, ChainSpec};
use audivane_io_core::driver::EngineAudioProcessor;
use audivane_protocol::ipc::SinkChoice;
use audivane_protocol::{ChainConfig, DitherKind, RateRatio, harmonics_system};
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
