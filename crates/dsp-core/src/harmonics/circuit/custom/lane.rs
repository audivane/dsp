//! One channel of a compiled deck: the per-tick evaluator.
//!
//! Each tick solves `v = p + K f(v)` by the DK solver's damped Newton with
//! the full residual checked at every accepted point, in this order:
//!
//! 1. The full step, at most [`TICK_EVALS`] device evaluations.
//! 2. If it fails, two half steps from the same committed state with the
//!    input interpolated, sharing at most [`PAIR_EVALS`] evaluations.
//!
//! Every attempt is charged to the lane's credit: over any
//! [`WINDOW_TICKS`] consecutive ticks the lane spends at most
//! [`AVERAGE_EVALS`] evaluations a tick on average. A tick that finds no
//! credit is skipped without an attempt.
//!
//! **Trials.** The working solver, part states and load state are scratch.
//! The load's history going in must be finite. An attempt that converges
//! is validated (output, port voltages and currents, reactive histories,
//! part states and the advanced load state: finite and inside the deck's
//! bounds) before the lane commits it into its preallocated committed
//! copy. A failed or invalid attempt is discarded by copying the committed
//! state back, so a tick either commits a validated point or changes
//! nothing. Each refused trial is counted with its [`Invalid`] reason.
//!
//! **Faults.** A [`TickKind::Failed`] tick is numerical and recoverable: no
//! attempt produced a valid point, but nothing confirms the circuit left
//! its bounds (a full step that converges out of bounds can be a spurious
//! root; the tick then carries its reason while the half steps did not
//! finish, for want of convergence or credit). [`TickKind::Runaway`] is
//! hard: the half-step pair itself converged out of bounds, the
//! committed history is corrupt, or [`WINDOW_TICKS`] failed ticks in a row
//! (no accepted tick between them) each had a full step out of bounds, so
//! playback mutes at once. A full step
//! out of bounds that the half steps recover is a [`TickKind::Half`] tick
//! with its refused trial reported. Recovery, fades and
//! muting are the playback layer's: [`Lane::restore`] returns to rest
//! without refilling the credit, [`Lane::reset`] also starts a fresh
//! credit window.
//!
//! Real-time safe: [`Lane::tick`], [`Lane::restore`], [`Lane::reset`] and
//! the snapshot calls neither allocate nor lock.

use super::compile::{AMP_BOUND, Bank, Compiled, CompiledBackend, StockCompiled, Unlimited};
use super::sparse_nodal::SparseLane;
use crate::harmonics::circuit::load::{LoadFit, LoadState};
use crate::harmonics::circuit::solver::dk::{Dk, SolveStatus};

/// Device evaluations for the full step (fixed caps: 32 / 64 / 16 recover the
/// SET deck overdriven 16x at 19 kHz).
pub const TICK_EVALS: usize = 32;
/// Device evaluations shared by the half-step pair.
pub const PAIR_EVALS: usize = 64;
/// The sustained average, evaluations per tick.
pub const AVERAGE_EVALS: usize = 16;
/// The window the average holds over, ticks.
pub const WINDOW_TICKS: usize = 128;

/// How a tick ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TickKind {
    /// The full step converged and validated.
    Full,
    /// The half-step pair converged and validated.
    Half,
    /// No attempt produced a valid point and the half steps did not
    /// confirm a runaway; nothing changed. Numerical and recoverable.
    Failed,
    /// The half-step pair converged outside the deck's bounds, the
    /// committed history is corrupt, or the full step has been out of
    /// bounds on [`WINDOW_TICKS`] failed ticks since the last accepted
    /// one; nothing changed. Mute at once.
    Runaway,
    /// No credit for an attempt; nothing changed.
    Skipped,
}

