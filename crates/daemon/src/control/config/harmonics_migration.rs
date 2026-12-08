//! One-time conversion of saved Harmonics charts from before device wiring.

use super::validate_harmonics;
use audivane_protocol::circuit::{
    PP_OUTPUT_TRANSFORMER, PP_SILICON_SUPPLY, PP_TRIODE_REFERENCE, PP_TUBE_SUPPLY, SeInputNetwork,
};
use audivane_protocol::{
    CircuitSolverRate, HARMONICS_LINE_PEAK_V, HarmonicsAmplifier, HarmonicsApproximation,
    HarmonicsChannelSpan, HarmonicsCircuitModel, HarmonicsConfig, HarmonicsDevice,
    HarmonicsDeviceKind, HarmonicsInputJack, HarmonicsJackLevel, HarmonicsLayer,
    HarmonicsModelKind, HarmonicsOutputJack, HarmonicsOutputNetwork, LoadRef, OutputStage,
};
use serde::Deserialize;
use serde_json::{Map, Value, json};

const LINE_OHM: f64 = 100_000.0;
const POWER_PEAK_V: f64 = 12.8;
const DEFAULT_LOAD: &str = audivane_protocol::output_stage::DEFAULT_LOAD;

fn yes() -> bool {
    true
}

#[derive(Deserialize)]
struct SavedStage {
    #[serde(default = "yes")]
    enabled: bool,
    #[serde(default = "yes")]
    dc_block: bool,
    #[serde(default)]
    layers: Vec<Value>,
    output_stage: Option<OutputStage>,
    volume_position: Option<SavedVolume>,
    circuit: Option<SavedCircuit>,
}

#[derive(Deserialize)]
struct SavedVolume {
    first_following: usize,
}

#[derive(Deserialize)]
struct SavedCircuit {
    #[serde(default)]
    active: bool,
    preset: Option<String>,
    model: Value,
    solver_rate: Option<CircuitSolverRate>,
    line_input: Option<Value>,
    input_network: Option<SeInputNetwork>,
    approximation: Option<SavedFit>,
    input: Option<SavedPath>,
}

#[derive(Deserialize)]
struct SavedFit {
    #[serde(default)]
    active: bool,
    layers: Vec<Value>,
    output_stage: Option<OutputStage>,
}

#[derive(Deserialize)]
struct SavedPath {
    #[serde(default)]
    layers: Vec<Value>,
    #[serde(default)]
    line_inserts: Vec<SavedInsert>,
    #[serde(default)]
    circuit_inserts: Vec<SavedInsert>,
    #[serde(default)]
    after_layers: Vec<Value>,
    after_output_stage: Option<OutputStage>,
    #[serde(default = "yes")]
    terminal_enabled: bool,
    terminal_loss_db: Option<f64>,
    jack_v_peak: Option<f64>,
    output_v_peak: Option<f64>,
    output_load: Option<LoadRef>,
    volume_position: Option<SavedVolume>,
}

impl Default for SavedPath {
    fn default() -> Self {
        Self {
            layers: Vec::new(),
            line_inserts: Vec::new(),
            circuit_inserts: Vec::new(),
            after_layers: Vec::new(),
            after_output_stage: None,
            terminal_enabled: true,
            terminal_loss_db: None,
            jack_v_peak: None,
            output_v_peak: None,
            output_load: None,
            volume_position: None,
        }
    }
}

#[derive(Deserialize)]
struct SavedInsert {
    before_layer: usize,
    #[serde(default)]
    order: Option<u32>,
    #[serde(default = "yes")]
    enabled: bool,
    preset: Option<String>,
    model: Value,
    approximation: Option<SavedFit>,
    load: Option<LoadRef>,
    loss_db: Option<f64>,
}

fn note(at: &str, message: &str) {
    log::warn!("{at}: {message}");
}

const LEGACY_FIELDS: &[&str] = &[
    "layers",
    "output_stage",
    "circuit",
    "character",
    "h2_db",
    "h3_db",
    "h4_db",
    "h5_db",
];

fn is_legacy(value: &Value) -> bool {
    value.as_object().is_some_and(|object| {
        LEGACY_FIELDS
            .iter()
            .any(|field| object.contains_key(*field))
            // The old volume position (a layer index); today's names a place.
            || object
                .get("volume_position")
                .is_some_and(|v| v.get("first_following").is_some())
            || !(object.contains_key("devices") || object.contains_key("edges"))
    })
}

/// The stored Volume device is gone (`volume_position` places the volume):
/// each one is taken out of the path, the edges around it joined and their
/// series resistance summed. Returns whether it removed one.
fn drop_volume_devices(stage: &mut Map<String, Value>, at: &str) -> bool {
    let Some(devices) = stage.get_mut("devices").and_then(Value::as_array_mut) else {
        return false;
    };
    let mut ids = Vec::new();
    devices.retain(|device| {
        let volume = device.get("kind").and_then(Value::as_str) == Some("volume");
        if volume && let Some(id) = device.get("id").and_then(Value::as_str) {
            ids.push(id.to_string());
        }
        !volume
    });
    let Some(edges) = stage.get_mut("edges").and_then(Value::as_array_mut) else {
        return !ids.is_empty();
    };
    let ends = |edge: &Value, end: &str| {
        edge.pointer(&format!("/{end}/device"))
            .and_then(Value::as_str)
            .map(str::to_string)
    };
    for id in &ids {
        let into = edges
            .iter()
            .position(|e| ends(e, "to").as_deref() == Some(id));
        let out = edges
            .iter()
            .position(|e| ends(e, "from").as_deref() == Some(id));
        if let (Some(into), Some(out)) = (into, out) {
            let series = |e: &Value| e.get("series_ohm").and_then(Value::as_f64).unwrap_or(0.0);
            let ohm = series(&edges[into]) + series(&edges[out]);
            let to = edges[out]["to"].clone();
            let joined = &mut edges[into];
            joined["to"] = to;
            if let Some(edge) = joined.as_object_mut() {
                edge.remove("series_ohm");
                if ohm != 0.0 {
                    edge.insert("series_ohm".into(), ohm.into());
                }
            }
            edges.remove(out);
        } else {
            edges.retain(|e| {
                ends(e, "to").as_deref() != Some(id) && ends(e, "from").as_deref() != Some(id)
            });
        }
        note(
            at,
            "the Volume device is gone; volume_position places the volume (digital unless set)",
        );
    }
    !ids.is_empty()
}

/// A full saved chain. On a config load only the failed stage is removed.
/// The preset store can use the error to leave an unreadable preset intact.
pub(crate) fn migrate_chain(chain: &mut Value, at: &str) -> Result<bool, String> {
    let Some(stage) = chain.get_mut("harmonics") else {
        return Ok(false);
    };
    if stage.is_null() {
        return Ok(false);
    }
    let legacy = is_legacy(stage);
    if legacy {
        *stage = convert(std::mem::take(stage), at)?;
        return Ok(true);
    }
    // A non-object or a malformed live chart must not cost the rest of a config.
    let mut volume = false;
    let changed = stage.as_object_mut().is_some_and(|stage| {
        let routing = strip_routing(stage, at);
        volume = drop_volume_devices(stage, at);
        // The drive follow is gone: the master volume drives the amp from
        // where `volume_position` puts it.
        let follow = stage.remove("drive_follows_volume").is_some();
        if follow {
            note(
                at,
                "drive_follows_volume removed (the volume now sits before the amp)",
            );
        }
        let fit_ranges = migrate_fit_volume_ranges(stage);
        stage.remove("system").is_some() || routing || follow || volume || fit_ranges
    });
    let mut config: HarmonicsConfig =
        serde_json::from_value(stage.clone()).map_err(|err| err.to_string())?;
    let floored = raise_to_floor(&mut config, at);
    let edited = mark_edited_fits(&mut config, at);
    let high_pass = add_input_high_passes(&mut config, at);
    // Only a path saved before the calibration rules still had a Volume
    // device: a copy of a stock system resets once.
    let reset = volume && reset_stock_copy(&mut config, at);
    if floored || reset || edited || high_pass {
        *stage = serde_json::to_value(&config).map_err(|err| err.to_string())?;
    }
    if changed || floored || reset {
        validate_harmonics(at, &config)?;
    }
    Ok(changed || floored || reset || edited || high_pass)
}

