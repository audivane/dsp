//! Process time per callback of the pitch shifter, stereo, at each quality
//! with formant preservation off and on.
//!
//! ```text
//! cargo run --release -p audivane-dsp-core --example bench_pitch -- \
//!     [rate] [block] [seconds] [cents]
//! ```
//!
//! Defaults: 44100 512 30 700. The quality is the one asked for; above
//! 96 kHz it runs as `effective_quality` steps it down (shown in brackets).
//! Prints mean, 99.9th percentile and max time per callback as a share of
//! the callback's duration (the load against its deadline).

use audivane_dsp_core::Stage;
use audivane_dsp_core::time::pitch::{PitchShifter, effective_quality};
use audivane_protocol::PitchQuality;
use std::time::Instant;

fn lcg(seed: &mut u64) -> f64 {
    *seed = seed
        .wrapping_mul(6_364_136_223_846_793_005)
        .wrapping_add(1_442_695_040_888_963_407);
    ((*seed >> 11) as f64) / ((1u64 << 53) as f64) * 2.0 - 1.0
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let arg = |i: usize, d: f64| args.get(i).and_then(|s| s.parse().ok()).unwrap_or(d);
    let rate = arg(0, 44_100.0) as u32;
    let block = arg(1, 512.0) as usize;
    let seconds = arg(2, 30.0);
    let cents = arg(3, 700.0);
    let budget = block as f64 / f64::from(rate);
    let blocks = (seconds / budget).ceil() as usize;

    let mut seed = 1;
    let src: Vec<Vec<f64>> = (0..2)
        .map(|_| (0..block * 64).map(|_| lcg(&mut seed) * 0.1).collect())
        .collect();
    let mut buf = vec![vec![0.0; block]; 2];

    println!("rate {rate} Hz, block {block}, {seconds} s, {cents:+} cents");
    for quality in [PitchQuality::Low, PitchQuality::High, PitchQuality::Max] {
        for formants in [false, true] {
            let mut s = PitchShifter::try_new(rate, 2, block, cents, quality, formants).unwrap();
            let mut times = Vec::with_capacity(blocks);
            for b in 0..blocks {
                let off = (b % 64) * block;
                for (d, x) in buf.iter_mut().zip(&src) {
                    d.copy_from_slice(&x[off..off + block]);
                }
                let [l, r] = &mut buf[..] else { unreachable!() };
                let t = Instant::now();
                s.process(&mut [l.as_mut_slice(), r.as_mut_slice()]);
                times.push(t.elapsed().as_secs_f64());
            }
            // Drop the first second (the library's warm-up).
            let skip = (1.0 / budget) as usize;
            let mut t = times[skip.min(times.len() - 1)..].to_vec();
            t.sort_by(f64::total_cmp);
            let mean = t.iter().sum::<f64>() / t.len() as f64;
            let p999 = t[(t.len() as f64 * 0.999) as usize];
            let max = t[t.len() - 1];
            println!(
                "{:>4?} [{:>4?}] formants {:<5}  mean {:6.2} %  p99.9 {:6.2} %  max {:6.2} %",
                quality,
                effective_quality(rate, quality),
                formants,
                100.0 * mean / budget,
                100.0 * p999 / budget,
                100.0 * max / budget,
            );
        }
    }
}
