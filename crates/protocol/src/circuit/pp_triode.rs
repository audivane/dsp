use super::{PP_OUTPUT_TRANSFORMER, PP_SILICON_SUPPLY, PpSupply, PpTransformer, check};
use serde::{Deserialize, Serialize};

/// Driver topology ahead of the fixed-bias power pair.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub enum PpPhaseSplitter {
    #[default]
    LongTail,
    Cathodyne,
}

impl PpPhaseSplitter {
    fn is_long_tail(&self) -> bool {
        *self == Self::LongTail
    }
}

/// Class-A push-pull triode amp.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct PpTriodeCircuit {
    #[serde(default, skip_serializing_if = "PpPhaseSplitter::is_long_tail")]
    #[cfg_attr(feature = "ts", ts(as = "Option<PpPhaseSplitter>", optional))]
    pub phase_splitter: PpPhaseSplitter,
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
    phase_splitter: PpPhaseSplitter::LongTail,
    drive_v: 45.0,
    mismatch_db: 0.0,
    bias_v: -73.0,
    supply: PpSupply {
        secondary_v_rms: 275.0,
        ..PP_SILICON_SUPPLY
    },
    transformer: PP_OUTPUT_TRANSFORMER,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phase_splitter_preserves_legacy_wire_format() {
        let mut value = serde_json::to_value(PP_TRIODE_REFERENCE).unwrap();
        assert!(value.get("phase_splitter").is_none());
        assert_eq!(
            serde_json::from_value::<PpTriodeCircuit>(value.clone()).unwrap(),
            PP_TRIODE_REFERENCE
        );
        value["phase_splitter"] = "long_tail".into();
        assert_eq!(
            serde_json::from_value::<PpTriodeCircuit>(value.clone()).unwrap(),
            PP_TRIODE_REFERENCE
        );
        value["phase_splitter"] = "cathodyne".into();
        let c: PpTriodeCircuit = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(c.phase_splitter, PpPhaseSplitter::Cathodyne);
        assert_eq!(serde_json::to_value(c).unwrap(), value);
    }
}
