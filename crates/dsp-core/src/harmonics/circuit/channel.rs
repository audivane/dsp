use super::custom::play::{HoldState, Latch, Played};
use super::resample::Resampler;
use super::solver::recovery::Recovery;
use super::solver::work_cap::{self, WorkCap};
use super::source::{
    FEEDBACK_HARD_DRIVE, FEEDBACK_OVERLOAD_ATTACK_S, FEEDBACK_SOURCE_FRAMES, OverloadDrive,
    SourceDrive, limit_source, observe_overload,
};
use super::{
    ATTEMPTS, Amp, BUDGET, Built, Calibration, FEEDBACK_EVAL_S, FEEDBACK_OVERLOAD_SHARE, HUM_TABLE,
    RESERVE_S, Snapshot, ss_feedback,
};
use std::sync::Arc;

/// One channel's running circuit.
#[derive(Clone, Debug)]
pub(super) struct Channel {
    pub(super) solver: SolverLane,
    pub(super) rs: Resampler,
    pub(super) source_drive: Option<Box<SourceDrive>>,
    stage_drive_envelope: f64,
    /// The follow's gain, delayed by the latency (ring).
    pub(super) ring: Vec<f64>,
    pub(super) ring_pos: usize,
    /// Upstream device latency when the volume precedes a digital input layer.
    pub(super) input_gain: Vec<f64>,
    pub(super) input_gain_pos: usize,
    /// Position in the hum table ([`super::Hum`]).
    pub(super) hum_pos: f64,
}

#[derive(Clone, Debug)]
pub(super) struct SolverLane {
    pub(super) amp: Amp,
    rest: Arc<Snapshot>,
    pub(super) recovery: Option<Recovery>,
    pub(super) rendered: f64,
    rest_output: f64,
    fade_len: usize,
    pub(super) credit: f64,
    pub(super) refill: f64,
    pub(super) reserve: f64,
    /// The hard cap over recent solver samples ([`work_cap`]).
    pub(super) work_cap: WorkCap,
    pub(super) overload_credit: f64,
    pub(super) overload_drive: OverloadDrive,
    pub(super) overload_refill: f64,
    pub(super) overload_limited: bool,
    pub(super) failed: u64,
    pub(super) skipped: u64,
    pub(super) resets: u64,
}

/// Running totals a circuit stage publishes for the app, shared by every
/// circuit of one chain (`super::CircuitStage::share_counts`). Written with
/// relaxed atomics on the audio thread after each block.
#[derive(Debug, Default)]
pub struct CircuitCounts {
    custom: std::sync::OnceLock<(std::sync::Weak<Latch>, std::sync::Arc<HoldState>)>,
    multiple: std::sync::atomic::AtomicBool,
    clipped: std::sync::atomic::AtomicU64,
    fallback: std::sync::atomic::AtomicU64,
    cap_denials: std::sync::atomic::AtomicU64,
    /// The chain renders unheard (A/B's unselected side, a CPU probe):
    /// its custom circuits stay out of status.
    quiet: std::sync::atomic::AtomicBool,
}

impl CircuitCounts {
    pub(super) fn register_custom(&self, latch: &std::sync::Arc<Latch>) {
        let first = self
            .custom
            .get_or_init(|| (std::sync::Arc::downgrade(latch), latch.state.clone()));
        if first.0.as_ptr() != std::sync::Arc::as_ptr(latch) {
            self.multiple
                .store(true, std::sync::atomic::Ordering::Release);
        }
    }

    fn unique_custom(&self) -> Option<&HoldState> {
        if !self.heard() || self.multiple.load(std::sync::atomic::Ordering::Acquire) {
            return None;
        }
        self.custom
            .get()
            .filter(|(l, _)| l.strong_count() > 0)
            .map(|(_, state)| state.as_ref())
    }

    pub(crate) fn custom_hold_token(&self) -> u64 {
        self.unique_custom().map_or(0, HoldState::hold_token)
    }

    pub(crate) fn custom_overload_held(&self) -> bool {
        self.custom
            .get()
            .is_some_and(|(l, state)| l.strong_count() > 0 && state.overloaded())
    }

