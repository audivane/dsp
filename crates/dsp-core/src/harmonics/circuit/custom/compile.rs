//! A deck compiled onto the nodal DK solver.
//!
//! [`Plan`] is the rate-independent layout: the netlist's elements after
//! pot expansion, the source order in `u` and each part's fixed port,
//! coupling and state offsets. [`Bank`] evaluates every part's law at those
//! offsets as one [`Nonlinear`]. [`operating_point`] finds the DC state by
//! capped continuation, and [`Compiled`] folds the netlist at one rate and
//! settles it, ready for [`super::Lane`]s. Everything here runs off the
//! audio thread except [`Bank`]'s `Nonlinear` methods.

use super::deck::{Deck, Input, Node, POT_FLOOR, PartKind, on_nodes};
use super::gate::Reject;
use super::model::{MAX_COUPLINGS as PART_COUPLINGS, MAX_PORTS as PART_PORTS, Model};
use crate::harmonics::circuit::devices::{MAXOFF, Nonlinear};
use crate::harmonics::circuit::load::{LoadFit, LoadState};
use crate::harmonics::circuit::solver::dk::{
    Dk, DkState, Elem, Integrator, MAXK, Netlist, StepCtx,
};
use crate::harmonics::output_stage::Load;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// An admission's wall-clock cap and its caller's cancel flag, checked
/// together wherever the gate checks its time.
#[derive(Clone, Copy, Debug)]
pub(super) struct Deadline<'a> {
    at: Instant,
    cancel: Option<&'a AtomicBool>,
}

impl<'a> Deadline<'a> {
    pub fn new(seconds: f64, cancel: Option<&'a AtomicBool>) -> Self {
        Self {
            at: Instant::now() + Duration::from_secs_f64(seconds),
            cancel,
        }
    }

    /// Out of time, or cancelled.
    pub fn passed(&self) -> bool {
        self.cancel.is_some_and(|c| c.load(Ordering::Relaxed)) || Instant::now() > self.at
    }

    /// The caller cancelled.
    pub fn cancelled(&self) -> bool {
        self.cancel.is_some_and(|c| c.load(Ordering::Relaxed))
    }
}

/// What the output drives, outside the deck: stamped at the output node
/// as the conductance `g0` and a history current ([`LoadFit`]).
#[derive(Clone, Debug)]
pub enum TerminalLoad {
    /// The next device's input resistance, ohm.
    Resistor(f64),
    /// A measured or archetype impedance curve (headphones, speakers).
    Curve(Load),
}

impl TerminalLoad {
    pub(super) fn fit(&self, h: f64) -> Result<LoadFit, String> {
        match self {
            Self::Resistor(ohm) if ohm.is_finite() && *ohm > 0.0 => Ok(LoadFit::resistor(*ohm)),
            Self::Resistor(ohm) => Err(format!("load resistance {ohm} is not positive")),
            Self::Curve(load) => LoadFit::new(load, 1.0, h),
        }
    }
}

/// One part's fixed offsets in the bank.
#[derive(Clone, Debug)]
pub(super) struct Slot {
    /// Index of the part in the deck.
    pub part: usize,
    pub model: Arc<dyn Model>,
    pub port: usize,
    pub ports: usize,
    pub coupling: usize,
    pub couplings: usize,
    pub state: usize,
    pub states: usize,
}

/// The rate-independent layout of a deck.
#[derive(Clone, Debug)]
pub(super) struct Plan {
    pub nodes: usize,
    pub elems: Vec<Elem>,
    /// Voltage sources: the input first, then the deck's own.
    pub vsrc: Vec<(Node, Node)>,
    pub volts: Vec<f64>,
    pub isrc: Vec<(Node, Node)>,
    pub amps: Vec<f64>,
    pub ports: Vec<(Node, Node)>,
    pub slots: Arc<[Slot]>,
    pub offdiag: Vec<(usize, usize)>,
    pub states: usize,
    pub input: Input,
    pub out: Node,
    /// The declared output peak, V.
    pub out_peak: f64,
    /// The smallest inductance, H (infinite without inductors).
    pub min_henry: f64,
}

