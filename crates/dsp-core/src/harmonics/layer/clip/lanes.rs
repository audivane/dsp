//! The tilt's group drives four at a time with AVX2 (module docs of
//! [`super`], "Tilt").
//!
//! Each lane folds one group exactly as [`ClipTilt::distortion`]: from `a`,
//! every order's `a_k t_k` added in order (zero amplitudes included, since
//! dropping one could flip the sign of a zero), less `slope0 a`, then times
//! `makeup s`. Separate multiplies and adds, no FMA, so every lane keeps the
//! scalar bits. The filters, the sums by group and the blocker stay scalar.

use super::{ClipCore, ClipState, ClipTilt, tilt_terms};
use audivane_protocol::HARMONICS_ORDERS;
use std::arch::x86_64::{
    __m256d, _mm256_add_pd, _mm256_loadu_pd, _mm256_mul_pd, _mm256_set1_pd, _mm256_storeu_pd,
    _mm256_sub_pd,
};

/// Groups per vector.
const LANES: usize = 4;
/// Vectors for the most groups (one per order).
const CHUNKS: usize = HARMONICS_ORDERS.div_ceil(LANES);

/// A core's tilt groups packed by lane, built with the core once AVX2 is
/// detected. Unused lanes hold zero amplitudes and their drives are never
/// read.
#[derive(Clone, Debug)]
pub(super) struct TiltLanes {
    /// Vectors in use, `ceil(groups / 4)`.
    chunks: usize,
    /// Each group's `a_k`, `[chunk][k − 2][lane]`.
    coef: [[[f64; LANES]; HARMONICS_ORDERS]; CHUNKS],
    /// Each group's `slope0`, `[chunk][lane]`.
    slope0: [[f64; LANES]; CHUNKS],
}

impl TiltLanes {
    /// `tilt` packed where the CPU runs AVX2 (`None`: the scalar loop).
    pub(super) fn select(tilt: &[ClipTilt]) -> Option<Box<Self>> {
        (!tilt.is_empty() && std::arch::is_x86_feature_detected!("avx2"))
            .then(|| Box::new(Self::pack(tilt)))
    }

    /// `tilt` packed, whatever the CPU.
    pub(super) fn pack(tilt: &[ClipTilt]) -> Self {
        assert!(tilt.len() <= CHUNKS * LANES, "more tilt groups than orders");
        let mut p = Self {
            chunks: tilt.len().div_ceil(LANES),
            coef: [[[0.0; LANES]; HARMONICS_ORDERS]; CHUNKS],
            slope0: [[0.0; LANES]; CHUNKS],
        };
        for (i, g) in tilt.iter().enumerate() {
            let (c, lane) = (i / LANES, i % LANES);
            for (row, &ak) in p.coef[c].iter_mut().zip(&g.coef[2..]) {
                row[lane] = ak;
            }
            p.slope0[c][lane] = g.slope0;
        }
        p
    }

    /// `(makeup s) D_g(a)` for chunk `c`'s groups, `ms = makeup s`.
    #[target_feature(enable = "avx2")]
    #[inline]
    fn drives(&self, c: usize, a: f64, terms: &[f64; HARMONICS_ORDERS], ms: f64) -> __m256d {
        let av = _mm256_set1_pd(a);
        let mut f = av;
        for (ak, &tk) in self.coef[c].iter().zip(terms) {
            f = _mm256_add_pd(f, _mm256_mul_pd(load(ak), _mm256_set1_pd(tk)));
        }
        let dist = _mm256_sub_pd(f, _mm256_mul_pd(load(&self.slope0[c]), av));
        _mm256_mul_pd(_mm256_set1_pd(ms), dist)
    }
}

/// Four values, unaligned.
#[target_feature(enable = "avx2")]
#[inline]
fn load(v: &[f64; LANES]) -> __m256d {
    // SAFETY: `v` holds four readable `f64`s and the load needs no alignment.
    unsafe { _mm256_loadu_pd(v.as_ptr()) }
}

/// Four values, unaligned.
#[target_feature(enable = "avx2")]
#[inline]
fn store(v: &mut [f64; LANES], x: __m256d) {
    // SAFETY: `v` holds four writable `f64`s and the store needs no alignment.
    unsafe { _mm256_storeu_pd(v.as_mut_ptr(), x) }
}

impl ClipCore {
    /// [`ClipCore::tilted`] with the drives packed in `lanes` (built from
    /// this core's groups). The same operations in the same order, so the
    /// same bits.
    #[target_feature(enable = "avx2")]
    pub(super) fn tilted_avx2(
        &self,
        lanes: &TiltLanes,
        st: &mut ClipState,
        u: f64,
        makeup: f64,
    ) -> f64 {
        debug_assert!(self.tilt.len() <= lanes.chunks * LANES);
        let s = st.rail.0;
        let a = (u / s).clamp(-1.0, 1.0);
        let terms = tilt_terms(a);
        let ms = makeup * s;
        let mut d = [[0.0; LANES]; CHUNKS];
        for (c, d) in d.iter_mut().enumerate().take(lanes.chunks) {
            store(d, lanes.drives(c, a, &terms, ms));
        }
        let (mut odd, mut even) = (0.0, 0.0);
        for ((g, ts), &d) in self
            .tilt
            .iter()
            .zip(st.tilt.iter_mut())
            .zip(d.as_flattened())
        {
            let correction = g.filter.tick(ts, d) - d;
            if g.even {
                even += correction;
            } else {
                odd += correction;
            }
        }
        odd + self.block_even(&mut st.hp_tilt, even)
    }
}
