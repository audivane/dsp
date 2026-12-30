//! Compile an electrical graph into the one path supported by the audio runtime.

use super::{Harmonics, HarmonicsAnalysisConfig, HarmonicsError};
use crate::harmonics::circuit::{
    CircuitStage, HarmonicsCircuit, policy::CircuitPolicy, pp_pentode,
};
use crate::harmonics::layer::input_hp::InputHighPass;
use crate::harmonics::volume::protect::{AMP_PROTECTION_MARGIN_DB, AmpProtect, PeakLimiter};
use crate::harmonics::volume::real_pot::RealPot;
use crate::harmonics::volume::{Knob, SourcePoint};
use crate::{Stage, math::db::db_to_lin};
use audivane_protocol::{
    ChebyshevLayer, CircuitModel, CircuitSolverRate, HarmonicsApproximation, HarmonicsCircuitModel,
    HarmonicsConfig, HarmonicsDevice, HarmonicsDeviceKind, HarmonicsLayer, HarmonicsModelKind,
    HarmonicsSag, HarmonicsVolumePosition, LoadRef, circuit::LineLoad,
};
use std::collections::HashMap;

mod analysis;
mod clip_readout;
mod probes;

pub(super) use analysis::FitWiring;
pub use analysis::{at_wiring_volume, stock_curve_input_gain_db, wiring_readout};
pub use clip_readout::wiring_clip_readout;
pub(super) use probes::{ClipProbe, probe_output_peak};
pub use probes::{SMALL_SIGNAL_KNOB_DB, measure_floor_circuit_share};

const MAX_OUTPUT_GAIN_DB: f64 = 60.0;
/// How far a device's certified input reach must pass a single-layer
/// approximation's curve edge before it plays the wired clip core, dB:
/// rounding in the certified bound, so a path that reaches the edge
/// exactly keeps the bank.
const EDGE_REACH_TOLERANCE_DB: f64 = 0.01;

#[derive(Clone, Copy)]
enum WiringTrace<'a> {
    Output { id: &'a str, isolated: bool },
    Input(&'a str),
}

struct Path<'a> {
    config: &'a HarmonicsConfig,
    order: Vec<usize>,
    /// Path index of the device the knob stage sits right before
    /// (`volume_position` `pot` or `device`; `None`: the knob is at the
    /// Source point).
    knob: Option<usize>,
    /// Recording devices right after the Source (path indices
    /// `1..=recording`): they play before the Source point.
    recording: usize,
    series_after: Vec<f64>,
}

impl<'a> Path<'a> {
    fn new(config: &'a HarmonicsConfig) -> Result<Self, String> {
        config.validate()?;
        // A load's section transfer exists in the ideal reference as well.
        // On the supported one-section path it cancels exactly.
        let mut source = None;
        let mut load = None;
        for (i, device) in config.devices.iter().enumerate() {
            let slot = match &device.kind {
                HarmonicsDeviceKind::Source if device.outputs.len() == 1 => &mut source,
                HarmonicsDeviceKind::Load { sections } if sections.len() == 1 => &mut load,
                HarmonicsDeviceKind::Amplifier(_) | HarmonicsDeviceKind::LoadBox { .. } => continue,
                _ => return Err("Harmonics playback supports one source output, one load section and no crossovers".into()),
            };
            if slot.replace(i).is_some() {
                return Err("Harmonics playback supports one source and one load".into());
            }
        }
        let source = source.ok_or("a source is required")?;
        let load = load.ok_or("a terminal load is required")?;
        let span = config.devices[source].channels;
        if span.first != 0 || config.devices.iter().any(|d| d.channels != span) {
            return Err(
                "Harmonics playback requires one common channel span starting at channel zero"
                    .into(),
            );
        }
        let mut outgoing = HashMap::new();
        let mut incoming = HashMap::new();
        for edge in &config.edges {
            let from = config
                .devices
                .iter()
                .find(|d| d.id == edge.from.device)
                .unwrap();
            let series = edge.series_ohm.unwrap_or(0.0);
            if series != 0.0 && from.outputs[0].level != audivane_protocol::HarmonicsJackLevel::Line
            {
                return Err(
                    "Harmonics playback supports series resistance on line edges only".into(),
                );
            }
            if outgoing
                .insert(edge.from.device.as_str(), (edge.to.device.as_str(), series))
                .is_some()
                || incoming
                    .insert(edge.to.device.as_str(), edge.from.device.as_str())
                    .is_some()
            {
                return Err(
                    "Harmonics playback requires one path without branching or multiple feeds"
                        .into(),
                );
            }
        }
        let indices: HashMap<_, _> = config
            .devices
            .iter()
            .enumerate()
            .map(|(i, d)| (d.id.as_str(), i))
            .collect();
        let mut order = vec![source];
        let mut series_after = Vec::new();
        while let Some((next, series)) =
            outgoing.remove(config.devices[*order.last().unwrap()].id.as_str())
        {
            order.push(indices[next]);
            series_after.push(series);
        }
        if !outgoing.is_empty()
            || order.len() != config.devices.len()
            || order.last() != Some(&load)
        {
            return Err(
                "all Harmonics devices must be connected in one complete source-to-load path"
                    .into(),
            );
        }
        let end = order.len() - 1;
        let recording = (1..end)
            .take_while(|&i| config.devices[order[i]].is_recording())
            .count();
        let knob = match &config.volume_position {
            HarmonicsVolumePosition::Digital | HarmonicsVolumePosition::AfterHarmonics => None,
            HarmonicsVolumePosition::Pot { .. } => Some(recording + 1),
            HarmonicsVolumePosition::Device { device } => Some(
                (recording + 1..end)
                    .find(|&i| config.devices[order[i]].id == *device)
                    .ok_or_else(|| {
                        format!(
                            "volume_position.device {device:?} must be a gain device on the path after any recording devices"
                        )
                    })?,
            ),
        };
        Ok(Self {
            config,
            order,
            knob,
            recording,
            series_after,
        })
    }

    /// Something sits between path devices `i - 1` and `i` (the knob, or
    /// device `i`'s trim or input gain): they cannot share one solver.
    fn split_before(&self, i: usize) -> bool {
        self.knob == Some(i) || self.trim_at(i) != 0.0 || self.device(i).input_gain_db() != 0.0
    }

    /// The fixed gain at device `i`'s input, dB: its pot trim (none on the
    /// device the knob sits at) and its input gain.
    fn input_db(&self, i: usize) -> f64 {
        self.trim_at(i) + self.device(i).input_gain_db()
    }

