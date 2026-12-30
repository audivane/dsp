//! One tap's rolling frames, the FFT resolutions and the averaged log bins.

mod stereo;

use super::bands::log_bands;
use super::decimate::{CascadedDecimator, HalfBandStage, HighPath};
use super::grid::{
    BASE_MAX_HZ, CROSSOVER_BINS, DB_FLOOR, FFT_SIZE, HOP, LONG_FFT_SIZE, bins_up_to,
    decimation_stages, high_stages, spectrum_bin_count,
};
use super::resolution::Resolution;
use super::tap::TapSample;

/// One tap's rolling frames, the FFT resolutions and averaged log bins.
///
/// Rates at or above 88.2 kHz are decimated on the analysis thread by a
/// cascaded half-band anti-alias filter to the 44.1/48 kHz family, so
/// resolution and bass calibration stay uniform up to 768 kHz; the bins above
/// 20 kHz then come from a [`HighPath`]. Every [`HOP`] decimated frames the
/// short FFT ([`FFT_SIZE`]) analyses the newest frames for every other log
/// bin; once [`LONG_FFT_SIZE`] are buffered the long FFT also analyses the
/// low band (log bins narrower than [`CROSSOVER_BINS`] short-FFT bins, below
/// roughly 800 Hz at 48 kHz).
pub(crate) struct TapAnalyzer {
    channels: usize,
    rate: u32,
    analysis_rate: u32,
    epoch: u32,
    bins: usize,
    decimator: CascadedDecimator,
    in_frame: Vec<f32>,
    decim_frame: Vec<f32>,
    /// Interleaved `LONG_FFT_SIZE`-frame rolling buffer (at `analysis_rate`).
    buf: Vec<f32>,
    fill: usize,
    /// First frame still eligible for stereo analysis after an idle period.
    stereo_start: usize,
    short: Resolution,
    long: Resolution,
    high: Option<HighPath>,
}

impl TapAnalyzer {
    pub(crate) fn new(channels: usize) -> Self {
        let channels = channels.max(1);
        Self {
            channels,
            rate: 0,
            analysis_rate: 0,
            epoch: 0,
            bins: 0,
            decimator: CascadedDecimator::new(),
            in_frame: vec![0.0; channels],
            decim_frame: vec![0.0; channels],
            buf: vec![0.0; LONG_FFT_SIZE * channels],
            fill: 0,
            stereo_start: 0,
            short: Resolution::new(FFT_SIZE),
            long: Resolution::new(LONG_FFT_SIZE),
            high: None,
        }
    }

    pub(crate) fn set_rate(&mut self, rate: u32) {
        self.rate = rate.max(1);
        let stages = decimation_stages(self.rate);
        let high = high_stages(self.rate);
        self.analysis_rate = (self.rate >> stages).max(1);
        // The base stages after the high path's (the same filters as a
        // cascade from the tap's rate would end with).
        let base_stages = stages - high;
        self.decimator.configure(
            (0..base_stages)
                .map(|s| HalfBandStage::new(self.channels, base_stages - 1 - s))
                .collect(),
        );
        self.bins = spectrum_bin_count(self.rate);
        let base_bins = if stages == 0 {
            self.bins
        } else {
            bins_up_to(BASE_MAX_HZ).min(self.bins)
        };
        self.high = (stages > 0 && base_bins < self.bins)
            .then(|| HighPath::new(self.channels, self.rate, self.bins));
        let short_bin_hz = f64::from(self.analysis_rate) / FFT_SIZE as f64;
        let (analysis_rate, bins) = (self.analysis_rate, self.bins);
        self.short.set_bands(
            analysis_rate,
            bins,
            log_bands(analysis_rate, FFT_SIZE, 0..base_bins, None),
        );
        self.long.set_bands(
            analysis_rate,
            bins,
            log_bands(
                analysis_rate,
                LONG_FFT_SIZE,
                0..base_bins,
                Some(CROSSOVER_BINS * short_bin_hz),
            ),
        );
        self.reset();
    }

    pub(crate) fn reset(&mut self) {
        self.fill = 0;
        self.stereo_start = 0;
        self.decimator.reset();
        self.short.reset();
        self.long.reset();
        if let Some(high) = &mut self.high {
            high.reset();
        }
    }

    pub(crate) fn frames(&self) -> u64 {
        self.short.frames
    }

    pub(crate) fn rate(&self) -> u32 {
        self.rate
    }

    pub(super) fn epoch(&self) -> u32 {
        self.epoch
    }

    pub(crate) fn feed(&mut self, samples: &[TapSample]) {
        let channels = self.channels;
        for frame in samples.chunks_exact(channels) {
            let first = frame[0];
            // A rate change starts a new epoch: everything already buffered
            // was produced at the old rate and must not be analysed at the
            // new one.
            if first.epoch != self.epoch {
                self.epoch = first.epoch;
                self.set_rate(first.rate);
            }
            if self.bins == 0 {
                continue;
            }
            for (dst, sample) in self.in_frame.iter_mut().zip(frame) {
                *dst = sample.value;
            }
            let input = match &mut self.high {
                Some(high) => {
                    if !high.push(&self.in_frame, channels) {
                        continue;
                    }
                    &high.frame
                }
                None => &self.in_frame,
            };
            let base = self.fill * channels;
            if self.decimator.is_identity() {
                self.buf[base..base + channels].copy_from_slice(input);
            } else if self.decimator.push_frame(input, &mut self.decim_frame) {
                self.buf[base..base + channels].copy_from_slice(&self.decim_frame);
            } else {
                continue;
            }
            self.fill += 1;
            if self.fill >= FFT_SIZE && (self.fill - FFT_SIZE).is_multiple_of(HOP) {
                let filled = &self.buf[..self.fill * channels];
                self.short.analyze(filled, channels);
                if self.fill == LONG_FFT_SIZE {
                    self.long.analyze(filled, channels);
                    self.buf.copy_within(HOP * channels.., 0);
                    self.fill -= HOP;
                    self.stereo_start = self.stereo_start.saturating_sub(HOP);
                }
            }
        }
    }

    /// Mean level per log bin since the last call, in dB (0 dB = full-scale
    /// sine), rounded to 0.1 dB, then reset.
    pub(crate) fn finish(&mut self) -> Vec<f32> {
        let mut out = vec![DB_FLOOR as f32; self.bins];
        self.short.write(&mut out);
        if self.long.frames > 0 {
            self.long.write(&mut out);
        }
        if let Some(high) = &mut self.high {
            if high.res.frames > 0 {
                high.res.write(&mut out);
            }
            high.res.reset();
        }
        self.short.reset();
        self.long.reset();
        out
    }
}
