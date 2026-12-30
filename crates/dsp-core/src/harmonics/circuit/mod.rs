//! The harmonics stage as a runtime circuit.
//!
//! With the circuit active it runs instead of the layers and the output
//! stage's filter: the circuit models the whole amp, its output
//! transformer and its load (the stage's selected load,
//! [`crate::harmonics::output_stage::Load`], fitted into the circuit as a one-port:
//! `load`). The machinery here is shared by every circuit: the nodal DK
//! solver (`solver::dk`), the device models (`devices`), the load port, the
//! resampling around the circuit's own rate (`resample`), the drive
//! follow, the bound and clamp, the cache of settled circuits and the
//! readouts ([`readout`]). Circuit families include `se_triode`,
//! `pp_triode`, `pp_pentode`, `mosfet`, and `line_stage`.
//! A tube line stage can also share an input jack with a Class A MOSFET
//! in one nodal solve.
//!
//! # Rate and latency
//!
//! The standard solver runs near 176.4 or 192 kHz
//! (`resample::circuit_rate`). Higher solver tiers retain the output
//! rate and require an integer ratio for conversion. Both sides of a
//! non-unity conversion add `N - 1` high-rate samples of delay in total,
//! reported by [`CircuitStage::latency_frames`]. Each stage resolves its
//! rate, floor, work-cap modes, chassis coupling and worker eligibility
//! once, at build ([`policy`]).
//!
//! # Bounded work and the floor
//!
//! Every circuit has a bounded device-evaluation budget per sample. A
//! failed full step can retry with shorter substeps using the remaining
//! budget. The lane also limits sustained work with a credit that refills
//! every circuit sample, independent of the playback block size, and any
//! span of solver samples with a hard cap that holds at any drive
//! ([`solver::work_cap`]), so a playback callback's work stays bounded.
//!
//! On failure or depleted credit, the lane clears signal and load
//! histories, preserves the supply, and fades the last output down.
//! The drive ramps back in and the output fades up after stable solves.
//! The rail and mains phase continue over missed samples.
//!
//! The input guard is exact up to +12 dBFS and soft to +18 dBFS in the
//! power amp calibrations. Line stages scale it to the first grid's
//! operating point. Non-finite input samples are replaced by 0.
//!
//! **Peak bound.** There is no closed form. The stage's bound is probed at
//! build: the circuit at rest takes full-scale squares from 20 Hz to 5 kHz,
//! steps, sines from 20 Hz to 20 kHz and full-scale noise through the whole
//! path (resampling, makeup and hum included), at the reference drive and
//! at the follow's top and bottom; the largest output times
//! [`BOUND_MARGIN`] is the bound, and every output sample is clamped to it.
//! So the floor holds for any input and setting: the output never exceeds
//! the bound, whatever the solver does. A circuit that works linearly at
//! full scale is probed at the loudest input the source limit passes too
//! (`Amp::probe_top`: a line stage's 0 dBFS is far below its clipping, so
//! a full-scale probe alone would clamp it inside normal use).
//!
//! # Drive follow
//!
//! With the drive following the volume the circuit sees the level a real
//! amp would at that volume: its input is the music times the volume's
//! offset from the reference (`g`), and the part of its output the music
//! makes is divided by `g` again (the engine's master volume stays after
//! the stage and applies it), so a louder setting drives the circuit harder
//! into its own clipping. The circuit's own hum (a rectified supply's
//! ripple at the output) is not the music's: it stays at its own level
//! (`Hum`: the output at rest over one mains period, taken out before the
//! division and put back after), so a quiet drive does not raise it into
//! the clamp. The offset reaches the volume's range above the reference
//! (no cap: the amp clips by itself) and down to [`FOLLOW_FLOOR_DB`] below
//! it (quieter is linear). The divisor is `g` delayed by the stage's
//! latency, so a ramp never changes the gain. A volume position after the
//! stage holds `g = 1`.

mod admission;
mod calibration;
pub mod channel;
mod chassis;
mod connected_pair;
mod construction;
#[cfg(feature = "offline-coupled-load")]
pub mod coupled;
pub mod custom;
pub use construction::clear_cache;
pub(crate) mod devices;
pub(in crate::harmonics) use admission::Admission;
pub(crate) use admission::FeedbackWork;
pub(crate) mod line_stage;
mod line_worker;
pub(crate) mod load;
pub(crate) mod mosfet;
mod mosfet_supply;
pub mod policy;
pub(crate) mod pp_pentode;
pub(crate) mod pp_triode;
pub mod readout;
pub(crate) mod resample;
#[cfg(feature = "classab-research")]
#[doc(hidden)]
pub mod research;
mod se_rectified_supply;
pub(crate) mod se_triode;
mod shared_supply;
pub mod solver;
pub mod source;
mod ss_feedback;
#[cfg(test)]
mod tests;

use self::calibration::Calibration;
use self::channel::{Channel, CircuitCounts, CircuitTotals, SolveStats};
pub(crate) use self::construction::Built;
use self::construction::{built_rectified_set, built_wired};
use self::policy::CircuitPolicy;
use self::source::SourceScale;
use crate::harmonics::HarmonicsAnalysisConfig;
use crate::math::db::{db_to_lin, lin_to_db};
use audivane_protocol::circuit::{
    LineLoad, LineStageCircuit, OutputCoupling, SeInputNetwork, SeTriodeCircuit, SupplyKind,
};
use audivane_protocol::output_stage::DEFAULT_LOAD;
use audivane_protocol::{CircuitModel, CircuitSolverRate, LoadRef};
use std::sync::Arc;
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
use std::sync::Mutex;

/// Solver adapter for a wired circuit amplifier (standalone or line-coupled).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct HarmonicsCircuit {
    /// Internal solver tier. The rate follows the output rate family.
    pub solver_rate: CircuitSolverRate,
    /// Optional regulated tube line stage physically connected to a
    /// regulated SET amp or a regulated MOSFET follower with a DC servo.
    pub line_input: Option<LineStageCircuit>,
    /// Physical input parts for a line stage attached to a regulated SET.
    /// Absent uses the input network's defaults.
    pub input_network: Option<Box<SeInputNetwork>>,
    /// The circuit.
    pub model: CircuitModel,
}