    /// [`Self::input_db`] with the device playing `model`.
    fn input_db_with(&self, i: usize, model: HarmonicsModelKind) -> f64 {
        let gain = match &self.device(i).kind {
            HarmonicsDeviceKind::Amplifier(amp) => amp.input_gain_db_for(model),
            _ => 0.0,
        };
        self.trim_at(i) + gain
    }

    fn trim_at(&self, i: usize) -> f64 {
        if self.knob == Some(i) {
            0.0
        } else {
            self.device(i).trim_db()
        }
    }

    /// A real pot right before path device `i` (the knob's, or a trim),
    /// working into that device's input.
    fn pot_before(
        &self,
        i: usize,
        pot: audivane_protocol::HarmonicsPot,
        rate: f64,
        channels: usize,
    ) -> RealPot {
        let load = match self.termination(i - 1).0 {
            LoadRef::Resistor { ohm } => ohm,
            _ => f64::INFINITY,
        };
        RealPot::new(
            pot.ohm,
            load,
            crate::harmonics::volume::real_pot::input_capacitance_f(self.device(i)),
            rate,
            channels,
        )
    }

    /// The pot the knob plays on when it sits right before path device `i`.
    fn knob_pot(&self, i: usize) -> Option<audivane_protocol::HarmonicsPot> {
        match &self.config.volume_position {
            HarmonicsVolumePosition::Pot { .. } => self.config.volume_position.passive_pot(),
            HarmonicsVolumePosition::Device { .. } => self.device(i).pot(),
            _ => None,
        }
    }

    fn device(&self, path_index: usize) -> &'a HarmonicsDevice {
        &self.config.devices[self.order[path_index]]
    }

    fn termination(&self, i: usize) -> (LoadRef, f64) {
        let receiver = self.device(i + 1);
        let jack = match receiver.active_circuit().map(|circuit| &circuit.model) {
            Some(CircuitModel::SsFeedback(parts)) => LoadRef::Resistor {
                ohm: parts.input_bias_ohm,
            },
            _ => receiver.inputs[0].impedance.clone(),
        };
        let series = self.series_after[i];
        match (jack, series) {
            (LoadRef::Resistor { ohm }, series) if series > 0.0 => (
                LoadRef::Resistor { ohm: ohm + series },
                ohm / (ohm + series),
            ),
            (jack, _) => (jack, 1.0),
        }
    }
}

fn empty(enabled: bool, dc_block: bool) -> HarmonicsAnalysisConfig {
    HarmonicsAnalysisConfig {
        enabled,
        dc_block,
        system: None,
        layers: Vec::new(),
        output_stage: None,
        volume_position: None,
        drive_follows_volume: None,
    }
}

fn align_buffered(stage: &mut Harmonics, mut before: usize, frames: usize) {
    if stage.series.is_empty() {
        if let Some(circuit) = &mut stage.circuit {
            circuit.delay_input_gain(before);
        } else {
            stage.align_follow(before, frames);
        }
    } else {
        for device in &mut stage.series {
            let latency = device.latency_frames();
            align_buffered(device, before, latency);
            before += latency;
        }
    }
}

// The physical supply replaces any saved sag, including at drives where
// the reflected current stays below cutoff and the derived depth is zero.
fn physical_pp_sag(
    device: &HarmonicsDevice,
    fit: &HarmonicsApproximation,
) -> Result<Option<HarmonicsSag>, String> {
    let Some(supply) = fit.pp_supply else {
        return Ok(None);
    };
    let output = device
        .outputs
        .first()
        .ok_or("PP supply requires an output")?;
    let network = fit
        .output_network
        .as_ref()
        .ok_or("PP supply requires an output network")?;
    let loaded_peak_v = output.nominal_peak_v * network.nominal_ohm
        / (network.nominal_ohm + fit.source_ohm(output));
    pp_pentode::fitted_sag(
        supply,
        loaded_peak_v,
        network.nominal_ohm,
        device.fitted_supply_channels(),
    )
    .map(Some)
}

/// Whether playback needs joint channels for the active fit. For admission
/// off the audio thread only, as a physical supply requires a load-step fit.
pub fn fitted_supply_is_shared(device: &HarmonicsDevice) -> Result<bool, String> {
    let Some(fit) = device.active_approximation() else {
        return Ok(false);
    };
    if device.fitted_supply_channels() <= 1
        || (fit.pp_supply.is_none() && fit.circuit_fit.is_none())
    {
        return Ok(false);
    }
    let physical = physical_pp_sag(device, fit)?;
    Ok(fit
        .layers
        .iter()
        .find_map(|layer| match layer {
            HarmonicsLayer::Chebyshev(curve) if curve.enabled => physical.or(curve.sag),
            _ => None,
        })
        .is_some_and(|sag| sag.is_on()))
}

fn fit_config(
    dc_block: bool,
    device: &HarmonicsDevice,
    fit: &HarmonicsApproximation,
    downstream: &LoadRef,
) -> Result<HarmonicsAnalysisConfig, String> {
    let mut config = empty(true, dc_block);
    config.layers = fit.layers.clone();
    // Catalog labels never select a private analysis residual for a
    // manually wired fitting.
    for layer in &mut config.layers {
        match layer {
            HarmonicsLayer::Chebyshev(curve) => curve.preset = None,
            HarmonicsLayer::Flux(core) => core.preset = None,
            HarmonicsLayer::Hysteresis(tape) => tape.preset = None,
            HarmonicsLayer::RectifiedSet(_) => unreachable!("validated fitted parts"),
        }
    }
    let output = &device.outputs[0];
    config.output_stage = fit
        .output_network
        .as_ref()
        .map(|network| network.terminated(fit.source_ohm(output), downstream.clone()));
    if let Some(sag) = physical_pp_sag(device, fit)? {
        let Some(layer) = config.layers.iter_mut().find_map(|layer| match layer {
            HarmonicsLayer::Chebyshev(layer) => Some(layer),
            _ => None,
        }) else {
            return Err("PP supply requires one Chebyshev power curve".into());
        };
        layer.sag = Some(sag);
    }
    Ok(config)
}

/// The approximation's only active layer when it is a Chebyshev layer the
/// bank plays (drive at most 0 dB).
fn single_bank_layer(config: &HarmonicsAnalysisConfig) -> Option<&ChebyshevLayer> {
    let mut active = config
        .layers
        .iter()
        .filter(|layer| layer.enabled() && layer.amount() > 0.0);
    match (active.next(), active.next()) {
        (Some(HarmonicsLayer::Chebyshev(layer)), None) if layer.drive_db <= 0.0 => Some(layer),
        _ => None,
    }
}