/// Why a trial was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Invalid {
    /// A pivot or a numerical intermediate was invalid.
    Numerical,
    /// A failed tick had less than its normal retry credit.
    Credit,
    /// The load's history going into the trial is not finite.
    History,
    /// The output is not finite or beyond the deck's voltage bound.
    Output,
    /// A port voltage beyond the bound.
    Port,
    /// A part refuses its point (not finite or outside its own bounds).
    Part,
    /// A reactive voltage or current beyond its bound or not finite.
    Reactive,
    /// The advanced load state is not finite.
    Load,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Tick {
    /// The output across the load, V, on an accepted tick.
    pub out: Option<f64>,
    pub kind: TickKind,
    /// Device evaluations charged.
    pub evals: usize,
    /// Trials refused this tick (at most two: the full step and one half
    /// step) and the last one's reason. On a [`TickKind::Half`] tick this
    /// is a recovered numerical retry.
    pub invalid: u8,
    /// Last refusal or, for a failed tick without a refusal, whether
    /// rolling credit truncated the available iteration budget.
    pub reason: Option<Invalid>,
}

/// Counters since the lane was made or [`Lane::clear_stats`].
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct LaneStats {
    pub ticks: u64,
    pub full: u64,
    pub half: u64,
    pub failed: u64,
    pub runaway: u64,
    pub skipped: u64,
    /// Trials refused by validation (every one, including those a half-step
    /// pair recovered).
    pub invalid: u64,
    pub evals: u64,
    pub max_evals: usize,
}

impl LaneStats {
    pub fn mean_evals(&self) -> f64 {
        self.evals as f64 / self.ticks.max(1) as f64
    }
}

impl std::ops::AddAssign for LaneStats {
    fn add_assign(&mut self, s: Self) {
        self.ticks += s.ticks;
        self.full += s.full;
        self.half += s.half;
        self.failed += s.failed;
        self.runaway += s.runaway;
        self.skipped += s.skipped;
        self.invalid += s.invalid;
        self.evals += s.evals;
        self.max_evals = self.max_evals.max(s.max_evals);
    }
}

/// How an attempt ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Attempt {
    Accepted,
    /// No convergence within the cap (or not attempted).
    Unsolved,
    Refused(Invalid),
}

/// Per-channel solver selected once at build time. State is never transferred
/// between unlike kernels; callers check the complete verdict identity first.
#[derive(Clone, Debug)]
pub struct Lane {
    backend: LaneBackend,
    pub stats: LaneStats,
}

#[derive(Clone, Debug)]
enum LaneBackend {
    Stock(Box<StockLane>),
    Sparse(Box<SparseLane>),
}

impl Lane {
    pub fn new(c: &Compiled) -> Self {
        let backend = match &c.backend {
            CompiledBackend::StockDk(s) => LaneBackend::Stock(Box::new(StockLane::new(c, s))),
            CompiledBackend::Sparse(s) => LaneBackend::Sparse(Box::new(SparseLane::new(s))),
        };
        Self {
            backend,
            stats: LaneStats::default(),
        }
    }

    /// Lower evaluation caps for retry tests and benches.
    pub fn with_caps(mut self, tick: usize, pair: usize) -> Self {
        let tick = tick.min(TICK_EVALS);
        let pair = pair.min(PAIR_EVALS);
        match &mut self.backend {
            LaneBackend::Stock(l) => {
                l.tick_evals = tick;
                l.pair_evals = pair;
            }
            LaneBackend::Sparse(l) => l.set_caps(tick, pair),
        }
        self
    }

    pub fn copy_state_from(&mut self, other: &Self) {
        match (&mut self.backend, &other.backend) {
            (LaneBackend::Stock(a), LaneBackend::Stock(b)) => a.copy_state_from(b),
            (LaneBackend::Sparse(a), LaneBackend::Sparse(b)) => a.copy_state_from(b),
            _ => return,
        }
        self.stats = other.stats;
    }

    #[inline]
    pub fn tick(&mut self, x: f64) -> Tick {
        let (tick, stats) = match &mut self.backend {
            LaneBackend::Stock(l) => (l.tick(x), l.stats),
            LaneBackend::Sparse(l) => (l.tick(x), l.stats),
        };
        self.stats = stats;
        tick
    }

    pub fn output(&self) -> f64 {
        match &self.backend {
            LaneBackend::Stock(l) => l.output(),
            LaneBackend::Sparse(l) => l.output(),
        }
    }

    pub fn rest_output(&self) -> f64 {
        match &self.backend {
            LaneBackend::Stock(l) => l.rest_output(),
            LaneBackend::Sparse(l) => l.rest_output(),
        }
    }

