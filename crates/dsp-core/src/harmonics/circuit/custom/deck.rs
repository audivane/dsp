//! The deck builder, the finished deck and its source map.
//!
//! The parser maps each statement to one [`DeckBuilder`] call, so
//! every value and size rule of the file contract lives in this file and
//! fails with a typed [`BuildError`] that names the part.
//! [`DeckBuilder::finish`] checks the whole and returns an immutable
//! [`Deck`], the only thing the gate and the compiler accept. Where each
//! statement came from stays in a [`SourceMap`] beside the deck.

use super::model::Model;
use super::parts::bjt::BjtModel;
use super::parts::diode::DiodeLaw;
use super::parts::mosfet::MosfetModel;
use super::parts::triode::TriodeModel;
use super::parts::xfmr::TransformerModel;
use super::registry::{ModelId, Support, Wiring};
use crate::harmonics::circuit::solver::dk::Elem;
use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;

/// Non-ground nodes.
pub const MAX_NODES: usize = 24;
/// Nonlinear ports.
pub const MAX_PORTS: usize = 8;
/// Capacitors and inductors.
pub const MAX_REACTIVES: usize = 8;
/// Sources, counting the input and the load's history.
pub const MAX_SOURCES: usize = 8;
/// Parts, counting each pot once.
pub const MAX_PARTS: usize = 64;
/// Off-diagonal Jacobian entries over all parts.
pub const MAX_COUPLINGS: usize = 10;

/// The sources a deck always has beside its own: the input and the load
/// history.
const IMPLIED_SOURCES: usize = 2;

/// Value ranges (SI units).
pub const OHM: (f64, f64) = (0.1, 100e6);
pub const FARAD: (f64, f64) = (1e-12, 0.1);
pub const HENRY: (f64, f64) = (1e-6, 500.0);
pub const MAX_VOLTS: f64 = 1000.0;
pub const MAX_AMPS: f64 = 10.0;
pub const INPUT_OHM: (f64, f64) = (50.0, 1e6);
pub const PEAK_VOLTS: (f64, f64) = (0.01, 1000.0);
/// A pot's end resistor never falls below this, ohm.
pub const POT_FLOOR: f64 = 0.1;

/// Ground's name.
pub const GROUND: &str = "0";

/// What the output drives (the load itself stays outside the deck).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutputLevel {
    Line,
    Speaker,
}

#[derive(Clone, Debug, PartialEq)]
pub enum BuildError {
    /// An ID or node name outside `[a-z0-9_]{1,32}`.
    BadName {
        name: String,
    },
    /// The element ID does not start with the part's letter.
    WrongLetter {
        id: String,
        letter: char,
    },
    DuplicateId {
        id: String,
    },
    /// A value outside its range (or not finite).
    OutOfRange {
        id: String,
        what: &'static str,
        value: f64,
        min: f64,
        max: f64,
    },
    /// Both ends of a two-terminal part on one node.
    Shorted {
        id: String,
    },
    /// A device bound to the wrong number of nodes.
    Terminals {
        id: String,
        want: usize,
        got: usize,
    },
    TooManyNodes {
        max: usize,
    },
    TooManyPorts {
        max: usize,
    },
    TooManyReactives {
        max: usize,
    },
    TooManySources {
        max: usize,
    },
    TooManyParts {
        max: usize,
    },
    TooManyCouplings {
        max: usize,
    },
    /// A second `.in` or `.out`.
    Repeated {
        what: &'static str,
    },
    /// No `.in`, `.out` or nonlinear part.
    Missing {
        what: &'static str,
    },
    /// `.in` or `.out` on ground.
    OnGround {
        what: &'static str,
    },
    /// A part wired against its own rules (a transformer's secondary).
    Wiring {
        id: String,
        reason: &'static str,
    },
    /// A model the registry blocks.
    Blocked {
        id: String,
        model: &'static str,
        reason: &'static str,
    },
}

impl BuildError {
    /// The element ID (or `.in`, `.out`) the error names, if any: the key
    /// into a [`SourceMap`].
    pub fn subject(&self) -> Option<&str> {
        match self {
            Self::WrongLetter { id, .. }
            | Self::DuplicateId { id }
            | Self::OutOfRange { id, .. }
            | Self::Shorted { id }
            | Self::Terminals { id, .. }
            | Self::Wiring { id, .. }
            | Self::Blocked { id, .. } => Some(id),
            Self::Repeated { what } | Self::OnGround { what } => Some(what),
            _ => None,
        }
    }
}

