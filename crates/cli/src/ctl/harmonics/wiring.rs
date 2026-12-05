//! Editing one box at a time in the stored graph.

use super::*;
use audivane_protocol::{
    HarmonicsAmplifier, HarmonicsApproximation, HarmonicsDevice, HarmonicsDeviceKind,
    HarmonicsInputJack, HarmonicsJackLevel, HarmonicsJackRef, HarmonicsModelKind,
    HarmonicsOutputNetwork,
};

pub(super) fn layers(config: &HarmonicsConfig) -> impl Iterator<Item = &HarmonicsLayer> {
    config
        .devices
        .iter()
        .filter_map(HarmonicsDevice::active_approximation)
        .flat_map(|fit| &fit.layers)
}

fn fitted_amplifier(config: &mut HarmonicsConfig) -> CtlResult<&mut HarmonicsApproximation> {
    let mut fits = config
        .devices
        .iter_mut()
        .filter_map(|device| match &mut device.kind {
            HarmonicsDeviceKind::Amplifier(amp)
                if amp.active_model == HarmonicsModelKind::Approximation =>
            {
                amp.approximation.as_mut()
            }
            _ => None,
        });
    let fit = fits
        .next()
        .ok_or_else(|| anyhow::anyhow!("no active fitted device"))?;
    if fits.next().is_some() {
        bail!("select the device in the editor when the graph has multiple fittings");
    }
    Ok(fit)
}

pub(super) fn editable_layers(config: &mut HarmonicsConfig) -> CtlResult<&mut Vec<HarmonicsLayer>> {
    Ok(&mut fitted_amplifier(config)?.layers)
}

fn terminal(config: &HarmonicsConfig) -> CtlResult<usize> {
    let mut loads = config
        .devices
        .iter()
        .enumerate()
        .filter(|(_, device)| matches!(&device.kind, HarmonicsDeviceKind::Load { .. }));
    let (index, load) = loads
        .next()
        .ok_or_else(|| anyhow::anyhow!("no terminal load"))?;
    if loads.next().is_some() || load.inputs.len() != 1 {
        bail!("expected a single terminal load");
    }
    Ok(index)
}

fn terminal_edge(config: &HarmonicsConfig) -> CtlResult<usize> {
    let load = terminal(config)?;
    Ok(config
        .edges
        .iter()
        .position(|edge| edge.to.device == config.devices[load].id)
        .ok_or_else(|| anyhow::anyhow!("the terminal load is disconnected"))?)
}

fn terminal_device(config: &HarmonicsConfig) -> CtlResult<usize> {
    let edge = &config.edges[terminal_edge(config)?];
    config
        .devices
        .iter()
        .position(|d| d.id == edge.from.device)
        .ok_or_else(|| anyhow::anyhow!("unknown upstream device").into())
}

pub(super) fn append_device(
    config: &mut HarmonicsConfig,
    mut device: HarmonicsDevice,
) -> CtlResult<()> {
    let edge = terminal_edge(config)?;
    let from = config.edges[edge].from.clone();
    let id = (0..)
        .map(|i| format!("cli-{i}"))
        .find(|id| config.devices.iter().all(|d| &d.id != id))
        .unwrap();
    device.id = id.clone();
    config.edges[edge].from = HarmonicsJackRef {
        device: id.clone(),
        jack: device.outputs[0].id.clone(),
    };
    config.edges.push(audivane_protocol::HarmonicsEdge {
        from,
        to: HarmonicsJackRef {
            device: id,
            jack: device.inputs[0].id.clone(),
        },
        series_ohm: None,
    });
    config.devices.push(device);
    Ok(())
}

pub(super) fn set_terminal(
    config: &mut HarmonicsConfig,
    level: HarmonicsJackLevel,
    impedance: LoadRef,
    nominal_peak_v: f64,
) -> CtlResult<()> {
    let index = terminal(config)?;
    let jack = &mut config.devices[index].inputs[0];
    jack.level = level;
    jack.impedance = impedance;
    jack.nominal_peak_v = nominal_peak_v;
    Ok(())
}

pub(in crate::ctl) fn output_stage(config: &HarmonicsConfig) -> Option<OutputStage> {
    let index = terminal_device(config).ok()?;
    let load = &config.devices[terminal(config).ok()?].inputs[0].impedance;
    let device = &config.devices[index];
    let fit = device.active_approximation()?;
    let network = fit.output_network.as_ref()?;
    Some(network.terminated(device.outputs[0].impedance_ohm, load.clone()))
}

pub(super) fn set_output_stage(config: &mut HarmonicsConfig, stage: &OutputStage) -> CtlResult<()> {
    let mut index = terminal_device(config)?;
    if matches!(config.devices[index].kind, HarmonicsDeviceKind::Source) {
        append_device(config, HarmonicsDevice::fitted_line("", Vec::new()))?;
        index = config.devices.len() - 1;
    }
    let device = &mut config.devices[index];
    let HarmonicsDeviceKind::Amplifier(amp) = &mut device.kind else {
        bail!("the terminal device has no fitted output network");
    };
    if amp.circuit.is_some() {
        bail!("edit the output network of this circuit in the device editor");
    }
    let fit = amp.approximation.as_mut().expect("fitted device");
    if stage.enabled {
        fit.output_network = Some(HarmonicsOutputNetwork::from_stage(stage));
        device.outputs[0].level = HarmonicsJackLevel::Speaker;
        device.outputs[0].impedance_ohm = stage.source_ohm;
        set_terminal(
            config,
            HarmonicsJackLevel::Speaker,
            stage.load_ref(),
            audivane_protocol::HARMONICS_LINE_PEAK_V,
        )?;
    } else {
        fit.output_network = None;
        for layer in &mut fit.layers {
            if let HarmonicsLayer::Flux(core) = layer {
                core.follow_output = None;
            }
        }
        device.outputs[0].level = HarmonicsJackLevel::Line;
        device.outputs[0].impedance_ohm = 0.0;
        let jack = HarmonicsInputJack::line();
        set_terminal(config, jack.level, jack.impedance, jack.nominal_peak_v)?;
    }
    Ok(())
}

pub(super) fn circuit_amplifier(
    config: &mut HarmonicsConfig,
) -> CtlResult<&mut HarmonicsAmplifier> {
    let mut amps = config
        .devices
        .iter_mut()
        .filter_map(|device| match &mut device.kind {
            HarmonicsDeviceKind::Amplifier(amp) if amp.circuit.is_some() => Some(amp),
            _ => None,
        });
    let amp = amps
        .next()
        .ok_or_else(|| anyhow::anyhow!("no circuit device"))?;
    if amps.next().is_some() {
        bail!("select the circuit in the editor when multiple circuits are wired");
    }
    Ok(amp)
}
