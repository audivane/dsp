//! The analysis grid: FFT sizes, log bins and the decimation that keeps the
//! resolution uniform up to the highest rate.

use super::tap::MAX_FOLD_SHIFT;
use std::time::Duration;

/// Short FFT: every log bin (about 5.9 Hz per FFT bin at 48 kHz).
pub const FFT_SIZE: usize = 8192;
/// Long FFT for the low band (about 1.5 Hz per FFT bin at 48 kHz).
pub const LONG_FFT_SIZE: usize = 32_768;
pub const BINS_PER_OCTAVE: u32 = 24;
/// The grid's bottom edge. Below 20 Hz a log bin is a fifth to two fifths
/// of a long-FFT bin: it reads the interpolated band power (a sine its peak
/// level), so the trace stays smooth but a sine there is about 3 Hz wide.
pub const F_MIN_HZ: f64 = 10.0;
/// The highest frequency a tap reports: the graph's widest range.
pub const F_MAX_HZ: f64 = 100_000.0;
/// Where the analysis is decimated to 44.1/48 kHz, the short and long FFTs
/// serve the log bins up to this edge (the half-band decimator's passband)
/// and the high path the bins above.
pub(super) const BASE_MAX_HZ: f64 = 20_000.0;
/// The high path's FFT bins are at most this wide (about 47 Hz: 12 or more
/// per log bin above 20 kHz).
const HIGH_BIN_HZ: f64 = 48.0;

/// Log bins stop this many FFT bins short of the analysed Nyquist: the
/// Hann FFT's last bins hold the window's mirror image of what lies just
/// below it, and the Nyquist bin itself double counts.
const NYQUIST_GUARD_BINS: f64 = 2.0;
/// Log bins narrower than this many short-FFT bins come from the long FFT.
pub(super) const CROSSOVER_BINS: f64 = 4.0;

/// Ring capacity in frames of the pre tap, at the graph rate (about 85 ms
/// at 192 kHz, 21 ms at 768 kHz).
pub(super) const RING_FRAMES: usize = 16_384;
/// Ring capacity of the post tap, at the output rate: 42.7 ms at the
/// highest output rate (3.072 MHz). A period larger than half of it (x64
/// at a 2048, 4096 or 8192 quantum) is folded (`PostFold`) so it still
/// fits whole; what does not fit anyway is dropped and the next push
/// starts a new epoch, so audio is never joined across a gap.
pub(super) const POST_RING_FRAMES: usize =
    RING_FRAMES * (audivane_protocol::MAX_OUTPUT_RATE as usize / 384_000);
/// Ring capacity of the tuning scan's source tap, at the graph rate: four
/// of the largest pulls (a varispeed call at the largest quantum), 171 ms
/// at 768 kHz.
pub(super) const SOURCE_RING_FRAMES: usize = 4 * crate::engine::tee::MAX_BLOCK_FRAMES;
/// Frames the analyser takes from a ring per tick (10 ms): 65,536 frames,
/// twice the highest output rate's 30,720 per tick.
pub(super) const READ_FRAMES: usize = RING_FRAMES * 4;
// The largest period (x64 at an 8192 quantum) fits half the post ring
// once folded, and the analyser drains faster than the highest output
// rate fills it.
const _: () = assert!((8192 * 64) >> MAX_FOLD_SHIFT <= POST_RING_FRAMES / 2);
const _: () = assert!(
    READ_FRAMES
        >= 2 * (audivane_protocol::MAX_OUTPUT_RATE as usize * TICK.as_millis() as usize / 1000)
);

/// Both FFTs advance by the same hop: 50% overlap for the short one, 87.5%
/// for the long one, so every report carries fresh data for both bands.
pub(super) const HOP: usize = FFT_SIZE / 2;
pub(super) const TICK: Duration = Duration::from_millis(10);
pub(super) const DB_FLOOR: f64 = -160.0;

/// Number of log bins for a tap at `rate`: from 10 Hz, every bin whose upper
/// edge lies at or below [`spectrum_top_hz`] (none straddles the top).
pub fn spectrum_bin_count(rate: u32) -> usize {
    bins_up_to(spectrum_top_hz(rate))
}

/// The top edge of a tap's log grid at `rate`: [`F_MAX_HZ`], or the Nyquist
/// of the FFT that serves the top bins less `NYQUIST_GUARD_BINS`.
pub fn spectrum_top_hz(rate: u32) -> f64 {
    let rate = rate.max(1);
    let (top_rate, size) = if decimation_stages(rate) == 0 {
        (rate, FFT_SIZE)
    } else {
        let high = rate >> high_stages(rate);
        (high, high_fft_size(high))
    };
    let bin_hz = f64::from(top_rate) / size as f64;
    (f64::from(top_rate) / 2.0 - NYQUIST_GUARD_BINS * bin_hz).min(F_MAX_HZ)
}

/// The number of log bins whose upper edge (half a step above the centre)
/// lies at or below `edge_hz`; at least one.
pub(super) fn bins_up_to(edge_hz: f64) -> usize {
    let steps = f64::from(BINS_PER_OCTAVE) * (edge_hz / F_MIN_HZ).log2() - 0.5;
    if steps.is_nan() || steps < 0.0 {
        return 1;
    }
    // A hair of slack so an edge exactly on a bin's upper edge keeps it.
    (steps + 1.0e-9).floor() as usize + 1
}

/// Centre frequency of log bin `index`: `F_MIN_HZ * 2^(index / 24)`. The bin
/// spans half a step (1/48 octave) either side.
pub fn spectrum_bin_centre_hz(index: usize) -> f64 {
    F_MIN_HZ * 2.0_f64.powf(index as f64 / f64::from(BINS_PER_OCTAVE))
}

/// Number of `/2` half-band decimation stages before the FFTs so the analysis
/// rate always lands in the 44.1/48 kHz family while preserving 10 Hz..20 kHz.
pub(super) fn decimation_stages(rate: u32) -> usize {
    let mut r = rate;
    let mut stages = 0;
    while r >= 88_200 && r.is_multiple_of(2) {
        r /= 2;
        stages += 1;
    }
    stages
}

/// Number of `/2` stages before the high path's FFT: down to 352.8/384 kHz
/// at most, where [`F_MAX_HZ`] still lies well inside the last stage's
/// alias-free band. Never more than [`decimation_stages`].
pub(super) fn high_stages(rate: u32) -> usize {
    let mut r = rate;
    let mut stages = 0;
    while stages < decimation_stages(rate) && f64::from(r) / 4.0 >= 1.1 * F_MAX_HZ {
        r /= 2;
        stages += 1;
    }
    stages
}

/// The high path's FFT size at `rate`: bins at most [`HIGH_BIN_HZ`] wide.
pub(super) fn high_fft_size(rate: u32) -> usize {
    ((f64::from(rate) / HIGH_BIN_HZ).ceil() as usize)
        .next_power_of_two()
        .max(256)
}
