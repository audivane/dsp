//! The fallback state machine: its state, the request that drives it and
//! the fallback in effect.

use crate::api::VarispeedHold;
use audivane_protocol::ipc::{EngineConfig, OverloadReport};
use audivane_protocol::{RateRatio, UpsamplerConfig};
use std::collections::VecDeque;

use super::ladder::{HeavyPart, Level, RunKey, ends, reopens, run_key};
use super::sample::{SETTLE, Sample};
use super::step::{Transition, Trip};

mod choose;
mod commit;
mod observe;

/// One try at running the step in effect, begun when the engine accepted
/// a config for it (the step's commit, or an edit of the device, formats
/// or rate policy it survives) or when another device turned up behind
/// the same name. Its readiness, its timeout and its confirmation are its
/// own.
#[derive(Clone, Copy, Debug)]
struct Attempt {
    /// Generation its chain must reach.
    generation: u64,
    /// The varispeed hold's sequence the audio thread must acknowledge
    /// (a varispeed step's; 0 for the chain's steps).
    hold_seq: u64,
    /// The driver's probe count when it began.
    probes: u64,
    /// Samples since it began.
    age: usize,
    /// The engine was seen out of `Error` during it.
    seen_ok: bool,
    /// It ran: its chain landed, the engine neither switching nor in error.
    ready: bool,
}

impl Attempt {
    fn new(generation: u64, probes: u64) -> Self {
        Self {
            generation,
            hold_seq: 0,
            probes,
            age: 0,
            seen_ok: false,
            ready: false,
        }
    }

    /// A probe answered since it began, and the device is known: an open
    /// that fails now is this attempt's (not an unplugged device, nor
    /// capabilities left from an earlier probe).
    fn probed(&self, s: &Sample) -> bool {
        s.device != 0 && s.probes > self.probes
    }
}

/// The step in effect.
#[derive(Debug)]
struct Active {
    /// The request it was made for (updated by later edits it survives).
    from: EngineConfig,
    level: Level,
    report: OverloadReport,
    /// The overload it was made for (the next step after it fails says
    /// the same).
    trip: Trip,
    attempt: Attempt,
    /// What its landing was last checked on: (device, the config the step
    /// runs). Checked again when either changes.
    checked: Option<(u64, EngineConfig)>,
}

impl Active {
    /// A new attempt: the confirmation is the new attempt's.
    fn retry(&mut self, generation: u64, probes: u64) {
        self.attempt = Attempt::new(generation, probes);
        self.report.applied = false;
        self.checked = None;
    }
}

/// One sample in the judged window.
#[derive(Clone, Copy, Debug)]
struct Slot {
    load: f64,
    failed: u64,
    periods: u64,
    stage_load: Option<crate::api::StageLoad>,
}

/// The fallback state machine.
#[derive(Debug, Default)]
pub struct Supervisor {
    active: Option<Active>,
    /// The last requested upsampler setting that ran fine.
    last_good: Option<HeavyPart>,
    /// Steps that failed for the current request.
    failed: Vec<Level>,
    window: VecDeque<Slot>,
    last: Option<Sample>,
    settle: usize,
    calm: usize,
    /// What the calm count was counted on: (chain generation, output
    /// rate, ratio).
    calm_key: Option<(u64, u32, RateRatio)>,
    /// A `SIGXCPU` demotion not judged yet.
    latched: bool,
    /// What the engine was last told to run, and the generation of that
    /// apply: nothing is judged before the chain reaches it.
    applied: Option<RunKey>,
    expect: u64,
    /// The varispeed hold's sequence the audio thread must have applied
    /// before what runs is judged (the hold the engine was last given).
    expect_hold: u64,
    episodes: u64,
    exhausted_logged: bool,
    /// The last device seen ([`Sample::device`], not 0).
    device: Option<u64>,
    /// [`super::step::Step::End`] is pending: asked every sample until
    /// [`Supervisor::end`], every [`SETTLE`] samples after a refusal.
    ending: Option<usize>,
    /// Refusals of the pending end in a row.
    end_refusals: u32,
    /// The source rates where the request (its heavy part) overloaded and
    /// a chain fallback ran: the per-rate plan treats them as over budget.
    tripped: Option<(HeavyPart, Vec<u32>)>,
    /// A circuit at its solver floor overloaded: reported, nothing changed.
    /// Kept while the Harmonics config and playback landing stay.
    floor_notice: Option<FloorNotice>,
    class_ab_cap: super::class_ab::CapGovernor,
}

