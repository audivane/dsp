//! Feeding a sample: the judgement of the window and of the step in effect.

use super::super::class_ab;
use crate::api::StageLoad;
use audivane_protocol::ipc::{ClassAbWorkCap, EngineConfig};
use audivane_protocol::{RateRatio, RateTarget};

use super::super::circuit::auto_requested;
use super::super::ladder::{HeavyPart, Level, run_key};
use super::super::landing::Landing;
use super::super::sample::{
    CALM_LOAD, CONFIRM_WAIT, FAILED_SHARE, GOOD_AFTER, LOADED_SAMPLES, MIN_FAILED, SETTLE, Sample,
    WINDOW,
};
use super::super::step::{Cause, Step, Transition, Trip, action_name};
use super::{Slot, Supervisor};

impl Supervisor {
    /// Feed one sample with the current request; returns what to do.
    /// `plays` says whether the engine would find a rate to play a config
    /// at on the device ([`crate::engine::predicted_landings`]).
    pub fn observe(
        &mut self,
        s: Sample,
        requested: &EngineConfig,
        plays: &dyn Fn(&EngineConfig) -> Landing,
    ) -> Step {
        let prev = self.last.replace(s);
        let stale = self.clear_stale_floor_notice(requested, s.cap_landing());
        let token = s.custom_hold_token;
        if (token != 0 || prev.is_some_and(|p| p.custom_hold_token != 0))
            && (stale
                || !s.running
                || !s.wanted
                || s.error
                || s.switching
                || s.chain_generation < self.expect
                || s.varispeed.hold_ack < self.expect_hold
                || prev.is_some_and(|p| {
                    p.custom_hold_token != token
                        || p.device != s.device
                        || p.chain_generation != s.chain_generation
                        || p.cap_landing() != s.cap_landing()
                }))
        {
            self.window.clear();
            self.clear_custom_warning();
        }
        if token == crate::api::CUSTOM_HELD {
            // A bypass would send dry audio while the user expects silence.
            self.latched = false;
            self.reset_window(0);
            return Step::Nothing;
        }
        // A demotion before the first sample counts too (the counters start
        // at 0 with the engine).
        let before = |f: fn(&Sample) -> u64| prev.as_ref().map_or(0, f);
        // Only a real real-time to normal transition is an overload; a
        // signal that found the thread at normal priority, or a demotion
        // the kernel refused, is not (the load and underrun rules judge
        // what such a chain does).
        let signal = s.rt_overloads > before(|p| p.rt_overloads);
        let refused = s.rt_failed_demotions > before(|p| p.rt_failed_demotions);
        let signals = s.rt_signals.saturating_sub(before(|p| p.rt_signals));
        if refused {
            log::warn!(
                "the audio thread ran out of its real-time budget and the kernel refused to \
                 demote it ({} times so far)",
                s.rt_failed_demotions
            );
        } else if signals > 0 && !signal {
            log::debug!("SIGXCPU for the audio thread at normal priority: no overload");
        }
        let (failed, periods) = match prev {
            Some(p) => (
                s.xrun_events.saturating_sub(p.xrun_events),
                s.periods.saturating_sub(p.periods),
            ),
            None => (0, 0),
        };
        // Latched through startup and settling. A demotion is the chain's
        // that ran on the audio thread when it happened (published with
        // it): one of the old chain is not the new one's, one while the new
        // chain warms up next to the old one is.
        if signal
            && s.rt_overload_generation >= self.expect
            && s.rt_overload_hold_seq >= self.expect_hold
        {
            self.latched = true;
        }
        if s.device != 0 && self.device != Some(s.device) {
            if self.device.is_some() {
                // Another device behind the same name: a new attempt, and
                // every step may play (or fail) there anew, and every rate
                // is priced anew.
                self.failed.clear();
                self.tripped = None;
                self.ending = None;
                let probes = before(|p| p.probes);
                if let Some(a) = &mut self.active {
                    let generation = a.attempt.generation;
                    a.retry(generation, probes);
                }
            }
            self.device = Some(s.device);
        }
        // A new varispeed request replaces what a varispeed step held
        // back: the step ends and the request is judged afresh (its steps
        // may play again).
        if prev.is_some_and(|p| p.varispeed.requests != s.varispeed.requests) {
            self.failed.retain(|l| !l.is_varispeed());
            if self.active.as_ref().is_some_and(|a| a.level.is_varispeed()) {
                self.active = None;
                self.ending = None;
                self.exhausted_logged = false;
                self.latched = false;
                self.reset_window(SETTLE / 2);
                return Step::Ended;
            }
        }
        let now = std::time::Instant::now();
        if let Some(step) = self.judge_step(&s, requested, plays) {
            self.class_ab_cap.observe(None, false, now);
            return step;
        }
        if !s.running || s.chain_generation < self.expect || s.varispeed.hold_ack < self.expect_hold
        {
            self.window.clear();
            self.calm = 0;
            self.class_ab_cap.observe(None, false, now);
            return Step::Nothing;
        }
        if self.settle > 0 {
            self.class_ab_cap.observe(None, false, now);
            self.settle -= 1;
            return Step::Nothing;
        }
        let cap = s.class_ab_cap;
        let custom = token != 0
            && requested.dsp_enabled
            && requested.ab.is_none()
            && s.wanted
            && !s.switching
            && !s.error
            && requested.chain.harmonics.as_ref().is_some_and(|h| {
                let mut circuits = h.active_circuits();
                circuits.next().is_some_and(|(_, c)| {
                    matches!(c.model, audivane_protocol::CircuitModel::Custom(_))
                }) && circuits.next().is_none()
            });
        let adaptive = custom || auto_requested(requested) || cap.is_some();
        if adaptive
            && prev.is_some_and(|p| {
                p.chain_generation != s.chain_generation
                    || p.chain_swap_seq != s.chain_swap_seq
                    || p.source_rate != s.source_rate
                    || p.output_rate != s.output_rate
                    || p.device != s.device
                    || p.class_ab_cap.map(|cap| cap.mode) != cap.map(|cap| cap.mode)
            })
        {
            // A new chain/format needs its own evidence; timing and period
            // pressure from the outgoing one do not identify its hot stage.
            self.window.clear();
        }
        let stages = s.stage_load.filter(|_| periods > 0 && s.wanted);
        // No completed period means no fresh load evidence. A driver may
        // keep reporting its last value long after callbacks have stalled.
        if custom && periods == 0 && !self.latched {
            self.reset_window(0);
            return Step::Nothing;
        }
        // Harmonics and the upsampler are timed separately. Convolution
        // and other work are visible only in total callback load.
        let circuit_hot = |stage: StageLoad, total: f64| {
            stage.circuit > 0.5 * total.max(1.0)
                && stage.circuit > stage.upsampler
                && stage.circuit > stage.class_ab
        };
        let lost_attribution = stages.is_none()
            || ((s.load >= 1.0 || failed > 0) && !stages.is_some_and(|t| circuit_hot(t, s.load)));
        if !custom || lost_attribution {
            self.clear_custom_warning();
        }
        self.window.push_back(Slot {
            load: s.load,
            failed,
            periods,
            stage_load: stages,
        });
        if self.window.len() > WINDOW {
            self.window.pop_front();
        }
        let loaded = self.window.iter().filter(|w| w.load >= 1.0).count();
        let failed_total: u64 = self.window.iter().map(|w| w.failed).sum();
        let periods_total: u64 = self.window.iter().map(|w| w.periods).sum();
        // Allow an Auto chain to collect its stage window before choosing
        // a response to xruns. An RT demotion can still trip immediately.
        let underrunning = failed_total >= MIN_FAILED
            && (!s.wanted || !adaptive || self.window.len() >= LOADED_SAMPLES)
            && failed_total as f64 >= FAILED_SHARE * periods_total.max(1) as f64;
        let cause = if loaded >= LOADED_SAMPLES {
            Some(Cause::Load)
        } else if underrunning {
            Some(Cause::Underruns {
                failed: failed_total,
                periods: periods_total,
            })
        } else {
            self.latched.then_some(Cause::Demotion)
        };
        let stage_load = cause
            .filter(|_| s.wanted)
            .and_then(|cause| self.window_stage_load(cause));
        // The render load can already identify a hot poll before the full
        // overload window trips. PCM misses alone need the same sustained
        // underrun evidence as the step down.
        let attributed = (s.load >= 1.0 && stages.is_some_and(class_ab::hot))
            || stage_load.is_some_and(class_ab::hot);
        let clean = s.wanted && periods > 0 && !attributed;
        if self.class_ab_cap.observe(cap, clean, now)
            && let Some(cap) = cap
        {
            self.floor_notice = None;
            self.class_ab_cap
                .requested(cap.landing, ClassAbWorkCap::Extended, now);
            self.reset_window(0);
            return Step::ClassAbWorkCap {
                landing: cap.landing,
                mode: ClassAbWorkCap::Extended,
            };
        }
        if cap.is_some_and(|cap| self.class_ab_cap.waiting(cap.landing)) {
            self.window.clear();
            return Step::Nothing;
        }
        let Some(cause) = cause else {
            if self.window.len() == WINDOW {
                self.clear_custom_warning();
            }
            let key = (s.chain_generation, s.output_rate, s.ratio);
            if self.calm_key != Some(key) {
                self.calm_key = Some(key);
                self.calm = 0;
            }
            if s.load < CALM_LOAD && failed == 0 {
                self.calm += 1;
            } else {
                self.calm = 0;
            }
            if self.calm >= GOOD_AFTER && self.upsampler_runs(&s, requested) {
                self.last_good = Some(HeavyPart::of(requested));
            }
            return Step::Nothing;
        };
        let load = self.window.iter().map(|w| w.load).sum::<f64>() / self.window.len() as f64;
        self.latched = false;
        if custom
            && !lost_attribution
            && stage_load.is_some_and(|t| circuit_hot(t, load))
            && self
                .window
                .iter()
                .filter(|w| {
                    w.periods > 0
                        && w.stage_load.is_some_and(|t| circuit_hot(t, w.load))
                        && (!matches!(cause, Cause::Load) || w.load >= 1.0)
                })
                .count()
                >= LOADED_SAMPLES
        {
            let warned = self.floor_notice.as_ref().is_some_and(|n| n.custom_warning);
            self.reset_window(0);
            if warned {
                return Step::HoldCustom { token };
            }
            self.episodes += 1;
            let message = "The custom circuit cannot keep up with playback. Continued overload will silence it until reset.";
            self.floor_notice = Some(super::FloorNotice {
                custom_warning: true,
                landing: s.cap_landing(),
                harmonics: requested.chain.harmonics.clone(),
                report: audivane_protocol::ipc::OverloadReport {
                    stage: "harmonics".into(),
                    output_rate: s.output_rate,
                    source_rate: s.source_rate,
                    load,
                    action: audivane_protocol::ipc::OverloadAction::CircuitFloor,
                    solver_rate_hz: None,
                    message: message.into(),
                    episode: self.episodes,
                    applied: true,
                },
            });
            return Step::CircuitFloor {
                log: message.into(),
            };
        }
        self.clear_custom_warning();
        // The stock floor notice only compares circuit and upsampler.
        // Do not route a minority custom cost back into that notice.
        let stage_load = stage_load.map(|mut timing| {
            if custom && !circuit_hot(timing, load) {
                timing.circuit = 0.0;
            }
            timing
        });
        let current = self.active.as_ref().map(|a| a.level.clone());
        self.next_step(
            current.as_ref(),
            false,
            Trip {
                load,
                cause,
                stage_load,
                per_rate: !s.substituted,
            },
            (s.output_rate, s.source_rate),
            requested,
            plays,
        )
    }

