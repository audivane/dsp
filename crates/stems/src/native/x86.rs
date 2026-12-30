//! AVX2 and FMA kernels: the only unsafe code of the native engine.
//!
//! [`table`] hands the table out only after runtime detection of both
//! features, so every `#[target_feature]` call below runs on a CPU that
//! has them. Each entry checks its slice lengths with the same asserts as
//! the scalar kernels before the call; loads and stores are unaligned and
//! stay within the checked slices. The matrix-vector products and softmax use
//! explicit intrinsics; the other kernels are the scalar bodies compiled
//! for AVX2 and FMA (they vectorize).

use super::kernels::{self as k, Kernels};
use std::arch::x86_64::*;

static AVX2: Kernels = Kernels {
    name: "avx2+fma",
    mv,
    mv_i8,
    mm,
    softmax,
    gates,
    silu,
    rmsnorm,
};

/// The AVX2 and FMA table, if this CPU has both.
pub fn table() -> Option<&'static Kernels> {
    (is_x86_feature_detected!("avx2") && is_x86_feature_detected!("fma")).then_some(&AVX2)
}

fn mv(x: &[f32], w: &[f32], b: Option<&[f32]>, out: &mut [f32]) {
    k::check_mv(x.len(), w.len(), b, out.len());
    // SAFETY: reachable only through `table()`, after detection.
    unsafe { mv_avx2(x, w, b, out) }
}

fn mv_i8(x: &[f32], w: &[i8], s: &[f32], b: Option<&[f32]>, out: &mut [f32]) {
    k::check_mv(x.len(), w.len(), b, out.len());
    assert_eq!(s.len(), out.len(), "mv_i8: scales");
    // SAFETY: reachable only through `table()`, after detection.
    unsafe { mv_i8_avx2(x, w, s, b, out) }
}

fn mm(x: &[f32], m: usize, w: &[f32], b: &[f32], out: &mut [f32]) {
    k::check_mm(x.len(), m, w.len(), b.len(), out.len());
    // SAFETY: reachable only through `table()`, after detection.
    unsafe { mm_avx2(x, m, w, b, out) }
}

fn softmax(row: &mut [f32]) {
    // SAFETY: reachable only through `table()`, after detection.
    unsafe { softmax_avx2(row) }
}

fn gates(gi: &[f32], gh: &[f32], h: &mut [f32]) {
    k::check_gates(gi.len(), gh.len(), h.len());
    // SAFETY: reachable only through `table()`, after detection.
    unsafe { gates_avx2(gi, gh, h) }
}

fn silu(v: &mut [f32]) {
    // SAFETY: reachable only through `table()`, after detection.
    unsafe { silu_avx2(v) }
}

fn rmsnorm(v: &mut [f32], g: &[f32]) {
    k::check_rmsnorm(v.len(), g.len());
    // SAFETY: reachable only through `table()`, after detection.
    unsafe { rmsnorm_avx2(v, g) }
}

/// `out = b + x · W` (lengths checked by the caller: `w.len() ==
/// x.len() · out.len()`). Four input rows per pass over eight-column
/// blocks; the last `out.len() % 8` columns in scalar code.
#[target_feature(enable = "avx2,fma")]
fn mv_avx2(x: &[f32], w: &[f32], b: Option<&[f32]>, out: &mut [f32]) {
    let n = out.len();
    let kk = x.len();
    match b {
        Some(b) => out.copy_from_slice(b),
        None => out.fill(0.0),
    }
    let n8 = n / 8 * 8;
    let op = out.as_mut_ptr();
    let wp = w.as_ptr();
    let mut i = 0;
    while i + 4 <= kk {
        let (x0, x1, x2, x3) = (
            _mm256_set1_ps(x[i]),
            _mm256_set1_ps(x[i + 1]),
            _mm256_set1_ps(x[i + 2]),
            _mm256_set1_ps(x[i + 3]),
        );
        let mut j = 0;
        while j < n8 {
            // SAFETY: rows i..i+4 < kk and columns j..j+8 <= n, so every
            // offset is below kk · n == w.len() (and n == out.len()).
            unsafe {
                let mut a = _mm256_loadu_ps(op.add(j));
                a = _mm256_fmadd_ps(x0, _mm256_loadu_ps(wp.add(i * n + j)), a);
                a = _mm256_fmadd_ps(x1, _mm256_loadu_ps(wp.add((i + 1) * n + j)), a);
                a = _mm256_fmadd_ps(x2, _mm256_loadu_ps(wp.add((i + 2) * n + j)), a);
                a = _mm256_fmadd_ps(x3, _mm256_loadu_ps(wp.add((i + 3) * n + j)), a);
                _mm256_storeu_ps(op.add(j), a);
            }
            j += 8;
        }
        for j in n8..n {
            let o = &mut out[j];
            *o = x[i + 3].mul_add(
                w[(i + 3) * n + j],
                x[i + 2].mul_add(
                    w[(i + 2) * n + j],
                    x[i + 1].mul_add(w[(i + 1) * n + j], x[i].mul_add(w[i * n + j], *o)),
                ),
            );
        }
        i += 4;
    }
    while i < kk {
        let xv = _mm256_set1_ps(x[i]);
        let mut j = 0;
        while j < n8 {
            // SAFETY: as above, for the single row i < kk.
            unsafe {
                let a = _mm256_fmadd_ps(
                    xv,
                    _mm256_loadu_ps(wp.add(i * n + j)),
                    _mm256_loadu_ps(op.add(j)),
                );
                _mm256_storeu_ps(op.add(j), a);
            }
            j += 8;
        }
        for j in n8..n {
            out[j] = x[i].mul_add(w[i * n + j], out[j]);
        }
        i += 1;
    }
}

