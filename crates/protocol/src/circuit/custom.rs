//! A file-defined amplifier ([`CircuitModel::Custom`]): the typed form of
//! an imported deck, stored inline in configs and presets.
//!
//! The parts carry their current SI values and their catalog model by its
//! stable name, and name the nodes they connect. The deck's jack data stays
//! in the amplifier's jacks: `.in`'s termination and peak are the input
//! jack's `impedance` (a resistor) and `nominal_peak_v`, `.out`'s level and
//! peak are the output jack's `level` and `nominal_peak_v`. No file path,
//! source text or matrices are stored. The daemon builds and checks the
//! deck from this; a deck it cannot build is refused.

#[cfg(doc)]
use super::CircuitModel;
use serde::{Deserialize, Serialize};
use std::fmt;

/// The original stored model's version. Unknown versions are refused
/// ([`CustomCircuit::check_version`]).
pub const CUSTOM_CIRCUIT_VERSION: u32 = 1;
/// Expert decks always specify a drive policy.
pub const CUSTOM_CIRCUIT_EXPERT_VERSION: u32 = 2;
pub const CUSTOM_CIRCUIT_EXPERT_MAX_NODES: usize = 64;

/// Requested drive policy for Expert playback.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum CustomCircuitExpert {
    Full,
    Bounded,
}

/// Most non-ground nodes a deck may name (parts' internal nodes count too
/// when it is built).
pub const CUSTOM_CIRCUIT_MAX_NODES: usize = 24;
/// Most parts, each pot once.
pub const CUSTOM_CIRCUIT_MAX_PARTS: usize = 64;

/// A custom circuit. Decoding reads `version` first, so a circuit of
/// another version is refused as such ([`CustomVersionError`]) whatever
/// its other fields; this version's fields are then decoded strictly.
#[derive(Serialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(deny_unknown_fields)]
pub struct CustomCircuit {
    /// Version 1 for standard playback, version 2 for Expert.
    pub version: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub expert: Option<CustomCircuitExpert>,
    /// The non-ground nodes (`[a-z0-9_]{1,32}`), each named by a part or a
    /// port. Ground is `"0"` and is not listed.
    pub nodes: Vec<String>,
    /// Where the jacks attach.
    pub ports: CustomPorts,
    /// The parts in deck order. IDs are unique and start with their kind's
    /// letter (`r1`, `t2`, `vb`).
    pub parts: Vec<CustomPart>,
}

impl<'de> Deserialize<'de> for CustomCircuit {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        use serde::de::Error;
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Strict {
            version: u32,
            nodes: Vec<String>,
            ports: CustomPorts,
            parts: Vec<CustomPart>,
        }
        let mut value = serde_json::Value::deserialize(d)?;
        if let Some(found) = value.get("version").and_then(serde_json::Value::as_u64)
            && found != u64::from(CUSTOM_CIRCUIT_VERSION)
            && found != u64::from(CUSTOM_CIRCUIT_EXPERT_VERSION)
        {
            let found = u32::try_from(found).unwrap_or(u32::MAX);
            return Err(D::Error::custom(CustomVersionError { found }));
        }
        // Leave v1 untouched so Strict also rejects an explicit null policy.
        let expert = if value.get("version").and_then(serde_json::Value::as_u64)
            == Some(u64::from(CUSTOM_CIRCUIT_EXPERT_VERSION))
        {
            let policy = value
                .as_object_mut()
                .and_then(|o| o.remove("expert"))
                .ok_or_else(|| D::Error::missing_field("expert"))?;
            if !policy.is_string() {
                return Err(D::Error::custom("expert must be a string"));
            }
            Some(CustomCircuitExpert::deserialize(policy).map_err(D::Error::custom)?)
        } else {
            None
        };
        let Strict {
            version,
            nodes,
            ports,
            parts,
        } = Strict::deserialize(value).map_err(D::Error::custom)?;
        Ok(Self {
            version,
            expert,
            nodes,
            ports,
            parts,
        })
    }
}

/// The nodes the amplifier's input and output jacks attach to.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(deny_unknown_fields)]
pub struct CustomPorts {
    /// `.in`: an ideal source from this node to ground at the post-divider
    /// jack voltage.
    pub input: CustomPort,
    /// `.out`: measured across the external load from this node to ground.
    pub output: CustomPort,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(deny_unknown_fields)]
pub struct CustomPort {
    pub node: String,
}

