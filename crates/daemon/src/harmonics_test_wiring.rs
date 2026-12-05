use audivane_protocol::*;

pub fn amplifier(config: &mut HarmonicsConfig) -> &mut HarmonicsAmplifier {
    config
        .devices
        .iter_mut()
        .rev()
        .find_map(|device| match &mut device.kind {
            HarmonicsDeviceKind::Amplifier(amp) => Some(amp),
            _ => None,
        })
        .expect("fixture amplifier")
}

pub fn set_circuit(config: &mut HarmonicsConfig, active: bool) {
    amplifier(config).active_model = if active {
        HarmonicsModelKind::Circuit
    } else {
        HarmonicsModelKind::Approximation
    };
}

pub fn layers(config: &mut HarmonicsConfig) -> &mut Vec<HarmonicsLayer> {
    &mut amplifier(config)
        .approximation
        .as_mut()
        .expect("fixture approximation")
        .layers
}

pub fn load(config: &mut HarmonicsConfig) -> &mut HarmonicsInputJack {
    &mut config
        .devices
        .iter_mut()
        .find(|device| matches!(device.kind, HarmonicsDeviceKind::Load { .. }))
        .expect("fixture load")
        .inputs[0]
}

pub fn adjust_source(config: &mut HarmonicsConfig, peak_v: f64) {
    config
        .devices
        .iter_mut()
        .find(|device| matches!(device.kind, HarmonicsDeviceKind::Source))
        .expect("fixture source")
        .outputs[0]
        .nominal_peak_v = peak_v;
}

pub fn insert_before(
    config: &mut HarmonicsConfig,
    id: &str,
    device: HarmonicsDevice,
    series_ohm: Option<f64>,
) {
    let edge = config
        .edges
        .iter_mut()
        .find(|edge| edge.to.device == id)
        .unwrap();
    let to = edge.to.clone();
    edge.to = HarmonicsJackRef {
        device: device.id.clone(),
        jack: device.inputs[0].id.clone(),
    };
    config.edges.push(HarmonicsEdge {
        from: HarmonicsJackRef {
            device: device.id.clone(),
            jack: device.outputs[0].id.clone(),
        },
        to,
        series_ohm,
    });
    config.devices.push(device);
}
