//! The protocol's [`CustomCircuit`] to and from a [`Deck`].
//!
//! The stored circuit names its nodes and parts; the deck's jack data is
//! the amplifier's jacks (`.in` from the input jack's resistor and peak,
//! `.out` from the output jack's level and peak). Building goes through
//! the same [`DeckBuilder`] calls as the parser, `.in` and `.out` first, so
//! a deck read from a preset has the node order it had when imported.

use super::deck::{BuildError, Deck, DeckBuilder, GROUND, OutputLevel, PartKind};
use super::registry::ModelId;
use super::text::Unprintable;
use audivane_protocol::circuit::{
    CUSTOM_CIRCUIT_VERSION, CustomBjtModel, CustomBjtPins, CustomCircuit, CustomCurrentPins,
    CustomDiodeModel, CustomDiodePins, CustomJfetModel, CustomJfetPins, CustomMosfetModel,
    CustomMosfetPins, CustomPart, CustomPentodeModel, CustomPentodePins, CustomPort, CustomPorts,
    CustomPotPins, CustomTransformerModel, CustomTransformerPins, CustomTriodeModel,
    CustomTriodePins, CustomTwoPins, CustomVersionError, CustomVoltagePins,
};
use audivane_protocol::{HarmonicsInputJack, HarmonicsJackLevel, HarmonicsOutputJack, LoadRef};
use std::collections::HashSet;
use std::fmt;

/// Why a stored circuit does not build.
#[derive(Clone, Debug, PartialEq)]
pub enum WireError {
    /// Another version: refused whole.
    Version(CustomVersionError),
    /// The input jack's impedance is not a resistor.
    InputImpedance,
    /// `"0"` or a name listed twice in `nodes`.
    NodeList {
        node: String,
    },
    /// A pin or port names a node `nodes` does not list.
    UnknownNode {
        node: String,
    },
    /// A listed node nothing connects to.
    UnusedNode {
        node: String,
    },
    Build(BuildError),
}

impl fmt::Display for WireError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Version(e) => write!(f, "{e}"),
            Self::InputImpedance => {
                write!(f, "the input jack of a custom circuit needs a resistor")
            }
            Self::NodeList { node } if node == GROUND => {
                write!(f, "nodes lists ground (0), which is implied")
            }
            Self::NodeList { node } => write!(f, "nodes lists {node} twice"),
            Self::UnknownNode { node } => write!(f, "node {node} is not in nodes"),
            Self::UnusedNode { node } => write!(f, "node {node} connects to nothing"),
            Self::Build(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for WireError {}

impl From<BuildError> for WireError {
    fn from(e: BuildError) -> Self {
        Self::Build(e)
    }
}

impl From<ModelId> for CustomModelRef {
    fn from(id: ModelId) -> Self {
        use ModelId::*;
        match id {
            Silicon => Self::Diode(CustomDiodeModel::Silicon),
            TubeDiode => Self::Diode(CustomDiodeModel::Tube),
            HighMu => Self::Triode(CustomTriodeModel::HighMu),
            MediumMu => Self::Triode(CustomTriodeModel::MediumMu),
            LowMuPower => Self::Triode(CustomTriodeModel::LowMuPower),
            OtlMu2 => Self::Triode(CustomTriodeModel::OtlMu2),
            PpPentode => Self::Pentode(CustomPentodeModel::PpPentode),
            SmallN => Self::Bjt(CustomBjtModel::SmallN),
            SmallP => Self::Bjt(CustomBjtModel::SmallP),
            DriverN => Self::Bjt(CustomBjtModel::DriverN),
            DriverP => Self::Bjt(CustomBjtModel::DriverP),
            PowerN => Self::Bjt(CustomBjtModel::PowerN),
            PowerP => Self::Bjt(CustomBjtModel::PowerP),
            JfetN => Self::Jfet(CustomJfetModel::N),
            JfetP => Self::Jfet(CustomJfetModel::P),
            J113V1 => Self::Jfet(CustomJfetModel::J113V1),
            ClassAN => Self::Mosfet(CustomMosfetModel::ClassAN),
            ClassAP => Self::Mosfet(CustomMosfetModel::ClassAP),
            Se4k8 => Self::Transformer(CustomTransformerModel::Se4k8),
        }
    }
}

/// A registry model as the protocol names it, by part kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CustomModelRef {
    Diode(CustomDiodeModel),
    Triode(CustomTriodeModel),
    Pentode(CustomPentodeModel),
    Bjt(CustomBjtModel),
    Jfet(CustomJfetModel),
    Mosfet(CustomMosfetModel),
    Transformer(CustomTransformerModel),
}

