//! Class AB solid-state amplifier with global feedback and a split supply.

use super::check;
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub enum FeedbackFrontEnd {
    #[default]
    Reference,
    Vintage,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct FeedbackAmpSupply {
    // RMS voltage of each half of the center-tapped transformer secondary.
    pub secondary_rms_v: f64,
    pub mains_hz: f64,
    // Effective winding resistance per rail.
    pub winding_ohm: f64,
    // The capacitance of each of the two reservoirs.
    pub reservoir_mf: f64,
    // Forward drop and series resistance of one conducting bridge arm.
    pub diode_v: f64,
    pub diode_ohm: f64,
}

impl FeedbackAmpSupply {
    fn validate(self) -> Result<(), String> {
        for (name, value, min, max) in [
            ("secondary_rms_v", self.secondary_rms_v, 8.0, 40.0),
            ("mains_hz", self.mains_hz, 40.0, 70.0),
            ("winding_ohm", self.winding_ohm, 0.02, 5.0),
            ("reservoir_mf", self.reservoir_mf, 1.0, 100.0),
            ("diode_v", self.diode_v, 0.2, 1.5),
            ("diode_ohm", self.diode_ohm, 0.001, 0.5),
        ] {
            check(&format!("supply.{name}"), value, min, max)?;
        }
        Ok(())
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct FeedbackAmpCircuit {
    #[serde(default)]
    pub front_end: FeedbackFrontEnd,
    pub input_cap_uf: f64,
    pub input_bias_ohm: f64,
    pub input_emitter_ohm: f64,
    pub tail_ma: f64,
    pub vas_ma: f64,
    pub miller_pf: f64,
    pub bias_trim_ohm: f64,
    pub emitter_ohm: f64,
    pub driver_base_ohm: f64,
    pub driver_bridge_ohm: f64,
    pub driver_speedup_uf: f64,
    pub bias_top_ohm: f64,
    pub bias_bottom_ohm: f64,
    pub bias_compensation_ohm: f64,
    pub bias_bypass_uf: f64,
    pub feedback_ohm: f64,
    pub feedback_ground_ohm: f64,
    pub feedback_cap_uf: f64,
    pub zobel_ohm: f64,
    pub zobel_nf: f64,
    pub output_coil_uh: f64,
    pub coil_damping_ohm: f64,
    pub supply: FeedbackAmpSupply,
}

pub const SS_FEEDBACK_REFERENCE: FeedbackAmpCircuit = FeedbackAmpCircuit {
    front_end: FeedbackFrontEnd::Reference,
    input_cap_uf: 10.0,
    input_bias_ohm: 10_000.0,
    input_emitter_ohm: 100.0,
    tail_ma: 4.0,
    vas_ma: 6.0,
    miller_pf: 100.0,
    bias_trim_ohm: 121.0,
    emitter_ohm: 0.22,
    driver_base_ohm: 100.0,
    driver_bridge_ohm: 220.0,
    driver_speedup_uf: 1.0,
    bias_top_ohm: 1000.0,
    bias_bottom_ohm: 220.0,
    bias_compensation_ohm: 16.0,
    bias_bypass_uf: 47.0,
    feedback_ohm: 10_000.0,
    feedback_ground_ohm: 560.0,
    feedback_cap_uf: 220.0,
    zobel_ohm: 10.0,
    zobel_nf: 100.0,
    output_coil_uh: 0.7,
    coil_damping_ohm: 10.0,
    supply: FeedbackAmpSupply {
        secondary_rms_v: 27.0,
        mains_hz: 50.0,
        winding_ohm: 0.12,
        reservoir_mf: 15.0,
        diode_v: 0.8,
        diode_ohm: 0.03,
    },
};

pub const SS_FEEDBACK_VINTAGE: FeedbackAmpCircuit = FeedbackAmpCircuit {
    front_end: FeedbackFrontEnd::Vintage,
    ..SS_FEEDBACK_REFERENCE
};

impl FeedbackAmpCircuit {
    pub fn validate(&self) -> Result<(), String> {
        for (name, value, min, max) in [
            ("input_cap_uf", self.input_cap_uf, 0.1, 100.0),
            ("input_bias_ohm", self.input_bias_ohm, 1e3, 100e3),
            ("input_emitter_ohm", self.input_emitter_ohm, 10.0, 1e3),
            ("tail_ma", self.tail_ma, 1.0, 10.0),
            ("vas_ma", self.vas_ma, 2.0, 15.0),
            ("miller_pf", self.miller_pf, 50.0, 1000.0),
            ("bias_trim_ohm", self.bias_trim_ohm, 35.0, 600.0),
            ("emitter_ohm", self.emitter_ohm, 0.1, 1.0),
            ("driver_base_ohm", self.driver_base_ohm, 47.0, 330.0),
            ("driver_bridge_ohm", self.driver_bridge_ohm, 100.0, 470.0),
            ("driver_speedup_uf", self.driver_speedup_uf, 0.1, 4.7),
            ("bias_top_ohm", self.bias_top_ohm, 680.0, 1500.0),
            ("bias_bottom_ohm", self.bias_bottom_ohm, 180.0, 330.0),
            (
                "bias_compensation_ohm",
                self.bias_compensation_ohm,
                5.0,
                22.0,
            ),
            ("bias_bypass_uf", self.bias_bypass_uf, 10.0, 100.0),
            ("feedback_ohm", self.feedback_ohm, 5e3, 50e3),
            ("feedback_ground_ohm", self.feedback_ground_ohm, 220.0, 2e3),
            ("feedback_cap_uf", self.feedback_cap_uf, 10.0, 1000.0),
            ("zobel_ohm", self.zobel_ohm, 2.0, 50.0),
            ("zobel_nf", self.zobel_nf, 10.0, 1000.0),
            ("output_coil_uh", self.output_coil_uh, 0.1, 3.0),
            ("coil_damping_ohm", self.coil_damping_ohm, 2.0, 50.0),
        ] {
            check(name, value, min, max)?;
        }
        self.supply.validate()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::circuit::{CircuitModel, circuit_presets};

    #[test]
    fn legacy_settings_and_stock_front_ends() {
        let mut legacy = serde_json::to_value(SS_FEEDBACK_REFERENCE).unwrap();
        legacy.as_object_mut().unwrap().remove("front_end");
        assert_eq!(
            serde_json::from_value::<FeedbackAmpCircuit>(legacy).unwrap(),
            SS_FEEDBACK_REFERENCE
        );
        for (id, expected) in [
            ("ss_feedback_reference", SS_FEEDBACK_REFERENCE),
            ("ss_feedback_vintage", SS_FEEDBACK_VINTAGE),
        ] {
            let preset = circuit_presets().iter().find(|p| p.id == id).unwrap();
            assert_eq!(preset.circuit.model, CircuitModel::SsFeedback(expected));
        }
    }
}
