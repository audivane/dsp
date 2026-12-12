//! Quiet response for the live analyser, built and run on its worker.

use super::TapFrame;
use super::analyzer::db;
use audivane_dsp_core::Stage;
use audivane_dsp_core::harmonics::{Harmonics, at_wiring_volume};
use audivane_dsp_core::math::fft::RealFftPair;
use audivane_protocol::HarmonicsConfig;
use rustfft::num_complex::Complex64;
use std::borrow::Cow;
use std::time::{Duration, Instant};

const PROBE: f64 = 0.004;
const BLOCK: usize = 256;
const WORK_PER_TICK: Duration = Duration::from_millis(2);
/// Budget for the discarded part of the measured impulse: its RMS against
/// the whole response's.
const TAIL_FRACTION: f64 = 2e-4;
/// The high-pass both the quiet response and the measured output take
/// before the residual, Hz (2nd order, Butterworth): sub-audio settling (a
/// DC servo, a large coupling or feedback capacitor) leaves the response
/// a slow tail that never fits the probe, and is not distortion.
const HIGH_PASS_HZ: f64 = 10.0;

/// [`HIGH_PASS_HZ`] at `rate`, run sample by sample (direct form I).
#[derive(Clone, Copy)]
struct HighPass {
    c: audivane_dsp_core::eq::biquad::Coeffs,
    x: [f64; 2],
    y: [f64; 2],
}

impl HighPass {
    fn new(rate: u32) -> Self {
        let band = audivane_protocol::Band {
            kind: audivane_protocol::FilterType::HighPass,
            freq_hz: HIGH_PASS_HZ,
            gain_db: 0.0,
            q: std::f64::consts::FRAC_1_SQRT_2,
            enabled: true,
        };
        Self {
            c: audivane_dsp_core::eq::biquad::Coeffs::design(&band, f64::from(rate)),
            x: [0.0; 2],
            y: [0.0; 2],
        }
    }

    /// Settled on a steady `x` (its output 0): a signal's offset at the
    /// start of a window does not ring through it.
    fn settle_at(&mut self, x: f64) {
        self.x = [x; 2];
        self.y = [0.0; 2];
    }

    fn tick(&mut self, x: f64) -> f64 {
        let c = &self.c;
        let y =
            c.b0 * x + c.b1 * self.x[0] + c.b2 * self.x[1] - c.a1 * self.y[0] - c.a2 * self.y[1];
        self.x = [x, self.x[0]];
        self.y = [y, self.y[0]];
        y
    }

    /// Frames its start-up takes to fall below the tail budget.
    fn settle_frames(&self) -> usize {
        (self.c.decay_frames() * (1.0 / TAIL_FRACTION).ln()).ceil() as usize
    }
}

pub(super) fn response_frames(rate: u32) -> usize {
    (rate as usize * 3 / 4).clamp(2048, 262_144)
}

/// Central difference of the loaded stage at rest. Render opposite quiet
/// impulses from the same initial state to cancel DC, fixed hum and even
/// nonlinear terms. Each impulse plays on a stage freshly built (a feedback
/// circuit's reset does not return to the built state exactly), at the
/// volume and the learned Source cut the tapped stage played. The load
/// calibration is a scalar at the path's end: the prediction takes it
/// ([`QuietReference::measure_residual`]), so a new value needs no new
/// probe. The stages are dropped after calibration. The playback chain is
/// never involved in the probe.
pub(super) struct Probe {
    stage: Harmonics,
    config: HarmonicsConfig,
    impulse: Vec<f64>,
    pos: usize,
    negative: bool,
    rate: u32,
    source_cut_db: f64,
}

/// A stage of `config` at `rate` with the Source cut `cut_db`, settled at
/// it before it plays.
fn probe_stage(config: &HarmonicsConfig, rate: u32, cut_db: f64) -> Option<Harmonics> {
    let mut stage = Harmonics::try_new(config, f64::from(rate), 1).ok()?;
    stage.set_source_headroom_db(cut_db);
    Some(stage)
}

