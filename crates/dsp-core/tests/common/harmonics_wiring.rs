#![allow(
    dead_code,
    unused_imports,
    reason = "shared test wiring; each test binary uses part of it"
)]

use audivane_dsp_core::harmonics::HarmonicsAnalysisConfig;
use audivane_protocol::*;

use super::harmonics_reference as reference;

pub use reference::{fitted_system, reference_model};

pub fn reference_graph(id: &str, load: LoadRef, rate: f64) -> HarmonicsConfig {
    native_reference_graph(reference_model(id), reference::solver_rate(id), load, rate)
}

/// Run an explicit circuit model at its own full-scale voltage reference.
pub fn native_reference_graph(
    model: CircuitModel,
    solver_rate: CircuitSolverRate,
    load: LoadRef,
    rate: f64,
) -> HarmonicsConfig {
    let line_ohm = match &model {
        CircuitModel::LineStage(line) => match line.load {
            circuit::LineLoad::Resistor { ohm } => Some(ohm),
            _ => None,
        },
        _ => None,
    };
    let mut graph = native(model, solver_rate);
    graph.devices[0].outputs[0].impedance_ohm = 0.0;
    graph.devices[0].outputs[0].nominal_peak_v = 0.1;
    graph.devices.last_mut().unwrap().inputs[0].impedance =
        line_ohm.map_or(load, |ohm| LoadRef::Resistor { ohm });
    calibrate_native(graph, rate)
}

/// The study's tube line solver feeding its fitted solid-state power amp.
pub fn reference_preamp_graph(rate: f64) -> HarmonicsConfig {
    let mut graph = reference_graph(
        "tube_pre_ss_power",
        LoadRef::Resistor { ohm: 100_000.0 },
        rate,
    );
    let mut power = HarmonicsDevice::fitted_line("power", reference::preamp_power_curves());
    let line_out = graph.devices[1].outputs[0].nominal_peak_v;
    power.inputs[0].nominal_peak_v = line_out;
    power.outputs[0].nominal_peak_v = line_out;
    insert_after(&mut graph, "circuit", power, None);
    graph
}

pub fn fitted(analysis: HarmonicsAnalysisConfig) -> HarmonicsConfig {
    let mut amp = HarmonicsDevice::fitted_line("fit", analysis.layers);
    let mut load = HarmonicsInputJack::line();
    if let Some(output) = analysis.output_stage.filter(|stage| stage.enabled) {
        amp.outputs[0].level = HarmonicsJackLevel::Speaker;
        amp.outputs[0].impedance_ohm = output.source_ohm;
        load.level = HarmonicsJackLevel::Speaker;
        load.impedance = output.load_ref();
        let HarmonicsDeviceKind::Amplifier(model) = &mut amp.kind else {
            unreachable!()
        };
        model.approximation.as_mut().unwrap().output_network =
            Some(HarmonicsOutputNetwork::from_stage(&output));
    }
    let mut config = HarmonicsConfig::linear(vec![amp], load, HARMONICS_LINE_PEAK_V);
    config.enabled = analysis.enabled;
    config.dc_block = analysis.dc_block;
    config
}

pub fn native(model: CircuitModel, solver_rate: CircuitSolverRate) -> HarmonicsConfig {
    let mut load = HarmonicsInputJack::line();
    let circuit = HarmonicsCircuitModel {
        model,
        solver_rate,
        input_network: None,
    };
    load.level = circuit
        .output_level()
        .expect("a stock circuit fixes its output level");
    if load.level == HarmonicsJackLevel::Speaker {
        load.impedance = LoadRef::Archetype {
            id: output_stage::DEFAULT_LOAD.into(),
        };
        load.nominal_peak_v = 12.0;
    }
    let amp = HarmonicsDevice::with_circuit("circuit", circuit, load.nominal_peak_v);
    HarmonicsConfig::linear(vec![amp], load, HARMONICS_LINE_PEAK_V)
}

/// Without the amplifiers' input gains (their sensitivity, which the stock
/// calibration sets): the Source voltage alone sets the drive.
pub fn without_input_gains(mut cfg: HarmonicsConfig) -> HarmonicsConfig {
    for dev in &mut cfg.devices {
        if let HarmonicsDeviceKind::Amplifier(amp) = &mut dev.kind {
            amp.input_gain_db = 0.0;
        }
    }
    cfg
}

/// Set source and load jack peak voltages to the circuit's own native 0 dBFS
/// reference so 0 dBFS digital input equals `drive_v` and 1 kHz gain is 0 dB
/// (no input gain).
pub fn calibrate_native(cfg: HarmonicsConfig, rate: f64) -> HarmonicsConfig {
    let mut cfg = without_input_gains(cfg);
    let Ok(stage) = audivane_dsp_core::harmonics::Harmonics::try_new(&cfg, rate, 1) else {
        return cfg;
    };
    let Some(circuit) = stage.last_circuit() else {
        return cfg;
    };
    let (input_v, output_v) = circuit.native_voltage_reference();
    for dev in &mut cfg.devices {
        match dev.kind {
            HarmonicsDeviceKind::Source => {
                dev.outputs[0].nominal_peak_v = input_v;
                dev.outputs[0].impedance_ohm = 0.0;
            }
            HarmonicsDeviceKind::Load { .. } => {
                dev.inputs[0].nominal_peak_v = output_v.abs();
            }
            HarmonicsDeviceKind::Amplifier(_) => {
                dev.inputs[0].nominal_peak_v = input_v;
                dev.outputs[0].nominal_peak_v = output_v.abs();
            }
            HarmonicsDeviceKind::LoadBox { .. } | HarmonicsDeviceKind::Crossover { .. } => {}
        }
    }
    cfg
}

pub fn insert_after(
    graph: &mut HarmonicsConfig,
    id: &str,
    device: HarmonicsDevice,
    series_ohm: Option<f64>,
) {
    let edge = graph
        .edges
        .iter_mut()
        .find(|edge| edge.from.device == id)
        .unwrap();
    let to = edge.to.clone();
    edge.to = HarmonicsJackRef {
        device: device.id.clone(),
        jack: device.inputs[0].id.clone(),
    };
    graph.edges.push(HarmonicsEdge {
        from: HarmonicsJackRef {
            device: device.id.clone(),
            jack: device.outputs[0].id.clone(),
        },
        to,
        series_ohm,
    });
    graph.devices.push(device);
}
