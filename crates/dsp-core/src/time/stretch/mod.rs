//! Rust port of Signalsmith Stretch (`double`, version 1.3.1) and its bridge
//! entry points, used by `time/pitch.rs` and `time/tempo.rs` on every target.
//!
//! Only the surface the stages use is ported: `configure`, `reset`,
//! `setTransposeSemitones`, `setFormantFactor`, latencies, `process` and the
//! bridge's `av_stretch_process` tail-lift wrapper. The FFT is `rustfft`
//! with the same packing and half-bin twiddles.

pub(crate) mod bridge;
mod rng;
mod stft;

#[cfg(test)]
mod tests;

use rng::RandomEngine;
use rustfft::num_complex::Complex64;
use stft::{Stft, StftInput, StftOutput, WindowShape};

const NOISE_FLOOR: f64 = 1e-15;
const MAX_CLEAN_STRETCH: f64 = 2.0;
const SPLIT_MAIN_PREDICTION: usize = 8;
const SMOOTH_ENERGY_STEPS: usize = 3;
const TAIL_LIFT: f64 = 5e-8;

#[inline]
fn cmul(a: Complex64, b: Complex64) -> Complex64 {
    Complex64::new(a.re * b.re - a.im * b.im, a.re * b.im + a.im * b.re)
}

#[inline]
fn cmul_conj_second(a: Complex64, b: Complex64) -> Complex64 {
    Complex64::new(b.re * a.re + b.im * a.im, b.re * a.im - b.im * a.re)
}

#[inline]
fn cnorm(a: Complex64) -> f64 {
    a.re * a.re + a.im * a.im
}

#[inline]
fn cscale(a: Complex64, s: f64) -> Complex64 {
    Complex64::new(a.re * s, a.im * s)
}

#[inline]
fn zero() -> Complex64 {
    Complex64::new(0.0, 0.0)
}

#[derive(Clone, Copy)]
struct Band {
    input: Complex64,
    prev_input: Complex64,
    output: Complex64,
    input_energy: f64,
}

impl Default for Band {
    fn default() -> Self {
        Self {
            input: zero(),
            prev_input: zero(),
            output: zero(),
            input_energy: 0.0,
        }
    }
}

#[derive(Clone, Copy)]
struct Peak {
    input: f64,
    output: f64,
}

#[derive(Clone, Copy)]
struct PitchMapPoint {
    input_bin: f64,
    freq_grad: f64,
}

#[derive(Clone, Copy)]
struct Prediction {
    energy: f64,
    input: Complex64,
}

impl Default for Prediction {
    fn default() -> Self {
        Self {
            energy: 0.0,
            input: zero(),
        }
    }
}

impl Prediction {
    fn make_output(&self, mut phase: Complex64) -> Complex64 {
        let mut phase_norm = cnorm(phase);
        if phase_norm <= NOISE_FLOOR {
            phase = self.input;
            phase_norm = cnorm(self.input) + NOISE_FLOOR;
        }
        cscale(phase, (self.energy / phase_norm).sqrt())
    }
}

#[derive(Clone, Copy)]
struct BlockProcess {
    samples_since_last: usize,
    steps: usize,
    step: usize,
    new_spectrum: bool,
    reanalyse_prev: bool,
    mapped_frequencies: bool,
    process_formants: bool,
    time_factor: f64,
}

impl Default for BlockProcess {
    fn default() -> Self {
        Self {
            samples_since_last: usize::MAX,
            steps: 0,
            step: 0,
            new_spectrum: false,
            reanalyse_prev: false,
            mapped_frequencies: false,
            process_formants: false,
            time_factor: 0.0,
        }
    }
}

/// Inputs view for the process loop: either slices (tests / safe API) or raw
/// channel pointers (the bridge shim), so the latter does not allocate.
pub(super) trait SampleInputs {
    fn sample(&self, channel: usize, index: usize) -> f64;
}

pub(super) trait SampleOutputs {
    fn set(&mut self, channel: usize, index: usize, value: f64);
}

#[inline]
fn sample_input<I: SampleInputs + ?Sized>(
    inputs: &I,
    channel: usize,
    index: usize,
    lift: bool,
) -> f64 {
    let s = inputs.sample(channel, index);
    if lift && channel == 0 && index == 0 {
        if s < 0.0 {
            s - TAIL_LIFT
        } else {
            s + TAIL_LIFT
        }
    } else {
        s
    }
}

/// `SignalsmithStretch<double>` with the bridge's options.
pub(crate) struct SignalsmithStretch {
    split_computation: bool,
    block_process: BlockProcess,
    silence_counter: usize,
    silence_first: bool,

