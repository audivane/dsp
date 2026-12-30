//! Coherent tone measurements and level-step recovery on the playback renderer.

use super::{FIT_RATE_HZ, FitPoint, FitRecovery, FitTone, MAX_ORDER, MID_HZ, db};
use crate::harmonics::{Harmonics, wiring::FitWiring};
use crate::{Complex64, Stage, math::db::db_to_lin};
use std::f64::consts::TAU;

pub(super) fn check_reference(stage: &Harmonics, samples: &[f64]) -> Result<(), String> {
    if let Some(circuit) = stage.circuit().filter(|c| c.is_custom()) {
        let stats = circuit.solve_stats();
        let ceiling = circuit.bound() * stage.output_trim.abs();
        if samples.iter().any(|s| !s.is_finite() || s.abs() >= ceiling)
            || circuit.custom_muted()
            || stats.failed | stats.skipped | stats.resets | stats.clipped != 0
        {
            return Err(
                "Custom reference clamped, held, muted or faulted during measurement.".into(),
            );
        }
    }
    Ok(())
}

const BURST_WINDOW_MS: usize = 20;
const BURST_WINDOWS: usize = 20;

#[derive(Clone, Copy)]
pub(super) struct MeasuredTone {
    pub(super) hz: u32,
    pub(super) level_db: f64,
    pub(super) fundamental: Complex64,
    pub(super) tone: FitTone,
}

pub(super) struct Bench<'a> {
    cancelled: &'a dyn Fn() -> bool,
    input_v: f64,
    output_v: f64,
    channels: usize,
    left: Vec<f64>,
    right: Vec<f64>,
}

impl<'a> Bench<'a> {
    pub(super) fn new(wiring: &FitWiring<'_>, cancelled: &'a dyn Fn() -> bool) -> Self {
        Self {
            cancelled,
            input_v: wiring.device.inputs[0].nominal_peak_v,
            output_v: wiring.device.outputs[0].nominal_peak_v,
            channels: wiring.channels(),
            left: Vec::new(),
            right: Vec::new(),
        }
    }

    pub(super) fn check_cancelled(&self) -> Result<(), String> {
        if (self.cancelled)() {
            Err("Circuit fit cancelled.".into())
        } else {
            Ok(())
        }
    }

    fn drive(&mut self, stage: &mut Harmonics, hz: u32, peak: f64, frames: usize, fade: usize) {
        // Every segment begins on a whole period. Build one period and repeat
        // it to avoid evaluating trigonometry for every simulated sample.
        let period = fit_period(hz);
        self.left.clear();
        self.left.extend(
            (0..period.min(frames))
                .map(|i| peak * (TAU * f64::from(hz) * i as f64 / FIT_RATE_HZ).cos()),
        );
        for i in period..frames {
            self.left.push(self.left[i % period]);
        }
        // Fade a tone in before measuring it. A hard cosine step would
        // excite coupling and servo tails whose drift leaks into H2 to H9.
        for (i, sample) in self.left[..fade].iter_mut().enumerate() {
            *sample *= 0.5 * (1.0 - (std::f64::consts::PI * i as f64 / fade as f64).cos());
        }
        if self.channels > 1 && stage.shares_channel_state() {
            self.right.clone_from(&self.left);
            stage.process(&mut [&mut self.left, &mut self.right]);
        } else {
            stage.process(&mut [&mut self.left]);
        }
    }