#[derive(Debug)]
struct FloorNotice {
    custom_warning: bool,
    landing: super::class_ab::CapLanding,
    harmonics: Option<audivane_protocol::HarmonicsConfig>,
    report: OverloadReport,
}

impl FloorNotice {
    fn matches(&self, requested: &EngineConfig, landing: super::class_ab::CapLanding) -> bool {
        self.landing == landing && self.harmonics == requested.chain.harmonics
    }
}

impl Supervisor {
    /// The config the engine runs for the request `requested`: the request
    /// itself, or its fallback when the request leaves the fallback's part
    /// alone. Changes nothing: [`Self::commit_request`] does, once the
    /// engine accepted it.
    pub fn plan(&self, requested: &EngineConfig) -> EngineConfig {
        match &self.active {
            Some(a) if !ends(&a.level, &a.from, requested) => a.level.apply(requested),
            _ => requested.clone(),
        }
    }

    /// The engine accepted [`Self::plan`] of `requested`, as `generation`
    /// ([`crate::api::Engine::applied_generation`]). Ends the fallback when
    /// the request changed what it replaced; returns whether it did.
    pub fn commit_request(&mut self, requested: &EngineConfig, generation: u64) -> bool {
        if self.last.is_some_and(|s| s.custom_hold_token != 0) {
            self.window.clear();
            self.clear_custom_warning();
        }
        let ended = self
            .active
            .as_ref()
            .is_some_and(|a| ends(&a.level, &a.from, requested));
        if ended {
            self.active = None;
            self.ending = None;
            self.exhausted_logged = false;
        }
        let probes = self.probes();
        if let Some(a) = &mut self.active {
            if reopens(&a.from, requested) {
                // The engine reopens the step on another device, format
                // or rate policy: a new attempt, and every step may play
                // (or fail) there anew.
                a.retry(generation, probes);
                self.failed.clear();
                self.ending = None;
            }
            a.from = requested.clone();
        }
        let running = self.plan(requested);
        let running = run_key(&running);
        if self.applied.as_ref() != Some(&running) {
            // A new chain to judge: the steps that failed for the old
            // request may play now, and a signal of the old chain is not
            // this one's.
            if self.applied.as_ref().map(|k| &k.0) != Some(&HeavyPart::of(requested)) {
                self.failed.clear();
            } else if self.applied.as_ref().is_some_and(|k| k.2 != running.2) {
                self.failed.retain(|l| !matches!(l, Level::SameRate { .. }));
            }
            self.applied = Some(running);
            self.expect = generation;
            self.latched = false;
            self.reset_window(SETTLE / 2);
        }
        ended
    }

    /// The engine started with the request `cfg` (no fallback yet), as
    /// `generation` ([`crate::api::Engine::applied_generation`]): judged
    /// like an accepted edit, so the startup config is settled, judged, and
    /// counts as running fine once the checks of [`Self::observe`] see its
    /// upsampler really run calm.
    pub fn seed(&mut self, cfg: &EngineConfig, generation: u64) {
        self.commit_request(cfg, generation);
    }

    /// The engine accepted the request `requested` after [`super::step::Step::End`], as
    /// `generation`: the fallback is over.
    pub fn end(&mut self, requested: &EngineConfig, generation: u64) {
        self.active = None;
        self.ending = None;
        self.exhausted_logged = false;
        self.commit_request(requested, generation);
    }

    /// The engine refused the request after [`super::step::Step::End`]: the fallback
    /// stays, the end stays pending and is asked again after `SETTLE`.
    /// Returns whether this is the first refusal in a row (to log).
    pub fn end_refused(&mut self) -> bool {
        if self.ending.is_none() {
            return false;
        }
        self.ending = Some(SETTLE);
        self.end_refusals += 1;
        self.end_refusals == 1
    }

    /// The probe count of the last sample.
    fn probes(&self) -> u64 {
        self.last.as_ref().map_or(0, |s| s.probes)
    }

    /// The config the engine runs at the step `t` for `requested`.
    pub fn config_for(&self, t: &Transition, requested: &EngineConfig) -> EngineConfig {
        t.level.apply(requested)
    }

    /// What the fallback in effect holds varispeed to.
    pub fn varispeed_hold(&self) -> VarispeedHold {
        self.active
            .as_ref()
            .map_or(VarispeedHold::None, |a| a.level.hold())
    }

    /// The generation the chain in effect runs as: a varispeed step's
    /// attempt, which applies no config ([`Transition::varispeed_hold`]).
    pub fn expected_generation(&self) -> u64 {
        self.expect
    }