fn divider(source_ohm: f64, load: &LoadRef) -> f64 {
    let LoadRef::Resistor { ohm } = load else {
        unreachable!("validated resistive line input")
    };
    ohm / (source_ohm + ohm)
}

fn checked_fit(config: &HarmonicsAnalysisConfig) -> Result<(), String> {
    let resolved = config.resolve_flux_links();
    for (i, layer) in resolved.layers.iter().enumerate() {
        super::validate_layer(&format!("approximation.layers[{i}]"), layer)?;
    }
    super::validate_supply_links(&resolved)?;
    super::follow::validate(&resolved)?;
    super::validate_load_layers("approximation", &resolved)?;
    Ok(())
}

fn fitted_reference_scale(config: &HarmonicsAnalysisConfig) -> Result<f64, HarmonicsError> {
    let Some(network) = &config.output_stage else {
        return Ok(1.0);
    };
    let response = crate::harmonics::output_stage::Response::new(network)
        .map_err(HarmonicsError::OutputStage)?;
    Ok(db_to_lin(response.reference_db))
}

impl Harmonics {
    /// Compile the stored wiring for playback, off the audio thread.
    pub fn try_new(
        config: &HarmonicsConfig,
        rate: f64,
        channels: usize,
    ) -> Result<Self, HarmonicsError> {
        Self::build_wiring(config, rate, channels, false)
    }

    fn build_wiring(
        config: &HarmonicsConfig,
        rate: f64,
        channels: usize,
        check_saved_rates: bool,
    ) -> Result<Self, HarmonicsError> {
        // The browser build has no threads or clock for a custom circuit's
        // admission gate and deadlines: refuse any, the inactive alternative
        // models included (the candidates below compile those too).
        #[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
        if config.devices.iter().any(|device| {
            matches!(&device.kind, HarmonicsDeviceKind::Amplifier(amp)
            if amp.circuit.as_deref().is_some_and(|c| {
                matches!(c.model, audivane_protocol::CircuitModel::Custom(_))
            }))
        }) {
            return Err(HarmonicsError::Circuit(
                "model: custom circuits are not supported in the browser build".into(),
            ));
        }
        let path = Path::new(config).map_err(HarmonicsError::Circuit)?;
        let stage = Self::compile_wiring(&path, rate, channels, None)?;
        if !config.enabled
            || config.devices.iter().any(|device| {
                matches!(&device.kind, HarmonicsDeviceKind::Amplifier(amp)
                if amp.circuit.is_some() && amp.approximation.is_some())
            })
        {
            let mut candidate = config.clone();
            candidate.enabled = true;
            if !config.enabled {
                let path = Path::new(&candidate).map_err(HarmonicsError::Circuit)?;
                Self::compile_wiring(&path, rate, channels, None)?;
            }
            for i in 0..candidate.devices.len() {
                let HarmonicsDeviceKind::Amplifier(amp) = &mut candidate.devices[i].kind else {
                    continue;
                };
                let (Some(fit), Some(circuit)) = (&amp.approximation, &mut amp.circuit) else {
                    continue;
                };
                // The inactive custom source is validated structurally. Build
                // and admit its solver only on activation.
                if matches!(circuit.model, CircuitModel::Custom(_)) {
                    continue;
                }
                let original = amp.active_model;
                if original == HarmonicsModelKind::Circuit && fit.circuit_fit.is_some() {
                    // A measured approximation is local to its fitting
                    // conditions. Certify its graph reach when it is selected,
                    // so a different drive, source or load cannot block the circuit.
                    continue;
                }
                // Match output can fall below the saved circuit's floor after
                // a rate change. Still build that alternative to check its
                // wiring, using its floor only on this playback probe.
                if !check_saved_rates
                    && original == HarmonicsModelKind::Approximation
                    && circuit.solver_rate == CircuitSolverRate::Output
                    && CircuitPolicy::of(&circuit.model, circuit.solver_rate, rate).is_err()
                {
                    circuit.solver_rate = circuit.model.min_solver_rate();
                }
                amp.active_model = match original {
                    HarmonicsModelKind::Circuit => HarmonicsModelKind::Approximation,
                    HarmonicsModelKind::Approximation => HarmonicsModelKind::Circuit,
                };
                let path = Path::new(&candidate).map_err(HarmonicsError::Circuit)?;
                Self::compile_wiring(&path, rate, channels, None)?;
                if let HarmonicsDeviceKind::Amplifier(amp) = &mut candidate.devices[i].kind {
                    amp.active_model = original;
                }
            }
        }
        Ok(stage)
    }

    fn wire(gain: f64, rate: f64, channels: usize) -> Result<Self, HarmonicsError> {
        let mut stage = Self::try_single_layer(&empty(true, false), rate, channels)?;
        stage.wire_gain = Some(gain);
        Ok(stage)
    }

