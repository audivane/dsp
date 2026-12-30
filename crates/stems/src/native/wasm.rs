//! WASM SIMD128 kernels: the wasm32 counterpart of the x86-64 kernels in
//! `x86.rs`.
//!
//! Compiled only when the target is `wasm32` and enables `simd128` (the
//! browser engine's `wasm32-wasip1-threads` target, see `.cargo/config.toml`),
//! so every intrinsics call below has its feature at compile time. Each
//! entry checks its slice lengths with the same asserts as the scalar
//! kernels before the call; loads and stores are unaligned and stay within
//! the checked slices. SIMD128 has no fused multiply-add, so products and
//! sums are unfused here; results match the scalar reference to rounding,
//! not bit for bit.

use super::kernels::{self as k, Kernels};
use std::arch::wasm32::*;

pub(super) static KERNELS: Kernels = Kernels {
    name: "wasm-simd128",
    mv,
    mv_i8,
    mm,
    softmax,
    gates,
    silu,
    rmsnorm,
};

fn mv(x: &[f32], w: &[f32], b: Option<&[f32]>, out: &mut [f32]) {
    k::check_mv(x.len(), w.len(), b, out.len());
    mv_wasm(x, w, b, out);
}

fn mv_i8(x: &[f32], w: &[i8], s: &[f32], b: Option<&[f32]>, out: &mut [f32]) {
    k::check_mv(x.len(), w.len(), b, out.len());
    assert_eq!(s.len(), out.len(), "mv_i8: scales");
    mv_i8_wasm(x, w, s, b, out);
}

fn mm(x: &[f32], m: usize, w: &[f32], b: &[f32], out: &mut [f32]) {
    k::check_mm(x.len(), m, w.len(), b.len(), out.len());
    mm_wasm(x, m, w, b, out);
}

fn gates(gi: &[f32], gh: &[f32], h: &mut [f32]) {
    k::check_gates(gi.len(), gh.len(), h.len());
    gates_wasm(gi, gh, h);
}

fn silu(v: &mut [f32]) {
    silu_wasm(v);
}

fn rmsnorm(v: &mut [f32], g: &[f32]) {
    k::check_rmsnorm(v.len(), g.len());
    rmsnorm_wasm(v, g);
}

/// Four `f32` from `p`. Unaligned: the caller only guarantees four
/// readable `f32` at `p`.
#[inline(always)]
fn load4(p: *const f32) -> v128 {
    // SAFETY: the caller guarantees four readable `f32` at `p`.
    unsafe { v128_load(p.cast()) }
}

/// Store four `f32` to `p`. Unaligned: the caller only guarantees four
/// writable `f32` at `p`.
#[inline(always)]
fn store4(p: *mut f32, a: v128) {
    // SAFETY: the caller guarantees four writable `f32` at `p`.
    unsafe { v128_store(p.cast(), a) }
}