    fn window_stage_load(&self, cause: Cause) -> Option<StageLoad> {
        let (sum, count) = self
            .window
            .iter()
            .filter(|slot| match cause {
                Cause::Load => slot.load >= 1.0,
                Cause::Underruns { .. } => slot.load >= 1.0 || slot.failed > 0,
                Cause::Demotion => false,
            })
            .filter_map(|slot| slot.stage_load)
            .fold((StageLoad::default(), 0), |(sum, count), stage| {
                (
                    StageLoad {
                        upsampler: sum.upsampler + stage.upsampler,
                        circuit: sum.circuit + stage.circuit,
                        class_ab: sum.class_ab + stage.class_ab,
                    },
                    count + 1,
                )
            });
        // A period can span several polls. Attribute pressure from any
        // fresh, completed periods in the overloaded part of the window.
        (count > 0).then(|| StageLoad {
            upsampler: sum.upsampler / count as f64,
            circuit: sum.circuit / count as f64,
            class_ab: sum.class_ab / count as f64,
        })
    }

    /// The checks of the step in effect for the sample `s`: a pending end,
    /// its landing on the device, then its attempt (an open that failed, a
    /// resume that stalled, its confirmation). `Some` when they decide.
    fn judge_step(
        &mut self,
        s: &Sample,
        requested: &EngineConfig,
        plays: &dyn Fn(&EngineConfig) -> Landing,
    ) -> Option<Step> {
        self.active.as_ref()?;
        if let Some(wait) = &mut self.ending {
            if *wait > 1 {
                *wait -= 1;
                return Some(Step::Nothing);
            }
            *wait = 0;
            return Some(Step::End);
        }
        if let Some(a) = &self.active
            && matches!(a.level, Level::SameRate { .. })
            && s.running
            && s.source_rate != 0
            && s.output_rate != 0
            && (s.source_rate != a.report.source_rate || s.output_rate != a.report.output_rate)
        {
            self.ending = Some(0);
            self.end_refusals = 0;
            return Some(Step::End);
        }
        // Per rate: a chain fallback made at one source rate ends once
        // playback runs at another (the request is judged there afresh, and
        // the per-rate plan keeps the old rate on a fallback).
        if let Some(a) = &self.active
            && !a.level.is_varispeed()
            && !matches!(a.level, Level::SameRate { .. })
            && a.trip.per_rate
            && a.report.source_rate != 0
            && s.running
            && !s.switching
            && !s.error
            && s.source_rate != 0
            && s.source_rate != a.report.source_rate
        {
            let (from, to) = (a.report.source_rate, s.source_rate);
            let heavy = HeavyPart::of(requested);
            match &mut self.tripped {
                Some((h, rates)) if *h == heavy => {
                    if !rates.contains(&from) {
                        rates.push(from);
                    }
                }
                _ => self.tripped = Some((heavy, vec![from])),
            }
            log::info!(
                "overload fallback made at {from} Hz: playback moved to {to} Hz, running the \
                 requested setting there ({from} Hz falls back from now on)"
            );
            self.ending = Some(0);
            self.end_refusals = 0;
            return Some(Step::RateLeft { from, to });
        }
        let a = self.active.as_mut()?;
        a.attempt.age += 1;
        let landed = s.chain_generation >= a.attempt.generation
            && s.varispeed.hold_ack >= a.attempt.hold_seq;
        // Its landing, again whenever the device or what it runs changed:
        // a fallback that no longer plays there is replaced.
        if s.device != 0 {
            let key = (s.device, a.level.apply(requested));
            if a.checked.as_ref() != Some(&key) {
                let lost = plays(&key.1) == Landing::None;
                a.checked = Some(key);
                if lost {
                    log::warn!(
                        "overload fallback ({}) no longer plays on the device",
                        action_name(a.report.action)
                    );
                    let level = a.level.clone();
                    let evidence = (a.trip, a.report.output_rate, a.report.source_rate);
                    return Some(self.advance(level, evidence, requested, plays));
                }
            }
        }
        let at = &mut a.attempt;
        if !at.ready {
            let failed = if s.error && at.probed(s) && (at.seen_ok || at.age >= SETTLE) {
                // A failed open of a device that answered a probe for this
                // attempt (an unplugged one, or one not probed again yet,
                // is waited for).
                Some("left the engine in error")
            } else if !s.error && s.switching && s.wanted && at.age >= CONFIRM_WAIT {
                // Playback is requested and the attempt has not run: stuck.
                Some("did not start playback in time")
            } else {
                None
            };
            if let Some(why) = failed {
                log::warn!(
                    "overload fallback step ({}) {why}; trying the next one",
                    action_name(a.report.action)
                );
                let level = a.level.clone();
                self.failed.push(level.clone());
                let evidence = (a.trip, a.report.output_rate, a.report.source_rate);
                return Some(self.advance(level, evidence, requested, plays));
            }
            if !landed && at.age == CONFIRM_WAIT {
                // Not running in time, nobody waiting on it: judge what
                // runs anyway (it is still announced once it runs).
                log::info!(
                    "overload fallback step not confirmed by the audio thread yet; judging \
                     what runs"
                );
                self.expect = self.expect.min(s.chain_generation);
                self.expect_hold = self.expect_hold.min(s.varispeed.hold_ack);
            }
        }
        if !s.error {
            at.seen_ok = true;
            // A same-rate fallback publishes its generation at the
            // serial switch. Its first stage timing arrives after fade-in.
            if landed
                && !s.switching
                && (!matches!(a.level, Level::SameRate { .. }) || s.stage_load.is_some())
            {
                at.ready = true;
                if !a.report.applied {
                    a.report.applied = true;
                    return Some(Step::Confirmed);
                }
            }
        }
        None
    }