impl From<CustomModelRef> for ModelId {
    fn from(m: CustomModelRef) -> Self {
        use CustomModelRef as R;
        match m {
            R::Diode(CustomDiodeModel::Silicon) => Self::Silicon,
            R::Diode(CustomDiodeModel::Tube) => Self::TubeDiode,
            R::Triode(CustomTriodeModel::HighMu) => Self::HighMu,
            R::Triode(CustomTriodeModel::MediumMu) => Self::MediumMu,
            R::Triode(CustomTriodeModel::LowMuPower) => Self::LowMuPower,
            R::Triode(CustomTriodeModel::OtlMu2) => Self::OtlMu2,
            R::Pentode(CustomPentodeModel::PpPentode) => Self::PpPentode,
            R::Bjt(CustomBjtModel::SmallN) => Self::SmallN,
            R::Bjt(CustomBjtModel::SmallP) => Self::SmallP,
            R::Bjt(CustomBjtModel::DriverN) => Self::DriverN,
            R::Bjt(CustomBjtModel::DriverP) => Self::DriverP,
            R::Bjt(CustomBjtModel::PowerN) => Self::PowerN,
            R::Bjt(CustomBjtModel::PowerP) => Self::PowerP,
            R::Jfet(CustomJfetModel::N) => Self::JfetN,
            R::Jfet(CustomJfetModel::P) => Self::JfetP,
            R::Jfet(CustomJfetModel::J113V1) => Self::J113V1,
            R::Mosfet(CustomMosfetModel::ClassAN) => Self::ClassAN,
            R::Mosfet(CustomMosfetModel::ClassAP) => Self::ClassAP,
            R::Transformer(CustomTransformerModel::Se4k8) => Self::Se4k8,
        }
    }
}

/// A part's node names in pin order (a transformer's ground included),
/// and its registry model when it has one.
fn pins(part: &CustomPart) -> (Vec<&str>, Option<CustomModelRef>) {
    fn v<'a>(names: &[&'a String]) -> Vec<&'a str> {
        names.iter().map(|s| s.as_str()).collect()
    }
    use CustomModelRef as M;
    use CustomPart as P;
    match part {
        P::Resistor { pins, .. } | P::Capacitor { pins, .. } | P::Inductor { pins, .. } => {
            (vec![pins.a.as_str(), pins.b.as_str()], None)
        }
        P::VoltageSource { pins, .. } => (vec![pins.plus.as_str(), pins.minus.as_str()], None),
        P::CurrentSource { pins, .. } => (vec![pins.from.as_str(), pins.to.as_str()], None),
        P::Pot { pins, .. } => (v(&[&pins.top, &pins.wiper, &pins.bottom]), None),
        P::Diode { pins, model, .. } => (v(&[&pins.anode, &pins.cathode]), Some(M::Diode(*model))),
        P::Triode { pins, model, .. } => (
            v(&[&pins.plate, &pins.grid, &pins.cathode]),
            Some(M::Triode(*model)),
        ),
        P::Pentode { pins, model, .. } => (
            v(&[&pins.plate, &pins.grid, &pins.screen, &pins.cathode]),
            Some(M::Pentode(*model)),
        ),
        P::Bjt { pins, model, .. } => (
            v(&[&pins.collector, &pins.base, &pins.emitter]),
            Some(M::Bjt(*model)),
        ),
        P::Jfet { pins, model, .. } => (
            v(&[&pins.drain, &pins.gate, &pins.source]),
            Some(M::Jfet(*model)),
        ),
        P::Mosfet { pins, model, .. } => (
            v(&[&pins.drain, &pins.gate, &pins.source]),
            Some(M::Mosfet(*model)),
        ),
        P::OutputTransformer { pins, model, .. } => (
            vec![
                pins.plate.as_str(),
                pins.rail.as_str(),
                pins.out.as_str(),
                GROUND,
            ],
            Some(M::Transformer(*model)),
        ),
    }
}