/// `out = b + x · W` (lengths checked by the caller: `w.len() ==
/// x.len() · out.len()`). Four input rows per pass over eight-column
/// blocks (two `f32x4` accumulators); the last `out.len() % 8` columns in
/// scalar code.
fn mv_wasm(x: &[f32], w: &[f32], b: Option<&[f32]>, out: &mut [f32]) {
    let n = out.len();
    let kk = x.len();
    match b {
        Some(b) => out.copy_from_slice(b),
        None => out.fill(0.0),
    }
    if n == 0 {
        return;
    }
    let n8 = n / 8 * 8;
    let op = out.as_mut_ptr();
    let wp = w.as_ptr();
    let mut i = 0;
    while i + 4 <= kk {
        let (x0, x1, x2, x3) = (
            f32x4_splat(x[i]),
            f32x4_splat(x[i + 1]),
            f32x4_splat(x[i + 2]),
            f32x4_splat(x[i + 3]),
        );
        let mut j = 0;
        while j < n8 {
            // SAFETY: rows i..i+4 < kk and columns j..j+8 <= n, so every
            // offset is below kk · n == w.len() (and n == out.len()).
            unsafe {
                let (w0, w1) = (wp.add(i * n + j), wp.add((i + 1) * n + j));
                let (w2, w3) = (wp.add((i + 2) * n + j), wp.add((i + 3) * n + j));
                let mut a0 = load4(op.add(j));
                let mut a1 = load4(op.add(j + 4));
                a0 = f32x4_add(a0, f32x4_mul(x0, load4(w0)));
                a0 = f32x4_add(a0, f32x4_mul(x1, load4(w1)));
                a0 = f32x4_add(a0, f32x4_mul(x2, load4(w2)));
                a0 = f32x4_add(a0, f32x4_mul(x3, load4(w3)));
                a1 = f32x4_add(a1, f32x4_mul(x0, load4(w0.add(4))));
                a1 = f32x4_add(a1, f32x4_mul(x1, load4(w1.add(4))));
                a1 = f32x4_add(a1, f32x4_mul(x2, load4(w2.add(4))));
                a1 = f32x4_add(a1, f32x4_mul(x3, load4(w3.add(4))));
                store4(op.add(j), a0);
                store4(op.add(j + 4), a1);
            }
            j += 8;
        }
        for j in n8..n {
            let o = &mut out[j];
            *o += x[i] * w[i * n + j];
            *o += x[i + 1] * w[(i + 1) * n + j];
            *o += x[i + 2] * w[(i + 2) * n + j];
            *o += x[i + 3] * w[(i + 3) * n + j];
        }
        i += 4;
    }
    while i < kk {
        let xv = f32x4_splat(x[i]);
        let mut j = 0;
        while j < n8 {
            // SAFETY: as above, for the single row i < kk.
            unsafe {
                let r = wp.add(i * n + j);
                let a0 = f32x4_add(load4(op.add(j)), f32x4_mul(xv, load4(r)));
                let a1 = f32x4_add(load4(op.add(j + 4)), f32x4_mul(xv, load4(r.add(4))));
                store4(op.add(j), a0);
                store4(op.add(j + 4), a1);
            }
            j += 8;
        }
        for j in n8..n {
            out[j] += x[i] * w[i * n + j];
        }
        i += 1;
    }
}

/// Eight `i8` weights from `p` as two `f32x4` vectors (low four, high
/// four).
///
/// # Safety
/// `p..p + 8` must be readable.
#[inline(always)]
unsafe fn load_i8x8(p: *const i8) -> (v128, v128) {
    // SAFETY: the caller guarantees eight readable bytes at `p`.
    let raw = unsafe { v128_load64_zero(p.cast()) };
    let wide = i16x8_extend_low_i8x16(raw);
    (
        f32x4_convert_i32x4(i32x4_extend_low_i16x8(wide)),
        f32x4_convert_i32x4(i32x4_extend_high_i16x8(wide)),
    )
}

