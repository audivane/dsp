//! Research hooks for the Class AB measurement tool
//! (`examples/classab_research.rs`, `docs/classab-research.md`). Built only
//! with the `classab-research` feature: the default build has none of this,
//! and playback never reads it.
//!
//! `classab-research` adds the admission arms, the stereo exchange length
//! and the timing entry points, and leaves the solver's code unchanged, so
//! timing measures playback's solver. `classab-research-solver` adds the
//! solver ablations and the per-sample trace ([`SOLVER_HOOKS`]).
//!
//! The tool sets one [`Settings`] per process before it builds a stage
//! ([`configure`]). The build part (solver-rate factor, floor check, build
//! threads, Miller scale) applies from then on, so it shapes the build. The
//! solver part applies only after [`activate`], normally after the stage is
//! built, so the rest point and build-time renders stay production's.
//! Until both happen every hook reads the production values.

use super::policy::SolverFamily;
use super::{CircuitStage, FeedbackWork, solver::work_cap::CAP_SAMPLES};
use crate::chain::workers::LanePool;
use crate::harmonics::Harmonics;
use audivane_protocol::ipc::ClassAbWorkCap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

#[cfg(feature = "classab-research-solver")]
pub use super::ss_feedback::{TRACE_COLUMNS, take_trace};

/// The solver ablations, the Miller scale, the unweighted budget and the
/// trace are built in (`classab-research-solver`).
pub const SOLVER_HOOKS: bool = cfg!(feature = "classab-research-solver");

/// Columns of a trace row ([`take_trace`]).
#[cfg(not(feature = "classab-research-solver"))]
pub const TRACE_COLUMNS: usize = 16;

/// No trace without the solver hooks.
#[cfg(not(feature = "classab-research-solver"))]
pub fn take_trace() -> Vec<[f64; TRACE_COLUMNS]> {
    Vec::new()
}

/// The nonlinear solve of the Class AB amp (Supplementary S7 ablations).
/// The variants other than [`Solver::Production`] remove parts of the
/// production solve, in the order the paper adds them back.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Solver {
    #[default]
    Production,
    /// Plain Newton from the last point, no junction limits.
    Plain,
    /// Newton with junction limits and a step clamp.
    Limited,
    /// The production solve without borrowing, release seed or substeps:
    /// the near-rail predictor alone.
    Predictor,
    /// The predictor with the release warm start.
    Release,
    /// The predictor, release warm start and substeps, without borrowing.
    Substeps,
    NoBorrow,
    NoRelease,
    NoSubsteps,
}

#[cfg(feature = "classab-research-solver")]
impl Solver {
    /// `Some(limited)` for the plain Newton variants.
    pub(crate) fn newton(self) -> Option<bool> {
        match self {
            Self::Plain => Some(false),
            Self::Limited => Some(true),
            _ => None,
        }
    }

    pub(crate) fn borrows(self) -> bool {
        !matches!(
            self,
            Self::NoBorrow | Self::Predictor | Self::Release | Self::Substeps
        )
    }

    pub(crate) fn releases(self) -> bool {
        !matches!(self, Self::NoRelease | Self::Predictor)
    }

    pub(crate) fn substeps(self) -> bool {
        !matches!(self, Self::NoSubsteps | Self::Predictor | Self::Release)
    }
}

/// Junction charge in the BJT model.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Charge {
    #[default]
    Full,
    NoDepletion,
    NoDiffusion,
    /// Neither depletion nor diffusion charge.
    Static,
}

#[cfg(feature = "classab-research-solver")]
impl Charge {
    pub(crate) fn depletion(self) -> bool {
        matches!(self, Self::Full | Self::NoDiffusion)
    }

    pub(crate) fn diffusion(self) -> bool {
        matches!(self, Self::Full | Self::NoDepletion)
    }
}

/// The settings of one research process.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Settings {
    /// Multiplies the Highest solver rate (the fine electrical grids:
    /// 2, 4 and 8 give 1.536, 3.072 and 6.144 MHz in the 48 kHz family).
    pub highest_factor: f64,
    /// Build below the circuit's solver-rate floor (diagnostic renders).
    pub any_solver_rate: bool,
    /// Threads for build-time simulations (`None`: the engine's choice).
    pub build_threads: Option<usize>,
    /// Scales the damped Miller companion's capacitance.
    pub miller_scale: f64,
    /// Per-sample evaluation ceiling in place of the amp's own sample cap.
    pub ceiling: Option<usize>,
    /// Commit accepted node voltages directly and reuse the last accepted
    /// output on a failure: no recovery or overload rendering (the fine
    /// electrical output path).
    pub accepted: bool,
    /// Record a per-sample trace ([`take_trace`]).
    pub trace: bool,
    /// Iterate each sample until the rails it solved against match the
    /// rails its own draw gives (mono, local supply only).
    pub sync_rails: bool,
    pub charge: Charge,
    /// False: ordinary companions on near-rail steps (no damping).
    pub damped_companions: bool,
    pub solver: Solver,
}

