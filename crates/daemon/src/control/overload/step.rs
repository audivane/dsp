//! A step chosen and not applied yet, what made the window an overload, and
//! what the caller does next.

use crate::api::{StageLoad, VarispeedHold};
use audivane_protocol::ipc::OverloadAction;

use super::ladder::Level;
use super::landing::Landing;

/// A fallback step chosen by [`super::Supervisor::observe`] and not applied yet.
/// The caller applies [`super::Supervisor::config_for`] and then calls
/// [`super::Supervisor::commit`] (the engine accepted it) or
/// [`super::Supervisor::rejected`] (it did not). A varispeed step
/// ([`Self::varispeed_hold`]) leaves the config alone: the caller sets the
/// hold instead and commits it with [`super::Supervisor::expected_generation`].
#[derive(Clone, Debug, PartialEq)]
pub struct Transition {
    pub(super) level: Level,
    pub(super) landing: Landing,
    pub(super) trip: Trip,
    pub(super) output_rate: u32,
    /// The source rate it is for (0: unknown).
    pub(super) source_rate: u32,
}

impl Transition {
    /// The hold a varispeed step sets (`None`: a step of the chain).
    pub fn varispeed_hold(&self) -> Option<VarispeedHold> {
        self.level.is_varispeed().then(|| self.level.hold())
    }

    pub fn same_dac_rate(&self) -> Option<(u32, u32)> {
        matches!(self.level, Level::SameRate { .. }).then_some((self.source_rate, self.output_rate))
    }

    /// The browser output lead mode this step raises to (wasm only).
    pub fn lead_mode(&self) -> Option<audivane_protocol::ipc::LeadMode> {
        #[cfg(target_os = "wasi")]
        if let Level::RaiseLead { to } = &self.level {
            return Some(*to);
        }
        None
    }
}

/// What made the window an overload.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Cause {
    /// The load at or above real time in most samples.
    Load,
    /// Underruns in a large share of the periods processed.
    Underruns { failed: u64, periods: u64 },
    /// The audio thread moved from real-time to normal priority
    /// (`SIGXCPU`).
    Demotion,
}

/// An overload: its cause and the mean load over the window.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Trip {
    pub(super) load: f64,
    pub(super) cause: Cause,
    pub(super) stage_load: Option<StageLoad>,
    /// The request's own upsampler ran when it tripped (not the per-rate
    /// plan's): the fallback is per rate ([`Step::RateLeft`]). One made
    /// while the plan's lighter design ran holds as before: the estimate
    /// and its fallback both failed there.
    pub(super) per_rate: bool,
}

impl Trip {
    /// Why, after a subject ("this one", "it", "the chain"), for the
    /// notice: the load is quoted only when it was the cause.
    pub(super) fn predicate(&self) -> String {
        match self.cause {
            Cause::Load => format!(
                "needed more CPU than real time allows (load {})",
                percent(self.load)
            ),
            Cause::Underruns { .. } => {
                "could not keep up: the DAC ran short of samples in many periods".into()
            }
            Cause::Demotion => "ran so long without a break that the audio thread was moved off \
                 real-time priority"
                .into(),
        }
    }

    /// The cause, for the log.
    pub(super) fn log(&self) -> String {
        match self.cause {
            Cause::Load => format!("load {} of real time", percent(self.load)),
            Cause::Underruns { failed, periods } => {
                format!("underruns in {failed} of {periods} periods")
            }
            Cause::Demotion => "the audio thread moved off real-time priority".into(),
        }
    }
}

/// What the caller does after [`super::Supervisor::observe`] or
/// [`super::Supervisor::rejected`].
#[derive(Clone, Debug, PartialEq)]
#[allow(clippy::large_enum_variant)]
pub enum Step {
    Nothing,
    /// Fade and suspend only the main custom circuit if its revision still matches.
    HoldCustom {
        token: u64,
    },
    /// Stage this step: apply [`super::Supervisor::config_for`] to the engine.
    Try(Transition),
    /// Update a live output's work cap at its next DSP period boundary.
    ClassAbWorkCap {
        landing: super::class_ab::CapLanding,
        mode: audivane_protocol::ipc::ClassAbWorkCap,
    },
    /// The step in effect now runs on the audio thread: announce its report
    /// (now `applied`) again.
    Confirmed,
    /// Overloaded with nothing lighter left that plays: log this once.
    Exhausted {
        log: String,
    },
    /// A circuit at its solver floor is the hot stage: it keeps running and
    /// nothing changes; the report ([`super::Supervisor::report`]) is new.
    CircuitFloor {
        log: String,
    },
    /// The fallback does not run and no other step is left to try on this
    /// device and policy: apply the request to the engine, then call
    /// [`super::Supervisor::end`] once it accepted it, or
    /// [`super::Supervisor::end_refused`] (it stays pending and is asked again).
    End,
    /// A new varispeed request ended the varispeed step in effect (nothing
    /// to apply but the hold, [`super::Supervisor::varispeed_hold`]).
    Ended,
    /// Playback moved from the source rate the chain's fallback was made
    /// for (`from`) to another (`to`): the fallback is per rate, so it ends
    /// there. Handled as [`Self::End`] (apply the request, then
    /// [`super::Supervisor::end`] or [`super::Supervisor::end_refused`]); `from` counts as
    /// over budget for the request from now on
    /// ([`super::Supervisor::tripped_rates`]).
    RateLeft {
        from: u32,
        to: u32,
    },
}

fn percent(load: f64) -> String {
    format!("{:.0}%", load * 100.0)
}

pub(super) fn action_name(action: OverloadAction) -> &'static str {
    match action {
        OverloadAction::VarispeedBudget => "varispeed budget pinned",
        OverloadAction::VarispeedUnity => "varispeed at 1x",
        OverloadAction::VarispeedOff => "varispeed off",
        OverloadAction::AbOff => "A/B off",
        OverloadAction::CircuitSolverRate => "lower Circuit solver rate",
        OverloadAction::Reverted => "back to the last setting that ran",
        OverloadAction::UpsamplerOff => "upsampler off",
        OverloadAction::LightUpsampler => "lightest upsampler",
        OverloadAction::Bypass => "bypass",
        OverloadAction::RaiseLead => "raise the browser output lead",
        OverloadAction::None => "none",
        OverloadAction::Recommended => "Recommended",
        OverloadAction::CircuitFloor => "circuit kept at its solver floor",
    }
}