impl Plan {
    pub fn new(deck: &Deck) -> Self {
        let input = deck.input;
        let (out, out_peak) = (deck.output.node, deck.output.peak_v);
        let mut plan = Plan {
            nodes: deck.nodes(),
            elems: Vec::new(),
            vsrc: vec![(input.node, 0)],
            volts: vec![0.0],
            isrc: Vec::new(),
            amps: Vec::new(),
            ports: Vec::new(),
            slots: Arc::new([]),
            offdiag: Vec::new(),
            states: 0,
            input,
            out,
            out_peak,
            min_henry: f64::INFINITY,
        };
        let mut slots = Vec::new();
        for (index, part) in deck.parts.iter().enumerate() {
            match &part.kind {
                &PartKind::R { a, b, ohm } => plan.elems.push(Elem::R(a, b, ohm)),
                &PartKind::C { a, b, farad } => plan.elems.push(Elem::C(a, b, farad)),
                &PartKind::L { a, b, henry } => {
                    plan.elems.push(Elem::L(a, b, henry));
                    plan.min_henry = plan.min_henry.min(henry);
                }
                &PartKind::V { plus, minus, volts } => {
                    plan.vsrc.push((plus, minus));
                    plan.volts.push(volts);
                }
                &PartKind::I { from, to, amps } => {
                    plan.isrc.push((from, to));
                    plan.amps.push(amps);
                }
                &PartKind::Pot {
                    top,
                    wiper,
                    bottom,
                    ohm,
                    fraction,
                } => {
                    plan.elems
                        .push(Elem::R(top, wiper, (ohm * (1.0 - fraction)).max(POT_FLOOR)));
                    plan.elems
                        .push(Elem::R(wiper, bottom, (ohm * fraction).max(POT_FLOOR)));
                }
                PartKind::Device { nodes, model } => {
                    for e in model.elements() {
                        let e = on_nodes(e, nodes);
                        if let Elem::L(_, _, henry) = e {
                            plan.min_henry = plan.min_henry.min(henry);
                        }
                        plan.elems.push(e);
                    }
                    let port = plan.ports.len();
                    let coupling = plan.offdiag.len();
                    for &(a, b) in model.ports() {
                        plan.ports.push((nodes[a], nodes[b]));
                    }
                    for &(r, c) in model.couplings() {
                        plan.offdiag.push((port + r, port + c));
                    }
                    slots.push(Slot {
                        part: index,
                        model: model.clone(),
                        port,
                        ports: model.ports().len(),
                        coupling,
                        couplings: model.couplings().len(),
                        state: plan.states,
                        states: model.states(),
                    });
                    plan.states += model.states();
                }
            }
        }
        plan.slots = slots.into();
        plan
    }

    /// The netlist with the load stamped as conductance `load_g` plus the
    /// last source (its history current). Output row 0 is the output node.
    pub fn netlist(&self, load_g: f64) -> Netlist {
        let mut n = Netlist::default();
        for _ in 0..self.nodes {
            n.node();
        }
        n.elems.extend_from_slice(&self.elems);
        n.r(self.out, 0, 1.0 / load_g.max(1e-12));
        for &(a, b) in &self.vsrc {
            n.vsrc(a, b);
        }
        for &(a, b) in &self.isrc {
            n.isrc(a, b);
        }
        n.isrc(self.out, 0);
        for &(a, b) in &self.ports {
            n.port(a, b);
        }
        n.output(self.out, 0);
        n
    }

    /// Entries of `u`: the input, the deck's sources, the load history.
    pub fn sources(&self) -> usize {
        self.vsrc.len() + self.isrc.len() + 1
    }

    pub fn load_source(&self) -> usize {
        self.sources() - 1
    }

    /// The deck's DC sources scaled by `scale`, the input and load at 0.
    pub fn dc_sources(&self, u: &mut [f64], scale: f64) {
        u.fill(0.0);
        for (s, &v) in self.volts.iter().enumerate().skip(1) {
            u[s] = scale * v;
        }
        let nv = self.vsrc.len();
        for (s, &a) in self.amps.iter().enumerate() {
            u[nv + s] = scale * a;
        }
    }

    /// Node and branch voltage bound for trial validation, V: four times
    /// the sum of the DC sources and the input guard, plus 10 V.
    pub fn volt_bound(&self) -> f64 {
        let dc: f64 = self.volts.iter().map(|v| v.abs()).sum();
        4.0 * (dc + INPUT_GUARD * self.input.peak_v) + 10.0
    }

    pub fn bank(&self) -> Bank {
        let mut state = vec![0.0; self.states];
        for s in self.slots.iter() {
            s.model
                .initial_state(&mut state[s.state..s.state + s.states]);
        }
        Bank {
            slots: self.slots.clone(),
            offdiag: self.offdiag.clone(),
            state,
            v: [0.0; MAXK],
            i: [0.0; MAXK],
        }
    }
}