    pub fn clear_stats(&mut self) {
        self.stats = LaneStats::default();
        match &mut self.backend {
            LaneBackend::Stock(l) => l.clear_stats(),
            LaneBackend::Sparse(l) => l.clear_stats(),
        }
    }

    pub fn restore(&mut self) {
        match &mut self.backend {
            LaneBackend::Stock(l) => l.restore(),
            LaneBackend::Sparse(l) => l.restore(),
        }
    }

    pub fn reset(&mut self) {
        match &mut self.backend {
            LaneBackend::Stock(l) => l.reset(),
            LaneBackend::Sparse(l) => l.reset(),
        }
    }

    pub(super) fn offline(&mut self, evals: usize, tol: f64) {
        match &mut self.backend {
            LaneBackend::Stock(l) => l.offline(evals, tol),
            LaneBackend::Sparse(l) => l.offline(evals, tol),
        }
    }

    pub(super) fn state_len(&self) -> usize {
        match &self.backend {
            LaneBackend::Stock(l) => l.state_len(),
            LaneBackend::Sparse(l) => l.state_len(),
        }
    }

    pub(super) fn read_state(&self, x: &mut [f64]) {
        match &self.backend {
            LaneBackend::Stock(l) => l.read_state(x),
            LaneBackend::Sparse(l) => l.read_state(x),
        }
    }

    pub(super) fn write_state(&mut self, x: &[f64]) {
        match &mut self.backend {
            LaneBackend::Stock(l) => l.write_state(x),
            LaneBackend::Sparse(l) => l.write_state(x),
        }
    }

    pub(super) fn state_scales(&self, x: &mut [f64]) {
        match &self.backend {
            LaneBackend::Stock(l) => l.state_scales(x),
            LaneBackend::Sparse(l) => l.state_scales(x),
        }
    }
}

/// The committed state: what a trial starts from and returns to.
#[derive(Clone, Debug)]
struct Committed {
    dk: Dk,
    bank: Vec<f64>,
    load: LoadState,
    prev_in: f64,
    y: f64,
}

#[derive(Clone, Debug)]
struct StockLane {
    dk: Dk,
    half: Dk,
    bank: Bank,
    fit: LoadFit,
    fit_half: LoadFit,
    load: LoadState,
    /// Scratch: the load advanced by a trial, accepted only once valid.
    work_load: LoadState,
    u: Vec<f64>,
    out: [f64; 1],
    load_src: usize,
    ports: usize,
    committed: Committed,
    rest: Committed,
    volt_bound: f64,
    /// Some part limits its Newton steps ([`super::Model::limits`]).
    limits: bool,
    /// This tick's refused trials and the last reason.
    refused: (u8, Option<Invalid>),
    /// Failed ticks with a full step out of bounds since the last
    /// accepted tick.
    out_of_bounds: usize,
    tick_evals: usize,
    pair_evals: usize,
    window_evals: usize,
    ring: [u8; WINDOW_TICKS],
    pos: usize,
    window: usize,
    pub stats: LaneStats,
}

impl StockLane {
    /// A lane at the compiled deck's rest state (off the audio thread).
    fn new(c: &Compiled, stock: &StockCompiled) -> Self {
        let rest = Committed {
            dk: stock.dk.clone(),
            bank: stock.bank.state.clone(),
            load: stock.load.clone(),
            prev_in: 0.0,
            y: c.rest_out,
        };
        StockLane {
            dk: stock.dk.clone(),
            half: stock.half.clone(),
            bank: stock.bank.clone(),
            fit: stock.fit.clone(),
            fit_half: stock.fit_half.clone(),
            load: stock.load.clone(),
            work_load: stock.load.clone(),
            u: stock.u.clone(),
            out: [c.rest_out],
            load_src: c.plan.load_source(),
            ports: c.plan.ports.len(),
            committed: rest.clone(),
            rest,
            volt_bound: c.plan.volt_bound(),
            limits: stock.bank.limits(),
            refused: (0, None),
            out_of_bounds: 0,
            tick_evals: TICK_EVALS,
            pair_evals: PAIR_EVALS,
            window_evals: AVERAGE_EVALS * WINDOW_TICKS,
            ring: [0; WINDOW_TICKS],
            pos: 0,
            window: 0,
            stats: LaneStats::default(),
        }
    }