    pub(super) fn drive_probe(
        &mut self,
        stage: &mut Harmonics,
        signal: &[f64],
        output: &mut [f64],
        offset: usize,
    ) -> Result<(), String> {
        let stereo = self.channels > 1 && stage.shares_channel_state();
        for (block, (input, output)) in signal.chunks(8192).zip(output.chunks_mut(8192)).enumerate()
        {
            self.check_cancelled()?;
            let start = offset + block * 8192;
            for (sample, &input) in output.iter_mut().zip(input) {
                *sample = input * self.input_v;
            }
            let fade = (FIT_RATE_HZ * 0.035) as usize;
            for (i, sample) in output[..fade.saturating_sub(start).min(input.len())]
                .iter_mut()
                .enumerate()
            {
                *sample *=
                    0.5 * (1.0 - (std::f64::consts::PI * (start + i) as f64 / fade as f64).cos());
            }
            if stereo {
                self.right.clear();
                self.right.extend_from_slice(output);
                stage.process(&mut [output, &mut self.right]);
            } else {
                stage.process(&mut [output]);
            }
            check_reference(stage, output)?;
            if let Some(circuit) = stage.circuit().filter(|circuit| circuit.has_mains_hum()) {
                for (i, sample) in output.iter_mut().enumerate() {
                    *sample -= circuit.fit_idle_sample(start + i) * stage.output_trim;
                }
            }
        }
        Ok(())
    }

    pub(super) fn tone(
        &mut self,
        stage: &mut Harmonics,
        hz: u32,
        level_db: f64,
    ) -> Result<MeasuredTone, String> {
        self.measure_tone(stage, hz, level_db, false)?
            .ok_or_else(|| missing_fundamental(hz, level_db))
    }

    /// A circuit can lose its fundamental in overdrive. Keep valid levels
    /// measurable without assigning a phase or a THD to the silent output.
    pub(super) fn reference_tone(
        &mut self,
        stage: &mut Harmonics,
        hz: u32,
        level_db: f64,
    ) -> Result<Option<MeasuredTone>, String> {
        if level_db > 0.0 {
            self.measure_tone(stage, hz, level_db, false)
        } else {
            self.tone(stage, hz, level_db).map(Some)
        }
    }

    /// Shorter windows rank candidates. The final report uses the full window.
    pub(super) fn training_tone(
        &mut self,
        stage: &mut Harmonics,
        hz: u32,
        level_db: f64,
    ) -> Result<MeasuredTone, String> {
        self.measure_tone(stage, hz, level_db, true)?
            .ok_or_else(|| missing_fundamental(hz, level_db))
    }

    fn measure_tone(
        &mut self,
        stage: &mut Harmonics,
        hz: u32,
        level_db: f64,
        training: bool,
    ) -> Result<Option<MeasuredTone>, String> {
        self.check_cancelled()?;
        stage.reset();
        let peak = db_to_lin(level_db);
        let fade = (FIT_RATE_HZ * 0.035) as usize;
        // A tenth of a second contains complete cycles of every grid tone
        // and both standard mains frequencies. Compare complex bins in
        // consecutive windows so drift in gain or phase extends the settle.
        let period = fit_period(hz);
        let window_s = if training { 0.025 } else { 0.1 };
        let window = period * ((FIT_RATE_HZ * window_s / period as f64).ceil() as usize).max(2);
        // The first projection is used only for comparison. The next
        // window starts at or after the minimum for the reported phasor.
        let min_s = match (training, stage.circuit().is_some(), hz) {
            (true, _, _) => 0.075,
            (_, true, ..=40) => 0.9,
            (_, true, ..=160) | (_, false, ..=40) => 0.4,
            (_, true, _) => 0.2,
            (_, false, _) => 0.1,
        };
        let settle = period * ((FIT_RATE_HZ * min_s / period as f64).ceil() as usize).max(3);
        let mut offset = 0;
        while offset < settle {
            self.check_cancelled()?;
            let frames = if offset == 0 {
                window.max(fade.div_ceil(period) * period)
            } else {
                window
            }
            .min(settle - offset);
            self.drive(
                stage,
                hz,
                peak * self.input_v,
                frames,
                if offset == 0 { fade.min(frames) } else { 0 },
            );
            check_reference(stage, &self.left)?;
            offset += frames;
        }
        let mut previous = None;
        let mut row;
        let attempts = if training {
            1
        } else if hz <= 40 {
            10
        } else {
            7
        };
        for attempt in 0..attempts {
            self.check_cancelled()?;
            self.drive(stage, hz, peak * self.input_v, window, 0);
            // The idle waveform is a separately measured signal from the
            // same solver rest state, including its mains phase and latency.
            check_reference(stage, &self.left)?;
            if let Some(circuit) = stage.circuit().filter(|circuit| circuit.has_mains_hum()) {
                for (i, sample) in self.left.iter_mut().enumerate() {
                    *sample -= circuit.fit_idle_sample(offset + i) * stage.output_trim;
                }
            }
            row = project(&self.left, hz);
            let settled = previous.is_some_and(|last| settled_bins(&row, &last));
            if attempt + 1 == attempts || settled {
                if !settled && stage.circuit().is_some_and(|c| c.is_custom()) {
                    return Err(format!(
                        "Custom reference did not settle at {hz} Hz, {level_db} dBFS."
                    ));
                }
                return self.finish_tone(stage, hz, level_db, peak, row, settled);
            }
            previous = Some(row);
            offset += window;
        }
        unreachable!("the settle loop always returns")
    }