/// Input multiple of the declared peak that the trial bounds allow for.
pub(super) const INPUT_GUARD: f64 = 20.0;
/// Reactive branch current bound for trial validation, A.
pub(super) const AMP_BOUND: f64 = 100.0;

/// Every part's law at fixed offsets, as one [`Nonlinear`].
#[derive(Clone, Debug)]
pub(super) struct Bank {
    slots: Arc<[Slot]>,
    offdiag: Vec<(usize, usize)>,
    /// Committed state slots.
    pub state: Vec<f64>,
    /// The last committed port voltages and currents.
    pub v: [f64; MAXK],
    pub i: [f64; MAXK],
}

impl Bank {
    pub fn slots(&self) -> &[Slot] {
        &self.slots
    }

    /// Some part limits its Newton steps: the lane runs [`Bank`] itself,
    /// else [`Unlimited`].
    pub fn limits(&self) -> bool {
        self.slots.iter().any(|s| s.model.limits())
    }

    /// Every part accepts the committed point. Real-time safe.
    #[inline]
    pub fn valid(&self) -> bool {
        self.slots.iter().all(|s| {
            let p = s.port..s.port + s.ports;
            s.model.valid(
                &self.v[p.clone()],
                &self.i[p],
                &self.state[s.state..s.state + s.states],
            )
        })
    }
}

impl Nonlinear for Bank {
    const CURRENT_ONLY: bool = true;
    const LIMITS: bool = true;

    #[inline]
    fn limit(&self, old: &[f64], new: &mut [f64]) {
        for s in self.slots.iter() {
            let p = s.port..s.port + s.ports;
            s.model.limit(&old[p.clone()], &mut new[p]);
        }
    }

    fn offdiag(&self) -> &[(usize, usize)] {
        &self.offdiag
    }

    #[inline]
    fn eval(
        &self,
        ctx: StepCtx,
        v: &[f64],
        i: &mut [f64],
        jd: &mut [f64; MAXK],
        jo: &mut [f64; MAXOFF],
    ) {
        for s in self.slots.iter() {
            let p = s.port..s.port + s.ports;
            let c = s.coupling..s.coupling + s.couplings;
            let state = &self.state[s.state..s.state + s.states];
            s.model.eval(
                ctx,
                &v[p.clone()],
                state,
                &mut i[p.clone()],
                &mut jd[p],
                &mut jo[c],
            );
        }
    }

    #[inline]
    fn eval_currents(&self, ctx: StepCtx, v: &[f64], i: &mut [f64]) {
        for s in self.slots.iter() {
            let p = s.port..s.port + s.ports;
            let state = &self.state[s.state..s.state + s.states];
            s.model.eval_currents(ctx, &v[p.clone()], state, &mut i[p]);
        }
    }

    #[inline]
    fn commit(&mut self, ctx: StepCtx, v: &[f64], currents: &[f64]) {
        for s in self.slots.iter() {
            let p = s.port..s.port + s.ports;
            s.model.commit(
                ctx,
                &v[p.clone()],
                &currents[p],
                &mut self.state[s.state..s.state + s.states],
            );
        }
        let k = v.len();
        self.v[..k].copy_from_slice(v);
        self.i[..k].copy_from_slice(&currents[..k]);
    }
}

/// A [`Bank`] whose parts do not limit their steps: the solver's Newton
/// is specialised without the limiting hook (no per-correction copy or
/// calls).
pub(super) struct Unlimited<'a>(pub &'a mut Bank);

impl Nonlinear for Unlimited<'_> {
    const CURRENT_ONLY: bool = true;
    const LIMITS: bool = false;

    fn offdiag(&self) -> &[(usize, usize)] {
        &self.0.offdiag
    }

    #[inline]
    fn eval(
        &self,
        ctx: StepCtx,
        v: &[f64],
        i: &mut [f64],
        jd: &mut [f64; MAXK],
        jo: &mut [f64; MAXOFF],
    ) {
        self.0.eval(ctx, v, i, jd, jo);
    }

    #[inline]
    fn eval_currents(&self, ctx: StepCtx, v: &[f64], i: &mut [f64]) {
        self.0.eval_currents(ctx, v, i);
    }

    #[inline]
    fn commit(&mut self, ctx: StepCtx, v: &[f64], currents: &[f64]) {
        self.0.commit(ctx, v, currents);
    }
}

