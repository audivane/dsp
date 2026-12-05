//! Graph and output sample rates and the PipeWire quantum.

/// The power of two nearest the target duration of `q48 / 48000` seconds,
/// expressed in frames at `rate`. Ties round up.
pub fn scaled_quantum(q48: u32, rate: u32) -> u32 {
    use crate::ipc::{MAX_QUANTUM, MIN_QUANTUM};

    const REFERENCE_RATE: u64 = 48_000;
    let scaled = (u64::from(q48.max(MIN_QUANTUM)) * u64::from(rate.max(8_000))).clamp(
        u64::from(MIN_QUANTUM) * REFERENCE_RATE,
        u64::from(MAX_QUANTUM) * REFERENCE_RATE,
    );
    let whole_frames = (scaled / REFERENCE_RATE) as u32;
    let lower = 1u32 << whole_frames.ilog2();

    // Compare with the midpoint between lower and 2 * lower before
    // truncating to whole frames.
    if 2 * scaled >= 3 * u64::from(lower) * REFERENCE_RATE {
        2 * lower
    } else {
        lower
    }
}

/// The largest block the engine builds its chain with at `rate`:
/// [`scaled_quantum`] clamped to 512..=8192 frames. The upsampler's
/// partitioned convolution runs this rounded up to a power of two, capped
/// at 1024, so its delay (and `status.filter_latency_ms`) follows it.
pub fn chain_max_block(quantum: u32, rate: u32) -> usize {
    scaled_quantum(quantum, rate).clamp(512, 8192) as usize
}

/// Graph (source) rates the engine can run at. `rate.allowed_rates` must be
/// a subset of this list.
pub const ALLOWED_RATES: &[u32] = &[
    44_100, 48_000, 88_200, 96_000, 176_400, 192_000, 352_800, 384_000, 705_600, 768_000,
];

/// DAC rates above the graph rates: x32 and x64 of 44.1 and 48 kHz. The
/// engine reaches them only by upsampling (integer ratios up to
/// [`MAX_INTEGER_RATIO`], or a rational ratio within the term limit).
pub const HIGH_OUTPUT_RATES: &[u32] = &[1_411_200, 1_536_000, 2_822_400, 3_072_000];

/// Highest DAC rate the engine ever asks ALSA for.
pub const MAX_OUTPUT_RATE: u32 = 3_072_000;

/// Largest integer upsampling ratio (44.1 kHz x64 = 2.8224 MHz).
pub const MAX_INTEGER_RATIO: u32 = 64;

/// Whether `rate` may be named as a fixed output rate
/// ([`RateTarget::Rate`](crate::RateTarget::Rate)): one of [`ALLOWED_RATES`] or
/// [`HIGH_OUTPUT_RATES`].
pub fn is_output_rate(rate: u32) -> bool {
    ALLOWED_RATES.contains(&rate) || HIGH_OUTPUT_RATES.contains(&rate)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn graph_quanta_for_offered_buffer_sizes() {
        let sizes = [128, 256, 512, 1024, 2048, 4096];
        let frames = [
            [128, 256, 512, 1024, 2048, 4096],
            [128, 256, 512, 1024, 2048, 4096],
            [256, 512, 1024, 2048, 4096, 8192],
            [256, 512, 1024, 2048, 4096, 8192],
            [512, 1024, 2048, 4096, 8192, 8192],
            [512, 1024, 2048, 4096, 8192, 8192],
            [1024, 2048, 4096, 8192, 8192, 8192],
            [1024, 2048, 4096, 8192, 8192, 8192],
            [2048, 4096, 8192, 8192, 8192, 8192],
            [2048, 4096, 8192, 8192, 8192, 8192],
        ];
        assert_eq!(ALLOWED_RATES.len(), frames.len());
        for (&rate, expected) in ALLOWED_RATES.iter().zip(frames) {
            assert_eq!(
                sizes.map(|size| scaled_quantum(size, rate)),
                expected,
                "{rate} Hz"
            );
        }
    }

    #[test]
    fn linear_rounding_handles_ties_bounds_and_offline_inputs() {
        assert_eq!(scaled_quantum(1024, 34_000), 512);
        assert_eq!(scaled_quantum(1024, 35_999), 512);
        assert_eq!(scaled_quantum(1024, 36_000), 1024);
        assert_eq!(scaled_quantum(1024, 36_001), 1024);
        assert_eq!(scaled_quantum(767, 48_000), 512);
        assert_eq!(scaled_quantum(768, 48_000), 1024);
        assert_eq!(scaled_quantum(32, 44_100), 32);
        assert_eq!(scaled_quantum(8192, 44_100), 8192);
        assert_eq!(scaled_quantum(32, 1_000), 32);
        assert_eq!(scaled_quantum(u32::MAX, u32::MAX), 8192);
        assert_eq!(chain_max_block(128, 44_100), 512);
    }
}
