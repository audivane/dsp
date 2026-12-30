//! Parts and solver models for Harmonics amplifier devices.
//!
//! The wiring stores each circuit as a [`crate::HarmonicsCircuitModel`]
//! and connects the amplifier's jacks to other devices.

use serde::{Deserialize, Serialize};

mod custom;
mod line_stage;
mod mosfet_follower;
mod pp_pentode;
mod pp_triode;
mod presets;
mod se_input;
mod se_triode;
mod ss_feedback;
mod tube;
mod tube_points;

pub use custom::{
    CUSTOM_CIRCUIT_EXPERT_MAX_NODES, CUSTOM_CIRCUIT_EXPERT_VERSION, CUSTOM_CIRCUIT_MAX_NODES,
    CUSTOM_CIRCUIT_MAX_PARTS, CUSTOM_CIRCUIT_VERSION, CustomBjtModel, CustomBjtPins, CustomCircuit,
    CustomCircuitExpert, CustomCurrentPins, CustomDiodeModel, CustomDiodePins, CustomJfetModel,
    CustomJfetPins, CustomMosfetModel, CustomMosfetPins, CustomOverrides, CustomPart,
    CustomPentodeModel, CustomPentodePins, CustomPort, CustomPorts, CustomPotPins,
    CustomTransformerModel, CustomTransformerPins, CustomTriodeModel, CustomTriodePins,
    CustomTwoPins, CustomVersionError, CustomVoltagePins,
};
pub use line_stage::{
    CathodeFollower, LINE_STAGE_REFERENCE, LineLoad, LineStageCircuit, OTL_REFERENCE,
};
pub use mosfet_follower::{
    FollowerSupply, FollowerTopology, MOSFET_FOLLOWER_REFERENCE, MosfetFollowerCircuit,
    OutputCoupling,
};
pub use pp_pentode::{
    PP_OUTPUT_TRANSFORMER, PP_SILICON_SUPPLY, PP_TUBE_SUPPLY, PpPentodeCircuit, PpPentodeRectifier,
    PpSupply, PpTransformer,
};
pub use pp_triode::{PP_TRIODE_REFERENCE, PpPhaseSplitter, PpTriodeCircuit};
pub use presets::{CircuitPreset, circuit_preset, circuit_presets};
pub use se_input::{SeInputNetwork, TriodeCapacitance};
pub use se_triode::{
    CircuitBias, Coupling, DriverLoad, GridNetwork, SE_TRIODE_CANCEL, SE_TRIODE_REFERENCE,
    SET_PRIMARY_H, SeCathodeNetwork, SeTransformer, SeTriodeCircuit, TriodeStage,
};
pub use ss_feedback::{
    FeedbackAmpCircuit, FeedbackAmpSupply, FeedbackFrontEnd, SS_FEEDBACK_REFERENCE,
    SS_FEEDBACK_VINTAGE,
};
pub use tube::{CircuitSupply, SupplyFilter, SupplyKind, TriodeType};
pub use tube_points::{
    LineTubePoint, SeTubePoint, line_tube_point, se_tube_point, tube_max_plate_v, tube_max_plate_w,
};

/// The requested internal solver rate, independent of the DAC rate.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum CircuitSolverRate {
    /// The existing rate policy, normally 176.4 or 192 kHz.
    #[default]
    Standard,
    /// Fixed 88.2 or 96 kHz.
    Low,
    /// 352.8 or 384 kHz.
    High,
    /// 705.6 or 768 kHz.
    Highest,
    /// Start at Standard and allow the playback governor to adapt.
    Auto,
    /// Run directly at the output rate, with no internal resampling.
    Output,
    /// The governor's applied tier for qualified circuits, never a request.
    #[serde(skip)]
    #[cfg_attr(feature = "ts", ts(skip))]
    Reduced,
}

impl CircuitSolverRate {
    pub(crate) fn omit_from_config(&self) -> bool {
        matches!(self, Self::Standard | Self::Reduced)
    }

    pub fn is_adaptive(self) -> bool {
        matches!(self, Self::Auto | Self::Reduced)
    }

    /// The fixed tiers in rate order (Low first). Auto starts at Standard;
    /// Output has no tier of its own (it follows the DAC rate).
    pub fn fixed_rank(self) -> Option<u8> {
        match self {
            Self::Low | Self::Reduced => Some(0),
            Self::Standard => Some(1),
            Self::High => Some(2),
            Self::Highest => Some(3),
            Self::Auto | Self::Output => None,
        }
    }

