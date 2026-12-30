//! Port of `signalsmith-linear/stft.h`'s `DynamicSTFT<double, false, true>`:
//! the non-split, half-bin-shifted STFT Signalsmith Stretch instantiates.
//! `fft.h` is not ported: the transform is `rustfft`'s complex FFT of half
//! the real size, with the same packing, half-bin twist and twiddle tables the
//! C++ `RealFFT<Sample, false, true>` uses.
#![allow(
    clippy::needless_range_loop,
    reason = "ring-buffer and window indexing mirrors the C++ port"
)]

use rustfft::num_complex::Complex64;
use rustfft::{Fft as RustFft, FftPlanner};
use std::f64::consts::PI;
use std::sync::Arc;

/// `DynamicSTFT<Sample, splitComputation, modified>` in the C++ library; only
/// the `<double, false, true>` instantiation is used by Signalsmith Stretch.
const MODIFIED: bool = true;

pub(super) const ALMOST_ZERO: f64 = 1e-30;

/// `SplitFFT::fastSizeAbove` (the set of sizes it chooses is part of the
/// behaviour: FFT length decides the bin geometry).
fn split_fast_size_above(size: usize) -> usize {
    let mut pow2 = 1usize;
    while pow2 < 16 && pow2 < size {
        pow2 *= 2;
    }
    while pow2 * 8 < size {
        pow2 *= 2;
    }
    let mut multiple = size.div_ceil(pow2);
    if multiple == 7 {
        multiple += 1;
    }
    multiple * pow2
}

/// `RealFFT::fastSizeAbove`.
fn real_fast_size_above(size: usize) -> usize {
    split_fast_size_above(size.div_ceil(2)) * 2
}

/// `ModifiedRealFFT<double, false>` (`halfBinShift = true`): a real transform
/// of length `N` exposed as `H = N / 2` complex bins at frequencies
/// `(k + 0.5) / N`.
pub(super) struct Fft {
    fft_samples: usize,
    h_size: usize,
    forward: Arc<dyn RustFft<f64>>,
    inverse: Arc<dyn RustFft<f64>>,
    forward_scratch: Vec<Complex64>,
    inverse_scratch: Vec<Complex64>,
    buf: Vec<Complex64>,
    twiddles: Vec<Complex64>,
    half_bin_twists: Vec<Complex64>,
}

fn polar(phase: f64) -> Complex64 {
    Complex64::new(phase.cos(), phase.sin())
}

impl Fft {
    fn new(fft_samples: usize) -> Self {
        debug_assert!(fft_samples >= 2 && fft_samples.is_multiple_of(2));
        let h_size = fft_samples / 2;
        let mut planner = FftPlanner::<f64>::new();
        let forward = planner.plan_fft_forward(h_size);
        let inverse = planner.plan_fft_inverse(h_size);
        let forward_scratch = vec![Complex64::new(0.0, 0.0); forward.get_inplace_scratch_len()];
        let inverse_scratch = vec![Complex64::new(0.0, 0.0); inverse.get_inplace_scratch_len()];
        let twiddles = (0..=h_size / 2)
            .map(|i| {
                let rot_phase = (i as f64 + 0.5) * ((-2.0 * PI) / fft_samples as f64) - PI / 2.0;
                polar(rot_phase)
            })
            .collect();
        let half_bin_twists = (0..h_size)
            .map(|i| {
                let twist_phase = (-2.0 * PI) * i as f64 / fft_samples as f64;
                polar(twist_phase)
            })
            .collect();
        Self {
            fft_samples,
            h_size,
            forward,
            inverse,
            forward_scratch,
            inverse_scratch,
            buf: vec![Complex64::new(0.0, 0.0); h_size],
            twiddles,
            half_bin_twists,
        }
    }