impl fmt::Display for BuildError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BadName { name } => write!(f, "{name:?} is not a valid name"),
            Self::WrongLetter { id, letter } => {
                write!(f, "{id} must start with {}", letter.to_ascii_uppercase())
            }
            Self::DuplicateId { id } => write!(f, "{id} is defined twice"),
            Self::OutOfRange {
                id,
                what,
                value,
                min,
                max,
            } => write!(f, "{id} {what} {value:e} outside {min:e} to {max:e}"),
            Self::Shorted { id } => write!(f, "{id} has both ends on one node"),
            Self::Terminals { id, want, got } => {
                write!(f, "{id} needs {want} nodes, got {got}")
            }
            Self::TooManyNodes { max } => write!(f, "more than {max} nodes"),
            Self::TooManyPorts { max } => write!(f, "nonlinear ports exceed {max}"),
            Self::TooManyReactives { max } => {
                write!(f, "more than {max} capacitors and inductors")
            }
            Self::TooManySources { max } => {
                write!(f, "more than {max} sources with the input and load")
            }
            Self::TooManyParts { max } => write!(f, "more than {max} parts"),
            Self::TooManyCouplings { max } => {
                write!(f, "device couplings exceed {max}")
            }
            Self::Repeated { what } => write!(f, "a second {what}"),
            Self::Missing { what } => write!(f, "no {what}"),
            Self::OnGround { what } => write!(f, "{what} on ground"),
            Self::Wiring { id, reason } => write!(f, "{id} {reason}"),
            Self::Blocked { id, model, reason } => {
                write!(f, "{id}: {model} is not available: {reason}")
            }
        }
    }
}

impl std::error::Error for BuildError {}

/// A node: 0 is ground, user nodes are 1..=[`MAX_NODES`].
pub type Node = usize;

/// A part's linear element ([`Model::elements`], local node indices) on
/// the deck's nodes.
pub(super) fn on_nodes(e: Elem, nodes: &[Node]) -> Elem {
    match e {
        Elem::R(a, b, ohm) => Elem::R(nodes[a], nodes[b], ohm),
        Elem::C(a, b, farad) => Elem::C(nodes[a], nodes[b], farad),
        Elem::L(a, b, henry) => Elem::L(nodes[a], nodes[b], henry),
    }
}

/// An element's two local nodes.
fn ends(e: &Elem) -> (usize, usize) {
    match *e {
        Elem::R(a, b, _) | Elem::C(a, b, _) | Elem::L(a, b, _) => (a, b),
    }
}

#[derive(Clone, Debug)]
pub(super) enum PartKind {
    R {
        a: Node,
        b: Node,
        ohm: f64,
    },
    C {
        a: Node,
        b: Node,
        farad: f64,
    },
    L {
        a: Node,
        b: Node,
        henry: f64,
    },
    V {
        plus: Node,
        minus: Node,
        volts: f64,
    },
    /// DC current from `from` through the source into `to`.
    I {
        from: Node,
        to: Node,
        amps: f64,
    },
    Pot {
        top: Node,
        wiper: Node,
        bottom: Node,
        ohm: f64,
        fraction: f64,
    },
    /// `nodes` are the terminals', then the internal nodes'.
    Device {
        nodes: Vec<Node>,
        model: Arc<dyn Model>,
    },
}

impl PartKind {
    /// The part has a terminal on `node`.
    fn touches(&self, node: Node) -> bool {
        match self {
            &PartKind::R { a, b, .. } | &PartKind::C { a, b, .. } | &PartKind::L { a, b, .. } => {
                a == node || b == node
            }
            &PartKind::V { plus, minus, .. } => plus == node || minus == node,
            &PartKind::I { from, to, .. } => from == node || to == node,
            &PartKind::Pot {
                top, wiper, bottom, ..
            } => [top, wiper, bottom].contains(&node),
            PartKind::Device { nodes, .. } => nodes.contains(&node),
        }
    }
}

#[derive(Clone, Debug)]
pub(super) struct Part {
    pub id: String,
    pub kind: PartKind,
    /// A device's registry entry when it came through
    /// [`DeckBuilder::part`]; other parts and research models handed to
    /// [`DeckBuilder::device`] have none.
    pub registry: Option<ModelId>,
    pub overrides: audivane_protocol::circuit::CustomOverrides,
}

