//! The next step to try: the ladder walked to the first one that plays.

use crate::api::VarispeedRequest;
use audivane_protocol::RateTarget;
use audivane_protocol::ipc::{ClassAbWorkCap, EngineConfig, OverloadAction, OverloadReport};

use super::super::circuit::{
    MIN_STAGE_LOAD, circuit_at_floor, independent_auto_outputs, same_rate_steps,
};
use super::super::ladder::{HeavyPart, Level};
use super::super::landing::{Landing, reactive_upsampler};
use super::super::sample::SETTLE;
use super::super::step::{Step, Transition, Trip};
use super::Supervisor;

impl Supervisor {
    pub(super) fn next_step(
        &mut self,
        from: Option<&Level>,
        from_failed: bool,
        trip: Trip,
        (output_rate, source_rate): (u32, u32),
        requested: &EngineConfig,
        plays: &dyn Fn(&EngineConfig) -> Landing,
    ) -> Step {
        if trip.stage_load.is_some_and(super::super::class_ab::hot) {
            let Some(cap) = self.last.and_then(|s| s.class_ab_cap) else {
                return Step::Nothing;
            };
            if cap.mode == ClassAbWorkCap::Extended {
                self.floor_notice = None;
                self.class_ab_cap.requested(
                    cap.landing,
                    ClassAbWorkCap::Reduced,
                    std::time::Instant::now(),
                );
                self.reset_window(0);
                return Step::ClassAbWorkCap {
                    landing: cap.landing,
                    mode: ClassAbWorkCap::Reduced,
                };
            }
        }
        self.reset_window(SETTLE);
        // A circuit at its floor is the hot stage: keep it, report it, and
        // switch nothing (no lower tier, no other path).
        if let Some(stage) = trip.stage_load
            && stage.circuit >= MIN_STAGE_LOAD
            && stage.circuit >= stage.upsampler
            && self
                .last
                .and_then(|s| s.class_ab_cap)
                .is_none_or(|_| super::super::class_ab::hot(stage))
            && let Some(model) = circuit_at_floor(requested, output_rate)
        {
            return self.floor_notice(trip, (output_rate, source_rate), requested, &model);
        }
        if let Some((level, landing)) = self.choose(
            from,
            from_failed,
            (trip, output_rate, source_rate),
            requested,
            plays,
        ) {
            return Step::Try(Transition {
                level,
                landing,
                trip,
                output_rate,
                source_rate,
            });
        }
        if self.exhausted_logged {
            return Step::Nothing;
        }
        self.exhausted_logged = true;
        Step::Exhausted {
            log: format!(
                "DSP overload at {output_rate} Hz ({}) with nothing lighter left that the device \
                 plays",
                trip.log()
            ),
        }
    }

    fn floor_notice(
        &mut self,
        trip: Trip,
        (output_rate, source_rate): (u32, u32),
        requested: &EngineConfig,
        model: &audivane_protocol::CircuitModel,
    ) -> Step {
        if self.floor_notice.is_some() {
            return Step::Nothing;
        }
        self.episodes += 1;
        let (label, floor) = (model.label(), model.min_solver_rate().label());
        let sample = self.last.expect("a floor notice follows a playback sample");
        let reduced = sample
            .class_ab_cap
            .is_some_and(|cap| cap.mode == ClassAbWorkCap::Reduced);
        let playing = if reduced {
            format!("It keeps running at {floor} with the reduced work cap")
        } else {
            format!("It keeps running at {floor} and nothing was switched")
        };
        let report = OverloadReport {
            stage: "harmonics".into(),
            output_rate,
            load: trip.load,
            action: OverloadAction::CircuitFloor,
            solver_rate_hz: None,
            message: format!(
                "The {label} {} at its minimum solver tier ({floor}), so playback can drop out. \
                 {playing}. Its fitted \
                 Approximation runs much lighter.",
                trip.predicate()
            ),
            episode: self.episodes,
            applied: true,
            source_rate,
        };
        self.floor_notice = Some(super::FloorNotice {
            custom_warning: false,
            landing: sample.cap_landing(),
            harmonics: requested.chain.harmonics.clone(),
            report,
        });
        Step::CircuitFloor {
            log: format!(
                "DSP overload of the {label} at its {floor} solver floor at {output_rate} Hz \
                 ({}); kept running, nothing switched",
                trip.log()
            ),
        }
    }