fn khz(hz: f64) -> String {
    format!("{} kHz", hz / 1000.0)
}

impl HarmonicsCircuit {
    pub fn validate(&self) -> Result<(), String> {
        if let Some(input) = &self.input_network {
            if self.line_input.is_none() || !matches!(self.model, CircuitModel::SeTriode(_)) {
                return Err(
                    "input_network requires a line stage attached to an SE triode amp".into(),
                );
            }
            input.validate()?;
        }
        if let Some(line) = &self.line_input {
            line.validate().map_err(|e| format!("line_input.{e}"))?;
            if line.supply.kind != SupplyKind::Regulated
                || line.follower.is_some()
                || !matches!(line.load, LineLoad::Resistor { .. })
            {
                return Err(
                    "line_input requires a regulated tube voltage stage with a resistor reference"
                        .into(),
                );
            }
            match &self.model {
                CircuitModel::MosfetFollower(m)
                    if m.supply.regulated && m.output_coupling == OutputCoupling::Servo => {}
                CircuitModel::SeTriode(m) if m.supply.kind == SupplyKind::Regulated => {}
                _ => {
                    return Err(
                        "line_input requires a regulated SE triode amp or a regulated Class A follower with a DC servo"
                            .into(),
                    );
                }
            }
        }
        self.model.validate().map_err(|e| format!("model.{e}"))
    }
}

/// Sustained device-evaluation credit per circuit sample. This includes
/// one evaluation for the accepted residual and four for corrections.
pub const BUDGET: f64 = 5.0;
/// The reserve a channel may draw on above [`BUDGET`]: this much circuit
/// time at the budget, s.
pub const RESERVE_S: f64 = 0.002;
/// Estimated cost of a class AB evaluation near the rails, measured on the
/// reference server. Allow 40% of a core per lane for evaluations, leaving
/// room for resampling, the upstream stage and worker overhead. Stereo gets
/// the same allowance whether it runs inline or split.
const FEEDBACK_EVAL_S: f64 = 1.8e-6;
const FEEDBACK_OVERLOAD_SHARE: f64 = 0.4;

/// Iteration caps one sample may use in all: the full step, two and four
/// substeps.
pub const ATTEMPTS: usize = 3;

/// Probed bound times this is the clamp.
pub const BOUND_MARGIN: f64 = 1.25;
/// Lowest drive offset the follow takes the circuit to, dB.
pub const FOLLOW_FLOOR_DB: f64 = -40.0;
/// One-pole time constant of the follow's gain ramp, s.
const FOLLOW_RAMP_S: f64 = 0.01;

/// A circuit of any kind, settled.
#[derive(Clone, Debug)]
pub(crate) enum Amp {
    ConnectedPair(Box<connected_pair::Amp>),
    SeTriode(Box<se_triode::Amp>),
    PpTriode(Box<pp_triode::Amp>),
    PpPentode(Box<pp_pentode::Amp>),
    SsFeedback(ss_feedback::FeedbackAmp),
    Mosfet(Box<mosfet::Amp>),
    LineStage(Box<line_stage::Amp>),
    /// A file-defined deck ([`custom::play`]).
    Custom(Box<custom::play::Player>),
}

#[derive(Clone, Debug)]
pub(crate) enum Snapshot {
    ConnectedPair(Box<connected_pair::Snapshot>),
    SeTriode(Box<se_triode::Snapshot>),
    PpTriode(Box<pp_triode::Snapshot>),
    PpPentode(Box<pp_pentode::Snapshot>),
    SsFeedback(Box<ss_feedback::Snapshot>),
    Mosfet(Box<mosfet::Snapshot>),
    LineStage(Box<line_stage::Snapshot>),
    /// A custom deck restores to its own settled rest.
    Custom,
}

impl Amp {
    #[inline]
    pub(crate) fn tick(
        &mut self,
        x: f64,
        lag: usize,
        cap: usize,
        limit: usize,
    ) -> (Option<f64>, usize) {
        match self {
            Amp::ConnectedPair(a) => a.tick(x, lag, cap, limit),
            Amp::SeTriode(a) => a.tick(x, lag, cap, limit),
            Amp::PpTriode(a) => a.tick(x, lag, cap, limit),
            Amp::PpPentode(a) => a.tick(x, lag, cap, limit),
            Amp::SsFeedback(a) => {
                let (out, used, _) = a.tick_normalized(x, None, cap.min(limit), usize::MAX);
                (out, used)
            }
            Amp::Mosfet(a) => a.tick(x, lag, cap, limit),
            Amp::LineStage(a) => a.tick(x, lag, cap, limit),
            Amp::Custom(a) => {
                let (y, _) = a.sample(x);
                (Some(y), 0)
            }
        }
    }

    /// Newton iterations per attempt (measured per circuit).
    #[inline]
    pub(crate) fn iter_cap(&self) -> usize {
        match self {
            Amp::ConnectedPair(a) => a.iter_cap(),
            Amp::SeTriode(_) => se_triode::ITER,
            Amp::PpTriode(_) => pp_triode::ITER,
            Amp::PpPentode(_) => pp_pentode::ITER,
            Amp::SsFeedback(_) => ss_feedback::ITER,
            Amp::Mosfet(_) => mosfet::ITER,
            Amp::LineStage(_) => line_stage::ITER,
            Amp::Custom(_) => custom::TICK_EVALS,
        }
    }

    /// How the solves went since [`Self::clear_stats`].
    pub(crate) fn stats(&self) -> se_triode::Stats {
        match self {
            Amp::ConnectedPair(a) => a.stats,
            Amp::SeTriode(a) => a.stats,
            Amp::PpTriode(a) => a.stats,
            Amp::PpPentode(a) => a.stats,
            Amp::SsFeedback(a) => a.stats(),
            Amp::Mosfet(a) => a.stats,
            Amp::LineStage(a) => a.stats,
            Amp::Custom(a) => a.stats,
        }
    }