const _: () = assert!(PART_PORTS <= MAXK && PART_COUPLINGS <= MAXOFF);

/// The DC state: the solver's physical state, the parts' state and the
/// output voltage.
#[derive(Clone, Debug)]
pub(super) struct Rest {
    pub dk: DkState,
    pub bank: Bank,
    pub v_out: f64,
}

/// Newton evaluations per DC continuation step.
const DC_EVALS: usize = 60;
/// Continuation steps before the DC search gives up.
const DC_STEPS: usize = 4000;
/// The pseudo-time step of the source ramp, s.
const DC_RAMP_STEP: f64 = 1e-3;
/// The longest relaxation step, s.
const DC_LONGEST: f64 = 1e4;
/// Largest inductor conductance a relaxation step may stamp, S.
const DC_MAX_INDUCTOR_G: f64 = 1e6;

/// The DC operating point by capped continuation (off the audio thread):
/// backward Euler, the sources ramped from zero with an adaptive step that
/// shrinks on failure, then relaxation at geometrically longer steps
/// (backward Euler damps every mode) until the state is stationary.
pub(super) fn operating_point(
    plan: &Plan,
    load_g_dc: f64,
    deadline: Deadline<'_>,
) -> Result<Rest, Reject> {
    let net = plan.netlist(load_g_dc);
    let mut u = vec![0.0; plan.sources()];
    let mut bank = plan.bank();
    let mut out = [0.0];
    let dc_solver = |h: f64| -> Result<Dk, Reject> {
        let mut dk = Dk::new(&net, h, Integrator::BackwardEuler).map_err(|_| Reject::Singular)?;
        dk.max_dv = 20.0;
        dk.predict = false;
        Ok(dk)
    };
    let mut dk = dc_solver(DC_RAMP_STEP)?;
    let mut steps = 0;
    let (mut lambda, mut dl) = (0.0f64, 1.0 / 64.0);
    while lambda < 1.0 {
        steps += 1;
        if steps > DC_STEPS || deadline.passed() {
            return Err(Reject::NoOperatingPoint);
        }
        let next = (lambda + dl).min(1.0);
        plan.dc_sources(&mut u, next);
        if dk.solve(&u, &mut bank, &mut out, DC_EVALS).1 {
            lambda = next;
            dl = (dl * 1.5).min(1.0 / 16.0);
        } else {
            dl *= 0.25;
            if dl < 1e-6 {
                return Err(Reject::NoOperatingPoint);
            }
        }
    }
    plan.dc_sources(&mut u, 1.0);
    let longest = DC_LONGEST.min(DC_MAX_INDUCTOR_G * plan.min_henry);
    let mut h = DC_RAMP_STEP;
    let mut still = 0;
    let mut before = snapshot(&dk, &bank);
    while still < 3 {
        steps += 1;
        if steps > DC_STEPS || deadline.passed() {
            return Err(Reject::NotSettled);
        }
        let state = dk.state();
        let (_, ok) = dk.solve(&u, &mut bank, &mut out, DC_EVALS);
        if !ok {
            if h <= DC_RAMP_STEP * 1e-3 {
                return Err(Reject::NotSettled);
            }
            h *= 0.25;
            dk = dc_solver(h)?;
            dk.set_state(&state);
            still = 0;
            continue;
        }
        let now = snapshot(&dk, &bank);
        if h >= longest && stationary(&before, &now) {
            still += 1;
        } else {
            still = 0;
        }
        before = now;
        if h < longest {
            h = (h * 2.0).min(longest);
            let state = dk.state();
            dk = dc_solver(h)?;
            dk.set_state(&state);
        }
    }
    Ok(Rest {
        dk: dk.state(),
        bank,
        v_out: out[0],
    })
}

/// Port voltages and currents, reactive voltages and currents.
fn snapshot(dk: &Dk, bank: &Bank) -> Vec<f64> {
    let mut x: Vec<f64> = bank.v.iter().chain(&bank.i).copied().collect();
    x.extend(&bank.state);
    for j in 0..dk.reactives() {
        let (v, i) = dk.reactive(j);
        x.push(v);
        x.push(i);
    }
    x
}

fn stationary(a: &[f64], b: &[f64]) -> bool {
    a.iter()
        .zip(b)
        .all(|(a, b)| (a - b).abs() <= 1e-9 + 1e-7 * a.abs().max(b.abs()))
}