/// [`mv_wasm`] with `i8` weights, dequantized on the fly; each column's
/// scale applies once at the end.
fn mv_i8_wasm(x: &[f32], w: &[i8], s: &[f32], b: Option<&[f32]>, out: &mut [f32]) {
    let n = out.len();
    let kk = x.len();
    out.fill(0.0);
    if n == 0 {
        return;
    }
    let op = out.as_mut_ptr();
    let wp = w.as_ptr();
    let n8 = n / 8 * 8;
    let mut i = 0;
    while i + 4 <= kk {
        let (x0, x1, x2, x3) = (
            f32x4_splat(x[i]),
            f32x4_splat(x[i + 1]),
            f32x4_splat(x[i + 2]),
            f32x4_splat(x[i + 3]),
        );
        let mut j = 0;
        while j < n8 {
            // SAFETY: rows i..i+4 < kk and columns j..j+8 <= n: every
            // eight-byte load ends at or below kk · n == w.len().
            unsafe {
                let (r0, r1, r2, r3) = (
                    wp.add(i * n + j),
                    wp.add((i + 1) * n + j),
                    wp.add((i + 2) * n + j),
                    wp.add((i + 3) * n + j),
                );
                let (a00, a01) = load_i8x8(r0);
                let (a10, a11) = load_i8x8(r1);
                let (a20, a21) = load_i8x8(r2);
                let (a30, a31) = load_i8x8(r3);
                let mut a0 = load4(op.add(j));
                let mut a1 = load4(op.add(j + 4));
                a0 = f32x4_add(a0, f32x4_mul(x0, a00));
                a0 = f32x4_add(a0, f32x4_mul(x1, a10));
                a0 = f32x4_add(a0, f32x4_mul(x2, a20));
                a0 = f32x4_add(a0, f32x4_mul(x3, a30));
                a1 = f32x4_add(a1, f32x4_mul(x0, a01));
                a1 = f32x4_add(a1, f32x4_mul(x1, a11));
                a1 = f32x4_add(a1, f32x4_mul(x2, a21));
                a1 = f32x4_add(a1, f32x4_mul(x3, a31));
                store4(op.add(j), a0);
                store4(op.add(j + 4), a1);
            }
            j += 8;
        }
        for j in n8..n {
            let o = &mut out[j];
            for r in i..i + 4 {
                *o += x[r] * f32::from(w[r * n + j]);
            }
        }
        i += 4;
    }
    while i < kk {
        let xv = f32x4_splat(x[i]);
        let mut j = 0;
        while j < n8 {
            // SAFETY: as above, for the single row i < kk.
            unsafe {
                let (w0, w1) = load_i8x8(wp.add(i * n + j));
                let a0 = f32x4_add(load4(op.add(j)), f32x4_mul(xv, w0));
                let a1 = f32x4_add(load4(op.add(j + 4)), f32x4_mul(xv, w1));
                store4(op.add(j), a0);
                store4(op.add(j + 4), a1);
            }
            j += 8;
        }
        for j in n8..n {
            out[j] += x[i] * f32::from(w[i * n + j]);
        }
        i += 1;
    }
    // Scale (and bias) four columns at a time, then the last 0..3 scalar.
    let n4 = n / 4 * 4;
    let sp = s.as_ptr();
    let mut j = 0;
    match b {
        Some(b) => {
            let bp = b.as_ptr();
            while j < n4 {
                // SAFETY: j + 4 <= n4 <= n; s, b and out all have n lanes.
                unsafe {
                    let o = f32x4_add(
                        f32x4_mul(load4(op.add(j)), load4(sp.add(j))),
                        load4(bp.add(j)),
                    );
                    store4(op.add(j), o);
                }
                j += 4;
            }
            for ((o, s), b) in out[j..].iter_mut().zip(&s[j..]).zip(&b[j..]) {
                *o = (*o) * (*s) + *b;
            }
        }
        None => {
            while j < n4 {
                // SAFETY: j + 4 <= n4 <= n; s and out both have n lanes.
                unsafe {
                    let o = f32x4_mul(load4(op.add(j)), load4(sp.add(j)));
                    store4(op.add(j), o);
                }
                j += 4;
            }
            for (o, s) in out[j..].iter_mut().zip(&s[j..]) {
                *o *= *s;
            }
        }
    }
}

