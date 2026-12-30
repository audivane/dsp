use super::check;
use serde::{Deserialize, Serialize};

/// The full-wave, centre-tapped rectifier in a push-pull B+ supply.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum PpPentodeRectifier {
    Silicon,
    Tube,
}

/// A centre-tapped mains transformer and a capacitor-choke-capacitor filter.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct PpSupply {
    pub rectifier: PpPentodeRectifier,
    /// Mains frequency. Omit to retain the supply's response to load and
    /// suppress periodic ripple, using a 60 Hz charging-cycle reference.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub mains_hz: Option<f64>,
    /// Open-circuit secondary RMS voltage per half, V.
    pub secondary_v_rms: f64,
    /// Effective supply resistance per conducting half, including primary
    /// copper referred to the secondary, ohm.
    pub winding_ohm: f64,
    /// First capacitor, at the rectifier cathode, uF.
    pub reservoir_uf: f64,
    pub choke_h: f64,
    pub choke_ohm: f64,
    /// Second capacitor, on the B+ rail, uF.
    pub filter_uf: f64,
}

impl PpSupply {
    pub fn validate(&self) -> Result<(), String> {
        if let Some(hz) = self.mains_hz {
            check("supply.mains_hz", hz, 40.0, 70.0)?;
        }
        check("supply.secondary_v_rms", self.secondary_v_rms, 120.0, 450.0)?;
        check("supply.winding_ohm", self.winding_ohm, 1.0, 500.0)?;
        let max_reservoir = match self.rectifier {
            PpPentodeRectifier::Silicon => 1000.0,
            PpPentodeRectifier::Tube => 40.0,
        };
        check("supply.reservoir_uf", self.reservoir_uf, 1.0, max_reservoir)?;
        check("supply.choke_h", self.choke_h, 0.5, 30.0)?;
        check("supply.choke_ohm", self.choke_ohm, 1.0, 500.0)?;
        check("supply.filter_uf", self.filter_uf, 1.0, 1000.0)
    }
}

pub const PP_SILICON_SUPPLY: PpSupply = PpSupply {
    rectifier: PpPentodeRectifier::Silicon,
    mains_hz: None,
    secondary_v_rms: 300.0,
    winding_ohm: 50.0,
    reservoir_uf: 100.0,
    choke_h: 5.0,
    choke_ohm: 57.0,
    filter_uf: 100.0,
};

pub const PP_TUBE_SUPPLY: PpSupply = PpSupply {
    rectifier: PpPentodeRectifier::Tube,
    mains_hz: None,
    secondary_v_rms: 350.0,
    winding_ohm: 50.0,
    reservoir_uf: 33.0,
    choke_h: 5.0,
    choke_ohm: 57.0,
    filter_uf: 100.0,
};

/// An ungapped, centre-tapped push-pull output transformer. Inductance
/// and flux values refer to the full primary, from plate to plate.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct PpTransformer {
    pub primary_ohm: f64,
    pub nominal_ohm: f64,
    pub left_winding_ohm: f64,
    pub right_winding_ohm: f64,
    pub secondary_ohm: f64,
    pub primary_h: f64,
    pub leakage_mh: f64,
    pub winding_nf: f64,
    pub saturation_vs: f64,
}

impl PpTransformer {
    pub fn validate(&self) -> Result<(), String> {
        check("transformer.primary_ohm", self.primary_ohm, 1e3, 1e4)?;
        check("transformer.nominal_ohm", self.nominal_ohm, 4.0, 16.0)?;
        check(
            "transformer.left_winding_ohm",
            self.left_winding_ohm,
            1.0,
            200.0,
        )?;
        check(
            "transformer.right_winding_ohm",
            self.right_winding_ohm,
            1.0,
            200.0,
        )?;
        check("transformer.secondary_ohm", self.secondary_ohm, 0.01, 2.0)?;
        check("transformer.primary_h", self.primary_h, 10.0, 200.0)?;
        check("transformer.leakage_mh", self.leakage_mh, 1.0, 50.0)?;
        check("transformer.winding_nf", self.winding_nf, 0.05, 2.0)?;
        check("transformer.saturation_vs", self.saturation_vs, 1.0, 15.0)
    }
}

impl Default for PpTransformer {
    fn default() -> Self {
        PP_OUTPUT_TRANSFORMER
    }
}

/// 4.3 k to 8 ohm winding measurements from the transformer data sheet.
/// Capacitance and flux knee are lumped model estimates.
pub const PP_OUTPUT_TRANSFORMER: PpTransformer = PpTransformer {
    primary_ohm: 4300.0,
    nominal_ohm: 8.0,
    left_winding_ohm: 37.19,
    right_winding_ohm: 42.17,
    secondary_ohm: 0.377,
    primary_h: 85.5,
    leakage_mh: 7.2,
    winding_nf: 0.47,
    saturation_vs: 6.0,
};

/// Class-AB push-pull pentode amp with global feedback.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct PpPentodeCircuit {
    /// Each channel has its own supply loaded by that channel alone.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[cfg_attr(feature = "ts", ts(as = "Option<bool>", optional))]
    pub dual_mono: bool,
    pub supply: PpSupply,
    pub transformer: PpTransformer,
    /// Shared resistor from B+ to the bypassed screen bus, before the
    /// individual screen stoppers.
    pub screen_feed_ohm: f64,
}

impl PpPentodeCircuit {
    pub fn validate(&self) -> Result<(), String> {
        self.supply.validate()?;
        self.transformer.validate()?;
        check("screen_feed_ohm", self.screen_feed_ohm, 100.0, 10_000.0)
    }
}