/// A fit from a circuit saved before input high-passes were measured gets
/// the measured corners of the stock fit of the same circuit (the same
/// source hash, else the same circuit), else one section at
/// [`HARMONICS_INPUT_HIGH_PASS_FLOOR_HZ`], which keeps DC from its layers
/// and leaves the response alone. Fits not made from a circuit keep none.
///
/// [`HARMONICS_INPUT_HIGH_PASS_FLOOR_HZ`]: audivane_protocol::HARMONICS_INPUT_HIGH_PASS_FLOOR_HZ
fn add_input_high_passes(config: &mut HarmonicsConfig, at: &str) -> bool {
    use audivane_protocol::{HARMONICS_INPUT_HIGH_PASS_FLOOR_HZ, HarmonicsInputHighPass};
    let stock: Vec<(&HarmonicsAmplifier, &HarmonicsInputHighPass)> =
        audivane_protocol::harmonics_systems()
            .iter()
            .flat_map(|system| &system.config.devices)
            .filter_map(|device| match &device.kind {
                HarmonicsDeviceKind::Amplifier(amp) => Some(&**amp),
                _ => None,
            })
            .filter_map(|amp| {
                let high_pass = amp.approximation.as_ref()?.input_high_pass.as_ref()?;
                Some((amp, high_pass))
            })
            .collect();
    let hash = |amp: &HarmonicsAmplifier| {
        amp.approximation
            .as_ref()
            .and_then(|fit| fit.circuit_fit.as_ref())
            .map(|fit| fit.source_hash.clone())
    };
    let mut changed = false;
    for device in &mut config.devices {
        let HarmonicsDeviceKind::Amplifier(amp) = &mut device.kind else {
            continue;
        };
        let Some(fit) = amp.approximation.as_ref() else {
            continue;
        };
        if fit.input_high_pass.is_some() || fit.circuit_fit.is_none() {
            continue;
        }
        let own_hash = hash(amp);
        let matched = stock
            .iter()
            .find(|(stock, _)| hash(stock) == own_hash)
            .or_else(|| {
                stock
                    .iter()
                    .find(|(stock, _)| amp.circuit.is_some() && stock.circuit == amp.circuit)
            })
            .map(|(_, high_pass)| (*high_pass).clone());
        let message = match &matched {
            Some(high_pass) => format!(
                "device {:?}: input high-pass at {:?} Hz, measured on the stock fit of its circuit",
                device.id, high_pass.corners_hz
            ),
            None => format!(
                "device {:?}: input high-pass at {HARMONICS_INPUT_HIGH_PASS_FLOOR_HZ} Hz; fit from circuit to measure its own",
                device.id
            ),
        };
        note(at, &message);
        amp.approximation.as_mut().unwrap().input_high_pass =
            Some(matched.unwrap_or(HarmonicsInputHighPass {
                corners_hz: vec![HARMONICS_INPUT_HIGH_PASS_FLOOR_HZ],
            }));
        changed = true;
    }
    changed
}

fn migrate_fit_volume_ranges(stage: &mut Map<String, Value>) -> bool {
    let Some(devices) = stage.get_mut("devices").and_then(Value::as_array_mut) else {
        return false;
    };
    let mut changed = false;
    for device in devices {
        if let Some(fit) = device
            .pointer_mut("/approximation/circuit_fit")
            .and_then(Value::as_object_mut)
            && let Some(old) = fit.remove("across_volume")
        {
            if let Value::Bool(true) = old {
                fit.entry("across_volume_clean").or_insert(old);
            }
            changed = true;
        }
    }
    changed
}

fn mark_edited_fits(config: &mut HarmonicsConfig, at: &str) -> bool {
    const LEGACY_EDIT: &str =
        "These fitted parameters were edited. Fit from circuit to measure a new approximation.";
    let mut changed = false;
    for device in &mut config.devices {
        if let HarmonicsDeviceKind::Amplifier(amp) = &mut device.kind
            && let Some(fit) = amp
                .approximation
                .as_mut()
                .and_then(|model| model.circuit_fit.as_mut())
            && fit.limitations.iter().any(|note| note == LEGACY_EDIT)
            && (!fit.edited
                || fit.across_volume_clean
                || fit.across_volume_overdrive.is_some()
                || fit.accuracy.is_some())
        {
            fit.edited = true;
            fit.across_volume_clean = false;
            fit.across_volume_overdrive = None;
            fit.accuracy = None;
            note(
                at,
                &format!(
                    "device {:?}: cleared measurements on an edited fit",
                    device.id
                ),
            );
            changed = true;
        }
    }
    changed
}

/// A saved copy of a stock system resets to the stock system as it is now
/// when it differs from it only in what the calibration rules set (jack
/// nominals, amplifier input gains), the load in use, the volume settings
/// and the circuits' solver tiers. The copy keeps its load (impedance and
/// response), volume position, gain switch, amp protection, solver tiers
/// and on/off. An edited copy stays as saved.
fn reset_stock_copy(config: &mut HarmonicsConfig, at: &str) -> bool {
    let shape = stock_shape(config);
    let Some(system) = audivane_protocol::harmonics_systems()
        .iter()
        .find(|system| stock_shape(&system.config) == shape)
    else {
        return false;
    };
    let mut stock = system.config.clone();
    for (device, kept) in stock.devices.iter_mut().zip(&config.devices) {
        match (&mut device.kind, &kept.kind) {
            (
                HarmonicsDeviceKind::Load { sections },
                HarmonicsDeviceKind::Load {
                    sections: kept_sections,
                },
            ) => {
                sections.clone_from(kept_sections);
                for (jack, kept) in device.inputs.iter_mut().zip(&kept.inputs) {
                    jack.impedance = kept.impedance.clone();
                }
            }
            (HarmonicsDeviceKind::Amplifier(amp), HarmonicsDeviceKind::Amplifier(kept)) => {
                if let (Some(circuit), Some(kept)) = (&mut amp.circuit, &kept.circuit) {
                    circuit.solver_rate = kept.solver_rate;
                }
            }
            _ => {}
        }
    }
    stock.enabled = config.enabled;
    stock.volume_position = config.volume_position.clone();
    stock.amp_protection = config.amp_protection;
    stock.amp_gain = config.amp_gain;
    if stock == *config {
        return false;
    }
    note(
        at,
        &format!(
            "a copy of the stock system {:?} now follows the calibration rules (load and volume settings kept)",
            system.id
        ),
    );
    *config = stock;
    true
}

/// What a stock system is apart from the calibration, the load in use, the
/// volume settings and the solver tiers.
fn stock_shape(config: &HarmonicsConfig) -> HarmonicsConfig {
    let mut shape = config.clone();
    shape.enabled = true;
    shape.volume_db = None;
    shape.volume_position = Default::default();
    shape.amp_protection = Default::default();
    shape.amp_gain = Default::default();
    for device in &mut shape.devices {
        for jack in &mut device.inputs {
            jack.nominal_peak_v = 0.0;
        }
        for jack in &mut device.outputs {
            jack.nominal_peak_v = 0.0;
        }
        match &mut device.kind {
            HarmonicsDeviceKind::Amplifier(amp) => {
                amp.input_gain_db = 0.0;
                if let Some(circuit) = &mut amp.circuit {
                    circuit.solver_rate = CircuitSolverRate::default();
                }
            }
            HarmonicsDeviceKind::Load { sections } => {
                sections.clear();
                for jack in &mut device.inputs {
                    jack.impedance = LoadRef::Resistor { ohm: 0.0 };
                }
            }
            _ => {}
        }
    }
    shape
}

/// A circuit saved at a fixed tier below its floor runs at Auto, which
/// never goes below the floor ([`audivane_protocol::CircuitModel::min_solver_rate`]).
fn raise_to_floor(config: &mut HarmonicsConfig, at: &str) -> bool {
    let mut changed = false;
    for device in &mut config.devices {
        let HarmonicsDeviceKind::Amplifier(amp) = &mut device.kind else {
            continue;
        };
        let Some(circuit) = amp.circuit.as_deref_mut() else {
            continue;
        };
        let floor = circuit.model.min_solver_rate();
        if let (Some(tier), Some(minimum)) = (circuit.solver_rate.fixed_rank(), floor.fixed_rank())
            && tier < minimum
        {
            note(
                at,
                &format!(
                    "device {:?}: the {} runs at {} or higher; its {} solver tier is now Auto",
                    device.id,
                    circuit.model.label(),
                    floor.label(),
                    circuit.solver_rate.label(),
                ),
            );
            circuit.solver_rate = CircuitSolverRate::Auto;
            changed = true;
        }
    }
    changed
}

pub(super) fn migrate_config(config: &mut Value) -> bool {
    let legacy_a = config
        .pointer("/chain/harmonics")
        .cloned()
        .unwrap_or(Value::Null);
    let mut changed = false;
    for path in ["/chain", "/ab/b/chain", "/ab/chain_b"] {
        let Some(chain) = config.pointer_mut(path) else {
            continue;
        };
        changed |= match migrate_chain(chain, path) {
            Ok(changed) => changed,
            Err(err) => {
                note(path, &format!("skipping Harmonics ({err})"));
                chain.as_object_mut().unwrap().remove("harmonics");
                true
            }
        };
    }
    let new_a = config
        .pointer("/chain/harmonics")
        .cloned()
        .unwrap_or(Value::Null);
    if let Some(patch) = config.pointer_mut("/ab/b/patch") {
        changed |= migrate_patch(patch, &legacy_a, &new_a, "ab.b.patch");
    }
    if let Some(followers) = config
        .pointer_mut("/outputs/followers")
        .and_then(Value::as_array_mut)
    {
        for (index, follower) in followers.iter_mut().enumerate() {
            if let Some(patch) = follower.get_mut("chain_patch") {
                changed |= migrate_patch(
                    patch,
                    &legacy_a,
                    &new_a,
                    &format!("outputs.followers[{index}].chain_patch"),
                );
                changed |= drop_follower_delta(patch, index);
            }
        }
    }
    changed
}

