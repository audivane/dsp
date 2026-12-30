//! Per-sample cost of the custom circuit evaluator: the 24 node / 8 port /
//! 8 reactive cascade, the OTL fixture, and one deck per part family (the SET
//! deck with the `se_4k8` output transformer, a pentode choke stage, BJT
//! stages and the MOSFET push-pull follower), two lanes (stereo) inline at
//! 192 kHz in 512-frame
//! blocks,
//! unpaced. Music is the shaped noise of `bench_harmonics_circuit` at
//! -14 dBFS RMS on the deck's input peak; stress is a 19 kHz sine at 16
//! times the input peak (8 V on the cascade, as the sizing probe).
//!
//! ```sh
//! cargo run --release -p audivane-dsp-core --example bench_custom_circuit
//! ```
//!
//! Each line: deck, drive, ns per stereo frame at p50/p95/p99 over blocks
//! (the first 40 of 375 discarded), mean and largest evaluations per tick,
//! half-step, failed and skipped ticks.

use audivane_dsp_core::harmonics::circuit::custom::{
    Compiled, Deck, Lane, TerminalLoad, bjt, compile, fixtures, mosfet, parts, xfmr,
};
use std::f64::consts::TAU;
use std::hint::black_box;
use std::time::Instant;

const RATE: f64 = 192_000.0;
const BLOCK: usize = 512;
const BLOCKS: usize = 375;
const DISCARD: usize = 40;

fn music(frames: usize) -> Vec<f64> {
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    let (mut a, mut b, mut c) = (0.0, 0.0, 0.0);
    let [ka, kb, kc] = [40.0, 400.0, 4000.0].map(|hz| 1.0 - (-TAU * hz / RATE).exp());
    let mut samples: Vec<_> = (0..frames)
        .map(|_| {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            let white = ((seed >> 11) as f64 / (1u64 << 53) as f64) * 2.0 - 1.0;
            a += ka * (white - a);
            b += kb * (white - b);
            c += kc * (white - c);
            4.0 * a + 1.3 * b + 0.4 * c + 0.05 * white
        })
        .collect();
    let rms = (samples.iter().map(|v| v * v).sum::<f64>() / frames as f64).sqrt();
    let gain = 10f64.powf(-14.0 / 20.0) / rms;
    for sample in &mut samples {
        *sample = (*sample * gain).clamp(-1.0, 1.0) as f32 as f64;
    }
    samples
}

fn run(name: &str, deck: &Deck, compiled: &Compiled, drive: &str, signal: &[f64]) {
    let mut lanes = [Lane::new(compiled), Lane::new(compiled)];
    let mut times = Vec::with_capacity(BLOCKS);
    for (b, block) in signal.chunks(BLOCK).enumerate() {
        if b == DISCARD {
            for lane in &mut lanes {
                lane.clear_stats();
            }
        }
        let t = Instant::now();
        for lane in &mut lanes {
            for &x in block {
                black_box(lane.tick(black_box(x)));
            }
        }
        if b >= DISCARD {
            times.push(t.elapsed().as_nanos() as f64 / BLOCK as f64);
        }
    }
    times.sort_by(f64::total_cmp);
    let q = |p: f64| times[((times.len() - 1) as f64 * p).round() as usize];
    let s = [lanes[0].stats, lanes[1].stats];
    let ticks = (s[0].ticks + s[1].ticks) as f64;
    println!(
        "{name} nodes={} ports={} reactives={} drive={drive} p50={:.0}ns p95={:.0}ns p99={:.0}ns \
         evals={:.2} max={} half={} failed={} skipped={}",
        deck.nodes(),
        deck.ports(),
        deck.reactives(),
        q(0.5),
        q(0.95),
        q(0.99),
        (s[0].evals + s[1].evals) as f64 / ticks,
        s[0].max_evals.max(s[1].max_evals),
        s[0].half + s[1].half,
        s[0].failed + s[1].failed,
        s[0].skipped + s[1].skipped,
    );
}

fn main() {
    let frames = BLOCK * BLOCKS;
    let noise = music(frames);
    let cases = [
        (
            "cascade",
            fixtures::cascade(4).unwrap(),
            TerminalLoad::Resistor(100e3),
        ),
        (
            "otl",
            fixtures::otl().unwrap(),
            TerminalLoad::Resistor(300.0),
        ),
        (
            "set",
            xfmr::set_amp(false).unwrap(),
            TerminalLoad::Resistor(8.0),
        ),
        (
            "pentode_choke",
            parts::pentode::se_choke().unwrap(),
            TerminalLoad::Resistor(5e3),
        ),
        (
            "bjt_ce_p",
            bjt::fixtures::common_emitter(true).unwrap(),
            TerminalLoad::Resistor(47e3),
        ),
        (
            "bjt_follower",
            bjt::fixtures::follower().unwrap(),
            TerminalLoad::Resistor(8.0),
        ),
        (
            "mosfet_pp",
            mosfet::fixtures::push_pull().unwrap(),
            TerminalLoad::Resistor(8.0),
        ),
    ];
    for (name, deck, load) in &cases {
        let compiled = compile(deck, load, RATE).unwrap();
        let peak = deck.input().peak_v;
        let music: Vec<f64> = noise.iter().map(|x| x * peak).collect();
        let w = TAU * 19_000.0 / RATE;
        let stress: Vec<f64> = (0..frames)
            .map(|t| 16.0 * peak * (w * t as f64).sin())
            .collect();
        run(name, deck, &compiled, "music", &music);
        run(name, deck, &compiled, "stress", &stress);
    }
}
