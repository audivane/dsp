//! The input high-pass of a fitted device, measured from its circuit
//! ([`audivane_protocol::HarmonicsInputHighPass`]).
//!
//! The circuit and the Approximation without an input high-pass each play
//! a coherent multi-sine at [`LEVEL_DB`] (small signal: both are linear
//! there) holding the [`TONES_HZ`] and a midband anchor, at
//! [`MEASURE_RATE_HZ`] on 2 s windows (0.5 Hz bins: 50 and 60 Hz mains and
//! their harmonics fall between the measured bins). Windows repeat until
//! two in a row agree (the circuit's coupling and servo settle). Each
//! response is taken relative to its anchor, and the target of the input
//! high-pass is the circuit's over the Approximation's: what the circuit's
//! coupling removes that the Approximation's output network does not.
//!
//! The corners are fitted on that target's magnitude, in dB, from 1 to
//! 20 Hz (0.5 Hz at a quarter weight), as cascades of one to
//! [`MAX_SECTIONS`] first-order sections: the fewest sections whose worst
//! error from 1 to 20 Hz is within [`MATCH_DB`], else the closest (a
//! section more only where it gains a tenth of a dB). Corners stay within
//! [`FLOOR_HZ`] to 50 Hz: where the Approximation already rolls off as much
//! as the circuit (its output network carries the corner), the input keeps
//! a section at the floor, which blocks DC from the layers within seconds,
//! as the circuit's coupling does, and changes 1 Hz by under 0.01 dB.

use super::{MID_HZ, db};
use crate::harmonics::{Harmonics, wiring::FitWiring};
use crate::{Complex64, Stage, math::db::db_to_lin};
use audivane_protocol::{HarmonicsApproximation, HarmonicsInputHighPass};
use realfft::RealFftPlanner;
use std::f64::consts::{PI, TAU};

/// The rate both models are measured at, Hz.
pub const MEASURE_RATE_HZ: f64 = 48_000.0;
/// The measured tones, Hz.
pub const TONES_HZ: [f64; 11] = [0.5, 1.0, 1.5, 2.0, 3.0, 4.0, 5.0, 7.0, 10.0, 14.0, 20.0];
/// The multi-sine's peak at the input jack, dB re its nominal peak.
const LEVEL_DB: f64 = -40.0;
const BIN_HZ: f64 = 0.5;
const FRAMES: usize = (MEASURE_RATE_HZ / BIN_HZ) as usize;
/// The anchor, Hz: midband and between the mains harmonics.
const ANCHOR_HZ: f64 = MID_HZ as f64 + BIN_HZ;
/// Most windows before a model counts as unsettled.
const MAX_WINDOWS: usize = 24;
/// The lowest corner, Hz.
pub const FLOOR_HZ: f64 = audivane_protocol::HARMONICS_INPUT_HIGH_PASS_FLOOR_HZ;
const CEILING_HZ: f64 = 50.0;
pub const MAX_SECTIONS: usize = 3;
/// A cascade that matches from 1 to 20 Hz within this is kept, dB.
pub const MATCH_DB: f64 = 0.3;
/// The floor of the target, dB (deep circuit roll-offs at 0.5 Hz).
const TARGET_FLOOR_DB: f64 = -60.0;

/// One measured tone: the circuit's and the Approximation's gain relative
/// to the anchor, dB, before and after the fitted input high-pass.
#[derive(Clone, Copy, Debug)]
pub struct SubsonicTone {
    pub hz: f64,
    pub circuit_db: f64,
    pub approximation_db: f64,
    pub fitted_db: f64,
    pub circuit_deg: f64,
    pub fitted_deg: f64,
}

/// The measured input high-pass of one device and what it matches.
#[derive(Clone, Debug)]
pub struct InputHighPassFit {
    pub high_pass: HarmonicsInputHighPass,
    pub tones: Vec<SubsonicTone>,
    /// Worst magnitude error from 1 to 20 Hz after the fit, dB.
    pub error_db: f64,
}

struct Probe {
    bins: Vec<usize>,
    signal: Vec<f64>,
    input: Vec<Complex64>,
    fft: std::sync::Arc<dyn realfft::RealToComplex<f64>>,
}

impl Probe {
    fn new() -> Self {
        let bins: Vec<usize> = TONES_HZ
            .iter()
            .chain([&ANCHOR_HZ])
            .map(|&hz| (hz / BIN_HZ).round() as usize)
            .collect();
        let n = bins.len();
        let mut spectrum = vec![Complex64::default(); FRAMES / 2 + 1];
        for (i, &bin) in bins.iter().enumerate() {
            // Schroeder phases keep the crest factor low.
            spectrum[bin] = Complex64::from_polar(1.0, -PI * (i * i) as f64 / n as f64);
        }
        let mut planner = RealFftPlanner::new();
        let mut signal = vec![0.0; FRAMES];
        planner
            .plan_fft_inverse(FRAMES)
            .process(&mut spectrum, &mut signal)
            .expect("fixed FFT dimensions");
        let scale = db_to_lin(LEVEL_DB) / signal.iter().fold(0.0f64, |m, x| m.max(x.abs()));
        signal.iter_mut().for_each(|x| *x *= scale);
        let fft = planner.plan_fft_forward(FRAMES);
        let mut input = fft.make_output_vec();
        fft.process(&mut signal.clone(), &mut input)
            .expect("fixed FFT dimensions");
        Self {
            bins,
            signal,
            input,
            fft,
        }
    }