    fn compile_wiring(
        path: &Path<'_>,
        rate: f64,
        channels: usize,
        trace: Option<WiringTrace<'_>>,
    ) -> Result<Self, HarmonicsError> {
        if channels == 0 {
            return Err(HarmonicsError::ZeroChannels);
        }
        if !rate.is_finite() || rate <= 0.0 {
            return Err(HarmonicsError::InvalidSampleRate);
        }
        if channels > path.device(0).channels.count as usize {
            return Err(HarmonicsError::Circuit(
                "the Harmonics channel span is too small for playback".into(),
            ));
        }
        let enabled = path.config.enabled || trace.is_some();
        let mut root = Self::try_single_layer(&empty(enabled, false), rate, channels)?;
        if !enabled {
            return Ok(root);
        }
        let end = path.order.len() - 1;
        let trace_pos = trace
            .map(|trace| {
                let (id, isolated) = match trace {
                    WiringTrace::Output { id, isolated } => (id, isolated),
                    WiringTrace::Input(id) => (id, false),
                };
                (1..end)
                    .find(|&i| path.device(i).id == id)
                    .map(|i| (i, isolated))
                    .ok_or_else(|| {
                        HarmonicsError::InvalidLevel(format!("trace: no processing device {id:?}"))
                    })
            })
            .transpose()?;
        let first = trace_pos
            .filter(|(_, isolated)| *isolated)
            .map_or(1, |(i, _)| i);
        let last = trace_pos.map_or(end - 1, |(i, _)| i);
        let isolated = trace_pos.is_some_and(|(_, isolated)| isolated);
        let input_trace = matches!(trace, Some(WiringTrace::Input(_)));
        // A trace after a device in the path reads its output as playback
        // loads it: a line stage connected to the next amp is solved with it.
        let loaded_tap = matches!(
            trace,
            Some(WiringTrace::Output {
                isolated: false,
                ..
            })
        );
        let drive = if isolated {
            path.device(first).inputs[0].nominal_peak_v
        } else {
            let source = &path.device(0).outputs[0];
            let (load, pad) = path.termination(0);
            source.nominal_peak_v * divider(source.impedance_ohm, &load) * pad
        };
        // After Harmonics the devices run at a fixed drive: the Source
        // knob stays at 0 dB (the volume turns down after the path).
        let after = path.config.volume_position == HarmonicsVolumePosition::AfterHarmonics;
        let built_db = if after {
            0.0
        } else {
            path.config.volume_db.unwrap_or(0.0)
        };
        // The amp's gain switch: a fixed gain right after the knob (its
        // stage's wire gain, after the Source has clipped at the virtual
        // DAC's full scale and after protection).
        let gain = db_to_lin(path.config.amp_gain.db());
        let mut knob_at = None;
        let mut latency = 0;
        let mut i = first;
        if !isolated {
            // Recording devices (tape) are part of the record: they play
            // first, at the Source's drive, and their output comes back to
            // the virtual DAC's scale before it.
            let recorded = path.recording.min(last);
            if recorded > 0 {
                root.series.push(Self::wire(drive, rate, channels)?);
                while i <= recorded {
                    let (mut stage, next) =
                        Self::wired_at(path, i, recorded, false, rate, channels, &root)?;
                    let frames = stage.latency_frames();
                    align_buffered(&mut stage, latency, frames);
                    latency += frames;
                    root.series.push(stage);
                    i = next;
                }
                let source_v = path.device(0).outputs[0].nominal_peak_v;
                root.series
                    .push(Self::wire(source_v.recip(), rate, channels)?);
            }
            // The virtual DAC: its full scale, the learned headroom and,
            // with the volume digital (or after the path, held at 0 dB),
            // the knob.
            let at_source = path.knob.is_none();
            let mut dac = Self::wire(if at_source { gain } else { 1.0 }, rate, channels)?;
            let knob = at_source.then(|| Knob::new(Some(built_db), rate));
            dac.source = Some(Box::new(SourcePoint::new(knob, rate)));
            knob_at = at_source.then_some(root.series.len());
            root.series.push(dac);
            let into_next = if recorded > 0 {
                path.device(0).outputs[0].nominal_peak_v
            } else {
                drive
            };
            root.series.push(Self::wire(into_next, rate, channels)?);
        } else {
            root.series.push(Self::wire(drive, rate, channels)?);
        }
        while i <= last {
            if !isolated && path.knob == Some(i) {
                let mut knob = Self::wire(gain, rate, channels)?;
                knob.knob = Some(Box::new(Knob::new(Some(built_db), rate)));
                knob.pot = path
                    .knob_pot(i)
                    .map(|pot| Box::new(path.pot_before(i, pot, rate, channels)));
                knob_at = Some(root.series.len());
                root.series.push(knob);
            }
            let input_db = path.input_db(i);
            // Equal and opposite sensitivity cancels the level change, but
            // the partially closed pot still loads the signal.
            let trim = path.trim_at(i);
            if !isolated && (input_db != 0.0 || trim != 0.0) {
                let mut wire = Self::wire(db_to_lin(input_db), rate, channels)?;
                // A trim is the device's own pot, held part way down.
                if trim != 0.0
                    && let Some(pot) = path.device(i).pot()
                {
                    wire.pot = Some(Box::new(
                        path.pot_before(i, pot, rate, channels)
                            .fixed_at(db_to_lin(trim)),
                    ));
                }
                root.series.push(wire);
            }
            if input_trace && i == last {
                return Ok(root);
            }
            let (mut stage, next) = Self::wired_at(
                path,
                i,
                last - usize::from(input_trace),
                loaded_tap,
                rate,
                channels,
                &root,
            )?;
            let frames = stage.latency_frames();
            align_buffered(&mut stage, latency, frames);
            latency += frames;
            root.series.push(stage);
            i = next;
        }
        // The pot right before the load (a path with no device after it).
        if !isolated && trace_pos.is_none() && path.knob == Some(end) {
            let mut knob = Self::wire(gain, rate, channels)?;
            knob.knob = Some(Box::new(Knob::new(Some(built_db), rate)));
            knob.pot = path
                .knob_pot(end)
                .map(|pot| Box::new(path.pot_before(end, pot, rate, channels)));
            knob_at = Some(root.series.len());
            root.series.push(knob);
        }
        let reference = trace_pos.map_or_else(
            || path.device(end).inputs[0].nominal_peak_v,
            |(i, _)| path.device(i).outputs[0].nominal_peak_v,
        );
        // Output calibration: the terminal jack's peak-voltage reference
        // (the amp's output at its clip) lands at full scale. What a path
        // can reach beyond it meets the quantizer's hard ceiling.
        // The final digital compensation shares this wire. Jack traces
        // stop before it, while peak bounds and output probes include it.
        let post = if trace.is_none() {
            db_to_lin(path.config.post_gain_db)
        } else {
            1.0
        };
        root.series
            .push(Self::wire(reference.recip() * post, rate, channels)?);
        let peak_db = root.peak_gain_db();
        if !peak_db.is_finite() || peak_db > MAX_OUTPUT_GAIN_DB {
            return Err(HarmonicsError::Circuit(format!(
                "the wired path can exceed {MAX_OUTPUT_GAIN_DB} dBFS. Check the source level, device gains, pad and output reference"
            )));
        }
        // The clip point on request (the volume's marker, the readout):
        // measured here only when protection needs it.
        let clip_probe = knob_at.map(|at| ClipProbe::new(path, trace_pos, at, rate, channels));
        // Measured for protection, and for a feedback amp's overload budget.
        let feedback = root.has_feedback();
        let measurement = clip_probe
            .as_ref()
            .filter(|_| !path.config.amp_protection.is_off() || feedback)
            .map(|p| p.measure(&root));
        let protected_clip = measurement.and_then(Result::ok).flatten();
        if feedback && clip_probe.is_some() {
            // The budget reads the Source as the amp's own drive: its clip
            // (at Gain 0; past the probe's top when it never clips there)
            // reads FEEDBACK_CLIP_DRIVE, wherever the Source's voltage,
            // the input gains or the knob put it.
            // Extra headroom probes must not relax the feedback work budget.
            let clip_db = protected_clip
                .filter(|(db, _)| *db <= 4.0)
                .map_or(AMP_PROTECTION_MARGIN_DB + 2.0, |(db, _)| db)
                + path.config.amp_gain.db();
            root.source_drive =
                crate::harmonics::circuit::source::FEEDBACK_CLIP_DRIVE / db_to_lin(clip_db);
        }
        let protected_clip = protected_clip.filter(|_| !path.config.amp_protection.is_off());
        // A clean sweep without a crossing leaves protection on standby.
        if knob_at.is_some()
            && matches!(measurement, Some(Err(())))
            && !path.config.amp_protection.is_off()
            && (first..=last).any(|i| {
                path.device(i)
                    .active_circuit()
                    .is_some_and(|c| matches!(c.model, CircuitModel::Custom(_)))
            })
        {
            return Err(HarmonicsError::Circuit(
                crate::harmonics::circuit::custom::play::NO_CLIP_POINT.into(),
            ));
        }
        root.clip_probe = clip_probe;
        if let Some(at) = knob_at
            && let Some((clip_db, input_peak)) = protected_clip
        {
            root.amp_clip_db = Some(clip_db);
            // Protection acts from the margin below the clip; an amp that
            // only clips above the knob's top needs none.
            let from_db = clip_db - AMP_PROTECTION_MARGIN_DB;
            if from_db < 0.0 {
                // The limiter sits after the knob, before the gain switch
                // (the probe measured through it).
                let protect = AmpProtect(PeakLimiter::at_rate(
                    input_peak * db_to_lin(from_db),
                    from_db,
                    rate,
                    channels,
                ));
                root.series[at].protect = Some(Box::new(protect));
            }
        }
        // The path's loudest output with protection in place and the knob
        // at its top: whether an amp bounds it (the limiter's `auto`), and
        // an A/B side's own headroom. Measured when a chain asks
        // ([`Harmonics::amp_output_peak_dbfs`]).
        if let Some(at) = knob_at {
            root.output_probe = Some((at, rate, channels));
        }
        Ok(root)
    }