    pub(crate) fn hold_custom_overload(&self, token: u64) -> bool {
        self.unique_custom().is_some_and(|l| l.hold_overload(token))
    }

    /// Whether the chain these counts belong to is heard. Real-time safe.
    pub fn set_heard(&self, heard: bool) {
        self.quiet
            .store(!heard, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn heard(&self) -> bool {
        !self.quiet.load(std::sync::atomic::Ordering::Relaxed)
    }

    pub fn totals(&self) -> CircuitTotals {
        use std::sync::atomic::Ordering::Relaxed;
        CircuitTotals {
            clipped: self.clipped.load(Relaxed),
            fallback: self.fallback.load(Relaxed),
            cap_denials: self.cap_denials.load(Relaxed),
        }
    }

    pub(super) fn add(&self, delta: CircuitTotals) {
        use std::sync::atomic::Ordering::Relaxed;
        if delta.clipped > 0 {
            self.clipped.fetch_add(delta.clipped, Relaxed);
        }
        if delta.cap_denials > 0 {
            self.cap_denials.fetch_add(delta.cap_denials, Relaxed);
        }
        if delta.fallback > 0 {
            self.fallback.fetch_add(delta.fallback, Relaxed);
        }
    }
}

/// Solver samples a chain's circuits rendered at the clip
/// ([`SolveStats::clipped`]) and without a converged solve
/// ([`SolveStats::failed`] plus [`SolveStats::skipped`]): the bounded
/// overload estimate near a rail, else the held sample or a short fade.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CircuitTotals {
    pub clipped: u64,
    pub fallback: u64,
    pub cap_denials: u64,
}

impl CircuitTotals {
    pub(super) fn of(stats: SolveStats) -> Self {
        Self {
            clipped: stats.clipped,
            fallback: stats.failed + stats.skipped,
            cap_denials: stats.cap_denials,
        }
    }

    /// The counts since `before`; a reset that cleared the solver's own
    /// counts starts them again from zero.
    pub fn since(self, before: Self) -> Self {
        let step = |now: u64, then: u64| now.checked_sub(then).unwrap_or(now);
        Self {
            clipped: step(self.clipped, before.clipped),
            fallback: step(self.fallback, before.fallback),
            cap_denials: step(self.cap_denials, before.cap_denials),
        }
    }
}

/// How a stage's solves went since its build, every channel.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SolveStats {
    /// Samples solved at the full step, by two and by four substeps, and
    /// steps over two to four samples (after skipped ones).
    pub full: u64,
    pub halves: u64,
    pub quarters: u64,
    pub supers: u64,
    /// Samples whose output was held: no attempt converged, or skipped
    /// with the budget spent.
    pub failed: u64,
    pub skipped: u64,
    pub cap_denials: u64,
    /// Entries into signal recovery, excluding explicit stage resets.
    pub resets: u64,
    /// Newton iterations in all, and the most one sample took.
    pub iters: u64,
    pub max_iter: usize,
    /// Solver samples at the clip (`super::se_triode::Stats::clipped`).
    pub clipped: u64,
}

impl Channel {
    pub(super) fn render_channel(
        &mut self,
        built: &Built,
        calibration: Calibration,
        gain: &mut Option<(f64, f64, f64)>,
        data: &mut [f64],
    ) {
        let frame_time = built.output_rate.recip();
        for (frame, sample) in data.iter_mut().enumerate() {
            let (gin, gout) = self.next_gain(gain);
            let input = *sample * calibration.input;
            if self.source_drive.is_some() {
                let drive = self.feedback_drive(frame, input * gin, frame_time);
                self.solver.set_overload_drive(drive);
            }
            *sample = self.out(built, input, gin, gout) * calibration.output;
        }
    }

    pub(super) fn copy_line_history(&mut self, other: &Self) -> bool {
        if self.ring.len() != other.ring.len()
            || self.input_gain.len() != other.input_gain.len()
            || !self.solver.inherit_line(&other.solver)
        {
            return false;
        }
        self.rs.copy_from(&other.rs);
        self.ring.copy_from_slice(&other.ring);
        self.ring_pos = other.ring_pos;
        self.input_gain.copy_from_slice(&other.input_gain);
        self.input_gain_pos = other.input_gain_pos;
        self.hum_pos = other.hum_pos;
        true
    }

