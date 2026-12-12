//! Direct DFT evaluation of a kernel at given frequencies: exact up to float
//! rounding rather than interpolated, so deep stopbands and narrow nulls are
//! resolved.

use rustfft::num_complex::Complex64;
use std::f64::consts::PI;

use crate::math::dot::Kernels;

/// Block length of the direct evaluation: twiddles inside a block come from a
/// per-frequency table, each block start is rotated by an exact `sin_cos`.
const DFT_BLOCK: usize = 1024;
/// Frequencies evaluated together per pass over a block (their twiddle
/// tables, 16 KiB each, stay in L2 while the block stays in L1).
const DFT_BATCH: usize = 16;
/// Taps per segment: the unit of work split between threads (a multiple
/// of [`DFT_BLOCK`]).
const DFT_SEGMENT: usize = 1 << 17;
/// Below this many multiply-adds a single thread is faster than starting
/// more.
const DFT_PARALLEL_WORK: usize = 4_000_000;

/// `|sum h[n] e^(-j 2 pi f n / rate)|` for each frequency, multithreaded.
///
/// Exact apart from float rounding (no interpolation): the inner loop is a
/// dot product of a 1024-sample block with a table of `cos/sin(w m)`, and
/// each block's phase `w n0` is evaluated directly, so rounding does not
/// build up over long impulses.
pub fn dft_magnitudes(h: &[f64], rate: f64, freqs: &[f64]) -> Vec<f64> {
    DirectDft::new(h).magnitudes(rate, freqs)
}

/// `sum h[n] e^{-j 2 pi f n / rate}` at each frequency (see
/// [`dft_magnitudes`]).
pub fn dft_complex(h: &[f64], rate: f64, freqs: &[f64]) -> Vec<Complex64> {
    DirectDft::new(h).complex(rate, freqs)
}

/// A kernel prepared once for repeated direct evaluation: its leading and
/// trailing zeros dropped, and an exactly symmetric kernel
/// (`h[i] == h[n - 1 - i]`) folded, so only its first half is summed
/// (`H = Z + e^{-j w (n - 1)} conj(Z)`, `Z` the first half's sum, plus the
/// middle tap at odd `n`).
pub(crate) struct DirectDft<'a> {
    /// The kernel as given.
    kernel: &'a [f64],
    /// The taps summed: the non-zero span, or its first half when folded.
    taps: &'a [f64],
    /// Index of the span's first tap in the kernel.
    offset: usize,
    /// When folded: the span's length and its middle tap (odd length).
    fold: Option<(usize, Option<f64>)>,
}

impl<'a> DirectDft<'a> {
    pub(crate) fn new(h: &'a [f64]) -> Self {
        let first = h.iter().position(|&x| x != 0.0).unwrap_or(h.len());
        let last = h.iter().rposition(|&x| x != 0.0).map_or(first, |i| i + 1);
        let span = &h[first..last];
        let n = span.len();
        let half = n / 2;
        let symmetric = n >= 2 && (0..half).all(|i| span[i] == span[n - 1 - i]);
        if symmetric {
            Self {
                kernel: h,
                taps: &span[..half],
                offset: first,
                fold: Some((n, (n % 2 == 1).then(|| span[half]))),
            }
        } else {
            Self {
                kernel: h,
                taps: span,
                offset: first,
                fold: None,
            }
        }
    }

    /// The kernel as given.
    pub(crate) fn kernel(&self) -> &'a [f64] {
        self.kernel
    }

    /// [`dft_magnitudes`] of the kernel.
    pub(crate) fn magnitudes(&self, rate: f64, freqs: &[f64]) -> Vec<f64> {
        self.complex(rate, freqs)
            .into_iter()
            .map(|c| c.norm())
            .collect()
    }

    /// [`dft_complex`] of the kernel.
    pub(crate) fn complex(&self, rate: f64, freqs: &[f64]) -> Vec<Complex64> {
        let mut out = vec![Complex64::new(0.0, 0.0); freqs.len()];
        if freqs.is_empty() || self.taps.is_empty() {
            return out;
        }
        let h = self.taps;
        // Work items: a batch of frequencies over a group of segments. Each
        // segment's sum starts from zero and the segments are added in
        // order, so the result does not depend on how many threads ran.
        let segments = h.len().div_ceil(DFT_SEGMENT);
        let batches = freqs.len().div_ceil(DFT_BATCH);
        let work = h.len().saturating_mul(freqs.len());
        let threads = if work < DFT_PARALLEL_WORK {
            1
        } else {
            crate::upsampling::design::budget::build_threads()
        };
        let groups = threads.div_ceil(batches).min(segments).max(1);
        let per_group = segments.div_ceil(groups);
        let mut partial = vec![Complex64::new(0.0, 0.0); segments * freqs.len()];
        {
            // `partial[s * freqs.len() + f]`, handed out per item.
            let mut slots: Vec<Vec<&mut [Complex64]>> = (0..groups * batches)
                .map(|_| Vec::with_capacity(per_group))
                .collect();
            for (s, row) in partial.chunks_mut(freqs.len()).enumerate() {
                let g = s / per_group;
                for (b, cell) in row.chunks_mut(DFT_BATCH).enumerate() {
                    slots[g * batches + b].push(cell);
                }
            }
            let next = std::sync::atomic::AtomicUsize::new(0);
            let items: Vec<std::sync::Mutex<Vec<&mut [Complex64]>>> =
                slots.into_iter().map(std::sync::Mutex::new).collect();
            let dot2 = Kernels::detect().dot2;
            let run = || {
                loop {
                    let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let Some(item) = items.get(i) else { break };
                    let (g, b) = (i / batches, i % batches);
                    let fb = &freqs[b * DFT_BATCH..((b + 1) * DFT_BATCH).min(freqs.len())];
                    let first = g * per_group;
                    let mut cells = item.lock().unwrap_or_else(|e| e.into_inner());
                    if cells.is_empty() {
                        continue;
                    }
                    dft_batch(dot2, h, rate, fb, first, &mut cells);
                }
            };
            let spawn = threads.min(items.len());
            std::thread::scope(|scope| {
                for _ in 1..spawn {
                    scope.spawn(run);
                }
                run();
            });
        }
        for row in partial.chunks(freqs.len()) {
            for (z, p) in out.iter_mut().zip(row) {
                *z += p;
            }
        }
        for (z, &f) in out.iter_mut().zip(freqs) {
            let c = f / rate;
            if let Some((n, mid)) = self.fold {
                // The mirrored half: e^{-j w (n - 1)} conj(Z).
                let mut full = *z + rotation(c, n - 1) * z.conj();
                if let Some(m) = mid {
                    full += rotation(c, n / 2) * m;
                }
                *z = full;
            }
            if self.offset > 0 {
                *z *= rotation(c, self.offset);
            }
        }
        out
    }
}

