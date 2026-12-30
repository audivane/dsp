//! The two modal passes use the same poles and distinct histories. The
//! exporter folds conjugate-pair multiplicity into each mode's output row.

use crate::{Complex64, FLUSH_BELOW_2_POW_MINUS_100};
use serde::Deserialize;

fn flush(x: f64) -> f64 {
    if x.abs() < FLUSH_BELOW_2_POW_MINUS_100 {
        0.0
    } else {
        x
    }
}

fn smooth(state: &mut f64, x: f64, decay: f64) {
    *state = flush(decay * *state + (1.0 - decay) * x);
}

fn dot<const N: usize>(weights: &[f64], terms: [f64; N]) -> f64 {
    weights.iter().zip(terms).map(|(a, b)| a * b).sum()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawMode {
    gain: [f64; 2],
    feedback: [f64; 2],
    inputs: [[f64; 2]; 3],
    outputs: [[f64; 2]; 5],
}

fn complex([re, im]: [f64; 2]) -> Complex64 {
    Complex64::new(re, im)
}

struct Mode {
    gain: Complex64,
    feedback: Complex64,
    inputs: [Complex64; 3],
    outputs: [Complex64; 5],
}

impl Mode {
    fn step(&self, state: &mut Complex64, drive: Complex64) -> Complex64 {
        // scipy.signal.lfilter([gain,gain], [1,-feedback], drive).
        let input = self.gain * drive;
        let z = input + *state;
        let next = input + self.feedback * z;
        *state = Complex64::new(flush(next.re), flush(next.im));
        z
    }
}

pub(super) struct Model {
    woofer: Vec<f64>,
    tweeter: [f64; 7],
    modes: Vec<Mode>,
    feed: [f64; 3],
    bass: f64,
    fast: f64,
    slow: f64,
    thermal: f64,
}

#[derive(Default)]
pub(super) struct State {
    bass: f64,
    fast: f64,
    slow: f64,
    power: f64,
    thermal: f64,
    nominal: [Complex64; 5],
    correction: [Complex64; 5],
}

impl State {
    pub(super) fn stop_excitation(&mut self) {
        self.bass = 0.0;
        self.fast = 0.0;
        self.slow = 0.0;
    }
}

impl Model {
    pub(super) fn new(
        woofer: Vec<f64>,
        tweeter: Option<[f64; 7]>,
        raw: Vec<RawMode>,
        feed: [f64; 3],
    ) -> Result<Self, &'static str> {
        let order = match woofer.len() {
            19 => 3, // sealed
            20 => 5, // vented
            _ => return Err("invalid woofer weight count"),
        };
        let mut modes = Vec::new();
        let mut count = 0;
        for mode in raw {
            let feedback = complex(mode.feedback);
            if feedback.im < 0.0 || feedback.norm_sqr() >= 1.0 {
                return Err("expected stable, nonnegative-frequency modes");
            }
            count += if feedback.im == 0.0 { 1 } else { 2 };
            if count > order {
                return Err("too many modes");
            }
            modes.push(Mode {
                gain: complex(mode.gain),
                feedback,
                inputs: mode.inputs.map(complex),
                outputs: mode.outputs.map(complex),
            });
        }
        if count != order {
            return Err("wrong modal order");
        }
        let decay = |seconds: f64| (-1.0 / (48000.0 * seconds)).exp();
        Ok(Self {
            woofer,
            tweeter: tweeter.unwrap_or_default(),
            modes,
            feed,
            bass: decay(1.0 / (std::f64::consts::TAU * 100.0)),
            fast: decay(0.005),
            slow: decay(0.08),
            thermal: decay(4.0),
        })
    }

    pub(super) fn excite(&self, s: &mut State, x: f64) -> (f64, f64) {
        // Both radiators see the strictly prior history for this sample.
        let b = s.bass;
        let terms = [
            x * x,
            x * x * x,
            x * b,
            x * b * b,
            b * b,
            x * s.fast,
            x * s.slow,
        ];
        smooth(&mut s.bass, x, self.bass);
        smooth(&mut s.fast, x * x, self.fast);
        smooth(&mut s.slow, x * x, self.slow);
        (
            x + dot(&self.woofer[..7], terms),
            x + dot(&self.tweeter, terms),
        )
    }

    pub(super) fn residual(&self, s: &mut State, volts: f64) -> f64 {
        let mut motion = [0.0; 4];
        for (mode, state) in self.modes.iter().zip(&mut s.nominal) {
            let z = mode.step(state, mode.inputs[0] * volts);
            for (y, &weight) in motion.iter_mut().zip(&mode.outputs) {
                *y += (weight * z).re;
            }
        }
        let [i, x, v, u] = motion;
        let z = x / 0.004;
        let odd = z / (1.0 + z * z);
        let even = z * z / (1.0 + z * z);
        let w = &self.woofer[7..];
        let voltage = dot(
            &w[..6],
            [
                i * odd,
                i * even,
                v * odd,
                v * even,
                i * s.power,
                i * s.thermal,
            ],
        );
        let force = dot(
            &w[6..12],
            [x * odd, x * even, i * odd, i * even, i * i, i * i * even],
        );
        let port = if let Some(&weight) = w.get(12) {
            let flow = u / (std::f64::consts::PI * 0.0275 * 0.0275 * 8.0);
            weight * (u * flow * flow / (1.0 + flow * flow))
        } else {
            0.0
        };
        smooth(&mut s.power, i * i, self.slow);
        smooth(&mut s.thermal, i * i, self.thermal);

        let mut pressure = 0.0;
        for (mode, state) in self.modes.iter().zip(&mut s.correction) {
            let [a, b, c] = mode.inputs;
            let z = mode.step(state, a * voltage + b * force + c * port);
            pressure += (mode.outputs[4] * z).re;
        }
        pressure + dot(&self.feed, [voltage, force, port])
    }
}