    /// The engine was given the hold in effect as `seq`
    /// ([`crate::api::Engine::set_varispeed_hold`]): nothing is judged, and
    /// no demotion counts, before the audio thread applies it.
    pub fn note_hold_seq(&mut self, seq: u64) {
        self.expect_hold = self.expect_hold.max(seq);
    }

    /// A new varispeed request arrived (via `set_varispeed`): clear failed
    /// varispeed steps and, when a varispeed fallback step is in effect,
    /// end it at once so the request is judged afresh. Chain fallback steps
    /// stay in effect (and keep the stage off).
    pub fn end_varispeed_fallback(&mut self) -> bool {
        self.failed.retain(|l| !l.is_varispeed());
        if self.active.as_ref().is_some_and(|a| a.level.is_varispeed()) {
            self.active = None;
            self.ending = None;
            self.exhausted_logged = false;
            self.latched = false;
            self.reset_window(SETTLE / 2);
            return true;
        }
        false
    }

    /// [`Self::commit`] for a varispeed step, whose hold the engine took as
    /// `hold_seq`: the step lands once the audio thread acknowledges it
    /// ([`crate::api::VarispeedRequest::hold_ack`]; for a retirement, once
    /// the stage is gone).
    pub fn commit_varispeed(
        &mut self,
        t: Transition,
        requested: &EngineConfig,
        generation: u64,
        hold_seq: u64,
    ) -> (String, OverloadReport) {
        let out = self.commit(t, requested, generation);
        if let Some(a) = &mut self.active {
            a.attempt.hold_seq = hold_seq;
        }
        self.note_hold_seq(hold_seq);
        out
    }

    /// The fallback in effect, for `Status`.
    pub fn report(&self) -> Option<&OverloadReport> {
        self.active.as_ref().map(|a| &a.report)
    }

    /// A circuit at its solver floor seen as the hot stage
    /// (`Status.circuit_floor`), apart from any fallback step in effect.
    #[cfg(test)]
    pub fn floor_report(&self) -> Option<&OverloadReport> {
        self.floor_notice.as_ref().map(|n| &n.report)
    }

    /// A runtime notice applies only to the chain that produced its timing.
    pub(crate) fn floor_report_at(
        &self,
        requested: &EngineConfig,
        landing: super::class_ab::CapLanding,
    ) -> Option<&OverloadReport> {
        self.floor_notice
            .as_ref()
            .filter(|n| n.matches(requested, landing))
            .map(|n| &n.report)
    }

    /// Drop a circuit floor notice whose Harmonics config or landing changed.
    pub(crate) fn clear_stale_floor_notice(
        &mut self,
        requested: &EngineConfig,
        landing: super::class_ab::CapLanding,
    ) -> bool {
        let stale = self
            .floor_notice
            .as_ref()
            .is_some_and(|n| !n.matches(requested, landing));
        if stale {
            self.floor_notice = None;
        }
        stale
    }

    /// Report same-rate steps as applied only while their DSP route is running.
    pub fn report_at(
        &self,
        playing_dsp: bool,
        source_rate: u32,
        output_rate: u32,
        chain_generation: u64,
    ) -> Option<OverloadReport> {
        let mut report = self.report()?.clone();
        if let Some(active) = &self.active
            && matches!(active.level, Level::SameRate { .. })
        {
            report.applied &= playing_dsp
                && report.source_rate == source_rate
                && report.output_rate == output_rate
                && chain_generation >= active.attempt.generation;
        }
        Some(report)
    }

    /// The source rates where `requested` (its upsampler, output and A/B)
    /// overloaded in this run and a fallback ran ([`super::step::Step::RateLeft`]): the
    /// per-rate plan falls back there.
    pub fn tripped_rates(&self, requested: &EngineConfig) -> &[u32] {
        match &self.tripped {
            Some((h, rates)) if *h == HeavyPart::of(requested) => rates,
            _ => &[],
        }
    }

    /// The last requested upsampler setting that ran without overload.
    pub fn last_good_upsampler(&self) -> Option<&UpsamplerConfig> {
        self.last_good.as_ref().map(|g| &g.upsampler)
    }

    fn clear_custom_warning(&mut self) {
        if self.floor_notice.as_ref().is_some_and(|n| n.custom_warning) {
            self.floor_notice = None;
        }
    }

    fn reset_window(&mut self, settle: usize) {
        self.clear_custom_warning();
        self.window.clear();
        self.settle = settle;
        self.calm = 0;
    }
}
