use super::{TriodeType, check};
use serde::{Deserialize, Serialize};

/// Capacitances between the electrodes of one triode section, in pF.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct TriodeCapacitance {
    pub grid_plate_pf: f64,
    pub grid_cathode_pf: f64,
    pub plate_cathode_pf: f64,
}

impl TriodeCapacitance {
    pub const fn for_tube(tube: TriodeType) -> Self {
        let (grid_plate_pf, grid_cathode_pf, plate_cathode_pf) = match tube {
            // JJ ECC83S, section I.
            TriodeType::HighMu => (1.7, 1.6, 0.33),
            // GE 6SN7-GTB (ET-T899), section I.
            TriodeType::MediumMu => (4.0, 2.2, 0.7),
            // Western Electric 300B. The filament is the cathode.
            TriodeType::LowMuPower => (15.0, 9.0, 4.3),
        };
        Self {
            grid_plate_pf,
            grid_cathode_pf,
            plate_cathode_pf,
        }
    }

    fn validate(&self, field: &str) -> Result<(), String> {
        for (name, value) in [
            ("grid_plate_pf", self.grid_plate_pf),
            ("grid_cathode_pf", self.grid_cathode_pf),
            ("plate_cathode_pf", self.plate_cathode_pf),
        ] {
            check(&format!("{field}.{name}"), value, 0.0, 1000.0)?;
        }
        Ok(())
    }
}

/// Physical input network when a tube line stage is attached to a SET amp.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct SeInputNetwork {
    /// Source resistance ahead of the line stage's grid stopper, Ω.
    pub source_ohm: f64,
    /// Amplifier jack coupling capacitor, µF.
    pub cap_uf: f64,
    /// Amplifier input grid leak, kΩ.
    pub leak_kohm: f64,
    /// Overrides for the tube type's direct capacitances. Absent follows the tube.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub line_caps: Option<TriodeCapacitance>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub driver_caps: Option<TriodeCapacitance>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub power_caps: Option<TriodeCapacitance>,
}

impl Default for SeInputNetwork {
    fn default() -> Self {
        Self {
            source_ohm: 1000.0,
            cap_uf: 1.0,
            leak_kohm: 100.0,
            line_caps: None,
            driver_caps: None,
            power_caps: None,
        }
    }
}

impl SeInputNetwork {
    pub fn validate(&self) -> Result<(), String> {
        check("input_network.source_ohm", self.source_ohm, 0.0, 1e6)?;
        check("input_network.cap_uf", self.cap_uf, 0.01, 10.0)?;
        check("input_network.leak_kohm", self.leak_kohm, 0.05, 1000.0)?;
        for (name, caps) in [
            ("line_caps", self.line_caps),
            ("driver_caps", self.driver_caps),
            ("power_caps", self.power_caps),
        ] {
            if let Some(caps) = caps {
                caps.validate(&format!("input_network.{name}"))?;
            }
        }
        Ok(())
    }
}