    /// The step in effect at `from` failed or lost its landing: the next
    /// step to try on this device and policy (a lighter one first, else
    /// from the top of the ladder, each once), or the end of the fallback
    /// ([`Step::End`]) when none is left. With no fallback in effect (a
    /// first step refused), nothing left is [`Step::Exhausted`] instead:
    /// the request runs.
    fn advance(
        &mut self,
        from: Level,
        (trip, rate, source_rate): (Trip, u32, u32),
        requested: &EngineConfig,
        plays: &dyn Fn(&EngineConfig) -> Landing,
    ) -> Step {
        self.reset_window(SETTLE);
        let next = self
            .choose(
                Some(&from),
                true,
                (trip, rate, source_rate),
                requested,
                plays,
            )
            .or_else(|| self.choose(None, true, (trip, rate, source_rate), requested, plays));
        if let Some((level, landing)) = next {
            log::info!("overload fallback: trying {}", action_name(level.action()));
            return Step::Try(Transition {
                level,
                landing,
                trip,
                output_rate: rate,
                source_rate,
            });
        }
        log::warn!(
            "overload fallback: no other step plays on this device; running the requested \
             setting"
        );
        self.ending = Some(0);
        self.end_refusals = 0;
        Step::End
    }

    /// Whether the calm of `s` is the requested upsampler's own: no
    /// fallback, DSP on, upsampling, and the device at an upsampled rate.
    fn upsampler_runs(&self, s: &Sample, requested: &EngineConfig) -> bool {
        self.active.is_none()
            && !s.substituted
            && self.applied.as_ref() == Some(&run_key(requested))
            && requested.dsp_enabled
            && requested.chain.upsampler.target != RateTarget::Off
            && s.ratio != RateRatio::ONE
    }

    /// The engine refused the step `t`: the next one to try (see
    /// `advance`).
    pub fn rejected(
        &mut self,
        t: Transition,
        requested: &EngineConfig,
        plays: &dyn Fn(&EngineConfig) -> Landing,
    ) -> Step {
        self.failed.push(t.level.clone());
        if self.active.is_some() {
            return self.advance(
                t.level,
                (t.trip, t.output_rate, t.source_rate),
                requested,
                plays,
            );
        }
        self.next_step(
            Some(&t.level),
            true,
            t.trip,
            (t.output_rate, t.source_rate),
            requested,
            plays,
        )
    }
}

// For the paced measurement. At the end of the file so the production
// code's line numbers, and so the default binary, do not change.
#[cfg(feature = "classab-research")]
impl Supervisor {
    pub(crate) fn class_ab_calm_polls(&self) -> usize {
        self.class_ab_cap.calm_polls()
    }
}
