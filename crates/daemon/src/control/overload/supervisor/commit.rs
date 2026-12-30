//! Committing a step the engine accepted: the report it announces and the
//! line it logs.

use crate::api::VarispeedRequest;
use audivane_protocol::RateTarget;
use audivane_protocol::ipc::{EngineConfig, OverloadAction, OverloadReport};

use super::super::ladder::{Level, run_key};
use super::super::landing::Landing;
use super::super::sample::SETTLE;
use super::super::step::Transition;
use super::{Active, Attempt, Supervisor};

impl Supervisor {
    /// The engine accepted the step `t` for `requested`, as `generation`:
    /// it is in effect. Returns the line to log and the report to announce
    /// (`applied` once the audio thread runs it, [`super::super::step::Step::Confirmed`]).
    pub fn commit(
        &mut self,
        t: Transition,
        requested: &EngineConfig,
        generation: u64,
    ) -> (String, OverloadReport) {
        self.episodes += 1;
        let Transition {
            level,
            landing,
            trip,
            output_rate,
            source_rate,
        } = t;
        let why = trip.predicate();
        let upsampling = requested.chain.upsampler.target != RateTarget::Off;
        let stage = match &level {
            #[cfg(target_os = "wasi")]
            Level::RaiseLead { .. } => "output",
            l if l.is_varispeed() => "varispeed",
            Level::AbOff => "ab",
            Level::SameRate {
                solver_hz: Some(_), ..
            } => "harmonics",
            Level::SameRate { .. } => "upsampler",
            Level::Bypass => "chain",
            _ if upsampling => "upsampler",
            _ => "chain",
        };
        let vs = self
            .last
            .map_or_else(VarispeedRequest::default, |l| l.varispeed);
        let (action, mut message, done) = match &level {
            #[cfg(target_os = "wasi")]
            Level::RaiseLead { to } => {
                let label = match to {
                    audivane_protocol::ipc::LeadMode::Live => "Live (60 ms)".to_string(),
                    audivane_protocol::ipc::LeadMode::Safe => "Safe (200 ms)".to_string(),
                    audivane_protocol::ipc::LeadMode::RenderAhead { ms } if ms % 1000 == 0 => {
                        format!("Render ahead ({} s)", ms / 1000)
                    }
                    audivane_protocol::ipc::LeadMode::RenderAhead { ms } => {
                        format!("Render ahead ({ms} ms)")
                    }
                };
                let done = match to {
                    audivane_protocol::ipc::LeadMode::Live => {
                        "raised the browser output lead to Live"
                    }
                    audivane_protocol::ipc::LeadMode::Safe => {
                        "raised the browser output lead to Safe (200 ms)"
                    }
                    audivane_protocol::ipc::LeadMode::RenderAhead { .. } => {
                        "raised the browser output lead to Render ahead"
                    }
                };
                (
                    OverloadAction::RaiseLead,
                    format!(
                        "The engine raised the browser output lead to {label}: the chain {why}. Your settings are kept."
                    ),
                    done,
                )
            }
            Level::VarispeedBudget => (
                OverloadAction::VarispeedBudget,
                format!(
                    "The engine narrowed varispeed's speed range to what half of each period \
                     sustains: the chain with varispeed {why}. Your settings are kept."
                ),
                "pinned varispeed's processing budget at half the period",
            ),
            Level::VarispeedUnity => (
                OverloadAction::VarispeedUnity,
                format!(
                    "The engine held varispeed at 1× (you asked for {:.2}×): the chain with \
                     varispeed {why}. Your settings are kept; a new speed tries again.",
                    vs.speed
                ),
                "held varispeed at 1×",
            ),
            Level::VarispeedOff => {
                let after_unity = matches!(
                    self.active.as_ref().map(|a| &a.level),
                    Some(Level::VarispeedUnity)
                );
                (
                    OverloadAction::VarispeedOff,
                    format!(
                        "The engine switched varispeed off: {}the chain with varispeed {why}. \
                         Your settings are kept; a new varispeed setting tries again.",
                        if after_unity { "even at 1×, " } else { "" }
                    ),
                    "switched varispeed off",
                )
            }
            Level::AbOff => (
                OverloadAction::AbOff,
                format!(
                    "The engine turned A/B off and kept chain A: both sides together {why}. \
                     Your settings are kept; a new side B (a lighter filter, say) tries again."
                ),
                "turned A/B off (chain A kept)",
            ),
            Level::SameRate {
                solver_hz: Some(hz),
                lighter_up,
                ..
            } => (
                OverloadAction::CircuitSolverRate,
                format!(
                    "Auto Circuit selected a {:.1} kHz solver{} at the same DAC rate. The chain {why}.",
                    f64::from(*hz) / 1_000.0,
                    if lighter_up.is_some() {
                        " and a lighter upsampler"
                    } else {
                        ""
                    },
                ),
                "reduced the Circuit solver rate at the same DAC rate",
            ),
            Level::LightUpsampler(up) if up.preset.is_some() => (
                OverloadAction::LightUpsampler,
                format!(
                    "The engine switched to its bypass resampler's filter at the same output \
                     rate: this one {why}, and the DAC plays nothing lighter. Your setting is \
                     kept; lower the taps or the output rate."
                ),
                "switched to the bypass resampler's filter at the same output rate (nothing \
                 lighter plays on this device)",
            ),
            Level::SameRate { .. } | Level::LightUpsampler(_) => (
                OverloadAction::LightUpsampler,
                format!(
                    "The engine selected a lighter upsampler at the same DAC rate. The chain {why}."
                ),
                "selected a lighter upsampler at the same DAC rate",
            ),
            Level::Revert(_) => (
                OverloadAction::Reverted,
                format!(
                    "The engine went back to the previous upsampler setting: this one {why}. \
                     Your setting is kept; lower the taps or the output rate."
                ),
                "went back to the last upsampler setting that ran",
            ),
            Level::UpsamplerOff => (
                OverloadAction::UpsamplerOff,
                format!(
                    "The engine switched the upsampler off: it {why}. Your setting is kept; \
                     lower the taps or the output rate."
                ),
                "switched the upsampler off",
            ),
            Level::Bypass => {
                let after_off = matches!(
                    self.active.as_ref().map(|a| &a.level),
                    Some(Level::UpsamplerOff)
                );
                let converted = landing == Landing::Converted;
                (
                    OverloadAction::Bypass,
                    format!(
                        "The engine switched DSP off: {}the chain {why}.{} Your settings are \
                         kept; make the chain lighter.",
                        if after_off {
                            "even without the upsampler, "
                        } else {
                            ""
                        },
                        if converted {
                            " Where the DAC lacks the source's rate, the engine's bypass \
                             resampler converts it (its recommended filter, nothing else of the \
                             chain)."
                        } else {
                            ""
                        }
                    ),
                    if converted {
                        "switched to the bypass path (the engine's bypass resampler converts \
                         the rates the device lacks: resample-only)"
                    } else {
                        "switched to the bypass path"
                    },
                )
            }
        };
        if vs.wanted && !level.is_varispeed() {
            message.push_str(" Varispeed stays off while this runs.");
        }
        if requested.ab.is_some() && !level.is_varispeed() && level != Level::AbOff {
            message.push_str(" A/B stays off while this runs.");
        }
        let report = OverloadReport {
            stage: stage.to_string(),
            output_rate,
            load: trip.load,
            action,
            solver_rate_hz: match &level {
                Level::SameRate { solver_hz, .. } => *solver_hz,
                _ => None,
            },
            message,
            episode: self.episodes,
            applied: false,
            source_rate,
        };
        let running = level.apply(requested);
        self.applied = Some(run_key(&running));
        self.expect = generation;
        self.latched = false;
        self.reset_window(SETTLE);
        self.active = Some(Active {
            from: requested.clone(),
            level,
            report: report.clone(),
            trip,
            attempt: Attempt::new(generation, self.probes()),
            checked: None,
        });
        self.ending = None;
        let log = format!(
            "DSP overload of the {stage} at {output_rate} Hz ({}); {done} (the saved config is \
             unchanged)",
            trip.log()
        );
        (log, report)
    }
}