    /// `RealFFT::fft(time, freq)` for `halfBinShift = true`.
    pub(super) fn forward(&mut self, time: &[f64], freq: &mut [Complex64]) {
        let h = self.h_size;
        debug_assert!(time.len() >= self.fft_samples);
        debug_assert_eq!(freq.len(), h);
        for i in 0..h {
            let tr = time[2 * i];
            let ti = time[2 * i + 1];
            let w = self.half_bin_twists[i];
            self.buf[i] = Complex64::new(tr * w.re - ti * w.im, ti * w.re + tr * w.im);
        }
        self.forward
            .process_with_scratch(&mut self.buf, &mut self.forward_scratch);
        for i in 0..=(h / 2) {
            let conj_i = h - 1 - i;
            let twiddle = self.twiddles[i];
            let zi = self.buf[i];
            let zc = self.buf[conj_i];
            let odd_r = (zi.re + zc.re) * 0.5;
            let odd_i = (zi.im - zc.im) * 0.5;
            let even_i_r = (zi.re - zc.re) * 0.5;
            let even_i_i = (zi.im + zc.im) * 0.5;
            let even_rot_r = even_i_r * twiddle.re - even_i_i * twiddle.im;
            let even_rot_i = even_i_i * twiddle.re + even_i_r * twiddle.im;
            freq[i] = Complex64::new(odd_r + even_rot_r, odd_i + even_rot_i);
            freq[conj_i] = Complex64::new(odd_r - even_rot_r, even_rot_i - odd_i);
        }
    }

    /// `RealFFT::ifft(freq, time)` for `halfBinShift = true` (unnormalized).
    pub(super) fn inverse(&mut self, freq: &[Complex64], time: &mut [f64]) {
        let h = self.h_size;
        debug_assert_eq!(freq.len(), h);
        debug_assert!(time.len() >= self.fft_samples);
        for i in 0..=(h / 2) {
            let conj_i = h - 1 - i;
            let twiddle = self.twiddles[i];
            let fi = freq[i];
            let fc = freq[conj_i];
            let odd_re = fi.re + fc.re;
            let odd_im = fi.im - fc.im;
            let even_re = fi.re - fc.re;
            let even_im = fi.im + fc.im;
            let even_i_re = even_re * twiddle.re + even_im * twiddle.im;
            let even_i_im = even_im * twiddle.re - even_re * twiddle.im;
            self.buf[i] = Complex64::new(odd_re + even_i_re, odd_im + even_i_im);
            self.buf[conj_i] = Complex64::new(odd_re - even_i_re, even_i_im - odd_im);
        }
        self.inverse
            .process_with_scratch(&mut self.buf, &mut self.inverse_scratch);
        for i in 0..h {
            let tr = self.buf[i].re;
            let ti = self.buf[i].im;
            let w = self.half_bin_twists[i];
            time[2 * i] = tr * w.re + ti * w.im;
            time[2 * i + 1] = ti * w.re - tr * w.im;
        }
    }
}

/// The saved input state (`DynamicSTFT::Input`).
pub(super) struct StftInput {
    pos: usize,
    buffer: Vec<f64>,
}

impl StftInput {
    pub(super) fn new(len: usize) -> Self {
        Self {
            pos: 0,
            buffer: vec![0.0; len],
        }
    }

    pub(super) fn len(&self) -> usize {
        self.buffer.len()
    }

    /// `operator=`: copies the position and buffer contents.
    pub(super) fn assign_from(&mut self, other: &Self) {
        self.pos = other.pos;
        self.buffer.copy_from_slice(&other.buffer);
    }

    /// `swap()`: swaps the position and buffer storage.
    pub(super) fn swap_with(&mut self, other: &mut Self) {
        std::mem::swap(&mut self.pos, &mut other.pos);
        std::mem::swap(&mut self.buffer, &mut other.buffer);
    }
}

/// The saved output state (`DynamicSTFT::Output`).
pub(super) struct StftOutput {
    pos: usize,
    buffer: Vec<f64>,
    window_products: Vec<f64>,
}

impl StftOutput {
    pub(super) fn new(buffer_len: usize, block_samples: usize) -> Self {
        Self {
            pos: 0,
            buffer: vec![0.0; buffer_len],
            window_products: vec![0.0; block_samples],
        }
    }

    pub(super) fn buffer_len(&self) -> usize {
        self.buffer.len()
    }

    pub(super) fn assign_from(&mut self, other: &Self) {
        self.pos = other.pos;
        self.buffer.copy_from_slice(&other.buffer);
        self.window_products.copy_from_slice(&other.window_products);
    }