    /// The stage of path device `i` (with the next one when their circuits
    /// share a solver, up to `last`), and the path index after it.
    /// `prefix` is the path built so far, up to this device's input. With
    /// `tap_last`, a line stage at `last` connected to the next amp is
    /// solved with it and outputs its jack (the amp's input loads it as in
    /// playback).
    #[allow(clippy::too_many_arguments)]
    fn wired_at(
        path: &Path<'_>,
        i: usize,
        last: usize,
        tap_last: bool,
        rate: f64,
        channels: usize,
        prefix: &Self,
    ) -> Result<(Self, usize), HarmonicsError> {
        let device = path.device(i);
        let (downstream, pad) = path.termination(i);
        if let Some(fit) = device.active_approximation() {
            let mut stage = Self::wired_approximation(
                path.config.dc_block,
                device,
                fit,
                (&downstream, pad),
                rate,
                channels,
                || Ok(prefix.input_reach_db(device)),
            )?;
            stage.device_index = Some(path.order[i]);
            // A rebuild carries its input high-pass by system, device and the
            // circuit its fit came from (an unnamed graph has no system, so
            // two unrelated amps both called `power` must not pair).
            let source = fit
                .circuit_fit
                .as_ref()
                .map_or("", |c| c.source_hash.as_str());
            let key = format!("{}\u{1f}{source}", device.id);
            stage.input_hp = stage
                .input_hp
                .take()
                .map(|hp| Box::new(hp.owned_by(path.config.system.as_deref(), &key)));
            return Ok((stage, i + 1));
        }
        if let Some(circuit) = device.active_circuit() {
            let tap = tap_last && i == last;
            let coupled = ((i < last || tap)
                && i + 1 < path.order.len() - 1
                && !path.split_before(i + 1)
                && path.series_after[i] == 0.0)
                .then(|| path.device(i + 1).active_circuit())
                .flatten()
                .filter(|next| circuit.can_couple_to(next));
            let tap = tap && coupled.is_some();
            let (position, power, line) = if let Some(next) = coupled {
                if circuit.solver_rate != next.solver_rate {
                    return Err(HarmonicsError::Circuit(
                        "coupled line and power circuits require the same solver tier".into(),
                    ));
                }
                (i + 1, next, Some(circuit))
            } else {
                (i, circuit, None)
            };
            let (load, pad) = path.termination(position);
            let mut stage = Self::wired_circuit(
                path.device(position),
                power,
                line,
                // A coupled line stage meets the amp with no series part.
                (load, if tap { 1.0 } else { pad }),
                rate,
                channels,
                tap,
                None,
            )?;
            // A connected pair has only one measured output. Do not
            // attribute its compression to either device individually.
            stage.device_index = coupled.is_none().then_some(path.order[i]);
            return Ok((stage, position + 1));
        }
        if let HarmonicsDeviceKind::LoadBox { pad_db } = &device.kind {
            let stage = Self::wire(
                db_to_lin(-pad_db) * divider(device.outputs[0].impedance_ohm, &downstream) * pad,
                rate,
                channels,
            )?;
            return Ok((stage, i + 1));
        }
        unreachable!("validated path devices")
    }

    /// How far a full-scale recording can take `device`'s input past its
    /// nominal, dB, at the end of `self`, the wired path built up to that
    /// input ([`Self::playback_reach`]). The knob, trim and pot count at
    /// their top (0 dB), so it does not move with the volume.
    fn input_reach_db(&self, device: &HarmonicsDevice) -> f64 {
        crate::math::db::lin_to_db(self.playback_reach(1.0) / device.inputs[0].nominal_peak_v)
    }

    /// The certified peak of this built stage for an input within `±r` as
    /// it plays (an input high-pass's L1 gain included): as
    /// [`Self::peak_gain_db`], except that a linear wire or
    /// trim scales `r` itself (a level below full scale stays below it,
    /// where a layer's bound takes any input within full scale at full
    /// scale) and the Source point starts again at the virtual DAC's full
    /// scale, where it clips in playback whatever a recording put out.
    fn playback_reach(&self, r: f64) -> f64 {
        if !self.enabled {
            return r;
        }
        let r = if self.source.is_some() { 1.0 } else { r };
        let out = if let Some(gain) = self.wire_gain {
            r * gain.abs()
        } else {
            let r = r * self.input_trim.abs() * self.input_hp.as_ref().map_or(1.0, |hp| hp.l1());
            if let Some(gain) = self.linear_bank_gain() {
                r * gain
            } else if self.is_series() && self.circuit.is_none() {
                self.series
                    .iter()
                    .fold(r, |r, stage| stage.playback_reach(r))
            } else {
                self.layer_reach().at(r)
            }
        };
        out * self.output_l1()
    }

