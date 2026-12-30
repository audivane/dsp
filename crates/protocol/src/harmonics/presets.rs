//! Built-in harmonic presets and systems.

use super::*;

/// A preset: one layer's full parameters, plus where they come from.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct HarmonicsPreset {
    /// Stable id, stored in a layer's `preset`.
    pub id: String,
    /// Display name (a generic archetype, never a product).
    pub name: String,
    /// `hand_picked`, `computed` (from device equations) or `archetype`.
    pub origin: String,
    /// What 0 dBFS and drive 0 dB stand for on the device.
    pub reference: String,
    /// Where the numbers come from.
    pub source: String,
    /// The layer (its `preset` field is left out here).
    pub layer: HarmonicsLayer,
}

impl HarmonicsPreset {
    /// The preset's layer, tagged with this preset's id.
    pub fn to_layer(&self) -> HarmonicsLayer {
        let mut l = self.layer.params();
        match &mut l {
            HarmonicsLayer::Chebyshev(c) => c.preset = Some(self.id.clone()),
            HarmonicsLayer::Flux(f) => f.preset = Some(self.id.clone()),
            HarmonicsLayer::Hysteresis(h) => h.preset = Some(self.id.clone()),
            HarmonicsLayer::RectifiedSet(_) => {}
        }
        l
    }
}

/// The built-in presets (`harmonics_presets.json`).
pub fn harmonics_presets() -> &'static [HarmonicsPreset] {
    static PRESETS: std::sync::OnceLock<Vec<HarmonicsPreset>> = std::sync::OnceLock::new();
    PRESETS.get_or_init(|| {
        serde_json::from_str(include_str!("../../catalog/harmonics_presets.json"))
            .expect("harmonics_presets.json parses")
    })
}

/// The built-in preset `id`.
pub fn harmonics_preset(id: &str) -> Option<&'static HarmonicsPreset> {
    harmonics_presets().iter().find(|p| p.id == id)
}

/// A named wiring available in the stock catalog.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct HarmonicsSystem {
    pub id: String,
    pub name: String,
    pub gear: String,
    pub sound: String,
    /// A full-system preset: loading it also sets the load (its config's
    /// terminal load). Without it the load stays the one in use (the
    /// listener's speakers or headphones).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[cfg_attr(feature = "ts", ts(as = "Option<bool>", optional))]
    pub carries_load: bool,
    pub config: HarmonicsConfig,
}

impl HarmonicsSystem {
    pub fn to_config(&self) -> HarmonicsConfig {
        self.config.clone()
    }
}

pub fn harmonics_systems() -> &'static [HarmonicsSystem] {
    static SYSTEMS: std::sync::OnceLock<Vec<HarmonicsSystem>> = std::sync::OnceLock::new();
    SYSTEMS.get_or_init(|| {
        serde_json::from_str(include_str!("../../catalog/harmonics_systems.json"))
            .expect("stock Harmonics wirings parse")
    })
}

pub fn harmonics_system(id: &str) -> Option<&'static HarmonicsSystem> {
    harmonics_systems().iter().find(|system| system.id == id)
}