/// Rows in blocks of four and columns in blocks of eight (two `f32x4`
/// accumulators per row), with scalar trailing columns and leftover rows
/// handled by [`mv_wasm`].
fn mm_wasm(x: &[f32], m: usize, w: &[f32], b: &[f32], out: &mut [f32]) {
    let n = b.len();
    let kk = x.len() / m;
    if n == 0 {
        return;
    }
    let n8 = n / 8 * 8;
    let full = m / 4 * 4;
    let xp = x.as_ptr();
    let wp = w.as_ptr();
    let bp = b.as_ptr();
    let op = out.as_mut_ptr();
    for r in (0..full).step_by(4) {
        for j in (0..n8).step_by(8) {
            // SAFETY: r + 4 <= full <= m and j + 8 <= n; w is [kk][n] and
            // out is [m][n] (checked by the caller).
            let (b0, b1) = unsafe { (load4(bp.add(j)), load4(bp.add(j + 4))) };
            let (mut a00, mut a01) = (b0, b1);
            let (mut a10, mut a11) = (b0, b1);
            let (mut a20, mut a21) = (b0, b1);
            let (mut a30, mut a31) = (b0, b1);
            for k in 0..kk {
                // SAFETY: k < kk, j + 8 <= n and rows r..r+4 < m.
                let (w0, w1) = unsafe { (load4(wp.add(k * n + j)), load4(wp.add(k * n + j + 4))) };
                let (x0, x1, x2, x3) = unsafe {
                    (
                        f32x4_splat(*xp.add(r * kk + k)),
                        f32x4_splat(*xp.add((r + 1) * kk + k)),
                        f32x4_splat(*xp.add((r + 2) * kk + k)),
                        f32x4_splat(*xp.add((r + 3) * kk + k)),
                    )
                };
                a00 = f32x4_add(a00, f32x4_mul(x0, w0));
                a01 = f32x4_add(a01, f32x4_mul(x0, w1));
                a10 = f32x4_add(a10, f32x4_mul(x1, w0));
                a11 = f32x4_add(a11, f32x4_mul(x1, w1));
                a20 = f32x4_add(a20, f32x4_mul(x2, w0));
                a21 = f32x4_add(a21, f32x4_mul(x2, w1));
                a30 = f32x4_add(a30, f32x4_mul(x3, w0));
                a31 = f32x4_add(a31, f32x4_mul(x3, w1));
            }
            // SAFETY: stores in rows r..r+4, columns j..j+8 < n.
            unsafe {
                let (r0, r1) = (op.add(r * n + j), op.add((r + 1) * n + j));
                let (r2, r3) = (op.add((r + 2) * n + j), op.add((r + 3) * n + j));
                store4(r0, a00);
                store4(r0.add(4), a01);
                store4(r1, a10);
                store4(r1.add(4), a11);
                store4(r2, a20);
                store4(r2.add(4), a21);
                store4(r3, a30);
                store4(r3.add(4), a31);
            }
        }
        for j in n8..n {
            for q in r..r + 4 {
                let mut a = b[j];
                for k in 0..kk {
                    a += x[q * kk + k] * w[k * n + j];
                }
                out[q * n + j] = a;
            }
        }
    }
    for r in full..m {
        mv_wasm(
            &x[r * kk..(r + 1) * kk],
            w,
            Some(b),
            &mut out[r * n..(r + 1) * n],
        );
    }
}

/// `exp` as `2^n · p(f)`, the SIMD form of [`k::exp_fast`]. Unfused
/// (SIMD128 has no FMA); clamping and lane conversion match the scalar.
#[inline(always)]
fn exp_fast4(x: v128) -> v128 {
    let t = f32x4_mul(
        f32x4_min(f32x4_max(x, f32x4_splat(-87.0)), f32x4_splat(88.0)),
        f32x4_splat(std::f32::consts::LOG2_E),
    );
    let magic = f32x4_splat(12_582_912.0);
    let n = f32x4_sub(f32x4_add(t, magic), magic);
    let f = f32x4_sub(t, n);
    let mut p = f32x4_splat(1.540_353e-4);
    p = f32x4_add(f32x4_mul(p, f), f32x4_splat(1.333_355e-3));
    p = f32x4_add(f32x4_mul(p, f), f32x4_splat(9.618_129e-3));
    p = f32x4_add(f32x4_mul(p, f), f32x4_splat(5.550_411e-2));
    p = f32x4_add(f32x4_mul(p, f), f32x4_splat(2.402_265e-1));
    p = f32x4_add(f32x4_mul(p, f), f32x4_splat(6.931_472e-1));
    p = f32x4_add(f32x4_mul(p, f), f32x4_splat(1.0));
    let biased = i32x4_add(i32x4_trunc_sat_f32x4(n), i32x4_splat(127));
    f32x4_mul(i32x4_shl(biased, 23), p)
}

fn softmax(row: &mut [f32]) {
    let max = row.iter().copied().fold(f32::NEG_INFINITY, f32::max);
    let (blocks, rest) = row.as_chunks_mut::<4>();
    for block in blocks {
        let shifted = f32x4_sub(load4(block.as_ptr()), f32x4_splat(max));
        let values = v128_andnot(exp_fast4(shifted), f32x4_lt(shifted, f32x4_splat(-87.0)));
        store4(block.as_mut_ptr(), values);
    }
    for x in rest {
        *x = (*x - max).exp();
    }
    k::normalize(row);
}

#[inline(always)]
fn sigmoid4(x: v128) -> v128 {
    let one = f32x4_splat(1.0);
    f32x4_div(one, f32x4_add(one, exp_fast4(f32x4_neg(x))))
}

#[inline(always)]
fn tanh4(x: v128) -> v128 {
    let two = f32x4_splat(2.0);
    f32x4_sub(
        f32x4_mul(two, sigmoid4(f32x4_mul(two, x))),
        f32x4_splat(1.0),
    )
}

