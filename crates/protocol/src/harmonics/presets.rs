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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stock_config_is_valid_and_loads_unchanged() {
        for preset in harmonics_systems() {
            preset
                .config
                .validate()
                .unwrap_or_else(|e| panic!("{}: {e}", preset.id));
            assert_eq!(preset.to_config(), preset.config);
            let stored = serde_json::to_value(&preset.config).unwrap();
            assert_eq!(
                serde_json::from_value::<HarmonicsConfig>(stored).unwrap(),
                preset.config
            );
        }

        // System output stages name valid presets.
        {
            for s in crate::harmonics_systems() {
                for device in &s.config.devices {
                    let crate::HarmonicsDeviceKind::Amplifier(amp) = &device.kind else {
                        continue;
                    };
                    if let Some(network) = amp
                        .approximation
                        .as_ref()
                        .and_then(|fit| fit.output_network.as_ref())
                    {
                        let os = network.terminated(
                            device.outputs[0].impedance_ohm,
                            LoadRef::Resistor {
                                ohm: network.nominal_ohm,
                            },
                        );
                        os.validate()
                            .unwrap_or_else(|e| panic!("system {} ({}): {e}", s.id, device.id));
                    }
                }
            }
        }
    }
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

#[cfg(test)]
#[test]
fn stock_wirings_round_trip_through_the_configuration_type() {
    let source: Vec<HarmonicsSystem> =
        serde_json::from_str(include_str!("../../catalog/harmonics_systems.json")).unwrap();
    assert_eq!(source, harmonics_systems());
    for system in source {
        let config = system.to_config();
        config
            .validate()
            .unwrap_or_else(|e| panic!("{}: {e}", system.id));
        let json = serde_json::to_value(&config).unwrap();
        assert_eq!(
            serde_json::from_value::<HarmonicsConfig>(json).unwrap(),
            config
        );
    }

    // Circuit templates use the stock wirings.
    {
        for (system, preset) in [
            ("set_amp", "se_triode_reference"),
            ("set_amp_rectified", "se_triode_tube_clc"),
            ("set_amp_cathode_bias", "se_triode_cathode_bias_resistor"),
            ("set_amp_cancel", "se_triode_cancel"),
            ("pp_triode_amp", "pp_triode_reference"),
            ("pp_amp", "pp_pentode_silicon"),
            ("pp_amp_tube_rectifier", "pp_pentode_tube"),
            ("pp_triode_amp_mismatched", "pp_triode_mismatched"),
            ("class_a_ss_amp", "mosfet_class_a_se_system"),
            ("tube_output_stage", "line_stage"),
            ("tube_otl_headphone", "otl_headphone"),
        ] {
            let s = crate::harmonics_system(system).unwrap();
            let model = s
                .config
                .devices
                .iter()
                .find_map(|device| match &device.kind {
                    crate::HarmonicsDeviceKind::Amplifier(amp) => amp.circuit.as_deref(),
                    _ => None,
                })
                .expect("stock circuit model");
            let template = &circuit_preset(preset).unwrap().circuit;
            assert_eq!(model, template, "{system}");
        }
    }
}

/// A recording device (tape) is part of the record: only the Recording
/// slot right after the Source (or another recording device) takes one,
/// and no device kind sits between them: a stored Volume device is no
/// longer one (`volume_position` places the volume).
#[cfg(test)]
#[test]
fn a_recording_device_sits_only_in_the_recording_slot() {
    let edge = |from: &str, to: &str| HarmonicsEdge {
        from: HarmonicsJackRef {
            device: from.into(),
            jack: "out".into(),
        },
        to: HarmonicsJackRef {
            device: to.into(),
            jack: "in".into(),
        },
        series_ohm: None,
    };
    let tape = harmonics_system("tape_then_tubes")
        .unwrap()
        .config
        .devices
        .iter()
        .find(|d| d.id == "tape")
        .unwrap()
        .clone();
    let mut config = harmonics_system("tube_preamps_class_a")
        .unwrap()
        .to_config();
    config.devices.push(tape);
    let path = |order: &[&str]| -> Vec<HarmonicsEdge> {
        order.windows(2).map(|w| edge(w[0], w[1])).collect()
    };
    let rest = ["second_preamp", "power", "load"];
    config.edges = path(&[&["source", "tape", "first_preamp"][..], &rest].concat());
    config.validate().unwrap();
    config.edges = path(&[&["source", "first_preamp", "tape"][..], &rest].concat());
    let err = config.validate().unwrap_err();
    assert!(err.contains("Recording slot"), "{err}");
    // The review's `Source -> preamp -> Volume -> tape`: there is no Volume
    // device to stand between them.
    let volume = serde_json::json!({
        "id": "volume",
        "channels": {"first": 0, "count": 2},
        "inputs": [{"id": "in", "level": "line", "impedance": {"kind": "resistor", "ohm": 100000.0}, "nominal_peak_v": 2.83}],
        "outputs": [{"id": "out", "level": "line", "impedance_ohm": 0.0, "nominal_peak_v": 2.83}],
        "kind": "volume",
    });
    assert!(serde_json::from_value::<HarmonicsDevice>(volume).is_err());
}