/// One part. Values are SI (ohm, farad, henry, volt, ampere); pins name
/// nodes.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum CustomPart {
    /// `R… a b ohm` (0.1 to 100 M).
    Resistor {
        id: String,
        pins: CustomTwoPins,
        ohm: f64,
    },
    /// `C… a b farad` (1 p to 0.1).
    Capacitor {
        id: String,
        pins: CustomTwoPins,
        farad: f64,
    },
    /// `L… a b henry` (1 u to 500).
    Inductor {
        id: String,
        pins: CustomTwoPins,
        henry: f64,
    },
    /// `V… plus minus DC volts` (-1000 to 1000).
    VoltageSource {
        id: String,
        pins: CustomVoltagePins,
        volts: f64,
    },
    /// `I… from to DC amps` (-10 to 10): the current leaves `from`
    /// through the source and enters `to`.
    CurrentSource {
        id: String,
        pins: CustomCurrentPins,
        amps: f64,
    },
    /// `P… top wiper bottom ohm fraction`: a linear pot, `fraction` (0 to
    /// 1) of the track from the bottom.
    Pot {
        id: String,
        pins: CustomPotPins,
        ohm: f64,
        fraction: f64,
    },
    /// `D… anode cathode model`.
    Diode {
        id: String,
        pins: CustomDiodePins,
        model: CustomDiodeModel,
    },
    /// `T… plate grid cathode model`.
    Triode {
        id: String,
        pins: CustomTriodePins,
        model: CustomTriodeModel,
    },
    /// `U… plate grid screen cathode model`.
    Pentode {
        id: String,
        pins: CustomPentodePins,
        model: CustomPentodeModel,
    },
    /// `Q… collector base emitter model`.
    Bjt {
        id: String,
        pins: CustomBjtPins,
        model: CustomBjtModel,
        #[serde(default, skip_serializing_if = "CustomOverrides::is_empty")]
        #[cfg_attr(feature = "ts", ts(as = "Option<CustomOverrides>", optional))]
        overrides: CustomOverrides,
    },
    /// `M… drain gate source model`.
    Mosfet {
        id: String,
        pins: CustomMosfetPins,
        model: CustomMosfetModel,
        #[serde(default, skip_serializing_if = "CustomOverrides::is_empty")]
        #[cfg_attr(feature = "ts", ts(as = "Option<CustomOverrides>", optional))]
        overrides: CustomOverrides,
    },
    /// `J… drain gate source model`.
    Jfet {
        id: String,
        pins: CustomJfetPins,
        model: CustomJfetModel,
        #[serde(default, skip_serializing_if = "CustomOverrides::is_empty")]
        #[cfg_attr(feature = "ts", ts(as = "Option<CustomOverrides>", optional))]
        overrides: CustomOverrides,
    },
    /// `X… plate rail out 0 model`: the one output-only SET transformer;
    /// its secondary drives the `.out` speaker node against ground.
    OutputTransformer {
        id: String,
        pins: CustomTransformerPins,
        model: CustomTransformerModel,
    },
}

impl CustomPart {
    pub fn id(&self) -> &str {
        match self {
            Self::Resistor { id, .. }
            | Self::Capacitor { id, .. }
            | Self::Inductor { id, .. }
            | Self::VoltageSource { id, .. }
            | Self::CurrentSource { id, .. }
            | Self::Pot { id, .. }
            | Self::Diode { id, .. }
            | Self::Triode { id, .. }
            | Self::Pentode { id, .. }
            | Self::Bjt { id, .. }
            | Self::Jfet { id, .. }
            | Self::Mosfet { id, .. }
            | Self::OutputTransformer { id, .. } => id,
        }
    }

    fn values(&self) -> impl Iterator<Item = f64> {
        let (a, b) = match *self {
            Self::Resistor { ohm: v, .. }
            | Self::Capacitor { farad: v, .. }
            | Self::Inductor { henry: v, .. }
            | Self::VoltageSource { volts: v, .. }
            | Self::CurrentSource { amps: v, .. } => (Some(v), None),
            Self::Pot { ohm, fraction, .. } => (Some(ohm), Some(fraction)),
            _ => (None, None),
        };
        a.into_iter().chain(b)
    }
}

