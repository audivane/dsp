//! A regulated tube line stage into a regulated tube or Class A amplifier.
//! Their coupling capacitors share the jack node in one electrical solve.

use super::devices::{MAXOFF, Nonlinear};
use super::load::{LoadFit, LoadState};
use super::se_triode::{self, MAX_LAG, MIN_SUB_ITER, Stats};
use super::solver::dk::{Dk, DkState, Elem, Integrator, MAXK, Netlist, StepCtx};
use super::solver::newton;
use super::{line_stage, mosfet};
use crate::harmonics::output_stage::Load;
use audivane_protocol::circuit::{
    LineLoad, LineStageCircuit, MosfetFollowerCircuit, OutputCoupling, SeInputNetwork,
    SeTriodeCircuit, SupplyKind, TriodeCapacitance,
};
use std::f64::consts::TAU;

#[cfg(test)]
const ITER: usize = mosfet::ITER;
const JACK_OHM: f64 = 10e6;
const LINE_PORTS: usize = 2;
const LINE_OFFDIAG: usize = 1;
const JACK: usize = 0;
const OUT: usize = 1;

#[derive(Clone, Debug)]
struct Devices {
    line: line_stage::Devices,
    amp: Power,
    offdiag: [(usize, usize); MAXOFF],
}

#[derive(Clone, Debug)]
#[allow(
    clippy::large_enum_variant,
    reason = "bounded audio-thread retries copy the inline device state without allocation"
)]
enum Power {
    Mosfet(mosfet::Devices),
    Set(se_triode::Devices),
}

impl Power {
    #[inline]
    fn offdiag(&self) -> &[(usize, usize)] {
        match self {
            Self::Mosfet(dev) => dev.offdiag(),
            Self::Set(dev) => dev.offdiag(),
        }
    }

    fn iter_cap(&self) -> usize {
        match self {
            Self::Mosfet(_) => mosfet::ITER,
            Self::Set(_) => se_triode::ITER,
        }
    }
}

impl Nonlinear for Devices {
    fn offdiag(&self) -> &[(usize, usize)] {
        &self.offdiag[..LINE_OFFDIAG + self.amp.offdiag().len()]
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
        let (line_i, amp_i) = i.split_at_mut(LINE_PORTS);
        let (line_v, amp_v) = v.split_at(LINE_PORTS);
        self.line.eval(ctx, line_v, line_i, jd, jo);
        let mut amp_jd = [0.0; MAXK];
        let mut amp_jo = [0.0; MAXOFF];
        match &self.amp {
            Power::Mosfet(dev) => dev.eval(ctx, amp_v, amp_i, &mut amp_jd, &mut amp_jo),
            Power::Set(dev) => dev.eval(ctx, amp_v, amp_i, &mut amp_jd, &mut amp_jo),
        }
        jd[LINE_PORTS..v.len()].copy_from_slice(&amp_jd[..amp_v.len()]);
        let power_offdiag = self.amp.offdiag().len();
        jo[LINE_OFFDIAG..LINE_OFFDIAG + power_offdiag].copy_from_slice(&amp_jo[..power_offdiag]);
    }

    #[inline]
    fn commit(&mut self, ctx: StepCtx, v: &[f64], currents: &[f64]) {
        let (line, amp) = v.split_at(LINE_PORTS);
        let (line_currents, amp_currents) = currents.split_at(LINE_PORTS);
        self.line.commit(ctx, line, line_currents);
        match &mut self.amp {
            Power::Mosfet(dev) => dev.commit(ctx, amp, amp_currents),
            Power::Set(dev) => dev.commit(ctx, amp, amp_currents),
        }
    }
}

struct PowerParts {
    net: Netlist,
    dev: Power,
    u: Vec<f64>,
    input: usize,
    load: usize,
    servo: Option<(usize, f64)>,
}

struct Circuit {
    net: Netlist,
    dev: Devices,
    sources: Sources,
    jack_resistor: usize,
    load_resistor: usize,
    servo_tau: Option<f64>,
}

#[derive(Clone, Debug)]
struct Sources {
    u: Vec<f64>,
    servo_bias: Option<(usize, f64)>,
    load: usize,
}

