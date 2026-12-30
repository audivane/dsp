//! Voltage references at a circuit's input and output jacks.

use super::{Amp, ss_feedback};

/// Convert a calibrated bus to the solver's native units, then back to
/// the physical output reference, retaining the circuit's polarity.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Calibration {
    pub input: f64,
    pub output: f64,
}

impl Default for Calibration {
    fn default() -> Self {
        Self {
            input: 1.0,
            output: 1.0,
        }
    }
}

impl Calibration {
    pub(super) fn new(amp: &Amp, input_ref: Option<f64>, output_ref: Option<f64>) -> Self {
        let (input_v, output_v) = match amp {
            Amp::ConnectedPair(a) => a.jack_calibration(),
            Amp::SeTriode(a) => a.jack_calibration(),
            Amp::PpTriode(a) => a.jack_calibration(),
            Amp::PpPentode(a) => a.jack_calibration(),
            Amp::SsFeedback(_) => (ss_feedback::DRIVE_V, ss_feedback::SPEAKER_V),
            Amp::Mosfet(a) => a.jack_calibration(),
            Amp::LineStage(a) => a.jack_calibration(),
            Amp::Custom(a) => a.jack_calibration(),
        };
        Self {
            input: input_ref.map_or(1.0, |v| v / input_v),
            output: output_v / output_ref.unwrap_or(output_v.abs()),
        }
    }
}