/// Build the deck a stored circuit describes, with its jacks' data.
pub fn deck_from_wire(
    circuit: &CustomCircuit,
    input: &HarmonicsInputJack,
    output: &HarmonicsOutputJack,
) -> Result<Deck, WireError> {
    circuit.check_version().map_err(WireError::Version)?;
    let LoadRef::Resistor { ohm: rin } = input.impedance else {
        return Err(WireError::InputImpedance);
    };
    // Bounded before anything is indexed: the builder refuses the
    // overflow, the list only needs to be short enough to scan.
    if circuit.nodes.len() > 4 * super::MAX_NODES || circuit.parts.len() > 2 * super::MAX_PARTS {
        return Err(WireError::Build(
            if circuit.parts.len() > 2 * super::MAX_PARTS {
                BuildError::TooManyParts {
                    max: super::MAX_PARTS,
                }
            } else {
                BuildError::TooManyNodes {
                    max: super::MAX_NODES,
                }
            },
        ));
    }
    let mut listed = HashSet::new();
    for node in &circuit.nodes {
        if node == GROUND || !listed.insert(node.as_str()) {
            return Err(WireError::NodeList { node: node.clone() });
        }
    }
    let mut used = HashSet::new();
    let mut known = |node: &str| {
        if node == GROUND {
            return Ok(());
        }
        if !listed.contains(node) {
            return Err(WireError::UnknownNode { node: node.into() });
        }
        used.insert(node.to_string());
        Ok(())
    };
    known(&circuit.ports.input.node)?;
    known(&circuit.ports.output.node)?;
    for part in &circuit.parts {
        for node in pins(part).0 {
            known(node)?;
        }
    }
    if let Some(node) = circuit.nodes.iter().find(|n| !used.contains(n.as_str())) {
        return Err(WireError::UnusedNode { node: node.clone() });
    }

    #[cfg(target_arch = "wasm32")]
    if circuit.expert.is_some() {
        return Err(WireError::Version(
            audivane_protocol::circuit::CustomVersionError {
                found: circuit.version,
            },
        ));
    }
    let mut d = circuit
        .expert
        .map_or_else(DeckBuilder::new, DeckBuilder::expert);
    d.set_input(&circuit.ports.input.node, rin, input.nominal_peak_v)?;
    let level = match output.level {
        HarmonicsJackLevel::Line => OutputLevel::Line,
        HarmonicsJackLevel::Speaker => OutputLevel::Speaker,
    };
    d.set_output(&circuit.ports.output.node, level, output.nominal_peak_v)?;
    for part in &circuit.parts {
        use CustomPart as P;
        match part {
            P::Resistor { id, pins, ohm } => d.resistor(id, &pins.a, &pins.b, *ohm)?,
            P::Capacitor { id, pins, farad } => d.capacitor(id, &pins.a, &pins.b, *farad)?,
            P::Inductor { id, pins, henry } => d.inductor(id, &pins.a, &pins.b, *henry)?,
            P::VoltageSource { id, pins, volts } => {
                d.voltage(id, &pins.plus, &pins.minus, *volts)?
            }
            P::CurrentSource { id, pins, amps } => d.current(id, &pins.from, &pins.to, *amps)?,
            P::Pot {
                id,
                pins,
                ohm,
                fraction,
            } => d.pot(id, &pins.top, &pins.wiper, &pins.bottom, *ohm, *fraction)?,
            _ => {
                let (nodes, model) = pins(part);
                let model = model.expect("a device part names its model");
                let overrides = match part {
                    CustomPart::Jfet { overrides, .. }
                    | CustomPart::Mosfet { overrides, .. }
                    | CustomPart::Bjt { overrides, .. } => *overrides,
                    _ => Default::default(),
                };
                d.part_with_overrides(part.id(), &nodes, model.into(), overrides)?;
            }
        }
    }
    Ok(d.finish()?)
}