#[derive(Clone, Copy, Debug)]
pub struct Input {
    pub node: Node,
    pub rin_ohm: f64,
    pub peak_v: f64,
}

#[derive(Clone, Copy, Debug)]
pub struct Output {
    pub node: Node,
    pub level: OutputLevel,
    pub peak_v: f64,
}

/// A deck under construction. Every call checks its own values and the
/// running size limits; [`Self::finish`] checks the whole and returns the
/// finished [`Deck`].
#[derive(Clone, Debug, Default)]
pub struct DeckBuilder {
    expert: Option<audivane_protocol::CustomCircuitExpert>,
    offline: bool,
    names: Vec<String>,
    index: HashMap<String, Node>,
    parts: Vec<Part>,
    ids: HashMap<String, usize>,
    input: Option<Input>,
    output: Option<Output>,
    ports: usize,
    reactives: usize,
    sources: usize,
    couplings: usize,
}

/// A finished deck: one input, one output, at least one nonlinear port,
/// every value, limit and wiring rule checked. Immutable; [`super::admit`]
/// and [`super::compile`] take nothing else.
#[derive(Clone, Debug)]
pub struct Deck {
    pub(super) policy: Option<audivane_protocol::CustomCircuitExpert>,
    names: Vec<String>,
    pub(super) parts: Vec<Part>,
    pub(super) input: Input,
    pub(super) output: Output,
    ports: usize,
    reactives: usize,
    sources: usize,
    couplings: usize,
}

/// A deck's size against the limits: what an import reports.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Size {
    /// Non-ground nodes, parts' internal nodes included.
    pub nodes: usize,
    /// Nonlinear ports.
    pub ports: usize,
    /// Capacitors and inductors, parts' own included.
    pub reactives: usize,
    /// Sources, counting the input and the load history.
    pub sources: usize,
    /// Parts, counting each pot once.
    pub parts: usize,
    /// Off-diagonal Jacobian entries.
    pub couplings: usize,
}

impl Size {
    /// Resource envelope for the separately allocated Expert solver.
    pub const EXPERT: Size = Size {
        nodes: 64,
        ports: 24,
        reactives: 24,
        sources: 16,
        parts: 64,
        couplings: 48,
    };

    pub fn fits(self, limits: Self) -> bool {
        self.nodes <= limits.nodes
            && self.ports <= limits.ports
            && self.reactives <= limits.reactives
            && self.sources <= limits.sources
            && self.parts <= limits.parts
            && self.couplings <= limits.couplings
    }

    pub(super) const OFFLINE: Size = Size {
        nodes: 128,
        ports: 128,
        reactives: 128,
        sources: 64,
        parts: 512,
        couplings: 512,
    };

    /// The limits ([`MAX_NODES`] and the rest).
    pub const LIMITS: Size = Size {
        nodes: MAX_NODES,
        ports: MAX_PORTS,
        reactives: MAX_REACTIVES,
        sources: MAX_SOURCES,
        parts: MAX_PARTS,
        couplings: MAX_COUPLINGS,
    };
}