    pub(super) fn new(b: &Built) -> Self {
        let mut amp = b.amp.clone();
        amp.restore(&b.rest);
        if let Amp::SsFeedback(feedback) = &mut amp {
            feedback.set_playback_rate(b.output_rate, b.circuit_rate);
        }
        amp.require_full_residual(false);
        amp.clear_stats();
        let rs = b.rest_rs.clone();
        let lat = rs.latency_frames();
        let reserve = BUDGET * RESERVE_S * b.circuit_rate;
        let rest_output = amp.held();
        Self {
            solver: SolverLane {
                amp,
                rest: Arc::clone(&b.rest),
                recovery: None,
                rendered: rest_output,
                rest_output,
                fade_len: Recovery::fade_len(b.circuit_rate),
                credit: reserve,
                refill: BUDGET,
                reserve,
                work_cap: if matches!(&b.amp, Amp::SsFeedback(_)) {
                    WorkCap::feedback()
                } else {
                    WorkCap::new()
                },
                overload_credit: 0.0,
                overload_drive: OverloadDrive::None,
                overload_refill: FEEDBACK_OVERLOAD_SHARE / (FEEDBACK_EVAL_S * b.circuit_rate),
                overload_limited: false,
                failed: 0,
                skipped: 0,
                resets: 0,
            },
            rs,
            source_drive: matches!(&b.amp, Amp::SsFeedback(_)).then(|| {
                Box::new(SourceDrive {
                    envelope: 0.0,
                    frames: 0,
                    qualified: [0; FEEDBACK_SOURCE_FRAMES / 64],
                })
            }),
            stage_drive_envelope: 0.0,
            ring: vec![1.0; lat + 1],
            ring_pos: 0,
            input_gain: Vec::new(),
            input_gain_pos: 0,
            hum_pos: b.rest_hum_pos,
        }
    }

    /// One output-rate sample through the resampling and the circuit.
    #[inline]
    pub(super) fn tick(&mut self, x: f64) -> f64 {
        let Self { solver, rs, .. } = self;
        rs.tick(x, |u| solver.sample(u))
    }

    #[inline]
    pub(super) fn next_gain(&mut self, control: &mut Option<(f64, f64, f64)>) -> (f64, f64) {
        let Some((gain, target, coef)) = control else {
            return (1.0, 1.0);
        };
        *gain += (*target - *gain) * *coef;
        let input = if let Some(delayed) = self.input_gain.get_mut(self.input_gain_pos) {
            let old = std::mem::replace(delayed, *gain);
            self.input_gain_pos = (self.input_gain_pos + 1) % self.input_gain.len();
            old
        } else {
            *gain
        };
        self.ring_pos = (self.ring_pos + 1) % self.ring.len();
        let output = std::mem::replace(&mut self.ring[self.ring_pos], input);
        (input, output)
    }

    /// No work cap ([`work_cap`]): build-time renders that measure the
    /// path, not playback.
    pub(super) fn lift_work_cap(&mut self) {
        self.solver.work_cap.unlimited();
    }

    /// No budget (build-time simulations that are not playback's).
    pub(super) fn unlimited(&mut self) {
        self.solver.refill = 1e9;
        self.solver.reserve = 1e18;
        self.solver.credit = self.solver.reserve;
        self.solver.work_cap.unlimited();
        self.solver.overload_refill = 0.0;
    }

    /// One output sample of the stage: `x` driven by `gin`, the output's
    /// signal (the output less the circuit's own hum) divided by `gout`,
    /// the hum kept at its level, then clamped to the bound (module docs).
    /// Every non-finite input or output is 0. Real-time safe.
    #[inline]
    pub(super) fn out(&mut self, b: &Built, x: f64, gin: f64, gout: f64) -> f64 {
        let x = if x.is_finite() { x } else { 0.0 };
        let y = self.tick(limit_source(x * gin, b.source_scale));
        self.finish_sample(b, y, gout)
    }