    /// Unbounded offline solving: `evals` for each attempt, no credit, the
    /// residual tolerance `tol` (the admission gate's linearization).
    pub(super) fn offline(&mut self, evals: usize, tol: f64) {
        self.tick_evals = evals;
        self.pair_evals = evals;
        self.window_evals = usize::MAX / 2;
        self.dk.tol = tol;
        self.half.tol = tol;
        self.dk.max_iter = self.dk.max_iter.max(evals);
        self.half.max_iter = self.half.max_iter.max(evals);
    }

    /// The last committed output, V.
    pub fn output(&self) -> f64 {
        self.committed.y
    }

    /// The output at rest, V.
    pub fn rest_output(&self) -> f64 {
        self.rest.y
    }

    pub fn clear_stats(&mut self) {
        self.stats = LaneStats::default();
    }

    /// Back to the settled rest state. The credit window keeps what it
    /// has charged: playback recovery does not buy more evaluations.
    /// Real-time safe.
    pub fn restore(&mut self) {
        Self::copy(&mut self.committed, &self.rest);
        self.restore_committed();
        self.out_of_bounds = 0;
    }

    /// [`Self::restore`] and a fresh credit window: a lane as made.
    /// Real-time safe.
    pub fn reset(&mut self) {
        self.restore();
        self.ring = [0; WINDOW_TICKS];
        self.window = 0;
        self.pos = 0;
    }

    /// Take `other`'s whole running state (a lane of the same compiled
    /// deck): solvers, parts, load, committed point, credit window and
    /// counters, so the next tick here is the tick `other` would run. A
    /// line worker's job copy. Real-time safe.
    pub fn copy_state_from(&mut self, other: &Self) {
        self.dk.inherit_lane(&other.dk);
        self.half.inherit_lane(&other.half);
        self.bank.state.copy_from_slice(&other.bank.state);
        self.bank.v = other.bank.v;
        self.bank.i = other.bank.i;
        self.load.clone_from(&other.load);
        self.work_load.clone_from(&other.work_load);
        self.u.copy_from_slice(&other.u);
        self.out = other.out;
        Self::copy(&mut self.committed, &other.committed);
        self.refused = other.refused;
        self.out_of_bounds = other.out_of_bounds;
        self.tick_evals = other.tick_evals;
        self.pair_evals = other.pair_evals;
        self.window_evals = other.window_evals;
        self.ring = other.ring;
        self.pos = other.pos;
        self.window = other.window;
        self.stats = other.stats;
    }

    fn copy(to: &mut Committed, from: &Committed) {
        to.dk.inherit_state(&from.dk);
        to.bank.copy_from_slice(&from.bank);
        to.load.clone_from(&from.load);
        to.prev_in = from.prev_in;
        to.y = from.y;
    }

    /// Discard the working state.
    fn restore_committed(&mut self) {
        self.dk.inherit_state(&self.committed.dk);
        self.bank.state.copy_from_slice(&self.committed.bank);
        self.load.clone_from(&self.committed.load);
    }

    /// The working state (`dk`, the parts and `load`, the advanced load
    /// state) is a valid point.
    #[inline]
    fn check(&self, dk: &Dk, load: &LoadState) -> Result<(), Invalid> {
        let bound = self.volt_bound;
        let y = self.out[0];
        if !(y.is_finite() && y.abs() <= bound) {
            return Err(Invalid::Output);
        }
        if !self.bank.valid() {
            return Err(Invalid::Part);
        }
        if !self.bank.v[..self.ports].iter().all(|v| v.abs() <= bound) {
            return Err(Invalid::Port);
        }
        if !(0..dk.reactives()).all(|j| {
            let (v, i) = dk.reactive(j);
            v.abs() <= bound && i.abs() <= AMP_BOUND
        }) {
            return Err(Invalid::Reactive);
        }
        if !(0..load.flat_len()).all(|j| load.flat(j).is_finite()) {
            return Err(Invalid::Load);
        }
        Ok(())
    }

    #[inline]
    fn refuse(&mut self, why: Invalid) -> Attempt {
        self.stats.invalid += 1;
        self.refused.0 += 1;
        self.refused.1 = Some(why);
        Attempt::Refused(why)
    }

