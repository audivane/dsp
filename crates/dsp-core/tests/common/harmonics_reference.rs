//! Frozen fitted curves and circuit operating points used by the offline
//! studies. The device catalog has since changed its models and references.

#![allow(
    dead_code,
    reason = "shared frozen references; each study uses part of them"
)]

use audivane_dsp_core::harmonics::{HarmonicsAnalysisConfig, VolumePosition};
use audivane_protocol::{CircuitModel, CircuitSolverRate, HarmonicsLayer};
use serde_json::Value;
use std::sync::OnceLock;

fn reference(id: &str) -> &'static Value {
    static REFERENCES: OnceLock<Value> = OnceLock::new();
    let rows = REFERENCES.get_or_init(|| {
        serde_json::from_str(include_str!("../fixtures/harmonics_reference_fits.json"))
            .expect("Harmonics reference fits parse")
    });
    rows.get(id)
        .unwrap_or_else(|| panic!("unknown reference fit {id:?}"))
}

pub fn fitted_system(id: &str) -> HarmonicsAnalysisConfig {
    let row = reference(id);
    HarmonicsAnalysisConfig {
        enabled: true,
        layers: serde_json::from_value(row["layers"].clone()).expect("fitted layers"),
        dc_block: true,
        system: Some(id.into()),
        output_stage: serde_json::from_value(row["output_stage"].clone()).expect("output network"),
        drive_follows_volume: None,
        volume_position: row["volume_position"]["first_following"].as_u64().map(
            |first_following| VolumePosition {
                first_following: first_following as u32,
            },
        ),
    }
}

pub fn reference_model(id: &str) -> CircuitModel {
    serde_json::from_value(reference(id)["model"].clone()).expect("reference circuit model")
}

pub fn solver_rate(id: &str) -> CircuitSolverRate {
    serde_json::from_value::<Option<_>>(reference(id)["solver_rate"].clone())
        .expect("reference solver tier")
        .unwrap_or_default()
}

pub fn preamp_power_curves() -> Vec<HarmonicsLayer> {
    serde_json::from_value(reference("tube_pre_ss_power")["power_curves"].clone())
        .expect("reference power curves")
}
