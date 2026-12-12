//! Four-wide f64 arithmetic for the circuit solvers: lane-wise arithmetic,
//! comparison masks, exp, ln and sqrt on x86-64 with AVX2 and FMA.
//!
//! A [`Simd4`] runs AVX2 and FMA instructions. Create one only in code that
//! runs after [`available`] returned true, inside a function compiled with
//! `#[target_feature(enable = "avx2,fma")]`: these helpers are
//! `#[inline(always)]` so they compile into that function. Circuits choose
//! the path once when they are built and keep their scalar f64 path for
//! other CPUs.

/// Whether this CPU runs [`Simd4`].
pub(crate) fn available() -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        std::arch::is_x86_feature_detected!("avx2") && std::arch::is_x86_feature_detected!("fma")
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        false
    }
}

#[cfg(target_arch = "x86_64")]
pub(crate) use lanes::Simd4;

#[cfg(target_arch = "x86_64")]
mod lanes {
    use std::arch::x86_64::*;
    use std::ops::{Add, AddAssign, Div, Mul, Neg, Sub, SubAssign};

    // ln 2 split so that n * LN2_HI is exact for |n| < 2^11.
    const LN2_HI: f64 = f64::from_bits(0x3fe6_2e42_fee0_0000);
    const LN2_LO: f64 = f64::from_bits(0x3dea_39ef_3579_3c76);
    // Adding 1.5 * 2^52 leaves a small integer in the low mantissa bits.
    const ROUND: f64 = 6_755_399_441_055_744.0;
    const TWO_52: f64 = 4_503_599_627_370_496.0;

    /// 1/k! for k = 0..=13: the Taylor series of exp on |r| <= ln(2)/2
    /// truncates below 1e-17 relative.
    const EXP_TAYLOR: [f64; 14] = {
        let mut c = [1.0; 14];
        let mut k = 1;
        while k < c.len() {
            c[k] = c[k - 1] / k as f64;
            k += 1;
        }
        c
    };

    /// 2/(2k+1) for k = 1..=11: ln(1+f) = f - s(f - R(s^2)) with
    /// s = f/(2+f) and R(z) = sum 2 z^k/(2k+1). With |s| <= 0.172 the
    /// series truncates below 1e-18.
    const LN_SERIES: [f64; 11] = {
        let mut c = [0.0; 11];
        let mut k = 0;
        while k < c.len() {
            c[k] = 2.0 / (2 * k + 3) as f64;
            k += 1;
        }
        c
    };

    /// Four f64 lanes.
    #[derive(Clone, Copy)]
    #[repr(transparent)]
    pub(crate) struct Simd4(__m256d);

    /// A lane-wise comparison result.
    #[derive(Clone, Copy)]
    #[repr(transparent)]
    pub(crate) struct Mask4(__m256d);