/// Eight `i8` weights from `p` as `f32`.
///
/// # Safety
/// `p..p + 8` must be readable; the caller enables AVX2.
#[target_feature(enable = "avx2,fma")]
unsafe fn load_i8x8(p: *const i8) -> __m256 {
    // SAFETY: the caller guarantees eight readable bytes at `p`.
    unsafe { _mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(_mm_loadl_epi64(p as *const __m128i))) }
}

/// [`mv_avx2`] with `i8` weights, dequantized on the fly; each column's
/// scale applies once at the end.
#[target_feature(enable = "avx2,fma")]
fn mv_i8_avx2(x: &[f32], w: &[i8], s: &[f32], b: Option<&[f32]>, out: &mut [f32]) {
    let n = out.len();
    let kk = x.len();
    out.fill(0.0);
    let n8 = n / 8 * 8;
    let op = out.as_mut_ptr();
    let wp = w.as_ptr();
    let mut i = 0;
    while i + 4 <= kk {
        let (x0, x1, x2, x3) = (
            _mm256_set1_ps(x[i]),
            _mm256_set1_ps(x[i + 1]),
            _mm256_set1_ps(x[i + 2]),
            _mm256_set1_ps(x[i + 3]),
        );
        let mut j = 0;
        while j < n8 {
            // SAFETY: rows i..i+4 < kk and columns j..j+8 <= n: every
            // eight-byte load ends at or below kk · n == w.len().
            unsafe {
                let mut a = _mm256_loadu_ps(op.add(j));
                a = _mm256_fmadd_ps(x0, load_i8x8(wp.add(i * n + j)), a);
                a = _mm256_fmadd_ps(x1, load_i8x8(wp.add((i + 1) * n + j)), a);
                a = _mm256_fmadd_ps(x2, load_i8x8(wp.add((i + 2) * n + j)), a);
                a = _mm256_fmadd_ps(x3, load_i8x8(wp.add((i + 3) * n + j)), a);
                _mm256_storeu_ps(op.add(j), a);
            }
            j += 8;
        }
        for j in n8..n {
            let o = &mut out[j];
            for r in i..i + 4 {
                *o = x[r].mul_add(f32::from(w[r * n + j]), *o);
            }
        }
        i += 4;
    }
    while i < kk {
        let xv = _mm256_set1_ps(x[i]);
        let mut j = 0;
        while j < n8 {
            // SAFETY: as above, for the single row i < kk.
            unsafe {
                let a =
                    _mm256_fmadd_ps(xv, load_i8x8(wp.add(i * n + j)), _mm256_loadu_ps(op.add(j)));
                _mm256_storeu_ps(op.add(j), a);
            }
            j += 8;
        }
        for j in n8..n {
            out[j] = x[i].mul_add(f32::from(w[i * n + j]), out[j]);
        }
        i += 1;
    }
    match b {
        Some(b) => {
            for ((o, s), b) in out.iter_mut().zip(s).zip(b) {
                *o = o.mul_add(*s, *b);
            }
        }
        None => {
            for (o, s) in out.iter_mut().zip(s) {
                *o *= s;
            }
        }
    }
}