/// A follower no longer inherits the master's Harmonics path, so a patch
/// that only edited that path (no devices of its own) has nothing left to
/// edit: it is dropped, logged.
fn drop_follower_delta(patch: &mut Value, index: usize) -> bool {
    let Some(object) = patch.as_object_mut() else {
        return false;
    };
    let delta = object
        .get("harmonics")
        .is_some_and(|h| h.is_object() && h.get("devices").is_none());
    if delta {
        object.remove("harmonics");
        note(
            &format!("outputs.followers[{index}].chain_patch"),
            "dropping its Harmonics edit (a follower plays no Harmonics unless its patch gives it a path of its own)",
        );
    }
    delta
}

fn migrate_patch(patch: &mut Value, legacy_a: &Value, new_a: &Value, at: &str) -> bool {
    let Some(object) = patch.as_object_mut() else {
        return false;
    };
    let Some(edit) = object.get_mut("harmonics") else {
        return false;
    };
    if edit.is_null() {
        return false;
    }
    let mut merged = if edit.get("devices").is_some() || edit.get("edges").is_some() {
        new_a.clone()
    } else {
        legacy_a.clone()
    };
    crate::control::ab_side::merge(&mut merged, edit);
    let mut rewritten = json!({"harmonics": merged});
    match migrate_chain(&mut rewritten, at) {
        Ok(false) => false,
        Ok(true) => {
            let mut delta = merge_delta(new_a, &rewritten["harmonics"]);
            if LEGACY_FIELDS.iter().any(|field| edit.get(*field).is_some()) {
                // Devices and edges change together. Retain a structural
                // override even if its old values happened to match A.
                delta["devices"] = rewritten["harmonics"]["devices"].clone();
                delta["edges"] = rewritten["harmonics"]["edges"].clone();
            }
            // An explicit toggle continues to override A even if A had the same value.
            for key in ["enabled", "dc_block"] {
                if edit.get(key).is_some() {
                    delta[key] = rewritten["harmonics"][key].clone();
                }
            }
            if delta.as_object().is_some_and(Map::is_empty) {
                object.remove("harmonics");
            } else {
                *edit = delta;
            }
            true
        }
        Err(err) => {
            note(at, &format!("skipping Harmonics override ({err})"));
            object.remove("harmonics");
            true
        }
    }
}

fn merge_delta(base: &Value, target: &Value) -> Value {
    let (Some(base), Some(target)) = (base.as_object(), target.as_object()) else {
        return target.clone();
    };
    let mut patch = Map::new();
    for (key, value) in target {
        match base.get(key) {
            Some(old) if old == value => {}
            Some(old) => {
                patch.insert(key.clone(), merge_delta(old, value));
            }
            None => {
                patch.insert(key.clone(), value.clone());
            }
        }
    }
    for key in base.keys().filter(|key| !target.contains_key(*key)) {
        patch.insert(key.clone(), Value::Null);
    }
    Value::Object(patch)
}

/// Disk-only intermediate before lowering to typed graph jacks and edges.
struct SavedWiring {
    enabled: bool,
    dc_block: bool,
    source_peak: Option<f64>,
    output_peak: Option<f64>,
    volume: usize,
    devices: Vec<OrderedDevice>,
}

enum OrderedDevice {
    Fitted {
        layers: Vec<Value>,
        output: Option<OutputStage>,
        alternative: Option<Box<SavedCircuit>>,
    },
    Circuit(Box<CircuitDevice>),
}

struct CircuitDevice {
    model: Value,
    preset: Option<String>,
    solver_rate: Option<CircuitSolverRate>,
    input_network: Option<SeInputNetwork>,
    fit: Option<SavedFit>,
    load: Option<LoadRef>,
    loss_db: Option<f64>,
}

impl From<SavedInsert> for CircuitDevice {
    fn from(insert: SavedInsert) -> Self {
        Self {
            model: insert.model,
            preset: insert.preset,
            solver_rate: None,
            input_network: None,
            fit: insert.approximation,
            load: insert.load,
            loss_db: insert.loss_db,
        }
    }
}

impl CircuitDevice {
    fn line_load(&self) -> Option<f64> {
        if self.model["kind"] == "line_stage" && self.model["load"]["kind"] == "resistor" {
            self.model["load"]["ohm"].as_f64()
        } else {
            None
        }
    }

    fn active_fit(&self) -> Option<&SavedFit> {
        self.fit.as_ref().filter(|fit| fit.active)
    }

    fn has_power_output(&self) -> bool {
        if let Some(fit) = self.active_fit() {
            fit.output_stage
                .as_ref()
                .is_some_and(|network| network.enabled)
        } else {
            self.line_load().is_none()
        }
    }
}

impl SavedWiring {
    fn extract(saved: SavedStage, at: &str) -> Result<Self, String> {
        let SavedStage {
            enabled,
            dc_block,
            layers,
            output_stage,
            volume_position,
            circuit,
        } = saved;
        let mut path = Self {
            enabled,
            dc_block,
            source_peak: None,
            output_peak: None,
            volume: 0,
            devices: Vec::new(),
        };
        match circuit {
            Some(circuit) if circuit.active => {
                path.extract_circuits(circuit, layers, output_stage, volume_position, at)?
            }
            alternative => {
                path.extract_fitted(layers, output_stage, volume_position, alternative, at)?
            }
        }
        Ok(path)
    }

    fn extract_fitted(
        &mut self,
        layers: Vec<Value>,
        output: Option<OutputStage>,
        volume: Option<SavedVolume>,
        mut alternative: Option<SavedCircuit>,
        at: &str,
    ) -> Result<(), String> {
        let mut volume = volume.map_or_else(
            || {
                layers
                    .iter()
                    .position(follows_by_kind)
                    .unwrap_or(layers.len())
            },
            |volume| volume.first_following,
        );
        if volume > layers.len() {
            return Err("volume is outside the fitted path".into());
        }
        volume = keep_supply_together(layers.iter(), 0..layers.len(), volume, at);
        let mut spans = Spans::new(self, volume, at);
        let output_active = output.as_ref().filter(|stage| stage.enabled);
        let mut promoted_set = false;
        for (index, layer) in layers.into_iter().enumerate() {
            if !is_rectified(&layer) {
                spans.layer(index, index, layer);
                continue;
            }
            if layer.get("enabled").and_then(Value::as_bool) == Some(false) {
                note(at, "omitting a bypassed rectified SET layer");
                continue;
            }
            if promoted_set {
                return Err("multiple rectified SET layers share one termination".into());
            }
            let mut model = layer["model"].clone();
            tag_circuit(&mut model, "se_triode")?;
            let same_circuit = alternative.as_ref().is_some_and(|amp| amp.model == model);
            let matching = if same_circuit {
                alternative.take()
            } else {
                None
            };
            spans.circuit(
                index,
                CircuitDevice {
                    model,
                    preset: matching.as_ref().and_then(|amp| amp.preset.clone()),
                    solver_rate: matching.and_then(|amp| amp.solver_rate),
                    input_network: None,
                    fit: None,
                    load: output.as_ref().map(OutputStage::load_ref),
                    loss_db: None,
                },
            );
            promoted_set = true;
        }
        let output = if promoted_set {
            if output_active.is_some() {
                note(
                    at,
                    "collapsing the separate network onto the rectified SET's load",
                );
            }
            None
        } else {
            output.filter(|stage| stage.enabled)
        };
        spans.flush(output);
        if let Some(alternative) = alternative {
            spans.retain_fitted_alternative(alternative);
        }
        Ok(())
    }