/// The jack data a deck carries, as the amplifier's jacks.
#[derive(Clone, Debug, PartialEq)]
pub struct DeckJacks {
    pub input: HarmonicsInputJack,
    /// The output impedance is the jack's fitted Thevenin value; a custom
    /// circuit derives its own from its parts at playback, so this is 0 until
    /// then.
    pub output: HarmonicsOutputJack,
}

/// The stored form of a deck and its jacks. Research models outside the
/// registry have no stored form.
pub fn wire_from_deck(deck: &Deck) -> Result<(CustomCircuit, DeckJacks), Unprintable> {
    let name = |n| deck.node_name(n).to_string();
    let two = |a, b| CustomTwoPins {
        a: name(a),
        b: name(b),
    };
    let mut parts = Vec::with_capacity(deck.parts.len());
    for part in &deck.parts {
        let id = part.id.clone();
        parts.push(match &part.kind {
            &PartKind::R { a, b, ohm } => CustomPart::Resistor {
                id,
                pins: two(a, b),
                ohm,
            },
            &PartKind::C { a, b, farad } => CustomPart::Capacitor {
                id,
                pins: two(a, b),
                farad,
            },
            &PartKind::L { a, b, henry } => CustomPart::Inductor {
                id,
                pins: two(a, b),
                henry,
            },
            &PartKind::V { plus, minus, volts } => CustomPart::VoltageSource {
                id,
                pins: CustomVoltagePins {
                    plus: name(plus),
                    minus: name(minus),
                },
                volts,
            },
            &PartKind::I { from, to, amps } => CustomPart::CurrentSource {
                id,
                pins: CustomCurrentPins {
                    from: name(from),
                    to: name(to),
                },
                amps,
            },
            &PartKind::Pot {
                top,
                wiper,
                bottom,
                ohm,
                fraction,
            } => CustomPart::Pot {
                id,
                pins: CustomPotPins {
                    top: name(top),
                    wiper: name(wiper),
                    bottom: name(bottom),
                },
                ohm,
                fraction,
            },
            PartKind::Device { nodes, .. } => {
                let model = part
                    .registry
                    .ok_or_else(|| Unprintable { id: id.clone() })?;
                let n = |j: usize| name(nodes[j]);
                match CustomModelRef::from(model) {
                    CustomModelRef::Diode(model) => CustomPart::Diode {
                        id,
                        pins: CustomDiodePins {
                            anode: n(0),
                            cathode: n(1),
                        },
                        model,
                    },
                    CustomModelRef::Triode(model) => CustomPart::Triode {
                        id,
                        pins: CustomTriodePins {
                            plate: n(0),
                            grid: n(1),
                            cathode: n(2),
                        },
                        model,
                    },
                    CustomModelRef::Pentode(model) => CustomPart::Pentode {
                        id,
                        pins: CustomPentodePins {
                            plate: n(0),
                            grid: n(1),
                            screen: n(2),
                            cathode: n(3),
                        },
                        model,
                    },
                    CustomModelRef::Bjt(model) => CustomPart::Bjt {
                        overrides: part.overrides,
                        id,
                        pins: CustomBjtPins {
                            collector: n(0),
                            base: n(1),
                            emitter: n(2),
                        },
                        model,
                    },
                    CustomModelRef::Jfet(model) => CustomPart::Jfet {
                        overrides: part.overrides,
                        id,
                        pins: CustomJfetPins {
                            drain: n(0),
                            gate: n(1),
                            source: n(2),
                        },
                        model,
                    },
                    CustomModelRef::Mosfet(model) => CustomPart::Mosfet {
                        overrides: part.overrides,
                        id,
                        pins: CustomMosfetPins {
                            drain: n(0),
                            gate: n(1),
                            source: n(2),
                        },
                        model,
                    },
                    CustomModelRef::Transformer(model) => CustomPart::OutputTransformer {
                        id,
                        pins: CustomTransformerPins {
                            plate: n(0),
                            rail: n(1),
                            out: n(2),
                        },
                        model,
                    },
                }
            }
        });
    }
    let nodes = (1..=deck.nodes())
        .map(|n| deck.node_name(n))
        .filter(|n| !n.contains('.'))
        .map(String::from)
        .collect();
    let (input, output) = (deck.input, deck.output);
    let circuit = CustomCircuit {
        version: if deck.expert() {
            audivane_protocol::circuit::CUSTOM_CIRCUIT_EXPERT_VERSION
        } else {
            CUSTOM_CIRCUIT_VERSION
        },
        expert: deck.policy,
        nodes,
        ports: CustomPorts {
            input: CustomPort {
                node: name(input.node),
            },
            output: CustomPort {
                node: name(output.node),
            },
        },
        parts,
    };
    let jacks = DeckJacks {
        input: HarmonicsInputJack {
            level: HarmonicsJackLevel::Line,
            id: "in".into(),
            impedance: LoadRef::Resistor { ohm: input.rin_ohm },
            nominal_peak_v: input.peak_v,
        },
        output: HarmonicsOutputJack {
            id: "out".into(),
            level: match output.level {
                OutputLevel::Line => HarmonicsJackLevel::Line,
                OutputLevel::Speaker => HarmonicsJackLevel::Speaker,
            },
            impedance_ohm: 0.0,
            nominal_peak_v: output.peak_v,
        },
    };
    Ok((circuit, jacks))
}

