//! The ladder of fallback steps, what ends one, and the config the engine
//! runs at each.

use crate::api::VarispeedHold;
use audivane_protocol::ipc::{EngineConfig, OverloadAction};
use audivane_protocol::{
    CircuitSolverRate, HarmonicsConfig, OutputConfig, RateTarget, UpsamplerConfig,
};

use super::circuit::independent_auto_outputs;

/// The upsampler-related part of a config, which a revert restores.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct HeavyPart {
    pub(super) upsampler: UpsamplerConfig,
    output: OutputConfig,
    ab: bool,
}

impl HeavyPart {
    pub(super) fn of(cfg: &EngineConfig) -> Self {
        Self {
            upsampler: cfg.chain.upsampler.clone(),
            output: cfg.chain.output,
            ab: cfg.ab.is_some(),
        }
    }
}

/// What the engine runs at: the heavy part and whether DSP is on.
pub(super) type RunKey = (HeavyPart, bool, Option<HarmonicsConfig>);

pub(super) fn run_key(cfg: &EngineConfig) -> RunKey {
    let adaptive = cfg.chain.harmonics.as_ref().filter(|h| {
        h.active_circuits()
            .any(|(_, c)| c.solver_rate.is_adaptive())
    });
    (HeavyPart::of(cfg), cfg.dsp_enabled, adaptive.cloned())
}

/// A fallback step, lightest last.
#[derive(Clone, Debug, PartialEq)]
#[allow(clippy::large_enum_variant)]
pub(super) enum Level {
    VarispeedBudget,
    VarispeedUnity,
    VarispeedOff,
    AbOff,
    SameRate {
        solver_hz: Option<u32>,
        lighter_up: Option<Box<UpsamplerConfig>>,
        landing: (u32, u32),
    },
    Revert(HeavyPart),
    UpsamplerOff,
    Bypass,
    LightUpsampler(Box<UpsamplerConfig>),
    /// Browser output: raise the ring lead before shedding DSP stages.
    #[cfg(target_os = "wasi")]
    RaiseLead {
        to: audivane_protocol::ipc::LeadMode,
    },
}

impl Level {
    pub(super) fn action(&self) -> OverloadAction {
        match self {
            Self::VarispeedBudget => OverloadAction::VarispeedBudget,
            Self::VarispeedUnity => OverloadAction::VarispeedUnity,
            Self::VarispeedOff => OverloadAction::VarispeedOff,
            Self::AbOff => OverloadAction::AbOff,
            Self::SameRate {
                solver_hz: Some(_), ..
            } => OverloadAction::CircuitSolverRate,
            Self::SameRate { .. } => OverloadAction::LightUpsampler,
            Self::Revert(_) => OverloadAction::Reverted,
            Self::UpsamplerOff => OverloadAction::UpsamplerOff,
            Self::Bypass => OverloadAction::Bypass,
            Self::LightUpsampler(_) => OverloadAction::LightUpsampler,
            #[cfg(target_os = "wasi")]
            Self::RaiseLead { .. } => OverloadAction::RaiseLead,
        }
    }

    pub(super) fn rank(&self) -> u8 {
        match self {
            Self::VarispeedBudget => 0,
            Self::VarispeedUnity => 1,
            Self::VarispeedOff => 2,
            Self::AbOff => 3,
            Self::SameRate {
                solver_hz: Some(_),
                lighter_up: Some(_),
                ..
            } => 5,
            Self::SameRate { .. } => 4,
            Self::Revert(_) => 6,
            Self::UpsamplerOff => 7,
            Self::Bypass => 8,
            Self::LightUpsampler(_) => 9,
            #[cfg(target_os = "wasi")]
            Self::RaiseLead { .. } => 0,
        }
    }

    /// A varispeed step: it leaves the config alone.
    pub(super) fn is_varispeed(&self) -> bool {
        matches!(
            self,
            Self::VarispeedBudget | Self::VarispeedUnity | Self::VarispeedOff
        )
    }

    /// What the step holds varispeed to: the chain's steps keep the stage
    /// off (they come after it).
    pub(super) fn hold(&self) -> VarispeedHold {
        match self {
            Self::VarispeedBudget => VarispeedHold::Budget,
            Self::VarispeedUnity => VarispeedHold::Unity,
            #[cfg(target_os = "wasi")]
            Self::RaiseLead { .. } => VarispeedHold::None,
            _ => VarispeedHold::Off,
        }
    }