    fn extract_circuits(
        &mut self,
        circuit: SavedCircuit,
        layers: Vec<Value>,
        output: Option<OutputStage>,
        volume: Option<SavedVolume>,
        at: &str,
    ) -> Result<(), String> {
        let SavedCircuit {
            preset,
            model,
            solver_rate,
            line_input,
            input_network,
            input,
            approximation,
            ..
        } = circuit;
        let had_path = input.is_some();
        let SavedPath {
            layers: before,
            line_inserts,
            circuit_inserts,
            after_layers: after,
            after_output_stage,
            terminal_enabled,
            terminal_loss_db,
            jack_v_peak,
            output_v_peak,
            output_load,
            volume_position,
        } = input.unwrap_or_default();
        let before_count = before.len();
        let mut inserts = line_inserts;
        for insert in inserts.iter_mut().filter(|insert| insert.enabled) {
            tag_circuit(&mut insert.model, "line_stage")?;
        }
        inserts.extend(circuit_inserts);
        inserts.sort_by_key(|insert| (insert.before_layer, insert.order.unwrap_or(0)));
        if inserts
            .iter()
            .any(|insert| insert.before_layer > before_count)
        {
            return Err("a circuit insert is outside the input path".into());
        }
        let terminal_index = before_count + inserts.len();
        let default_volume = if terminal_enabled {
            terminal_index
        } else {
            inserts
                .iter()
                .enumerate()
                .rfind(|(_, insert)| insert.enabled)
                .map_or(terminal_index, |(i, insert)| i + insert.before_layer)
        };
        let volume = if had_path { volume_position } else { volume }
            .map_or(default_volume, |volume| volume.first_following);
        if volume > terminal_index + 1 + after.len() {
            return Err("volume is outside the circuit path".into());
        }
        let mut input_inserts = inserts.iter().peekable();
        let mut preceding_inserts = 0;
        let ordinals = (0..before_count)
            .map(|slot| {
                while input_inserts
                    .next_if(|insert| insert.before_layer <= slot)
                    .is_some()
                {
                    preceding_inserts += 1;
                }
                slot + preceding_inserts
            })
            .chain(terminal_index + 1..terminal_index + 1 + after.len());
        let volume = keep_supply_together(before.iter().chain(&after), ordinals, volume, at);
        self.source_peak = jack_v_peak;
        self.output_peak = output_v_peak;
        let mut spans = Spans::new(self, volume, at);
        let mut inserts = inserts.into_iter().peekable();
        let mut ordinal = 0;
        let mut before = before.into_iter();
        for slot in 0..=before_count {
            while let Some(insert) = inserts.next_if(|insert| insert.before_layer == slot) {
                if insert.enabled {
                    spans.circuit(ordinal, insert.into());
                } else {
                    note(at, "omitting a bypassed circuit insert");
                }
                ordinal += 1;
            }
            if let Some(layer) = before.next() {
                spans.layer(ordinal, slot, layer);
                ordinal += 1;
            }
        }

        let after_output = after_output_stage.filter(|stage| stage.enabled);
        if terminal_enabled {
            let coupled_input = line_input.is_some();
            if let Some(line) = line_input {
                let mut line_model = line;
                tag_circuit(&mut line_model, "line_stage")?;
                spans.circuit(
                    ordinal,
                    CircuitDevice {
                        model: line_model,
                        preset: None,
                        solver_rate,
                        input_network: None,
                        fit: None,
                        load: None,
                        loss_db: None,
                    },
                );
            }
            let local_output = approximation
                .as_ref()
                .and_then(|fit| fit.output_stage.as_ref());
            let load = after_output
                .is_none()
                .then(|| output_load.clone())
                .flatten()
                .or_else(|| output.as_ref().or(local_output).map(OutputStage::load_ref));
            let fit = approximation.or_else(|| {
                // The old parallel Layers setup can serve as this amp's
                // second model only if it described this same single box.
                if terminal_index != 0
                    || coupled_input
                    || !after.is_empty()
                    || layers.iter().any(is_rectified)
                {
                    if !layers.is_empty() {
                        note(at, "omitting the inactive whole-path layer setup");
                    }
                    return None;
                }
                (!layers.is_empty() || output.as_ref().is_some_and(|stage| stage.enabled)).then(
                    || SavedFit {
                        active: false,
                        layers,
                        output_stage: output.clone(),
                    },
                )
            });
            spans.circuit(
                ordinal,
                CircuitDevice {
                    model,
                    preset,
                    solver_rate,
                    input_network,
                    fit,
                    load,
                    loss_db: terminal_loss_db,
                },
            );
        } else {
            note(at, "omitting the bypassed terminal circuit");
        }

        // A stage-wide network was commonly redundant with the last
        // amplifier's own parts. Keep its load selection at that amplifier.
        let last_amp = spans.last_circuit_mut();
        let mut network = after_output;
        if let Some(amp) = last_amp.filter(|amp| amp.has_power_output()) {
            if let Some(duplicate) = network.take() {
                amp.load = Some(output_load.unwrap_or_else(|| duplicate.load_ref()));
                note(
                    at,
                    "collapsing the trailing network onto the power amplifier's load",
                );
            } else if let Some(load) = output_load {
                amp.load = Some(load);
            }
        } else if let (Some(network), Some(load)) = (&mut network, output_load) {
            network.load = Some(load);
        }
        for (i, layer) in after.into_iter().enumerate() {
            spans.layer(terminal_index + 1 + i, before_count + i, layer);
        }
        spans.flush(network);
        Ok(())
    }
}

fn tag_circuit(model: &mut Value, kind: &str) -> Result<(), String> {
    let fields = model
        .as_object_mut()
        .ok_or_else(|| format!("legacy {kind} circuit must be a JSON object"))?;
    fields.insert("kind".into(), kind.into());
    Ok(())
}

fn is_rectified(layer: &Value) -> bool {
    layer["kind"] == "rectified_set"
}

fn follows_by_kind(layer: &Value) -> bool {
    matches!(
        layer.get("kind").and_then(Value::as_str),
        Some("chebyshev" | "rectified_set")
    ) || layer
        .pointer("/follow_output/enabled")
        .is_some_and(|on| on == true)
}

fn supply_donor(layer: &Value) -> Option<usize> {
    layer
        .pointer("/shared_supply/donor_layer")?
        .as_u64()?
        .try_into()
        .ok()
}

fn keep_supply_together<'a>(
    layers: impl Iterator<Item = &'a Value>,
    ordinals: impl Iterator<Item = usize>,
    volume: usize,
    at: &str,
) -> usize {
    let ordinals: Vec<_> = ordinals.collect();
    let groups: Vec<_> = layers
        .zip(&ordinals)
        .filter_map(|(layer, &receiver)| {
            let donor = *ordinals.get(supply_donor(layer)?)?;
            Some(receiver.min(donor)..=receiver.max(donor))
        })
        .collect();
    let mut boundary = volume;
    while let Some(first) = groups
        .iter()
        .filter(|group| *group.start() < boundary && boundary <= *group.end())
        .map(|group| *group.start())
        .min()
    {
        boundary = first;
    }
    if boundary != volume {
        note(
            at,
            "moving the volume before a fitted span to preserve its shared B+ supply",
        );
    }
    boundary
}

struct Spans<'a> {
    path: &'a mut SavedWiring,
    at: &'a str,
    volume: usize,
    found_volume: bool,
    layers: Vec<(usize, Value)>,
}

impl<'a> Spans<'a> {
    fn new(path: &'a mut SavedWiring, volume: usize, at: &'a str) -> Self {
        Self {
            path,
            at,
            volume,
            found_volume: false,
            layers: Vec::new(),
        }
    }

    fn mark_volume(&mut self, ordinal: usize) {
        if !self.found_volume && ordinal >= self.volume {
            self.flush(None);
            self.found_volume = true;
        }
    }

    fn layer(&mut self, ordinal: usize, layer_index: usize, layer: Value) {
        self.mark_volume(ordinal);
        self.layers.push((layer_index, layer));
    }

    fn circuit(&mut self, ordinal: usize, amp: CircuitDevice) {
        self.mark_volume(ordinal);
        self.flush(None);
        self.push(OrderedDevice::Circuit(Box::new(amp)));
    }

    fn push(&mut self, device: OrderedDevice) {
        if !self.found_volume {
            self.path.volume += 1;
        }
        self.path.devices.push(device);
    }

    fn flush(&mut self, output: Option<OutputStage>) {
        if self.layers.is_empty() && output.is_none() {
            return;
        }
        let indexes: Vec<_> = self.layers.iter().map(|(index, _)| *index).collect();
        let layers = std::mem::take(&mut self.layers)
            .into_iter()
            .map(|(_, mut layer)| {
                if let Some(donor) = supply_donor(&layer) {
                    if let Some(local) = indexes.iter().position(|index| *index == donor) {
                        layer["shared_supply"]["donor_layer"] = json!(local);
                    } else {
                        layer.as_object_mut().unwrap().remove("shared_supply");
                        note(
                            self.at,
                            "omitting a fitted supply link that crosses devices",
                        );
                    }
                }
                layer
            })
            .collect();
        self.push(OrderedDevice::Fitted {
            layers,
            output,
            alternative: None,
        });
    }

    fn last_circuit_mut(&mut self) -> Option<&mut CircuitDevice> {
        self.path
            .devices
            .iter_mut()
            .rev()
            .find_map(|device| match device {
                OrderedDevice::Circuit(amp) => Some(amp.as_mut()),
                OrderedDevice::Fitted { .. } => None,
            })
    }

    fn retain_fitted_alternative(&mut self, circuit: SavedCircuit) {
        let single_box = circuit.line_input.is_none()
            && circuit.input.as_ref().is_none_or(|path| {
                path.terminal_enabled
                    && path.layers.is_empty()
                    && path.after_layers.is_empty()
                    && path.line_inserts.is_empty()
                    && path.circuit_inserts.is_empty()
                    && path.after_output_stage.is_none()
            });
        if single_box
            && let [
                OrderedDevice::Fitted {
                    output,
                    alternative,
                    ..
                },
            ] = self.path.devices.as_mut_slice()
            && output.is_some() == circuit_model_is_power(&circuit.model)
        {
            *alternative = Some(Box::new(circuit));
        } else {
            note(
                self.at,
                "omitting an inactive circuit without a matching fitted device",
            );
        }
    }
}

fn circuit_model_is_power(model: &Value) -> bool {
    !(model["kind"] == "line_stage" && model["load"]["kind"] == "resistor")
}

fn convert(mut value: Value, at: &str) -> Result<Value, String> {
    if let Some(object) = value.as_object_mut() {
        strip_routing(object, at);
        super::store::migrate_legacy_harmonics(object);
        super::store::migrate_transformer_cores(object);
    }
    let saved = serde_json::from_value(value).map_err(|err| err.to_string())?;
    let mut migrated = SavedWiring::extract(saved, at)?.into_graph(at)?;
    if let Err(err) = validate_harmonics(at, &migrated) {
        let mut dropped = false;
        for device in &mut migrated.devices {
            if let HarmonicsDeviceKind::Amplifier(amp) = &mut device.kind {
                dropped |= match amp.active_model {
                    HarmonicsModelKind::Approximation => amp.circuit.take().is_some(),
                    HarmonicsModelKind::Circuit => amp.approximation.take().is_some(),
                };
            }
        }
        if !dropped || validate_harmonics(at, &migrated).is_err() {
            return Err(err);
        }
        note(
            at,
            &format!("omitting incompatible inactive amplifier models ({err})"),
        );
    }
    serde_json::to_value(migrated).map_err(|err| err.to_string())
}