pub(super) fn valid_name(s: &str) -> bool {
    (1..=32).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

fn range(
    id: &str,
    what: &'static str,
    value: f64,
    (min, max): (f64, f64),
) -> Result<f64, BuildError> {
    if value.is_finite() && value >= min && value <= max {
        Ok(value)
    } else {
        Err(BuildError::OutOfRange {
            id: id.into(),
            what,
            value,
            min,
            max,
        })
    }
}

fn node_name(names: &[String], n: Node) -> &str {
    if n == 0 { GROUND } else { &names[n - 1] }
}

impl DeckBuilder {
    /// Larger decks for the offline renderer only.
    pub fn offline() -> Self {
        Self {
            offline: true,
            ..Self::default()
        }
    }

    pub fn expert(policy: audivane_protocol::CustomCircuitExpert) -> Self {
        Self {
            expert: Some(policy),
            ..Self::default()
        }
    }

    pub(super) fn limits(&self) -> Size {
        if self.offline {
            Size::OFFLINE
        } else if self.expert.is_some() {
            Size::EXPERT
        } else {
            Size::LIMITS
        }
    }

    pub fn new() -> Self {
        Self::default()
    }

    /// The node called `name`, created on first use.
    fn node(&mut self, name: &str) -> Result<Node, BuildError> {
        if name == GROUND {
            return Ok(0);
        }
        if !valid_name(name) {
            return Err(BuildError::BadName { name: name.into() });
        }
        if let Some(&n) = self.index.get(name) {
            return Ok(n);
        }
        if self.names.len() >= self.limits().nodes {
            return Err(BuildError::TooManyNodes {
                max: self.limits().nodes,
            });
        }
        self.names.push(name.into());
        let n = self.names.len();
        self.index.insert(name.into(), n);
        Ok(n)
    }

    /// A node's name (`"0"` for ground).
    pub fn node_name(&self, n: Node) -> &str {
        node_name(&self.names, n)
    }

    /// Non-ground nodes so far.
    pub fn nodes(&self) -> usize {
        self.names.len()
    }

    /// Nonlinear ports so far.
    pub fn ports(&self) -> usize {
        self.ports
    }

    /// Capacitors and inductors so far.
    pub fn reactives(&self) -> usize {
        self.reactives
    }

    /// The size so far.
    pub fn size(&self) -> Size {
        Size {
            nodes: self.names.len(),
            ports: self.ports,
            reactives: self.reactives,
            sources: self.sources + IMPLIED_SOURCES,
            parts: self.parts.len(),
            couplings: self.couplings,
        }
    }

    /// Check `id` and reserve it. Overflow is rejected before anything is
    /// stored.
    fn claim(&mut self, id: &str, letter: char) -> Result<(), BuildError> {
        if !valid_name(id) {
            return Err(BuildError::BadName { name: id.into() });
        }
        if !id.starts_with(letter) {
            return Err(BuildError::WrongLetter {
                id: id.into(),
                letter,
            });
        }
        if self.ids.contains_key(id) {
            return Err(BuildError::DuplicateId { id: id.into() });
        }
        if self.parts.len() >= self.limits().parts {
            return Err(BuildError::TooManyParts {
                max: self.limits().parts,
            });
        }
        Ok(())
    }

    fn push(&mut self, id: &str, kind: PartKind) {
        self.ids.insert(id.into(), self.parts.len());
        self.parts.push(Part {
            id: id.into(),
            kind,
            registry: None,
            overrides: Default::default(),
        });
    }

    fn pair(&mut self, id: &str, a: &str, b: &str) -> Result<(Node, Node), BuildError> {
        let (a, b) = (self.node(a)?, self.node(b)?);
        if a == b {
            return Err(BuildError::Shorted { id: id.into() });
        }
        Ok((a, b))
    }

    /// `.in node Rin_ohm peak_V`: an ideal post-divider voltage source from
    /// the node to ground. `Rin` is the jack termination the upstream
    /// device sees.
    pub fn set_input(&mut self, node: &str, rin_ohm: f64, peak_v: f64) -> Result<(), BuildError> {
        if self.input.is_some() {
            return Err(BuildError::Repeated { what: ".in" });
        }
        let rin_ohm = range(".in", "resistance", rin_ohm, INPUT_OHM)?;
        let peak_v = range(".in", "peak", peak_v, PEAK_VOLTS)?;
        let node = self.node(node)?;
        if node == 0 {
            return Err(BuildError::OnGround { what: ".in" });
        }
        self.input = Some(Input {
            node,
            rin_ohm,
            peak_v,
        });
        Ok(())
    }

    /// `.out node line|speaker peak_V`: measured across the external load.
    pub fn set_output(
        &mut self,
        node: &str,
        level: OutputLevel,
        peak_v: f64,
    ) -> Result<(), BuildError> {
        if self.output.is_some() {
            return Err(BuildError::Repeated { what: ".out" });
        }
        let peak_v = range(".out", "peak", peak_v, PEAK_VOLTS)?;
        let node = self.node(node)?;
        if node == 0 {
            return Err(BuildError::OnGround { what: ".out" });
        }
        self.output = Some(Output {
            node,
            level,
            peak_v,
        });
        Ok(())
    }

    pub fn resistor(&mut self, id: &str, a: &str, b: &str, ohm: f64) -> Result<(), BuildError> {
        self.claim(id, 'r')?;
        let ohm = range(id, "resistance", ohm, OHM)?;
        let (a, b) = self.pair(id, a, b)?;
        self.push(id, PartKind::R { a, b, ohm });
        Ok(())
    }

    fn room_for_reactive(&self) -> Result<(), BuildError> {
        if self.reactives >= self.limits().reactives {
            return Err(BuildError::TooManyReactives {
                max: self.limits().reactives,
            });
        }
        Ok(())
    }

    fn room_for_source(&self) -> Result<(), BuildError> {
        if self.sources + IMPLIED_SOURCES >= self.limits().sources {
            return Err(BuildError::TooManySources {
                max: self.limits().sources,
            });
        }
        Ok(())
    }

    pub fn capacitor(&mut self, id: &str, a: &str, b: &str, farad: f64) -> Result<(), BuildError> {
        self.claim(id, 'c')?;
        let farad = range(id, "capacitance", farad, FARAD)?;
        self.room_for_reactive()?;
        let (a, b) = self.pair(id, a, b)?;
        self.reactives += 1;
        self.push(id, PartKind::C { a, b, farad });
        Ok(())
    }

    pub fn inductor(&mut self, id: &str, a: &str, b: &str, henry: f64) -> Result<(), BuildError> {
        self.claim(id, 'l')?;
        let henry = range(id, "inductance", henry, HENRY)?;
        self.room_for_reactive()?;
        let (a, b) = self.pair(id, a, b)?;
        self.reactives += 1;
        self.push(id, PartKind::L { a, b, henry });
        Ok(())
    }

    /// `V plus minus DC volts`.
    pub fn voltage(
        &mut self,
        id: &str,
        plus: &str,
        minus: &str,
        volts: f64,
    ) -> Result<(), BuildError> {
        self.claim(id, 'v')?;
        let volts = range(id, "voltage", volts, (-MAX_VOLTS, MAX_VOLTS))?;
        self.room_for_source()?;
        let (plus, minus) = self.pair(id, plus, minus)?;
        self.sources += 1;
        self.push(id, PartKind::V { plus, minus, volts });
        Ok(())
    }

    /// `I from to DC amps`: the current leaves `from` through the source
    /// and enters `to`.
    pub fn current(&mut self, id: &str, from: &str, to: &str, amps: f64) -> Result<(), BuildError> {
        self.claim(id, 'i')?;
        let amps = range(id, "current", amps, (-MAX_AMPS, MAX_AMPS))?;
        self.room_for_source()?;
        let (from, to) = self.pair(id, from, to)?;
        self.sources += 1;
        self.push(id, PartKind::I { from, to, amps });
        Ok(())
    }

    /// `P top wiper bottom ohm fraction`: a linear pot, `fraction` of the
    /// track from the bottom, built as two resistors with a
    /// [`POT_FLOOR`] floor each.
    pub fn pot(
        &mut self,
        id: &str,
        top: &str,
        wiper: &str,
        bottom: &str,
        ohm: f64,
        fraction: f64,
    ) -> Result<(), BuildError> {
        self.claim(id, 'p')?;
        let ohm = range(id, "resistance", ohm, OHM)?;
        let fraction = range(id, "fraction", fraction, (0.0, 1.0))?;
        let (top, wiper, bottom) = (self.node(top)?, self.node(wiper)?, self.node(bottom)?);
        if top == wiper || wiper == bottom {
            return Err(BuildError::Shorted { id: id.into() });
        }
        self.push(
            id,
            PartKind::Pot {
                top,
                wiper,
                bottom,
                ohm,
                fraction,
            },
        );
        Ok(())
    }

    /// A registry model, its terminals in the registry's order
    /// ([`super::registry::Spec::terminals`]). The parser's only way to
    /// add a device.
    pub fn part(&mut self, id: &str, nodes: &[&str], model: ModelId) -> Result<(), BuildError> {
        self.part_with_overrides(id, nodes, model, Default::default())
    }
    pub fn part_with_overrides(
        &mut self,
        id: &str,
        nodes: &[&str],
        model: ModelId,
        overrides: audivane_protocol::circuit::CustomOverrides,
    ) -> Result<(), BuildError> {
        super::registry::validate(model, &overrides).map_err(|reason| BuildError::Wiring {
            id: id.into(),
            reason,
        })?;
        let spec = model.spec();
        if let Support::Blocked(reason) = spec.support {
            return Err(BuildError::Blocked {
                id: id.into(),
                model: spec.token,
                reason,
            });
        }
        self.add_device(id, nodes, model.tuned(overrides), Some(model))?;
        self.parts.last_mut().expect("added device").overrides = overrides;
        Ok(())
    }

    /// `D anode cathode law`.
    pub fn diode(
        &mut self,
        id: &str,
        anode: &str,
        cathode: &str,
        law: DiodeLaw,
    ) -> Result<(), BuildError> {
        self.part(id, &[anode, cathode], law.into())
    }

    /// `T plate grid cathode model`.
    pub fn triode(
        &mut self,
        id: &str,
        plate: &str,
        grid: &str,
        cathode: &str,
        model: TriodeModel,
    ) -> Result<(), BuildError> {
        self.part(id, &[plate, grid, cathode], model.into())
    }

    /// `U plate grid screen cathode pp_pentode`.
    pub fn pentode(
        &mut self,
        id: &str,
        plate: &str,
        grid: &str,
        screen: &str,
        cathode: &str,
    ) -> Result<(), BuildError> {
        self.part(id, &[plate, grid, screen, cathode], ModelId::PpPentode)
    }

    /// `Q collector base emitter model`.
    pub fn bjt(
        &mut self,
        id: &str,
        collector: &str,
        base: &str,
        emitter: &str,
        model: BjtModel,
    ) -> Result<(), BuildError> {
        self.part(id, &[collector, base, emitter], model.into())
    }

    /// `M drain gate source model`.
    pub fn mosfet(
        &mut self,
        id: &str,
        drain: &str,
        gate: &str,
        source: &str,
        model: MosfetModel,
    ) -> Result<(), BuildError> {
        self.part(id, &[drain, gate, source], model.into())
    }

    /// `X plate rail out 0 model`: the output transformer. [`Self::finish`]
    /// checks its secondary wiring (the registry's rules).
    pub fn transformer(
        &mut self,
        id: &str,
        plate: &str,
        rail: &str,
        out: &str,
        ground: &str,
        model: TransformerModel,
    ) -> Result<(), BuildError> {
        self.part(id, &[plate, rail, out, ground], model.into())
    }

    /// A research or test model outside the registry, its terminals in
    /// [`Model::terminals`] order. It carries no registry wiring rules;
    /// decks the parser builds never take this path.
    pub fn device(
        &mut self,
        id: &str,
        nodes: &[&str],
        model: Arc<dyn Model>,
    ) -> Result<(), BuildError> {
        self.add_device(id, nodes, model, None)
    }

    /// Any nonlinear part. The part's internal nodes
    /// ([`Model::internal_nodes`]) and its elements' capacitors and
    /// inductors count against the node and reactive limits.
    fn add_device(
        &mut self,
        id: &str,
        nodes: &[&str],
        model: Arc<dyn Model>,
        registry: Option<ModelId>,
    ) -> Result<(), BuildError> {
        self.claim(id, model.letter())?;
        let want = model.terminals().len();
        if nodes.len() != want {
            return Err(BuildError::Terminals {
                id: id.into(),
                want,
                got: nodes.len(),
            });
        }
        let ports = model.ports().len();
        let couplings = model.couplings().len();
        if self.ports + ports > self.limits().ports {
            return Err(BuildError::TooManyPorts {
                max: self.limits().ports,
            });
        }
        if self.couplings + couplings > self.limits().couplings {
            return Err(BuildError::TooManyCouplings {
                max: self.limits().couplings,
            });
        }
        let internal = model.internal_nodes();
        let elements = model.elements();
        let reactives = elements
            .iter()
            .filter(|e| !matches!(e, Elem::R(..)))
            .count();
        if self.reactives + reactives > self.limits().reactives {
            return Err(BuildError::TooManyReactives {
                max: self.limits().reactives,
            });
        }
        let mut fresh: Vec<&str> = Vec::new();
        for &n in nodes {
            if n != GROUND && !self.index.contains_key(n) && !fresh.contains(&n) {
                fresh.push(n);
            }
        }
        if self.names.len() + fresh.len() + internal.len() > self.limits().nodes {
            return Err(BuildError::TooManyNodes {
                max: self.limits().nodes,
            });
        }
        let mut nodes = nodes
            .iter()
            .map(|n| self.node(n))
            .collect::<Result<Vec<_>, _>>()?;
        let first = self.names.len() + 1;
        nodes.extend((0..internal.len()).map(|j| first + j));
        let shorted = |&(a, b): &(usize, usize)| nodes[a] == nodes[b];
        if model.ports().iter().any(shorted)
            || model.dc_paths().iter().any(shorted)
            || elements.iter().map(ends).any(|e| shorted(&e))
        {
            return Err(BuildError::Shorted { id: id.into() });
        }
        // Not in the index: a deck cannot name another part's internal
        // node, and the dot keeps it apart from every valid name.
        for name in internal {
            self.names.push(format!("{id}.{name}"));
        }
        self.ports += ports;
        self.couplings += couplings;
        self.reactives += reactives;
        self.push(id, PartKind::Device { nodes, model });
        if let Some(part) = self.parts.last_mut() {
            part.registry = registry;
        }
        Ok(())
    }

    /// The deck is complete: one input, one output, at least one nonlinear
    /// port, every registry model wired by its rules.
    pub fn finish(self) -> Result<Deck, BuildError> {
        let input = self.input.ok_or(BuildError::Missing { what: ".in" })?;
        let output = self.output.ok_or(BuildError::Missing { what: ".out" })?;
        if self.ports == 0 {
            return Err(BuildError::Missing {
                what: "nonlinear part",
            });
        }
        let deck = Deck {
            policy: self.expert,
            names: self.names,
            parts: self.parts,
            input,
            output,
            ports: self.ports,
            reactives: self.reactives,
            sources: self.sources,
            couplings: self.couplings,
        };
        deck.check_wiring()?;
        Ok(deck)
    }
}

impl Deck {
    pub fn expert(&self) -> bool {
        self.policy.is_some()
    }

    pub fn bounded(&self) -> bool {
        matches!(
            self.policy,
            Some(audivane_protocol::CustomCircuitExpert::Bounded)
        )
    }

    pub fn uses_sparse(&self) -> bool {
        self.expert() && !self.size().fits(Size::LIMITS)
    }

    /// A node's name (`"0"` for ground; `id.name` for a part's internal
    /// node).
    pub fn node_name(&self, n: Node) -> &str {
        node_name(&self.names, n)
    }

    /// Non-ground nodes.
    pub fn nodes(&self) -> usize {
        self.names.len()
    }

    /// Nonlinear ports.
    pub fn ports(&self) -> usize {
        self.ports
    }

    /// Capacitors and inductors.
    pub fn reactives(&self) -> usize {
        self.reactives
    }

    pub fn size(&self) -> Size {
        Size {
            nodes: self.names.len(),
            ports: self.ports,
            reactives: self.reactives,
            sources: self.sources + IMPLIED_SOURCES,
            parts: self.parts.len(),
            couplings: self.couplings,
        }
    }

    /// `other` is wired as this deck: the same nodes, the same parts by ID
    /// on the same nodes in the same order, and the same jacks (node,
    /// termination, level and peak). Values may differ: resistances,
    /// capacitances, inductances, pot resistance and position, source
    /// values, and a device's model when it keeps the same letter and
    /// nodes (a same-pin swap). What a live edit may change; anything else
    /// rebuilds.
    pub fn same_wiring(&self, other: &Self) -> bool {
        let jacks = self.input.node == other.input.node
            && self.input.rin_ohm == other.input.rin_ohm
            && self.input.peak_v == other.input.peak_v
            && self.output.node == other.output.node
            && self.output.level == other.output.level
            && self.output.peak_v == other.output.peak_v;
        jacks
            && self.policy == other.policy
            && self.uses_sparse() == other.uses_sparse()
            && self.names == other.names
            && self.parts.len() == other.parts.len()
            && self
                .parts
                .iter()
                .zip(&other.parts)
                .all(|(a, b)| a.id == b.id && same_terminals(a, b))
    }

    /// Part IDs in deck order.
    pub fn part_ids(&self) -> impl Iterator<Item = &str> {
        self.parts.iter().map(|p| p.id.as_str())
    }

    /// Registry models in deck order, with their part IDs.
    pub fn models(&self) -> impl Iterator<Item = (&str, ModelId)> {
        self.parts
            .iter()
            .filter_map(|p| Some((p.id.as_str(), p.registry?)))
    }

    pub fn input(&self) -> Input {
        self.input
    }

    pub fn output(&self) -> Output {
        self.output
    }

    /// Every registry model's [`Wiring`] rules.
    fn check_wiring(&self) -> Result<(), BuildError> {
        for (j, part) in self.parts.iter().enumerate() {
            let (PartKind::Device { nodes, .. }, Some(model)) = (&part.kind, part.registry) else {
                continue;
            };
            let id = || part.id.clone();
            for rule in model.spec().wiring {
                match *rule {
                    Wiring::Distinct { a, b } => {
                        if nodes[a] == nodes[b] {
                            return Err(BuildError::Shorted { id: id() });
                        }
                    }
                    Wiring::Grounded { terminal, reason } => {
                        if nodes[terminal] != 0 {
                            return Err(BuildError::Wiring { id: id(), reason });
                        }
                    }
                    Wiring::SpeakerOut { terminal, reason } => {
                        let o = self.output;
                        if o.node != nodes[terminal] || o.level != OutputLevel::Speaker {
                            return Err(BuildError::Wiring { id: id(), reason });
                        }
                    }
                    Wiring::Alone { terminal, reason } => {
                        let node = nodes[terminal];
                        let input = self.input.node == node;
                        let shared = self
                            .parts
                            .iter()
                            .enumerate()
                            .any(|(k, p)| k != j && p.kind.touches(node));
                        let own = nodes.iter().filter(|&&n| n == node).count() > 1;
                        if input || shared || own {
                            return Err(BuildError::Wiring { id: id(), reason });
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

/// Two parts of the same kind on the same nodes (values aside; a device's
/// model may differ, its nodes and registry entry kind may not).
fn same_terminals(a: &Part, b: &Part) -> bool {
    use PartKind as K;
    match (&a.kind, &b.kind) {
        (K::R { a: x, b: y, .. }, K::R { a: p, b: q, .. })
        | (K::C { a: x, b: y, .. }, K::C { a: p, b: q, .. })
        | (K::L { a: x, b: y, .. }, K::L { a: p, b: q, .. })
        | (
            K::V {
                plus: x, minus: y, ..
            },
            K::V {
                plus: p, minus: q, ..
            },
        )
        | (K::I { from: x, to: y, .. }, K::I { from: p, to: q, .. }) => (x, y) == (p, q),
        (
            K::Pot {
                top: x,
                wiper: y,
                bottom: z,
                ..
            },
            K::Pot {
                top: p,
                wiper: q,
                bottom: r,
                ..
            },
        ) => (x, y, z) == (p, q, r),
        (K::Device { nodes: x, .. }, K::Device { nodes: p, .. }) => {
            x == p
                && a.registry.is_some() == b.registry.is_some()
                && a.overrides == b.overrides
                && (a.registry == b.registry || !a.id.starts_with('j'))
        }
        _ => false,
    }
}

/// A line in the deck's source, 1-based.
pub type Line = u32;

/// Where each statement of a parsed deck came from, kept beside the
/// [`Deck`] for diagnostics: the solver types never carry it. Keyed by
/// element ID and by `.in` and `.out`, the names [`BuildError::subject`]
/// and the gate's rejections report.
#[derive(Clone, Debug, Default)]
pub struct SourceMap {
    lines: HashMap<String, Line>,
    /// Each node's first mention.
    nodes: HashMap<String, Line>,
}

impl SourceMap {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record the line of the statement `subject` (an element ID, `.in`
    /// or `.out`).
    pub fn record(&mut self, subject: &str, line: Line) {
        self.lines.insert(subject.into(), line);
    }

    /// The line of the statement `subject`, if recorded.
    pub fn line(&self, subject: &str) -> Option<Line> {
        self.lines.get(subject).copied()
    }

    /// The line a build error points at, if it names a recorded statement.
    pub fn locate(&self, err: &BuildError) -> Option<Line> {
        self.line(err.subject()?)
    }

    /// Record a mention of `node` on `line`; the first one counts.
    pub fn record_node(&mut self, node: &str, line: Line) {
        if node != GROUND {
            self.nodes.entry(node.into()).or_insert(line);
        }
    }

    /// The line that first names `node`. A part's internal node
    /// (`id.name`) points at the part.
    pub fn node_line(&self, node: &str) -> Option<Line> {
        match node.split_once('.') {
            Some((part, _)) => self.line(part),
            None => self.nodes.get(node).copied(),
        }
    }
}
