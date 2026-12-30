#[cfg(doc)]
use super::CircuitModel;
use super::{
    check,
    tube::{CircuitSupply, REGULATED, TriodeType},
};
use serde::{Deserialize, Serialize};

/// How a stage's grid is biased.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum CircuitBias {
    /// A fixed negative grid supply: the bias holds whatever the current.
    Fixed,
    /// A bypassed cathode resistor: the bias follows the tube's current
    /// (less current, less bias).
    Cathode,
}

/// The driver's plate load.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DriverLoad {
    /// A constant-current source from B+ (the plate load is the next
    /// stage's grid network alone).
    CurrentSource,
    /// A plate resistor to a decoupled rail at `rail_v` (taken from B+
    /// through an RC filter).
    Resistor { ohm: f64, rail_v: f64 },
}

/// A triode stage's operating point.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct TriodeStage {
    pub tube: TriodeType,
    /// Quiescent plate voltage, plate to cathode, V. With a resistor load
    /// it follows from the rail, the resistor and the bias, and this field
    /// is ignored.
    pub plate_v: f64,
    /// Quiescent grid bias, grid to cathode, V (negative).
    pub bias_v: f64,
}

/// How the driver reaches the power grid.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum Coupling {
    /// A coupling capacitor into a grid leak: grid current charges it and
    /// the stage blocks after an overload (recovering with `cap · leak`).
    Capacitor,
    /// The driver plate connects to the power grid through the stopper.
    /// A raised power cathode reference keeps the specified grid-to-cathode
    /// bias. Grid current loads the driver plate and there is no blocking
    /// from a coupling capacitor. A current-source driver load provides
    /// the plate's DC path through its output resistance (10 Mohm).
    Direct,
}

/// The network between the driver and the power grid.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct GridNetwork {
    pub coupling: Coupling,
    /// Coupling capacitor, uF (0.01..=10; with `capacitor` coupling).
    pub cap_uf: f64,
    /// Grid leak, kohm (10..=1000; with `capacitor` coupling).
    pub leak_kohm: f64,
    /// Grid stopper, ohm (0..=100000).
    pub stopper_ohm: f64,
    /// Model grid current (a positive grid conducts, Child's law).
    pub grid_current: bool,
}

/// A single-ended output transformer, primary referred where it says so.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct SeTransformer {
    /// The AC load the plate sees with `nominal_ohm` on the secondary,
    /// windings included, ohm (500..=20000).
    pub plate_load_ohm: f64,
    /// The secondary tap's nominal load, ohm (1..=600).
    pub nominal_ohm: f64,
    /// Primary winding resistance, ohm (0 to half `plate_load_ohm`, capped at 5000).
    pub primary_ohm: f64,
    /// Secondary winding resistance, ohm (0..=10).
    pub secondary_ohm: f64,
    /// Primary inductance at the operating point (small signal), H
    /// (1..=500).
    pub primary_h: f64,
    /// The gap's share of the primary's reluctance at the operating point
    /// (0.05..=1; 1: a linear inductor, no core saturation).
    pub gap_share: f64,
    /// The DC flux at the operating point, fraction of saturation
    /// (0..=0.8): how near the bias current runs the core to saturation.
    pub dc_flux: f64,
    /// Leakage inductance, primary referred, mH (0.1..=500).
    pub leakage_mh: f64,
    /// Winding capacitance, primary referred, nF (0.01..=20).
    pub winding_nf: f64,
}

/// The two cathode resistors and their bypass capacitors in a self-biased SET.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct SeCathodeNetwork {
    pub driver_ohm: f64,
    pub driver_bypass_uf: f64,
    pub power_ohm: f64,
    pub power_bypass_uf: f64,
}

/// A single-ended triode power amp ([`CircuitModel::SeTriode`]).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct SeTriodeCircuit {
    /// Each channel has its own supply loaded by that channel alone.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[cfg_attr(feature = "ts", ts(as = "Option<bool>", optional))]
    pub dual_mono: bool,
    /// The power grid's peak swing for a 0 dBFS 1 kHz sine at the drive
    /// follow's reference (or at any volume without it), V (1..=300): how
    /// hard the source drives the amp.
    pub drive_v: f64,
    pub driver: TriodeStage,
    pub driver_load: DriverLoad,
    pub power: TriodeStage,
    /// Bias of both stages.
    pub bias: CircuitBias,
    /// Physical cathode parts for self bias. Historical operating-point
    /// fixtures without this network specify their bias voltages instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub cathode: Option<SeCathodeNetwork>,
    pub grid: GridNetwork,
    pub supply: CircuitSupply,
    pub transformer: SeTransformer,
}