fn strip_routing(object: &mut Map<String, Value>, at: &str) -> bool {
    let routing = object.remove("routing");
    if routing
        .as_ref()
        .is_some_and(|r| r == "parallel" || r == "series_makeup")
    {
        note(at, "legacy routing now runs in series");
    }
    routing.is_some()
}

fn fitted_model(
    layers: Vec<Value>,
    stage: Option<&OutputStage>,
    at: &str,
) -> Result<HarmonicsApproximation, String> {
    let mut layers = layers
        .into_iter()
        .map(serde_json::from_value::<HarmonicsLayer>)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|err| err.to_string())?;
    if stage.is_none() {
        for layer in &mut layers {
            if let HarmonicsLayer::Flux(layer) = layer
                && layer.follow_output.take().is_some()
            {
                note(
                    at,
                    "omitting a fitted core link with no local output network",
                );
            }
        }
    }
    Ok(HarmonicsApproximation {
        layers,
        output_network: stage.map(HarmonicsOutputNetwork::from_stage),
        // The legacy fit already owns its user-editable empirical sag.
        pp_supply: None,
        circuit_fit: None,
        input_gain_db: None,
        input_high_pass: None,
    })
}

fn circuit_model(
    mut model: Value,
    rate: Option<CircuitSolverRate>,
    input_network: Option<SeInputNetwork>,
) -> Result<Box<HarmonicsCircuitModel>, String> {
    upgrade_pp_model(&mut model)?;
    let model = serde_json::from_value(model).map_err(|err| err.to_string())?;
    Ok(Box::new(HarmonicsCircuitModel {
        model,
        solver_rate: rate.unwrap_or_default(),
        input_network,
    }))
}

fn default_power_load() -> LoadRef {
    LoadRef::Archetype {
        id: DEFAULT_LOAD.into(),
    }
}

impl OrderedDevice {
    fn into_amplifier(self, at: &str) -> Result<(HarmonicsAmplifier, LoadRef, f64, f64), String> {
        match self {
            Self::Fitted {
                layers,
                output,
                alternative,
            } => {
                let approximation = fitted_model(layers, output.as_ref(), at)?;
                let mut amp = HarmonicsAmplifier {
                    preset: None,
                    trim_db: 0.0,
                    input_gain_db: 0.0,
                    pot: Default::default(),
                    active_model: HarmonicsModelKind::Approximation,
                    circuit: None,
                    approximation: Some(approximation),
                };
                if let Some(circuit) = alternative {
                    amp.preset = circuit.preset;
                    amp.circuit = retain_alternative(
                        circuit_model(circuit.model, circuit.solver_rate, None),
                        at,
                    );
                }
                let load = output
                    .as_ref()
                    .map_or(line_load(LINE_OHM), OutputStage::load_ref);
                let ohm = output.as_ref().map_or(0.0, |stage| stage.source_ohm);
                Ok((amp, load, ohm, 0.0))
            }
            Self::Circuit(amp) => {
                let active_fit = amp.active_fit().is_some();
                let power = amp.has_power_output();
                let line_ohm = amp.line_load().unwrap_or(LINE_OHM);
                let circuit_matches = circuit_model_is_power(&amp.model) == power;
                let circuit = if !active_fit {
                    Some(circuit_model(
                        amp.model,
                        amp.solver_rate,
                        amp.input_network,
                    )?)
                } else if circuit_matches {
                    retain_alternative(
                        circuit_model(amp.model, amp.solver_rate, amp.input_network),
                        at,
                    )
                } else {
                    note(at, "omitting an inactive circuit with incompatible jacks");
                    None
                };
                let (approximation, ohm) = if let Some(fit) = amp.fit {
                    let network = fit.output_stage.as_ref().filter(|stage| stage.enabled);
                    let fitted =
                        if !fit.layers.iter().any(is_rectified) && network.is_some() == power {
                            fitted_model(fit.layers, network, at)
                        } else {
                            Err("fitted model contains incompatible wiring".into())
                        };
                    let approximation = if active_fit {
                        Some(fitted?)
                    } else {
                        retain_alternative(fitted, at)
                    };
                    let ohm = if approximation.is_some() {
                        network.map_or(0.0, |stage| stage.source_ohm)
                    } else {
                        0.0
                    };
                    (approximation, ohm)
                } else {
                    (None, 0.0)
                };
                let device = HarmonicsAmplifier {
                    preset: amp.preset,
                    trim_db: 0.0,
                    input_gain_db: 0.0,
                    pot: Default::default(),
                    active_model: if active_fit {
                        HarmonicsModelKind::Approximation
                    } else {
                        HarmonicsModelKind::Circuit
                    },
                    circuit,
                    approximation,
                };
                let load = if power {
                    amp.load.unwrap_or_else(default_power_load)
                } else {
                    line_load(line_ohm)
                };
                Ok((device, load, ohm, amp.loss_db.unwrap_or(0.0)))
            }
        }
    }
}

fn retain_alternative<T>(model: Result<T, String>, at: &str) -> Option<T> {
    model
        .map_err(|err| {
            note(
                at,
                &format!("omitting an unreadable inactive model ({err})"),
            )
        })
        .ok()
}

fn line_load(ohm: f64) -> LoadRef {
    LoadRef::Resistor { ohm }
}

fn migrated_input(
    level: HarmonicsJackLevel,
    impedance: LoadRef,
    nominal_peak_v: f64,
) -> HarmonicsInputJack {
    HarmonicsInputJack {
        level,
        impedance,
        nominal_peak_v,
        ..HarmonicsInputJack::line()
    }
}

fn migrated_output(
    level: HarmonicsJackLevel,
    impedance_ohm: f64,
    nominal_peak_v: f64,
) -> HarmonicsOutputJack {
    HarmonicsOutputJack {
        level,
        impedance_ohm,
        nominal_peak_v,
        ..HarmonicsOutputJack::line()
    }
}

fn line_connection(load: LoadRef, loss_db: f64, peak: f64, at: &str) -> (HarmonicsInputJack, f64) {
    let LoadRef::Resistor { ohm } = load else {
        unreachable!("line output's reference load is a resistor")
    };
    // A series pad and the remaining load make the same total
    // resistance at the upstream voltage stage's output jack.
    let target = ohm * 10.0_f64.powf(-loss_db / 20.0);
    let loaded = if target < 50.0 && ohm >= 50.0 {
        note(
            at,
            "limiting a legacy line pad to the supported minimum input impedance",
        );
        50.0
    } else {
        target
    };
    (
        migrated_input(HarmonicsJackLevel::Line, line_load(loaded), peak),
        ohm - loaded,
    )
}

impl SavedWiring {
    fn into_graph(self, at: &str) -> Result<HarmonicsConfig, String> {
        use HarmonicsJackLevel::{Line, Speaker};
        let line_peak = self.source_peak.unwrap_or(HARMONICS_LINE_PEAK_V);
        let mut devices = Vec::new();
        let mut pads = Vec::new();
        let mut pending = (Line, line_load(LINE_OHM), line_peak, 0.0);
        let count = self.devices.len();
        for (index, device) in self.devices.into_iter().enumerate() {
            let (level, mut load, peak, loss) = pending;
            if level == Line
                && let OrderedDevice::Circuit(amp) = &device
                && let Some(network) = amp.input_network
            {
                // The connected SET input's own grid leak was the actual
                // termination. Carry it on the jack as well as the model.
                load = line_load(network.leak_kohm * 1000.0);
            }
            let (input, series_ohm) = if level == Speaker {
                // Legacy buffered chaining put a local load on the power
                // amp and converted its loaded swing to the line reference.
                devices.push(HarmonicsDevice {
                    id: format!("pad-{index}"),
                    channels: HarmonicsChannelSpan::STEREO,
                    inputs: vec![migrated_input(Speaker, load, peak)],
                    outputs: vec![migrated_output(Line, 0.0, line_peak)],
                    kind: HarmonicsDeviceKind::LoadBox {
                        pad_db: (20.0 * (peak / line_peak).log10() + loss).max(0.0),
                    },
                });
                (migrated_input(Line, line_load(LINE_OHM), line_peak), 0.0)
            } else {
                line_connection(load, loss, line_peak, at)
            };
            let is_power = match &device {
                OrderedDevice::Fitted { output, .. } => output.is_some(),
                OrderedDevice::Circuit(amp) => amp.has_power_output(),
            };
            let (amp, load, ohm, loss) = device.into_amplifier(at)?;
            if !(0.0..=60.0).contains(&loss) {
                return Err("legacy attenuation must be between 0 and 60 dB".into());
            }
            let level = if is_power { Speaker } else { Line };
            let nominal_peak = if is_power && amp.active_model == HarmonicsModelKind::Circuit {
                POWER_PEAK_V
            } else {
                line_peak
            };
            let peak = if index + 1 == count {
                self.output_peak.unwrap_or(nominal_peak)
            } else {
                nominal_peak
            };
            let id = format!("amp-{index}");
            if series_ohm > 0.0 {
                pads.push((id.clone(), series_ohm));
            }
            devices.push(HarmonicsDevice {
                id,
                channels: HarmonicsChannelSpan::STEREO,
                inputs: vec![input],
                outputs: vec![migrated_output(level, ohm, peak)],
                kind: HarmonicsDeviceKind::Amplifier(Box::new(amp)),
            });
            pending = (level, load, peak, loss);
        }
        let (level, load, peak, loss) = pending;
        let (load, series_ohm) = if level == Speaker {
            // The old post-circuit digital trim did not change the load.
            // Express it in the terminal's output reference voltage.
            let reference = peak * 10.0_f64.powf(loss / 20.0);
            (migrated_input(Speaker, load, reference), 0.0)
        } else {
            line_connection(load, loss, peak, at)
        };
        if series_ohm > 0.0 {
            pads.push(("load".to_string(), series_ohm));
        }
        let mut config = HarmonicsConfig::linear(devices, load, line_peak);
        config.enabled = self.enabled;
        config.dc_block = self.dc_block;
        for (device, ohm) in pads {
            if let Some(edge) = config
                .edges
                .iter_mut()
                .find(|edge| edge.to.device == device)
            {
                edge.series_ohm = Some(ohm);
            }
        }
        Ok(config)
    }
}

