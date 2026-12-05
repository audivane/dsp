//! Band-limited signed H3 residual for the push-pull pentode systems.
//!
//! The fit uses the complex difference from the connected amplifier at
//! steady B+ across both loads, including nominal voltage. The analytic
//! input isolates the positive-frequency cubic arm. Its energy and the
//! smoothed plate drop interpolate the complex tap coefficients. Keeping
//! the residual ungated preserves the sign where the crossover changes.
//! The tap phase includes the retained layer delay and the loaded output
//! transfer following this stage.
use crate::Complex64;
use audivane_protocol::output_stage::OutputStage;
use audivane_protocol::{ChebyshevLayer, HarmonicsLayer, LoadRef};
use std::f64::consts::PI;
use std::sync::OnceLock;

const ENERGY: usize = 4;
const RAIL: usize = 4;
const TAPS: usize = 6;
const MAX_ENERGY: f64 = 1.0824047302187848;
const SOFT_KNEE: f64 = 1.04;
const RAIL_DROP: f64 = 0.2056717652757185;
type Coefficients = [[[[f64; 2]; RAIL]; ENERGY]; TAPS];

macro_rules! fit_at {
    ($name:ident, $file:literal) => {
        mod $name {
            use super::Coefficients;
            include!($file);
        }
    };
}
fit_at!(at_44100, "harmonics_load_pentode/coeff_44100.rs");
fit_at!(at_48000, "harmonics_load_pentode/coeff_48000.rs");

#[derive(Clone, Copy, Debug)]
pub(crate) struct PentodeFit {
    real: &'static [f64],
    imag: &'static [f64],
    offsets: [usize; TAPS],
    delay: usize,
    coeff: &'static Coefficients,
    smooth: f64,
    highpass: [f64; 2],
}

impl PentodeFit {
    pub(super) fn for_layer(
        layer: &ChebyshevLayer,
        stage: &OutputStage,
        rate: f64,
    ) -> Option<Self> {
        if layer.preset.as_deref() != Some("pp_pentode_feedback") {
            return None;
        }
        // The residual was measured against these two sets of curve and
        // network parameters. User-edited curves keep their own response.
        static REFERENCES: OnceLock<Vec<(HarmonicsLayer, OutputStage)>> = OnceLock::new();
        let references = REFERENCES.get_or_init(|| {
            serde_json::from_str(include_str!("harmonics_load_pentode/reference_curves.json"))
                .expect("pentode residual reference curves parse")
        });
        let matches = references.iter().any(|(curve, network)| {
            matches!(curve, HarmonicsLayer::Chebyshev(l) if l == layer)
                && network.source_ohm == stage.source_ohm
                && network.nominal_ohm == stage.nominal_ohm
                && network.low_hz == stage.low_hz
                && network.feedback == stage.feedback
                && network.high == stage.high
        });
        if !matches {
            return None;
        }
        let speaker = match stage.load_ref() {
            LoadRef::Archetype { id } if id == audivane_protocol::output_stage::DEFAULT_LOAD => {
                true
            }
            LoadRef::Curve(c)
                if c.points
                    .iter()
                    .all(|p| p.ohm == 8.0 && p.deg.unwrap_or(0.0) == 0.0) =>
            {
                false
            }
            _ => return None,
        };
        if rate == 44_100.0 || rate == 48_000.0 {
            Self::new(rate as usize, speaker)
        } else {
            None
        }
    }

    fn new(rate: usize, speaker: bool) -> Option<Self> {
        let k = (PI * 200.0 / rate as f64).tan();
        let highpass = [1.0 / (1.0 + k), (1.0 - k) / (1.0 + k)];
        macro_rules! select {
            ($module:ident) => {
                Self {
                    real: &$module::PRE_RE,
                    imag: &$module::PRE_IM,
                    offsets: $module::TAPS,
                    delay: $module::DELAY,
                    coeff: if speaker {
                        &$module::SPEAKER
                    } else {
                        &$module::RESISTOR
                    },
                    smooth: -(-1.0 / (0.047 * rate as f64)).exp_m1(),
                    highpass,
                }
            };
        }
        match rate {
            44_100 => Some(select!(at_44100)),
            48_000 => Some(select!(at_48000)),
            _ => None,
        }
    }

    fn delay(&self) -> usize {
        self.real.len() - 1 + self.delay
    }

    /// Bernstein coefficients enclose the tap as a convex combination.
    pub(crate) fn bound(&self) -> f64 {
        let per_tap: f64 = self
            .coeff
            .iter()
            .map(|tap| {
                tap.iter()
                    .flatten()
                    .map(|&[re, im]| re.hypot(im))
                    .fold(0.0, f64::max)
            })
            .sum();
        per_tap * MAX_ENERGY.powf(1.5) * (1.0 + 1e-12)
    }
}