    pub(crate) fn clear_stats(&mut self) {
        match self {
            Amp::ConnectedPair(a) => a.stats = Default::default(),
            Amp::SeTriode(a) => a.stats = Default::default(),
            Amp::PpTriode(a) => a.stats = Default::default(),
            Amp::PpPentode(a) => a.stats = Default::default(),
            Amp::SsFeedback(a) => a.set_stats(Default::default()),
            Amp::Mosfet(a) => a.stats = Default::default(),
            Amp::LineStage(a) => a.stats = Default::default(),
            Amp::Custom(a) => {
                a.stats = Default::default();
                a.clear_drive_stats();
            }
        }
    }

    #[inline]
    pub(crate) fn held(&self) -> f64 {
        match self {
            Amp::ConnectedPair(a) => a.y,
            Amp::SeTriode(a) => a.y,
            Amp::PpTriode(a) => a.y,
            Amp::PpPentode(a) => a.y,
            Amp::SsFeedback(a) => a.held(),
            Amp::Mosfet(a) => a.y,
            Amp::LineStage(a) => a.y,
            Amp::Custom(a) => a.held(),
        }
    }

    pub(crate) fn snapshot(&self) -> Snapshot {
        match self {
            Amp::ConnectedPair(a) => Snapshot::ConnectedPair(Box::new(a.snapshot())),
            Amp::SeTriode(a) => Snapshot::SeTriode(Box::new(a.snapshot())),
            Amp::PpTriode(a) => Snapshot::PpTriode(Box::new(a.snapshot())),
            Amp::PpPentode(a) => Snapshot::PpPentode(Box::new(a.snapshot())),
            Amp::SsFeedback(a) => Snapshot::SsFeedback(Box::new(a.snapshot())),
            Amp::Mosfet(a) => Snapshot::Mosfet(Box::new(a.snapshot())),
            Amp::LineStage(a) => Snapshot::LineStage(Box::new(a.snapshot())),
            Amp::Custom(_) => Snapshot::Custom,
        }
    }

    pub(crate) fn restore(&mut self, s: &Snapshot) {
        match (self, s) {
            (Amp::ConnectedPair(a), Snapshot::ConnectedPair(s)) => a.restore(s),
            (Amp::SeTriode(a), Snapshot::SeTriode(s)) => a.restore(s),
            (Amp::PpTriode(a), Snapshot::PpTriode(s)) => a.restore(s),
            (Amp::PpPentode(a), Snapshot::PpPentode(s)) => a.restore(s),
            (Amp::SsFeedback(a), Snapshot::SsFeedback(s)) => a.restore(s),
            (Amp::Mosfet(a), Snapshot::Mosfet(s)) => a.restore(s),
            (Amp::LineStage(a), Snapshot::LineStage(s)) => a.restore(s),
            // A stream reset (stop, idle, resume) keeps a latch: only the
            // reset call or a rebuild clears it.
            (Amp::Custom(a), Snapshot::Custom) => a.restart_stream(),
            _ => {}
        }
    }

    // Only the primary DK solver carries currents during ordinary playback.
    // The substep and elapsed-step solvers retain full residual checks.
    fn require_full_residual(&mut self, required: bool) {
        match self {
            Self::ConnectedPair(amp) => amp.require_full_residual(required),
            Self::SeTriode(amp) => amp.require_full_residual(required),
            Self::PpTriode(amp) => amp.require_full_residual(required),
            Self::PpPentode(amp) => amp.require_full_residual(required),
            Self::Mosfet(amp) => amp.require_full_residual(required),
            Self::LineStage(amp) => amp.require_full_residual(required),
            // Every custom trial checks its full residual.
            Self::SsFeedback(_) | Self::Custom(_) => {}
        }
    }

    fn recover_signal(&mut self, rest: &Snapshot) {
        match (self, rest) {
            (Self::ConnectedPair(amp), Snapshot::ConnectedPair(rest)) => amp.restore(rest),
            (Self::SeTriode(amp), Snapshot::SeTriode(rest)) => amp.recover_signal(rest),
            (Self::PpTriode(amp), Snapshot::PpTriode(rest)) => amp.recover_signal(rest),
            (Self::PpPentode(amp), Snapshot::PpPentode(rest)) => amp.recover_signal(rest),
            (Self::Mosfet(amp), Snapshot::Mosfet(rest)) => amp.recover_signal(rest),
            (Self::LineStage(amp), Snapshot::LineStage(rest)) => amp.recover_signal(rest),
            _ => {}
        }
    }
}

/// Entries of a [`Hum`] table over one mains period.
const HUM_TABLE: usize = 4096;

/// The circuit's own hum at the output rate (module docs, "Drive
/// follow"): the stage's output at rest over one mains period, as a
/// function of the output samples since rest (the circuit's mains runs in
/// the music's time, skipped samples included, so the two stay locked).
#[derive(Debug)]
pub(crate) struct Hum {
    /// [`HUM_TABLE`] + 1 entries (the last repeats the first).
    table: Vec<f64>,
    /// Table entries per output sample.
    step: f64,
}

impl Hum {
    /// The hum at table position `pos` (in `0..HUM_TABLE`).
    #[inline]
    fn at(&self, pos: f64) -> f64 {
        let i = (pos as usize).min(HUM_TABLE - 1);
        let f = pos - i as f64;
        self.table[i] + f * (self.table[i + 1] - self.table[i])
    }
}

/// The selected load for a layer-analysis config (or default when absent).
pub fn load_ref(config: &HarmonicsAnalysisConfig) -> LoadRef {
    match &config.output_stage {
        Some(os) => os.load_ref(),
        None => LoadRef::Archetype {
            id: DEFAULT_LOAD.into(),
        },
    }
}

/// Whether the circuit's drive follows the volume, and its gain range
/// `(lo, hi)` (linear), the gain the config is built at.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct FollowPlan {
    pub lo: f64,
    pub hi: f64,
    pub start: f64,
    pub reference_db: f64,
}

/// The drive gains a stage on `plan` runs at, `(lowest, highest)`.
pub(crate) fn gain_range(plan: Option<FollowPlan>) -> (f64, f64) {
    plan.map_or((1.0, 1.0), |p| (p.lo, p.hi))
}