    freq_multiplier: f64,
    freq_tonality_limit: f64,
    formant_compensation: bool,
    formant_multiplier: f64,
    inv_formant_multiplier: f64,
    formant_base_freq: f64,

    stft: Stft,
    stashed_input: StftInput,
    stashed_output: StftOutput,
    tmp_buffer: Vec<f64>,

    channels: usize,
    bands: usize,
    prev_input_offset: i32,
    did_seek: bool,
    seek_time_factor: f64,

    channel_bands: Vec<Band>,
    peaks: Vec<Peak>,
    energy: Vec<f64>,
    smoothed_energy: Vec<f64>,
    output_map: Vec<PitchMapPoint>,
    channel_predictions: Vec<Prediction>,
    random_engine: RandomEngine,
    process_spectrum_steps: usize,
    smooth_energy_state: f64,
    freq_estimate_weighted: f64,
    freq_estimate_weight: f64,
    freq_estimate: f64,
    formant_metric: Vec<f64>,
}

impl SignalsmithStretch {
    /// `SignalsmithStretch()`: seeds the random engine like
    /// `std::random_device{}()` does in the C++ default constructor.
    pub(crate) fn new() -> Self {
        let random_engine = RandomEngine::new();
        // All buffers are sized by `configure`; these are the empty shapes
        // before it runs (and match the C++ member initializers).
        Self {
            split_computation: false,
            block_process: BlockProcess::default(),
            silence_counter: 0,
            silence_first: true,
            freq_multiplier: 1.0,
            freq_tonality_limit: 0.5,
            formant_compensation: false,
            formant_multiplier: 1.0,
            inv_formant_multiplier: 1.0,
            formant_base_freq: 0.0,
            stft: Stft::new(0, 0, 64, 0, 16),
            stashed_input: StftInput::new(0),
            stashed_output: StftOutput::new(0, 0),
            tmp_buffer: Vec::new(),
            channels: 0,
            bands: 0,
            prev_input_offset: -1,
            did_seek: false,
            seek_time_factor: 1.0,
            channel_bands: Vec::new(),
            peaks: Vec::new(),
            energy: Vec::new(),
            smoothed_energy: Vec::new(),
            output_map: Vec::new(),
            channel_predictions: Vec::new(),
            random_engine,
            process_spectrum_steps: 0,
            smooth_energy_state: 0.0,
            freq_estimate_weighted: 0.0,
            freq_estimate_weight: 0.0,
            freq_estimate: 0.0,
            formant_metric: Vec::new(),
        }
    }

    pub(crate) fn configure(
        &mut self,
        channels: usize,
        block_samples: usize,
        interval_samples: usize,
        split_computation: bool,
    ) {
        self.split_computation = split_computation;
        self.channels = channels;
        self.stft = Stft::new(channels, channels, block_samples, interval_samples + 1, 0);
        self.stft
            .set_interval(interval_samples, WindowShape::Kaiser);
        self.stft.reset(0.1);
        self.stashed_input = StftInput::new(self.stft.input.len());
        self.stashed_input.assign_from(&self.stft.input);
        self.stashed_output = StftOutput::new(self.stft.output.buffer_len(), block_samples);
        self.stashed_output.assign_from(&self.stft.output);
        self.tmp_buffer
            .resize(block_samples + interval_samples, 0.0);

        self.bands = self.stft.bands();
        self.channel_bands = vec![Band::default(); self.bands * channels];
        self.peaks = Vec::with_capacity(self.bands / 2 + 1);
        self.energy.resize(self.bands, 0.0);
        self.smoothed_energy.resize(self.bands, 0.0);
        self.output_map.resize(
            self.bands,
            PitchMapPoint {
                input_bin: 0.0,
                freq_grad: 0.0,
            },
        );
        self.channel_predictions = vec![Prediction::default(); channels * self.bands];
        self.block_process = BlockProcess::default();
        self.formant_metric.resize(self.bands + 2, 0.0);
        // Match the C++ vector resize/assign semantics on a reconfigure:
        self.energy.fill(0.0);
        self.smoothed_energy.fill(0.0);
        self.formant_metric.fill(0.0);
        self.process_spectrum_steps = 0;
        self.smooth_energy_state = 0.0;
        self.prev_input_offset = -1;
        self.did_seek = false;
    }

    pub(crate) fn block_samples(&self) -> usize {
        self.stft.block_samples()
    }

    pub(crate) fn input_latency(&self) -> usize {
        self.stft.analysis_latency()
    }

    pub(crate) fn output_latency(&self) -> usize {
        self.stft.synthesis_latency()
            + if self.split_computation {
                self.stft.default_interval()
            } else {
                0
            }
    }