/// The old solvers fixed B+ and the transformer. Leave the saved drive,
/// mismatch, screen feed and explicit mains frequency in place.
fn upgrade_pp_model(model: &mut Value) -> Result<(), String> {
    let triode = model["kind"] == "pp_triode";
    if !(triode || model["kind"] == "pp_pentode") || model.get("supply").is_some() {
        return Ok(());
    }
    let mut supply = if triode {
        PP_TRIODE_REFERENCE.supply
    } else {
        match model.get("rectifier").and_then(Value::as_str) {
            Some("tube") => PP_TUBE_SUPPLY,
            Some("silicon") => PP_SILICON_SUPPLY,
            _ => return Err("legacy PP pentode requires a silicon or tube rectifier".into()),
        }
    };
    let fields = model.as_object_mut().unwrap();
    fields.remove("rectifier");
    if let Some(hz) = fields.remove("mains_hz") {
        supply.mains_hz = serde_json::from_value(hz).map_err(|err| err.to_string())?;
    }
    fields.insert("supply".into(), json!(supply));
    if triode {
        fields
            .entry("bias_v")
            .or_insert(json!(PP_TRIODE_REFERENCE.bias_v));
    }
    fields
        .entry("transformer")
        .or_insert(json!(PP_OUTPUT_TRANSFORMER));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_saved_edit_drops_the_old_fit_measurements_once() {
        let system = audivane_protocol::harmonics_system("tube_output_stage").unwrap();
        let index = system
            .config
            .devices
            .iter()
            .position(|device| device.id == "line_stage")
            .unwrap();
        let mut chain = json!({ "harmonics": system.config });
        let calibration = format!("/harmonics/devices/{index}/approximation/circuit_fit");
        let fit = chain.pointer_mut(&calibration).unwrap();
        fit["limitations"] = json!([
            "These fitted parameters were edited. Fit from circuit to measure a new approximation."
        ]);
        fit["across_volume"] = json!(true);
        fit["across_volume_overdrive"] = json!(false);
        assert!(migrate_chain(&mut chain, "chain").unwrap());
        let fit = chain.pointer(&calibration).unwrap();
        assert_eq!(fit["edited"], true);
        assert!(fit.get("accuracy").is_none());
        assert!(fit.get("across_volume").is_none());
        assert!(fit.get("across_volume_clean").is_none());
        assert!(fit.get("across_volume_overdrive").is_none());
        assert!(!migrate_chain(&mut chain, "chain").unwrap());
    }

    #[test]
    fn a_saved_across_volume_claim_becomes_a_clean_claim() {
        let system = audivane_protocol::harmonics_system("tube_output_stage").unwrap();
        let index = system
            .config
            .devices
            .iter()
            .position(|device| device.id == "line_stage")
            .unwrap();
        let mut chain = json!({ "harmonics": system.config });
        let calibration = format!("/harmonics/devices/{index}/approximation/circuit_fit");
        let fit = chain
            .pointer_mut(&calibration)
            .unwrap()
            .as_object_mut()
            .unwrap();
        fit.remove("across_volume_clean");
        fit.insert("across_volume".into(), json!(true));
        assert!(migrate_chain(&mut chain, "chain").unwrap());
        let fit = chain.pointer(&calibration).unwrap();
        assert_eq!(fit["across_volume_clean"], true);
        assert!(fit.get("across_volume").is_none());
        assert!(fit.get("across_volume_overdrive").is_none());
        assert!(!migrate_chain(&mut chain, "chain").unwrap());
    }

    #[test]
    fn a_fit_saved_before_input_high_passes_gets_its_measured_corners() {
        let system = audivane_protocol::harmonics_system("tube_preamps_class_a").unwrap();
        let mut chain = json!({ "harmonics": system.config });
        let devices = chain["harmonics"]["devices"].as_array_mut().unwrap();
        let mut stripped = Vec::new();
        for (i, device) in devices.iter_mut().enumerate() {
            if let Some(fit) = device
                .pointer_mut("/approximation")
                .and_then(Value::as_object_mut)
                && let Some(corners) = fit.remove("input_high_pass")
            {
                stripped.push((i, corners));
            }
        }
        assert_eq!(stripped.len(), 3);
        // One fit of the power amp's circuit with a different hash still
        // matches on the circuit; one with no stock circuit gets the floor.
        let power = stripped.last().unwrap().0;
        chain["harmonics"]["devices"][power]["approximation"]["circuit_fit"]["source_hash"] =
            json!("v3-0000000000000000");
        let first = stripped[0].0;
        chain["harmonics"]["devices"][first]["circuit"]["model"]["plate_ohm"] = json!(9_900);
        chain["harmonics"]["devices"][first]["approximation"]["circuit_fit"]["source_hash"] =
            json!("v3-1111111111111111");
        assert!(migrate_chain(&mut chain, "chain").unwrap());
        for (i, corners) in &stripped {
            let got = chain
                .pointer(&format!(
                    "/harmonics/devices/{i}/approximation/input_high_pass"
                ))
                .unwrap();
            if *i == first {
                assert_eq!(
                    got,
                    &json!({ "corners_hz": [audivane_protocol::HARMONICS_INPUT_HIGH_PASS_FLOOR_HZ] })
                );
            } else {
                assert_eq!(got, corners);
            }
        }
        assert!(!migrate_chain(&mut chain, "chain").unwrap());
        // A fit not made from a circuit keeps none.
        let system = audivane_protocol::harmonics_system("class_d_amp").unwrap();
        let mut chain = json!({ "harmonics": system.config });
        assert!(!migrate_chain(&mut chain, "chain").unwrap());
    }

    /// A current fit behind an active upstream Approximation stays current
    /// when migration adds the upstream device's corners: the drive key
    /// leaves an upstream input high-pass out.
    #[test]
    fn migrated_corners_upstream_keep_a_current_fit_current() {
        use audivane_dsp_core::harmonics::fit::circuit_fit_hash;
        use audivane_protocol::{HarmonicsConfig, HarmonicsDeviceKind, HarmonicsModelKind};

        let mut config = audivane_protocol::harmonics_system("tube_preamps_class_a")
            .unwrap()
            .to_config();
        let mut ids = Vec::new();
        for device in &mut config.devices {
            if let HarmonicsDeviceKind::Amplifier(amp) = &mut device.kind {
                amp.active_model = HarmonicsModelKind::Approximation;
                amp.approximation.as_mut().unwrap().input_high_pass = None;
                ids.push(device.id.clone());
            }
        }
        assert_eq!(ids.len(), 3);
        // Saved before the corners, each fit current for this graph.
        for id in &ids {
            let hash = circuit_fit_hash(&config, id).unwrap();
            let device = config.devices.iter_mut().find(|d| &d.id == id).unwrap();
            let HarmonicsDeviceKind::Amplifier(amp) = &mut device.kind else {
                unreachable!()
            };
            let fit = amp.approximation.as_mut().unwrap();
            fit.circuit_fit.as_mut().unwrap().source_hash = hash;
        }
        let mut chain = json!({ "harmonics": config });
        assert!(migrate_chain(&mut chain, "chain").unwrap());
        let migrated: HarmonicsConfig = serde_json::from_value(chain["harmonics"].clone()).unwrap();
        for id in &ids {
            let device = migrated.devices.iter().find(|d| &d.id == id).unwrap();
            let HarmonicsDeviceKind::Amplifier(amp) = &device.kind else {
                unreachable!()
            };
            let fit = amp.approximation.as_ref().unwrap();
            assert!(fit.input_high_pass.is_some(), "{id}");
            assert_eq!(
                circuit_fit_hash(&migrated, id).unwrap(),
                fit.circuit_fit.as_ref().unwrap().source_hash,
                "{id}"
            );
        }
    }

    /// A stock system as saved before the calibration rules: a Volume
    /// device after the Source, no input gains, other nominals.
    fn old_copy(system: &audivane_protocol::HarmonicsSystem) -> Value {
        let mut value = serde_json::to_value(&system.config).unwrap();
        let first = value["edges"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|edge| edge["from"]["device"] == "source")
            .unwrap();
        let to = std::mem::replace(&mut first["to"], json!({"device": "volume", "jack": "in"}));
        value["edges"]
            .as_array_mut()
            .unwrap()
            .push(json!({"from": {"device": "volume", "jack": "out"}, "to": to}));
        for device in value["devices"].as_array_mut().unwrap() {
            device.as_object_mut().unwrap().remove("input_gain_db");
            if device["kind"] == "source" {
                continue;
            }
            for jacks in ["inputs", "outputs"] {
                for jack in device[jacks].as_array_mut().unwrap() {
                    jack["nominal_peak_v"] =
                        (jack["nominal_peak_v"].as_f64().unwrap() * 0.7).into();
                }
            }
        }
        value["devices"].as_array_mut().unwrap().push(json!({
            "id": "volume", "channels": {"first": 0, "count": 2},
            "inputs": [{"id": "in", "level": "line", "impedance": {"kind": "resistor", "ohm": 100000}, "nominal_peak_v": 2.83}],
            "outputs": [{"id": "out", "level": "line", "impedance_ohm": 0, "nominal_peak_v": 4.35}],
            "kind": "volume",
        }));
        value
    }

    #[test]
    fn a_saved_stock_copy_resets_to_stock_keeping_load_and_volume_settings() {
        for system in audivane_protocol::harmonics_systems() {
            let mut saved = old_copy(system);
            saved["enabled"] = false.into();
            saved["amp_gain"] = "plus3".into();
            saved["volume_position"] = json!({"kind": "pot", "ohm": 10000});
            for device in saved["devices"].as_array_mut().unwrap() {
                if let Some(circuit) = device.get_mut("circuit") {
                    circuit["solver_rate"] = "auto".into();
                }
            }
            let load = saved["devices"]
                .as_array_mut()
                .unwrap()
                .iter_mut()
                .find(|device| device["kind"] == "load")
                .unwrap();
            let ohm = if load["inputs"][0]["level"] == "speaker" {
                6.0
            } else {
                47_000.0
            };
            load["inputs"][0]["impedance"] = json!({"kind": "resistor", "ohm": ohm});
            let mut chain = json!({"harmonics": saved});
            assert!(migrate_chain(&mut chain, "chain").unwrap(), "{}", system.id);
            let migrated: HarmonicsConfig =
                serde_json::from_value(chain["harmonics"].clone()).unwrap();
            let mut expected = system.config.clone();
            expected.enabled = false;
            expected.amp_gain = audivane_protocol::AmpGain::Plus3;
            expected.volume_position = HarmonicsVolumePosition::Pot {
                ohm: 10_000.0,
                taper: Default::default(),
            };
            for device in &mut expected.devices {
                match &mut device.kind {
                    HarmonicsDeviceKind::Load { .. } => {
                        device.inputs[0].impedance = LoadRef::Resistor { ohm };
                    }
                    HarmonicsDeviceKind::Amplifier(amp) => {
                        if let Some(circuit) = &mut amp.circuit {
                            circuit.solver_rate = CircuitSolverRate::Auto;
                        }
                    }
                    _ => {}
                }
            }
            assert_eq!(migrated, expected, "{}", system.id);
        }
        // An edited copy stays as saved (only the Volume device goes).
        let system = audivane_protocol::harmonics_system("set_amp").unwrap();
        let mut saved = old_copy(system);
        saved["dc_block"] = false.into();
        let mut chain = json!({"harmonics": saved});
        migrate_chain(&mut chain, "chain").unwrap();
        let migrated: HarmonicsConfig = serde_json::from_value(chain["harmonics"].clone()).unwrap();
        assert_ne!(stock_shape(&migrated), stock_shape(&system.config));
        assert!(!migrated.dc_block);
        // A path saved after the rules (no Volume device) never resets.
        let mut edited = system.config.clone();
        edited.devices[1].inputs[0].nominal_peak_v = 1.0;
        let mut chain = json!({"harmonics": edited});
        assert!(!migrate_chain(&mut chain, "chain").unwrap());
    }
    use crate::control::config::store::{ConfigStore, parse_migrating};
    use audivane_protocol::HarmonicsVolumePosition;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn config_writes_back_harmonics_for_main_ab_and_followers() {
        let dir = std::env::temp_dir().join(format!(
            "avdsp-wiring-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
        ));
        fs::create_dir_all(&dir).unwrap();
        let store = ConfigStore::new(dir.join("config.json"));
        let chart = json!({
            "routing": "parallel",
            "dc_block": false,
            "drive_follows_volume": {"reference_db": -23.0},
            "volume_position": {"first_following": 1},
            "layers": [
                {"kind": "chebyshev", "levels_db": [-50, null, null, null, null, null, null, null]},
                {"kind": "chebyshev", "levels_db": [-60, null, null, null, null, null, null, null],
                 "shared_supply": {"donor_layer": 0, "rc_ms": 5.0}},
            ],
        });
        assert!(serde_json::from_value::<HarmonicsConfig>(chart.clone()).is_err());
        let old = json!({
            "version": 1,
            "config": {
                "device": "hw:0,0",
                "chain": {"harmonics": chart},
                "ab": {
                    "label": "Compare",
                    "b": {"patch": {"harmonics": {"enabled": false}}},
                    "chain_b": {"harmonics": "broken old cache"}
                },
                "outputs": {"followers": [
                    {"device": "hw:1,0", "chain_patch": {
                        "harmonics": {"dc_block": true, "drive_follows_volume": null},
                        "eq": null
                    }}
                ]}
            }
        });
        fs::write(store.path(), serde_json::to_vec(&old).unwrap()).unwrap();

        let loaded = store.load().config;
        let main = loaded.chain.harmonics.as_ref().unwrap();
        assert!(!main.dc_block);
        // The drive follow is gone: the knob sits at the Volume device.
        assert!(
            !serde_json::to_value(main)
                .unwrap()
                .as_object()
                .unwrap()
                .contains_key("drive_follows_volume")
        );
        // No Volume device: the volume is digital.
        assert_eq!(main.volume_position, HarmonicsVolumePosition::Digital);
        let fitted = main.devices[1].active_approximation().unwrap();
        assert_eq!(main.devices[1].channels, HarmonicsChannelSpan::STEREO);
        let HarmonicsLayer::Chebyshev(receiver) = &fitted.layers[1] else {
            panic!("shared supply must stay inside a stereo fitted span");
        };
        assert_eq!(receiver.shared_supply.unwrap().donor_layer, 0);
        let ab = loaded.ab.as_ref().unwrap();
        assert_eq!(ab.label.as_deref(), Some("Compare"));
        assert!(!ab.chain_b.harmonics.as_ref().unwrap().enabled);
        let follower = &loaded.outputs.followers[0];
        let follower_chain = crate::control::follower_chain::chain(&loaded, follower, 0).unwrap();
        // A follower never inherits the master's Harmonics path: its old
        // edit of that path is dropped.
        assert!(follower_chain.harmonics.is_none());
        assert!(
            follower
                .chain_patch
                .as_ref()
                .unwrap()
                .get("harmonics")
                .is_none()
        );
        assert_eq!(follower.chain_patch.as_ref().unwrap()["eq"], Value::Null);

        let saved = fs::read_to_string(store.path()).unwrap();
        let (reopened, _, migrated) = parse_migrating(&saved).unwrap();
        assert!(!migrated);
        assert_eq!(reopened.chain.harmonics, loaded.chain.harmonics);
        assert_eq!(reopened.ab.unwrap().b, ab.b);
        assert!(!saved.contains("\"routing\": \"parallel\""));
        fs::remove_dir_all(dir).unwrap();

        // A saved PP model keeps its controls and takes the parts it lacks, once.
        {
            let mut model = json!({
                "kind": "pp_pentode",
                "rectifier": "tube",
                "mains_hz": 50.0,
                "screen_feed_ohm": 1750.0
            });
            upgrade_pp_model(&mut model).unwrap();
            let audivane_protocol::CircuitModel::PpPentode(circuit) =
                serde_json::from_value(model.clone()).unwrap()
            else {
                panic!("expected the saved PP pentode");
            };
            assert_eq!(circuit.supply.mains_hz, Some(50.0));
            assert_eq!(circuit.supply.rectifier, PP_TUBE_SUPPLY.rectifier);
            assert_eq!(circuit.screen_feed_ohm, 1750.0);
            assert_eq!(circuit.transformer, PP_OUTPUT_TRANSFORMER);
            let before = model.clone();
            upgrade_pp_model(&mut model).unwrap();
            assert_eq!(model, before);
        }

        // A tier saved below a circuit's floor migrates to Auto; one at its floor stays.
        {
            let mut config = audivane_protocol::harmonics_system("class_ab_ss_amp")
                .unwrap()
                .to_config();
            for circuit in config.active_circuits_mut() {
                circuit.solver_rate = CircuitSolverRate::Low;
            }
            let mut chain = json!({ "harmonics": serde_json::to_value(&config).unwrap() });
            assert_eq!(migrate_chain(&mut chain, "chain"), Ok(true));
            let migrated: HarmonicsConfig =
                serde_json::from_value(chain["harmonics"].clone()).unwrap();
            let rates: Vec<_> = migrated
                .active_circuits()
                .map(|(_, c)| c.solver_rate)
                .collect();
            assert!(!rates.is_empty());
            assert!(
                rates.iter().all(|&r| r == CircuitSolverRate::Auto),
                "{rates:?}"
            );
            assert_eq!(migrate_chain(&mut chain, "chain"), Ok(false));

            // A circuit whose floor is Low keeps its Low tier.
            let mut triode = audivane_protocol::harmonics_systems()
                .iter()
                .map(|s| s.to_config())
                .find(|c| {
                    c.active_circuits().next().is_some()
                        && c.active_circuits()
                            .all(|(_, m)| m.model.min_solver_rate() == CircuitSolverRate::Low)
                })
                .unwrap();
            for circuit in triode.active_circuits_mut() {
                circuit.solver_rate = CircuitSolverRate::Low;
            }
            let mut chain = json!({ "harmonics": serde_json::to_value(&triode).unwrap() });
            assert_eq!(migrate_chain(&mut chain, "chain"), Ok(false));
        }

        // Old transformer cores take the new core.
        {
            use crate::control::config::store::migrate_transformer_cores;
            use audivane_protocol::{FluxOutputLink, HarmonicsLayer, harmonics_preset};
            use serde_json::json;

            let preset_core = |id: &str| json!(harmonics_preset(id).unwrap().to_layer());
            // A chart started from a system keeps its edited layer and output stage.
            // The obsolete core takes the layer preset's settings and stays off.
            let mut h = serde_json::json!({
                "system": "set_amp",
                "layers": [
                    {"kind": "chebyshev", "preset": "se_triode_driver", "enabled": false,
                     "levels_db": [-50.0, null, null, null, null, null, null, null]},
                    {"kind": "flux", "preset": "output_transformer", "enabled": false, "corner_hz": 398.0,
                     "max_boost_db": 26.0, "target_h3_db": -26.0, "calibration_hz": 20.0}
                ],
                "output_stage": {"preset": "set_triode", "enabled": false, "source_ohm": 3.5,
                                 "nominal_ohm": 8.0, "low_hz": 15.0,
                                 "load": {"kind": "archetype", "id": "sealed_2way_8"}}
            });
            let before = h.clone();
            assert!(migrate_transformer_cores(h.as_object_mut().unwrap()));
            let mut core = preset_core("output_transformer");
            core["enabled"] = serde_json::json!(false);
            assert_eq!(h["layers"][1], core);
            assert_eq!(h["layers"][0], before["layers"][0]);
            assert_eq!(h["output_stage"], before["output_stage"]);
            // Once only.
            assert!(!migrate_transformer_cores(h.as_object_mut().unwrap()));

            // The output stage takes its new numbers only where it still holds
            // the old ones.
            let mut h = serde_json::json!({
                "system": "pp_triode_amp",
                "layers": [
                    {"kind": "chebyshev", "preset": "pp_triode", "levels_db": [-66.0, -36.2]},
                    {"kind": "flux", "preset": "pp_output_transformer", "enabled": true, "corner_hz": 158.5,
                     "max_boost_db": 24.0, "target_h3_db": -48.0, "calibration_hz": 22.0,
                     "follow_output": {"enabled": true, "power_ratio": 2.2, "headroom_db": 4.0}}
                ],
                "output_stage": {"preset": "pp_triode", "source_ohm": 2.5, "nominal_ohm": 8.0, "low_hz": 10.0}
            });
            assert!(migrate_transformer_cores(h.as_object_mut().unwrap()));
            let mut core = preset_core("pp_output_transformer");
            let ratio = core
                .pointer("/follow_output/power_ratio")
                .and_then(serde_json::Value::as_f64)
                .unwrap_or(FluxOutputLink::default().power_ratio);
            core["enabled"] = json!(true);
            core["follow_output"] =
                json!({"enabled": true, "power_ratio": ratio, "headroom_db": 4.0});
            assert_eq!(h["layers"][1], core);
            assert_eq!(h["output_stage"]["low_hz"], 5.0);
            assert_eq!(h["output_stage"]["source_ohm"], 2.5);

            // The shipped one-layer layout carried the transformer rise in its
            // tilt. The user-edited version with a different tilt stays as saved.
            for id in ["pp_amp", "pp_amp_tube_rectifier"] {
                let legacy = json!({
                    "system": id,
                    "layers": [{
                        "kind": "chebyshev", "preset": "pp_pentode_feedback",
                        "levels_db": [-52.0, -39.0], "tilt": {"low": {"hz": 45.0, "db": 12.0}}
                    }],
                    "output_stage": {"preset": "pp_feedback", "source_ohm": 0.8, "nominal_ohm": 8.0}
                });
                let mut edited = legacy.clone();
                edited["layers"][0]["tilt"]["low"]["db"] = json!(6.0);
                assert!(!migrate_transformer_cores(edited.as_object_mut().unwrap()));

                let mut old = legacy.clone();
                assert!(migrate_transformer_cores(old.as_object_mut().unwrap()));
                let mut expected_layer = legacy["layers"][0].clone();
                expected_layer["tilt"]["low"]["db"] = json!(0.0);
                assert_eq!(
                    old["layers"],
                    json!([expected_layer, preset_core("pp_output_transformer")])
                );
                assert_eq!(old["output_stage"]["source_ohm"], 2.0);
                assert_eq!(
                    old["output_stage"]["feedback"],
                    json!({"db": 14.0, "open_loop_low_hz": 6.0})
                );
                assert!(!migrate_transformer_cores(old.as_object_mut().unwrap()));
            }

            // Built by hand: the layer takes its preset, keeping on/off and the
            // link's switch and headroom (the ratio the preset's or the default).
            let mut h = serde_json::json!({
                "layers": [
                    {"kind": "flux", "preset": "pp_output_transformer", "enabled": false,
                     "corner_hz": 219.0, "max_boost_db": 24.0, "target_h3_db": -32.0,
                     "calibration_hz": 20.0,
                     "follow_output": {"enabled": true, "power_ratio": 2.2, "headroom_db": 3.0}},
                    {"kind": "flux", "preset": "tape", "corner_hz": 100.0, "max_boost_db": 24.0,
                     "target_h3_db": -40.0, "calibration_hz": 40.0}
                ]
            });
            let tape = h["layers"][1].clone();
            assert!(migrate_transformer_cores(h.as_object_mut().unwrap()));
            let layer: HarmonicsLayer = serde_json::from_value(h["layers"][0].clone()).unwrap();
            let HarmonicsLayer::Flux(f) = layer else {
                panic!("flux");
            };
            assert!(!f.enabled && f.transformer.is_some());
            let link = f.follow_output.unwrap();
            assert!(link.enabled);
            assert_eq!(link.headroom_db, 3.0);
            let preset = harmonics_preset("pp_output_transformer").unwrap();
            let HarmonicsLayer::Flux(p) = preset.to_layer() else {
                panic!("flux preset");
            };
            let ratio = p
                .follow_output
                .map_or(FluxOutputLink::default().power_ratio, |l| l.power_ratio);
            assert_eq!(link.power_ratio, ratio);
            assert_eq!(h["layers"][1], tape);
        }
    }

    /// A stored Volume device (gone: `volume_position` places the volume)
    /// is taken out of the path, its edges joined with their series
    /// resistance summed; a volume position of today's kind is kept.
    #[test]
    fn a_stored_volume_device_is_spliced_out() {
        let config = audivane_protocol::harmonics_system("tube_preamps_class_a")
            .unwrap()
            .to_config();
        let mut stage = serde_json::to_value(&config).unwrap();
        stage["volume_position"] = json!({"kind": "pot"});
        let edges = stage["edges"].as_array_mut().unwrap();
        let at = edges
            .iter()
            .position(|e| e["to"]["device"] == "second_preamp")
            .unwrap();
        edges[at]["to"] = json!({"device": "volume", "jack": "in"});
        edges[at]["series_ohm"] = json!(100.0);
        edges.insert(
            at + 1,
            json!({"from": {"device": "volume", "jack": "out"},
                   "to": {"device": "second_preamp", "jack": "in"}, "series_ohm": 50.0}),
        );
        stage["devices"].as_array_mut().unwrap().push(json!({
            "id": "volume", "channels": {"first": 0, "count": 2}, "kind": "volume",
            "inputs": [{"id": "in", "level": "line", "impedance": {"kind": "resistor", "ohm": 100000.0}, "nominal_peak_v": 2.83}],
            "outputs": [{"id": "out", "level": "line", "impedance_ohm": 0.0, "nominal_peak_v": 2.83}],
        }));
        let mut chain = json!({ "harmonics": stage });
        assert_eq!(migrate_chain(&mut chain, "chain"), Ok(true));
        let migrated: HarmonicsConfig = serde_json::from_value(chain["harmonics"].clone()).unwrap();
        assert_eq!(migrated.devices, config.devices);
        assert_eq!(migrated.volume_position, HarmonicsVolumePosition::pot());
        let joined = migrated
            .edges
            .iter()
            .find(|e| e.to.device == "second_preamp")
            .unwrap();
        assert_eq!(joined.from.device, "first_preamp");
        assert_eq!(joined.series_ohm, Some(150.0));
        assert_eq!(migrate_chain(&mut chain, "chain"), Ok(false));
    }
}