pub(crate) fn follow_plan(config: &HarmonicsAnalysisConfig) -> Option<FollowPlan> {
    let f = config.drive_follows_volume?;
    let follows = if let Some((driver, _)) = config.active_rectified_set() {
        config.volume_position.is_none_or(|p| p.follows(driver))
    } else {
        config.volume_position.is_none_or(|p| p.follows(0))
    };
    if !follows {
        return None;
    }
    let lo_db =
        (audivane_protocol::ipc::VOLUME_MIN_DB - f.reference_db).clamp(FOLLOW_FLOOR_DB, 0.0);
    let hi_db = (audivane_protocol::ipc::VOLUME_MAX_DB - f.reference_db).max(0.0);
    let start = f
        .volume_db
        .filter(|v| v.is_finite())
        .map_or(0.0, |v| f.offset_db(v))
        .clamp(lo_db, hi_db);
    Some(FollowPlan {
        lo: db_to_lin(lo_db),
        hi: db_to_lin(hi_db),
        start: db_to_lin(start),
        reference_db: f.reference_db,
    })
}

/// Threads for build-time and readout simulations: the `AUDIVANE_CPUS`
/// budget when it is set, otherwise half the machine (the rest stays with
/// playback), at least 1, at most 16. Only scheduling depends on it: jobs
/// are independent and results come back in order.
pub(crate) fn sim_threads() -> usize {
    #[cfg(feature = "classab-research")]
    if let Some(n) = research::build().build_threads {
        return n.max(1);
    }
    static THREADS: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *THREADS.get_or_init(|| {
        std::env::var("AUDIVANE_CPUS")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .filter(|&n| n > 0)
            .unwrap_or_else(|| std::thread::available_parallelism().map_or(2, |n| n.get() / 2))
            .clamp(1, 16)
    })
}

/// Run `jobs` on [`sim_threads`] threads, results in order.
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
pub(crate) fn par_map<T: Send, F: Fn(usize) -> T + Sync>(n: usize, f: F) -> Vec<T> {
    let next = std::sync::atomic::AtomicUsize::new(0);
    let slots: Vec<Mutex<Option<T>>> = (0..n).map(|_| Mutex::new(None)).collect();
    std::thread::scope(|s| {
        for _ in 0..sim_threads().min(n.max(1)) {
            s.spawn(|| {
                loop {
                    let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    if i >= n {
                        break;
                    }
                    let r = f(i);
                    *slots[i].lock().unwrap_or_else(|e| e.into_inner()) = Some(r);
                }
            });
        }
    });
    slots
        .into_iter()
        .map(|s| {
            s.into_inner()
                .unwrap_or_else(|e| e.into_inner())
                .expect("every job ran")
        })
        .collect()
}

/// [`par_map`] in the browser build, which has no threads: every job on the
/// caller's thread in index order. The jobs are independent, so the results
/// are those of the threaded version.
#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
pub(crate) fn par_map<T: Send, F: Fn(usize) -> T + Sync>(n: usize, f: F) -> Vec<T> {
    (0..n).map(f).collect()
}

/// The follow's running state (module docs, "Drive follow").
#[derive(Clone, Debug)]
struct Follow {
    plan: FollowPlan,
    target: f64,
    g: f64,
    coef: f64,
}

#[derive(Clone, Debug)]
struct RectifiedIdentity {
    model: SeTriodeCircuit,
    load: LoadRef,
    rate: f64,
}

impl RectifiedIdentity {
    fn can_inherit(&self, old: &Self) -> bool {
        // Supply and drive edits keep the same physical audio-path state
        // variables. Keep the new supply's component coefficients.
        self.rate == old.rate
            && self.load == old.load
            && SeTriodeCircuit {
                supply: old.model.supply,
                drive_v: old.model.drive_v,
                ..self.model
            } == old.model
    }
}

/// The harmonics stage's circuit at the output rate, every channel.
#[derive(Clone, Debug)]
pub struct CircuitStage {
    built: Arc<Built>,
    chans: Vec<Channel>,
    follow: Option<Follow>,
    bound: f64,
    latency: usize,
    calibration: Calibration,
    rectified_layers: Option<RectifiedIdentity>,
    shared_rail_channels: usize,
    feedback_worker: chassis::Worker,
    /// The stereo chassis lanes' coupling ([`chassis`]).
    chassis: Option<Box<chassis::Scheduler>>,
    policy: CircuitPolicy,
    line_worker: line_worker::Worker,
    /// The chain's shared totals, and this stage's own counts already in
    /// them.
    counts: Arc<CircuitCounts>,
    reported: CircuitTotals,
}

impl CircuitStage {
    pub(crate) fn new_wired(
        circuit: &HarmonicsCircuit,
        load: &LoadRef,
        downstream_input: Option<&LoadRef>,
        follow: Option<audivane_protocol::DriveFollow>,
        rate: f64,
        channels: usize,
        chassis_channels: usize,
    ) -> Result<Self, String> {
        Self::new_wired_at(
            circuit,
            load,
            downstream_input,
            follow,
            rate,
            (channels, chassis_channels),
            false,
        )
    }

    /// The jack volts between a connected pair's stages on the first
    /// channel (`None`: not a connected pair).
    #[cfg(test)]
    pub(crate) fn connected_jack_volts(&self) -> Option<f64> {
        match &self.chans.first()?.solver.amp {
            Amp::ConnectedPair(amp) => Some(amp.voltages()[0]),
            _ => None,
        }
    }

    /// [`Self::new_wired`] for a connected line stage (`circuit.line_input`)
    /// whose output is its jack into the amp, loaded as playback loads it:
    /// the readout of a trace that ends at the line stage.
    pub(crate) fn new_line_jack(
        circuit: &HarmonicsCircuit,
        load: &LoadRef,
        downstream_input: Option<&LoadRef>,
        rate: f64,
        channels: usize,
        chassis_channels: usize,
    ) -> Result<Self, String> {
        Self::new_wired_at(
            circuit,
            load,
            downstream_input,
            None,
            rate,
            (channels, chassis_channels),
            true,
        )
    }

