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

pub fn load(config: &mut HarmonicsConfig) -> &mut HarmonicsInputJack {
    &mut config
        .devices
        .iter_mut()
        .find(|device| matches!(device.kind, HarmonicsDeviceKind::Load { .. }))
        .expect("fixture load")
        .inputs[0]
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

/// The custom circuit deck the tests store: the stock tube line stage as
/// deck text.
pub const CUSTOM_DECK: &str = "\
.in in 100k 0.5
.out out line 2.83
Vb b 0 dc 250
R1 in g 1k
R2 b p 22k
R3 k 0 1.5k
T1 p g k medium_mu
C1 p out 2.2u
.end
";

/// The stock `tube_output_stage` system with its amplifier playing
/// [`CUSTOM_DECK`].
pub fn custom_circuit_config() -> HarmonicsConfig {
    custom_config_with(CUSTOM_DECK)
}

/// [`custom_circuit_config`] with the grid resistor swapped for a
/// capacitor: it builds and stores, and admission refuses it with
/// [`REFUSED_DECK_REASON`].
pub fn refused_circuit_config() -> HarmonicsConfig {
    custom_config_with(&CUSTOM_DECK.replace("R1 in g 1k", "C9 in g 100n"))
}

/// Admission's refusal of [`refused_circuit_config`].
pub const REFUSED_DECK_REASON: &str = "Node g has no DC return.";

fn custom_config_with(text: &str) -> HarmonicsConfig {
    use audivane_dsp_core::harmonics::circuit::custom;
    let mut config = harmonics_system("tube_output_stage").unwrap().to_config();
    let parsed = custom::parse(text).unwrap();
    let (circuit, jacks) = custom::wire_from_deck(&parsed.deck).unwrap();
    let device = config
        .devices
        .iter_mut()
        .find(|device| matches!(device.kind, HarmonicsDeviceKind::Amplifier(_)))
        .expect("fixture amplifier");
    custom::install(device, circuit, &jacks).unwrap();
    config
}

pub fn expert_circuit_config() -> HarmonicsConfig {
    use audivane_protocol::{CircuitModel, CustomCircuitExpert};
    let mut graph = custom_circuit_config();
    let circuit = graph.active_circuits_mut().next().unwrap();
    let CircuitModel::Custom(deck) = &mut circuit.model else {
        unreachable!()
    };
    deck.version = audivane_protocol::circuit::CUSTOM_CIRCUIT_EXPERT_VERSION;
    deck.expert = Some(CustomCircuitExpert::Full);
    graph
}