    /// The response of `stage` at the bins relative to its input jack,
    /// the anchor last (`None`: it did not settle or went silent).
    fn measure(
        &self,
        stage: &mut Harmonics,
        wiring: &FitWiring<'_>,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Option<Vec<Complex64>>, String> {
        let input_v = wiring.device.inputs[0].nominal_peak_v;
        let stereo = wiring.channels() > 1 && stage.shares_channel_state();
        stage.reset();
        let fade = (0.25 * MEASURE_RATE_HZ) as usize;
        let mut left = vec![0.0; FRAMES];
        let mut right = vec![0.0; FRAMES];
        let mut spectrum = self.fft.make_output_vec();
        let mut scratch = self.fft.make_scratch_vec();
        let delay = TAU * stage.latency_frames() as f64 / FRAMES as f64;
        let mut previous: Option<Vec<Complex64>> = None;
        for window in 0..MAX_WINDOWS {
            for (i, (l, &x)) in left.iter_mut().zip(&self.signal).enumerate() {
                let ramp = if window == 0 && i < fade {
                    0.5 * (1.0 - (PI * i as f64 / fade as f64).cos())
                } else {
                    1.0
                };
                *l = x * input_v * ramp;
            }
            for block in (0..FRAMES).step_by(8192) {
                if cancelled() {
                    return Err("Circuit fit cancelled.".into());
                }
                let end = (block + 8192).min(FRAMES);
                if stereo {
                    right[block..end].copy_from_slice(&left[block..end]);
                    stage.process(&mut [&mut left[block..end], &mut right[block..end]]);
                } else {
                    stage.process(&mut [&mut left[block..end]]);
                }
                super::measure::check_reference(stage, &left[block..end])?;
            }
            if window == 0 {
                continue;
            }
            self.fft
                .process_with_scratch(&mut left, &mut spectrum, &mut scratch)
                .expect("fixed FFT dimensions");
            let bins: Vec<Complex64> = self
                .bins
                .iter()
                .map(|&bin| {
                    spectrum[bin] / (self.input[bin] * input_v)
                        * Complex64::from_polar(1.0, delay * bin as f64)
                })
                .collect();
            let mid = bins.last().unwrap().norm();
            if !(mid.is_finite() && mid > 1e-12) || bins.iter().any(|b| !b.norm().is_finite()) {
                return Ok(None);
            }
            if previous.as_ref().is_some_and(|previous| {
                bins.iter()
                    .zip(previous)
                    .all(|(a, b)| (a - b).norm() <= 0.002 * a.norm().max(1e-3 * mid))
            }) {
                return Ok(Some(bins));
            }
            previous = Some(bins);
        }
        Ok(None)
    }
}

/// The input high-pass of `fit` measured from the circuit of `wiring`'s
/// device (module docs). Off the audio thread: seconds of rendering.
pub(super) fn measure(
    wiring: &FitWiring<'_>,
    fit: &HarmonicsApproximation,
    cancelled: &dyn Fn() -> bool,
) -> Result<InputHighPassFit, String> {
    let probe = Probe::new();
    let mut circuit = wiring
        .reference(None, MEASURE_RATE_HZ)
        .map_err(|e| e.to_string())?;
    let circuit = probe
        .measure(&mut circuit, wiring, cancelled)?
        .ok_or("the circuit's sub-sonic response did not settle")?;
    let open = HarmonicsApproximation {
        input_high_pass: None,
        ..fit.clone()
    };
    let mut approximation = wiring
        .approximation(&open, MEASURE_RATE_HZ)
        .map_err(|e| e.to_string())?;
    let approximation = probe
        .measure(&mut approximation, wiring, cancelled)?
        .ok_or("the approximation's sub-sonic response did not settle")?;
    let relative = |r: &[Complex64]| {
        let anchor = *r.last().unwrap();
        r[..TONES_HZ.len()]
            .iter()
            .map(|v| v / anchor)
            .collect::<Vec<_>>()
    };
    let (c, a) = (relative(&circuit), relative(&approximation));
    let target: Vec<f64> = c
        .iter()
        .zip(&a)
        .map(|(c, a)| db(c.norm() / a.norm()).clamp(TARGET_FLOOR_DB, 0.0))
        .collect();
    let corners = fit_corners(&target);
    let high_pass = HarmonicsInputHighPass {
        corners_hz: corners.clone(),
    };
    let tones: Vec<SubsonicTone> = TONES_HZ
        .iter()
        .enumerate()
        .map(|(i, &hz)| {
            let h = analog(&corners, hz);
            SubsonicTone {
                hz,
                circuit_db: db(c[i].norm()),
                approximation_db: db(a[i].norm()),
                fitted_db: db((a[i] * h).norm()),
                circuit_deg: c[i].arg().to_degrees(),
                fitted_deg: (a[i] * h).arg().to_degrees(),
            }
        })
        .collect();
    let error_db = tones
        .iter()
        .filter(|t| t.hz >= 1.0)
        .map(|t| (t.fitted_db - t.circuit_db).abs())
        .fold(0.0, f64::max);
    Ok(InputHighPassFit {
        high_pass,
        tones,
        error_db,
    })
}