impl Circuit {
    fn new(
        mut line: Netlist,
        line_dev: line_stage::Devices,
        mut u: Vec<f64>,
        amp: PowerParts,
    ) -> Result<Self, String> {
        let jack = line.outputs[JACK].0;
        // A shunt gives the jack a DC reference between the coupling caps.
        let jack_resistor = line.elems.len();
        line.r(jack, 0, JACK_OHM);

        let (amp_jack, ground) = amp.net.vsrc[amp.input];
        let line_nodes = line.nodes;
        let line_sources = line.vsrc.len();
        let map = |node| match node {
            0 => 0,
            n if n == amp_jack => jack,
            n => line_nodes + n - usize::from(n > amp_jack),
        };
        debug_assert_eq!(ground, 0);
        debug_assert_eq!(line.ports.len(), LINE_PORTS);
        debug_assert_eq!(line_dev.offdiag().len(), LINE_OFFDIAG);
        debug_assert!(LINE_OFFDIAG + amp.dev.offdiag().len() <= MAXOFF);

        let mut net = line;
        net.nodes += amp.net.nodes - 1;
        let terminal = amp.net.outputs[0];
        let mut load_resistor = None;
        for elem in amp.net.elems {
            let mapped = match elem {
                Elem::R(a, b, value) => {
                    if (a, b) == terminal {
                        load_resistor = Some(net.elems.len());
                    }
                    Elem::R(map(a), map(b), value)
                }
                Elem::C(a, b, value) => Elem::C(map(a), map(b), value),
                Elem::L(a, b, value) => Elem::L(map(a), map(b), value),
            };
            net.elems.push(mapped);
        }
        let mapped = |&(a, b): &(usize, usize)| (map(a), map(b));
        for (index, port) in amp.net.vsrc.iter().enumerate() {
            if index != amp.input {
                net.vsrc.push(mapped(port));
                u.push(amp.u[index]);
            }
        }
        let servo_bias = amp.servo.map(|(bias, _)| {
            let index = line_sources + bias - usize::from(amp.input < bias);
            (index, u[index])
        });
        let load = net.vsrc.len() + amp.load - amp.net.vsrc.len();
        net.isrc.extend(amp.net.isrc.iter().map(mapped));
        u.extend_from_slice(&amp.u[amp.net.vsrc.len()..]);
        net.ports.extend(amp.net.ports.iter().map(mapped));
        net.outputs.push(mapped(&amp.net.outputs[0]));
        let mut offdiag = [(0, 0); MAXOFF];
        offdiag[..LINE_OFFDIAG].copy_from_slice(line_dev.offdiag());
        for (dst, &(a, b)) in offdiag[LINE_OFFDIAG..].iter_mut().zip(amp.dev.offdiag()) {
            *dst = (a + LINE_PORTS, b + LINE_PORTS);
        }
        Ok(Self {
            net,
            dev: Devices {
                line: line_dev,
                amp: amp.dev,
                offdiag,
            },
            sources: Sources {
                u,
                servo_bias,
                load,
            },
            jack_resistor,
            load_resistor: load_resistor.ok_or("missing connected amp load conductance")?,
            servo_tau: amp.servo.map(|(_, tau)| tau),
        })
    }

    fn solver(&self, load: LoadFit, h: f64, integ: Integrator) -> Result<Solver, String> {
        let mut net = self.net.clone();
        let (a, b) = net.outputs[OUT];
        net.elems[self.load_resistor] = Elem::R(a, b, 1.0 / load.g0);
        if integ == Integrator::BackwardEuler {
            // Faster DC settle, with the same zero-voltage resting jack
            // node and the same charges on both coupling capacitors.
            net.elems[self.jack_resistor] = Elem::R(net.outputs[JACK].0, 0, 10e3);
            if matches!(self.dev.amp, Power::Set(_)) {
                // Large coupling and bypass caps take a long time to reach
                // DC. Their resting voltages and zero currents carry over
                // to the playback solver at the real component values.
                for elem in &mut net.elems {
                    if let Elem::C(_, _, f) = elem {
                        *f = f.min(10e-6);
                    }
                }
            }
        }
        let mut dk = Dk::new(&net, h, integ)?;
        if matches!(self.dev.amp, Power::Mosfet(_)) {
            dk.max_dv = 5.0;
        }
        dk.predict = integ == Integrator::Trapezoidal;
        Ok(Solver { dk, load })
    }
}

#[derive(Clone, Debug)]
struct Solver {
    dk: Dk,
    load: LoadFit,
}

#[derive(Clone, Debug)]
struct State {
    dev: Devices,
    load: LoadState,
    servo: f64,
    out: [f64; 2],
}

impl State {
    fn copy_from(&mut self, other: &Self) {
        self.dev.clone_from(&other.dev);
        self.load.clone_from(&other.load);
        self.servo = other.servo;
        self.out = other.out;
    }