    pub(crate) fn reset(&mut self) {
        self.stft.reset(0.1);
        self.stashed_input.assign_from(&self.stft.input);
        self.stashed_output.assign_from(&self.stft.output);
        self.prev_input_offset = -1;
        self.channel_bands.fill(Band::default());
        self.silence_counter = 0;
        self.did_seek = false;
        self.block_process = BlockProcess::default();
        self.freq_estimate_weighted = 0.0;
        self.freq_estimate_weight = 0.0;
    }

    pub(crate) fn set_transpose_factor(&mut self, multiplier: f64, tonality_limit: f64) {
        self.freq_multiplier = multiplier;
        if tonality_limit > 0.0 {
            self.freq_tonality_limit = tonality_limit / multiplier.sqrt();
        } else {
            self.freq_tonality_limit = 1.0;
        }
    }

    pub(crate) fn set_transpose_semitones(&mut self, semitones: f64, tonality_limit: f64) {
        self.set_transpose_factor(2.0_f64.powf(semitones / 12.0), tonality_limit);
    }

    pub(crate) fn set_formant_factor(&mut self, multiplier: f64, compensate_pitch: bool) {
        self.formant_multiplier = multiplier;
        self.inv_formant_multiplier = 1.0 / multiplier;
        self.formant_compensation = compensate_pitch;
    }

    pub(super) fn process_impl<I: SampleInputs + ?Sized, O: SampleOutputs + ?Sized>(
        &mut self,
        inputs: &I,
        input_samples: usize,
        outputs: &mut O,
        output_samples: usize,
        lift: bool,
    ) {
        let channels = self.channels;
        let mut prev_copied_input: i32 = 0;

        let mut total_energy = 0.0;
        for c in 0..channels {
            for i in 0..input_samples {
                let s = sample_input(inputs, c, i, lift);
                total_energy += s * s;
            }
        }

        if total_energy < NOISE_FLOOR {
            if self.silence_counter >= 2 * self.stft.block_samples() {
                if self.silence_first {
                    self.silence_first = false;
                    self.block_process = BlockProcess::default();
                    for b in self.channel_bands.iter_mut() {
                        b.input = zero();
                        b.prev_input = zero();
                        b.output = zero();
                        b.input_energy = 0.0;
                    }
                }
                if input_samples > 0 {
                    for output_index in 0..output_samples {
                        let input_index = output_index % input_samples;
                        for c in 0..channels {
                            let v = sample_input(inputs, c, input_index, lift);
                            outputs.set(c, output_index, v);
                        }
                    }
                } else {
                    for c in 0..channels {
                        for output_index in 0..output_samples {
                            outputs.set(c, output_index, 0.0);
                        }
                    }
                }
                self.copy_input(inputs, input_samples as i32, &mut prev_copied_input, lift);
                return;
            } else {
                self.silence_counter += input_samples;
            }
        } else {
            self.silence_counter = 0;
            self.silence_first = true;
        }

        for output_index in 0..output_samples {
            let new_block = self.block_process.samples_since_last >= self.stft.default_interval();
            if new_block {
                self.block_process.step = 0;
                self.block_process.steps = 0;
                self.block_process.samples_since_last = 0;

                let input_offset = ((output_index as f64 * input_samples as f64)
                    / output_samples as f64)
                    .round() as i32;
                let input_interval = input_offset - self.prev_input_offset;
                self.prev_input_offset = input_offset;

                self.copy_input(inputs, input_offset, &mut prev_copied_input, lift);
                self.stashed_input.assign_from(&self.stft.input);
                if self.split_computation {
                    self.stashed_output.assign_from(&self.stft.output);
                    let interval = self.stft.default_interval();
                    self.stft.move_output(interval);
                }

                self.block_process.new_spectrum = self.did_seek || input_interval > 0;
                self.block_process.mapped_frequencies = self.freq_multiplier != 1.0;
                if self.block_process.new_spectrum {
                    let default_interval = self.stft.default_interval() as i32;
                    self.block_process.reanalyse_prev =
                        self.did_seek || (input_interval - default_interval).abs() > 0;
                    if self.block_process.reanalyse_prev {
                        self.block_process.steps += self.stft.analyse_steps() + 1;
                    }
                    self.block_process.steps += self.stft.analyse_steps() + 1;
                }
                self.block_process.process_formants = self.formant_multiplier != 1.0
                    || (self.formant_compensation && self.block_process.mapped_frequencies);
                self.block_process.time_factor = if self.did_seek {
                    self.seek_time_factor
                } else {
                    self.stft.default_interval() as f64 / input_interval.max(1) as f64
                };
                self.did_seek = false;

                self.update_process_spectrum_steps();
                self.block_process.steps += self.process_spectrum_steps;
                self.block_process.steps += self.stft.synthesise_steps() + 1;
            }

            let mut process_to_step = if new_block {
                self.block_process.steps
            } else {
                0
            };
            if self.split_computation {
                let process_ratio = (self.block_process.samples_since_last + 1) as f64
                    / self.stft.default_interval() as f64;
                let scaled = ((self.block_process.steps as f32) + 0.999_f32) as f64 * process_ratio;
                process_to_step = self.block_process.steps.min(scaled as usize);
            }

            while self.block_process.step < process_to_step {
                let mut step = self.block_process.step;
                self.block_process.step += 1;

                if self.block_process.new_spectrum {
                    if self.block_process.reanalyse_prev {
                        let analyse_steps = self.stft.analyse_steps();
                        if step < analyse_steps {
                            self.stashed_input.swap_with(&mut self.stft.input);
                            let past = self.stft.default_interval();
                            self.stft.analyse_step(step, past);
                            self.stashed_input.swap_with(&mut self.stft.input);
                            continue;
                        }
                        step -= analyse_steps;
                        if step < 1 {
                            let bands = self.bands;
                            for c in 0..channels {
                                let base = c * bands;
                                for b in 0..bands {
                                    let v = self.stft.spectrum(c)[b];
                                    self.channel_bands[base + b].prev_input = v;
                                }
                            }
                            continue;
                        }
                        step -= 1;
                    }

                    let analyse_steps = self.stft.analyse_steps();
                    if step < analyse_steps {
                        self.stashed_input.swap_with(&mut self.stft.input);
                        self.stft.analyse_step(step, 0);
                        self.stashed_input.swap_with(&mut self.stft.input);
                        continue;
                    }
                    step -= analyse_steps;
                    if step < 1 {
                        let bands = self.bands;
                        for c in 0..channels {
                            let base = c * bands;
                            for b in 0..bands {
                                let v = self.stft.spectrum(c)[b];
                                self.channel_bands[base + b].input = v;
                            }
                        }
                        continue;
                    }
                    step -= 1;
                }

                if step < self.process_spectrum_steps {
                    self.process_spectrum(step);
                    continue;
                }
                step -= self.process_spectrum_steps;

                if step < 1 {
                    let bands = self.bands;
                    for c in 0..channels {
                        let base = c * bands;
                        for b in 0..bands {
                            let v = self.channel_bands[base + b].output;
                            self.stft.spectrum_mut(c)[b] = v;
                        }
                    }
                    continue;
                }
                step -= 1;

                if step < self.stft.synthesise_steps() {
                    self.stft.synthesise_step(step);
                    continue;
                }
            }

            self.block_process.samples_since_last += 1;
            if self.split_computation {
                self.stashed_output.swap_with(&mut self.stft.output);
            }
            for c in 0..channels {
                let v = self.stft.read_output_one(c);
                outputs.set(c, output_index, v);
            }
            self.stft.move_output(1);
            if self.split_computation {
                self.stashed_output.swap_with(&mut self.stft.output);
            }
        }

        self.copy_input(inputs, input_samples as i32, &mut prev_copied_input, lift);
        self.prev_input_offset -= input_samples as i32;
    }