impl Settings {
    pub const PRODUCTION: Self = Self {
        highest_factor: 1.0,
        any_solver_rate: false,
        build_threads: None,
        miller_scale: 1.0,
        ceiling: None,
        accepted: false,
        trace: false,
        sync_rails: false,
        charge: Charge::Full,
        damped_companions: true,
        solver: Solver::Production,
    };
}

impl Settings {
    /// The solver part equals production's.
    pub fn solver_is_production(&self) -> bool {
        let p = Self::PRODUCTION;
        self.ceiling == p.ceiling
            && self.accepted == p.accepted
            && self.trace == p.trace
            && self.sync_rails == p.sync_rails
            && self.charge == p.charge
            && self.damped_companions == p.damped_companions
            && self.solver == p.solver
    }
}

impl Default for Settings {
    fn default() -> Self {
        Self::PRODUCTION
    }
}

static SETTINGS: OnceLock<Settings> = OnceLock::new();
static ACTIVE: AtomicBool = AtomicBool::new(false);

/// Set this process's settings, once, before building a stage.
pub fn configure(settings: Settings) -> Result<(), String> {
    if !(settings.highest_factor.is_finite() && settings.highest_factor > 0.0) {
        return Err("the Highest factor must be positive".into());
    }
    if !(settings.miller_scale.is_finite() && settings.miller_scale > 0.0) {
        return Err("the Miller scale must be positive".into());
    }
    if settings.ceiling == Some(0) {
        return Err("the evaluation ceiling must be at least 1".into());
    }
    if !SOLVER_HOOKS && (!settings.solver_is_production() || settings.miller_scale != 1.0) {
        return Err("solver ablations, the trace and the Miller scale need the \
                    classab-research-solver feature"
            .into());
    }
    SETTINGS
        .set(settings)
        .map_err(|_| "research settings are already set".to_string())
}

/// Apply the solver settings from now on. With production solver
/// settings nothing changes.
pub fn activate() {
    if !build().solver_is_production() {
        ACTIVE.store(true, Ordering::Relaxed);
    }
}

/// The build settings ([`configure`]).
pub(crate) fn build() -> &'static Settings {
    SETTINGS.get().unwrap_or(&Settings::PRODUCTION)
}

/// The solver settings: production's until [`activate`].
#[cfg(feature = "classab-research-solver")]
#[inline]
pub(crate) fn solver() -> &'static Settings {
    if ACTIVE.load(Ordering::Relaxed) {
        build()
    } else {
        &Settings::PRODUCTION
    }
}

/// The Class AB work admission of every lane.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Cap {
    /// The playback default (the larger cap).
    #[default]
    Extended,
    /// The base cap (span share 6, sustained 3.75, bucket 2,560).
    Base,
    /// The base cap's three limits times a factor (1.5: Extended).
    BaseTimes(f64),
}

/// Lifts on top of the cap. Each one removes a gate the playback path has.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Budget {
    #[default]
    Production,
    /// No span gate and no sustained bucket ("gate lift").
    GateLift,
    /// No cross-sample budget at all: the credit, the work cap and the
    /// overload allowance are lifted; the per-step allowance and recovery
    /// output stay ("budget lift").
    BudgetLift,
    /// The span gate alone lifted.
    SpanOff,
    /// The sustained bucket alone lifted.
    BucketOff,
    /// Near-rail solves charged like ordinary ones.
    Unweighted,
    /// A span share of 5 per sample.
    Tighter,
}

/// One arm's admission settings, applied to a built stage
/// ([`apply_admission`]).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Admission {
    pub cap: Cap,
    pub budget: Budget,
    /// Lift the credit gate (the lane's cross-sample evaluation credit).
    pub credit_off: bool,
    /// Lift the overload allowance.
    pub overload_off: bool,
}

/// Per-lane counters since the build.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LaneCounts {
    pub iters: u64,
    pub skipped: u64,
    /// Failed solves, including held outputs.
    pub failed: u64,
    pub clipped: u64,
    pub denials: u64,
    /// Work units charged to the cap (evaluations, near-rail ones weighted).
    pub work: u64,
}

/// What the stereo Class AB worker did in the last callback.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WorkerOutcome {
    #[default]
    Normal,
    /// Some or all of the right lane ran on the callback thread.
    Inline,
    /// The worker stalled and was abandoned.
    TimedOut,
}

fn each_circuit(stage: &mut Harmonics, f: &mut impl FnMut(&mut CircuitStage)) {
    stage.for_each_circuit_mut(f);
}