    pub(super) fn swap_with(&mut self, other: &mut Self) {
        std::mem::swap(&mut self.pos, &mut other.pos);
        std::mem::swap(&mut self.buffer, &mut other.buffer);
        std::mem::swap(&mut self.window_products, &mut other.window_products);
    }
}

pub(super) enum WindowShape {
    Acg,
    Kaiser,
}

struct Kaiser {
    beta: f64,
    inv_b0: f64,
}

impl Kaiser {
    fn bessel0(x: f64) -> f64 {
        const SIGNIFICANCE_LIMIT: f64 = 1e-4;
        let mut result = 0.0;
        let mut term = 1.0;
        let mut m = 0.0;
        while term > SIGNIFICANCE_LIMIT {
            result += term;
            m += 1.0;
            term *= (x * x) / (4.0 * m * m);
        }
        result
    }

    fn heuristic_bandwidth(bandwidth: f64) -> f64 {
        bandwidth
            + 8.0 / ((bandwidth + 3.0) * (bandwidth + 3.0))
            + 0.25 * (3.0 - bandwidth).max(0.0)
    }

    fn with_bandwidth(mut bandwidth: f64, heuristic_optimal: bool) -> Self {
        if heuristic_optimal {
            bandwidth = Self::heuristic_bandwidth(bandwidth);
        }
        bandwidth = bandwidth.max(2.0);
        let alpha = (bandwidth * bandwidth * 0.25 - 1.0).sqrt();
        let beta = alpha * PI;
        Self {
            beta,
            inv_b0: 1.0 / Self::bessel0(beta),
        }
    }

    fn fill(&self, data: &mut [f64]) {
        let inv_size = 1.0 / data.len() as f64;
        for (i, v) in data.iter_mut().enumerate() {
            let r = (2 * i + 1) as f64 * inv_size - 1.0;
            let arg = (1.0 - r * r).sqrt();
            *v = Self::bessel0(self.beta * arg) * self.inv_b0;
        }
    }
}

struct ApproximateConfinedGaussian {
    gaussian_factor: f64,
}

impl ApproximateConfinedGaussian {
    fn with_bandwidth(bandwidth: f64) -> Self {
        let sigma = 0.3 / bandwidth.sqrt();
        Self {
            gaussian_factor: 0.0625 / (sigma * sigma),
        }
    }

    fn gaussian(&self, x: f64) -> f64 {
        (-x * x * self.gaussian_factor).exp()
    }

    fn fill(&self, data: &mut [f64]) {
        let inv_size = 1.0 / data.len() as f64;
        let offset_scale = self.gaussian(1.0) / (self.gaussian(3.0) + self.gaussian(-1.0));
        let norm = 1.0 / (self.gaussian(0.0) - 2.0 * offset_scale * self.gaussian(2.0));
        for (i, v) in data.iter_mut().enumerate() {
            let r = (2 * i + 1) as f64 * inv_size - 1.0;
            *v = norm
                * (self.gaussian(r)
                    - offset_scale * (self.gaussian(r - 2.0) + self.gaussian(r + 2.0)));
        }
    }
}

fn force_perfect_reconstruction(data: &mut [f64], window_length: usize, interval: usize) {
    for i in 0..interval {
        let mut sum2 = 0.0;
        let mut index = i;
        while index < window_length {
            sum2 += data[index] * data[index];
            index += interval;
        }
        let factor = 1.0 / sum2.sqrt();
        let mut index = i;
        while index < window_length {
            data[index] *= factor;
            index += interval;
        }
    }
}

/// `DynamicSTFT<Sample, false, true>`.
pub(super) struct Stft {
    fft: Fft,
    analysis_channels: usize,
    synthesis_channels: usize,
    input_length_samples: usize,
    block_samples: usize,
    fft_samples: usize,
    fft_bins: usize,
    default_interval: usize,
    analysis_window: Vec<f64>,
    synthesis_window: Vec<f64>,
    analysis_offset: usize,
    synthesis_offset: usize,
    spectrum_buffer: Vec<Complex64>,
    time_buffer: Vec<f64>,
    pub(super) input: StftInput,
    pub(super) output: StftOutput,
}