#[derive(Clone, Debug)]
struct Ring<T> {
    data: Vec<T>,
    pos: usize,
}

impl<T: Copy + Default> Ring<T> {
    fn new(len: usize) -> Self {
        Self {
            data: vec![T::default(); len * 2],
            pos: 0,
        }
    }

    #[inline]
    fn push(&mut self, sample: T) -> &[T] {
        let len = self.data.len() / 2;
        self.data[self.pos] = sample;
        self.data[self.pos + len] = sample;
        self.pos += 1;
        if self.pos == len {
            self.pos = 0;
        }
        &self.data[self.pos..self.pos + len]
    }
}

#[derive(Clone, Debug)]
pub(crate) struct PentodeState {
    x: Ring<f64>,
    basis: Ring<[Complex64; ENERGY]>,
    coeff: [[[f64; 2]; ENERGY]; TAPS],
    rail: f64,
    update_in: usize,
    alignment: usize,
    highpass_state: f64,
}

#[inline]
fn cubic_weights(x: f64) -> [f64; 4] {
    let y = 1.0 - x;
    [y * y * y, 3.0 * x * y * y, 3.0 * x * x * y, x * x * x]
}

impl PentodeState {
    pub(crate) fn new(fit: &PentodeFit, latency: usize) -> Self {
        let alignment = latency - fit.delay();
        Self {
            x: Ring::new(2 * fit.real.len() - 1),
            basis: Ring::new(1 + alignment + fit.offsets[TAPS - 1]),
            coeff: Default::default(),
            rail: 0.0,
            update_in: 0,
            alignment,
            highpass_state: 0.0,
        }
    }

    pub(crate) fn reset(&mut self) {
        self.x.data.fill(0.0);
        self.x.pos = 0;
        self.basis.data.fill(Default::default());
        self.basis.pos = 0;
        self.rail = 0.0;
        self.update_in = 0;
        self.highpass_state = 0.0;
    }

    pub(crate) fn presettle(&mut self, plate: f64) {
        self.rail = normalized_drop(plate);
        self.update_in = 0;
    }

    #[inline]
    pub(crate) fn step(&mut self, fit: &PentodeFit, sample: f64, plate: f64) -> f64 {
        let target = normalized_drop(plate);
        self.rail += fit.smooth * (target - self.rail);
        if self.update_in == 0 {
            let w = cubic_weights(self.rail);
            for (tap, fitted) in self.coeff.iter_mut().zip(fit.coeff) {
                for (energy, coeff) in tap.iter_mut().zip(fitted) {
                    *energy =
                        std::array::from_fn(|q| w.iter().zip(coeff).map(|(w, c)| w * c[q]).sum());
                }
            }
            self.update_in = 32;
        }
        self.update_in -= 1;

        // The core is already past input sanitizing and the series limit.
        // A high-pass limits extrapolation below the fitted midband.
        let [gain, pole] = fit.highpass;
        let y = gain * sample + self.highpass_state;
        self.highpass_state = pole * y - gain * sample;
        let x = self.x.push(y);
        let center = fit.real.len() - 1;
        let mut re = [0.0; 4];
        let mut im = [0.0; 4];
        for i in 1..=center {
            let older = x[center - i];
            let newer = x[center + i];
            re[i % 4] += (older + newer) * fit.real[i];
            im[i % 4] += (older - newer) * fit.imag[i];
        }
        let mut z = Complex64::new(
            re.iter().sum::<f64>() + fit.real[0] * x[center],
            im.iter().sum(),
        );
        let power = z.norm_sqr();
        if !power.is_finite() {
            z = Complex64::default();
        } else if power > SOFT_KNEE {
            z /= ((power - SOFT_KNEE) / 0.3).hypot(1.0).sqrt();
        }
        let energy = (z.norm_sqr() / MAX_ENERGY).min(1.0);
        let z3 = z * z * z;
        let values = self.basis.push(cubic_weights(energy).map(|w| z3 * w));
        let mut out = 0.0;
        for (&offset, tap) in fit.offsets.iter().zip(&self.coeff) {
            for (z, &[re, im]) in values[values.len() - 1 - self.alignment - offset]
                .iter()
                .zip(tap)
            {
                out += re * z.re - im * z.im;
            }
        }
        out
    }
}

#[inline]
fn normalized_drop(plate: f64) -> f64 {
    ((1.0 - plate) / RAIL_DROP).clamp(0.0, 1.0)
}

#[cfg(test)]
#[path = "harmonics_load_pentode/tests.rs"]
mod tests;