    fn copy_input<I: SampleInputs + ?Sized>(
        &mut self,
        inputs: &I,
        to_index: i32,
        prev_copied_input: &mut i32,
        lift: bool,
    ) {
        let max_len = (self.stft.block_samples() + self.stft.default_interval()) as i32;
        let diff = (to_index - *prev_copied_input).max(0);
        let length = max_len.min(diff) as usize;
        let offset = (to_index - length as i32).max(0) as usize;
        for c in 0..self.channels {
            for (i, slot) in self.tmp_buffer[..length].iter_mut().enumerate() {
                *slot = sample_input(inputs, c, i + offset, lift);
            }
            self.stft
                .write_input(c, 0, length, &self.tmp_buffer[..length]);
        }
        self.stft.move_input(length, false);
        *prev_copied_input = to_index;
    }

    fn update_process_spectrum_steps(&mut self) {
        self.process_spectrum_steps = 0;
        if self.block_process.new_spectrum {
            self.process_spectrum_steps += self.channels;
        }
        if self.block_process.mapped_frequencies {
            self.process_spectrum_steps += SMOOTH_ENERGY_STEPS;
            self.process_spectrum_steps += 1;
        }
        self.process_spectrum_steps += 1;
        self.process_spectrum_steps += self.channels;
        self.process_spectrum_steps += SPLIT_MAIN_PREDICTION;
        if self.block_process.new_spectrum {
            self.process_spectrum_steps += 1;
        }
        if self.block_process.process_formants {
            self.process_spectrum_steps += 3;
        }
    }

