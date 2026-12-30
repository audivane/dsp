//! Causal equivalent of the two resample_poly calls in Speaker Lab.
//! Phase zero of the decimator is synchronous with each source sample.
//! Keep all phases in the electrical solver, including the two skirts.
use crate::math::window::{kaiser, kaiser_beta_for_attenuation};
use std::f64::consts::PI;

const SKIRT: usize = 39;
pub(super) const DELAY: usize = 2 * SKIRT;
type Frame = [f64; 2];
pub(super) type Pressure = [f64; 4]; // woofer L/R, tweeter L/R

// Mirrored histories keep the dot products contiguous at wraparound.
struct History<const N: usize> {
    data: Vec<[f64; N]>,
    pos: usize,
}

impl<const N: usize> History<N> {
    fn new(len: usize) -> Self {
        Self {
            data: vec![[0.; N]; 2 * len],
            pos: 0,
        }
    }

    fn push(&mut self, frame: [f64; N]) {
        let len = self.data.len() / 2;
        self.pos = if self.pos == 0 { len - 1 } else { self.pos - 1 };
        self.data[self.pos] = frame;
        self.data[self.pos + len] = frame;
    }

    fn sum(&self, taps: &[f64]) -> [f64; N] {
        let mut y = [0.; N];
        for (x, &h) in self.data[self.pos..self.pos + taps.len()]
            .iter()
            .zip(taps)
            .rev()
        {
            for (value, d) in y.iter_mut().zip(x) {
                *value += h * d;
            }
        }
        y
    }

    fn reset(&mut self) {
        self.pos = 0;
        self.data.fill([0.; N]);
    }
}

pub(super) struct Resampler {
    input: History<2>,
    output: History<4>,
    phases: Vec<Vec<f64>>,
    taps: Vec<f64>,
}

impl Resampler {
    pub(super) fn new(factor: usize) -> Self {
        let mut taps = kaiser(DELAY * factor + 1, kaiser_beta_for_attenuation(110.));
        for (idx, tap) in taps.iter_mut().enumerate() {
            let x = (idx as f64 - (SKIRT * factor) as f64) / factor as f64;
            if x != 0. {
                *tap *= (PI * x).sin() / (PI * x);
            }
        }
        let dc = taps.iter().sum::<f64>();
        for tap in &mut taps {
            *tap /= dc;
        }
        let phases = (0..factor)
            .map(|p| {
                taps[p..]
                    .iter()
                    .step_by(factor)
                    .map(|h| *h * factor as f64)
                    .collect()
            })
            .collect();
        Self {
            input: History::new(DELAY + 1),
            output: History::new(taps.len()),
            phases,
            taps,
        }
    }

    pub(super) fn step(
        &mut self,
        x: Frame,
        mut solve: impl FnMut(Frame) -> Result<Pressure, String>,
    ) -> Result<Pressure, String> {
        self.input.push(x);
        let mut out = [0.; 4];
        for (phase, coeffs) in self.phases.iter().enumerate() {
            self.output.push(solve(self.input.sum(coeffs))?);
            if phase == 0 {
                out = self.output.sum(&self.taps);
            }
        }
        Ok(out)
    }

    pub(super) fn reset(&mut self) {
        self.input.reset();
        self.output.reset();
    }
}