    /// A chain fallback drops B and bypass drops the remaining stages.
    /// Check the materialized pair even when an edit leaves B's patch intact.
    pub(super) fn drops_protected_stage(&self, cfg: &EngineConfig) -> bool {
        use crate::engine::{codec, speaker};
        if self.is_varispeed() {
            return false;
        }
        #[cfg(target_os = "wasi")]
        if matches!(self, Self::RaiseLead { .. }) {
            return false;
        }
        // Even when B is dry, dropping the pair removes A's match cut.
        (cfg.ab.is_some() || matches!(self, Self::Bypass))
            && (codec::any_active(cfg) || speaker::any_active(cfg))
    }

    /// The config the engine runs for `requested` at this step.
    pub(super) fn apply(&self, requested: &EngineConfig) -> EngineConfig {
        let mut eff = requested.clone();
        match self {
            Self::VarispeedBudget | Self::VarispeedUnity | Self::VarispeedOff => return eff,
            #[cfg(target_os = "wasi")]
            Self::RaiseLead { .. } => return eff,
            Self::AbOff => {}
            Self::SameRate {
                solver_hz,
                lighter_up,
                landing,
            } => {
                if solver_hz.is_some()
                    && let Some(c) = eff
                        .chain
                        .harmonics
                        .as_mut()
                        .and_then(|h| h.active_circuits_mut().next())
                    && c.solver_rate == CircuitSolverRate::Auto
                {
                    c.solver_rate = CircuitSolverRate::Reduced;
                    eff.auto_solver_landing = Some(*landing);
                }
                if let Some(up) = lighter_up {
                    if !requested.outputs.playing().is_empty() {
                        eff.follower_upsampler = Some(requested.chain.upsampler.clone());
                    }
                    eff.chain.upsampler = up.as_ref().clone();
                }
            }
            Self::Revert(good) => {
                eff.chain.upsampler = good.upsampler.clone();
                eff.chain.output = good.output;
            }
            Self::UpsamplerOff => eff.chain.upsampler.target = RateTarget::Off,
            Self::LightUpsampler(up) => {
                eff.chain.upsampler = up.as_ref().clone();
            }
            Self::Bypass => eff.dsp_enabled = false,
        }
        // A/B off is the chain's first step; every later one keeps it off
        // (side B may carry its own heavy filter).
        eff.ab = None;
        eff
    }
}

/// Whether going from the request `from` to `to` ends a fallback at
/// `level`.
pub(super) fn ends(level: &Level, from: &EngineConfig, to: &EngineConfig) -> bool {
    if level.drops_protected_stage(to) {
        return true;
    }
    let outputs_changed = from.outputs.keep_dac_awake != to.outputs.keep_dac_awake
        || from.outputs.playing() != to.outputs.playing();
    if matches!(
        level,
        Level::Revert(_) | Level::UpsamplerOff | Level::Bypass | Level::LightUpsampler(_)
    ) && (outputs_changed || from.chain.harmonics != to.chain.harmonics)
        && independent_auto_outputs(to)
    {
        return true;
    }
    match level {
        Level::VarispeedBudget | Level::VarispeedUnity | Level::VarispeedOff => {
            HeavyPart::of(from) != HeavyPart::of(to)
                || from.dsp_enabled != to.dsp_enabled
                || from.varispeed != to.varispeed
        }
        Level::Bypass => {
            from.dsp_enabled != to.dsp_enabled || from.chain != to.chain || from.ab != to.ab
        }
        #[cfg(target_os = "wasi")]
        Level::RaiseLead { .. } => {
            reopens(from, to)
                || HeavyPart::of(from) != HeavyPart::of(to)
                || from.dsp_enabled != to.dsp_enabled
        }
        Level::SameRate { .. } => {
            reopens(from, to)
                || run_key(from) != run_key(to)
                || outputs_changed
                || from.output_channels != to.output_channels
                || from.quantum != to.quantum
                || from.alsa_periods != to.alsa_periods
                || from.ab.as_ref().map(|ab| &ab.b) != to.ab.as_ref().map(|ab| &ab.b)
        }
        // A new side B (a lighter filter, say) tries A/B again. Its
        // description, not the materialised chain B, which follows every
        // edit of chain A.
        _ => {
            HeavyPart::of(from) != HeavyPart::of(to)
                || from.ab.as_ref().map(|ab| &ab.b) != to.ab.as_ref().map(|ab| &ab.b)
        }
    }
}

/// Whether going from the request `from` to `to` changes what the engine
/// opens: the device, the formats or the rate policy.
pub(super) fn reopens(from: &EngineConfig, to: &EngineConfig) -> bool {
    from.device != to.device || from.formats != to.formats || from.rate != to.rate
}