    /// One solve of `dk` (the full or half step solver) with the parts'
    /// limiting specialised away when no part limits.
    #[inline]
    fn solve(
        dk: &mut Dk,
        limits: bool,
        u: &[f64],
        bank: &mut Bank,
        out: &mut [f64; 1],
        cap: usize,
    ) -> (usize, SolveStatus) {
        if limits {
            dk.solve_checked(u, bank, out, cap)
        } else {
            dk.solve_checked(u, &mut Unlimited(bank), out, cap)
        }
    }

    /// One tick at input `x` volts (not finite: 0). Real-time safe.
    #[inline]
    pub fn tick(&mut self, x: f64) -> Tick {
        let x = if x.is_finite() { x } else { 0.0 };
        let oldest = usize::from(self.ring[self.pos]);
        let mut credit = self.window_evals.saturating_sub(self.window - oldest);
        let mut used = 0;
        self.refused = (0, None);
        let kind = if credit == 0 {
            TickKind::Skipped
        } else {
            let (n, full) = self.full(x, self.tick_evals.min(credit));
            used += n;
            credit -= n;
            match full {
                Attempt::Accepted => TickKind::Full,
                Attempt::Refused(Invalid::History) => TickKind::Runaway,
                _ => {
                    let cap = self.pair_evals.min(credit);
                    let (n, pair) = if cap >= 2 {
                        self.pair(x, cap)
                    } else {
                        (0, Attempt::Unsolved)
                    };
                    used += n;
                    // The half steps' own refusal confirms a runaway: a
                    // full step out of bounds can be a spurious root, and
                    // a pair that does not finish (no convergence or
                    // credit) leaves a recoverable failure carrying the
                    // full step's reason, until it lasts a window.
                    match (pair, full) {
                        (Attempt::Accepted, _) => TickKind::Half,
                        (Attempt::Refused(_), _) => TickKind::Runaway,
                        (Attempt::Unsolved, Attempt::Refused(_)) => {
                            self.out_of_bounds += 1;
                            if self.out_of_bounds >= WINDOW_TICKS {
                                TickKind::Runaway
                            } else {
                                TickKind::Failed
                            }
                        }
                        (Attempt::Unsolved, _) => TickKind::Failed,
                    }
                }
            }
        };
        // At most TICK_EVALS + PAIR_EVALS, well inside a byte.
        let charged = used.min(usize::from(u8::MAX));
        self.window = self.window - oldest + charged;
        self.ring[self.pos] = charged as u8;
        self.pos = (self.pos + 1) % WINDOW_TICKS;
        let s = &mut self.stats;
        s.ticks += 1;
        s.evals += used as u64;
        s.max_evals = s.max_evals.max(used);
        let out = match kind {
            TickKind::Full | TickKind::Half => {
                self.out_of_bounds = 0;
                if kind == TickKind::Full {
                    s.full += 1;
                } else {
                    s.half += 1;
                }
                self.committed.dk.inherit_state(&self.dk);
                self.committed.bank.copy_from_slice(&self.bank.state);
                self.committed.load.clone_from(&self.load);
                self.committed.prev_in = x;
                self.committed.y = self.out[0];
                Some(self.out[0])
            }
            TickKind::Failed => {
                s.failed += 1;
                None
            }
            TickKind::Runaway => {
                s.runaway += 1;
                None
            }
            TickKind::Skipped => {
                s.skipped += 1;
                None
            }
        };
        Tick {
            out,
            kind,
            evals: used,
            invalid: self.refused.0,
            reason: self.refused.1.or_else(|| {
                (kind == TickKind::Failed && credit < self.pair_evals).then_some(Invalid::Credit)
            }),
        }
    }

    #[inline]
    fn full(&mut self, x: f64, cap: usize) -> (usize, Attempt) {
        let history = self.fit.history(&self.load);
        if !history.is_finite() {
            return (0, self.refuse(Invalid::History));
        }
        self.u[0] = x;
        self.u[self.load_src] = history;
        let (n, status) = Self::solve(
            &mut self.dk,
            self.limits,
            &self.u,
            &mut self.bank,
            &mut self.out,
            cap,
        );
        match status {
            SolveStatus::Numerical => return (n, self.refuse(Invalid::Numerical)),
            SolveStatus::Exhausted => return (n, Attempt::Unsolved),
            SolveStatus::Accepted => {}
        }
        self.work_load.clone_from(&self.load);
        self.fit.commit(&mut self.work_load, self.out[0]);
        if let Err(why) = self.check(&self.dk, &self.work_load) {
            self.restore_committed();
            return (n, self.refuse(why));
        }
        std::mem::swap(&mut self.load, &mut self.work_load);
        (n, Attempt::Accepted)
    }