/// The analog cascade at `hz`.
fn analog(corners: &[f64], hz: f64) -> Complex64 {
    corners
        .iter()
        .map(|&fc| {
            let s = Complex64::new(0.0, hz / fc);
            s / (1.0 + s)
        })
        .product()
}

fn weight(hz: f64) -> f64 {
    if hz >= 1.0 { 1.0 } else { 0.25 }
}

/// Weighted squared dB error and worst error from 1 to 20 Hz of a cascade.
fn cost(corners: &[f64], target: &[f64]) -> (f64, f64) {
    let mut sum = 0.0;
    let mut worst = 0.0f64;
    for (&hz, &t) in TONES_HZ.iter().zip(target) {
        let e = db(analog(corners, hz).norm()).max(TARGET_FLOOR_DB) - t;
        sum += weight(hz) * e * e;
        if hz >= 1.0 {
            worst = worst.max(e.abs());
        }
    }
    (sum, worst)
}

/// The corners for `target` (dB at [`TONES_HZ`]; module docs), ascending.
fn fit_corners(target: &[f64]) -> Vec<f64> {
    let (lo, hi) = (FLOOR_HZ.ln(), CEILING_HZ.ln());
    let mut best: Option<(Vec<f64>, f64)> = None;
    for m in 1..=MAX_SECTIONS {
        // A coarse log grid for the basin, then coordinate steps.
        let grid: Vec<f64> = (0..=24).map(|i| lo + (hi - lo) * i as f64 / 24.0).collect();
        let mut x = vec![grid[0]; m];
        let mut c = cost(&exp(&x), target).0;
        for trial in ordered_tuples(&grid, m) {
            let tc = cost(&exp(&trial), target).0;
            if tc < c {
                (x, c) = (trial, tc);
            }
        }
        let mut step = (hi - lo) / 24.0;
        while step > 1e-4 {
            let mut improved = false;
            for i in 0..m {
                for sign in [-1.0, 1.0] {
                    let mut trial = x.clone();
                    trial[i] = (trial[i] + sign * step).clamp(lo, hi);
                    let tc = cost(&exp(&trial), target).0;
                    if tc < c {
                        (x, c, improved) = (trial, tc, true);
                    }
                }
            }
            if !improved {
                step *= 0.5;
            }
        }
        let mut corners = exp(&x);
        corners.sort_by(f64::total_cmp);
        // Round to what a config shows (four significant digits), never
        // below the floor.
        for v in &mut corners {
            let digits = 10f64.powi(3 - v.log10().floor() as i32);
            *v = ((*v * digits).round() / digits).clamp(FLOOR_HZ, CEILING_HZ);
        }
        let worst = cost(&corners, target).1;
        match &best {
            Some((_, w)) if worst >= w - 0.1 => {}
            _ => best = Some((corners, worst)),
        }
        if best.as_ref().is_some_and(|(_, w)| *w <= MATCH_DB) {
            break;
        }
    }
    best.map(|(c, _)| c).unwrap_or_default()
}

/// Every non-decreasing `m`-tuple of `grid`.
fn ordered_tuples(grid: &[f64], m: usize) -> Vec<Vec<f64>> {
    if m == 0 {
        return vec![Vec::new()];
    }
    let mut out = Vec::new();
    for (i, &first) in grid.iter().enumerate() {
        for mut rest in ordered_tuples(&grid[i..], m - 1) {
            rest.insert(0, first);
            out.push(rest);
        }
    }
    out
}

fn exp(x: &[f64]) -> Vec<f64> {
    x.iter().map(|v| v.exp()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target_of(corners: &[f64]) -> Vec<f64> {
        TONES_HZ
            .iter()
            .map(|&hz| db(analog(corners, hz).norm()).max(TARGET_FLOOR_DB))
            .collect()
    }

    #[test]
    fn known_cascades_are_recovered() {
        for corners in [vec![1.7], vec![0.8, 3.0], vec![1.0, 2.0, 4.0]] {
            let got = fit_corners(&target_of(&corners));
            let worst = cost(&got, &target_of(&corners)).1;
            assert!(worst <= MATCH_DB, "{corners:?}: {got:?} misses by {worst}");
            assert!(got.len() <= corners.len(), "{corners:?}: {got:?}");
        }
        // Nothing to remove: one section at the floor.
        assert_eq!(fit_corners(&[0.0; TONES_HZ.len()]), vec![FLOOR_HZ]);
    }
}
