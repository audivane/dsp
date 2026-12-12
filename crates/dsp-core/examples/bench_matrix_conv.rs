//! Load of the filter-matrix convolver ([`MatrixConvolver`]) against one
//! single-channel convolver per entry summed into each output (`paths`, the
//! engine before the matrix shared its transforms), on full matrices of
//! noise IRs, and the null between the two.
//!
//! ```text
//! cargo run --profile fastrel -p audivane-dsp-core --example bench_matrix_conv -- \
//!     [seconds] [taps] [rate:block,..] [channels,..] [bases]
//! ```
//!
//! Defaults: 4 s of audio per case (best of five runs each, the two
//! engines interleaved, after a warm-up),
//! 32768 taps, cases 48000:128,384000:1024,768000:1024, channels 2,4,
//! bases `room` (the chain's room convolution, 128-frame partitions) and
//! `new` (the partition block [`MatrixConvolver::new`] picks for the
//! callback, as the binaural crossfeed runs it). Load is processing time
//! over the audio's duration, percent of one core. The null is the RMS of
//! the difference over the RMS of the `paths` output, dB, and the largest
//! sample difference, over the whole run.

use audivane_dsp_core::Stage;
use audivane_dsp_core::convolution::conv::{Convolver, ROOM_CONVOLUTION_BLOCK};
use audivane_dsp_core::convolution::matrix::{FilterMatrix, MatrixConvolver};
use std::time::Instant;

fn lcg(seed: &mut u64) -> f64 {
    *seed = seed
        .wrapping_mul(6_364_136_223_846_793_005)
        .wrapping_add(1_442_695_040_888_963_407);
    ((*seed >> 11) as f64) / ((1u64 << 53) as f64) - 0.5
}

/// A decaying noise IR, a room's shape.
fn room_ir(taps: usize, seed: u64) -> Vec<f64> {
    let mut s = seed;
    let tau = taps as f64 / 6.0;
    (0..taps)
        .map(|i| lcg(&mut s) * (-(i as f64) / tau).exp() * 0.2)
        .collect()
}

/// One convolver per entry, summed: the engine before the shared transforms.
struct Paths {
    paths: Vec<(usize, usize, Convolver)>,
    scratch: Vec<f64>,
    acc: Vec<Vec<f64>>,
}

impl Paths {
    fn new(m: &FilterMatrix, max_block: usize, base: usize) -> Self {
        Self {
            paths: m
                .entries()
                .map(|(o, i, ir)| {
                    (
                        o,
                        i,
                        Convolver::with_base_block(&[ir.to_vec()], 1, max_block, base),
                    )
                })
                .collect(),
            scratch: vec![0.0; max_block],
            acc: vec![vec![0.0; max_block]; m.channels()],
        }
    }

    fn process(&mut self, chans: &mut [&mut [f64]]) {
        let n = chans[0].len();
        for a in &mut self.acc {
            a[..n].fill(0.0);
        }
        let x = &mut self.scratch[..n];
        for (o, i, conv) in &mut self.paths {
            x.copy_from_slice(&chans[*i][..n]);
            conv.process(&mut [&mut *x]);
            for (a, &v) in self.acc[*o][..n].iter_mut().zip(x.iter()) {
                *a += v;
            }
        }
        for (ch, a) in chans.iter_mut().zip(&self.acc) {
            ch[..n].copy_from_slice(&a[..n]);
        }
    }
}

