//! Heap-sized modified nodal analysis for offline fitting only.
use super::{Deck, TerminalLoad, compile::Plan};
use crate::harmonics::circuit::{
    load::{LoadFit, LoadState},
    solver::dk::{Elem, Integrator, StepCtx},
};

#[derive(Clone)]
struct State {
    x: Vec<f64>,
    currents: Vec<f64>,
    devices: Vec<f64>,
    load: LoadState,
}

impl State {
    fn restore(&mut self, source: &Self) {
        self.x.copy_from_slice(&source.x);
        self.currents.copy_from_slice(&source.currents);
        self.devices.copy_from_slice(&source.devices);
        self.load.clone_from(&source.load);
    }
}

// Sized once per deck. The same storage serves each Newton iteration and
// every tone. Failure leaves the accepted state intact for another trial.
#[derive(Clone)]
struct Scratch {
    trial: State,
    jacobian: Vec<f64>,
    residual: Vec<f64>,
    volts: Vec<f64>,
    amps: Vec<f64>,
    slopes: Vec<f64>,
    cross: Vec<f64>,
    proposed: Vec<f64>,
}

impl Scratch {
    fn new(state: &State, plan: &Plan) -> Self {
        let n = state.x.len();
        let k = plan.ports.len();
        Self {
            trial: state.clone(),
            jacobian: vec![0.; n * n],
            residual: vec![0.; n],
            volts: vec![0.; k],
            amps: vec![0.; k],
            slopes: vec![0.; k],
            cross: vec![0.; plan.offdiag.len()],
            proposed: vec![0.; k],
        }
    }
}

/// A sample-at-a-time renderer with a reusable DC operating point.
#[derive(Clone)]
pub struct Renderer {
    plan: Plan,
    fit: LoadFit,
    h: f64,
    state: State,
    rest: State,
    work: Scratch,
}

type Pair = (usize, usize);
fn voltage(x: &[f64], (a, b): Pair) -> f64 {
    x[a] - x[b]
}
fn draw(r: &mut [f64], (a, b): Pair, i: f64) {
    r[a] += i;
    r[b] -= i;
}
fn stamp(j: &mut [f64], n: usize, (a, b): Pair, (c, d): Pair, g: f64) {
    j[a * n + c] += g;
    j[a * n + d] -= g;
    j[b * n + c] -= g;
    j[b * n + d] += g;
}

// Ground is index zero. Its row and column are discarded.
fn solve(j: &mut [f64], r: &mut [f64]) -> Result<(), String> {
    let n = r.len();
    for k in 1..n {
        let mut p = k;
        for i in k + 1..n {
            if j[i * n + k].abs() > j[p * n + k].abs() {
                p = i;
            }
        }
        if j[p * n + k].abs() < 1e-30 {
            return Err("singular offline circuit".into());
        }
        if p != k {
            for c in k..n {
                j.swap(k * n + c, p * n + c);
            }
            r.swap(k, p);
        }
        for i in k + 1..n {
            let m = j[i * n + k] / j[k * n + k];
            if m == 0.0 {
                continue;
            }
            let (above, below) = j.split_at_mut(i * n);
            let pivot = &above[k * n + k + 1..(k + 1) * n];
            for (dst, src) in below[k + 1..n].iter_mut().zip(pivot) {
                *dst -= m * src;
            }
            r[i] -= m * r[k];
        }
    }
    for i in (1..n).rev() {
        for c in i + 1..n {
            r[i] -= j[i * n + c] * r[c];
        }
        r[i] /= j[i * n + i];
    }
    finite(r)
}
fn finite(x: &[f64]) -> Result<(), String> {
    if x.iter().all(|v| v.is_finite()) {
        Ok(())
    } else {
        Err("non-finite offline circuit state".into())
    }
}

