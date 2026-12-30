//! Fall back to a lighter chain when the DSP chain runs over real time.
//!
//! The control plane samples the engine every [`TICK`] and calls the window
//! overloaded when the load sits at real time in most samples, when underruns
//! hit a large share of the periods processed, or when the audio thread is
//! demoted to normal priority after `SIGXCPU` (a signal that found it at normal
//! priority already, or a demotion the kernel refused, is not one). The engine
//! then runs a lighter config, one step at a time, each only if the device can
//! play it ([`crate::engine::predicted_landings`]); `docs/control-plane.md`
//! ("DSP overload") holds the full rules.
//!
//! While varispeed's stage runs, its steps come first
//! ([`crate::api::VarispeedHold`]): they leave the config alone, so the engine
//! takes them through [`crate::api::Engine::set_varispeed_hold`] and their
//! attempt is the chain already running: its budget pinned at half the period,
//! its speed held at 1×, the stage retired. Then the chain's steps:
//!
//! 0. A/B off, keeping chain A;
//! 1. the last upsampler setting that ran without overload in this run;
//! 2. the upsampler off, where the device plays a graph rate at x1;
//! 3. DSP off: at x1, else through the engine bypass resampler;
//! 4. as a last resort, Recommended or a lighter form at the requested target
//!    and output rate.
//!
//! A step is a transition the caller stages: apply [`Supervisor::config_for`]
//! and commit with [`Supervisor::commit`] only once the engine accepted it. Each
//! accepted config is an `Attempt` with its own readiness, timeout and
//! confirmation, and the report says `applied` once its chain landed with the
//! engine neither switching nor in error. A refused or failed step moves to the
//! next that plays; when none is left the fallback ends ([`Step::End`]).
//!
//! The saved config is never changed: [`Supervisor::plan`] and
//! [`Supervisor::commit_request`] map what is requested to what runs, so a
//! refused edit leaves the fallback as it was. It holds until the request
//! changes what it replaced (the upsampler, the output, A/B), the daemon
//! restarts (which falls back the same way instead of crash-looping), or,
//! for the chain's steps, playback moves to another source rate
//! ([`Step::RateLeft`]): the fallback is per rate. The request runs at the
//! new rate, and the rate left counts as over budget for it
//! ([`Supervisor::tripped_rates`]), so the per-rate plan
//! ([`super::cpu_budget::plan_rates`]) builds a lighter upsampler there
//! before it opens next time. That plan is the first line: this detector is
//! the net for a wrong estimate.
//!
//! A config counts as running fine (the one step 1 returns to) after three calm
//! seconds with no fallback, DSP on, its generation up and the device upsampled
//! ([`Supervisor::seed`] judges the start-up config the same way).
//!
//! Pure: the caller feeds samples and applies what it returns, serialized with
//! config edits.

/// Render-ahead lead the browser overload step raises to, milliseconds.
#[cfg(target_os = "wasi")]
pub const LEAD_RENDER_AHEAD_MS: u32 = 10_000;

mod circuit;
pub mod class_ab;
mod ladder;
mod landing;
mod sample;
mod step;
mod supervisor;

#[cfg(test)]
mod tests;

pub(crate) use circuit::{MIN_STAGE_LOAD, auto_requested, reduced_rate};
pub use landing::Landing;
#[cfg(test)]
pub use landing::cheapest_upsampler;
pub use sample::{Sample, TICK};
pub use step::{Step, Transition};
pub use supervisor::Supervisor;
