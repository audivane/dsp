//! Cost of the harmonics stage's runtime circuits (`set_amp`'s single-ended
//! triode amp, the tube line stage, the OTL headphone amp) per channel at
//! common output rates, against the layer model on the same input: seconds
//! of CPU per second of audio (best of several runs on music-level noise:
//! pink-ish, -14 dBFS RMS, peaks near full scale), the latency it adds and
//! the build and readout times.
//!
//! ```text
//! cargo run --release -p audivane-dsp-core --example bench_harmonics_circuit
//! ```

#[path = "../tests/common/mod.rs"]
mod common;

use common::harmonics_wiring as wiring;

use audivane_dsp_core::Stage;
use audivane_dsp_core::harmonics::circuit::load_ref;
use audivane_dsp_core::harmonics::{Harmonics, ReadoutSweeps, wiring_readout};
use audivane_protocol::CircuitModel;
use audivane_protocol::circuit::{LINE_STAGE_REFERENCE, OTL_REFERENCE, SE_TRIODE_REFERENCE};
use std::hint::black_box;
use std::time::Instant;

const BLOCK: usize = 512;
const RUNS: usize = 5;

fn music(rate: f64, seconds: f64) -> Vec<f64> {
    // Pink-ish noise: white through three one-pole lowpasses summed,
    // scaled to -14 dBFS RMS.
    let n = (rate * seconds) as usize;
    let mut s = 0x9e37_79b9_7f4a_7c15u64;
    let (mut a, mut b, mut c) = (0.0, 0.0, 0.0);
    let ka = 1.0 - (-std::f64::consts::TAU * 40.0 / rate).exp();
    let kb = 1.0 - (-std::f64::consts::TAU * 400.0 / rate).exp();
    let kc = 1.0 - (-std::f64::consts::TAU * 4000.0 / rate).exp();
    let mut x: Vec<f64> = (0..n)
        .map(|_| {
            s = s
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            let w = ((s >> 11) as f64 / (1u64 << 53) as f64) * 2.0 - 1.0;
            a += ka * (w - a);
            b += kb * (w - b);
            c += kc * (w - c);
            4.0 * a + 1.3 * b + 0.4 * c + 0.05 * w
        })
        .collect();
    let rms = (x.iter().map(|v| v * v).sum::<f64>() / n as f64).sqrt();
    let g = 10f64.powf(-14.0 / 20.0) / rms;
    for v in &mut x {
        *v = (*v * g).clamp(-1.0, 1.0);
    }
    x
}

fn cost(stage: &Harmonics, x: &[f64], rate: f64) -> f64 {
    let mut best = f64::INFINITY;
    for _ in 0..RUNS {
        let mut st = stage.clone();
        let mut y = x.to_vec();
        let t = Instant::now();
        for c in y.chunks_mut(BLOCK) {
            st.process(&mut [c]);
        }
        black_box(&y);
        best = best.min(t.elapsed().as_secs_f64());
    }
    best / (x.len() as f64 / rate)
}

fn main() {
    let circuits = [
        (
            "set_amp, SE triode",
            "set_amp",
            CircuitModel::SeTriode(SE_TRIODE_REFERENCE),
        ),
        (
            "tube_output_stage, line stage",
            "tube_output_stage",
            CircuitModel::LineStage(LINE_STAGE_REFERENCE),
        ),
        (
            "tube_otl_headphone, OTL",
            "tube_otl_headphone",
            CircuitModel::LineStage(OTL_REFERENCE),
        ),
    ];
    for (name, system, model) in circuits {
        bench(name, system, model);
    }
}

fn bench(name: &str, system: &str, model: CircuitModel) {
    let layers = wiring::fitted_system(system);
    let load = load_ref(&layers);
    println!("=== {name}");
    println!(
        "rate      circuit rate  circuit s/s  layers s/s  ratio  latency  build s  readout s (sweeps)"
    );
    for rate in [
        44_100.0, 48_000.0, 96_000.0, 192_000.0, 384_000.0, 768_000.0,
    ] {
        let circuit =
            wiring::native_reference_graph(model.clone(), Default::default(), load.clone(), rate);
        audivane_dsp_core::harmonics::circuit::readout::clear_caches();
        let t = Instant::now();
        let c = Harmonics::try_new(&circuit, rate, 1).expect("circuit stage");
        let build = t.elapsed().as_secs_f64();
        let x = music(rate, 2.0);
        let cc = cost(&c, &x, rate);
        let l = Harmonics::try_analysis(&layers, rate, 1).expect("reference fit");
        let lc = cost(&l, &x, rate);
        {
            let mut st = c.clone();
            let mut y = x.clone();
            for b in y.chunks_mut(BLOCK) {
                st.process(&mut [b]);
            }
            let s = st.last_circuit().expect("circuit").solve_stats();
            eprintln!("  {rate}: {s:?}");
        }
        let t = Instant::now();
        wiring_readout(&circuit, rate, Some(ReadoutSweeps::default())).expect("readout");
        let ro = t.elapsed().as_secs_f64();
        println!(
            "{rate:>7.0}  {:>12.0}  {cc:>11.3}  {lc:>10.4}  {:>5.0}  {:>7}  {build:>7.2}  {ro:>9.2}",
            c.last_circuit().map_or(0.0, |s| s.circuit_rate()),
            cc / lc,
            c.latency_frames()
        );
    }
}