    #[inline]
    fn band_to_freq(&self, b: f64) -> f64 {
        self.stft.bin_to_freq(b)
    }

    #[inline]
    fn freq_to_band(&self, f: f64) -> f64 {
        self.stft.freq_to_bin(f)
    }

    #[inline]
    fn get_band_input(&self, channel: usize, index: i64) -> Complex64 {
        if index < 0 || index >= self.bands as i64 {
            return zero();
        }
        self.channel_bands[index as usize + channel * self.bands].input
    }

    #[inline]
    fn get_band_prev_input(&self, channel: usize, index: i64) -> Complex64 {
        if index < 0 || index >= self.bands as i64 {
            return zero();
        }
        self.channel_bands[index as usize + channel * self.bands].prev_input
    }

    #[inline]
    fn get_band_input_energy(&self, channel: usize, index: i64) -> f64 {
        if index < 0 || index >= self.bands as i64 {
            return 0.0;
        }
        self.channel_bands[index as usize + channel * self.bands].input_energy
    }

    #[inline]
    fn get_fractional_input(&self, channel: usize, low_index: i64, fractional: f64) -> Complex64 {
        let low = self.get_band_input(channel, low_index);
        let high = self.get_band_input(channel, low_index + 1);
        let diff = Complex64::new(high.re - low.re, high.im - low.im);
        let v = cscale(diff, fractional);
        Complex64::new(low.re + v.re, low.im + v.im)
    }

    #[inline]
    fn get_fractional_prev_input(
        &self,
        channel: usize,
        low_index: i64,
        fractional: f64,
    ) -> Complex64 {
        let low = self.get_band_prev_input(channel, low_index);
        let high = self.get_band_prev_input(channel, low_index + 1);
        let diff = Complex64::new(high.re - low.re, high.im - low.im);
        let v = cscale(diff, fractional);
        Complex64::new(low.re + v.re, low.im + v.im)
    }

    #[inline]
    fn get_fractional_energy(&self, channel: usize, low_index: i64, fractional: f64) -> f64 {
        let low = self.get_band_input_energy(channel, low_index);
        let high = self.get_band_input_energy(channel, low_index + 1);
        low + (high - low) * fractional
    }

    #[inline]
    fn get_fractional_input_at(&self, channel: usize, input_index: f64) -> Complex64 {
        let low_index = input_index.floor() as i64;
        let frac = input_index - low_index as f64;
        self.get_fractional_input(channel, low_index, frac)
    }