    /// Browser output (wasm): raise the ring lead next (Live -> Safe ->
    /// RenderAhead), if it is still lower than RenderAhead and this step has
    /// not failed for the current request.
    #[cfg(target_os = "wasi")]
    fn next_lead_level(&self) -> Option<Level> {
        if self
            .failed
            .iter()
            .any(|l| matches!(l, Level::RaiseLead { .. }))
        {
            return None;
        }
        let current = self
            .last
            .map_or(audivane_protocol::ipc::LeadMode::Live, |s| s.lead);
        match current {
            audivane_protocol::ipc::LeadMode::Live => Some(Level::RaiseLead {
                to: audivane_protocol::ipc::LeadMode::Safe,
            }),
            audivane_protocol::ipc::LeadMode::Safe => Some(Level::RaiseLead {
                to: audivane_protocol::ipc::LeadMode::RenderAhead {
                    ms: super::super::LEAD_RENDER_AHEAD_MS,
                },
            }),
            audivane_protocol::ipc::LeadMode::RenderAhead { .. } => None,
        }
    }

    /// The next step after `from` (`None`: the first one): lighter, not
    /// failed for this request, and playable, with where it plays. A step
    /// that ran (and still overloaded) is not followed by a heavier one: the
    /// light upsampler only follows a revert, or a step that failed.
    pub(super) fn choose(
        &self,
        from: Option<&Level>,
        from_failed: bool,
        (trip, output_rate, source_rate): (Trip, u32, u32),
        requested: &EngineConfig,
        plays: &dyn Fn(&EngineConfig) -> Landing,
    ) -> Option<(Level, Landing)> {
        let wanted = HeavyPart::of(requested);
        let upsampling = requested.chain.upsampler.target != RateTarget::Off;
        let mut ladder = Vec::new();
        // Browser output: raising the lead is the first step, before any
        // DSP stage is shed.
        #[cfg(target_os = "wasi")]
        if (from.is_none() || matches!(from, Some(Level::RaiseLead { .. })))
            && let Some(lead) = self.next_lead_level()
        {
            ladder.push(lead);
        }
        // Varispeed's steps, while its stage runs: each only where it
        // changes something.
        let vs = self
            .last
            .map_or_else(VarispeedRequest::default, |l| l.varispeed);
        if vs.running {
            if vs.budget < 0.5 {
                ladder.push(Level::VarispeedBudget);
            }
            if vs.speed > 1.0 {
                ladder.push(Level::VarispeedUnity);
            }
            ladder.push(Level::VarispeedOff);
        }
        if requested.dsp_enabled && requested.ab.is_some() {
            ladder.push(Level::AbOff);
        }
        // Time only the single chain that is actually playing. Existing
        // A/B handling runs first, then supplies a fresh single-chain window.
        if let Some(sample) = &self.last
            && (requested.ab.is_none()
                || matches!(from, Some(Level::AbOff | Level::SameRate { .. })))
        {
            ladder.extend(
                same_rate_steps(requested, sample, trip, from, from_failed)
                    .into_iter()
                    .flatten(),
            );
        }
        // A local Auto overload may change only this output's chain.
        // The legacy rate/DSP fallbacks would also alter the followers.
        let independent = independent_auto_outputs(requested);
        if !independent {
            if let Some(good) = &self.last_good
                && *good != wanted
            {
                ladder.push(Level::Revert(good.clone()));
            }
            if upsampling {
                ladder.push(Level::UpsamplerOff);
            }
            if requested.dsp_enabled {
                ladder.push(Level::Bypass);
            }
        }
        let start = match from {
            None => 0,
            #[cfg(target_os = "wasi")]
            Some(Level::RaiseLead { .. }) => 0,
            Some(l) => l.rank() + u8::from(!(from_failed && matches!(l, Level::SameRate { .. }))),
        };
        let lighter_ran = matches!(from, Some(Level::UpsamplerOff | Level::Bypass)) && !from_failed;
        let playable = |l: Level| {
            if l.rank() < start || self.failed.contains(&l) {
                return None;
            }
            #[cfg(target_os = "wasi")]
            if matches!(l, Level::RaiseLead { .. }) {
                return Some((l, Landing::Plays));
            }
            if l.drops_protected_stage(requested) {
                return None;
            }
            match plays(&l.apply(requested)) {
                Landing::None => None,
                landing => Some((l, landing)),
            }
        };
        ladder.into_iter().find_map(playable).or_else(|| {
            // Only price the last resort when no earlier step plays.
            if independent || !requested.dsp_enabled || !upsampling || lighter_ran {
                return None;
            }
            let up = reactive_upsampler(
                requested,
                source_rate,
                output_rate,
                crate::control::cpu_budget::measured(),
            )?;
            playable(Level::LightUpsampler(Box::new(up)))
        })
    }
}