impl Stft {
    pub(super) fn new(
        in_channels: usize,
        out_channels: usize,
        block_samples: usize,
        extra_input_history: usize,
        interval_samples: usize,
    ) -> Self {
        let fft_samples = real_fast_size_above(block_samples.div_ceil(2)) * 2;
        let fft = Fft::new(fft_samples);
        let fft_bins = fft_samples / 2;
        let input_length_samples = block_samples + extra_input_history;
        let interval = if interval_samples != 0 {
            interval_samples
        } else {
            block_samples / 4
        };
        let mut stft = Self {
            fft,
            analysis_channels: in_channels,
            synthesis_channels: out_channels,
            input_length_samples,
            block_samples,
            fft_samples,
            fft_bins,
            default_interval: 0,
            analysis_window: vec![0.0; block_samples],
            synthesis_window: vec![0.0; block_samples],
            analysis_offset: 0,
            synthesis_offset: 0,
            spectrum_buffer: vec![
                Complex64::new(0.0, 0.0);
                fft_bins * in_channels.max(out_channels)
            ],
            time_buffer: vec![0.0; fft_samples],
            input: StftInput::new(input_length_samples * in_channels),
            output: StftOutput::new(block_samples * out_channels, block_samples),
        };
        stft.set_interval(interval, WindowShape::Acg);
        stft.reset(1.0);
        stft
    }

    pub(super) fn block_samples(&self) -> usize {
        self.block_samples
    }

    pub(super) fn fft_samples(&self) -> usize {
        self.fft_samples
    }

    pub(super) fn default_interval(&self) -> usize {
        self.default_interval
    }

    pub(super) fn bands(&self) -> usize {
        self.fft_bins
    }

    pub(super) fn analysis_latency(&self) -> usize {
        self.block_samples - self.analysis_offset
    }

    pub(super) fn synthesis_latency(&self) -> usize {
        self.synthesis_offset
    }

    /// `binToFreq` for `modified = true`.
    #[inline]
    pub(super) fn bin_to_freq(&self, b: f64) -> f64 {
        (b + 0.5) / self.fft_samples as f64
    }

    /// `freqToBin` for `modified = true`.
    #[inline]
    pub(super) fn freq_to_bin(&self, f: f64) -> f64 {
        f * self.fft_samples as f64 - 0.5
    }

    pub(super) fn set_interval(&mut self, default_interval: usize, shape: WindowShape) {
        self.default_interval = default_interval;
        self.analysis_offset = self.block_samples / 2;
        self.synthesis_offset = self.block_samples / 2;
        let bandwidth = self.block_samples as f64 / default_interval as f64;
        match shape {
            WindowShape::Acg => {
                let window = ApproximateConfinedGaussian::with_bandwidth(bandwidth);
                window.fill(&mut self.synthesis_window);
            }
            WindowShape::Kaiser => {
                let window = Kaiser::with_bandwidth(bandwidth, true);
                window.fill(&mut self.synthesis_window);
            }
        }
        if self.analysis_channels == 0 {
            self.analysis_window.fill(1.0);
        } else {
            force_perfect_reconstruction(
                &mut self.synthesis_window,
                self.block_samples,
                self.default_interval,
            );
            self.analysis_window.copy_from_slice(&self.synthesis_window);
        }
    }

    /// `reset(productWeight = 1)`. Only clears and fills; never allocates.
    pub(super) fn spectrum(&self, channel: usize) -> &[Complex64] {
        let base = channel * self.fft_bins;
        &self.spectrum_buffer[base..base + self.fft_bins]
    }

    pub(super) fn spectrum_mut(&mut self, channel: usize) -> &mut [Complex64] {
        let base = channel * self.fft_bins;
        &mut self.spectrum_buffer[base..base + self.fft_bins]
    }

    /// `reset(productWeight = 1)`. Only clears and fills; never allocates.
    pub(super) fn reset(&mut self, product_weight: f64) {
        self.input.pos = self.block_samples;
        self.output.pos = 0;
        self.input.buffer.fill(0.0);
        self.output.buffer.fill(0.0);
        self.spectrum_buffer.fill(Complex64::new(0.0, 0.0));
        self.output.window_products.fill(0.0);
        self.add_window_product();
        let mut i = self.block_samples as isize - self.default_interval as isize - 1;
        while i >= 0 {
            let iu = i as usize;
            let next = self.output.window_products[iu + self.default_interval];
            self.output.window_products[iu] += next;
            i -= 1;
        }
        for v in self.output.window_products.iter_mut() {
            *v = *v * product_weight + ALMOST_ZERO;
        }
        self.move_output(self.default_interval);
    }