    fn process_spectrum(&mut self, mut step: usize) {
        let mut time_factor = self.block_process.time_factor;
        let smoothing_bins = self.stft.fft_samples() as f64 / self.stft.default_interval() as f64;
        let long_vertical_step = smoothing_bins.round() as i32;
        time_factor = time_factor.max(1.0 / MAX_CLEAN_STRETCH);
        let random_time_factor = time_factor > MAX_CLEAN_STRETCH;
        let dist_a = MAX_CLEAN_STRETCH * 2.0 * f64::from(random_time_factor) - time_factor;
        let dist_b = time_factor;

        if self.block_process.new_spectrum {
            if step < self.channels {
                let channel = step;
                let bands = self.bands;
                let default_interval = self.stft.default_interval() as f64;
                let mut rot = {
                    let phase =
                        self.band_to_freq(0.0) * default_interval * (2.0 * std::f64::consts::PI);
                    Complex64::new(phase.cos(), phase.sin())
                };
                let freq_step = self.band_to_freq(1.0) - self.band_to_freq(0.0);
                let rot_step = {
                    let phase = freq_step * default_interval * (2.0 * std::f64::consts::PI);
                    Complex64::new(phase.cos(), phase.sin())
                };
                let base = channel * bands;
                for b in 0..bands {
                    let bin = &mut self.channel_bands[base + b];
                    bin.output = cmul(bin.output, rot);
                    bin.prev_input = cmul(bin.prev_input, rot);
                    rot = cmul(rot, rot_step);
                }
                return;
            }
            step -= self.channels;
        }

        if self.block_process.mapped_frequencies {
            if step < SMOOTH_ENERGY_STEPS {
                self.smooth_energy(step, smoothing_bins);
                return;
            }
            step -= SMOOTH_ENERGY_STEPS;
            if step == 0 {
                self.find_peaks();
                return;
            }
            step -= 1;
        }

        if step == 0 {
            if self.block_process.mapped_frequencies {
                self.update_output_map();
            } else {
                let bands = self.bands;
                for c in 0..self.channels {
                    let base = c * bands;
                    for b in 0..bands {
                        let e = cnorm(self.channel_bands[base + b].input);
                        self.channel_bands[base + b].input_energy = e;
                    }
                }
                for (b, p) in self.output_map.iter_mut().enumerate() {
                    *p = PitchMapPoint {
                        input_bin: b as f64,
                        freq_grad: 1.0,
                    };
                }
            }
            return;
        }
        step -= 1;

        if self.block_process.process_formants {
            if step < 3 {
                self.update_formants(step);
                return;
            }
            step -= 3;
        }

        if step < self.channels {
            let c = step;
            let bands = self.bands;
            let base = c * bands;
            for b in 0..bands {
                let map_point = self.output_map[b];
                let low_index = map_point.input_bin.floor() as i64;
                let frac_index = map_point.input_bin - low_index as f64;

                let pred_idx = base + b;
                let prev_energy = self.channel_predictions[pred_idx].energy;
                let mut energy = self.get_fractional_energy(c, low_index, frac_index);
                energy *= map_point.freq_grad.max(0.0);
                let pred_input = self.get_fractional_input(c, low_index, frac_index);
                self.channel_predictions[pred_idx].energy = energy;
                self.channel_predictions[pred_idx].input = pred_input;

                let output_bin = self.channel_bands[base + b].output;
                let prev_input = self.get_fractional_prev_input(c, low_index, frac_index);
                let freq_twist = cmul_conj_second(pred_input, prev_input);
                let phase = cmul(output_bin, freq_twist);
                let denom = prev_energy.max(energy) + NOISE_FLOOR;
                self.channel_bands[base + b].output =
                    Complex64::new(phase.re / denom, phase.im / denom);
            }
            return;
        }
        step -= self.channels;

        if step < SPLIT_MAIN_PREDICTION {
            let chunk = step;
            let bands = self.bands;
            let start_b = (bands * chunk / SPLIT_MAIN_PREDICTION) as i32;
            let end_b = (bands * (chunk + 1) / SPLIT_MAIN_PREDICTION) as i32;
            for b in start_b..end_b {
                let b = b as usize;
                let mut max_channel = 0usize;
                let mut max_energy = self.channel_predictions[b].energy;
                for c in 1..self.channels {
                    let e = self.channel_predictions[c * bands + b].energy;
                    if e > max_energy {
                        max_channel = c;
                        max_energy = e;
                    }
                }
                let max_base = max_channel * bands;
                let prediction = self.channel_predictions[max_base + b];
                let map_point = self.output_map[b];

                let mut phase = zero();

                if b > 0 {
                    let bin_time_factor = if random_time_factor {
                        self.random_engine.uniform(dist_a, dist_b)
                    } else {
                        time_factor
                    };
                    let down_input = self.get_fractional_input_at(
                        max_channel,
                        map_point.input_bin - bin_time_factor,
                    );
                    let short_vertical_twist = cmul_conj_second(prediction.input, down_input);
                    let down_bin = self.channel_bands[max_base + b - 1].output;
                    let add = cmul(down_bin, short_vertical_twist);
                    phase = Complex64::new(phase.re + add.re, phase.im + add.im);

                    if b as i32 >= long_vertical_step {
                        let long_b = b - long_vertical_step as usize;
                        let long_down_input = self.get_fractional_input_at(
                            max_channel,
                            map_point.input_bin - long_vertical_step as f64 * bin_time_factor,
                        );
                        let long_vertical_twist =
                            cmul_conj_second(prediction.input, long_down_input);
                        let long_down_bin = self.channel_bands[max_base + long_b].output;
                        let add = cmul(long_down_bin, long_vertical_twist);
                        phase = Complex64::new(phase.re + add.re, phase.im + add.im);
                    }
                }
                if b < bands - 1 {
                    let up_prediction = self.channel_predictions[max_base + b + 1];
                    let up_map_point = self.output_map[b + 1];

                    let bin_time_factor = if random_time_factor {
                        self.random_engine.uniform(dist_a, dist_b)
                    } else {
                        time_factor
                    };
                    let down_input = self.get_fractional_input_at(
                        max_channel,
                        up_map_point.input_bin - bin_time_factor,
                    );
                    let short_vertical_twist = cmul_conj_second(up_prediction.input, down_input);
                    let up_bin = self.channel_bands[max_base + b + 1].output;
                    let add = cmul_conj_second(up_bin, short_vertical_twist);
                    phase = Complex64::new(phase.re + add.re, phase.im + add.im);

                    if (b as i32) < (bands as i32 - long_vertical_step) {
                        let long_b = b + long_vertical_step as usize;
                        let long_up_prediction = self.channel_predictions[max_base + long_b];
                        let long_up_map_point = self.output_map[long_b];
                        let long_down_input = self.get_fractional_input_at(
                            max_channel,
                            long_up_map_point.input_bin
                                - long_vertical_step as f64 * bin_time_factor,
                        );
                        let long_vertical_twist =
                            cmul_conj_second(long_up_prediction.input, long_down_input);
                        let long_up_bin = self.channel_bands[max_base + long_b].output;
                        let add = cmul_conj_second(long_up_bin, long_vertical_twist);
                        phase = Complex64::new(phase.re + add.re, phase.im + add.im);
                    }
                }

                let out = prediction.make_output(phase);
                self.channel_bands[max_base + b].output = out;

                for c in 0..self.channels {
                    if c != max_channel {
                        let channel_prediction = self.channel_predictions[c * bands + b];
                        let channel_twist =
                            cmul_conj_second(channel_prediction.input, prediction.input);
                        let channel_phase = cmul(out, channel_twist);
                        self.channel_bands[c * bands + b].output =
                            channel_prediction.make_output(channel_phase);
                    }
                }
            }
            return;
        }
        step -= SPLIT_MAIN_PREDICTION;

        if self.block_process.new_spectrum && step == 0 {
            for bin in self.channel_bands.iter_mut() {
                bin.prev_input = bin.input;
            }
        }
    }

