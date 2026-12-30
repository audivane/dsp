//! The native engine's inner loops behind one table ([`Kernels`]), chosen
//! once when a model loads: AVX2 and FMA on x86-64 (`x86.rs`), SIMD128 on
//! wasm32 (`wasm.rs`), or the scalar reference here (always compiled; the
//! test oracle). Every entry checks its slice lengths before it runs, so a
//! table entry never reads or writes out of bounds whatever the caller
//! passes.

/// `out = b + x · W` (`x`, `W`, `b`, `out`).
pub type MvFn = fn(&[f32], &[f32], Option<&[f32]>, &mut [f32]);
/// `out = b + scale · (x · W)` with `i8` weights (`x`, `W`, scales, `b`,
/// `out`).
pub type MvI8Fn = fn(&[f32], &[i8], &[f32], Option<&[f32]>, &mut [f32]);
/// `out[m][n] = b + x[m][k] · W[k][n]` (`x`, `m`, `W`, `b`, `out`).
pub type MmFn = fn(&[f32], usize, &[f32], &[f32], &mut [f32]);

/// One implementation of the engine's kernels.
pub struct Kernels {
    pub name: &'static str,
    /// `out = b + x · W`, `W` row-major `[x.len()][out.len()]`.
    pub mv: MvFn,
    /// [`Self::mv`] with `i8` weights and one scale per output column:
    /// `out[j] = b[j] + scale[j] · Σ x[i] · W[i][j]`.
    pub mv_i8: MvI8Fn,
    /// `out[m][n] = b + x[m][k] · W[k][n]` for `m` rows.
    pub mm: MmFn,
    /// Normalize one row of attention logits in place.
    pub softmax: fn(&mut [f32]),
    /// GRU update of `h` from the input and hidden projections (`[r|z|n]`
    /// each, `3 · h.len()`).
    pub gates: fn(&[f32], &[f32], &mut [f32]),
    /// `x · sigmoid(x)` in place.
    pub silu: fn(&mut [f32]),
    /// RMS normalisation (eps 1e-6) of each row of width `g.len()`, times
    /// `g`.
    pub rmsnorm: fn(&mut [f32], &[f32]),
}

/// The scalar reference kernels.
pub static SCALAR: Kernels = Kernels {
    name: "scalar",
    mv: |x, w, b, out| {
        check_mv(x.len(), w.len(), b, out.len());
        mv_body(x, w, b, out)
    },
    mv_i8: |x, w, s, b, out| {
        check_mv(x.len(), w.len(), b, out.len());
        assert_eq!(s.len(), out.len(), "mv_i8: scales");
        mv_i8_body(x, w, s, b, out)
    },
    mm: |x, m, w, b, out| {
        check_mm(x.len(), m, w.len(), b.len(), out.len());
        mm_body(x, m, w, b, out)
    },
    softmax,
    gates: |gi, gh, h| {
        check_gates(gi.len(), gh.len(), h.len());
        gates_body(gi, gh, h)
    },
    silu: silu_body,
    rmsnorm: |v, g| {
        check_rmsnorm(v.len(), g.len());
        rmsnorm_body(v, g)
    },
};

/// The fastest kernels this target runs, if the native engine supports it
/// (x86-64 with AVX2 and FMA, wasm32 with SIMD128). Elsewhere models run on
/// tract.
pub fn best() -> Option<&'static Kernels> {
    #[cfg(target_arch = "x86_64")]
    {
        super::x86::table()
    }
    #[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
    {
        Some(&super::wasm::KERNELS)
    }
    #[cfg(not(any(
        target_arch = "x86_64",
        all(target_arch = "wasm32", target_feature = "simd128")
    )))]
    {
        None
    }
}

pub(super) fn check_mv(x: usize, w: usize, b: Option<&[f32]>, n: usize) {
    assert!(
        x.checked_mul(n) == Some(w) && b.is_none_or(|b| b.len() == n),
        "mv: shapes"
    );
}

pub(super) fn check_mm(x: usize, m: usize, w: usize, b: usize, out: usize) {
    assert!(
        m > 0
            && x.is_multiple_of(m)
            && (x / m).checked_mul(b) == Some(w)
            && m.checked_mul(b) == Some(out),
        "mm: shapes"
    );
}

pub(super) fn check_gates(gi: usize, gh: usize, h: usize) {
    assert!(gi == 3 * h && gh == 3 * h, "gates: shapes");
}

pub(super) fn check_rmsnorm(v: usize, g: usize) {
    assert!(g > 0 && v.is_multiple_of(g), "rmsnorm: shapes");
}