    fn new_wired_at(
        circuit: &HarmonicsCircuit,
        load: &LoadRef,
        downstream_input: Option<&LoadRef>,
        follow: Option<audivane_protocol::DriveFollow>,
        rate: f64,
        (channels, chassis_channels): (usize, usize),
        jack_tap: bool,
    ) -> Result<Self, String> {
        let analyzer = HarmonicsAnalysisConfig {
            enabled: true,
            dc_block: true,
            system: None,
            layers: Vec::new(),
            output_stage: None,
            volume_position: None,
            drive_follows_volume: follow,
        };
        let plan = follow_plan(&analyzer);
        let gains = gain_range(plan);
        let shared = policy::shares_supply(&circuit.model, chassis_channels);
        if shared && channels > 2 {
            return Err("a shared circuit supply supports at most two playback channels".into());
        }
        let policy = CircuitPolicy::resolve(circuit, chassis_channels, rate);
        let built = built_wired(
            circuit,
            &policy,
            load,
            downstream_input,
            rate,
            gains,
            shared.then_some(chassis_channels),
            jack_tap,
        )?;
        let policy = policy?;
        let mut stage = Self::from_built(built, plan, rate, channels, policy, None);
        stage.shared_rail_channels = if shared { chassis_channels } else { 1 };
        stage.new_chassis();
        stage.calibrate_jacks(Some(1.0), Some(1.0));
        Ok(stage)
    }

    /// A stage playing the custom `deck` at `tier` into `load` (the next
    /// device's input or the terminal load) for output rate `rate`: the
    /// policy's solver rate (Standard or higher), the kept admission
    /// verdict there (admitted now on a miss), the deck's ceiling as the
    /// bound and one latch shared by the lanes ([`custom::play`]). Input
    /// and output are calibrated in volts at the jacks, as
    /// [`Self::new_wired`].
    pub(crate) fn new_custom(
        device: &str,
        deck: &custom::Deck,
        tier: CircuitSolverRate,
        load: &LoadRef,
        rate: f64,
        channels: usize,
        cancel: Option<&std::sync::atomic::AtomicBool>,
    ) -> Result<Self, String> {
        let policy = CircuitPolicy::custom(tier, rate)?;
        let terminal = custom::terminal_load(load)?;
        let ready = custom::play::verdict_until(deck, &terminal, policy.solver_hz, cancel)?;
        Self::from_ready(device, deck, &ready, policy, load, rate, channels)
    }

    /// [`Self::new_custom`] from a ready deck at `policy`'s rate.
    pub(crate) fn from_ready(
        device: &str,
        deck: &custom::Deck,
        ready: &custom::play::Ready,
        policy: CircuitPolicy,
        load: &LoadRef,
        rate: f64,
        channels: usize,
    ) -> Result<Self, String> {
        let built = construction::built_custom(deck, ready, load, rate, policy.rate())?;
        let terminal = custom::terminal_load(load)?;
        let mut stage = Self::from_built(built, None, rate, channels, policy, None);
        // Live edits reach the stage through its latch ([`custom::play::live`]),
        // checked against what it plays and the bound it was planned with.
        let latch = custom::play::Latch::playing(
            device,
            channels,
            deck,
            terminal,
            policy.solver_hz,
            stage.built.bound,
        );
        for (i, channel) in stage.chans.iter_mut().enumerate() {
            if let Amp::Custom(player) = &mut channel.solver.amp {
                player.share_latch(&latch, i);
            }
        }
        stage.calibrate_jacks(Some(1.0), Some(1.0));
        Ok(stage)
    }

    /// Tests: the live revision the line worker's job plays.
    #[cfg(test)]
    pub(crate) fn line_job_custom_revision(&mut self) -> Option<u64> {
        self.line_worker.job_custom_revision()
    }

    /// Tests: the live revision each lane plays.
    #[cfg(test)]
    pub(crate) fn custom_revisions(&self) -> Vec<u64> {
        self.chans
            .iter()
            .filter_map(|c| match &c.solver.amp {
                Amp::Custom(p) => Some(p.revision()),
                _ => None,
            })
            .collect()
    }

    /// At a block boundary: each custom lane retires a finished live swap
    /// and takes the latest revision posted once its own swap is done (the
    /// lanes of a stereo stage take a post in the same block: it lands on
    /// both mailboxes before either boundary sees it, or one block apart);
    /// a finished swap's line worker copy replaces the job's player
    /// ([`custom::play::live`]). Real-time safe.
    fn poll_custom_live(&mut self) {
        for (i, channel) in self.chans.iter_mut().enumerate() {
            let Amp::Custom(player) = &mut channel.solver.amp else {
                continue;
            };
            player.poll_live();
            if player.spare_waiting().is_some() {
                // The right channel of a stereo stage hands its copy to the
                // line worker's job; any other lane has no job.
                let handed = i == 1 && self.line_worker.adopt_custom_spare(player);
                if handed || !self.line_worker.attached() || i != 1 {
                    player.spare_handled();
                }
            }
        }
    }

    pub(crate) fn new_rectified_layers(
        config: &HarmonicsAnalysisConfig,
        model: &SeTriodeCircuit,
        rate: f64,
        channels: usize,
    ) -> Result<Self, String> {
        let plan = follow_plan(config);
        let load = load_ref(config);
        let b = built_rectified_set(model, &load, rate, gain_range(plan))?;
        let identity = RectifiedIdentity {
            model: *model,
            load,
            rate,
        };
        let policy = CircuitPolicy::rectified_layers(rate);
        Ok(Self::from_built(
            b,
            plan,
            rate,
            channels,
            policy,
            Some(identity),
        ))
    }