    fn finish_tone(
        &self,
        stage: &Harmonics,
        hz: u32,
        level_db: f64,
        peak: f64,
        row: [Complex64; MAX_ORDER + 1],
        settled: bool,
    ) -> Result<Option<MeasuredTone>, String> {
        let h1 = row[1];
        if !h1.norm().is_finite() {
            return Err(format!("non-finite output at {hz} Hz, {level_db} dBFS"));
        }
        if h1.norm() < 1e-12 {
            return Ok(None);
        }
        let h1_phase = (h1 / h1.norm()).conj();
        let harmonics =
            std::array::from_fn(|i| (row[i + 2] / h1.norm()) * h1_phase.powu((i + 2) as u32));
        let thd = harmonics
            .iter()
            .map(Complex64::norm_sqr)
            .sum::<f64>()
            .sqrt();
        let latency = Complex64::from_polar(
            1.0,
            TAU * f64::from(hz) * stage.latency_frames() as f64 / FIT_RATE_HZ,
        );
        Ok(Some(MeasuredTone {
            hz,
            level_db,
            fundamental: h1 * latency / (self.output_v * peak),
            tone: FitTone {
                settled,
                gain_db: db(h1.norm() / (self.output_v * peak)),
                thd_db: db(thd),
                harmonics,
            },
        }))
    }

    pub(super) fn measure_fit(
        &mut self,
        stage: &mut Harmonics,
        reference: &[MeasuredTone],
    ) -> Result<Vec<FitPoint>, String> {
        reference
            .iter()
            .map(|row| {
                let measured = self.tone(stage, row.hz, row.level_db)?;
                Ok(FitPoint {
                    hz: row.hz,
                    level_db: row.level_db,
                    circuit: row.tone,
                    approximation: measured.tone,
                })
            })
            .collect()
    }