    fn add_window_product(&mut self) {
        let block = self.block_samples as isize;
        let shift = self.synthesis_offset as isize - self.analysis_offset as isize;
        let w_min = 0isize.max(shift) as usize;
        let w_max = block.min(block + shift) as usize;
        let pos = self.output.pos;
        let wrap = self.block_samples - pos;
        let chunk1 = w_max.min(w_min.max(wrap));
        let fft_samples = self.fft_samples as f64;
        let Self {
            analysis_window,
            synthesis_window,
            output,
            ..
        } = self;
        let wp = &mut output.window_products;
        for i in w_min..chunk1 {
            let wa = analysis_window[(i as isize - shift) as usize];
            let ws = synthesis_window[i];
            let bi = pos + i;
            wp[bi] += wa * ws * fft_samples;
        }
        for i in chunk1..w_max {
            let wa = analysis_window[(i as isize - shift) as usize];
            let ws = synthesis_window[i];
            let bi = i + pos - self.block_samples;
            wp[bi] += wa * ws * fft_samples;
        }
    }

    pub(super) fn write_input(
        &mut self,
        channel: usize,
        offset: usize,
        length: usize,
        input_array: &[f64],
    ) {
        let l = self.input_length_samples;
        let base = channel * l;
        let offset_pos = (self.input.pos + offset) % l;
        let input_wrap_index = l - offset_pos;
        let chunk1 = length.min(input_wrap_index);
        for i in 0..chunk1 {
            self.input.buffer[base + offset_pos + i] = input_array[i];
        }
        for i in chunk1..length {
            let i2 = i + offset_pos - l;
            self.input.buffer[base + i2] = input_array[i];
        }
    }

    pub(super) fn move_input(&mut self, samples: usize, clear_input: bool) {
        let l = self.input_length_samples;
        if clear_input {
            let input_wrap_index = l - self.input.pos;
            let chunk1 = samples.min(input_wrap_index);
            for c in 0..self.analysis_channels {
                let base = c * l;
                for i in 0..chunk1 {
                    self.input.buffer[base + self.input.pos + i] = 0.0;
                }
                for i in chunk1..samples {
                    let i2 = i + self.input.pos - l;
                    self.input.buffer[base + i2] = 0.0;
                }
            }
        }
        self.input.pos = (self.input.pos + samples) % l;
    }

    /// `readOutput(channel, 1, &v)`.
    #[inline]
    pub(super) fn read_output_one(&self, channel: usize) -> f64 {
        let b = self.block_samples;
        let i2 = self.output.pos;
        self.output.buffer[channel * b + i2] / self.output.window_products[i2]
    }

    pub(super) fn move_output(&mut self, samples: usize) {
        if samples == 1 {
            let pos = self.output.pos;
            for c in 0..self.synthesis_channels {
                self.output.buffer[c * self.block_samples + pos] = 0.0;
            }
            self.output.window_products[pos] = ALMOST_ZERO;
            self.output.pos += 1;
            if self.output.pos >= self.block_samples {
                self.output.pos = 0;
            }
            return;
        }
        let b = self.block_samples;
        let pos = self.output.pos;
        let wrap = b - pos;
        let chunk1 = samples.min(wrap);
        for c in 0..self.synthesis_channels {
            let base = c * b;
            for i in 0..chunk1 {
                self.output.buffer[base + pos + i] = 0.0;
            }
            for i in chunk1..samples {
                let i2 = i + pos - b;
                self.output.buffer[base + i2] = 0.0;
            }
        }
        for i in 0..chunk1 {
            self.output.window_products[pos + i] = ALMOST_ZERO;
        }
        for i in chunk1..samples {
            let i2 = i + pos - b;
            self.output.window_products[i2] = ALMOST_ZERO;
        }
        self.output.pos = (pos + samples) % b;
    }

    /// `analyseSteps()` for `splitComputation = false`.
    pub(super) fn analyse_steps(&self) -> usize {
        self.analysis_channels
    }