    fn from_built(
        b: Arc<Built>,
        plan: Option<FollowPlan>,
        rate: f64,
        channels: usize,
        policy: CircuitPolicy,
        rectified_layers: Option<RectifiedIdentity>,
    ) -> Self {
        let chans: Vec<Channel> = (0..channels).map(|_| Channel::new(&b)).collect();
        let latency = chans.first().map_or(0, |c| c.rs.latency_frames());
        let follow = plan.map(|p| Follow {
            plan: p,
            target: p.start,
            g: p.start,
            coef: 1.0 - (-1.0 / (FOLLOW_RAMP_S * rate)).exp(),
        });
        let mut s = Self {
            bound: b.bound,
            built: b,
            chans,
            follow,
            latency,
            calibration: Calibration::default(),
            rectified_layers,
            shared_rail_channels: 1,
            feedback_worker: Default::default(),
            chassis: None,
            policy,
            line_worker: Default::default(),
            counts: Default::default(),
            reported: CircuitTotals::default(),
        };
        if let Some(f) = &s.follow {
            let g = f.g;
            for c in &mut s.chans {
                c.ring.fill(g);
            }
        }
        s
    }

    pub(crate) fn is_rectified_set(&self) -> bool {
        self.rectified_layers.is_some()
            || matches!(&self.built.amp, Amp::SeTriode(amp) if amp.supply_voltage().is_some())
    }

    pub(crate) fn inherit_rectified_state(&mut self, old: &Self) {
        let identities = self
            .rectified_layers
            .as_ref()
            .zip(old.rectified_layers.as_ref());
        let same_calibration = Arc::ptr_eq(&self.built, &old.built);
        let compatible_chassis = self.rectified_layers.is_none()
            && old.rectified_layers.is_none()
            && same_calibration
            && self.calibration == old.calibration
            && self.follow.as_ref().map(|f| f.plan) == old.follow.as_ref().map(|f| f.plan)
            && self.chans.len() == old.chans.len();
        if !compatible_chassis && !identities.is_some_and(|(new, old)| new.can_inherit(old)) {
            return;
        }
        if let (Some(next), Some(previous)) = (&mut self.follow, &old.follow) {
            next.g = previous.g.clamp(next.plan.lo, next.plan.hi);
        }
        for (next, previous) in self.chans.iter_mut().zip(&old.chans) {
            if let (Amp::SeTriode(new), Amp::SeTriode(old)) =
                (&mut next.solver.amp, &previous.solver.amp)
            {
                let shift = (old.mains_phase() - new.mains_phase()) / std::f64::consts::TAU;
                new.inherit_shared_rail(old);
                next.hum_pos = if same_calibration {
                    previous.hum_pos
                } else {
                    (next.hum_pos + shift * HUM_TABLE as f64).rem_euclid(HUM_TABLE as f64)
                };
            }
            next.rs.copy_from(&previous.rs);
            next.solver.set_recovery(previous.solver.recovery);
            next.solver.rendered = previous.solver.rendered;
            next.solver.credit = previous.solver.credit;
            next.solver
                .work_cap
                .inherit_history(&previous.solver.work_cap);
            if compatible_chassis
                || self
                    .follow
                    .as_ref()
                    .zip(old.follow.as_ref())
                    .is_some_and(|(next, old)| next.g == old.g)
            {
                next.ring.copy_from_slice(&previous.ring);
                next.ring_pos = previous.ring_pos;
                if next.input_gain.len() == previous.input_gain.len() {
                    next.input_gain.copy_from_slice(&previous.input_gain);
                    next.input_gain_pos = previous.input_gain_pos;
                }
            }
        }
        // Split SET lanes solve against local copies of the supply they
        // just took: continue the playing exchange, or restart it there.
        if let Some(state) = self.chassis.as_deref_mut()
            && matches!(self.built.amp, Amp::SeTriode(_))
        {
            match old.chassis.as_deref() {
                Some(previous) if compatible_chassis => state.continue_from(previous),
                _ => {
                    let [a, b] = self.chans.as_mut_slice() else {
                        unreachable!("stereo chassis")
                    };
                    state.restart(&mut a.solver, &b.solver);
                }
            }
        }
    }

    pub fn latency_frames(&self) -> usize {
        self.latency
    }

    /// The certified (probed, module docs) peak gain, linear.
    pub fn bound(&self) -> f64 {
        self.bound
    }

    /// The circuit's run rate, Hz.
    pub fn circuit_rate(&self) -> f64 {
        self.built.circuit_rate
    }

    /// Native (input, signed output) peak voltages for 0 dBFS in the solver's units.
    /// The output sign is the physical polarity relative to the input.
    pub fn native_voltage_reference(&self) -> (f64, f64) {
        match &self.built.amp {
            Amp::ConnectedPair(a) => a.jack_calibration(),
            Amp::SeTriode(a) => a.jack_calibration(),
            Amp::PpTriode(a) => a.jack_calibration(),
            Amp::PpPentode(a) => a.jack_calibration(),
            Amp::SsFeedback(_) => (ss_feedback::DRIVE_V, ss_feedback::SPEAKER_V),
            Amp::Mosfet(a) => a.jack_calibration(),
            Amp::LineStage(a) => a.jack_calibration(),
            Amp::Custom(a) => a.jack_calibration(),
        }
    }

    pub(crate) fn has_mains_hum(&self) -> bool {
        self.built.hum.is_some()
    }

    /// Idle waveform measured at build time, in output volts at a sample
    /// offset from reset. The fitter subtracts this coherent baseline.
    pub(crate) fn fit_idle_sample(&self, sample: usize) -> f64 {
        self.built.hum.as_ref().map_or(0.0, |hum| {
            let phase =
                (self.built.rest_hum_pos + sample as f64 * hum.step).rem_euclid(HUM_TABLE as f64);
            hum.at(phase) * self.calibration.output
        })
    }

    pub(crate) fn is_custom(&self) -> bool {
        matches!(self.built.amp, Amp::Custom(_))
    }

    /// Total protected ticks and greatest input reduction across channels.
    /// Read off the audio thread for test-tone reports.
    pub fn custom_drive_stats(&self) -> (u64, f64) {
        self.chans.iter().fold((0, 0.0), |(ticks, db), ch| {
            if let Amp::Custom(player) = &ch.solver.amp {
                (
                    ticks.saturating_add(player.bounded_ticks()),
                    db.max(player.peak_attenuation_db()),
                )
            } else {
                (ticks, db)
            }
        })
    }

    pub(crate) fn custom_muted(&self) -> bool {
        self.chans
            .iter()
            .any(|channel| matches!(&channel.solver.amp, Amp::Custom(player) if player.latched()))
    }

