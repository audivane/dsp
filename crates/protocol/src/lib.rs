//! Types shared by the engine, the CLI and the UI.
//!
//! Everything here is plain data with serde derives. JSON field names are
//! snake_case and enums are tagged with lowercase names, so the UI can
//! produce them by hand.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

pub mod circuit;
mod codec;
pub use codec::{CodecConfig, LiveCodec};
pub mod design;
pub mod flux_link;
pub mod impedance_text;
pub mod ipc;
pub mod output_stage;
pub mod ratio;

pub use circuit::{
    CathodeFollower, CircuitModel, CircuitPreset, CircuitSolverRate, CustomCircuitExpert, LineLoad,
    LineStageCircuit, PpPentodeCircuit, PpPentodeRectifier, PpTriodeCircuit, SeTriodeCircuit,
    circuit_preset, circuit_presets,
};
pub use design::{FilterDesign, RECOMMENDED_PRESET, StoredDesign};
pub use flux_link::{
    CoreMaterial, FLUX_FULL_POWER_H3_DB, FLUX_H3_DB_PER_DB, FLUX_MAX_HEADROOM_DB,
    FLUX_MAX_POWER_RATIO, FLUX_MIN_HEADROOM_DB, FLUX_MIN_POWER_RATIO, FLUX_PUSH_PULL_POWER_RATIO,
    FLUX_SINGLE_ENDED_POWER_RATIO, FluxOutputLink, TRANSFORMER_MAX_DC_BIAS, TRANSFORMER_MAX_GAP,
    TRANSFORMER_MAX_HYSTERESIS, TransformerCore,
};
pub use impedance_text::{IMPEDANCE_IMPORT_MAX_POINTS, ParsedImpedance, parse_impedance_text};
pub use ipc::CustomMachineCheck;
pub use output_stage::{
    ImpedanceCurve, ImpedancePoint, LoadKind, LoadPreset, LoadRef, OutputFeedback, OutputResonance,
    OutputStage, OutputStagePreset,
};
pub use ratio::{MAX_RATIO_TERM, RateRatio};

mod chain;
mod crossfeed;
mod eq;
mod harmonics;
mod output;
mod pitch;
mod rates;
mod upsampling;

pub use chain::*;
pub use crossfeed::*;
pub use eq::*;
pub use harmonics::*;
pub use output::*;
pub use pitch::*;
pub use rates::*;
pub use upsampling::*;

fn yes() -> bool {
    true
}