/// A deck folded and settled at one rate: the prototype every
/// [`super::Lane`] clones.
#[derive(Clone, Debug)]
pub struct Compiled {
    pub(super) plan: Arc<Plan>,
    pub(super) rate: f64,
    pub(super) backend: CompiledBackend,
    /// The output at rest, V.
    pub rest_out: f64,
}

#[derive(Clone, Debug)]
pub(super) enum CompiledBackend {
    StockDk(Box<StockCompiled>),
    Sparse(Box<super::sparse_nodal::SparseCompiled>),
}

#[derive(Clone, Debug)]
pub(super) struct StockCompiled {
    pub(super) dk: Dk,
    pub(super) half: Dk,
    pub(super) fit: LoadFit,
    pub(super) fit_half: LoadFit,
    pub(super) bank: Bank,
    pub(super) load: LoadState,
    pub(super) u: Vec<f64>,
}

/// Run-rate settle after the DC handoff, s.
const SETTLE_S: f64 = 0.02;
/// Ticks between deadline checks in every rate-dependent loop.
pub(super) const DEADLINE_TICKS: usize = 4096;

impl Compiled {
    /// Fold `plan` at `rate`, starting from the DC state `rest`.
    pub(super) fn new(
        plan: Arc<Plan>,
        rest: &Rest,
        load: &TerminalLoad,
        rate: f64,
    ) -> Result<Self, Reject> {
        let h = 1.0 / rate;
        let fit = load.fit(h).map_err(Reject::Load)?;
        let fit_half = fit.at_step(h / 2.0).map_err(Reject::Load)?;
        let fold = |g: f64, step: f64| {
            Dk::new(&plan.netlist(g), step, Integrator::Trapezoidal).map_err(|_| Reject::Singular)
        };
        let mut dk = fold(fit.g0, h)?;
        let half = fold(fit_half.g0, h / 2.0)?;
        dk.set_state(&rest.dk);
        let mut u = vec![0.0; plan.sources()];
        plan.dc_sources(&mut u, 1.0);
        let load_state = fit.dc_state(rest.v_out);
        Ok(Compiled {
            plan,
            rate,
            backend: CompiledBackend::StockDk(Box::new(StockCompiled {
                dk,
                half,
                bank: rest.bank.clone(),
                load: load_state,
                fit,
                fit_half,
                u,
            })),
            rest_out: rest.v_out,
        })
    }

    pub fn uses_sparse(&self) -> bool {
        matches!(self.backend, CompiledBackend::Sparse(_))
    }

    pub(super) fn from_sparse(s: super::sparse_nodal::SparseCompiled) -> Self {
        let plan = s.plan.clone();
        let rate = s.rate;
        let rest_out = s.rest_out;
        Self {
            plan,
            rate,
            backend: CompiledBackend::Sparse(Box::new(s)),
            rest_out,
        }
    }

    /// Run silence at the run rate for [`SETTLE_S`] from the DC handoff;
    /// the end is the rest state.
    pub(super) fn settle(&mut self, deadline: Deadline<'_>) -> Result<(), Reject> {
        match &mut self.backend {
            CompiledBackend::StockDk(stock) => {
                let StockCompiled {
                    dk,
                    fit,
                    bank,
                    load,
                    u,
                    ..
                } = stock.as_mut();
                let mut out = [0.0];
                let load_src = self.plan.load_source();
                for t in 0..(SETTLE_S * self.rate) as usize {
                    if t % DEADLINE_TICKS == 0 && deadline.passed() {
                        return Err(Reject::Timeout);
                    }
                    u[load_src] = fit.history(load);
                    if !dk.solve(u, bank, &mut out, DC_EVALS).1 {
                        return Err(Reject::NotSettled);
                    }
                    fit.commit(load, out[0]);
                }
                u[load_src] = 0.0;
                self.rest_out = out[0];
                Ok(())
            }
            CompiledBackend::Sparse(s) => {
                s.settle(deadline)?;
                self.rest_out = s.rest_out;
                Ok(())
            }
        }
    }

    pub fn rate(&self) -> f64 {
        self.rate
    }

    /// The settled port voltages and currents (part order).
    pub fn operating_point(&self) -> (&[f64], &[f64]) {
        let k = self.plan.ports.len();
        match &self.backend {
            CompiledBackend::StockDk(s) => (&s.bank.v[..k], &s.bank.i[..k]),
            CompiledBackend::Sparse(s) => s.operating_point(),
        }
    }
}
