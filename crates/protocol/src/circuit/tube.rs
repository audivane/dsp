use super::check;
use serde::{Deserialize, Serialize};

/// Which tube a stage uses (generic archetypes).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum TriodeType {
    /// High-mu small-signal triode (mu about 100).
    HighMu,
    /// Medium-mu line-stage triode (mu about 21).
    MediumMu,
    /// Directly heated low-mu power triode (mu about 4).
    LowMuPower,
}

/// Rectifier of a supply.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum SupplyKind {
    /// An ideal regulated B+: no sag, no ripple.
    Regulated,
    /// A vacuum rectifier (about 50 V drop at 150 mA, rising with current).
    TubeRectifier,
    /// Silicon diodes (0.7 V and 1 ohm).
    SiliconRectifier,
}

/// The rectifier's filter.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum SupplyFilter {
    /// Reservoir capacitor, choke, filter capacitor (CLC): B+ near the
    /// mains peak, charged in pulses.
    CapacitorInput,
    /// Choke, filter capacitor (LC): B+ near the mains average, steadier
    /// under changing current.
    ChokeInput,
}

/// The B+ supply.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct CircuitSupply {
    pub kind: SupplyKind,
    pub filter: SupplyFilter,
    /// Mains frequency, Hz (40..=70); `null`: the rectifier fed averaged
    /// DC (sag without ripple).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub mains_hz: Option<f64>,
    /// Power transformer winding resistance, ohm (0..=1000).
    pub winding_ohm: f64,
    /// Reservoir capacitor, uF (1..=10000; capacitor input only).
    pub reservoir_uf: f64,
    /// Choke, H (0.1..=100).
    pub choke_h: f64,
    /// Choke resistance, ohm (0..=2000).
    pub choke_ohm: f64,
    /// Filter capacitor, uF (1..=10000).
    pub filter_uf: f64,
}

pub(super) fn validate_supply(s: &CircuitSupply) -> Result<(), String> {
    if let Some(hz) = s.mains_hz {
        check("supply.mains_hz", hz, 40.0, 70.0)?;
    }
    check("supply.winding_ohm", s.winding_ohm, 0.0, 1000.0)?;
    check("supply.reservoir_uf", s.reservoir_uf, 1.0, 10_000.0)?;
    check("supply.choke_h", s.choke_h, 0.1, 100.0)?;
    check("supply.choke_ohm", s.choke_ohm, 0.0, 2000.0)?;
    check("supply.filter_uf", s.filter_uf, 1.0, 10_000.0)?;
    Ok(())
}

/// The regulated supply of the reference setups.
pub(super) const REGULATED: CircuitSupply = CircuitSupply {
    kind: SupplyKind::Regulated,
    filter: SupplyFilter::CapacitorInput,
    mains_hz: None,
    winding_ohm: 60.0,
    reservoir_uf: 40.0,
    choke_h: 10.0,
    choke_ohm: 150.0,
    filter_uf: 100.0,
};