#[target_feature(enable = "avx2,fma")]
fn mm_avx2(x: &[f32], m: usize, w: &[f32], b: &[f32], out: &mut [f32]) {
    let n = b.len();
    let k = x.len() / m;
    if n >= 64 && n.is_multiple_of(8) && k.is_multiple_of(4) {
        // SAFETY: check_mm validated the shapes and the guard ensures full tiles.
        match m {
            2 => return unsafe { mm_stream::<2>(x, w, b, out) },
            3 => return unsafe { mm_stream::<3>(x, w, b, out) },
            _ => {}
        }
    }
    // Seven hops is a common batch at 48 kHz. Avoid three independent
    // weight scans for the tail of the four-row kernel. The fused R48B
    // projection similarly has two rows left after two six-row tiles.
    if m == 7 || m == 14 {
        let rows = m / 6 * 6;
        for r in (0..rows).step_by(6) {
            // SAFETY: check_mm validated all products. Each slice is six rows.
            unsafe { mm_six(&x[r * k..(r + 6) * k], w, b, &mut out[r * n..(r + 6) * n]) };
        }
        return mm_avx2(&x[rows * k..], m - rows, w, b, &mut out[rows * n..]);
    }
    if matches!(m, 6 | 12 | 96) {
        // SAFETY: check_mm validated all three products and m is a multiple of six.
        for r in (0..m).step_by(6) {
            let inputs = &x[r * k..(r + 6) * k];
            let outputs = &mut out[r * n..(r + 6) * n];
            unsafe { mm_six(inputs, w, b, outputs) };
        }
        return;
    }
    k::mm_body(x, m, w, b, out)
}

/// Keep six rows of two vectors in registers throughout the reduction.
/// Each output starts at its bias and sees the same FMA sequence as mv.
///
/// # Safety
/// Shapes must pass check_mm for six rows.
#[target_feature(enable = "avx2,fma")]
unsafe fn mm_six(x: &[f32], w: &[f32], b: &[f32], out: &mut [f32]) {
    let n = b.len();
    let k = x.len() / 6;
    let full = n / 16 * 16;
    for j in (0..full).step_by(16) {
        // SAFETY: j..j+16 is inside each bias, weight and output row.
        // For r < 6 and i < k, r*k+i is within the six input rows.
        unsafe {
            let bias = b.as_ptr().add(j);
            let mut acc = [[_mm256_loadu_ps(bias), _mm256_loadu_ps(bias.add(8))]; 6];
            for i in 0..k {
                let weights = w.as_ptr().add(i * n + j);
                let lo = _mm256_loadu_ps(weights);
                let hi = _mm256_loadu_ps(weights.add(8));
                for (r, [a, c]) in acc.iter_mut().enumerate() {
                    let input = _mm256_set1_ps(*x.get_unchecked(r * k + i));
                    *a = _mm256_fmadd_ps(input, lo, *a);
                    *c = _mm256_fmadd_ps(input, hi, *c);
                }
            }
            for (r, [lo, hi]) in acc.into_iter().enumerate() {
                let dst = out.as_mut_ptr().add(r * n + j);
                _mm256_storeu_ps(dst, lo);
                _mm256_storeu_ps(dst.add(8), hi);
            }
        }
    }
    for j in (full..n).step_by(8) {
        let mask = lane_mask((n - j).min(8));
        // SAFETY: only columns j..min(j+8,n) are active, including for
        // six-column attention. Input indices have the same bounds as above.
        unsafe {
            let mut acc = [_mm256_maskload_ps(b.as_ptr().add(j), mask); 6];
            for i in 0..k {
                let weights = _mm256_maskload_ps(w.as_ptr().add(i * n + j), mask);
                for (r, a) in acc.iter_mut().enumerate() {
                    let input = _mm256_set1_ps(*x.get_unchecked(r * k + i));
                    *a = _mm256_fmadd_ps(input, weights, *a);
                }
            }
            for (r, a) in acc.into_iter().enumerate() {
                _mm256_maskstore_ps(out.as_mut_ptr().add(r * n + j), mask, a);
            }
        }
    }
}

#[target_feature(enable = "avx2,fma")]
fn lane_mask(len: usize) -> __m256i {
    _mm256_cmpgt_epi32(
        _mm256_set1_epi32(len as i32),
        _mm256_setr_epi32(0, 1, 2, 3, 4, 5, 6, 7),
    )
}