#[inline(always)]
pub(super) fn mv_body(x: &[f32], w: &[f32], b: Option<&[f32]>, out: &mut [f32]) {
    let n = out.len();
    match b {
        Some(b) => out.copy_from_slice(b),
        None => out.fill(0.0),
    }
    if n == 0 {
        return;
    }
    let mut rows = w.chunks_exact(n);
    let (xs, rest) = x.as_chunks::<4>();
    for &[x0, x1, x2, x3] in xs {
        let (Some(w0), Some(w1), Some(w2), Some(w3)) =
            (rows.next(), rows.next(), rows.next(), rows.next())
        else {
            return;
        };
        for ((((o, a), b), c), d) in out.iter_mut().zip(w0).zip(w1).zip(w2).zip(w3) {
            *o = x3.mul_add(*d, x2.mul_add(*c, x1.mul_add(*b, x0.mul_add(*a, *o))));
        }
    }
    for (&xi, row) in rest.iter().zip(rows) {
        for (o, a) in out.iter_mut().zip(row) {
            *o = xi.mul_add(*a, *o);
        }
    }
}

#[inline(always)]
pub(super) fn mv_i8_body(x: &[f32], w: &[i8], s: &[f32], b: Option<&[f32]>, out: &mut [f32]) {
    let n = out.len();
    out.fill(0.0);
    if n == 0 {
        return;
    }
    for (&xi, row) in x.iter().zip(w.chunks_exact(n)) {
        for (o, &q) in out.iter_mut().zip(row) {
            *o = xi.mul_add(f32::from(q), *o);
        }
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

/// Four rows share each weight load. Fixed column counts let LLVM keep
/// the accumulators in vector registers under AVX2 and FMA.
#[inline(always)]
fn mm_tile<const N: usize>(x: &[f32], w: &[f32], b: &[f32], out: &mut [f32], j: usize) {
    let n = b.len();
    let k = x.len() / 4;
    let bias: [f32; N] = b[j..j + N].try_into().expect("bias tile");
    let mut acc = [bias; 4];
    for kk in 0..k {
        let wr: &[f32; N] = w[kk * n + j..kk * n + j + N]
            .try_into()
            .expect("weight tile");
        for (q, a) in acc.iter_mut().enumerate() {
            let xv = x[q * k + kk];
            for t in 0..N {
                a[t] = xv.mul_add(wr[t], a[t]);
            }
        }
    }
    for (q, a) in acc.iter().enumerate() {
        out[q * n + j..q * n + j + N].copy_from_slice(a);
    }
}

#[inline(always)]
pub(super) fn mm_body(x: &[f32], m: usize, w: &[f32], b: &[f32], out: &mut [f32]) {
    let n = b.len();
    if n == 0 {
        return;
    }
    let k = x.len() / m;
    let full = m / 4 * 4;
    let n16 = n / 16 * 16;
    for r in (0..full).step_by(4) {
        let xr = &x[r * k..(r + 4) * k];
        let yr = &mut out[r * n..(r + 4) * n];
        for j in (0..n16).step_by(16) {
            mm_tile::<16>(xr, w, b, yr, j);
        }
        let mut j = n16;
        if n - j >= 8 {
            mm_tile::<8>(xr, w, b, yr, j);
            j += 8;
        }
        if n - j >= 4 {
            mm_tile::<4>(xr, w, b, yr, j);
            j += 4;
        }
        for col in j..n {
            mm_tile::<1>(xr, w, b, yr, col);
        }
    }
    for r in full..m {
        mv_body(
            &x[r * k..(r + 1) * k],
            w,
            Some(b),
            &mut out[r * n..(r + 1) * n],
        );
    }
}

fn softmax(row: &mut [f32]) {
    let max = row.iter().copied().fold(f32::NEG_INFINITY, f32::max);
    for x in &mut *row {
        *x = (*x - max).exp();
    }
    normalize(row);
}

/// Keep the reduction in score order across backends.
#[inline(always)]
pub(super) fn normalize(row: &mut [f32]) {
    let sum = row.iter().sum::<f32>();
    for x in row {
        *x /= sum;
    }
}

/// `exp` as `2^n · p(f)`: branch free, so loops over it vectorize.
#[inline(always)]
pub fn exp_fast(x: f32) -> f32 {
    let t = x.clamp(-87.0, 88.0) * std::f32::consts::LOG2_E;
    let n = (t + 12_582_912.0) - 12_582_912.0;
    let f = t - n;
    let p = 1.540_353e-4f32;
    let p = p.mul_add(f, 1.333_355e-3);
    let p = p.mul_add(f, 9.618_129e-3);
    let p = p.mul_add(f, 5.550_411e-2);
    let p = p.mul_add(f, 2.402_265e-1);
    let p = p.mul_add(f, 6.931_472e-1);
    let p = p.mul_add(f, 1.0);
    f32::from_bits(((n as i32 + 127) << 23) as u32) * p
}

#[inline(always)]
pub fn sigmoid(x: f32) -> f32 {
    1.0 / (1.0 + exp_fast(-x))
}

#[inline(always)]
pub fn tanh(x: f32) -> f32 {
    2.0 * sigmoid(2.0 * x) - 1.0
}

#[inline(always)]
pub(super) fn gates_body(gi: &[f32], gh: &[f32], h: &mut [f32]) {
    let k = h.len();
    let (ir, rest) = gi.split_at(k);
    let (iz, inn) = rest.split_at(k);
    let (hr, rest) = gh.split_at(k);
    let (hz, hn) = rest.split_at(k);
    for (((((h, ir), iz), inn), hr), (hz, hn)) in h
        .iter_mut()
        .zip(ir)
        .zip(iz)
        .zip(&inn[..k])
        .zip(hr)
        .zip(hz.iter().zip(&hn[..k]))
    {
        let r = sigmoid(ir + hr);
        let z = sigmoid(iz + hz);
        let n = tanh(inn + r * hn);
        *h = n + z * (*h - n);
    }
}

#[inline(always)]
pub(super) fn silu_body(v: &mut [f32]) {
    for x in v {
        *x *= sigmoid(*x);
    }
}

#[inline(always)]
pub(super) fn rmsnorm_body(v: &mut [f32], g: &[f32]) {
    for row in v.chunks_exact_mut(g.len()) {
        let ms = row.iter().map(|x| x * x).sum::<f32>() / g.len() as f32;
        let s = 1.0 / (ms + 1e-6).sqrt();
        for (x, w) in row.iter_mut().zip(g) {
            *x = *x * s * w;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn batch_matches_mv_bit_for_bit() {
        let data = |len: usize| -> Vec<f32> {
            (0..len)
                .map(|i| ((i * 73 + 19) % 101) as f32 / 31.0 - 1.5)
                .collect()
        };
        for table in std::iter::once(&SCALAR).chain(best()) {
            for n in [
                0, 1, 3, 4, 6, 7, 8, 12, 15, 16, 24, 40, 48, 64, 72, 96, 104, 108, 111, 120, 144,
                192, 288, 512,
            ] {
                for (m, k) in [
                    (2, 0),
                    (2, 7),
                    (2, 104),
                    (3, 5),
                    (3, 64),
                    (4, 0),
                    (4, 8),
                    (6, 0),
                    (6, 13),
                    (6, 64),
                    (9, 19),
                    (96, 6),
                    (96, 96),
                ] {
                    let x = data(m * k);
                    let w = data(k * n);
                    let b = data(n);
                    let mut batch = vec![f32::NAN; m * n];
                    let mut single = vec![0.; n];
                    (table.mm)(&x, m, &w, &b, &mut batch);
                    for r in 0..m {
                        (table.mv)(&x[r * k..(r + 1) * k], &w, Some(&b), &mut single);
                        for j in 0..n {
                            assert_eq!(
                                batch[r * n + j].to_bits(),
                                single[j].to_bits(),
                                "{} m={m} k={k} n={n} row={r} col={j}",
                                table.name
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn softmax_matches_stable_f64_reference() {
        for table in std::iter::once(&SCALAR).chain(best()) {
            (table.softmax)(&mut []);
            for n in [1, 3, 4, 6, 7, 8, 9, 12, 48, 96, 127, 256] {
                for (peak, scale) in [-10_000.0f32, 10_000.0]
                    .into_iter()
                    .flat_map(|peak| [0.0, 0.03125, 0.5, 100.0].map(|scale| (peak, scale)))
                {
                    let mut row: Vec<f32> = (0..n)
                        .map(|i| peak - ((i * 37) % 89) as f32 * scale)
                        .collect();
                    if n > 1 {
                        row[1] = f32::NEG_INFINITY;
                    }
                    let reference: Vec<_> = row
                        .iter()
                        .map(|&x| (f64::from(x) - f64::from(peak)).exp())
                        .collect();
                    let sum = reference.iter().sum::<f64>();
                    (table.softmax)(&mut row);
                    for (&actual, value) in row.iter().zip(reference) {
                        let expected = value / sum;
                        assert!(
                            (f64::from(actual) - expected).abs() < 1e-6,
                            "{} n={n} peak={peak} scale={scale} got {actual} expected {expected}",
                            table.name
                        );
                    }
                    assert!((row.iter().sum::<f32>() - 1.0).abs() < 3e-6);
                }
            }
        }
    }
}