    /// The gain of a stage that plays its bank alone with no curve terms
    /// (an approximation with every part bypassed or at 0%), `None`
    /// otherwise: it scales its input exactly.
    fn linear_bank_gain(&self) -> Option<f64> {
        (self.groups.is_empty()
            && self.series.is_empty()
            && self.circuit.is_none()
            && self.follow.is_none()
            && self.bank.top <= 1
            && self.bank.tilt.is_empty()
            && self.bank.past.is_none())
        .then(|| self.bank.linear.abs())
    }

    /// The stage of approximation `fit` on `device`. `input_reach_db` is
    /// the device's certified input reach over its nominal, dB, asked only
    /// for a single-layer approximation with no current fit.
    #[allow(clippy::too_many_arguments)]
    fn wired_approximation(
        dc_block: bool,
        device: &HarmonicsDevice,
        fit: &HarmonicsApproximation,
        (downstream, pad): (&LoadRef, f64),
        rate: f64,
        channels: usize,
        input_reach_db: impl FnOnce() -> Result<f64, HarmonicsError>,
    ) -> Result<Self, HarmonicsError> {
        let output = &device.outputs[0];
        let source_ohm = fit.source_ohm(output);
        let config =
            fit_config(dc_block, device, fit, downstream).map_err(HarmonicsError::Circuit)?;
        checked_fit(&config).map_err(HarmonicsError::Circuit)?;
        // A current fit plays its wired clip core. Earlier fitted curves
        // were measured with a separate drive-follow path: they play as an
        // unfitted approximation until the next fit.
        let fitted_clip = fit.circuit_fit.as_ref().is_some_and(|calibration| {
            calibration
                .source_hash
                .starts_with(super::fit::SOURCE_HASH_PREFIX)
                || calibration.source_hash.starts_with("v2-")
        });
        // A single bank layer (drive at most 0 dB) with no current fit: it
        // plays the wired clip core when the device's input can pass the
        // curve's own edge (`1 / d`), and otherwise reads its static clip
        // curve past full scale, as a series layer does.
        // The input high-pass plays ahead of the curve: its gain (up to 2x
        // on a sub-sonic step) counts in the reach.
        let input_hp = match &fit.input_high_pass {
            Some(high_pass) => InputHighPass::new(high_pass, rate, channels)
                .map_err(|error| {
                    HarmonicsError::Circuit(format!(
                        "device {:?}: approximation.input_high_pass: {error}",
                        device.id
                    ))
                })?
                .map(Box::new),
            None => None,
        };
        let input_hp_db = input_hp
            .as_ref()
            .map_or(0.0, |hp| crate::math::db::lin_to_db(hp.l1()));
        let edge_layer = (!fitted_clip).then(|| single_bank_layer(&config)).flatten();
        let edge_core = match edge_layer {
            Some(layer) => {
                input_reach_db()? + input_hp_db > -layer.drive_db + EDGE_REACH_TOLERANCE_DB
            }
            None => false,
        };
        let wired_clip = fitted_clip || edge_core;
        let edge_layer = edge_layer.cloned();
        let mut config = config;
        if edge_core {
            // The core reads the layer's clip curve: the default one when
            // it has none of its own, as `PastEdge` and the editor do.
            for layer in &mut config.layers {
                if let HarmonicsLayer::Chebyshev(curve) = layer {
                    curve.clip = Some(curve.clip_curve());
                }
            }
        }
        let mut stage = Self::try_analysis_with_clip(&config, rate, channels, wired_clip)?;
        if let Some(layer) = edge_layer.filter(|_| !wired_clip && !stage.is_series()) {
            stage.set_past(&layer);
        }
        stage.input_trim = device.inputs[0].nominal_peak_v.recip();
        stage.input_hp = input_hp;
        let gain = if let Some(network) = &fit.output_network {
            // An ideal source has no voltage divider, and a resistor
            // pair has no frequency response to approximate.
            if network.low_hz.is_none()
                && network.high.is_none()
                && (source_ohm == 0.0 || matches!(downstream, LoadRef::Resistor { .. }))
            {
                stage.output = None;
            }
            fitted_reference_scale(&config)?
        } else {
            divider(source_ohm, downstream)
        };
        let calibration = fit.circuit_fit.as_ref().map_or(1.0, |fit| fit.gain);
        stage.output_trim = output.nominal_peak_v * gain * pad * calibration;
        if (fit.pp_supply.is_some() || fit.circuit_fit.is_some())
            && let Some(sag) = config.active_layers().find_map(|layer| match layer {
                HarmonicsLayer::Chebyshev(curve) => curve.sag,
                _ => None,
            })
        {
            stage.set_fitted_supply(sag, rate, device.fitted_supply_channels());
        }
        Ok(stage)
    }

    #[allow(clippy::too_many_arguments)]
    fn wired_circuit(
        device: &HarmonicsDevice,
        circuit: &HarmonicsCircuitModel,
        line: Option<&HarmonicsCircuitModel>,
        (downstream, pad): (LoadRef, f64),
        rate: f64,
        channels: usize,
        line_jack: bool,
        cancel: Option<&std::sync::atomic::AtomicBool>,
    ) -> Result<Self, HarmonicsError> {
        if let CircuitModel::Custom(custom) = &circuit.model {
            // Never coupled ([`HarmonicsCircuitModel::can_couple_to`]):
            // separate devices load each other resistively.
            debug_assert!(line.is_none() && !line_jack);
            let circuit = custom_stage(device, custom, circuit.solver_rate, &downstream, rate)
                .and_then(|deck| {
                    CircuitStage::new_custom(
                        &device.id,
                        &deck,
                        circuit.solver_rate,
                        &downstream,
                        rate,
                        channels,
                        cancel,
                    )
                })
                .map_err(|error| {
                    HarmonicsError::Circuit(format!("device {:?}: {error}", device.id))
                })?;
            let mut stage = Self::try_single_layer(&empty(true, false), rate, channels)?;
            stage.bound = circuit.bound();
            stage.output_trim = pad;
            stage.circuit = Some(Box::new(circuit));
            return Ok(stage);
        }
        let mut model = circuit.model.clone();
        if let CircuitModel::LineStage(model) = &mut model
            && let LineLoad::Resistor { ohm } = &mut model.load
            && let LoadRef::Resistor {
                ohm: downstream_ohm,
            } = &downstream
        {
            *ohm = *downstream_ohm;
        }
        let line_input = line.and_then(|line| match &line.model {
            CircuitModel::LineStage(model) => Some(*model),
            _ => None,
        });
        let input_network = line_input
            .filter(|_| matches!(model, CircuitModel::SeTriode(_)))
            .map(|_| {
                let mut network = circuit.input_network.unwrap_or_default();
                let LoadRef::Resistor { ohm } = device.inputs[0].impedance else {
                    unreachable!("line input")
                };
                network.leak_kohm = ohm * 1e-3;
                Box::new(network)
            });
        let native = HarmonicsCircuit {
            solver_rate: circuit.solver_rate,
            model,
            line_input,
            input_network,
        };
        let downstream_input = if line_input.is_some() {
            Some(&device.inputs[0].impedance)
        } else {
            None
        };
        let circuit = if line_jack {
            CircuitStage::new_line_jack(
                &native,
                &downstream,
                downstream_input,
                rate,
                channels,
                device.channels.count as usize,
            )
        } else {
            CircuitStage::new_wired(
                &native,
                &downstream,
                downstream_input,
                None,
                rate,
                channels,
                device.channels.count as usize,
            )
        }
        .map_err(|error| HarmonicsError::Circuit(format!("device {:?}: {error}", device.id)))?;
        let mut stage = Self::try_single_layer(&empty(true, false), rate, channels)?;
        stage.bound = circuit.bound();
        stage.output_trim = pad;
        stage.circuit = Some(Box::new(circuit));
        Ok(stage)
    }

