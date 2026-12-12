use super::CLEAN_RATE_HZ;
use crate::math::dot::{Dot1, Dot2, Kernels};
use std::f64::consts::PI;
use std::sync::Arc;

/// Largest oversampling factor.
const MAX_FACTOR: usize = 8;
/// Most taps per polyphase branch (the latency at the base rate).
const MAX_K: usize = 96;
/// Stop-band attenuation of the oversampling filters, dB.
const STOP_DB: f64 = 100.0;
/// Top of the band kept clean, Hz.
const PASS_HZ: f64 = 20_000.0;

/// The oversampling filters at one base rate.
#[derive(Clone, Debug)]
pub(super) struct Oversampler {
    pub(super) m: usize,
    pub(super) k: usize,
    /// The prototype, `m k + 1` taps (unit DC gain).
    pub(super) h: Arc<Vec<f64>>,
    /// Its polyphase branches times `m`, each `k + 1` taps (zero padded).
    pub(super) phases: Arc<Vec<f64>>,
    /// The prototype's L1 norm.
    pub(super) down_l1: f64,
    pub(super) dot: Dot1,
    pub(super) dot_pair: Dot2,
}

/// The factor for `rate`: the power of two that reaches `CLEAN_RATE_HZ`.
pub fn factor(rate: f64) -> usize {
    let mut m = 1;
    while m < MAX_FACTOR && rate * (m as f64) < CLEAN_RATE_HZ - 1.0 {
        m *= 2;
    }
    m
}

/// The delay the oversampling adds at `rate`, samples (0 without it).
pub(crate) fn latency(rate: f64) -> usize {
    Oversampler::new(rate).map_or(0, |o| o.k)
}

fn bessel_i0(x: f64) -> f64 {
    let mut sum = 1.0;
    let mut term = 1.0;
    let q = 0.25 * x * x;
    for k in 1..200 {
        term *= q / (k * k) as f64;
        sum += term;
        if term < 1e-17 * sum {
            break;
        }
    }
    sum
}

impl Oversampler {
    pub(super) fn new(rate: f64) -> Option<Self> {
        let m = factor(rate);
        if m == 1 {
            return None;
        }
        let os = rate * m as f64;
        let pass = PASS_HZ.min(0.45 * rate);
        let stop = rate - pass;
        let dw = 2.0 * PI * (stop - pass) / os;
        let beta = 0.1102 * (STOP_DB - 8.7);
        let taps = ((STOP_DB - 8.0) / (2.285 * dw)).ceil() as usize;
        let k = taps.div_ceil(m).clamp(2, MAX_K);
        let n = m * k + 1;
        let fc = 0.5 * rate / os; // cycles per oversampled sample
        let mid = (n - 1) as f64 / 2.0;
        let i0b = bessel_i0(beta);
        let mut h: Vec<f64> = (0..n)
            .map(|i| {
                let t = i as f64 - mid;
                let sinc = if t == 0.0 {
                    2.0 * fc
                } else {
                    (2.0 * PI * fc * t).sin() / (PI * t)
                };
                let r = t / mid;
                sinc * bessel_i0(beta * (1.0 - r * r).max(0.0).sqrt()) / i0b
            })
            .collect();
        let sum: f64 = h.iter().sum();
        for v in &mut h {
            *v /= sum;
        }
        let mut phases = vec![0.0; m * (k + 1)];
        for phi in 0..m {
            for i in 0..=k {
                let j = i * m + phi;
                if j < n {
                    phases[phi * (k + 1) + i] = m as f64 * h[j];
                }
            }
        }
        let down_l1 = h.iter().map(|v| v.abs()).sum();
        let kernels = Kernels::detect();
        Some(Self {
            m,
            k,
            h: Arc::new(h),
            phases: Arc::new(phases),
            down_l1,
            dot: kernels.dot1,
            dot_pair: kernels.dot2,
        })
    }
}