impl SeTriodeCircuit {
    pub fn validate(&self) -> Result<(), String> {
        check("drive_v", self.drive_v, 1.0, 300.0)?;
        for (name, s) in [("driver", &self.driver), ("power", &self.power)] {
            check(&format!("{name}.plate_v"), s.plate_v, 20.0, 1000.0)?;
            check(&format!("{name}.bias_v"), s.bias_v, -300.0, -0.1)?;
        }
        if let DriverLoad::Resistor { ohm, rail_v } = self.driver_load {
            check("driver_load.ohm", ohm, 1e3, 1e6)?;
            check("driver_load.rail_v", rail_v, 50.0, 1000.0)?;
        }
        if let Some(cathode) = self.cathode {
            check("cathode.driver_ohm", cathode.driver_ohm, 50.0, 1e4)?;
            check("cathode.power_ohm", cathode.power_ohm, 50.0, 1e4)?;
            check(
                "cathode.driver_bypass_uf",
                cathode.driver_bypass_uf,
                1.0,
                2_200.0,
            )?;
            check(
                "cathode.power_bypass_uf",
                cathode.power_bypass_uf,
                1.0,
                2_200.0,
            )?;
        }
        let g = &self.grid;
        check("grid.cap_uf", g.cap_uf, 0.01, 10.0)?;
        check("grid.leak_kohm", g.leak_kohm, 10.0, 1000.0)?;
        check("grid.stopper_ohm", g.stopper_ohm, 0.0, 1e5)?;
        let s = &self.supply;
        if let Some(hz) = s.mains_hz {
            check("supply.mains_hz", hz, 40.0, 70.0)?;
        }
        check("supply.winding_ohm", s.winding_ohm, 0.0, 1000.0)?;
        check("supply.reservoir_uf", s.reservoir_uf, 1.0, 10_000.0)?;
        check("supply.choke_h", s.choke_h, 0.1, 100.0)?;
        check("supply.choke_ohm", s.choke_ohm, 0.0, 2000.0)?;
        check("supply.filter_uf", s.filter_uf, 1.0, 10_000.0)?;
        let t = &self.transformer;
        check(
            "transformer.plate_load_ohm",
            t.plate_load_ohm,
            500.0,
            20_000.0,
        )?;
        check("transformer.nominal_ohm", t.nominal_ohm, 1.0, 600.0)?;
        check(
            "transformer.primary_ohm",
            t.primary_ohm,
            0.0,
            (0.5 * t.plate_load_ohm).min(5000.0),
        )?;
        check("transformer.secondary_ohm", t.secondary_ohm, 0.0, 10.0)?;
        check("transformer.primary_h", t.primary_h, 1.0, 500.0)?;
        check("transformer.gap_share", t.gap_share, 0.05, 1.0)?;
        check("transformer.dc_flux", t.dc_flux, 0.0, 0.8)?;
        check("transformer.leakage_mh", t.leakage_mh, 0.1, 500.0)?;
        check("transformer.winding_nf", t.winding_nf, 0.01, 20.0)?;
        Ok(())
    }
}

/// The gapped single-ended transformer of `set_amp` (4 k to 8 ohm), its
/// small-signal values those of the `set_triode` output stage referred to
/// the primary, the core calibrated to the flux layer's anchor (core-only
/// H3 -48 dBc at 36 Hz at rated power).
const SE_TRANSFORMER: SeTransformer = SeTransformer {
    plate_load_ohm: 4000.0,
    nominal_ohm: 8.0,
    primary_ohm: 465.0,
    secondary_ohm: 0.25,
    primary_h: SET_PRIMARY_H,
    gap_share: 0.7,
    dc_flux: 0.3,
    leakage_mh: 22.53,
    winding_nf: 0.966,
};

/// Primary inductance of `SE_TRANSFORMER`, H (the `set_triode` output
/// stage's 15 Hz corner into 8 ohm, primary referred).
pub const SET_PRIMARY_H: f64 = 9.92;

/// The `set_amp` circuit: a constant-current-loaded medium-mu driver
/// (200 V, -6 V) through 0.47 uF into a 150 k grid leak, a directly heated
/// low-mu power triode (350 V, -73 V, fixed bias) into the gapped
/// transformer, regulated B+. Small-signal response and operating levels
/// those of the `set_amp` layers.
pub const SE_TRIODE_REFERENCE: SeTriodeCircuit = SeTriodeCircuit {
    dual_mono: false,
    drive_v: 39.9,
    driver: TriodeStage {
        tube: TriodeType::MediumMu,
        plate_v: 200.0,
        bias_v: -6.0,
    },
    driver_load: DriverLoad::CurrentSource,
    power: TriodeStage {
        tube: TriodeType::LowMuPower,
        plate_v: 350.0,
        bias_v: -73.0,
    },
    bias: CircuitBias::Fixed,
    cathode: None,
    grid: GridNetwork {
        coupling: Coupling::Capacitor,
        cap_uf: 0.47,
        leak_kohm: 150.0,
        stopper_ohm: 1000.0,
        grid_current: true,
    },
    supply: REGULATED,
    transformer: SE_TRANSFORMER,
};

/// The `set_amp_cancel` circuit: a resistor-loaded high-mu driver (100 k
/// from a 350 V rail, -1 V) coupled straight to the power grid, the rest
/// as [`SE_TRIODE_REFERENCE`]. At that point its inverted H2 nulls the
/// power triode's into 8 ohm as the cancelling layers do (1 kHz: -83 dBc
/// at -24 dBFS, -71 at -12 dBFS), filling in toward full scale (-54 dBc
/// at 0 dBFS).
pub const SE_TRIODE_CANCEL: SeTriodeCircuit = SeTriodeCircuit {
    driver: TriodeStage {
        tube: TriodeType::HighMu,
        plate_v: 230.0,
        bias_v: -1.0,
    },
    driver_load: DriverLoad::Resistor {
        ohm: 100_000.0,
        rail_v: 350.0,
    },
    grid: GridNetwork {
        coupling: Coupling::Direct,
        cap_uf: 0.47,
        leak_kohm: 150.0,
        stopper_ohm: 1000.0,
        grid_current: true,
    },
    ..SE_TRIODE_REFERENCE
};
