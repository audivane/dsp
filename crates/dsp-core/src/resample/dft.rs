//! Direct DFT evaluation of a kernel at given frequencies: exact up to float
//! rounding rather than interpolated, so deep stopbands and narrow nulls are
//! resolved.

use rustfft::num_complex::Complex64;
use std::f64::consts::PI;

/// Block length of the direct evaluation: twiddles inside a block come from a
/// per-frequency table, each block start is rotated by an exact `sin_cos`.
const DFT_BLOCK: usize = 256;
/// Frequencies evaluated together per pass over a block (cache reuse).
const DFT_BATCH: usize = 16;

/// `|sum h[n] e^(-j 2 pi f n / rate)|` for each frequency, multithreaded.
///
/// Exact apart from float rounding (no interpolation): the inner loop is a
/// dot product of a 256-sample block with a table of `cos/sin(w m)`, and each
/// block's phase `w n0` is evaluated directly, so rounding does not build up
/// over long impulses.
pub fn dft_magnitudes(h: &[f64], rate: f64, freqs: &[f64]) -> Vec<f64> {
    dft_complex(h, rate, freqs)
        .into_iter()
        .map(|c| c.norm())
        .collect()
}

/// `sum h[n] e^{-j 2 pi f n / rate}` at each frequency (see
/// [`dft_magnitudes`]).
pub fn dft_complex(h: &[f64], rate: f64, freqs: &[f64]) -> Vec<Complex64> {
    let mut out = vec![Complex64::new(0.0, 0.0); freqs.len()];
    if freqs.is_empty() {
        return out;
    }
    let threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .clamp(1, 16);
    // Below a few million multiply-adds the thread start-up costs more.
    let work = h.len().saturating_mul(freqs.len());
    let threads = if work < 4_000_000 { 1 } else { threads };
    let per = freqs.len().div_ceil(threads);
    std::thread::scope(|scope| {
        for (fs, dst) in freqs.chunks(per).zip(out.chunks_mut(per)) {
            scope.spawn(move || {
                for (fb, db) in fs.chunks(DFT_BATCH).zip(dst.chunks_mut(DFT_BATCH)) {
                    dft_batch(h, rate, fb, db);
                }
            });
        }
    });
    out
}

fn dft_batch(h: &[f64], rate: f64, freqs: &[f64], out: &mut [Complex64]) {
    let n_freqs = freqs.len();
    // cos/sin tables, one row of DFT_BLOCK per frequency.
    let mut tw_re = vec![0.0; n_freqs * DFT_BLOCK];
    let mut tw_im = vec![0.0; n_freqs * DFT_BLOCK];
    let mut cycles = vec![0.0; n_freqs];
    for (i, &f) in freqs.iter().enumerate() {
        let c = f / rate;
        cycles[i] = c;
        for m in 0..DFT_BLOCK {
            let (s, co) = (2.0 * PI * frac(c * m as f64)).sin_cos();
            tw_re[i * DFT_BLOCK + m] = co;
            tw_im[i * DFT_BLOCK + m] = -s;
        }
    }
    let mut acc_re = vec![0.0; n_freqs];
    let mut acc_im = vec![0.0; n_freqs];
    for (b, block) in h.chunks(DFT_BLOCK).enumerate() {
        let n0 = (b * DFT_BLOCK) as f64;
        for i in 0..n_freqs {
            let row_re = &tw_re[i * DFT_BLOCK..i * DFT_BLOCK + block.len()];
            let row_im = &tw_im[i * DFT_BLOCK..i * DFT_BLOCK + block.len()];
            let mut sr = 0.0;
            let mut si = 0.0;
            for ((&x, &c), &s) in block.iter().zip(row_re).zip(row_im) {
                sr += x * c;
                si += x * s;
            }
            // e^(-j w n0) * (sr + j si); keep the low product term so multi-million
            // sample blocks do not lose ~20 bits of phase precision in `cycles * n0`.
            let p_hi = cycles[i] * n0;
            let p_lo = cycles[i].mul_add(n0, -p_hi);
            let (s0, c0) = (2.0 * PI * (frac(p_hi) + p_lo)).sin_cos();
            acc_re[i] += sr * c0 + si * s0;
            acc_im[i] += si * c0 - sr * s0;
        }
    }
    for i in 0..n_freqs {
        out[i] = Complex64::new(acc_re[i], acc_im[i]);
    }
}

#[inline]
pub(super) fn frac(x: f64) -> f64 {
    x - x.floor()
}