fn gates_wasm(gi: &[f32], gh: &[f32], h: &mut [f32]) {
    let n = h.len();
    let (ir, rest) = gi.split_at(n);
    let (iz, inn) = rest.split_at(n);
    let (hr, rest) = gh.split_at(n);
    let (hz, hn) = rest.split_at(n);
    let n4 = n / 4 * 4;
    let (irp, izp, inp) = (ir.as_ptr(), iz.as_ptr(), inn.as_ptr());
    let (hrp, hzp, hnp) = (hr.as_ptr(), hz.as_ptr(), hn.as_ptr());
    let hp = h.as_mut_ptr();
    let mut j = 0;
    while j < n4 {
        // SAFETY: j + 4 <= n4 <= n, so every slice has four lanes at j.
        unsafe {
            let r = sigmoid4(f32x4_add(load4(irp.add(j)), load4(hrp.add(j))));
            let z = sigmoid4(f32x4_add(load4(izp.add(j)), load4(hzp.add(j))));
            let nn = tanh4(f32x4_add(
                load4(inp.add(j)),
                f32x4_mul(r, load4(hnp.add(j))),
            ));
            let out = f32x4_add(nn, f32x4_mul(z, f32x4_sub(load4(hp.add(j)), nn)));
            store4(hp.add(j), out);
        }
        j += 4;
    }
    for j in n4..n {
        let r = k::sigmoid(ir[j] + hr[j]);
        let z = k::sigmoid(iz[j] + hz[j]);
        let nn = k::tanh(inn[j] + r * hn[j]);
        h[j] = nn + z * (h[j] - nn);
    }
}

fn silu_wasm(v: &mut [f32]) {
    let n = v.len();
    let n4 = n / 4 * 4;
    let p = v.as_mut_ptr();
    let mut i = 0;
    while i < n4 {
        // SAFETY: i + 4 <= n4 <= n.
        unsafe {
            let x = load4(p.add(i));
            store4(p.add(i), f32x4_mul(x, sigmoid4(x)));
        }
        i += 4;
    }
    for x in &mut v[n4..] {
        *x *= k::sigmoid(*x);
    }
}

fn rmsnorm_wasm(v: &mut [f32], g: &[f32]) {
    let width = g.len();
    let gp = g.as_ptr();
    let n4 = width / 4 * 4;
    for row in v.chunks_exact_mut(width) {
        let rp = row.as_ptr();
        let (mut a0, mut a1) = (f32x4_splat(0.0), f32x4_splat(0.0));
        let mut i = 0;
        while i + 8 <= width {
            // SAFETY: i + 8 <= width == row.len().
            let (x0, x1) = unsafe { (load4(rp.add(i)), load4(rp.add(i + 4))) };
            a0 = f32x4_add(a0, f32x4_mul(x0, x0));
            a1 = f32x4_add(a1, f32x4_mul(x1, x1));
            i += 8;
        }
        while i < n4 {
            // SAFETY: i + 4 <= n4 <= width == row.len().
            let x = unsafe { load4(rp.add(i)) };
            a0 = f32x4_add(a0, f32x4_mul(x, x));
            i += 4;
        }
        let a = f32x4_add(a0, a1);
        let mut sum = f32x4_extract_lane::<0>(a)
            + f32x4_extract_lane::<1>(a)
            + f32x4_extract_lane::<2>(a)
            + f32x4_extract_lane::<3>(a);
        for &x in &row[n4..] {
            sum += x * x;
        }
        let ms = sum / width as f32;
        let s = 1.0 / (ms + 1e-6).sqrt();
        let sv = f32x4_splat(s);
        let rp = row.as_mut_ptr();
        let mut i = 0;
        while i < n4 {
            // SAFETY: i + 4 <= n4 <= width; g has width lanes.
            unsafe {
                let x = load4(rp.add(i));
                let w = load4(gp.add(i));
                store4(rp.add(i), f32x4_mul(f32x4_mul(x, sv), w));
            }
            i += 4;
        }
        for (x, w) in row[n4..].iter_mut().zip(&g[n4..]) {
            *x = *x * s * w;
        }
    }
}