    /// `analyseStep(step, samplesInPast)` for `splitComputation = false`.
    pub(super) fn analyse_step(&mut self, step: usize, samples_in_past: usize) {
        let channel = step;
        let l = self.input_length_samples;
        let offset_pos = (2 * l + self.input.pos)
            .wrapping_sub(self.block_samples)
            .wrapping_sub(samples_in_past)
            % l;
        let input_wrap_index = l - offset_pos;
        let chunk1 = self.analysis_offset.min(input_wrap_index);
        let chunk2 = self
            .analysis_offset
            .max(self.block_samples.min(input_wrap_index));
        let base = channel * l;
        let Self {
            input,
            time_buffer,
            analysis_window,
            fft_samples,
            analysis_offset,
            block_samples,
            ..
        } = self;
        let buffer = &input.buffer[base..base + l];
        for i in 0..chunk1 {
            let w = if MODIFIED {
                -analysis_window[i]
            } else {
                analysis_window[i]
            };
            let ti = i + (*fft_samples - *analysis_offset);
            let bi = offset_pos + i;
            time_buffer[ti] = buffer[bi] * w;
        }
        for i in chunk1..*analysis_offset {
            let w = if MODIFIED {
                -analysis_window[i]
            } else {
                analysis_window[i]
            };
            let ti = i + (*fft_samples - *analysis_offset);
            let bi = i + offset_pos - l;
            time_buffer[ti] = buffer[bi] * w;
        }
        for i in *analysis_offset..chunk2 {
            let w = analysis_window[i];
            let ti = i - *analysis_offset;
            let bi = offset_pos + i;
            time_buffer[ti] = buffer[bi] * w;
        }
        for i in chunk2..*block_samples {
            let w = analysis_window[i];
            let ti = i - *analysis_offset;
            let bi = i + offset_pos - l;
            time_buffer[ti] = buffer[bi] * w;
        }
        for i in (*block_samples - *analysis_offset)..(*fft_samples - *analysis_offset) {
            time_buffer[i] = 0.0;
        }
        let bins = self.fft_bins;
        let spec = &mut self.spectrum_buffer[channel * bins..(channel + 1) * bins];
        self.fft.forward(&self.time_buffer, spec);
    }

    /// `synthesiseSteps()` for `splitComputation = false`.
    pub(super) fn synthesise_steps(&self) -> usize {
        self.synthesis_channels
    }

    /// `synthesiseStep(step)` for `splitComputation = false`.
    pub(super) fn synthesise_step(&mut self, step: usize) {
        if step == 0 {
            self.add_window_product();
        }
        let channel = step;
        let bins = self.fft_bins;
        let spec = &self.spectrum_buffer[channel * bins..(channel + 1) * bins];
        self.fft.inverse(spec, &mut self.time_buffer);
        let block = self.block_samples;
        let pos = self.output.pos;
        let wrap = block - pos;
        let chunk1 = self.synthesis_offset.min(wrap);
        let chunk2 = block.min(self.synthesis_offset.max(wrap));
        let fft_samples = self.fft_samples;
        let synthesis_offset = self.synthesis_offset;
        let base = channel * block;
        let Self {
            output,
            synthesis_window,
            time_buffer,
            ..
        } = self;
        let buffer = &mut output.buffer[base..base + block];
        for i in 0..chunk1 {
            let w = if MODIFIED {
                -synthesis_window[i]
            } else {
                synthesis_window[i]
            };
            let ti = i + (fft_samples - synthesis_offset);
            buffer[pos + i] += time_buffer[ti] * w;
        }
        for i in chunk1..synthesis_offset {
            let w = if MODIFIED {
                -synthesis_window[i]
            } else {
                synthesis_window[i]
            };
            let ti = i + (fft_samples - synthesis_offset);
            let bi = i + pos - block;
            buffer[bi] += time_buffer[ti] * w;
        }
        for i in synthesis_offset..chunk2 {
            let w = synthesis_window[i];
            let ti = i - synthesis_offset;
            buffer[pos + i] += time_buffer[ti] * w;
        }
        for i in chunk2..block {
            let w = synthesis_window[i];
            let ti = i - synthesis_offset;
            let bi = i + pos - block;
            buffer[bi] += time_buffer[ti] * w;
        }
    }
}