impl Probe {
    pub(super) fn new(
        config: &HarmonicsConfig,
        rate: u32,
        volume_db: Option<f64>,
        source_cut_db: f64,
    ) -> Option<Self> {
        // The circuit setter changes the ramp target. Building at the
        // applied volume settles both probes at the same operating point.
        let config = volume_db.map_or(Cow::Borrowed(config), |db| {
            Cow::Owned(at_wiring_volume(config, db))
        });
        let stage = probe_stage(&config, rate, source_cut_db)?;
        let len = response_frames(rate);
        (stage.latency_frames() < len).then(|| Self {
            stage,
            config: config.into_owned(),
            impulse: vec![0.0; len],
            pos: 0,
            negative: false,
            rate,
            source_cut_db,
        })
    }

    /// `None` while in progress, `Some(None)` if the response did not
    /// settle within the probe budget.
    pub(super) fn advance(&mut self, n: usize) -> Option<Option<QuietReference>> {
        let start = Instant::now();
        loop {
            let end = (self.pos + BLOCK).min(self.impulse.len());
            let mut buffer = [0.0; BLOCK];
            if self.pos == 0 {
                buffer[0] = if self.negative { -PROBE } else { PROBE };
            }
            self.stage.process(&mut [&mut buffer[..end - self.pos]]);
            for (impulse, sample) in self.impulse[self.pos..end].iter_mut().zip(buffer) {
                *impulse = if self.negative {
                    (*impulse - sample) / (2.0 * PROBE)
                } else {
                    sample
                };
            }
            self.pos = end;
            if end == self.impulse.len() {
                if self.negative {
                    let delay = self.stage.latency_frames();
                    return Some(QuietReference::new(
                        &self.impulse,
                        delay,
                        n,
                        self.stage.drive_offset_db(),
                        self.rate,
                    ));
                }
                match probe_stage(&self.config, self.rate, self.source_cut_db) {
                    Some(stage) => self.stage = stage,
                    None => return Some(None),
                }
                self.pos = 0;
                self.negative = true;
            }
            if start.elapsed() >= WORK_PER_TICK {
                return None;
            }
        }
    }
}

/// One window's reading against the quiet prediction
/// ([`QuietReference::measure_residual`]).
pub(super) struct Reading<'a> {
    /// The residual's RMS against the prediction's, dB.
    pub level_db: f64,
    /// The residual, DC removed.
    pub residual: &'a [f64],
    /// The window's covariances of the input with the output and with the
    /// prediction: their ratio is the output's fitted gain over the
    /// prediction's, fitted alike.
    pub gains: [f64; 2],
}

pub(super) struct QuietReference {
    len: usize,
    delay: usize,
    fft: RealFftPair,
    transfer: Vec<Complex64>,
    bin: Vec<Complex64>,
    input: Vec<f64>,
    output: Vec<f64>,
    residual: Vec<f64>,
    /// The output's high-pass, as the response took it.
    high_pass: HighPass,
    pub(super) drive_offset_db: Option<f64>,
}

