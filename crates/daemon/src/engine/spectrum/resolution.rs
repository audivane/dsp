//! One FFT size for a tap: window, plan, power spectrum and the averaged
//! values of the log bins it serves.

use super::bands::{LogBand, band_power, to_db, tonal_peaks_in};
use audivane_dsp_core::math::fft::RealFftPair;
use rustfft::num_complex::Complex64;

/// One FFT size for a tap: window, plan, last power spectrum and the
/// averaged values of the log bins it serves.
pub(super) struct Resolution {
    pub(super) size: usize,
    window: Vec<f64>,
    inv_norm: f64,
    windowed: Vec<f64>,
    fft: RealFftPair,
    spec: Vec<Complex64>,
    /// Channel-mean power per FFT bin, normalised so a full-scale sine's
    /// peak bin is 1.0.
    power: Vec<f64>,
    bands: Vec<LogBand>,
    /// Log-grid index -> entry of `bands`.
    slot_of: Vec<Option<usize>>,
    /// The FFT bins whose peaks can land in `bands` (the tonal search).
    peak_bins: std::ops::Range<usize>,
    /// Per entry of `bands`: tonal reading of the current frame.
    tonal: Vec<f64>,
    /// Summed linear power per entry of `bands` since the last report.
    accum: Vec<f64>,
    pub(super) frames: u64,
    rate: u32,
}

impl Resolution {
    pub(super) fn new(size: usize) -> Self {
        let window: Vec<f64> = (0..size)
            .map(|n| 0.5 - 0.5 * (2.0 * std::f64::consts::PI * n as f64 / size as f64).cos())
            .collect();
        let window_sum: f64 = window.iter().sum();
        let fft = RealFftPair::new(size);
        let spec = vec![Complex64::new(0.0, 0.0); fft.spec_len()];
        Self {
            size,
            window,
            inv_norm: 1.0 / (window_sum / 2.0).powi(2),
            windowed: vec![0.0; size],
            fft,
            spec,
            power: vec![0.0; size / 2 + 1],
            bands: Vec::new(),
            slot_of: Vec::new(),
            peak_bins: 0..0,
            tonal: Vec::new(),
            accum: Vec::new(),
            frames: 0,
            rate: 1,
        }
    }

    pub(super) fn set_bands(&mut self, rate: u32, bins: usize, bands: Vec<LogBand>) {
        self.rate = rate;
        self.accum = vec![0.0; bands.len()];
        self.tonal = vec![0.0; bands.len()];
        self.slot_of = vec![None; bins];
        for (slot, band) in bands.iter().enumerate() {
            self.slot_of[band.index] = Some(slot);
        }
        let bins_of = || bands.iter().flat_map(|b| b.weights.iter().map(|&(k, _)| k));
        self.peak_bins = match (bins_of().min(), bins_of().max()) {
            (Some(lo), Some(hi)) => lo.saturating_sub(1)..(hi + 2).min(self.power.len()),
            _ => 0..0,
        };
        self.bands = bands;
        self.frames = 0;
    }

    pub(super) fn reset(&mut self) {
        self.accum.fill(0.0);
        self.frames = 0;
    }

    /// Analyse the last `size` frames of the interleaved buffer `frames`.
    pub(super) fn analyze(&mut self, frames: &[f32], channels: usize) {
        let size = self.size;
        let start = frames.len() / channels - size;
        self.power.fill(0.0);
        for channel in 0..channels {
            for n in 0..size {
                self.windowed[n] =
                    f64::from(frames[(start + n) * channels + channel]) * self.window[n];
            }
            self.fft
                .forward_padded_complex(&self.windowed, &mut self.spec);
            for (dst, c) in self.power.iter_mut().zip(self.spec.iter()) {
                *dst += (c.re * c.re + c.im * c.im) * self.inv_norm;
            }
        }
        let inv_channels = 1.0 / channels as f64;
        for power in &mut self.power {
            *power *= inv_channels;
        }
        self.find_tonal_peaks();
        for (slot, band) in self.bands.iter().enumerate() {
            let value = band_power(&self.power, band).max(self.tonal[slot]);
            self.accum[slot] += value;
        }
        self.frames += 1;
    }

    /// Tonal readings: a narrow band only holds part of a sine's main lobe, so
    /// for every genuine coherent tone peak in the power spectrum its
    /// parabolically interpolated peak (the sine's true level) goes to the log
    /// bin holding the interpolated peak frequency, and that bin reads the
    /// higher of its band power and this peak. Random local maxima in broadband
    /// noise are rejected by requiring the peak to stand well above the noise
    /// floor outside the Hann main lobe (`±3..=±8` bins).
    pub(super) fn find_tonal_peaks(&mut self) {
        let bin_hz = f64::from(self.rate) / self.size as f64;
        tonal_peaks_in(
            &self.power,
            self.peak_bins.clone(),
            bin_hz,
            &self.slot_of,
            &mut self.tonal,
        );
    }

    /// Write the averaged dB values of this resolution's bands into `out`.
    pub(super) fn write(&self, out: &mut [f32]) {
        let frames = self.frames.max(1) as f64;
        for (band, &total) in self.bands.iter().zip(&self.accum) {
            if let Some(dst) = out.get_mut(band.index) {
                *dst = to_db(total / frames);
            }
        }
    }
}