    /// The tier's name in the editor.
    pub fn label(self) -> &'static str {
        match self {
            Self::Standard => "Standard",
            Self::Low | Self::Reduced => "Low",
            Self::High => "High",
            Self::Highest => "Highest",
            Self::Auto => "Auto",
            Self::Output => "Match output",
        }
    }
}

/// The circuits a stage can run.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CircuitModel {
    /// Single-ended triode power amp: a driver triode, its coupling into
    /// the power triode's grid, the power triode into a gapped
    /// single-ended output transformer, the supply.
    SeTriode(SeTriodeCircuit),
    /// Class-A push-pull triode pair with a long-tailed phase splitter,
    /// fixed bias, regulated B+ and an ungapped output transformer.
    PpTriode(PpTriodeCircuit),
    /// Class-AB push-pull pentodes with fixed bias, global feedback and
    /// an averaged capacitor-input supply.
    PpPentode(PpPentodeCircuit),
    /// Zero-feedback class A solid-state amp: an inverting JFET front end
    /// into a MOSFET source follower (single-ended with a current sink, or
    /// a complementary pair), direct or capacitor coupled, on a regulated
    /// or transformer supply.
    MosfetFollower(MosfetFollowerCircuit),
    /// Bipolar class AB power amp with global feedback.
    SsFeedback(FeedbackAmpCircuit),
    /// Tube line stage, with or without the direct-coupled cathode
    /// follower of an OTL headphone amp: a common-cathode voltage stage on
    /// its plate and cathode resistors, an output coupling capacitor, and
    /// the load it drives.
    LineStage(LineStageCircuit),
    /// A file-defined amplifier on the nodal solver: an imported deck's
    /// parts, nodes and port bindings. Its jack data is the device's jacks.
    Custom(Box<CustomCircuit>),
}

impl CircuitModel {
    /// The lowest solver tier this circuit may run at: the one rule for
    /// the floor. A fixed tier below it is refused, Auto never adapts below
    /// it, and a saved config asking for less migrates to Auto. The class
    /// AB feedback amp's release solves exceed the per-sample budget at Low.
    /// Raise a circuit's floor to High here if it needs more solver work.
    pub fn min_solver_rate(&self) -> CircuitSolverRate {
        match self {
            Self::SsFeedback(_) | Self::Custom(_) => CircuitSolverRate::Standard,
            _ => CircuitSolverRate::Low,
        }
    }

    /// The circuit's name in messages.
    pub fn label(&self) -> &'static str {
        match self {
            Self::SeTriode(_) => "single-ended triode amp",
            Self::PpTriode(_) => "push-pull triode amp",
            Self::PpPentode(_) => "push-pull pentode amp",
            Self::MosfetFollower(_) => "MOSFET follower amp",
            Self::SsFeedback(_) => "class AB feedback amp",
            Self::LineStage(_) => "tube line stage",
            Self::Custom(_) => "custom circuit",
        }
    }

    pub fn accepts_output_load(&self) -> bool {
        !matches!(self, Self::LineStage(c) if matches!(c.load, LineLoad::Resistor { .. }))
    }

    pub fn validate(&self) -> Result<(), String> {
        match self {
            Self::SeTriode(c) => c.validate(),
            Self::PpTriode(c) => c.validate(),
            Self::PpPentode(c) => c.validate(),
            Self::MosfetFollower(c) => c.validate(),
            Self::SsFeedback(c) => c.validate(),
            Self::LineStage(c) => c.validate(),
            Self::Custom(c) => c.validate(),
        }
    }

    /// The circuit kind's wire id.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::SeTriode(_) => "se_triode",
            Self::PpTriode(_) => "pp_triode",
            Self::PpPentode(_) => "pp_pentode",
            Self::MosfetFollower(_) => "mosfet_follower",
            Self::SsFeedback(_) => "ss_feedback",
            Self::LineStage(_) => "line_stage",
            Self::Custom(_) => "custom",
        }
    }
}

fn check(name: &str, v: f64, lo: f64, hi: f64) -> Result<(), String> {
    if v.is_finite() && (lo..=hi).contains(&v) {
        Ok(())
    } else {
        Err(format!("{name} must be between {lo} and {hi} (got {v})"))
    }
}
