//! Shared command arguments and value parsers.

use super::*;

/// A snake_case protocol enum from its wire name.
macro_rules! wire_parser {
    ($name:ident, $ty:ty) => {
        pub(crate) fn $name(s: &str) -> Result<$ty, String> {
            serde_json::from_value(serde_json::Value::String(s.to_ascii_lowercase()))
                .map_err(|_| format!("unknown value {s:?}"))
        }
    };
}
wire_parser!(parse_sink_volume, audivane_protocol::ipc::SinkVolumePolicy);
wire_parser!(parse_guard_mode, audivane_protocol::ipc::GuardMode);

/// A dB value or `none` (clap cannot hold `Option<Option<_>>` from a parser).
#[derive(Clone, Copy, Debug)]
pub struct OptDb(pub Option<f64>);

/// `none` or a dB value.
pub(crate) fn parse_opt_db(s: &str) -> Result<OptDb, String> {
    if s.eq_ignore_ascii_case("none") || s.eq_ignore_ascii_case("off") {
        return Ok(OptDb(None));
    }
    s.parse::<f64>()
        .map(|v| OptDb(Some(v)))
        .map_err(|_| format!("expected a dB value or `none`, got {s:?}"))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum OnOff {
    On,
    Off,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum SinkArg {
    Dsp,
    Direct,
    Default,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum PhaseArg {
    Linear,
    Minimum,
    Intermediate,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum CutoffModeArg {
    Fraction,
    NyquistStop,
    Band,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum WindowArg {
    Kaiser,
    Gaussian,
    Tukey,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum TapsUnitArg {
    Output,
    Input,
}
