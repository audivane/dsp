//! Table sinc: the forced generic path and the dispatched path (hardware FMA
//! where detected) against a literal reference of the dot order, bit for bit.

use super::*;

/// Small and wide power-of-two ratios.
const RATIOS: [usize; 4] = [2, 4, 16, 64];
/// More than five trips round the ring.
const FRAMES: usize = 700;
/// Uneven block sizes, cycled: single frames, an empty block, one short of
/// the ring, exactly the ring, one past it and more than two rings.
const CHUNKS: [usize; 9] = [1, 126, 0, 127, 128, 3, 255, 64, 5];

/// Generic first, then what construction detects (generic again without FMA).
fn paths() -> [bool; 2] {
    [false, fma_available()]
}

fn sinc(ratio: usize, channels: usize, use_fma: bool) -> TableSinc {
    let mut ts = TableSinc::new(ratio, channels);
    ts.use_fma = use_fma;
    ts
}

/// Finite samples with awkward bits: pseudo-random full scale values mixed
/// with signed zeros, subnormals, the smallest normals and the largest value
/// below one, then a run of negative zeros and a run of subnormals, each
/// longer than the ring.
fn signal(len: usize, seed: u64) -> Vec<f64> {
    let special = [
        0.0,
        -0.0,
        1.0,
        -1.0,
        f64::MIN_POSITIVE,
        -f64::MIN_POSITIVE,
        f64::from_bits(1),
        -f64::from_bits(1),
        f64::from_bits(0x000f_ffff_ffff_ffff),
        f64::from_bits(0x3fef_ffff_ffff_ffff),
        -1e-300,
    ];
    let mut s = seed;
    let mut x: Vec<f64> = (0..len)
        .map(|i| {
            s = s
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            if i % 5 == 2 {
                special[(s >> 59) as usize % special.len()]
            } else {
                (s >> 11) as f64 / (1u64 << 53) as f64 * 2.0 - 1.0
            }
        })
        .collect();
    let zeros = 300.min(len)..(300 + 2 * TAPS).min(len);
    x[zeros].fill(-0.0);
    let tiny = (310 + 2 * TAPS).min(len)..(310 + 4 * TAPS).min(len);
    for (i, v) in x[tiny].iter_mut().enumerate() {
        let m = 1 + (i as u64 * 0x9e37_79b9) % 0x000f_ffff_ffff_ffff;
        *v = if i % 2 == 0 {
            f64::from_bits(m)
        } else {
            -f64::from_bits(m)
        };
    }
    x
}

/// The documented order over a linear history (`+0.0` before the first
/// sample). Tap `j` of the window is the sample `TAPS - 1 - j` frames back.
fn reference(phases: &[[f64; TAPS]], x: &[f64]) -> Vec<f64> {
    let mut y = Vec::with_capacity(x.len() * phases.len());
    for i in 0..x.len() {
        let w: Vec<f64> = (0..TAPS)
            .map(|j| {
                let back = TAPS - 1 - j;
                if back <= i { x[i - back] } else { 0.0 }
            })
            .collect();
        for c in phases {
            let mut b = w[0] * c[0];
            let mut k = 1;
            for _ in 0..(TAPS - 1) / 16 {
                let mut p = [[0.0f64; 4]; 4];
                p[0][0] = b;
                for (g, row) in p.iter_mut().enumerate() {
                    for (j, slot) in row.iter_mut().enumerate() {
                        let t = k + 4 * g + j;
                        *slot = w[t].mul_add(c[t], *slot);
                    }
                }
                let s: [f64; 4] =
                    std::array::from_fn(|j| (p[3][j] + p[2][j]) + (p[1][j] + p[0][j]));
                b = (s[0] + s[2]) + (s[1] + s[3]);
                k += 16;
            }
            for (wt, ct) in w[k..].iter().zip(&c[k..]) {
                b = wt.mul_add(*ct, b);
            }
            y.push(b);
        }
    }
    y
}