/// `e^{-j 2 pi c n}` for a whole `n`, keeping the low product term so
/// multi-million sample offsets do not lose ~20 bits of phase precision.
#[inline]
fn rotation(c: f64, n: usize) -> Complex64 {
    let n = n as f64;
    let p_hi = c * n;
    let p_lo = c.mul_add(n, -p_hi);
    let (s, co) = (2.0 * PI * (frac(p_hi) + p_lo)).sin_cos();
    Complex64::new(co, -s)
}

/// The sums of the segments `first ..` of `h` (one per entry of `cells`)
/// at the frequencies `freqs`: `cells[j][i]` for segment `first + j`.
fn dft_batch(
    dot2: crate::math::dot::Dot2,
    h: &[f64],
    rate: f64,
    freqs: &[f64],
    first: usize,
    cells: &mut [&mut [Complex64]],
) {
    let n_freqs = freqs.len();
    let block = DFT_BLOCK.min(h.len());
    // cos/sin tables, one row of `block` per frequency.
    let mut tw_re = vec![0.0; n_freqs * block];
    let mut tw_im = vec![0.0; n_freqs * block];
    let mut cycles = vec![0.0; n_freqs];
    for (i, &f) in freqs.iter().enumerate() {
        let c = f / rate;
        cycles[i] = c;
        for m in 0..block {
            // With the product's low part: `c m` alone is off by up to half
            // an ulp of `m / 2`, a phase error that limits deep stopbands.
            let w = rotation(c, m);
            tw_re[i * block + m] = w.re;
            tw_im[i * block + m] = w.im;
        }
    }
    for (j, cell) in cells.iter_mut().enumerate() {
        let start = (first + j) * DFT_SEGMENT;
        let segment = &h[start..(start + DFT_SEGMENT).min(h.len())];
        for (b, chunk) in segment.chunks(block).enumerate() {
            let n0 = start + b * block;
            for i in 0..n_freqs {
                let row_re = &tw_re[i * block..i * block + chunk.len()];
                let row_im = &tw_im[i * block..i * block + chunk.len()];
                let (sr, si) = dot2(chunk, row_re, row_im);
                // e^(-j w n0) * (sr + j si).
                cell[i] += rotation(cycles[i], n0) * Complex64::new(sr, si);
            }
        }
    }
}

#[inline]
pub(super) fn frac(x: f64) -> f64 {
    x - x.floor()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Folding, zero trimming, the block split and the threaded segments
    /// agree with the plain sum, term by term (odd and even, symmetric and
    /// not, short and over a block long).
    #[test]
    fn prepared_forms_agree_with_the_plain_sum() {
        let freqs = [0.0, 0.013, 0.25, 0.4999, 0.31, 0.123_456_7, 0.5];
        for n in [1usize, 2, 7, 1024, 1025, 3001] {
            let asym: Vec<f64> = (0..n).map(|i| ((i * 7919) % 101) as f64 - 50.0).collect();
            let sym: Vec<f64> = (0..n)
                .map(|i| ((i.min(n - 1 - i) * 31) % 17) as f64 + 1.0)
                .collect();
            let mut padded = vec![0.0; 5];
            padded.extend(&sym);
            padded.extend([0.0; 3]);
            for (h, folds) in [(&asym, false), (&sym, n >= 2), (&padded, n >= 2)] {
                let d = DirectDft::new(h);
                assert_eq!(d.fold.is_some(), folds, "n {n}");
                let scale: f64 = h.iter().map(|x| x.abs()).sum::<f64>().max(1.0);
                for (&f, g) in freqs.iter().zip(d.complex(1.0, &freqs)) {
                    let want: Complex64 =
                        h.iter().enumerate().map(|(i, &x)| x * rotation(f, i)).sum();
                    assert!(
                        (g - want).norm() <= 1e-12 * scale,
                        "n {n} f {f}: {g} vs {want}"
                    );
                }
            }
        }
        // Long enough for several segments and threads: the same values as
        // one frequency at a time.
        let h: Vec<f64> = (0..300_000).map(|i| (i as f64 * 0.37).sin()).collect();
        let freqs: Vec<f64> = (0..40).map(|i| i as f64 / 80.0).collect();
        let all = dft_complex(&h, 1.0, &freqs);
        for i in [0, 17, 39] {
            assert_eq!(all[i], dft_complex(&h, 1.0, &[freqs[i]])[0]);
        }
    }
}