    fn smooth_energy(&mut self, step: usize, smoothing_bins: f64) {
        let smoothing_slew = 1.0 / (1.0 + smoothing_bins * 0.5);
        if step == 0 {
            self.energy.fill(0.0);
            let bands = self.bands;
            for c in 0..self.channels {
                let base = c * bands;
                for b in 0..bands {
                    let e = cnorm(self.channel_bands[base + b].input);
                    self.channel_bands[base + b].input_energy = e;
                    self.energy[b] += e;
                }
            }
            self.smoothed_energy.copy_from_slice(&self.energy);
            self.smooth_energy_state = 0.0;
            return;
        }
        let mut e = self.smooth_energy_state;
        for v in self.smoothed_energy.iter_mut().rev() {
            e += (*v - e) * smoothing_slew;
            *v = e;
        }
        for v in self.smoothed_energy.iter_mut() {
            e += (*v - e) * smoothing_slew;
            *v = e;
        }
        self.smooth_energy_state = e;
    }

    fn map_freq(&self, freq: f64) -> f64 {
        if freq > self.freq_tonality_limit {
            freq + (self.freq_multiplier - 1.0) * self.freq_tonality_limit
        } else {
            freq * self.freq_multiplier
        }
    }

    fn find_peaks(&mut self) {
        self.peaks.clear();
        let bands = self.bands;
        let mut start = 0usize;
        while start < bands {
            if self.energy[start] > self.smoothed_energy[start] {
                let mut end = start;
                let mut band_sum = 0.0;
                let mut energy_sum = 0.0;
                while end < bands && self.energy[end] > self.smoothed_energy[end] {
                    band_sum += end as f64 * self.energy[end];
                    energy_sum += self.energy[end];
                    end += 1;
                }
                let avg_band = band_sum / energy_sum;
                let avg_freq = self.band_to_freq(avg_band);
                let output = self.freq_to_band(self.map_freq(avg_freq));
                self.peaks.push(Peak {
                    input: avg_band,
                    output,
                });
                start = end;
            }
            start += 1;
        }
    }

    fn update_output_map(&mut self) {
        let bands = self.bands;
        if self.peaks.is_empty() {
            for (b, p) in self.output_map.iter_mut().enumerate() {
                *p = PitchMapPoint {
                    input_bin: b as f64,
                    freq_grad: 1.0,
                };
            }
            return;
        }
        let first = self.peaks[0];
        let bottom_offset = first.input - first.output;
        let bottom_count = (bands as i32).min(first.output.ceil() as i32);
        let mut b = 0i32;
        while b < bottom_count {
            self.output_map[b as usize] = PitchMapPoint {
                input_bin: b as f64 + bottom_offset,
                freq_grad: 1.0,
            };
            b += 1;
        }
        for p in 1..self.peaks.len() {
            let prev = self.peaks[p - 1];
            let next = self.peaks[p];
            let range_scale = 1.0 / (next.output - prev.output);
            let out_offset = prev.input - prev.output;
            let out_scale = next.input - next.output - prev.input + prev.output;
            let grad_scale = out_scale * range_scale;
            let start_bin = 0.max(prev.output.ceil() as i32);
            let end_bin = (bands as i32).min(next.output.ceil() as i32);
            let mut b = start_bin;
            while b < end_bin {
                let r = (b as f64 - prev.output) * range_scale;
                let h = r * r * (3.0 - 2.0 * r);
                let out_b = b as f64 + out_offset + h * out_scale;
                let grad_h = 6.0 * r * (1.0 - r);
                let grad_b = 1.0 + grad_h * grad_scale;
                self.output_map[b as usize] = PitchMapPoint {
                    input_bin: out_b,
                    freq_grad: grad_b,
                };
                b += 1;
            }
        }
        let last = *self.peaks.last().unwrap();
        let top_offset = last.input - last.output;
        let mut b = 0.max(last.output as i32);
        while b < bands as i32 {
            self.output_map[b as usize] = PitchMapPoint {
                input_bin: b as f64 + top_offset,
                freq_grad: 1.0,
            };
            b += 1;
        }
    }

