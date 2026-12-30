//! Canonical signal helpers shared by the dsp-core test crates.

/// `20 * log10(|x|)`, floored at `1e-12` so silence stays finite.
#[allow(dead_code)]
pub(crate) fn db(x: f64) -> f64 {
    20.0 * x.abs().max(1e-12).log10()
}

/// One step of the seeded LCG used across the test crates, in `[-1, 1)`.
#[allow(dead_code)]
pub(crate) fn lcg(seed: &mut u64) -> f64 {
    *seed = seed
        .wrapping_mul(6_364_136_223_846_793_005)
        .wrapping_add(1_442_695_040_888_963_407);
    ((*seed >> 11) as f64) / ((1u64 << 53) as f64) * 2.0 - 1.0
}

/// One step of the same LCG, in `[0, 1)`.
#[allow(dead_code)]
pub(crate) fn unit(seed: &mut u64) -> f64 {
    *seed = seed
        .wrapping_mul(6_364_136_223_846_793_005)
        .wrapping_add(1_442_695_040_888_963_407);
    ((*seed >> 11) as f64) / ((1u64 << 53) as f64)
}