    pub(super) fn recovery(
        &mut self,
        stage: &mut Harmonics,
        overdrive: f64,
    ) -> Result<FitRecovery, String> {
        stage.reset();
        let drive = self.input_v * db_to_lin(overdrive);
        let frames = FIT_RATE_HZ as usize * BURST_WINDOW_MS / 1000;
        let mut idle = Vec::with_capacity(BURST_WINDOWS);
        let mut loud = Vec::with_capacity(BURST_WINDOWS);
        let mut release = Vec::with_capacity(BURST_WINDOWS);
        for (series, peak) in [(&mut idle, 0.04), (&mut loud, 1.0), (&mut release, 0.04)] {
            for _ in 0..BURST_WINDOWS {
                self.check_cancelled()?;
                self.drive(stage, MID_HZ, drive * peak, frames, 0);
                check_reference(stage, &self.left)?;
                let gain = db(project(&self.left, MID_HZ)[1].norm() / (self.output_v * peak));
                let rail = if let Some(circuit) = stage.circuit() {
                    circuit.fit_rail_voltage()
                } else {
                    stage.fitted_rail()
                };
                series.push((gain, rail));
            }
        }
        let tail = |samples: &[(f64, Option<f64>)], rail: bool| {
            let samples = &samples[samples.len() - 4..];
            if rail {
                samples
                    .iter()
                    .map(|sample| sample.1)
                    .sum::<Option<f64>>()
                    .map(|sum| sum / samples.len() as f64)
            } else {
                Some(samples.iter().map(|sample| sample.0).sum::<f64>() / samples.len() as f64)
            }
        };
        let baseline = tail(&idle, false).unwrap();
        // The first window also contains the coupling/filter discharge from
        // the level step. Start at the second window for the output metric.
        let disturbed_gain_db = release[1].0 - baseline;
        let output_recovery_ms = (disturbed_gain_db.abs() >= 0.1)
            .then(|| {
                crossing(
                    release.iter().skip(2).map(|row| row.0),
                    release[1].0,
                    baseline,
                    2,
                )
            })
            .flatten();
        let rails = tail(&idle, true)
            .zip(tail(&loud, true))
            .filter(|(a, b)| *a > 0.0 && *b > 0.0);
        let rail_drop_db = rails.map(|(a, b)| db(a / b));
        let active = rails.filter(|(a, b)| db(a / b).abs() >= 0.05);
        Ok(FitRecovery {
            disturbed_gain_db,
            output_recovery_ms,
            rail_drop_db,
            rail_attack_ms: active
                .and_then(|(a, b)| crossing(loud.iter().filter_map(|row| row.1), a, b, 0)),
            rail_recovery_ms: active
                .and_then(|(a, b)| crossing(release.iter().filter_map(|row| row.1), b, a, 0)),
        })
    }
}

fn crossing(samples: impl Iterator<Item = f64>, start: f64, end: f64, skip: usize) -> Option<f64> {
    let mut previous = 0.0;
    let target = 1.0 - (-1.0_f64).exp();
    for (i, value) in samples.enumerate() {
        let progress = (value - start) / (end - start);
        if progress >= target {
            let fraction = (target - previous) / (progress - previous);
            return Some((skip as f64 + i as f64 + fraction) * BURST_WINDOW_MS as f64);
        }
        previous = progress;
    }
    None
}

fn missing_fundamental(hz: u32, level_db: f64) -> String {
    format!("no measurable output at {hz} Hz, {level_db} dBFS")
}

fn settled_bins(a: &[Complex64; MAX_ORDER + 1], b: &[Complex64; MAX_ORDER + 1]) -> bool {
    let fundamental = a[1].norm();
    a[1..]
        .iter()
        .zip(&b[1..])
        .all(|(new, old)| (new - old).norm() <= (0.004 * new.norm()).max(fundamental * 5e-6))
}

fn fit_period(hz: u32) -> usize {
    let fs = FIT_RATE_HZ as usize;
    let (mut a, mut b) = (fs, hz as usize);
    while b != 0 {
        (a, b) = (b, a % b);
    }
    fs / a
}

fn project(samples: &[f64], hz: u32) -> [Complex64; MAX_ORDER + 1] {
    let period = fit_period(hz);
    let mut fold = vec![0.0; period];
    for chunk in samples.chunks_exact(period) {
        for (sum, &value) in fold.iter_mut().zip(chunk) {
            *sum += value;
        }
    }
    let mut bins = [Complex64::default(); MAX_ORDER + 1];
    for (i, &x) in fold.iter().enumerate() {
        let step = Complex64::from_polar(1.0, -TAU * f64::from(hz) * i as f64 / FIT_RATE_HZ);
        let mut basis = step;
        for bin in &mut bins[1..] {
            *bin += x * basis;
            basis *= step;
        }
    }
    bins.map(|bin| bin * (2.0 / samples.len() as f64))
}