    #[inline]
    pub(super) fn finish_sample(&mut self, b: &Built, y: f64, gout: f64) -> f64 {
        let y = match &b.hum {
            Some(h) => {
                let hum = h.at(self.hum_pos);
                self.hum_pos += h.step;
                if self.hum_pos >= HUM_TABLE as f64 {
                    self.hum_pos -= HUM_TABLE as f64;
                }
                (y - hum) / gout + hum
            }
            None => y / gout,
        };
        if y.is_finite() {
            y.clamp(-b.bound, b.bound)
        } else {
            0.0
        }
    }

    /// Back to the built rest, the follow's delay line at the drive gain
    /// `g` it runs at now.
    pub(super) fn reset_to(&mut self, b: &Built, g: f64) {
        self.solver.reset();
        if let Some(source) = &mut self.source_drive {
            source.envelope = 0.0;
            source.frames = 0;
        }
        self.stage_drive_envelope = 0.0;
        self.rs.copy_from(&b.rest_rs);
        self.ring.fill(g);
        self.hum_pos = b.rest_hum_pos;
    }

    #[inline]
    pub(super) fn feedback_drive(
        &mut self,
        frame: usize,
        input: f64,
        frame_time: f64,
    ) -> OverloadDrive {
        let stage = observe_overload(input, frame_time, &mut self.stage_drive_envelope);
        if input.is_finite() && input.abs() >= FEEDBACK_HARD_DRIVE {
            // Actual hard drive at the circuit jack is sufficient evidence
            // to budget its work before reconstruction reaches the rails.
            // Seed the same envelope so adjacent troughs retain the limit.
            self.stage_drive_envelope = self
                .stage_drive_envelope
                .max(2.0 * FEEDBACK_OVERLOAD_ATTACK_S);
            return OverloadDrive::Hard;
        }
        // A series preamp can blunt sustained source peaks before the power stage.
        if self
            .source_drive
            .as_ref()
            .is_some_and(|s| s.qualified_at(frame))
        {
            OverloadDrive::Source
        } else if stage {
            OverloadDrive::Stage
        } else {
            OverloadDrive::None
        }
    }
}

/// A class AB solve's units for the cap ([`work_cap`]): its evaluations,
/// and [`work_cap::FEEDBACK_CLIP_UNITS`] more when it took the near-rail
/// steps.
#[inline]
pub(super) fn work_units(used: usize, damped: bool) -> usize {
    used + if damped {
        work_cap::FEEDBACK_CLIP_UNITS
    } else {
        0
    }
}

impl SolverLane {
    #[inline]
    pub(super) fn set_overload_drive(&mut self, drive: OverloadDrive) {
        self.overload_drive = drive;
        if drive == OverloadDrive::None {
            self.overload_limited = false;
            self.overload_credit = 0.0;
        }
    }

    #[inline]
    fn sample(&mut self, input: f64) -> f64 {
        self.sample_at_rail(input, None)
    }

    /// A feedback lane borrows only evaluations its own callback saved.
    #[inline]
    pub(super) fn begin_callback(&mut self) {
        if let Amp::SsFeedback(amp) = &mut self.amp {
            amp.begin_callback();
        }
    }

