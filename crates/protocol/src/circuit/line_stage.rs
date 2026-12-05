#[cfg(doc)]
use super::CircuitModel;
use super::{
    check,
    tube::{CircuitSupply, REGULATED, TriodeType, validate_supply},
};
use serde::{Deserialize, Serialize};

/// What a line stage drives.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LineLoad {
    /// The next stage's input: a resistor to ground.
    Resistor { ohm: f64 },
    /// The stage's selected load, the output stage's curve (headphones for
    /// the OTL).
    OutputStage,
}

/// A direct-coupled cathode follower: the OTL headphone amp's output
/// stage, its grid on the voltage stage's plate and its cathode on the
/// load through the output coupling capacitor.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct CathodeFollower {
    /// Quiescent plate voltage, plate to cathode, V (20..=1000): with the
    /// cathode's voltage it sets the follower's plate supply.
    pub plate_v: f64,
    /// Quiescent grid bias, grid to cathode, V (negative, -300..=-0.1):
    /// it raises the cathode above the driver's plate.
    pub bias_v: f64,
    /// Physical cathode resistor, ohm. When given, the driver plate
    /// voltage and this resistor set bias instead of `bias_v`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub cathode_ohm: Option<f64>,
}

/// A tube line stage, with or without the directly coupled cathode
/// follower of an OTL headphone amp ([`CircuitModel::LineStage`]).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct LineStageCircuit {
    /// The follower grid's peak swing for a 0 dBFS 1 kHz sine at the drive
    /// follow's reference (without a follower: the output's), V
    /// (0.1..=100): how hard the source drives the stage.
    pub drive_v: f64,
    /// The voltage stage's tube.
    pub tube: TriodeType,
    /// The voltage stage's supply rail, V (50..=1000). With a follower it
    /// is the decoupled driver rail, below the follower's plate supply.
    pub bplus_v: f64,
    /// Plate load resistor, ohm (1000..=1000000).
    pub plate_ohm: f64,
    /// Cathode resistor, ohm (10..=100000): it sets the bias.
    pub cathode_ohm: f64,
    /// Cathode bypass capacitor, uF (1..=10000); `null`: unbypassed, so the
    /// cathode degenerates the stage (less gain, less distortion).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub bypass_uf: Option<f64>,
    /// The direct-coupled cathode follower; `null`: a line stage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub follower: Option<CathodeFollower>,
    /// Output coupling capacitor, uF (0.01..=10000).
    pub coupling_uf: f64,
    /// What the output drives.
    pub load: LineLoad,
    pub supply: CircuitSupply,
    /// Model grid current (a positive grid conducts, Child's law).
    pub grid_current: bool,
}

impl LineStageCircuit {
    pub fn validate(&self) -> Result<(), String> {
        check("drive_v", self.drive_v, 0.1, 100.0)?;
        if let Some(uf) = self.bypass_uf {
            check("bypass_uf", uf, 1.0, 10_000.0)?;
        }
        check("coupling_uf", self.coupling_uf, 0.01, 10_000.0)?;
        if let LineLoad::Resistor { ohm } = self.load {
            check("load.ohm", ohm, 50.0, 1e6)?;
        }
        validate_supply(&self.supply)?;
        // The operating point itself (a resistor pair that cuts the tube
        // off, or a follower that is) is checked where the circuit builds.
        check("bplus_v", self.bplus_v, 50.0, 1000.0)?;
        check("plate_ohm", self.plate_ohm, 1e3, 1e6)?;
        check("cathode_ohm", self.cathode_ohm, 10.0, 1e5)?;
        if let Some(f) = self.follower {
            check("follower.plate_v", f.plate_v, 20.0, 1000.0)?;
            check("follower.bias_v", f.bias_v, -300.0, -0.1)?;
            if let Some(ohm) = f.cathode_ohm {
                check("follower.cathode_ohm", ohm, 100.0, 20_000.0)?;
            }
        }
        Ok(())
    }
}

/// The `tube_output_stage` line stage: a medium-mu triode on a 22 k plate
/// resistor from 250 V, its 1.47 k cathode resistor giving -6 V, the
/// cathode unbypassed, 2.2 uF into the next stage's 100 k input. 0 dBFS is
/// 2.0 Vrms at the output.
pub const LINE_STAGE_REFERENCE: LineStageCircuit = LineStageCircuit {
    drive_v: 2.0 * std::f64::consts::SQRT_2,
    tube: TriodeType::MediumMu,
    bplus_v: 250.0,
    plate_ohm: 22e3,
    cathode_ohm: 1467.27,
    bypass_uf: None,
    follower: None,
    coupling_uf: 2.2,
    load: LineLoad::Resistor { ohm: 100_000.0 },
    supply: REGULATED,
    grid_current: true,
};

/// The `tube_otl_headphone` amp: a resistor-loaded high-mu voltage stage
/// (100 k from 300 V, bypassed 1.59 k cathode giving -1.5 V) direct coupled
/// to a mu-2 cathode follower (135 V plate to cathode, -45 V) whose 2.1 k
/// cathode resistor carries about 120 mA, 1000 uF into the headphones. 0
/// dBFS is 7.5 V peak at the follower grid.
pub const OTL_REFERENCE: LineStageCircuit = LineStageCircuit {
    drive_v: 7.5,
    tube: TriodeType::HighMu,
    bplus_v: 300.0,
    plate_ohm: 100e3,
    cathode_ohm: 1590.48,
    bypass_uf: Some(2200.0),
    follower: Some(CathodeFollower {
        plate_v: 135.0,
        bias_v: -45.0,
        cathode_ohm: None,
    }),
    coupling_uf: 1000.0,
    load: LineLoad::OutputStage,
    supply: REGULATED,
    grid_current: true,
};
