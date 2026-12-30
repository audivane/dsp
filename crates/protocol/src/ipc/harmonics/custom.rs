//! Wire types for importing a custom circuit deck
//! ([`super::super::Call::HarmonicsCustomImport`]).

use super::*;
use crate::circuit::CustomCircuit;
use crate::{HarmonicsInputJack, HarmonicsOutputJack};

/// A deck's size, or the limits it is measured against.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct CustomCircuitSize {
    /// Non-ground nodes, parts' internal nodes included.
    pub nodes: u32,
    /// Nonlinear ports across the D, T, U, Q, M and X parts.
    pub nonlinear_ports: u32,
    /// Capacitors and inductors, parts' own included.
    pub reactives: u32,
    /// Sources, counting the input and the load history.
    pub sources: u32,
    /// Parts, each pot once.
    pub parts: u32,
    /// Off-diagonal entries of the device Jacobians.
    pub couplings: u32,
}

/// One problem with a draft. `message` is the whole sentence, starting
/// `Line N, ` when it has a line.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct CustomDiagnostic {
    /// 1-based.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub line: Option<u32>,
    /// The element ID (lower case, or `.in`, `.out`) it names.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub element: Option<String>,
    /// The node it names.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub node: Option<String>,
    pub message: String,
}

/// The offline gate's verdict on a draft.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum CustomGate {
    /// The text has errors, or the rate cannot run a custom circuit; see
    /// the diagnostics.
    NotRun,
    /// Passed structure, conditioning, DC, output DC, poles and renders at
    /// the solver rate and double rate.
    Admitted {
        solver_rate_hz: f64,
        /// Equilibrated 1-norm condition number of the circuit matrix.
        condition: f64,
        /// The largest output the response probe and stepped sweep played
        /// at the declared input peak at either rate, V.
        probe_peak_v: f64,
        /// The largest output admission played at either rate, renders
        /// (overload and steps) included, V: where playback's output
        /// ceiling starts.
        output_peak_v: f64,
        /// The response probe's worst resonance at the solver rate, then
        /// at double rate.
        responses: Vec<CustomResponse>,
    },
    /// Refused at `solver_rate_hz`; the reason is a diagnostic.
    Refused { solver_rate_hz: f64 },
}

/// The response probe's worst resonance at one rate.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct CustomResponse {
    pub solver_rate_hz: f64,
    /// Where the small-signal gain peaks, Hz.
    pub hz: f64,
    /// The small-signal gain there (output over input).
    pub gain: f64,
    /// The largest output deviation from rest for a sine at the declared
    /// input peak over every probed frequency, V.
    pub peak_v: f64,
    /// The largest output deviation from rest in the stepped sine sweep
    /// at the declared input peak, V.
    pub sweep_peak_v: f64,
}

/// A CPU price as fractions of the audio period, the circuit's share and
/// the whole chain's, for normal music and for the stress probe.
/// Measured by custom circuit playback.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct CustomCircuitCost {
    pub solver_rate_hz: f64,
    /// Median microseconds per stereo frame for the circuit alone.
    pub us_per_frame: f64,
    pub circuit_normal: f64,
    pub circuit_stress: f64,
    pub total_normal: f64,
    pub total_stress: f64,
    /// Admission limits on the totals.
    pub limit_normal: f64,
    pub limit_stress: f64,
}

/// Host-local stereo timing screen. Durations are fractions of one audio period.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct CustomMachineCheck {
    pub normal_p99: f64,
    pub stress_p99: f64,
    pub worst: f64,
    pub misses: u32,
    pub late: u32,
    pub blocks: u32,
    pub warning: bool,
    pub extended: bool,
}

/// The result of importing deck text: a daemon-checked draft. Nothing in
/// the live config changes.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct CustomCircuitDraft {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub machine_check: Option<CustomMachineCheck>,
    /// The user may request a separate check with bounded drive.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[cfg_attr(feature = "ts", ts(as = "Option<bool>", optional))]
    pub bounded_available: bool,
    /// Successful fit-only imports carry the jacks and approximation, never a live circuit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub quick_fit: Option<Box<CustomQuickFit>>,
    /// The typed circuit, when the text parsed and built (also when the
    /// gate refused it, so the editor can show it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub circuit: Option<Box<CustomCircuit>>,
    /// `.in` as the amplifier's input jack (a line jack terminated by
    /// `Rin`, its nominal peak the declared peak), with `circuit`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub input: Option<HarmonicsInputJack>,
    /// `.out` as the amplifier's output jack (its level and declared
    /// peak), with `circuit`. Its `impedance_ohm` is 0 until playback
    /// derives the circuit's own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub output: Option<HarmonicsOutputJack>,
    /// The size, when the file was readable (over a limit included).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub size: Option<CustomCircuitSize>,
    pub limits: CustomCircuitSize,
    /// Errors in line order; empty when admitted.
    pub diagnostics: Vec<CustomDiagnostic>,
    pub gate: CustomGate,
    /// Pending: custom circuit playback measures the price (always absent
    /// until then).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub cost: Option<CustomCircuitCost>,
}

/// Measurements of a standalone approximation for the declared input and load.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct CustomQuickFit {
    pub approximation: crate::HarmonicsApproximation,
    pub elapsed_ms: f64,
    pub gain_db: f64,
    pub gain_error_db: f64,
    /// Harmonic residual relative to the fundamental, dBc.
    pub harmonic_error_dbc: f64,
    /// Two-tone residual relative to the fundamental, dBc.
    pub imd_error_dbc: f64,
    pub recovery_error_db: f64,
    pub load: crate::LoadRef,
}