fn run(
    process: &mut dyn FnMut(&mut [&mut [f64]]),
    input: &[Vec<f64>],
    block: usize,
    frames: usize,
    keep: Option<&mut Vec<Vec<f64>>>,
) -> f64 {
    let c = input.len();
    let len = input[0].len();
    let mut buf = vec![vec![0.0; block]; c];
    let mut keep = keep;
    let start = Instant::now();
    let mut pos = 0;
    while pos < frames {
        let n = block.min(frames - pos);
        for (b, x) in buf.iter_mut().zip(input) {
            let at = pos % len;
            let k = n.min(len - at);
            b[..k].copy_from_slice(&x[at..at + k]);
            b[k..n].copy_from_slice(&x[..n - k]);
        }
        let mut chans: Vec<&mut [f64]> = buf.iter_mut().map(|b| &mut b[..n]).collect();
        process(&mut chans);
        if let Some(out) = keep.as_deref_mut() {
            for (o, b) in out.iter_mut().zip(&buf) {
                o.extend_from_slice(&b[..n]);
            }
        }
        pos += n;
    }
    start.elapsed().as_secs_f64()
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let seconds: f64 = args.first().map_or(4.0, |s| s.parse().expect("seconds"));
    let taps: usize = args.get(1).map_or(32_768, |s| s.parse().expect("taps"));
    let cases: Vec<(u32, usize)> = args
        .get(2)
        .map_or("48000:128,384000:1024,768000:1024", String::as_str)
        .split(',')
        .map(|c| {
            let (r, b) = c.split_once(':').expect("rate:block");
            (r.parse().expect("rate"), b.parse().expect("block"))
        })
        .collect();
    let channels: Vec<usize> = args
        .get(3)
        .map_or("2,4", String::as_str)
        .split(',')
        .map(|c| c.parse().expect("channels"))
        .collect();
    let bases: Vec<String> = args
        .get(4)
        .map_or("room,new", String::as_str)
        .split(',')
        .map(str::to_owned)
        .collect();

    println!(
        "{:>7} {:>5} {:>2} {:>5} {:>5} {:>9} {:>9} {:>7} {:>9} {:>9}",
        "rate", "block", "c", "base", "part", "paths %", "matrix %", "ratio", "null dB", "max diff"
    );
    for &(rate, block) in &cases {
        for &c in &channels {
            let mut m = FilterMatrix::new(c);
            for o in 0..c {
                for i in 0..c {
                    m.set(o, i, room_ir(taps, 1 + (o * c + i) as u64));
                }
            }
            let mut s = 99;
            let input: Vec<Vec<f64>> = (0..c)
                .map(|_| (0..rate as usize).map(|_| lcg(&mut s)).collect())
                .collect();
            let frames = (seconds * f64::from(rate)) as usize;
            for base_name in &bases {
                let base = match base_name.as_str() {
                    "room" => ROOM_CONVOLUTION_BLOCK,
                    "new" => block.next_power_of_two().clamp(64, 1024),
                    other => panic!("unknown base {other}"),
                };
                let mut paths = Paths::new(&m, block, base);
                let mut matrix = MatrixConvolver::with_base_block(&m, block, base);

                // The null over two seconds (and the warm-up).
                let null_frames = 2 * rate as usize;
                let mut want = vec![Vec::with_capacity(null_frames); c];
                let mut got = vec![Vec::with_capacity(null_frames); c];
                run(
                    &mut |ch| paths.process(ch),
                    &input,
                    block,
                    null_frames,
                    Some(&mut want),
                );
                run(
                    &mut |ch| matrix.process(ch),
                    &input,
                    block,
                    null_frames,
                    Some(&mut got),
                );
                let (mut err, mut sig, mut max) = (0.0f64, 0.0f64, 0.0f64);
                for (w, g) in want.iter().zip(&got) {
                    for (a, b) in w.iter().zip(g) {
                        err += (a - b) * (a - b);
                        sig += a * a;
                        max = max.max((a - b).abs());
                    }
                }
                let null = if err == 0.0 {
                    f64::NEG_INFINITY
                } else {
                    10.0 * (err / sig).log10()
                };

                // Interleaved (A/B/A/B), best of five each: the machine's
                // load and memory bandwidth drift between runs.
                let (mut t_paths, mut t_matrix) = (f64::INFINITY, f64::INFINITY);
                for _ in 0..5 {
                    let t = run(&mut |ch| paths.process(ch), &input, block, frames, None);
                    t_paths = t_paths.min(t / seconds * 100.0);
                    let t = run(&mut |ch| matrix.process(ch), &input, block, frames, None);
                    t_matrix = t_matrix.min(t / seconds * 100.0);
                }
                println!(
                    "{rate:>7} {block:>5} {c:>2} {base_name:>5} {base:>5} {t_paths:>9.3} {t_matrix:>9.3} {:>7.3} {null:>9.1} {max:>9.2e}",
                    t_matrix / t_paths
                );
            }
        }
    }
}
