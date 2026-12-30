//! The model registry: every model the file contract names, with its
//! letter, token, terminal order, port shape, factory, support status and
//! wiring rules.
//!
//! The parser maps an element line's letter and model token through
//! [`lookup`] to a [`ModelId`] and hands it to
//! [`DeckBuilder::part`](super::DeckBuilder::part). Nothing else matches
//! model strings: the builder, the finished deck's wiring check and the
//! gate work on the typed identifier and the [`Spec`] it carries.

use super::model::Model;
use super::parts::bjt::{Bjt, BjtModel};
use super::parts::diode::{Diode, DiodeLaw};
use super::parts::mosfet::{Mosfet, MosfetModel};
use super::parts::pentode::Pentode;
use super::parts::triode::{Triode, TriodeModel};
use super::parts::xfmr::{Transformer, TransformerModel};
use std::fmt;
use std::sync::Arc;

/// A model the deck language names. The identifiers are stable: the
/// protocol and stored presets may refer to them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ModelId {
    /// `D … silicon`
    Silicon,
    /// `D … tube`
    TubeDiode,
    /// `T … high_mu`
    HighMu,
    /// `T … medium_mu`
    MediumMu,
    /// `T … low_mu_power`
    LowMuPower,
    /// `T … otl_mu2`
    OtlMu2,
    /// `U … pp_pentode`
    PpPentode,
    /// `Q … small_n`
    SmallN,
    /// `Q … small_p`
    SmallP,
    /// `Q … driver_n`
    DriverN,
    /// `Q … driver_p`
    DriverP,
    /// `Q … power_n`
    PowerN,
    /// `Q … power_p`
    PowerP,
    /// `M … class_a_n`
    ClassAN,
    /// `M … class_a_p`
    ClassAP,
    JfetN,
    JfetP,
    J113V1,
    /// `X … se_4k8`
    Se4k8,
}

/// Whether a deck may use a model.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Support {
    Supported,
    /// Listed in the contract but not qualified; the reason is the
    /// diagnostic the user sees.
    Blocked(&'static str),
}

/// A per-model wiring rule, checked on the finished deck (terminal
/// indices in the model's terminal order). Each rule names the reason the
/// user sees.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wiring {
    /// Two terminals on different nodes (a short is
    /// [`BuildError::Shorted`](super::BuildError::Shorted)).
    Distinct { a: usize, b: usize },
    /// The terminal is on ground.
    Grounded {
        terminal: usize,
        reason: &'static str,
    },
    /// The terminal is the `.out` node, declared `speaker`.
    SpeakerOut {
        terminal: usize,
        reason: &'static str,
    },
    /// Nothing but this terminal touches its node: no other part, no other
    /// terminal of the part, not the `.in` node.
    Alone {
        terminal: usize,
        reason: &'static str,
    },
}

/// A model's registry entry.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Spec {
    pub id: ModelId,
    /// The element ID's first letter (lower case).
    pub letter: char,
    /// The model token in a deck (lower case).
    pub token: &'static str,
    /// Terminal names, in deck order.
    pub terminals: &'static [&'static str],
    /// Ports as `(from, to)` terminal indices ([`Model::ports`]).
    pub ports: &'static [(usize, usize)],
    pub support: Support,
    pub wiring: &'static [Wiring],
}

const DIODE: &[&str] = &["anode", "cathode"];
const DIODE_PORTS: &[(usize, usize)] = &[(0, 1)];
const TRIODE: &[&str] = &["plate", "grid", "cathode"];
const TRIODE_PORTS: &[(usize, usize)] = &[(1, 2), (0, 2)];
const PENTODE: &[&str] = &["plate", "grid", "screen", "cathode"];
const PENTODE_PORTS: &[(usize, usize)] = &[(1, 3), (0, 3), (2, 3)];
const BJT: &[&str] = &["collector", "base", "emitter"];
const BJT_PORTS: &[(usize, usize)] = &[(1, 2), (1, 0)];
const MOSFET: &[&str] = &["drain", "gate", "source"];
const MOSFET_N_PORTS: &[(usize, usize)] = &[(0, 2), (1, 2)];
const MOSFET_P_PORTS: &[(usize, usize)] = &[(2, 0), (2, 1)];
const XFMR: &[&str] = &["plate", "rail", "out", "ground"];
const XFMR_PORTS: &[(usize, usize)] = &[(1, 4), (5, 3)];

/// The output transformer's rules: one output-only transformer whose
/// secondary drives the `.out` speaker node alone and returns to ground,
/// its primary not shorted.
const XFMR_WIRING: &[Wiring] = &[
    Wiring::Distinct { a: 0, b: 1 },
    Wiring::Grounded {
        terminal: 3,
        reason: "secondary must return to ground (0)",
    },
    Wiring::SpeakerOut {
        terminal: 2,
        reason: "must drive the .out speaker node",
    },
    Wiring::Alone {
        terminal: 2,
        reason: "secondary connects to more than the external load",
    },
];

