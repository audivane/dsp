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
    HarmonicsVolumePosition, LoadRef, circuit::LineLoad,
};
use std::collections::HashMap;

mod analysis;
mod probes;

pub(super) use analysis::FitWiring;
pub use analysis::{at_wiring_volume, stock_curve_input_gain_db, wiring_readout};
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
        self.knob == Some(i) || self.input_db(i) != 0.0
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
    if let Some(supply) = fit.pp_supply {
        let network = fit
            .output_network
            .as_ref()
            .expect("validated fitted power network");
        let loaded_peak_v = output.nominal_peak_v * network.nominal_ohm
            / (network.nominal_ohm + fit.source_ohm(output));
        let sag = pp_pentode::fitted_sag(
            supply,
            loaded_peak_v,
            network.nominal_ohm,
            device.channels.count as usize,
        )?;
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
                        Self::wired_at(path, i, recorded, rate, channels, &root)?;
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
            if !isolated && input_db != 0.0 {
                let mut wire = Self::wire(db_to_lin(input_db), rate, channels)?;
                // A trim is the device's own pot, held part way down.
                let trim = path.device(i).trim_db();
                if path.knob != Some(i)
                    && trim != 0.0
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
        root.series
            .push(Self::wire(reference.recip(), rate, channels)?);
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
        let protected_clip = clip_probe
            .as_ref()
            .filter(|_| !path.config.amp_protection.is_off() || feedback)
            .and_then(|p| p.measure(&root));
        if feedback && clip_probe.is_some() {
            // The budget reads the Source as the amp's own drive: its clip
            // (at Gain 0; past the probe's top when it never clips there)
            // reads FEEDBACK_CLIP_DRIVE, wherever the Source's voltage,
            // the input gains or the knob put it.
            let clip_db = protected_clip.map_or(AMP_PROTECTION_MARGIN_DB + 2.0, |(db, _)| db)
                + path.config.amp_gain.db();
            root.source_drive =
                crate::harmonics::circuit::source::FEEDBACK_CLIP_DRIVE / db_to_lin(clip_db);
        }
        let protected_clip = protected_clip.filter(|_| !path.config.amp_protection.is_off());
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
    /// `prefix` is the path built so far, up to this device's input.
    fn wired_at(
        path: &Path<'_>,
        i: usize,
        last: usize,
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
            let coupled = (i < last && !path.split_before(i + 1) && path.series_after[i] == 0.0)
                .then(|| path.device(i + 1).active_circuit())
                .flatten()
                .filter(|next| circuit.can_couple_to(next));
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
            let stage = Self::wired_circuit(
                path.device(position),
                power,
                line,
                path.termination(position),
                rate,
                channels,
            )?;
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
            stage.set_fitted_supply(sag, rate, device.channels.count as usize);
        }
        Ok(stage)
    }

    fn wired_circuit(
        device: &HarmonicsDevice,
        circuit: &HarmonicsCircuitModel,
        line: Option<&HarmonicsCircuitModel>,
        (downstream, pad): (LoadRef, f64),
        rate: f64,
        channels: usize,
    ) -> Result<Self, HarmonicsError> {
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
        let circuit = CircuitStage::new_wired(
            &native,
            &downstream,
            downstream_input,
            None,
            rate,
            channels,
            device.channels.count as usize,
        )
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

/// Validate the graph and every fitting without starting solvers.
pub fn validate_wiring(config: &HarmonicsConfig) -> Result<(), String> {
    let path = Path::new(config)?;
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
mod tests {
    #[test]
    fn stock_curve_gain_uses_the_loaded_input_and_the_curve_edge() {
        let mut config = HarmonicsConfig::from_preset("se_triode_high_mu").unwrap();
        config.devices[0].outputs[0].impedance_ohm = 100_000.0;
        let device = &mut config.devices[1];
        device.inputs[0].impedance = LoadRef::Resistor { ohm: 100_000.0 };
        let HarmonicsDeviceKind::Amplifier(amp) = &mut device.kind else {
            panic!("the preset has an amplifier");
        };
        amp.input_gain_db = 12.0;
        let HarmonicsLayer::Chebyshev(layer) = &mut amp.approximation.as_mut().unwrap().layers[0]
        else {
            panic!("the preset has one curve");
        };
        layer.drive_db = -3.0;
        config.amp_gain = audivane_protocol::AmpGain::Plus6;
        let gain = stock_curve_input_gain_db(&config, "fit", 48_000.0).unwrap();
        assert_eq!(gain, 9.02);
        let curve_drive = gain - 20.0 * 2.0_f64.log10() - 3.0;
        assert!((-0.01..=0.0).contains(&curve_drive));
    }

    use super::*;
    use audivane_protocol::{HARMONICS_LINE_PEAK_V, HarmonicsInputJack};

    #[test]
    fn feedback_bass_clipping_keeps_its_fundamental() {
        use audivane_protocol::harmonics_system;
        use std::f64::consts::{PI, TAU};

        let rate = 192_000.0;
        let render = |mut stage: Harmonics, peak: f64, hz: f64| {
            stage.set_master_volume_db(0.0);
            stage.reset();
            let period = (rate / hz) as usize;
            let fade = (rate * 0.035) as usize;
            // Half a second: past the fade-in and the rail settling, then
            // the last four cycles are measured.
            let mut left: Vec<_> = (0..period * hz as usize / 2)
                .map(|i| {
                    let t = i.min(fade) as f64 / fade as f64;
                    peak * (TAU * i as f64 / period as f64).cos() * (0.5 - 0.5 * (PI * t).cos())
                })
                .collect();
            let mut right = left.clone();
            for (left, right) in left.chunks_mut(128).zip(right.chunks_mut(128)) {
                stage.process(&mut [left, right]);
            }
            assert!(left.iter().chain(&right).all(|sample| sample.is_finite()));
            let steady = &left[left.len() - period * 4..];
            let (fundamental, peak, min_cycle_peak) = steady.chunks_exact(period).fold(
                (f64::INFINITY, 0.0_f64, f64::INFINITY),
                |(fundamental, peak, min_peak), cycle| {
                    let (re, im, cycle_peak) = cycle.iter().enumerate().fold(
                        (0.0, 0.0, 0.0_f64),
                        |(re, im, p), (i, &sample)| {
                            let (sin, cos) = (TAU * i as f64 / period as f64).sin_cos();
                            (re + sample * cos, im + sample * sin, p.max(sample.abs()))
                        },
                    );
                    (
                        fundamental.min(2.0 * re.hypot(im) / period as f64),
                        peak.max(cycle_peak),
                        min_peak.min(cycle_peak),
                    )
                },
            );
            let min_quarter_rms = steady
                .chunks_exact(period / 4)
                .map(|quarter| {
                    (quarter.iter().map(|x| x * x).sum::<f64>() / quarter.len() as f64).sqrt()
                })
                .fold(f64::INFINITY, f64::min);
            let stats = stage.last_circuit().unwrap().solve_stats();
            (fundamental, peak, min_cycle_peak, min_quarter_rms, stats)
        };

        let mut failures = Vec::new();
        // One representative wired feedback amp.
        for id in ["class_ab_ss_amp"] {
            let graph = harmonics_system(id).unwrap().to_config();
            let stage = Harmonics::try_new(&graph, rate, 2).unwrap();
            let wiring = FitWiring::new(&graph, "power").unwrap();
            let isolated = wiring.reference(None, rate).unwrap();
            let input = wiring.device.inputs[0].nominal_peak_v;
            let output = wiring.device.outputs[0].nominal_peak_v;
            for hz in [160.0, 40.0] {
                for db in [6.0, 12.0] {
                    for (path, stage, peak, scale) in [
                        ("playback", &stage, db_to_lin(db), 1.0),
                        ("isolated", &isolated, input * db_to_lin(db), output),
                    ] {
                        let (f1, peak, min_peak, quarter, stats) = render(stage.clone(), peak, hz);
                        eprintln!(
                            "{id} {path} {hz} Hz +{db} dBFS: f1={:.6} peak={:.6} min_peak={:.6} quietest_quarter={:.6} {stats:?}",
                            f1 / scale,
                            peak / scale,
                            min_peak / scale,
                            quarter / scale
                        );
                        if !(f1 > 0.08 * scale
                            && peak < 2.0 * scale
                            && min_peak > 0.12 * scale
                            && quarter > 0.025 * scale)
                        {
                            failures.push(format!("{id} {path} {hz} Hz +{db} dBFS"));
                        }
                    }
                }
            }
        }
        assert!(failures.is_empty(), "{failures:?}");
    }
    #[test]
    fn a_stereo_circuit_chassis_builds_one_two_channel_stage() {
        let circuit = HarmonicsCircuitModel {
            model: CircuitModel::LineStage(audivane_protocol::circuit::LINE_STAGE_REFERENCE),
            solver_rate: audivane_protocol::CircuitSolverRate::Output,
            input_network: None,
        };
        let amp = HarmonicsDevice::with_circuit("preamp", circuit, HARMONICS_LINE_PEAK_V);
        let graph = HarmonicsConfig::linear(vec![amp], HarmonicsInputJack::line(), 0.25);
        let mut stereo = Harmonics::try_new(&graph, 48_000.0, 2).unwrap();
        assert_eq!(
            stereo.series.iter().filter(|d| d.circuit.is_some()).count(),
            1
        );
        let mut left = vec![0.01; 32];
        let mut right = vec![0.02; 32];
        let mut mono = Harmonics::try_new(&graph, 48_000.0, 1).unwrap();
        let mut probe = right.clone();
        stereo.process(&mut [&mut left, &mut right]);
        mono.process(&mut [&mut probe]);
        assert_eq!(right, probe);
        assert_ne!(left, right);
    }
}
