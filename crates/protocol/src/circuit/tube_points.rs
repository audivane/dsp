//! The operating point a tube swap brings
//! (`harmonics_tube_points.json`, read by the app too): a stage given
//! another tube takes that tube's point for its role, so a swap never
//! leaves a tube cut off at the previous tube's bias.

use super::{DriverLoad, LineStageCircuit, SeTriodeCircuit, TriodeType};
use serde::Deserialize;
use std::collections::BTreeMap;

/// A single-ended triode stage's point: plate to cathode, grid to cathode,
/// and the cathode resistor that self-biases it there.
#[derive(Deserialize, Clone, Copy, Debug, PartialEq)]
pub struct SeTubePoint {
    pub plate_v: f64,
    pub bias_v: f64,
    pub cathode_ohm: f64,
}

/// A self-biased line stage's plate and cathode resistors (its B+ stays).
#[derive(Deserialize, Clone, Copy, Debug, PartialEq)]
pub struct LineTubePoint {
    pub plate_ohm: f64,
    pub cathode_ohm: f64,
}

#[derive(Deserialize)]
struct SeRoles {
    driver: BTreeMap<String, SeTubePoint>,
    power: BTreeMap<String, SeTubePoint>,
}

#[derive(Deserialize)]
struct Table {
    max_plate_v: BTreeMap<String, f64>,
    max_plate_w: BTreeMap<String, f64>,
    se_triode: SeRoles,
    line_stage: BTreeMap<String, LineTubePoint>,
}

fn table() -> &'static Table {
    static TABLE: std::sync::OnceLock<Table> = std::sync::OnceLock::new();
    TABLE.get_or_init(|| {
        serde_json::from_str(include_str!("../../catalog/harmonics_tube_points.json"))
            .expect("tube operating points parse")
    })
}

fn key(tube: TriodeType) -> &'static str {
    match tube {
        TriodeType::HighMu => "high_mu",
        TriodeType::MediumMu => "medium_mu",
        TriodeType::LowMuPower => "low_mu_power",
    }
}

/// The point of `tube` as the SET's driver (`power` false) or power stage.
/// The ECC83 and ECC82 power points use their 300 V plate rating so they
/// can still supply the stock 300 V driver rail. Bias comes from the Koren
/// curves at that voltage, below the rated plate dissipation, and the
/// cathode resistor is the resulting bias magnitude divided by current.
/// See the ratings at <https://www.jj-electronic.com/en/ecc83s-12ax7-7025>
/// and <https://www.jj-electronic.com/en/ecc82-12au7>.
pub fn se_tube_point(power: bool, tube: TriodeType) -> SeTubePoint {
    let roles = &table().se_triode;
    let role = if power { &roles.power } else { &roles.driver };
    role[key(tube)]
}

/// The plate-to-cathode voltage rating, V. The 300B rating comes from
/// <https://www.westernelectric.com/300b>.
pub fn tube_max_plate_v(tube: TriodeType) -> f64 {
    table().max_plate_v[key(tube)]
}

/// The plate dissipation `tube` is rated for, W (the archetype's real
/// tube: ECC83, 12AU7, 300B). Every point in the table stays within it.
pub fn tube_max_plate_w(tube: TriodeType) -> f64 {
    table().max_plate_w[key(tube)]
}

/// The point of `tube` as a line stage's gain triode.
pub fn line_tube_point(tube: TriodeType) -> LineTubePoint {
    table().line_stage[key(tube)]
}

impl SeTriodeCircuit {
    /// The circuit with `tube` in the driver (`power` false) or power
    /// stage at that tube's point (and cathode resistor, when self-biased
    /// through cathode parts).
    pub fn with_tube(mut self, power: bool, tube: TriodeType) -> Self {
        let point = se_tube_point(power, tube);
        let stage = if power {
            &mut self.power
        } else {
            &mut self.driver
        };
        if stage.tube == tube {
            return self;
        }
        stage.tube = tube;
        if power || self.driver_load == DriverLoad::CurrentSource {
            stage.plate_v = point.plate_v;
        }
        stage.bias_v = point.bias_v;
        if let Some(cathode) = &mut self.cathode {
            if power {
                cathode.power_ohm = point.cathode_ohm;
            } else {
                cathode.driver_ohm = point.cathode_ohm;
            }
        }
        self
    }
}

impl LineStageCircuit {
    /// The circuit with `tube` as its gain triode at that tube's plate and
    /// cathode resistors.
    pub fn with_tube(mut self, tube: TriodeType) -> Self {
        let point = line_tube_point(tube);
        self.tube = tube;
        self.plate_ohm = point.plate_ohm;
        self.cathode_ohm = point.cathode_ohm;
        self
    }
}