/// Apply an arm's admission to every circuit of a built stage. The cap
/// applies at every solver rate (playback selects it only at the floor).
pub fn apply_admission(stage: &mut Harmonics, admission: Admission) -> Result<(), String> {
    if admission.budget == Budget::Unweighted && !SOLVER_HOOKS {
        return Err("the unweighted budget needs the classab-research-solver feature".into());
    }
    each_circuit(stage, &mut |circuit| {
        let feedback_cap = circuit.policy.caps.feedback();
        for ch in &mut circuit.chans {
            let lane = &mut ch.solver;
            if feedback_cap {
                match admission.cap {
                    Cap::Extended => lane.work_cap.set_feedback_level(ClassAbWorkCap::Extended),
                    Cap::Base => lane.work_cap.set_feedback_level(ClassAbWorkCap::Reduced),
                    Cap::BaseTimes(factor) => lane.work_cap.research_scale(factor),
                }
            }
            if admission.credit_off {
                lane.refill = 1e9;
                lane.reserve = 1e18;
                lane.credit = lane.reserve;
            }
            if admission.overload_off {
                lane.overload_refill = 0.0;
            }
            match admission.budget {
                Budget::Production => {}
                Budget::GateLift => ch.lift_work_cap(),
                Budget::BudgetLift => ch.unlimited(),
                Budget::SpanOff => ch.solver.work_cap.research_span(u32::MAX),
                Budget::BucketOff => ch.solver.work_cap.research_bucket_off(),
                #[cfg(feature = "classab-research-solver")]
                Budget::Unweighted => ch.solver.work_cap.research_set_unweighted(),
                #[cfg(not(feature = "classab-research-solver"))]
                Budget::Unweighted => {}
                Budget::Tighter => ch.solver.work_cap.research_span(5 * CAP_SAMPLES as u32),
            }
        }
    });
    Ok(())
}

/// Set the stereo Class AB exchange length, in solver samples: 1, 2, 4, 8
/// or 16 (playback). Other chassis keep their coupling. Call on a stage
/// that has not processed yet.
pub fn set_exchange(stage: &mut Harmonics, samples: usize) -> Result<(), String> {
    if !matches!(samples, 1 | 2 | 4 | 8 | 16) {
        return Err(format!("exchange length {samples}: use 1, 2, 4, 8 or 16"));
    }
    each_circuit(stage, &mut |circuit| {
        if circuit.policy.family == SolverFamily::Nodal
            && let Some(state) = circuit.chassis.as_deref_mut()
        {
            state.set_exchange(samples);
        }
    });
    Ok(())
}

/// Start a worker pool for the stereo Class AB right lane.
pub fn spawn_worker() -> std::io::Result<Arc<LanePool>> {
    let pool = LanePool::spawn(1, |_| ())?;
    if !pool.wait_started(Duration::from_secs(1)) {
        return Err(std::io::Error::other("the worker did not start"));
    }
    Ok(pool)
}

/// Attach the worker to a stage for callbacks of `frames`.
pub fn attach_worker(stage: &mut Harmonics, pool: &Arc<LanePool>, frames: usize) {
    stage.attach_feedback_workers(pool, frames);
}

/// Stall the worker's next job (worker robustness runs).
pub fn stall_worker(pool: &LanePool, delay: Duration) {
    pool.stall_next(0, delay);
}

/// The layers in place, timed: (whole circuit, Class AB lanes). The Class
/// AB time is zero where no stereo Class AB chassis runs at the floor.
pub fn process_timed(stage: &mut Harmonics, chans: &mut [&mut [f64]]) -> (Duration, Duration) {
    let time = stage.process_layers_timed(chans, true);
    (time.total, time.class_ab)
}

pub fn take_worker_outcome(stage: &mut Harmonics) -> WorkerOutcome {
    match stage.take_feedback_work() {
        FeedbackWork::Normal => WorkerOutcome::Normal,
        FeedbackWork::InlineFallback => WorkerOutcome::Inline,
        FeedbackWork::TimedOut => WorkerOutcome::TimedOut,
    }
}

/// The last circuit's per-lane counters.
pub fn lane_counts(stage: &Harmonics) -> Vec<LaneCounts> {
    let Some(circuit) = stage.last_circuit() else {
        return Vec::new();
    };
    circuit
        .chans
        .iter()
        .map(|ch| {
            let lane = &ch.solver;
            let stats = lane.amp.stats();
            let held = match &lane.amp {
                super::Amp::SsFeedback(_) => stats.held,
                _ => 0,
            };
            LaneCounts {
                iters: stats.iters,
                skipped: lane.skipped,
                failed: lane.failed + held,
                clipped: stats.clipped,
                denials: lane.work_cap.denials,
                work: lane.work_cap.total,
            }
        })
        .collect()
}

/// The last circuit's rails (positive and negative magnitudes) on the
/// first lane, where it has a supply.
pub fn rails(stage: &Harmonics) -> Option<[f64; 2]> {
    stage
        .last_circuit()?
        .chans
        .first()?
        .solver
        .amp
        .rail_voltage()
}
