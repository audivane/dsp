use super::{PP_OUTPUT_TRANSFORMER, PP_SILICON_SUPPLY, PpSupply, PpTransformer, check};
use serde::{Deserialize, Serialize};

/// Class-A push-pull triode amp with the reference topology.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct PpTriodeCircuit {
    /// Left power-grid peak at 1 kHz and 0 dBFS by small-signal
    /// extrapolation, V (1..=300).
    pub drive_v: f64,
    /// Right power triode's plate-current strength relative to the left,
    /// dB (-3..=3).
    pub mismatch_db: f64,
    /// Fixed power grid bias from the negative bias supply, V.
    pub bias_v: f64,
    pub supply: PpSupply,
    pub transformer: PpTransformer,
}

impl PpTriodeCircuit {
    pub fn validate(&self) -> Result<(), String> {
        check("drive_v", self.drive_v, 1.0, 300.0)?;
        check("mismatch_db", self.mismatch_db, -3.0, 3.0)?;
        check("bias_v", self.bias_v, -120.0, -20.0)?;
        self.supply.validate()?;
        self.transformer.validate()
    }
}

pub const PP_TRIODE_REFERENCE: PpTriodeCircuit = PpTriodeCircuit {
    drive_v: 45.0,
    mismatch_db: 0.0,
    bias_v: -73.0,
    supply: PpSupply {
        secondary_v_rms: 275.0,
        ..PP_SILICON_SUPPLY
    },
    transformer: PP_OUTPUT_TRANSFORMER,
};
