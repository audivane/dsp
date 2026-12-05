//! One tap's rolling frames, the FFT resolutions and the averaged log bins.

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

#[cfg(test)]
mod tests {
    use super::super::grid::spectrum_bin_centre_hz;
    use super::super::worker::read_available;
    use super::*;

    fn sine(frames: usize, rate: u32, freq: f64, amplitude: f64) -> Vec<f32> {
        (0..frames)
            .flat_map(|n| {
                let sample = (amplitude
                    * (2.0 * std::f64::consts::PI * freq * n as f64 / f64::from(rate)).sin())
                    as f32;
                [sample, sample]
            })
            .collect()
    }

    fn tagged(samples: Vec<f32>, rate: u32, epoch: u32) -> Vec<TapSample> {
        samples
            .into_iter()
            .map(|value| TapSample { value, rate, epoch })
            .collect()
    }

    fn peak_bin(bins: &[f32]) -> (usize, f32) {
        bins.iter()
            .enumerate()
            .max_by(|(_, a), (_, b)| a.partial_cmp(b).unwrap())
            .map(|(i, &db)| (i, db))
            .unwrap()
    }

    /// Deterministic white noise with the requested RMS.
    fn white_noise(frames: usize, rms: f64, seed: u64) -> Vec<f32> {
        let mut state = seed;
        let mut out = Vec::with_capacity(frames * 2);
        for _ in 0..frames {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let unit = ((state >> 11) as f64) / ((1u64 << 53) as f64);
            let sample = ((unit * 2.0 - 1.0) * rms * 3.0_f64.sqrt()) as f32;
            out.push(sample);
            out.push(sample);
        }
        out
    }

    #[test]
    fn full_scale_sine_reads_zero_db_in_the_right_bin() {
        for rate in [44_100u32, 48_000, 96_000] {
            let mut tap = TapAnalyzer::new(2);
            tap.set_rate(rate);
            // A little over two frames so the 50% overlap window is filled.
            tap.feed(&tagged(
                sine(FFT_SIZE * 2 + HOP, rate, 1_000.0, 1.0),
                rate,
                1,
            ));
            assert!(tap.frames() > 0);
            let bins = tap.finish();
            assert_eq!(bins.len(), spectrum_bin_count(rate));

            let (peak_bin, peak_db) = bins
                .iter()
                .enumerate()
                .max_by(|(_, a), (_, b)| a.partial_cmp(b).unwrap())
                .map(|(i, &db)| (i, db))
                .unwrap();
            assert!(
                (peak_db - 0.0).abs() <= 0.5,
                "rate {rate}: full-scale 1 kHz sine reads {peak_db} dB in bin {peak_bin}"
            );
            let peak_hz = spectrum_bin_centre_hz(peak_bin);
            assert!(
                (peak_hz - 1_000.0).abs() < 100.0,
                "rate {rate}: peak bin at {peak_hz} Hz"
            );
            let others = bins
                .iter()
                .enumerate()
                .filter(|(i, _)| i.abs_diff(peak_bin) > 1)
                .map(|(_, &db)| db)
                .fold(f64::NEG_INFINITY, |a, b| a.max(f64::from(b)));
            assert!(
                others < -20.0,
                "rate {rate}: energy leaked elsewhere ({others} dB)"
            );
        }
    }

    #[test]
    fn silence_and_idle_produce_a_floor_not_a_panic() {
        let mut tap = TapAnalyzer::new(2);
        tap.set_rate(44_100);
        assert_eq!(tap.frames(), 0);
        // No full frame yet: nothing to report.
        tap.feed(&tagged(vec![0.0; 128], 44_100, 1));
        assert_eq!(tap.frames(), 0);
        tap.feed(&tagged(vec![0.0; FFT_SIZE * 2], 44_100, 1));
        assert!(tap.frames() > 0);
        let bins = tap.finish();
        assert!(bins.iter().all(|&db| db <= -150.0));
    }

    #[test]
    fn white_noise_is_smooth_at_minus_twenty_dbfs_rms() {
        let rate = 48_000u32;
        let mut tap = TapAnalyzer::new(2);
        tap.set_rate(rate);
        tap.feed(&tagged(
            white_noise(FFT_SIZE * 8, 0.1, 0x5EED_1234),
            rate,
            1,
        ));
        let bins = tap.finish();

        // No log bin should tower over both neighbours. Compare the average
        // excess, which is what "smooth on average" means for a random
        // spectrum, and keep a generous single-bin bound for the sparse
        // low-frequency bins.
        let mut total_excess = 0.0_f64;
        let mut count = 0usize;
        for i in 1..bins.len() - 1 {
            let neighbours = bins[i - 1].max(bins[i + 1]);
            let excess = f64::from(bins[i] - neighbours);
            total_excess += excess;
            count += 1;
            assert!(
                excess <= 8.0,
                "bin {i} is {excess:.1} dB above both neighbours"
            );
        }
        let average = total_excess / count as f64;
        assert!(
            average <= 3.0,
            "white noise spectrum is not smooth: average excess {average:.2} dB"
        );
    }

    #[test]
    fn rate_change_discards_samples_from_the_old_epoch() {
        // A 999 Hz tone must stay at 999 Hz across a rate change, not land
        // near 2 kHz through old-rate samples analysed at the new rate.
        let mut tap = TapAnalyzer::new(2);
        let old = tagged(sine(FFT_SIZE * 3, 48_000, 999.0, 0.5), 48_000, 1);
        // Old-epoch audio is queued, then the engine changes rate. The new
        // epoch carries a 999 Hz tone at 96 kHz: it must stay at 999 Hz.
        let new = tagged(sine(FFT_SIZE * 3, 96_000, 999.0, 0.5), 96_000, 2);
        tap.feed(&old);
        tap.feed(&new);

        assert_eq!(tap.rate(), 96_000);
        let bins = tap.finish();
        let (index, _) = peak_bin(&bins);
        let peak_hz = spectrum_bin_centre_hz(index);
        assert!(
            (peak_hz - 999.0).abs() < 120.0,
            "999 Hz at 96 kHz landed at {peak_hz} Hz (bin {index})"
        );

        // The old epoch is discarded entirely: a frame made only of it
        // produces no signal after the switch.
        let mut silent = TapAnalyzer::new(2);
        silent.feed(&old);
        silent.feed(&tagged(vec![0.0; FFT_SIZE * 2], 96_000, 2));
        let quiet = silent.finish();
        assert!(
            quiet.iter().all(|&db| db <= -150.0),
            "old-epoch samples survived the rate change: {quiet:?}"
        );
    }

    #[test]
    fn the_analyser_reads_whole_frames_only() {
        // The RT side commits one sample at a time, so a read can land in
        // the middle of a frame; the rest of that frame must stay queued,
        // or every later frame would swap channels.
        let (mut tx, mut rx) = rtrb::RingBuffer::<TapSample>::new(16);
        for value in [1.0, 2.0, 1.0] {
            tx.push(TapSample {
                value,
                rate: 48_000,
                epoch: 1,
            })
            .unwrap();
        }
        let mut scratch = Vec::with_capacity(16);
        read_available(&mut rx, &mut scratch, 2);
        assert_eq!(scratch.len(), 2);
        tx.push(TapSample {
            value: 2.0,
            rate: 48_000,
            epoch: 1,
        })
        .unwrap();
        read_available(&mut rx, &mut scratch, 2);
        assert_eq!(
            scratch.iter().map(|s| s.value).collect::<Vec<_>>(),
            [1.0, 2.0]
        );
    }
}
