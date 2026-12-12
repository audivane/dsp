//! The magnitude spectrum of a real kernel, from a double-double FFT.
//!
//! The minimum phase is a Hilbert transform of `log|H|`, so it depends on
//! the deep stopband: a bin 260 dB below the peak must still come out with
//! a small *relative* error. An f64 FFT's absolute error (about 1e-16 of
//! the peak) swamps such bins; this one's (about 1e-31) does not. Only the
//! magnitudes need this: everything after the logarithm is well
//! conditioned in f64.

use crate::upsampling::design::ddouble::{Dd, Dekker, Fma, TwoProd};

#[derive(Clone, Copy, Debug, Default)]
struct C {
    re: Dd,
    im: Dd,
}

impl C {
    #[inline(always)]
    fn add(self, b: C) -> C {
        C {
            re: self.re.add_fast(b.re),
            im: self.im.add_fast(b.im),
        }
    }

    #[inline(always)]
    fn sub(self, b: C) -> C {
        C {
            re: self.re.sub_fast(b.re),
            im: self.im.sub_fast(b.im),
        }
    }

    #[inline(always)]
    fn mul<P: TwoProd>(self, b: C) -> C {
        C {
            re: P::mul(self.re, b.re).sub_fast(P::mul(self.im, b.im)),
            im: P::mul(self.re, b.im).add_fast(P::mul(self.im, b.re)),
        }
    }

    #[inline(always)]
    fn conj(self) -> C {
        C {
            re: self.re,
            im: -self.im,
        }
    }
}

/// `e^(-2 pi i k / m)` for `k` in `0 .. m/2`, from a quarter table.
struct Twiddles {
    quarter: Vec<C>,
}

impl Twiddles {
    /// `m` a power of two, at least 4.
    #[inline(always)]
    fn new<P: TwoProd>(m: usize) -> Twiddles {
        let q = m / 4;
        // e^(-i pi x) with x = 2k/m exact
        #[inline(always)]
        fn unit(k: usize, m: usize) -> C {
            let (s, c) = Dd::new(2.0 * k as f64 / m as f64).sin_cos_pi();
            C { re: c, im: -s }
        }
        // Two-level table: every entry is one product of a coarse and a
        // fine root, each computed directly. Plain loops (no closures) so
        // the products inline into the dispatched FMA body.
        let bits = q.trailing_zeros();
        let s = 1usize << (bits / 2);
        let mut fine = Vec::with_capacity(s);
        for k in 0..s {
            fine.push(unit(k, m));
        }
        let mut coarse = Vec::with_capacity(q.div_ceil(s));
        for j in 0..q.div_ceil(s) {
            coarse.push(unit(j * s, m));
        }
        let mut quarter = Vec::with_capacity(q);
        for k in 0..q {
            quarter.push(coarse[k / s].mul::<P>(fine[k % s]));
        }
        Twiddles { quarter }
    }

    #[inline(always)]
    fn get(&self, k: usize) -> C {
        let q = self.quarter.len();
        if k < q {
            self.quarter[k]
        } else {
            // e^(-2 pi i (k' + m/4) / m) = -i e^(-2 pi i k' / m)
            let w = self.quarter[k - q];
            C {
                re: w.im,
                im: -w.re,
            }
        }
    }
}

/// `|H_k|`, `k = 0 ..= m/2`, of `h` zero-padded to `m` (a power of two,
/// at least `2 * h.len()` and at least 4).
///
/// Dispatches once to hardware FMA or the portable product; both give
/// bit-identical magnitudes.
pub fn magnitudes(h: &[f64], m: usize) -> Vec<f64> {
    assert!(m.is_power_of_two() && m >= 4 && h.len() <= m);
    if cfg!(target_feature = "fma") {
        return magnitudes_with::<Fma>(h, m);
    }
    #[cfg(target_arch = "x86_64")]
    if std::arch::is_x86_feature_detected!("fma") {
        // SAFETY: the CPU supports FMA.
        return unsafe { magnitudes_fma(h, m) };
    }
    magnitudes_with::<Dekker>(h, m)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "fma")]
fn magnitudes_fma(h: &[f64], m: usize) -> Vec<f64> {
    magnitudes_with::<Fma>(h, m)
}