    fn advance_servo(&mut self, seconds: f64, tau: Option<f64>) {
        // The MOSFET servo senses the direct-coupled speaker terminal.
        if let Some(tau) = tau {
            self.servo = mosfet::servo_correction(self.servo, seconds, tau, self.out[OUT]);
        }
    }
}

impl Solver {
    #[inline]
    fn step(
        &mut self,
        src: &mut Sources,
        state: &mut State,
        volts: f64,
        cap: usize,
    ) -> (usize, bool) {
        if cap == 0 {
            return (0, false);
        }
        src.u[0] = volts;
        if let Some((bias, nominal)) = src.servo_bias {
            src.u[bias] = nominal + state.servo;
        }
        src.u[src.load] = self.load.history(&state.load);
        let (used, ok) = self.dk.solve(&src.u, &mut state.dev, &mut state.out, cap);
        if ok {
            self.load.commit(&mut state.load, state.out[OUT]);
        }
        (used, ok)
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Snapshot {
    dk: DkState,
    state: State,
    v_prev: f64,
    y: f64,
}

#[derive(Clone, Debug)]
pub(crate) struct Amp {
    full: Solver,
    subs: [Solver; 2],
    supers: [Solver; MAX_LAG - 1],
    src: Sources,
    state: State,
    work: State,
    in_scale: f64,
    out_scale: f64,
    turns_ratio: f64,
    servo_tau: Option<f64>,
    v_prev: f64,
    /// Output the jack between the stages instead of the amp's terminal
    /// (a trace that ends at the line stage, [`Self::tap_jack`]).
    jack_tap: bool,
    pub source_scale: f64,
    pub y: f64,
    pub stats: Stats,
}

impl Amp {
    pub(in crate::harmonics::circuit) fn require_full_residual(&mut self, required: bool) {
        self.full.dk.require_full_residual(required);
    }

    /// Native full-scale input and terminal voltage references.
    pub(super) fn jack_calibration(&self) -> (f64, f64) {
        (self.in_scale, self.out_scale.recip() / self.turns_ratio)
    }

    pub(super) fn supports(line: &LineStageCircuit, power: &MosfetFollowerCircuit) -> bool {
        line.supply.kind == SupplyKind::Regulated
            && line.follower.is_none()
            && matches!(line.load, LineLoad::Resistor { .. })
            && power.supply.regulated
            && power.output_coupling == OutputCoupling::Servo
    }

    /// Build at the selected solver rate. The line's calibration sets the
    /// source volts and the MOSFET takes the actual voltage at the jack.
    pub(super) fn new(
        line: &LineStageCircuit,
        power: &MosfetFollowerCircuit,
        load: &Load,
        rate: f64,
    ) -> Result<Self, String> {
        Self::new_with_input(line, power, load, rate, None)
    }

    pub(super) fn new_with_input(
        line: &LineStageCircuit,
        power: &MosfetFollowerCircuit,
        load: &Load,
        rate: f64,
        input_ohm: Option<f64>,
    ) -> Result<Self, String> {
        if !Self::supports(line, power) {
            return Err("unsupported connected line-stage and MOSFET topology".into());
        }
        line.validate()?;
        power.validate()?;
        if !rate.is_finite() || rate <= 2_000.0 {
            return Err("invalid connected circuit solver rate".into());
        }
        let reference = LoadFit::resistor(8.0);
        let amp = mosfet::connected_parts(power, reference.g0, input_ohm)?;
        Self::build(
            line_stage::connected_parts(line, load, rate)?,
            PowerParts {
                net: amp.net,
                dev: Power::Mosfet(amp.dev),
                u: amp.u,
                input: amp.input,
                load: amp.load,
                servo: Some((amp.bias, power.servo_tau)),
            },
            load,
            reference,
            1.0,
            rate,
        )
    }

    pub(super) fn new_set(
        line: &LineStageCircuit,
        power: &SeTriodeCircuit,
        input: SeInputNetwork,
        load: &Load,
        rate: f64,
    ) -> Result<Self, String> {
        let mut line_parts = line_stage::connected_parts(line, load, rate)?;
        let net = &mut line_parts.net;
        let (source, _) = net.vsrc[0];
        let (grid, _) = net.ports[0];
        let stopper = net
            .elems
            .iter_mut()
            .find(|elem| matches!(elem, Elem::R(a, b, _) if (*a, *b) == (source, grid)));
        let Some(Elem::R(_, _, ohm)) = stopper else {
            return Err("missing line-stage grid stopper".into());
        };
        *ohm += input.source_ohm;
        se_triode::connected::stamp_caps(
            net,
            0,
            input
                .line_caps
                .unwrap_or(TriodeCapacitance::for_tube(line.tube)),
        );
        let amp = se_triode::connected::parts(power, input)?;
        let reference = LoadFit::resistor(power.transformer.nominal_ohm * amp.n2);
        Self::build(
            line_parts,
            PowerParts {
                net: amp.net,
                dev: Power::Set(amp.dev),
                u: amp.u,
                input: amp.input,
                load: amp.load,
                servo: None,
            },
            load,
            reference,
            amp.n2,
            rate,
        )
    }

    fn build(
        line: line_stage::ConnectedParts,
        amp: PowerParts,
        load: &Load,
        reference: LoadFit,
        n2: f64,
        rate: f64,
    ) -> Result<Self, String> {
        let circuit = Circuit::new(line.net, line.dev, line.u, amp)?;
        let h = 1.0 / rate;
        let out_scale = Self::output_scale(&circuit, reference, h, line.in_scale)?;
        let load = LoadFit::new(load, n2, h)?;
        let (dc, state) = Self::settled(&circuit, &load)?;
        let solver = |h| circuit.solver(load.at_step(h)?, h, Integrator::Trapezoidal);
        let mut full = solver(h)?;
        full.dk.set_state(&dc);
        Ok(Self {
            full,
            subs: [solver(h / 2.0)?, solver(h / 4.0)?],
            supers: [solver(2.0 * h)?, solver(3.0 * h)?, solver(4.0 * h)?],
            src: circuit.sources,
            work: state.clone(),
            y: state.out[OUT] * out_scale,
            state,
            in_scale: line.in_scale,
            out_scale,
            turns_ratio: n2.sqrt(),
            servo_tau: circuit.servo_tau,
            jack_tap: false,
            source_scale: line.source_scale,
            v_prev: 0.0,
            stats: Stats::default(),
        })
    }

    fn settled(circuit: &Circuit, load: &LoadFit) -> Result<(DkState, State), String> {
        let h = 0.005;
        let mut solver = circuit.solver(load.at_step(h)?, h, Integrator::BackwardEuler)?;
        let mut state = State {
            dev: circuit.dev.clone(),
            load: load.state(),
            servo: 0.0,
            out: [0.0; 2],
        };
        let mut src = circuit.sources.clone();
        for s in 0..8_000 {
            let ramp = (s as f64 / 200.0).min(1.0);
            for (v, &nominal) in src.u.iter_mut().zip(&circuit.sources.u) {
                *v = ramp * nominal;
            }
            src.servo_bias = circuit
                .sources
                .servo_bias
                .map(|(bias, nominal)| (bias, nominal * ramp));
            if !solver.step(&mut src, &mut state, 0.0, 60).1 {
                return Err("the connected circuit has no DC operating point".into());
            }
            state.advance_servo(h, circuit.servo_tau);
        }
        if state.out[JACK].abs() > 1e-5 {
            return Err("the connected circuit's jack did not settle".into());
        }
        Ok((solver.dk.state(), state))
    }

    /// Normalise once, with a small 1 kHz tone through the pair into
    /// the amp's nominal resistive load.
    /// The selected speaker sees the same reference volts per sample.
    fn output_scale(
        circuit: &Circuit,
        reference: LoadFit,
        h: f64,
        in_scale: f64,
    ) -> Result<f64, String> {
        let (dk, mut state) = Self::settled(circuit, &reference)?;
        let mut solver = circuit.solver(reference, h, Integrator::Trapezoidal)?;
        solver.dk.set_state(&dk);
        let mut src = circuit.sources.clone();
        let settle = (0.2 / h) as usize;
        let n = (0.1 / h) as usize;
        let amplitude = 0.001;
        let mut sin = 0.0;
        let mut cos = 0.0;
        for i in 0..settle + n {
            let (s, c) = (TAU * 1000.0 * i as f64 * h).sin_cos();
            let v = in_scale * amplitude * s;
            if !solver.step(&mut src, &mut state, v, 60).1 {
                return Err("the connected circuit did not settle on a small tone".into());
            }
            state.advance_servo(h, circuit.servo_tau);
            if i >= settle {
                sin += state.out[OUT] * s;
                cos += state.out[OUT] * c;
            }
        }
        let polarity = match circuit.dev.amp {
            Power::Mosfet(_) => sin,
            // Three common-cathode stages invert. Preserve that reference
            // polarity even when extreme bandwidth edits rotate 1 kHz.
            Power::Set(_) => -1.0,
        };
        let gain = 2.0 * sin.hypot(cos).copysign(polarity) / (n as f64 * amplitude);
        if !gain.is_finite() || gain == 0.0 || !gain.recip().is_finite() {
            return Err("the connected circuit passes no signal".into());
        }
        Ok(gain.recip())
    }

    #[inline]
    pub fn tick(&mut self, x: f64, lag: usize, cap: usize, limit: usize) -> (Option<f64>, usize) {
        let volts = x * self.in_scale;
        let h = self.full.dk.ctx.h;
        let (used, ok) = if lag == 1 {
            self.step_iters(volts, cap, limit)
        } else {
            let solver = &mut self.supers[lag.min(MAX_LAG) - 2];
            let (used, ok) = solver.step_from(
                &mut self.full.dk,
                &mut self.src,
                &mut self.state,
                &mut self.work,
                volts,
                volts,
                1,
                cap.min(limit),
                limit,
            );
            if ok {
                self.stats.supers += 1;
            }
            (used, ok)
        };
        self.stats.max_iter = self.stats.max_iter.max(used);
        self.stats.iters += used as u64;
        if ok {
            self.state.advance_servo(h * lag as f64, self.servo_tau);
            self.v_prev = volts;
            let y = self.output();
            if y.is_finite() {
                self.y = y;
                return (Some(y), used);
            }
        }
        self.stats.held += 1;
        (None, used)
    }

    #[inline]
    fn step_iters(&mut self, volts: f64, cap: usize, limit: usize) -> (usize, bool) {
        let (used, ok) = self
            .full
            .step(&mut self.src, &mut self.state, volts, cap.min(limit));
        if ok {
            self.stats.full += 1;
            return (used, true);
        }
        let (used, divisions) =
            newton::retry_dk(limit, used, MIN_SUB_ITER, |level, m, remaining| {
                self.subs[level].step_from(
                    &mut self.full.dk,
                    &mut self.src,
                    &mut self.state,
                    &mut self.work,
                    self.v_prev,
                    volts,
                    m,
                    cap,
                    remaining,
                )
            });
        if let Some(m) = divisions {
            self.stats.record_substeps(m);
        }
        (used, divisions.is_some())
    }

    /// The calibrated output: the amp's terminal, or the jack's volts
    /// over the terminal reference ([`Self::jack_calibration`]) when tapped.
    #[inline]
    fn output(&self) -> f64 {
        if self.jack_tap {
            self.state.out[JACK] * self.out_scale * self.turns_ratio
        } else {
            self.state.out[OUT] * self.out_scale
        }
    }

    /// Output the line stage's jack, loaded by the amp's input as it
    /// plays, in place of the amp's terminal. The solve is unchanged; with
    /// the output calibrated at [`Self::jack_calibration`] the stage reads
    /// the jack's volts.
    pub(super) fn tap_jack(&mut self) {
        self.jack_tap = true;
        self.y = self.output();
    }

    #[cfg(test)]
    pub(super) fn voltages(&self) -> [f64; 2] {
        self.state.out
    }

    pub(super) fn iter_cap(&self) -> usize {
        self.state.dev.amp.iter_cap()
    }

    pub fn snapshot(&self) -> Snapshot {
        Snapshot {
            dk: self.full.dk.state(),
            state: self.state.clone(),
            v_prev: self.v_prev,
            y: self.y,
        }
    }

    pub fn restore(&mut self, snapshot: &Snapshot) {
        self.full.dk.set_state(&snapshot.dk);
        self.state.copy_from(&snapshot.state);
        self.v_prev = snapshot.v_prev;
        self.y = snapshot.y;
    }
}

impl Solver {
    /// Retry from the last committed electrical state. Commit all reactive
    /// states together only if every substep succeeds.
    #[allow(clippy::too_many_arguments)]
    fn step_from(
        &mut self,
        full: &mut Dk,
        src: &mut Sources,
        state: &mut State,
        work: &mut State,
        from: f64,
        to: f64,
        steps: usize,
        cap: usize,
        limit: usize,
    ) -> (usize, bool) {
        self.dk.copy_state_from(full);
        work.copy_from(state);
        let mut used = 0;
        for i in 1..=steps {
            let left = limit - used;
            if left == 0 {
                return (used, false);
            }
            let volts = from + (to - from) * i as f64 / steps as f64;
            let (iters, ok) = self.step(src, work, volts, cap.min(left));
            used += iters;
            if !ok {
                return (used, false);
            }
        }
        full.copy_state_from(&self.dk);
        state.copy_from(work);
        (used, true)
    }
}

#[cfg(test)]
mod tests;