/// Make `device` (an amplifier) play `circuit` with the deck's jack data:
/// the circuit becomes its active model (no approximation), its input
/// jack takes `.in`'s termination and peak, its output jack `.out`'s level
/// and peak. Jack IDs stay, so the wiring's edges still hold. Errs on
/// anything but an amplifier with one input and one output.
pub fn install(
    device: &mut audivane_protocol::HarmonicsDevice,
    circuit: CustomCircuit,
    jacks: &DeckJacks,
) -> Result<(), String> {
    use audivane_protocol::{
        CircuitModel, CircuitSolverRate, HarmonicsCircuitModel, HarmonicsDeviceKind,
        HarmonicsModelKind,
    };
    let ([input], [output], HarmonicsDeviceKind::Amplifier(amp)) = (
        device.inputs.as_mut_slice(),
        device.outputs.as_mut_slice(),
        &mut device.kind,
    ) else {
        return Err("a custom circuit goes in an amplifier with one input and one output".into());
    };
    input.impedance = jacks.input.impedance.clone();
    input.nominal_peak_v = jacks.input.nominal_peak_v;
    output.level = jacks.output.level;
    output.impedance_ohm = jacks.output.impedance_ohm;
    output.nominal_peak_v = jacks.output.nominal_peak_v;
    amp.input_gain_db = 0.0;
    amp.preset = None;
    use std::hash::{BuildHasher, RandomState};
    let revision =
        RandomState::new().hash_one(format!("{circuit:?}:{jacks:?}:{:?}", amp.import_revision));
    amp.import_revision = Some(format!("{revision:016x}"));
    amp.circuit = Some(Box::new(HarmonicsCircuitModel {
        model: CircuitModel::Custom(Box::new(circuit)),
        solver_rate: CircuitSolverRate::Standard,
        input_network: None,
    }));
    amp.approximation = None;
    amp.active_model = HarmonicsModelKind::Circuit;
    Ok(())
}

#[cfg(test)]
mod tests;