#[inline(always)]
fn magnitudes_with<P: TwoProd>(h: &[f64], m: usize) -> Vec<f64> {
    let half = m / 2;
    let tw = Twiddles::new::<P>(m);

    // Pack the real sequence as half-length complex z_j = x_2j + i x_2j+1,
    // straight into bit-reversed order (the input is mostly zero padding).
    let bits = half.trailing_zeros();
    let mut a = vec![C::default(); half];
    for (j, pair) in h.chunks(2).enumerate() {
        let rev = if bits == 0 {
            0
        } else {
            j.reverse_bits() >> (usize::BITS - bits)
        };
        a[rev] = C {
            re: Dd::new(pair[0]),
            im: Dd::new(pair.get(1).copied().unwrap_or(0.0)),
        };
    }

    // The packed inputs fill `occupied` slots, which bit reversal spreads to
    // the starts of `stride`-long blocks. Until the stages span a block,
    // every butterfly pairs a value with zero and copies it, so broadcast
    // each block's value and start at the first dense stage.
    let occupied = h.len().div_ceil(2).max(1).next_power_of_two();
    let stride = half / occupied;
    for block in a.chunks_exact_mut(stride) {
        let first = block[0];
        block[1..].fill(first);
    }

    // Iterative radix-2 decimation in time.
    let mut len = 2 * stride;
    while len <= half {
        let step = m / len; // e^(-2 pi i j / len) = tw[j * step]
        let hl = len / 2;
        for block in a.chunks_exact_mut(len) {
            let (lo, hi) = block.split_at_mut(hl);
            for (j, (u, v)) in lo.iter_mut().zip(hi.iter_mut()).enumerate() {
                let t = if j == 0 {
                    *v
                } else {
                    v.mul::<P>(tw.get(j * step))
                };
                let x = *u;
                *u = x.add(t);
                *v = x.sub(t);
            }
        }
        len *= 2;
    }

    // Unpack: X_k = E_k + e^(-2 pi i k / m) O_k with
    // E_k = (Z_k + conj Z_(half-k)) / 2, O_k = -i (Z_k - conj Z_(half-k)) / 2.
    let mut out = Vec::with_capacity(half + 1);
    for k in 0..=half {
        let zk = a[k % half];
        let zc = a[(half - k) % half].conj();
        let e = zk.add(zc);
        let d = zk.sub(zc);
        let o = C {
            re: d.im,
            im: -d.re,
        };
        let w = if k == half {
            C {
                re: Dd::new(-1.0),
                im: Dd::ZERO,
            }
        } else {
            tw.get(k)
        };
        let x = e.add(w.mul::<P>(o));
        // the factor 1/2 is exact
        out.push((0.5 * x.re.to_f64()).hypot(0.5 * x.im.to_f64()));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Direct DFT magnitude in double-double.
    fn direct(h: &[f64], m: usize) -> Vec<f64> {
        (0..=m / 2)
            .map(|k| {
                let mut re = Dd::ZERO;
                let mut im = Dd::ZERO;
                for (n, &x) in h.iter().enumerate() {
                    let idx = (k * n) % m;
                    let (s, c) = Dd::new(2.0 * idx as f64 / m as f64).sin_cos_pi();
                    re = re + c.mul_f64(x);
                    im = im - s.mul_f64(x);
                }
                re.to_f64().hypot(im.to_f64())
            })
            .collect()
    }

    #[test]
    fn matches_a_direct_dft() {
        let h: Vec<f64> = (0..37)
            .map(|i| ((i as f64 * 0.7).sin() + 0.3) * 1e-3f64.powi(i % 3))
            .collect();
        for m in [128usize, 256] {
            let a = magnitudes(&h, m);
            // The FMA and portable products, and the pruned early stages
            // (37 taps skip one or two stages), agree exactly.
            let fma = magnitudes_with::<Fma>(&h, m);
            let dekker = magnitudes_with::<Dekker>(&h, m);
            for (x, (f, d)) in a.iter().zip(fma.iter().zip(&dekker)) {
                assert_eq!((x.to_bits(), f.to_bits()), (d.to_bits(), d.to_bits()));
            }
            let b = direct(&h, m);
            for (k, (x, y)) in a.iter().zip(&b).enumerate() {
                assert!((x - y).abs() <= 4e-16 * y, "m {m} k {k}: {x} vs {y}");
            }
        }
    }
}