impl QuietReference {
    fn new(
        impulse: &[f64],
        delay: usize,
        window: usize,
        drive_offset_db: Option<f64>,
        rate: u32,
    ) -> Option<Self> {
        // The response as the residual sees it: high-passed, so sub-audio
        // settling neither fails the tail check nor counts as distortion.
        let high_pass = HighPass::new(rate);
        let mut hp = high_pass;
        let impulse: Vec<f64> = impulse.iter().map(|&v| hp.tick(v)).collect();
        let impulse = &impulse[..];
        // In energy: a feedback circuit's solver leaves the response a
        // noise floor (about 1e-7 of the probe per sample) that a sum of
        // magnitudes over a long tail counts as unsettled, while its effect
        // on a prediction is the energy's (far below any reading).
        let energy: f64 = impulse.iter().map(|v| v * v).sum();
        let tail: f64 = impulse[impulse.len() * 7 / 8..].iter().map(|v| v * v).sum();
        let budget = energy * TAIL_FRACTION * TAIL_FRACTION;
        // Avoid a reading from a visibly truncated or failed probe.
        if !energy.is_finite() || energy < 1e-24 || tail > budget {
            return None;
        }
        let mut discard = 0.0;
        let len = impulse.iter().rposition(|v| {
            discard += v * v;
            discard > budget
        })? + 1;
        // Long enough for the output's high-pass to settle from a window's
        // start before the residual is read.
        let len = len
            .max(delay + 1)
            .max(high_pass.settle_frames())
            .min(impulse.len());
        // Overlap-save: the first len-1 values can wrap and are discarded.
        let fft_len = (window + len - 1).next_power_of_two();
        let mut fft = RealFftPair::new(fft_len);
        let mut transfer = vec![Complex64::default(); fft.spec_len()];
        fft.forward_padded_complex(&impulse[..len], &mut transfer);
        Some(Self {
            len,
            delay,
            bin: vec![Complex64::default(); transfer.len()],
            transfer,
            fft,
            input: Vec::with_capacity(window + len - 1),
            output: vec![0.0; fft_len],
            residual: Vec::with_capacity(window),
            high_pass,
            drive_offset_db,
        })
    }

    pub(super) fn needed(&self, window: usize) -> usize {
        window + self.len - 1
    }

    /// The window's residual against the quiet prediction for its input,
    /// the prediction scaled by `load_gain` (the load calibration the
    /// output took, a scalar after the path).
    pub(super) fn measure_residual(
        &mut self,
        samples: impl Iterator<Item = TapFrame> + Clone,
        window: &[f64],
        load_gain: f64,
    ) -> Option<Reading<'_>> {
        let skip = self.len - 1;
        self.input.clear();
        self.input.extend(samples.clone().map(|p| f64::from(p[0])));
        self.fft.forward_padded_complex(&self.input, &mut self.bin);
        for (bin, transfer) in self.bin.iter_mut().zip(&self.transfer) {
            *bin *= transfer;
        }
        self.fft
            .inverse_complex_normalized(&mut self.bin, &mut self.output);

        // The tap delays x by the stage latency. The convolution result at
        // index i therefore predicts the tapped y at i - delay.
        let mut moments = [
            (0.0, 0.0), // Quiet prediction.
            (0.0, 0.0), // Output minus prediction.
        ];
        let mut weight = 0.0;
        // The input aligned with each output sample (the tap delays it by
        // the latency), for the two gain fits.
        let xs = &self.input[skip - self.delay..];
        let mut fits = [0.0; 5]; // Σwx, Σwy, Σwp, Σwxy, Σwxp.
        self.residual.clear();
        // The output through the response's high-pass, from the window's
        // start (settled on its first sample).
        let mut hp = self.high_pass;
        let mut ys = samples.map(|p| f64::from(p[1])).peekable();
        hp.settle_at(ys.peek().copied().unwrap_or(0.0));
        let mut ys = ys.map(move |y| hp.tick(y));
        for _ in 0..skip - self.delay {
            ys.next();
        }
        for (((y, &expected), &w), &x) in ys.zip(&self.output[skip..]).zip(window).zip(xs) {
            let expected = expected * load_gain;
            let residual = y - expected;
            for (sum, v) in fits.iter_mut().zip([x, y, expected, x * y, x * expected]) {
                *sum += w * v;
            }
            self.residual.push(residual);
            for ((sum, square), v) in moments.iter_mut().zip([expected, residual]) {
                *sum += w * v;
                *square += w * v * v;
            }
            weight += w;
        }
        let [signal, residual] = moments.map(|(sum, square)| square - sum * sum / weight);
        let [sx, sy, sp, sxy, sxp] = fits;
        let gains = [sxy - sx * sy / weight, sxp - sx * sp / weight];
        (signal > 0.0 && residual.is_finite()).then(|| {
            let dc = moments[1].0 / weight;
            for sample in &mut self.residual {
                *sample -= dc;
            }
            Reading {
                level_db: db((residual.max(0.0) / signal).sqrt()),
                residual: self.residual.as_slice(),
                gains,
            }
        })
    }
}