    pub(crate) fn trace_wiring(
        config: &HarmonicsConfig,
        rate: f64,
        id: &str,
        isolated: bool,
    ) -> Result<Self, HarmonicsError> {
        let path = Path::new(config).map_err(HarmonicsError::Circuit)?;
        Self::compile_wiring(&path, rate, 1, Some(WiringTrace::Output { id, isolated }))
    }
}

/// Validate every selectable model with the playback planner, at the negotiated rate.
pub fn validate_wiring_at(config: &HarmonicsConfig, rate: f64) -> Result<(), HarmonicsError> {
    Harmonics::build_wiring(config, rate, 1, true).map(drop)
}

/// A custom circuit's deck builds from the stored parts and the device's
/// jacks (every value, name, wiring and size rule), whether or not it is
/// the active model. Circuit playback requires Standard or higher.
/// Storage needs nothing more; playback admits the deck at each rate it
/// lands on ([`custom_admissions`]).
fn validate_custom(device: &HarmonicsDevice) -> Result<(), String> {
    use crate::harmonics::circuit::custom::play::STANDARD_OR_HIGHER;
    let HarmonicsDeviceKind::Amplifier(amp) = &device.kind else {
        return Ok(());
    };
    let Some(circuit) = amp.circuit.as_deref() else {
        return Ok(());
    };
    let CircuitModel::Custom(custom) = &circuit.model else {
        return Ok(());
    };
    if amp
        .approximation
        .as_ref()
        .is_some_and(|fit| fit.circuit_fit.is_none())
    {
        return Err("A custom circuit requires a measured approximation.".into());
    }
    // Match output runs below Standard at 44.1 to 96 kHz: an output rate
    // change would refuse the circuit at build time, so it is refused now.
    if matches!(
        circuit.solver_rate,
        CircuitSolverRate::Low | CircuitSolverRate::Output
    ) {
        return Err(STANDARD_OR_HIGHER.into());
    }
    let (Some(input), Some(output)) = (device.inputs.first(), device.outputs.first()) else {
        return Err("a custom circuit needs an input and an output jack".into());
    };
    crate::harmonics::circuit::custom::deck_from_wire(custom, input, output)
        .map(drop)
        .map_err(|e| format!("circuit: {e}"))
}

/// The deck of a custom `device` (its stored circuit and its jacks) as it
/// plays at `tier` into `downstream` at output rate `rate`.
fn custom_stage(
    device: &HarmonicsDevice,
    custom: &audivane_protocol::circuit::CustomCircuit,
    tier: CircuitSolverRate,
    downstream: &LoadRef,
    rate: f64,
) -> Result<crate::harmonics::circuit::custom::Deck, String> {
    use crate::harmonics::circuit::custom as c;
    // The rate and load first: their messages name what to change.
    c::solver_rate(rate, tier)?;
    c::terminal_load(downstream)?;
    custom_deck(device, custom)
}

/// The deck a custom `device`'s stored circuit and jacks describe.
fn custom_deck(
    device: &HarmonicsDevice,
    custom: &audivane_protocol::circuit::CustomCircuit,
) -> Result<crate::harmonics::circuit::custom::Deck, String> {
    let (Some(input), Some(output)) = (device.inputs.first(), device.outputs.first()) else {
        return Err("a custom circuit needs an input and an output jack".into());
    };
    crate::harmonics::circuit::custom::deck_from_wire(custom, input, output)
        .map_err(|e| format!("circuit: {e}"))
}

/// `next` differs from `playing` only in the values of custom circuits its
/// path plays, each wired as before ([`crate::harmonics::circuit::custom::Deck::same_wiring`]):
/// a live edit. The edited devices and their new decks, in config order;
/// `None` when anything else differs (wiring, pins, jacks, part count,
/// another field) or no deck changed.
pub fn custom_live_edits(
    playing: &HarmonicsConfig,
    next: &HarmonicsConfig,
) -> Option<Vec<(String, crate::harmonics::circuit::custom::Deck)>> {
    // A live edit would retain the limiter calibrated for the old deck.
    if !playing.enabled || !next.enabled || !next.amp_protection.is_off() {
        return None;
    }
    let mut edits = Vec::new();
    let mut probe = next.clone();
    for (device, slot) in next.devices.iter().zip(probe.devices.iter_mut()) {
        let Some((amp, circuit, stored)) = custom_of(device) else {
            continue;
        };
        let old = playing.devices.iter().find(|d| d.id == device.id)?;
        let (_, old_circuit, old_stored) = custom_of(old)?;
        if stored == old_stored {
            continue;
        }
        if amp.active_model != HarmonicsModelKind::Circuit
            || circuit.solver_rate != old_circuit.solver_rate
        {
            return None;
        }
        let deck = custom_deck(device, stored).ok()?;
        let was = custom_deck(old, old_stored).ok()?;
        if !was.same_wiring(&deck) {
            return None;
        }
        edits.push((device.id.clone(), deck));
        if let HarmonicsDeviceKind::Amplifier(amp) = &mut slot.kind
            && let Some(c) = amp.circuit.as_deref_mut()
        {
            c.model = old_circuit.model.clone();
        }
    }
    // Every other field as it plays; the path must still build.
    (!edits.is_empty() && probe == *playing && Path::new(next).is_ok()).then_some(edits)
}