/// Run `rt` over one input per channel in `chunks` sizes, cycled. Unwritten
/// output stays NaN.
fn run_chunks(
    rt: &mut dyn UpsamplerRuntime,
    ratio: usize,
    inputs: &[&[f64]],
    chunks: &[usize],
) -> Vec<Vec<f64>> {
    let frames = inputs[0].len();
    let mut out = vec![vec![f64::NAN; frames * ratio]; inputs.len()];
    let mut start = 0;
    for &n in chunks.iter().cycle() {
        if start == frames {
            break;
        }
        let end = (start + n).min(frames);
        let src: Vec<&[f64]> = inputs.iter().map(|x| &x[start..end]).collect();
        let mut dst: Vec<&mut [f64]> = out
            .iter_mut()
            .map(|y| &mut y[start * ratio..end * ratio])
            .collect();
        rt.process(&src, &mut dst);
        start = end;
    }
    out
}

fn assert_same_bits(got: &[f64], want: &[f64], what: &str) {
    assert_eq!(got.len(), want.len(), "{what}: length");
    if let Some(i) = (0..got.len()).find(|&i| got[i].to_bits() != want[i].to_bits()) {
        panic!(
            "{what}: output {i} is {:e} ({:#018x}), want {:e} ({:#018x})",
            got[i],
            got[i].to_bits(),
            want[i],
            want[i].to_bits()
        );
    }
}

#[test]
fn both_paths_match_reference_in_uneven_blocks() {
    for ratio in RATIOS {
        let x = [signal(FRAMES, 1), signal(FRAMES, 2)];
        for use_fma in paths() {
            let mut ts = sinc(ratio, 2, use_fma);
            let got = run_chunks(&mut ts, ratio, &[&x[0], &x[1]], &CHUNKS);
            for (c, (got, x)) in got.iter().zip(&x).enumerate() {
                let what = format!("x{ratio} fma={use_fma} channel {c}");
                assert_same_bits(got, &reference(&ts.phases, x), &what);
            }
        }
    }
}

#[test]
fn both_paths_match_reference_after_gain_and_reset() {
    for ratio in RATIOS {
        let warm = signal(200, 3);
        let x = signal(FRAMES, 4);
        for use_fma in paths() {
            let mut ts = sinc(ratio, 1, use_fma);
            ts.scale_output(0.375);
            ts.scale_output(1.0 / 3.0);
            // 200 frames leave the ring mid-way, away from slot zero.
            run_chunks(&mut ts, ratio, &[&warm], &CHUNKS);
            ts.reset();
            let got = run_chunks(&mut ts, ratio, &[&x], &CHUNKS);
            let what = format!("x{ratio} fma={use_fma} gain, reset");
            assert_same_bits(&got[0], &reference(&ts.phases, &x), &what);
        }
    }
}

#[test]
fn both_paths_split_stereo_mid_ring() {
    for ratio in RATIOS {
        let x = [signal(FRAMES, 5), signal(FRAMES, 6)];
        for use_fma in paths() {
            let mut ts = sinc(ratio, 2, use_fma);
            ts.scale_output(0.5);
            let want: Vec<Vec<f64>> = x.iter().map(|x| reference(&ts.phases, x)).collect();
            let cut = 200;
            let head = run_chunks(&mut ts, ratio, &[&x[0][..cut], &x[1][..cut]], &CHUNKS);
            let parts = ts.split_channels().expect("table sinc splits");
            assert_eq!(parts.len(), 2);
            for (c, mut part) in parts.into_iter().enumerate() {
                let tail = run_chunks(&mut *part, ratio, &[&x[c][cut..]], &[37, 1, 200]);
                let got = [head[c].as_slice(), tail[0].as_slice()].concat();
                let what = format!("x{ratio} fma={use_fma} split channel {c}");
                assert_same_bits(&got, &want[c], &what);
            }
        }
    }
}