macro_rules! pins {
    ($(#[$doc:meta])* $name:ident { $($pin:ident),+ }) => {
        $(#[$doc])*
        #[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
        #[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
        #[serde(deny_unknown_fields)]
        pub struct $name {
            $(pub $pin: String,)+
        }
    };
}

pins!(CustomTwoPins { a, b });
pins!(CustomVoltagePins { plus, minus });
pins!(CustomCurrentPins { from, to });
pins!(CustomPotPins { top, wiper, bottom });
pins!(CustomDiodePins { anode, cathode });
pins!(CustomTriodePins {
    plate,
    grid,
    cathode
});
pins!(CustomPentodePins {
    plate,
    grid,
    screen,
    cathode
});
pins!(CustomBjtPins {
    collector,
    base,
    emitter
});
pins!(CustomJfetPins {
    drain,
    gate,
    source
});
pins!(CustomMosfetPins {
    drain,
    gate,
    source
});
pins!(
    /// The secondary returns to ground, so it has no pin here.
    CustomTransformerPins { plate, rail, out }
);

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum CustomDiodeModel {
    Silicon,
    Tube,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum CustomTriodeModel {
    HighMu,
    MediumMu,
    LowMuPower,
    #[serde(rename = "otl_mu2")]
    OtlMu2,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum CustomPentodeModel {
    PpPentode,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum CustomBjtModel {
    SmallN,
    SmallP,
    DriverN,
    DriverP,
    PowerN,
    PowerP,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub enum CustomMosfetModel {
    #[serde(rename = "class_a_n")]
    ClassAN,
    #[serde(rename = "class_a_p")]
    ClassAP,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub enum CustomTransformerModel {
    #[serde(rename = "se_4k8")]
    Se4k8,
}

/// A stored circuit of another version.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CustomVersionError {
    pub found: u32,
}

impl fmt::Display for CustomVersionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.found {
            CUSTOM_CIRCUIT_VERSION => {
                return f.write_str("custom circuit version 1 forbids expert");
            }
            CUSTOM_CIRCUIT_EXPERT_VERSION => {
                return f.write_str("custom circuit version 2 requires expert");
            }
            _ => {}
        }
        write!(
            f,
            "custom circuit version {} is not supported (this version reads {CUSTOM_CIRCUIT_VERSION} and {CUSTOM_CIRCUIT_EXPERT_VERSION})",
            self.found
        )
    }
}

impl std::error::Error for CustomVersionError {}

impl CustomCircuit {
    /// Check the version and drive policy together, including for Rust callers.
    pub fn check_version(&self) -> Result<(), CustomVersionError> {
        if matches!(
            (self.version, self.expert),
            (CUSTOM_CIRCUIT_VERSION, None) | (CUSTOM_CIRCUIT_EXPERT_VERSION, Some(_))
        ) {
            Ok(())
        } else {
            Err(CustomVersionError {
                found: self.version,
            })
        }
    }

    /// The checks that need no deck: the version, the counts and finite
    /// values. The daemon builds the deck for the rest (names, wiring,
    /// ranges and the size limits).
    pub fn validate(&self) -> Result<(), String> {
        self.check_version().map_err(|e| format!("version: {e}"))?;
        let max_nodes = if self.expert.is_some() {
            CUSTOM_CIRCUIT_EXPERT_MAX_NODES
        } else {
            CUSTOM_CIRCUIT_MAX_NODES
        };
        if self.nodes.len() > max_nodes {
            return Err(format!(
                "nodes: {} nodes exceed {max_nodes}",
                self.nodes.len()
            ));
        }
        if self.parts.len() > CUSTOM_CIRCUIT_MAX_PARTS {
            return Err(format!(
                "parts: {} parts exceed {CUSTOM_CIRCUIT_MAX_PARTS}",
                self.parts.len()
            ));
        }
        for part in &self.parts {
            if part.values().any(|v| !v.is_finite()) {
                return Err(format!(
                    "parts: {} has a value that is not finite",
                    part.id()
                ));
            }
        }
        Ok(())
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub enum CustomJfetModel {
    #[serde(rename = "jfet_n")]
    N,
    #[serde(rename = "jfet_p")]
    P,
    #[serde(rename = "j113_v1")]
    J113V1,
}

/// Sparse SI adjustments. The registry validates bounds and family at build time.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(deny_unknown_fields)]
pub struct CustomOverrides {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub idss: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub vp: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub lambda: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub cgs: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub cgd: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub bf: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub k: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub vt: Option<f64>,
}
impl CustomOverrides {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}