/// A device's amplifier, circuit and stored custom circuit, when its
/// circuit is custom.
fn custom_of(
    device: &HarmonicsDevice,
) -> Option<(
    &audivane_protocol::HarmonicsAmplifier,
    &HarmonicsCircuitModel,
    &audivane_protocol::circuit::CustomCircuit,
)> {
    let HarmonicsDeviceKind::Amplifier(amp) = &device.kind else {
        return None;
    };
    let circuit = amp.circuit.as_deref()?;
    let CircuitModel::Custom(stored) = &circuit.model else {
        return None;
    };
    Some((amp, circuit, stored))
}

/// The solver rates a custom circuit at `tier` can land on, Hz, at any
/// output rate the engine plays: Standard and Auto at 176.4 and 192 kHz,
/// High and Highest at their own. None at Low or Match output (below
/// Standard at some output rates).
pub fn custom_landing_rates(tier: CircuitSolverRate) -> Vec<f64> {
    use crate::harmonics::circuit::custom::{MAX_RATE, MIN_RATE};
    let families = [44_100.0, 48_000.0];
    let rates: Vec<f64> = match tier {
        CircuitSolverRate::Low | CircuitSolverRate::Output => Vec::new(),
        CircuitSolverRate::Standard | CircuitSolverRate::Auto | CircuitSolverRate::Reduced => {
            families.iter().map(|f| 4.0 * f).collect()
        }
        CircuitSolverRate::High => families.iter().map(|f| 8.0 * f).collect(),
        CircuitSolverRate::Highest => families.iter().map(|f| 16.0 * f).collect(),
    };
    rates
        .into_iter()
        .filter(|r| (MIN_RATE..=MAX_RATE).contains(r))
        .collect()
}

/// The admissions the playing path of `config` needs at every rate it can
/// land on ([`custom_landing_rates`]): each active custom circuit's deck,
/// into the load it drives (the next device's input or the terminal load).
/// Empty without a custom circuit, or when the path does not build (its
/// own check reports that).
pub fn custom_admissions(
    config: &HarmonicsConfig,
) -> Vec<crate::harmonics::circuit::custom::play::Job> {
    use crate::harmonics::circuit::custom;
    let mut jobs = Vec::new();
    if !config.enabled {
        return jobs;
    }
    let Ok(path) = Path::new(config) else {
        return jobs;
    };
    for i in 1..path.order.len() - 1 {
        let device = path.device(i);
        let Some(circuit) = device.active_circuit() else {
            continue;
        };
        let CircuitModel::Custom(stored) = &circuit.model else {
            continue;
        };
        let (downstream, _) = path.termination(i);
        let (Ok(deck), Ok(load)) = (
            custom_deck(device, stored),
            custom::terminal_load(&downstream),
        ) else {
            continue;
        };
        for rate in custom_landing_rates(circuit.solver_rate) {
            jobs.push(custom::play::Job {
                deck: deck.clone(),
                load: load.clone(),
                rate,
            });
        }
    }
    jobs
}

/// An advisory price of `config`'s custom circuits rendering a block of
/// `frames` output frames on `channels` channels at output rate `rate`,
/// us: each deck's solver ticks at
/// [`crate::harmonics::circuit::custom::play::advisory_tick_micros`].
/// `None` without a playable custom circuit. Shown until the probe
/// measures the graph, never a reason to refuse.
pub fn custom_advisory_micros(
    config: &HarmonicsConfig,
    rate: f64,
    frames: usize,
    channels: usize,
) -> Option<f64> {
    use crate::harmonics::circuit::custom;
    if !config.enabled {
        return None;
    }
    let path = Path::new(config).ok()?;
    let mut micros = None;
    for i in 1..path.order.len() - 1 {
        let device = path.device(i);
        let Some(circuit) = device.active_circuit() else {
            continue;
        };
        let CircuitModel::Custom(stored) = &circuit.model else {
            continue;
        };
        let (Ok(deck), Ok(solver)) = (
            custom_deck(device, stored),
            custom::solver_rate(rate, circuit.solver_rate),
        ) else {
            continue;
        };
        let size = deck.size();
        let ticks = frames as f64 * channels as f64 * solver / rate;
        *micros.get_or_insert(0.0) +=
            ticks * custom::play::advisory_tick_micros(size.ports, size.reactives, size.sources);
    }
    micros
}

/// Every active custom circuit of `config` is admitted at every rate it
/// can land on (kept verdicts after [`custom_admissions`] ran on a
/// preflight; admitted now otherwise). Errs with the first refusal, its
/// device named, as the gate words it.
pub fn check_custom_admissions(config: &HarmonicsConfig) -> Result<(), String> {
    use crate::harmonics::circuit::custom::play::verdict;
    if !config.enabled {
        return Ok(());
    }
    let path = Path::new(config)?;
    for i in 1..path.order.len() - 1 {
        let device = path.device(i);
        let Some(circuit) = device.active_circuit() else {
            continue;
        };
        let CircuitModel::Custom(stored) = &circuit.model else {
            continue;
        };
        let (downstream, _) = path.termination(i);
        let named = |e: String| format!("device {:?}: {e}", device.id);
        let rates = custom_landing_rates(circuit.solver_rate);
        if rates.is_empty() {
            return Err(named(
                crate::harmonics::circuit::custom::play::STANDARD_OR_HIGHER.into(),
            ));
        }
        let deck = custom_deck(device, stored).map_err(named)?;
        let load = crate::harmonics::circuit::custom::terminal_load(&downstream).map_err(named)?;
        for rate in rates {
            verdict(&deck, &load, rate).map_err(named)?;
        }
    }
    Ok(())
}

/// Validate the graph and every fitting without starting solvers.
pub fn validate_wiring(config: &HarmonicsConfig) -> Result<(), String> {
    let path = Path::new(config)?;
    for device in &config.devices {
        validate_custom(device).map_err(|error| format!("device {:?}: {error}", device.id))?;
    }
    for i in 1..path.order.len() - 1 {
        let device = path.device(i);
        if let HarmonicsDeviceKind::Amplifier(amp) = &device.kind
            && let Some(fit) = &amp.approximation
        {
            let config = fit_config(path.config.dc_block, device, fit, &path.termination(i).0)
                .map_err(|error| format!("device {:?}: {error}", device.id))?;
            checked_fit(&config).map_err(|error| format!("device {:?}: {error}", device.id))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