/// Stream four weight rows at a time as in mv_avx2, sharing each load
/// across the two or three hops in a short batch.
///
/// # Safety
/// Shapes must pass check_mm with M rows, k divisible by 4 and
/// nonzero n divisible by 8.
#[target_feature(enable = "avx2,fma")]
unsafe fn mm_stream<const M: usize>(x: &[f32], w: &[f32], b: &[f32], out: &mut [f32]) {
    let n = b.len();
    let k = x.len() / M;
    for row in out.chunks_exact_mut(n) {
        row.copy_from_slice(b);
    }
    let op = out.as_mut_ptr();
    for i in (0..k).step_by(4) {
        let mut inputs = [[_mm256_setzero_ps(); 4]; M];
        for (r, row) in inputs.iter_mut().enumerate() {
            for (t, v) in row.iter_mut().enumerate() {
                *v = _mm256_set1_ps(x[r * k + i + t]);
            }
        }
        for j in (0..n).step_by(8) {
            // SAFETY: check_mm verified M*n outputs and k*n weights.
            // k and n are multiples of 4 and 8, so both tiles are full.
            unsafe {
                let mut acc = [_mm256_setzero_ps(); M];
                for (r, a) in acc.iter_mut().enumerate() {
                    *a = _mm256_loadu_ps(op.add(r * n + j));
                }
                for t in 0..4 {
                    let v = _mm256_loadu_ps(w.as_ptr().add((i + t) * n + j));
                    for (a, row) in acc.iter_mut().zip(&inputs) {
                        *a = _mm256_fmadd_ps(row[t], v, *a);
                    }
                }
                for (r, a) in acc.into_iter().enumerate() {
                    _mm256_storeu_ps(op.add(r * n + j), a);
                }
            }
        }
    }
}

/// [`k::exp_fast`] for max-shifted scores. Values below the approximation
/// range (including masked positions) can be dropped before normalization.
#[target_feature(enable = "avx2,fma")]
fn softmax_avx2(row: &mut [f32]) {
    let max = row.iter().copied().fold(f32::NEG_INFINITY, f32::max);
    let (blocks, rest) = row.as_chunks_mut::<8>();
    for block in blocks {
        // SAFETY: each block contains exactly eight scores.
        let scores = unsafe { _mm256_loadu_ps(block.as_ptr()) };
        let values = shifted_exp(scores, max);
        // SAFETY: the whole block is writable.
        unsafe { _mm256_storeu_ps(block.as_mut_ptr(), values) };
    }
    if !rest.is_empty() {
        let mask = lane_mask(rest.len());
        // SAFETY: only the remaining scores are loaded and stored.
        unsafe {
            let scores = _mm256_maskload_ps(rest.as_ptr(), mask);
            // Inactive zeros could overflow the exponent for a very negative max.
            let scores = _mm256_blendv_ps(_mm256_set1_ps(max), scores, _mm256_castsi256_ps(mask));
            _mm256_maskstore_ps(rest.as_mut_ptr(), mask, shifted_exp(scores, max));
        }
    }
    k::normalize(row);
}

#[target_feature(enable = "avx2,fma")]
fn shifted_exp(scores: __m256, max: f32) -> __m256 {
    let floor = _mm256_set1_ps(-87.0);
    let x = _mm256_sub_ps(scores, _mm256_set1_ps(max));
    let t = _mm256_mul_ps(
        _mm256_max_ps(floor, x),
        _mm256_set1_ps(std::f32::consts::LOG2_E),
    );
    let n = _mm256_round_ps::<{ _MM_FROUND_TO_NEAREST_INT | _MM_FROUND_NO_EXC }>(t);
    let f = _mm256_sub_ps(t, n);
    let mut p = _mm256_set1_ps(1.540_353e-4);
    p = _mm256_fmadd_ps(p, f, _mm256_set1_ps(1.333_355e-3));
    p = _mm256_fmadd_ps(p, f, _mm256_set1_ps(9.618_129e-3));
    p = _mm256_fmadd_ps(p, f, _mm256_set1_ps(5.550_411e-2));
    p = _mm256_fmadd_ps(p, f, _mm256_set1_ps(2.402_265e-1));
    p = _mm256_fmadd_ps(p, f, _mm256_set1_ps(6.931_472e-1));
    p = _mm256_fmadd_ps(p, f, _mm256_set1_ps(1.0));
    let biased = _mm256_add_epi32(_mm256_cvttps_epi32(n), _mm256_set1_epi32(127));
    let pow = _mm256_castsi256_ps(_mm256_slli_epi32::<23>(biased));
    _mm256_andnot_ps(_mm256_cmp_ps::<_CMP_LT_OQ>(x, floor), _mm256_mul_ps(pow, p))
}

#[target_feature(enable = "avx2,fma")]
fn gates_avx2(gi: &[f32], gh: &[f32], h: &mut [f32]) {
    k::gates_body(gi, gh, h)
}

#[target_feature(enable = "avx2,fma")]
fn silu_avx2(v: &mut [f32]) {
    k::silu_body(v)
}

#[target_feature(enable = "avx2,fma")]
fn rmsnorm_avx2(v: &mut [f32], g: &[f32]) {
    k::rmsnorm_body(v, g)
}