    /// The solver's counts over every channel since the build.
    pub fn solve_stats(&self) -> SolveStats {
        self.chans.iter().fold(SolveStats::default(), |a, c| {
            let s = c.solver.amp.stats();
            SolveStats {
                full: a.full + s.full,
                halves: a.halves + s.halves,
                quarters: a.quarters + s.quarters,
                supers: a.supers + s.supers,
                failed: a.failed
                    + c.solver.failed
                    + match &c.solver.amp {
                        Amp::SsFeedback(_) => s.held,
                        _ => 0,
                    },
                skipped: a.skipped + c.solver.skipped,
                cap_denials: a.cap_denials + c.solver.work_cap.denials,
                resets: a.resets + c.solver.resets,
                iters: a.iters + s.iters,
                max_iter: a.max_iter.max(s.max_iter),
                clipped: a.clipped + s.clipped,
            }
        })
    }

    #[cfg(test)]
    pub(crate) fn solve_iters_by_lane(&self) -> impl Iterator<Item = u64> + '_ {
        self.chans.iter().map(|ch| ch.solver.amp.stats().iters)
    }

    #[cfg(test)]
    pub(crate) fn work_units_by_lane(&self) -> impl Iterator<Item = u64> + '_ {
        self.chans.iter().map(|c| c.solver.work_cap.total)
    }

    /// Rail voltage for offline supply identification, read after a block.
    pub(crate) fn fit_rail_voltage(&self) -> Option<f64> {
        match &self.chans.first()?.solver.amp {
            Amp::SeTriode(amp) => amp.supply_voltage(),
            Amp::PpTriode(amp) => Some(amp.supply_voltage()),
            Amp::PpPentode(amp) => Some(amp.supply_voltage()),
            Amp::LineStage(amp) => amp.supply_voltage(),
            Amp::Mosfet(amp) => amp
                .supply_voltage()
                .map(|[pos, neg]| (pos.abs() + neg.abs()) / 2.0),
            Amp::SsFeedback(amp) => {
                let [pos, neg] = amp.rail();
                Some((pos + neg) / 2.0)
            }
            Amp::ConnectedPair(_) | Amp::Custom(_) => None,
        }
    }

    /// The drive offset now, dB (`None`: the follow is off).
    pub fn drive_offset_db(&self) -> Option<f64> {
        self.follow.as_ref().map(|f| lin_to_db(f.g))
    }

    /// Set the effective master volume, dB (module docs, "Drive follow").
    /// Real-time safe: a store.
    pub fn set_master_volume_db(&mut self, volume_db: f64) {
        if let Some(f) = &mut self.follow
            && volume_db.is_finite()
        {
            let o = volume_db - f.plan.reference_db;
            f.target = db_to_lin(o).clamp(f.plan.lo, f.plan.hi);
        }
    }

    /// Delay input drive updates by the input path's latency. Called at build.
    pub(crate) fn delay_input_gain(&mut self, frames: usize) {
        if let Some(f) = &self.follow {
            for c in &mut self.chans {
                c.input_gain = vec![f.g; frames];
            }
        }
    }

    pub(crate) fn prepare_feedback_source(&mut self, source: &[&mut [f64]], scale: SourceScale) {
        if self.has_feedback() {
            let frame_time = self.built.output_rate.recip();
            let frames = source
                .iter()
                .take(self.chans.len())
                .map(|data| data.len())
                .max()
                .unwrap_or(0);
            for (i, ch) in self.chans.iter_mut().enumerate() {
                if let Some(drive) = &mut ch.source_drive {
                    let input = source.get(i).map_or(&[][..], |data| &data[..]);
                    drive.prepare(input, frames, frame_time, scale);
                }
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn feedback_borrow_ledgers(&self) -> Vec<usize> {
        self.chans
            .iter()
            .filter_map(|channel| match &channel.solver.amp {
                Amp::SsFeedback(amp) => Some(amp.borrow_ledger()),
                _ => None,
            })
            .collect()
    }

    /// The circuit's effective policy ([`policy`]).
    pub fn policy(&self) -> &CircuitPolicy {
        &self.policy
    }

    pub(crate) fn set_class_ab_work_cap(&mut self, level: audivane_protocol::ipc::ClassAbWorkCap) {
        if self.policy.caps.selectable() {
            for channel in &mut self.chans {
                channel.solver.work_cap.set_feedback_level(level);
            }
        }
    }

    pub(crate) fn has_feedback(&self) -> bool {
        matches!(&self.built.amp, Amp::SsFeedback(_))
    }

    pub(crate) fn has_adaptive_feedback(&self) -> bool {
        self.chans
            .first()
            .is_some_and(|channel| channel.solver.adaptive_feedback())
    }

    pub(crate) fn feedback_overload_rendering(&self) -> bool {
        matches!(&self.built.amp, Amp::SsFeedback(_))
            && self
                .chans
                .iter()
                .any(|channel| channel.solver.feedback_rail_work_limited())
    }

    /// Every channel in place. Real-time safe.
    pub fn process(&mut self, chans: &mut [&mut [f64]]) {
        self.process_with_circuit_workers(chans, true);
    }

    pub(crate) fn process_with_circuit_workers(
        &mut self,
        chans: &mut [&mut [f64]],
        allow_circuit_workers: bool,
    ) {
        if matches!(self.built.amp, Amp::Custom(_)) {
            self.poll_custom_live();
        }
        for channel in &mut self.chans {
            channel.solver.begin_callback();
        }
        self.render(chans, allow_circuit_workers);
        for channel in &mut self.chans {
            if let Some(source) = &mut channel.source_drive {
                source.frames = 0;
            }
        }
        self.publish_counts();
    }

    /// A clone's custom lanes on a latch of their own, unregistered (off
    /// the audio thread): a readout's render latches and resets alone.
    pub(crate) fn detach_custom_latch(&mut self) {
        let channels = self.chans.len();
        let mut latch = None;
        for (i, channel) in self.chans.iter_mut().enumerate() {
            if let Amp::Custom(player) = &mut channel.solver.amp {
                let latch = latch.get_or_insert_with(|| {
                    custom::play::Latch::new(player.latch().device(), channels)
                });
                player.share_latch(latch, i);
            }
        }
    }

    /// Share `counts` with this stage (off the audio thread): its clip and
    /// fallback counts from now on add to them.
    pub(crate) fn share_counts(&mut self, counts: &Arc<CircuitCounts>) {
        self.counts = counts.clone();
        self.reported = CircuitTotals::of(self.solve_stats());
        // A chain plays this stage: its custom latch shows in status, and
        // its lanes share the device's fault record for their circuit
        // (registered first, so a reset call from here on reaches them).
        if let Some(Amp::Custom(player)) = self.chans.first().map(|c| &c.solver.amp) {
            custom::play::register(player.latch(), counts);
        }
        for channel in &mut self.chans {
            if let Amp::Custom(player) = &mut channel.solver.amp {
                player.enlist();
            }
        }
    }

    /// Add the counts since the last call to the shared totals. Real-time
    /// safe.
    fn publish_counts(&mut self) {
        let now = CircuitTotals::of(self.solve_stats());
        self.counts.add(now.since(self.reported));
        self.reported = now;
    }

    fn render(&mut self, chans: &mut [&mut [f64]], allow_circuit_workers: bool) {
        if self.shares_channel_state() {
            match chans {
                [left, right, ..] => self.process_chassis(left, right),
                [left] => self.process_chassis(left, &mut []),
                [] => {}
            }
            return;
        }
        let b = &self.built;
        let mut g0 = self.follow.as_ref().map(|f| (f.g, f.target, f.coef));
        if allow_circuit_workers
            && self
                .line_worker
                .render(b, &mut self.chans, chans, self.calibration, &mut g0)
        {
            if let (Some(f), Some((gain, ..))) = (&mut self.follow, g0) {
                f.g = gain;
            }
            return;
        }
        let mut g_end = g0.map(|g| g.0);
        for (ch, data) in self.chans.iter_mut().zip(chans.iter_mut()) {
            let mut g = g0;
            ch.render_channel(b, self.calibration, &mut g, data);
            if let Some((g, ..)) = g {
                g_end = Some(g);
            }
        }
        if let (Some(f), Some(g)) = (&mut self.follow, g_end) {
            f.g = g;
        }
    }

    /// No work cap on any channel ([`Channel::lift_work_cap`]).
    pub(crate) fn lift_work_cap(&mut self) {
        for channel in &mut self.chans {
            channel.lift_work_cap();
        }
    }

    /// Back to the state a fresh build at the current settings starts
    /// from: the follow's gain at its target, every channel at rest.
    pub fn reset(&mut self) {
        let b = self.built.clone();
        let g = self.follow.as_mut().map_or(1.0, |f| {
            f.g = f.target;
            f.g
        });
        for c in &mut self.chans {
            c.reset_to(&b, g);
            c.input_gain.fill(g);
            c.input_gain_pos = 0;
        }
        if let Some(chassis) = &mut self.chassis {
            chassis.reset(&mut self.chans[0].solver);
        }
        self.reported = CircuitTotals::of(self.solve_stats());
    }

    /// One single-channel stage per channel (bit for bit as this one).
    pub fn split_channels(&mut self) -> Vec<CircuitStage> {
        if self.shares_channel_state() {
            return Vec::new();
        }
        std::mem::take(&mut self.chans)
            .into_iter()
            .map(|c| CircuitStage {
                built: self.built.clone(),
                chans: vec![c],
                follow: self.follow.clone(),
                bound: self.bound,
                latency: self.latency,
                calibration: self.calibration,
                rectified_layers: self.rectified_layers.clone(),
                shared_rail_channels: 1,
                feedback_worker: Default::default(),
                chassis: None,
                policy: self.policy,
                line_worker: Default::default(),
                counts: self.counts.clone(),
                reported: CircuitTotals::default(),
            })
            .map(|mut stage| {
                stage.reported = CircuitTotals::of(stage.solve_stats());
                stage
            })
            .collect()
    }

    pub(crate) fn calibrate_jacks(&mut self, input_ref: Option<f64>, output_ref: Option<f64>) {
        if input_ref.is_some() || output_ref.is_some() {
            self.calibration = Calibration::new(&self.built.amp, input_ref, output_ref);
            self.bound *= self.calibration.output.abs();
        }
    }

    pub(crate) fn calibrated_gain(&self) -> f64 {
        (self.calibration.input * self.calibration.output).abs()
    }

    /// Keep the completed line-jack history across edits with the same
    /// netlists, voltage references, and conversion boundary. A custom
    /// lane latched on `old` stays latched whenever the rebuild plays the
    /// same circuit, history or not ([`Self::carry_custom_latches`]).
    pub(crate) fn inherit_line_state(&mut self, old: &Self) {
        if Arc::ptr_eq(&self.built, &old.built)
            && self.calibration == old.calibration
            && self.calibration != Calibration::default()
            && self.follow.as_ref().map(|f| f.plan) == old.follow.as_ref().map(|f| f.plan)
        {
            for (next, previous) in self.chans.iter_mut().zip(&old.chans) {
                if next.copy_line_history(previous)
                    && let (Some(a), Some(b)) = (&mut self.follow, &old.follow)
                {
                    a.g = b.g.clamp(a.plan.lo, a.plan.hi);
                }
            }
        }
        self.carry_custom_latches(old);
    }

    /// Each custom lane latched on `old` stays latched with its reason
    /// when this stage plays the same deck into the same load at the same
    /// solver rate, at any live revision: after a live edit the rebuild's
    /// stage is another build at revision 0, so the history above is not
    /// taken ([`custom::play::Player::carry_latch`]). Real-time safe.
    fn carry_custom_latches(&mut self, old: &Self) {
        for (next, previous) in self.chans.iter_mut().zip(&old.chans) {
            if let (Amp::Custom(a), Amp::Custom(b)) = (&mut next.solver.amp, &previous.solver.amp) {
                a.carry_latch(b);
            }
        }
    }
}

#[cfg(test)]
#[path = "ss_feedback/timing.rs"]
mod ss_feedback_timing;