impl Renderer {
    pub fn new(
        deck: &Deck,
        load: &TerminalLoad,
        rate: f64,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Self, String> {
        if cancelled() {
            return Err("cancelled".into());
        }
        if !rate.is_finite() || rate <= 0.0 {
            return Err("invalid sample rate".into());
        }
        let h = 1.0 / rate;
        let fit = load.fit(h)?;
        super::gate::check_structure(deck, fit.dc_conductance() > 1e-12, true)
            .map_err(|e| e.to_string())?;
        let plan = Plan::new(deck);
        let mut state = State {
            x: vec![0.; 1 + plan.nodes + plan.vsrc.len()],
            currents: vec![0.; plan.elems.len()],
            devices: vec![0.; plan.states],
            load: fit.state(),
        };
        for s in plan.slots.iter() {
            s.model
                .initial_state(&mut state.devices[s.state..s.state + s.states]);
        }
        let mut renderer = Self {
            work: Scratch::new(&state, &plan),
            plan,
            fit,
            h,
            rest: state.clone(),
            state,
        };
        let mut dt = 1e-3;
        let mut scale = 0.0_f64;
        let mut inc = 1.0 / 64.;
        let mut still = 0;
        let longest = (renderer.plan.min_henry * 1e6).min(1e4);
        for _ in 0..4000 {
            let next = (scale + inc).min(1.);

            let ctx = StepCtx {
                h: dt,
                integ: Integrator::BackwardEuler,
            };
            if let Err(e) = renderer.step(0., next, ctx, cancelled) {
                if cancelled() {
                    return Err(e);
                }
                if scale < 1. {
                    inc *= 0.25;
                    if inc < 1e-6 {
                        return Err(e);
                    }
                } else {
                    dt *= 0.25;
                    if dt < 1e-9 {
                        return Err(e);
                    }
                }
                still = 0;
                continue;
            }
            if scale < 1. {
                scale = next;
                inc = (inc * 1.5).min(0.0625);
                continue;
            }
            let before = &renderer.work.trial;
            let now = &renderer.state;
            let stable = |a: &[f64], b: &[f64]| {
                a.iter()
                    .zip(b)
                    .all(|(x, y)| (x - y).abs() < 1e-11 + 1e-9 * x.abs())
            };
            if dt >= longest
                && stable(&before.x, &now.x)
                && stable(&before.currents, &now.currents)
                && stable(&before.devices, &now.devices)
            {
                still += 1
            } else {
                still = 0
            }
            if still == 3 {
                for slot in renderer.plan.slots.iter() {
                    let ports = &renderer.plan.ports[slot.port..slot.port + slot.ports];
                    let v: Vec<_> = ports.iter().map(|&ab| voltage(&now.x, ab)).collect();
                    let mut currents = vec![0.; slot.ports];
                    let state = &now.devices[slot.state..slot.state + slot.states];
                    slot.model.eval_currents(ctx, &v, state, &mut currents);
                    slot.model.rating(&v, &currents, state).map_err(|reason| {
                        format!("{} at idle: {reason}", deck.parts[slot.part].id)
                    })?;
                }
                renderer.state.load = renderer.fit.dc_state(now.x[renderer.plan.out]);
                renderer.rest = renderer.state.clone();
                return Ok(renderer);
            }
            dt = (dt * 4.).min(longest);
        }
        Err("offline DC did not settle".into())
    }
    pub fn reset(&mut self) {
        self.state.restore(&self.rest);
    }
    pub fn tick(&mut self, input_v: f64) -> Result<f64, String> {
        self.tick_until(input_v, &|| false)
    }

    pub(super) fn tick_until(
        &mut self,
        input_v: f64,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<f64, String> {
        finite(&[input_v])?;
        self.step(
            input_v,
            1.,
            StepCtx {
                h: self.h,
                integ: Integrator::Trapezoidal,
            },
            cancelled,
        )
    }

    fn step(
        &mut self,
        input: f64,
        scale: f64,
        ctx: StepCtx,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<f64, String> {
        let p = &self.plan;
        let old = &self.state;
        let Scratch {
            trial,
            jacobian: j,
            residual: r,
            volts: v,
            amps: i,
            slopes: diag,
            cross: off,
            proposed,
        } = &mut self.work;
        trial.restore(old);
        let x = &mut trial.x;
        let n = x.len();
        let trap = matches!(ctx.integ, Integrator::Trapezoidal);
        let f = if trap { 2. / ctx.h } else { 1. / ctx.h };
        let (g, hist) = if trap {
            (self.fit.g0, self.fit.history(&old.load))
        } else {
            (self.fit.dc_conductance(), 0.)
        };
        for _ in 0..96 {
            if cancelled() {
                return Err("cancelled".into());
            }
            j.fill(0.);
            r.fill(0.);
            for (k, &ab) in p.vsrc.iter().enumerate() {
                let row = p.nodes + 1 + k;
                draw(r, ab, x[row]);
                r[row] = voltage(x, ab) - if k == 0 { input } else { scale * p.volts[k] };
                stamp(j, n, ab, (row, 0), 1.);
                stamp(j, n, (row, 0), ab, 1.);
            }
            for (&ab, &amps) in p.isrc.iter().zip(&p.amps) {
                draw(r, ab, amps * scale);
            }
            r[p.out] += g * x[p.out] + hist;
            j[p.out * n + p.out] += g;
            for (k, &elem) in p.elems.iter().enumerate() {
                let (a, b, y) = match elem {
                    Elem::R(a, b, z) => (a, b, 1. / z),
                    Elem::C(a, b, c) => (a, b, c * f),
                    Elem::L(a, b, l) => (a, b, 1. / (l * f)),
                };
                let ab = (a, b);
                let u = voltage(x, ab);
                let prev = voltage(&old.x, ab);
                let last = old.currents[k];
                let amps = match elem {
                    Elem::R(..) => y * u,
                    Elem::C(..) => y * (u - prev) - if trap { last } else { 0. },
                    Elem::L(..) => last + y * (u + if trap { prev } else { 0. }),
                };
                trial.currents[k] = amps;
                draw(r, ab, amps);
                stamp(j, n, ab, ab, y);
            }
            for (u, &ab) in v.iter_mut().zip(&p.ports) {
                *u = voltage(x, ab);
            }
            for s in p.slots.iter() {
                let q = s.port..s.port + s.ports;
                s.model.eval(
                    ctx,
                    &v[q.clone()],
                    &old.devices[s.state..s.state + s.states],
                    &mut i[q.clone()],
                    &mut diag[q],
                    &mut off[s.coupling..s.coupling + s.couplings],
                );
            }
            for (k, &ab) in p.ports.iter().enumerate() {
                draw(r, ab, i[k]);
                stamp(j, n, ab, ab, diag[k]);
            }
            for (&(a, b), &y) in p.offdiag.iter().zip(off.iter()) {
                stamp(j, n, p.ports[a], p.ports[b], y);
            }
            r[0] = 0.;
            finite(r)?;
            finite(j)?;
            finite(i)?;
            let residual = r.iter().all(|a| a.abs() < 1e-10);
            solve(j, r)?;
            if residual
                && r.iter()
                    .zip(x.iter())
                    .all(|(d, u)| d.abs() < 1e-9 + 1e-10 * u.abs())
            {
                for s in p.slots.iter() {
                    let q = s.port..s.port + s.ports;
                    let z = &mut trial.devices[s.state..s.state + s.states];
                    s.model.commit(ctx, &v[q.clone()], &i[q.clone()], z);
                    if !s.model.valid(&v[q.clone()], &i[q], z) {
                        return Err("invalid offline device state".into());
                    }
                }
                finite(&trial.devices)?;
                finite(&trial.currents)?;
                let out = x[p.out];
                if trap {
                    self.fit.commit(&mut trial.load, out);
                    finite(&[self.fit.history(&trial.load)])?;
                }
                std::mem::swap(&mut self.state, trial);
                return Ok(out);
            }
            // Scale the entire correction so limited junctions remain consistent
            // with shared nodes and ideal voltage constraints.
            let mut alpha = 1.0_f64;
            for (k, &ab) in p.ports.iter().enumerate() {
                proposed[k] = v[k] - voltage(r, ab);
            }
            for s in p.slots.iter() {
                let q = s.port..s.port + s.ports;
                s.model.limit(&v[q.clone()], &mut proposed[q]);
            }
            finite(proposed)?;
            for (k, &ab) in p.ports.iter().enumerate() {
                let dv = voltage(r, ab).abs();
                if dv > 1e-12 {
                    alpha = alpha.min((proposed[k] - v[k]).abs().min(20.) / dv);
                }
            }
            for (u, d) in x.iter_mut().zip(r.iter()) {
                *u -= alpha * d;
            }
            finite(x)?;
        }
        Err("offline Newton iteration did not converge".into())
    }
}
#[cfg(test)]
mod tests {
    use super::super::{Lane, compile, fixtures};
    use super::*;
    #[test]
    fn matches_lane() {
        for deck in [
            fixtures::tube_output_stage().unwrap(),
            fixtures::otl().unwrap(),
        ] {
            let load = TerminalLoad::Resistor(10000.);
            let mut lane = Lane::new(&compile(&deck, &load, 192_000.).unwrap());
            let mut r = Renderer::new(&deck, &load, 192_000., &|| false).unwrap();
            for t in 0..256 {
                let u = 0.05 * (t as f64 * 0.13).sin();
                let a = r.tick(u).unwrap();
                let b = lane.tick(u).out.unwrap();
                assert!((a - b).abs() < 1e-5, "{t}: {a} {b}");
            }
        }
    }
}