    impl std::fmt::Debug for Simd4 {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            self.to_array().fmt(f)
        }
    }

    impl Simd4 {
        pub(crate) const ZERO: Self = Self::from_array([0.0; 4]);

        #[inline(always)]
        pub(crate) const fn from_array(lanes: [f64; 4]) -> Self {
            // SAFETY: both types are 32 plain bytes, and no instruction runs.
            Self(unsafe { std::mem::transmute::<[f64; 4], __m256d>(lanes) })
        }

        #[inline(always)]
        pub(crate) const fn to_array(self) -> [f64; 4] {
            // SAFETY: as in `from_array`.
            unsafe { std::mem::transmute::<__m256d, [f64; 4]>(self.0) }
        }

        #[inline(always)]
        pub(crate) fn splat(value: f64) -> Self {
            // SAFETY: see the module documentation.
            Self(unsafe { _mm256_set1_pd(value) })
        }

        #[inline(always)]
        pub(crate) fn lt(self, other: Self) -> Mask4 {
            // SAFETY: see the module documentation.
            Mask4(unsafe { _mm256_cmp_pd::<_CMP_LT_OQ>(self.0, other.0) })
        }

        /// The smaller lane, or `other` where either lane is NaN.
        #[inline(always)]
        pub(crate) fn min(self, other: Self) -> Self {
            // SAFETY: see the module documentation.
            Self(unsafe { _mm256_min_pd(self.0, other.0) })
        }

        /// The larger lane, or `other` where either lane is NaN.
        #[inline(always)]
        pub(crate) fn max(self, other: Self) -> Self {
            // SAFETY: see the module documentation.
            Self(unsafe { _mm256_max_pd(self.0, other.0) })
        }

        /// Correctly rounded, as the scalar square root.
        #[inline(always)]
        pub(crate) fn sqrt(self) -> Self {
            // SAFETY: see the module documentation.
            Self(unsafe { _mm256_sqrt_pd(self.0) })
        }

        /// e^x for -708 <= x <= 709 (normal results), within one ulp of a
        /// correctly rounded exp (largest measured error 2.3e-16 relative).
        /// Outside that range the result is undefined; clamp first.
        #[inline(always)]
        pub(crate) fn exp(self) -> Self {
            // SAFETY: see the module documentation.
            unsafe {
                let x = self.0;
                let n = _mm256_round_pd::<{ _MM_FROUND_TO_NEAREST_INT | _MM_FROUND_NO_EXC }>(
                    _mm256_mul_pd(x, _mm256_set1_pd(std::f64::consts::LOG2_E)),
                );
                let r = _mm256_fnmadd_pd(n, _mm256_set1_pd(LN2_HI), x);
                let r = _mm256_fnmadd_pd(n, _mm256_set1_pd(LN2_LO), r);
                let mut p = _mm256_set1_pd(EXP_TAYLOR[13]);
                let mut k = 13;
                while k > 0 {
                    k -= 1;
                    p = _mm256_fmadd_pd(p, r, _mm256_set1_pd(EXP_TAYLOR[k]));
                }
                // Add n to the exponent field: the low bits of n + ROUND
                // hold n in two's complement.
                let n = _mm256_castpd_si256(_mm256_add_pd(n, _mm256_set1_pd(ROUND)));
                let scaled = _mm256_add_epi64(_mm256_castpd_si256(p), _mm256_slli_epi64::<52>(n));
                Self(_mm256_castsi256_pd(scaled))
            }
        }

        /// Natural log of positive, finite, normal lanes, within one ulp of
        /// a correctly rounded log (largest measured error 2.3e-16
        /// relative). Other lanes give undefined results.
        #[inline(always)]
        pub(crate) fn ln(self) -> Self {
            // SAFETY: see the module documentation.
            unsafe {
                let bits = _mm256_castpd_si256(self.0);
                let one = _mm256_set1_pd(1.0);
                let fraction = _mm256_and_si256(bits, _mm256_set1_epi64x(0x000f_ffff_ffff_ffff));
                let m = _mm256_castsi256_pd(_mm256_or_si256(fraction, _mm256_castpd_si256(one)));
                // The biased exponent as an f64, through the 2^52 bit pattern.
                let biased = _mm256_or_si256(
                    _mm256_srli_epi64::<52>(bits),
                    _mm256_castpd_si256(_mm256_set1_pd(TWO_52)),
                );
                let e = _mm256_sub_pd(_mm256_castsi256_pd(biased), _mm256_set1_pd(TWO_52 + 1023.0));
                // Centre the mantissa on 1: m in [sqrt(1/2), sqrt(2)).
                let big = _mm256_cmp_pd::<_CMP_GT_OQ>(m, _mm256_set1_pd(std::f64::consts::SQRT_2));
                let m = _mm256_blendv_pd(m, _mm256_mul_pd(m, _mm256_set1_pd(0.5)), big);
                let e = _mm256_add_pd(e, _mm256_and_pd(big, one));
                let f = _mm256_sub_pd(m, one);
                let s = _mm256_div_pd(f, _mm256_add_pd(f, _mm256_set1_pd(2.0)));
                let z = _mm256_mul_pd(s, s);
                let mut r = _mm256_set1_pd(LN_SERIES[10]);
                let mut k = 10;
                while k > 0 {
                    k -= 1;
                    r = _mm256_fmadd_pd(r, z, _mm256_set1_pd(LN_SERIES[k]));
                }
                let r = _mm256_mul_pd(r, z);
                let t = _mm256_mul_pd(s, _mm256_sub_pd(f, r));
                let y = _mm256_sub_pd(f, _mm256_fnmadd_pd(e, _mm256_set1_pd(LN2_LO), t));
                Self(_mm256_fmadd_pd(e, _mm256_set1_pd(LN2_HI), y))
            }
        }

        /// Apply a scalar function to each lane.
        #[inline(always)]
        pub(crate) fn map(self, f: impl Fn(f64) -> f64) -> Self {
            Self::from_array(self.to_array().map(f))
        }
    }

    impl Mask4 {
        #[inline(always)]
        pub(crate) fn all(self) -> bool {
            // SAFETY: see the module documentation.
            unsafe { _mm256_movemask_pd(self.0) == 0b1111 }
        }

        /// `yes` in the set lanes, `no` in the others.
        #[inline(always)]
        pub(crate) fn select(self, yes: Simd4, no: Simd4) -> Simd4 {
            // SAFETY: see the module documentation.
            Simd4(unsafe { _mm256_blendv_pd(no.0, yes.0, self.0) })
        }
    }

    macro_rules! binary {
        ($trait:ident, $method:ident, $assign:ident, $assign_method:ident, $intrinsic:ident) => {
            impl $trait for Simd4 {
                type Output = Self;

                #[inline(always)]
                fn $method(self, other: Self) -> Self {
                    // SAFETY: see the module documentation.
                    Self(unsafe { $intrinsic(self.0, other.0) })
                }
            }

            impl $assign for Simd4 {
                #[inline(always)]
                fn $assign_method(&mut self, other: Self) {
                    *self = $trait::$method(*self, other);
                }
            }
        };
    }

    binary!(Add, add, AddAssign, add_assign, _mm256_add_pd);
    binary!(Sub, sub, SubAssign, sub_assign, _mm256_sub_pd);

    impl Mul for Simd4 {
        type Output = Self;

        #[inline(always)]
        fn mul(self, other: Self) -> Self {
            // SAFETY: see the module documentation.
            Self(unsafe { _mm256_mul_pd(self.0, other.0) })
        }
    }

    impl Div for Simd4 {
        type Output = Self;

        #[inline(always)]
        fn div(self, other: Self) -> Self {
            // SAFETY: see the module documentation.
            Self(unsafe { _mm256_div_pd(self.0, other.0) })
        }
    }

    impl Neg for Simd4 {
        type Output = Self;

        /// Flip the sign bit, as scalar negation does.
        #[inline(always)]
        fn neg(self) -> Self {
            // SAFETY: see the module documentation.
            Self(unsafe { _mm256_xor_pd(self.0, _mm256_set1_pd(-0.0)) })
        }
    }
}
