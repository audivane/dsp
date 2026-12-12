//! Sustained treble overdrive through the SE triode circuit with the drive
//! following the volume (reference -20 dB, master 0 dB: +20 dB of drive):
//! held samples, resets and CPU seconds per second of audio per channel, at
//! two block sizes.
//!
//! ```text
//! cargo run --release -p audivane-dsp-core --example probe_circuit_overdrive
//! ```

#[path = "../tests/common/mod.rs"]
mod common;

use common::harmonics_wiring as wiring;

use audivane_dsp_core::Stage;
use audivane_dsp_core::harmonics::Harmonics;
use audivane_dsp_core::harmonics::circuit::load_ref;
use audivane_protocol::CircuitModel;
use audivane_protocol::circuit::SE_TRIODE_REFERENCE;
use std::time::Instant;

fn main() {
    let load = load_ref(&wiring::fitted_system("set_amp"));
    let args: Vec<f64> = std::env::args()
        .skip(1)
        .filter_map(|a| a.parse().ok())
        .collect();
    let freq = args.first().copied().unwrap_or(10_000.0);
    for rate in [44_100.0, 96_000.0, 192_000.0] {
        let mut cfg = wiring::native_reference_graph(
            CircuitModel::SeTriode(SE_TRIODE_REFERENCE),
            Default::default(),
            load.clone(),
            rate,
        );
        // 20 dB of overdrive: a source ten times hotter, knob fully up.
        for d in &mut cfg.devices {
            if matches!(d.kind, audivane_protocol::HarmonicsDeviceKind::Source) {
                d.outputs[0].nominal_peak_v *= 10.0;
            }
        }
        let st = Harmonics::try_new(&cfg, rate, 1).expect("stage");
        let n = rate as usize;
        let w = std::f64::consts::TAU * freq / rate;
        let x: Vec<f64> = (0..n).map(|i| (w * i as f64).sin()).collect();
        for block in [128usize, 4096] {
            let mut s = st.clone();
            s.set_master_volume_db(0.0);
            let mut y = x.clone();
            let t = Instant::now();
            for c in y.chunks_mut(block) {
                s.process(&mut [c]);
            }
            let cpu = t.elapsed().as_secs_f64();
            let st = s.last_circuit().expect("circuit").solve_stats();
            let peak = y.iter().fold(0.0f64, |a, v| a.max(v.abs()));
            println!(
                "{rate:>6.0} Hz block {block:>4}: {cpu:.3} s/s, failed {}, skipped {}, resets {}, supers {}, halves {}, max iter {}, peak {peak:.3}",
                st.failed, st.skipped, st.resets, st.supers, st.halves, st.max_iter
            );
        }
    }
}