const fn spec(
    id: ModelId,
    letter: char,
    token: &'static str,
    terminals: &'static [&'static str],
    ports: &'static [(usize, usize)],
) -> Spec {
    Spec {
        id,
        letter,
        token,
        terminals,
        ports,
        support: Support::Supported,
        wiring: &[],
    }
}

/// Every model, in contract order.
pub const MODELS: [Spec; 19] = [
    spec(ModelId::Silicon, 'd', "silicon", DIODE, DIODE_PORTS),
    spec(ModelId::TubeDiode, 'd', "tube", DIODE, DIODE_PORTS),
    spec(ModelId::HighMu, 't', "high_mu", TRIODE, TRIODE_PORTS),
    spec(ModelId::MediumMu, 't', "medium_mu", TRIODE, TRIODE_PORTS),
    spec(
        ModelId::LowMuPower,
        't',
        "low_mu_power",
        TRIODE,
        TRIODE_PORTS,
    ),
    spec(ModelId::OtlMu2, 't', "otl_mu2", TRIODE, TRIODE_PORTS),
    spec(
        ModelId::PpPentode,
        'u',
        "pp_pentode",
        PENTODE,
        PENTODE_PORTS,
    ),
    spec(ModelId::SmallN, 'q', "small_n", BJT, BJT_PORTS),
    spec(ModelId::SmallP, 'q', "small_p", BJT, BJT_PORTS),
    spec(ModelId::DriverN, 'q', "driver_n", BJT, BJT_PORTS),
    spec(ModelId::DriverP, 'q', "driver_p", BJT, BJT_PORTS),
    spec(ModelId::PowerN, 'q', "power_n", BJT, BJT_PORTS),
    spec(ModelId::PowerP, 'q', "power_p", BJT, BJT_PORTS),
    spec(ModelId::JfetN, 'j', "jfet_n", MOSFET, MOSFET_N_PORTS),
    spec(ModelId::JfetP, 'j', "jfet_p", MOSFET, MOSFET_P_PORTS),
    spec(ModelId::J113V1, 'j', "j113_v1", MOSFET, MOSFET_N_PORTS),
    spec(ModelId::ClassAN, 'm', "class_a_n", MOSFET, MOSFET_N_PORTS),
    spec(ModelId::ClassAP, 'm', "class_a_p", MOSFET, MOSFET_P_PORTS),
    Spec {
        wiring: XFMR_WIRING,
        ..spec(ModelId::Se4k8, 'x', "se_4k8", XFMR, XFMR_PORTS)
    },
];

impl ModelId {
    /// Every model, in contract order.
    pub fn all() -> impl Iterator<Item = ModelId> {
        MODELS.iter().map(|s| s.id)
    }

    /// The model's registry entry.
    pub fn spec(self) -> &'static Spec {
        MODELS
            .iter()
            .find(|s| s.id == self)
            .expect("every model has an entry")
    }

    /// A new instance of the model's adapter.
    pub fn build(self) -> Arc<dyn Model> {
        self.tuned(Default::default())
    }
    pub(super) fn tuned(self, o: audivane_protocol::circuit::CustomOverrides) -> Arc<dyn Model> {
        use ModelId::*;
        match self {
            JfetN | JfetP | J113V1 => Arc::new(super::parts::jfet::Jfet::new(self, o)),
            Silicon => Arc::new(Diode(DiodeLaw::Silicon)),
            TubeDiode => Arc::new(Diode(DiodeLaw::Tube)),
            HighMu => Arc::new(Triode::new(TriodeModel::HighMu)),
            MediumMu => Arc::new(Triode::new(TriodeModel::MediumMu)),
            LowMuPower => Arc::new(Triode::new(TriodeModel::LowMuPower)),
            OtlMu2 => Arc::new(Triode::new(TriodeModel::Follower)),
            PpPentode => Arc::new(Pentode),
            SmallN => Arc::new(Bjt::tuned(BjtModel::SmallN, o.bf)),
            SmallP => Arc::new(Bjt::tuned(BjtModel::SmallP, o.bf)),
            DriverN => Arc::new(Bjt::tuned(BjtModel::DriverN, o.bf)),
            DriverP => Arc::new(Bjt::tuned(BjtModel::DriverP, o.bf)),
            PowerN => Arc::new(Bjt::tuned(BjtModel::PowerN, o.bf)),
            PowerP => Arc::new(Bjt::tuned(BjtModel::PowerP, o.bf)),
            ClassAN => Arc::new(Mosfet::tuned(MosfetModel::ClassAN, o)),
            ClassAP => Arc::new(Mosfet::tuned(MosfetModel::ClassAP, o)),
            Se4k8 => Arc::new(Transformer::new(TransformerModel::Se4k8)),
        }
    }
}

impl From<DiodeLaw> for ModelId {
    fn from(law: DiodeLaw) -> Self {
        match law {
            DiodeLaw::Silicon => Self::Silicon,
            DiodeLaw::Tube => Self::TubeDiode,
        }
    }
}

