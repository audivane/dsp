//! Where the engine would play a config, and the lightest upsampler it can
//! play at the requested target.

use crate::control::{config, cpu_budget};
use audivane_dsp_core::upsampling::cpu_bench::KernelRates;
use audivane_protocol::ipc::EngineConfig;
use audivane_protocol::{RateRatio, UpsamplerConfig};

/// The default fallback upsampler at the output rate `requested` lands at, with
/// the rest of the chain: the last resort when not even the bypass path
/// can play (see the module docs). The engine bypass resampler's
/// recommended design ([`config::bypass_upsampler`]: a Kaiser band
/// design sized to the output's resolution, minimum phase) at the same
/// target, so the same landing and output rate, and the same headroom.
pub fn cheapest_upsampler(requested: &UpsamplerConfig) -> UpsamplerConfig {
    UpsamplerConfig {
        target: requested.target,
        ..config::bypass_upsampler()
    }
}

/// Price a custom rational replacement at the overloaded landing, after
/// the ladder has dropped B. Keep the chosen filter for the whole step.
pub(super) fn reactive_upsampler(
    requested: &EngineConfig,
    source: u32,
    output: u32,
    rates: Option<&KernelRates>,
) -> Option<UpsamplerConfig> {
    let wanted = &requested.chain.upsampler;
    let up = if source != 0
        && output != 0
        && config::falls_back_per_rate(wanted)
        && !RateRatio::from_rates(source, output).is_integer()
    {
        let mut single = requested.clone();
        single.ab = None;
        cpu_budget::design_substitute(
            rates,
            &single,
            None,
            source,
            RateRatio::from_rates(source, output),
        )?
        .up
    } else {
        cheapest_upsampler(wanted)
    };
    (up != *wanted).then_some(up)
}

/// Where the engine would play a config on the device
/// ([`crate::engine::predicted_landings`]), as the fallback needs it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Landing {
    /// At no rate the device plays.
    None,
    /// It plays.
    Plays,
    /// DSP off plays, some source rates through the engine bypass
    /// resampler (the device lacks them).
    Converted,
}

impl Landing {
    /// The landing of `cfg` from its predicted `(graph rate, ratio)`
    /// landings ([`crate::engine::predicted_landings`]).
    pub fn of(cfg: &EngineConfig, landings: &Result<Vec<(u32, RateRatio)>, String>) -> Self {
        match landings {
            Ok(l) if l.is_empty() => Self::None,
            Err(_) => Self::None,
            Ok(l) if !cfg.dsp_enabled && l.iter().any(|(_, r)| *r != RateRatio::ONE) => {
                Self::Converted
            }
            Ok(_) => Self::Plays,
        }
    }
}