    #[inline]
    pub(super) fn sample_at_rail(&mut self, input: f64, rail: Option<[f64; 2]>) -> f64 {
        // A custom deck has its own caps, fault policy and latch
        // ([`super::custom::play`]): the stock credit, work cap and
        // recovery do not apply.
        if let Amp::Custom(amp) = &mut self.amp {
            let (y, played) = amp.sample(input);
            match played {
                Played::Failed => self.failed += 1,
                Played::Skipped => self.skipped += 1,
                Played::Fault => self.resets += 1,
                Played::Solved | Played::Muted => {}
            }
            return y;
        }
        self.credit = (self.credit + self.refill).min(self.reserve);
        if let Amp::SsFeedback(amp) = &mut self.amp {
            let limited = self.overload_refill != 0.0
                && self.overload_drive != OverloadDrive::None
                && (self.overload_limited || self.overload_drive.starts_limit(amp, input, rail));
            self.overload_limited = limited;
            let cap = amp.lane_cap();
            let mut work_limit = usize::MAX;
            if limited {
                // Refill in solver samples, including through zero crossings.
                // One ordinary attempt is the most that can carry into a
                // callback. Admit whole attempts and enforce the ceiling
                // even if a rail transition or normal retry asks for more.
                self.overload_credit =
                    (self.overload_credit + self.overload_refill).min(ss_feedback::ITER as f64);
                work_limit = cap;
            } else {
                self.overload_credit = 0.0;
            }
            if (limited && self.overload_credit < work_limit as f64)
                || (self.credit <= 0.0 && !amp.normal_retry_due())
                || !self.work_cap.admit_feedback()
            {
                self.skipped += 1;
                self.work_cap.record(0);
                return amp.skipped(input, rail);
            }
            let (y, used, damped) = amp.tick_normalized(input, rail, cap, work_limit);
            if limited {
                self.overload_credit -= used as f64;
            }
            self.credit = amp.spend_credit(self.credit, used);
            #[cfg(feature = "classab-research-solver")]
            let damped = damped && !self.work_cap.research_unweighted();
            self.work_cap.record(work_units(used, damped));
            return y.unwrap_or_else(|| amp.held());
        }

        let y = if self.credit <= 0.0 || !self.work_cap.admits() {
            self.skipped += 1;
            self.work_cap.record(0);
            self.begin_recovery();
            if rail.is_none() {
                self.amp.skipped_local_supply();
            }
            None
        } else {
            let drive = self
                .recovery
                .as_mut()
                .map_or(input, |r| r.drive(input, self.fade_len));
            let cap = self.amp.iter_cap();
            let (y, used) = self.amp.step_with_rail(drive, 1, cap, ATTEMPTS * cap, rail);
            self.credit -= used as f64;
            self.work_cap.record(used);
            if y.is_none() {
                self.failed += 1;
                self.begin_recovery();
            }
            y
        };
        if self.recovery.is_none() {
            self.rendered = y.unwrap_or(self.rendered);
        } else {
            let clean = y.map(|v| v - self.rest_output);
            let output = Recovery::render(&mut self.recovery, clean, self.fade_len);
            self.rendered = output + self.rest_output;
            if self.recovery.is_none() {
                self.amp.require_full_residual(false);
            }
        }
        self.rendered
    }

    fn begin_recovery(&mut self) {
        self.amp.recover_signal(&self.rest);
        self.resets += u64::from(self.recovery.is_none());
        self.set_recovery(Some(Recovery::begin(
            self.recovery,
            self.rendered - self.rest_output,
            self.fade_len,
        )));
    }

    pub(super) fn set_recovery(&mut self, recovery: Option<Recovery>) {
        if self.recovery.is_some() != recovery.is_some() {
            self.amp.require_full_residual(recovery.is_some());
        }
        self.recovery = recovery;
    }

    /// Back to the state a fresh build starts from ([`Channel::new`]).
    fn reset(&mut self) {
        self.amp.restore(&self.rest);
        self.set_recovery(None);
        self.amp.require_full_residual(false);
        self.rendered = self.rest_output;
        self.credit = self.reserve;
        self.work_cap.clear();
        self.overload_credit = 0.0;
        self.overload_limited = false;
        self.overload_drive = OverloadDrive::None;
    }
}

impl SolverLane {
    fn inherit_line(&mut self, old: &Self) -> bool {
        match (&mut self.amp, &old.amp) {
            (Amp::LineStage(a), Amp::LineStage(b)) => a.inherit_state(b),
            // The same revision, no live swap in progress: the player
            // carries its own recovery, credit and output, and a rebuild
            // keeps a latched lane latched for the same reason.
            (Amp::Custom(a), Amp::Custom(b)) => {
                if !a.inherit_from(b) {
                    return false;
                }
                self.failed = old.failed;
                self.skipped = old.skipped;
                self.resets = old.resets;
                return true;
            }
            _ => return false,
        }
        self.set_recovery(old.recovery);
        self.rendered = old.rendered;
        self.credit = old.credit;
        self.work_cap.clone_from(&old.work_cap);
        true
    }
}