    fn pair(&mut self, x: f64, cap: usize) -> (usize, Attempt) {
        self.half.copy_state_from(&self.dk);
        self.work_load.clone_from(&self.load);
        let prev = self.committed.prev_in;
        let mut used = 0;
        for step in 1..=2 {
            let history = self.fit_half.history(&self.work_load);
            if !history.is_finite() {
                self.bank.state.copy_from_slice(&self.committed.bank);
                return (used, self.refuse(Invalid::History));
            }
            self.u[0] = prev + (x - prev) * (step as f64 / 2.0);
            self.u[self.load_src] = history;
            let left = cap - used;
            let (n, status) = if left == 0 {
                (0, SolveStatus::Exhausted)
            } else {
                Self::solve(
                    &mut self.half,
                    self.limits,
                    &self.u,
                    &mut self.bank,
                    &mut self.out,
                    left,
                )
            };
            used += n;
            if status != SolveStatus::Accepted {
                self.bank.state.copy_from_slice(&self.committed.bank);
                let attempt = if status == SolveStatus::Numerical {
                    self.refuse(Invalid::Numerical)
                } else {
                    Attempt::Unsolved
                };
                return (used, attempt);
            }
            self.fit_half.commit(&mut self.work_load, self.out[0]);
            if let Err(why) = self.check(&self.half, &self.work_load) {
                self.bank.state.copy_from_slice(&self.committed.bank);
                return (used, self.refuse(why));
            }
        }
        self.dk.copy_state_from(&self.half);
        std::mem::swap(&mut self.load, &mut self.work_load);
        (used, Attempt::Accepted)
    }

    /// Linearization coordinates: each reactive's history over its
    /// companion conductance (V), the load's state, the parts' states.
    pub(super) fn state_len(&self) -> usize {
        self.dk.reactives() + self.load.flat_len() + self.bank.state.len()
    }

    pub(super) fn read_state(&self, x: &mut [f64]) {
        let ns = self.dk.reactives();
        for (j, x) in x.iter_mut().enumerate().take(ns) {
            let (v, i) = self.dk.reactive(j);
            *x = v + i / self.dk.reactive_conductance(j);
        }
        let nl = self.load.flat_len();
        for j in 0..nl {
            x[ns + j] = self.load.flat(j);
        }
        x[ns + nl..].copy_from_slice(&self.bank.state);
    }

    /// Set the coordinates of [`Self::read_state`] (each reactive's
    /// voltage moves, its current stays) and commit them.
    pub(super) fn write_state(&mut self, x: &[f64]) {
        let ns = self.dk.reactives();
        for (j, &x) in x.iter().enumerate().take(ns) {
            let (_, i) = self.dk.reactive(j);
            let v = x - i / self.dk.reactive_conductance(j);
            self.dk.set_reactive(j, v, i);
        }
        let nl = self.load.flat_len();
        for j in 0..nl {
            self.load.set_flat(j, x[ns + j]);
        }
        self.bank.state.copy_from_slice(&x[ns + nl..]);
        self.committed.dk.inherit_state(&self.dk);
        self.committed.bank.copy_from_slice(&self.bank.state);
        self.committed.load.clone_from(&self.load);
    }

    /// Perturbation scale of each coordinate for the linearization.
    pub(super) fn state_scales(&self, x: &mut [f64]) {
        let ns = self.dk.reactives();
        let nl = self.load.flat_len();
        x[..ns].fill(1.0);
        x[ns] = 1.0;
        x[ns + 1..ns + nl].fill(1e-3);
        let mut at = ns + nl;
        for s in self.bank.slots() {
            for j in 0..s.states {
                x[at] = s.model.state_scale(j);
                at += 1;
            }
        }
    }
}

#[cfg(test)]
mod tests;