    fn inv_map_formant(&self, freq: f64) -> f64 {
        if freq * self.inv_formant_multiplier > self.freq_tonality_limit {
            freq + (1.0 - self.formant_multiplier) * self.freq_tonality_limit
        } else {
            freq * self.inv_formant_multiplier
        }
    }

    fn estimate_frequency(&mut self) -> f64 {
        let bands = self.bands;
        let mut peak_indices = [0usize; 3];
        for b in 1..bands.saturating_sub(1) {
            let e = self.formant_metric[b];
            if e < self.formant_metric[b - 1] || e <= self.formant_metric[b + 1] {
                continue;
            }
            if e > self.formant_metric[peak_indices[0]] {
                if e > self.formant_metric[peak_indices[1]] {
                    if e > self.formant_metric[peak_indices[2]] {
                        peak_indices = [peak_indices[1], peak_indices[2], b];
                    } else {
                        peak_indices = [peak_indices[1], b, peak_indices[2]];
                    }
                } else {
                    peak_indices[0] = b;
                }
            }
        }

        let mut peak_estimate = peak_indices[2] as i32;
        if self.formant_metric[peak_indices[1]] > self.formant_metric[peak_indices[2]] * 0.1 {
            let diff = (peak_estimate - peak_indices[1] as i32).abs();
            if diff > peak_estimate / 8 && diff < peak_estimate * 7 / 8 {
                peak_estimate %= diff;
            }
            if self.formant_metric[peak_indices[0]] > self.formant_metric[peak_indices[2]] * 0.01 {
                let diff = (peak_estimate - peak_indices[0] as i32).abs();
                if diff > peak_estimate / 8 && diff < peak_estimate * 7 / 8 {
                    peak_estimate %= diff;
                }
            }
        }
        let weight = self.formant_metric[peak_indices[2]];
        self.freq_estimate_weighted +=
            (peak_estimate as f64 * weight - self.freq_estimate_weighted) * 0.25;
        self.freq_estimate_weight += (weight - self.freq_estimate_weight) * 0.25;
        self.freq_estimate_weighted / (self.freq_estimate_weight + 1e-30)
    }

    fn update_formants(&mut self, step: usize) {
        let bands = self.bands;
        if step == 0 {
            self.formant_metric.fill(0.0);
            for c in 0..self.channels {
                let base = c * bands;
                for b in 0..bands {
                    let e = self.channel_bands[base + b].input_energy;
                    self.formant_metric[b] += e;
                }
            }
            self.freq_estimate = self.freq_to_band(self.formant_base_freq);
            if self.formant_base_freq <= 0.0 {
                self.freq_estimate = self.estimate_frequency();
            }
            for v in self.formant_metric.iter_mut() {
                *v = v.sqrt();
            }
        } else if step == 1 {
            let slew = 1.0 / (self.freq_estimate * 0.5 + 1.0);
            let mut e = 0.0;
            for _ in 0..2 {
                for v in self.formant_metric[..bands].iter_mut().rev() {
                    e += (*v - e) * slew;
                    *v = e;
                }
                for v in self.formant_metric[..bands].iter_mut() {
                    e += (*v - e) * slew;
                    *v = e;
                }
            }
        } else {
            let get_formant = |metric: &[f64], band: f64| -> f64 {
                if band < 0.0 {
                    return 0.0;
                }
                let band = band.min(bands as f64);
                let floor_band = band.floor() as usize;
                let frac_band = band - floor_band as f64;
                let low = metric[floor_band];
                let high = metric[floor_band + 1];
                low + (high - low) * frac_band
            };
            for b in 0..bands {
                let input_f = self.band_to_freq(b as f64);
                let mut output_f = if self.formant_compensation {
                    self.map_freq(input_f)
                } else {
                    input_f
                };
                output_f = self.inv_map_formant(output_f);

                let input_e = self.formant_metric[b];
                let target_e = get_formant(&self.formant_metric, self.freq_to_band(output_f));
                let formant_ratio = target_e / (input_e + 1e-30);
                let energy_ratio = formant_ratio * formant_ratio;
                for c in 0..self.channels {
                    let base = c * bands;
                    self.channel_bands[base + b].input_energy *= energy_ratio;
                }
            }
        }
    }
}