impl From<TriodeModel> for ModelId {
    fn from(model: TriodeModel) -> Self {
        match model {
            TriodeModel::HighMu => Self::HighMu,
            TriodeModel::MediumMu => Self::MediumMu,
            TriodeModel::LowMuPower => Self::LowMuPower,
            TriodeModel::Follower => Self::OtlMu2,
        }
    }
}

impl From<BjtModel> for ModelId {
    fn from(model: BjtModel) -> Self {
        match model {
            BjtModel::SmallN => Self::SmallN,
            BjtModel::SmallP => Self::SmallP,
            BjtModel::DriverN => Self::DriverN,
            BjtModel::DriverP => Self::DriverP,
            BjtModel::PowerN => Self::PowerN,
            BjtModel::PowerP => Self::PowerP,
        }
    }
}

impl From<MosfetModel> for ModelId {
    fn from(model: MosfetModel) -> Self {
        match model {
            MosfetModel::ClassAN => Self::ClassAN,
            MosfetModel::ClassAP => Self::ClassAP,
        }
    }
}

impl From<TransformerModel> for ModelId {
    fn from(model: TransformerModel) -> Self {
        match model {
            TransformerModel::Se4k8 => Self::Se4k8,
        }
    }
}

/// A model token the registry refuses.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ModelError {
    /// No model of this letter has the token.
    Unknown { letter: char, token: String },
    /// The model is listed but blocked.
    Blocked {
        token: &'static str,
        reason: &'static str,
    },
}

impl fmt::Display for ModelError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unknown { letter, token } => write!(
                f,
                "{token:?} is not a {} model",
                letter.to_ascii_uppercase()
            ),
            Self::Blocked { token, reason } => write!(f, "{token} is not available: {reason}"),
        }
    }
}

impl std::error::Error for ModelError {}

/// The model an element line names: its ID's letter and its model token,
/// both case-insensitive. Blocked models return their diagnostic.
pub fn lookup(letter: char, token: &str) -> Result<ModelId, ModelError> {
    find(&MODELS, letter, token)
}

fn find(table: &[Spec], letter: char, token: &str) -> Result<ModelId, ModelError> {
    let letter = letter.to_ascii_lowercase();
    let spec = table
        .iter()
        .find(|s| s.letter == letter && s.token.eq_ignore_ascii_case(token))
        .ok_or_else(|| ModelError::Unknown {
            letter,
            token: token.into(),
        })?;
    match spec.support {
        Support::Supported => Ok(spec.id),
        Support::Blocked(reason) => Err(ModelError::Blocked {
            token: spec.token,
            reason,
        }),
    }
}

use audivane_protocol::circuit::CustomOverrides;

pub(super) fn settings(o: &CustomOverrides) -> [(&'static str, Option<f64>); 8] {
    [
        ("idss", o.idss),
        ("vp", o.vp),
        ("lambda", o.lambda),
        ("cgs", o.cgs),
        ("cgd", o.cgd),
        ("bf", o.bf),
        ("k", o.k),
        ("vt", o.vt),
    ]
}

pub(super) fn validate(model: ModelId, o: &CustomOverrides) -> Result<(), &'static str> {
    for (key, value) in settings(o) {
        let Some(v) = value else { continue };
        let range = match (model.spec().letter, key) {
            ('j', "idss") => 0.0001..=0.1,
            ('j', "vp") => 0.2..=8.,
            ('j' | 'm', "lambda") => 0.0..=0.2,
            ('j', "cgs" | "cgd") => 1e-13..=1e-9,
            ('q', "bf") => 5.0..=1000.,
            ('m', "k") => 0.001..=100.,
            ('m', "vt") => 0.1..=10.,
            _ => return Err("unsupported model override"),
        };
        if !range.contains(&v) {
            return Err("model override outside supported range");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_contract_model_resolves_to_its_adapter() {
        let contract = [
            ('D', "silicon"),
            ('d', "TUBE"),
            ('T', "high_mu"),
            ('T', "medium_mu"),
            ('T', "low_mu_power"),
            ('T', "otl_mu2"),
            ('U', "pp_pentode"),
            ('Q', "small_n"),
            ('Q', "small_p"),
            ('Q', "driver_n"),
            ('Q', "driver_p"),
            ('Q', "power_n"),
            ('Q', "power_p"),
            ('J', "jfet_n"),
            ('J', "jfet_p"),
            ('J', "j113_v1"),
            ('M', "class_a_n"),
            ('M', "class_a_p"),
            ('X', "se_4k8"),
        ];
        assert_eq!(contract.len(), MODELS.len());
        for (letter, token) in contract {
            let id = lookup(letter, token).unwrap();
            let spec = id.spec();
            assert_eq!(spec.id, id);
            let model = id.build();
            assert_eq!(model.letter(), spec.letter, "{token}");
            assert_eq!(model.name(), spec.token, "{token}");
            assert_eq!(model.terminals(), spec.terminals, "{token}");
            assert_eq!(model.ports(), spec.ports, "{token}");
        }
        assert_eq!(ModelId::all().count(), MODELS.len());
        let mut ids: Vec<_> = ModelId::all().collect();
        ids.dedup();
        assert_eq!(ids.len(), MODELS.len());
    }
}
