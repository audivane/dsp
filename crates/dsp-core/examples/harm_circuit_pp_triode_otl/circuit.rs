//! Devices and a bounded per-sample driver around the DK solver.
//!
//! A sample whose Newton solve does not converge in 12 iterations is
//! retried from the saved state as 2, then 4 substeps (sources linearly
//! interpolated, solvers for each step size built at construction). If
//! the finest pass still does not converge its last iterate is kept: the
//! error of a capped iterate is small next to a reset. Only non-finite
//! values or a runaway (a port beyond `RUNAWAY_V`) restore the idle
//! state. Nothing allocates per sample.

use super::solver::{Dk, Integrator, MAXK, Netlist, Nonlinear, StepCtx};
use super::triode_law::Koren;

pub const OUTPUT_LIMIT: f64 = 8.0;
const ITERATION_LIMIT: usize = 12;
/// No node in these circuits gets near this without a numerical runaway.
const RUNAWAY_V: f64 = 1e5;

#[derive(Clone, Copy)]
pub struct Tube {
    pub law: Koren,
    pub grid: usize,
    pub plate: usize,
    tangent: Option<(f64, f64, f64)>,
}

impl Tube {
    pub fn new(net: &mut Netlist, law: Koren, g: usize, p: usize, k: usize) -> Self {
        Self {
            law,
            grid: net.port(g, k),
            plate: net.port(p, k),
            tangent: None,
        }
    }

    /// Replace this tube by its operating-point tangent (diagnostics).
    pub fn linearize(&mut self, vg: f64, vp: f64) {
        let (ip, gm, go) = self.law.ip(vg, vp);
        self.tangent = Some((ip - gm * vg - go * vp, gm, go));
    }

    fn eval(self, v: &[f64], i: &mut [f64], jac: &mut [[f64; MAXK]; MAXK]) {
        let vg = v[self.grid];
        let vp = v[self.plate];
        let ((ig, dg), (ip, dpg, dpp)) = match self.tangent {
            Some((offset, gm, go)) => ((0.0, 0.0), (offset + gm * vg + go * vp, gm, go)),
            None => (self.law.ig(vg), self.law.ip(vg, vp)),
        };
        i[self.grid] = ig;
        i[self.plate] = ip;
        jac[self.grid][self.grid] = dg;
        jac[self.plate][self.grid] = dpg;
        jac[self.plate][self.plate] = dpp;
    }
}

/// A transformer core from its geometry: effective area and path length,
/// incremental relative permeability, saturation flux density, and the
/// turns of the winding the port is referred to.
#[derive(Clone, Copy, Debug)]
pub struct CoreGeometry {
    pub area_m2: f64,
    pub path_m: f64,
    pub mu_r: f64,
    pub b_sat: f64,
    pub turns: f64,
}

impl CoreGeometry {
    /// `L = mu0 mu_r N^2 A / l`.
    pub fn inductance(self) -> f64 {
        4e-7 * std::f64::consts::PI * self.mu_r * self.turns * self.turns * self.area_m2
            / self.path_m
    }

    /// Flux linkage at saturation, `N B_sat A`.
    pub fn saturation(self) -> f64 {
        self.turns * self.b_sat * self.area_m2
    }
}

/// Ungapped, smooth anhysteretic saturation: inverse tanh magnetization,
/// continued at the air-core slope so the device is passive at all fluxes.
/// The state is the flux and the last port voltage, so the same core can
/// step at any rate (the substep retries).
#[derive(Clone, Copy)]
pub struct Core {
    pub port: usize,
    pub inductance: f64,
    pub saturation: f64,
    pub flux: f64,
    v_last: f64,
}

impl Core {
    pub fn new(port: usize, inductance: f64, saturation: f64) -> Self {
        Self {
            port,
            inductance,
            saturation,
            flux: 0.0,
            v_last: 0.0,
        }
    }

    fn weight(ctx: StepCtx) -> f64 {
        match ctx.integ {
            Integrator::Trapezoidal => 0.5 * ctx.h,
            Integrator::BackwardEuler => ctx.h,
        }
    }

    fn history(self, ctx: StepCtx) -> f64 {
        match ctx.integ {
            Integrator::Trapezoidal => self.flux + Self::weight(ctx) * self.v_last,
            Integrator::BackwardEuler => self.flux,
        }
    }

    fn eval(self, ctx: StepCtx, v: f64) -> (f64, f64) {
        let w = Self::weight(ctx);
        let flux = self.history(ctx) + w * v;
        if self.saturation.is_infinite() {
            return (flux / self.inductance, w / self.inductance);
        }
        const AIR: f64 = 1000.0;
        let edge = (1.0 - AIR.recip()).sqrt();
        let u = flux / self.saturation;
        let m = u.clamp(-edge, edge);
        let i = (m.atanh() + (u - m) * AIR) * self.saturation / self.inductance;
        let slope = if u.abs() > edge {
            AIR
        } else {
            1.0 / (1.0 - m * m)
        };
        (i, w * slope / self.inductance)
    }

    fn commit(&mut self, ctx: StepCtx, v: f64) {
        self.flux = self.history(ctx) + Self::weight(ctx) * v;
        self.v_last = v;
    }
}

const MAX_TUBES: usize = 8;

#[derive(Clone, Copy)]
pub struct Devices {
    tubes: [Option<Tube>; MAX_TUBES],
    pub core: Option<Core>,
}

impl Devices {
    pub fn new(tubes: &[Tube], core: Option<Core>) -> Self {
        assert!(tubes.len() <= MAX_TUBES);
        let mut all = [None; MAX_TUBES];
        for (slot, &tube) in all.iter_mut().zip(tubes) {
            *slot = Some(tube);
        }
        Self { tubes: all, core }
    }
}

impl Nonlinear for Devices {
    fn eval(&self, ctx: StepCtx, v: &[f64], i: &mut [f64], jac: &mut [[f64; MAXK]; MAXK]) {
        for tube in self.tubes.into_iter().flatten() {
            tube.eval(v, i, jac);
        }
        if let Some(core) = self.core {
            let (im, dim) = core.eval(ctx, v[core.port]);
            i[core.port] = im;
            jac[core.port][core.port] = dim;
        }
    }

    fn commit(&mut self, ctx: StepCtx, v: &[f64]) {
        if let Some(core) = &mut self.core {
            core.commit(ctx, v[core.port]);
        }
    }
}

/// What a sample cost the solver.
#[derive(Clone, Copy, Debug, Default)]
pub struct Health {
    /// Samples retried as substeps.
    pub substepped: u64,
    /// Samples whose finest substep still kept an unconverged iterate.
    pub kept: u64,
    /// Restores of the idle state (non-finite or runaway).
    pub resets: u64,
}

#[derive(Clone)]
pub struct Circuit<const O: usize> {
    dk: Dk,
    /// Solvers at half and a quarter of the step, for retries.
    sub: [Dk; 2],
    saved: Dk,
    idle_dk: Dk,
    devices: Devices,
    idle_devices: Devices,
    prev_u: Vec<f64>,
    idle_u: Vec<f64>,
    scratch_u: Vec<f64>,
    pub out: [f64; O],
    pub idle: [f64; O],
    pub health: Health,
}

impl<const O: usize> Circuit<O> {
    /// Settle the DC point (backward Euler, sources ramped up), then build
    /// the audio-rate solvers. `linear` lists tubes replaced by their DC
    /// tangents (diagnostics).
    pub fn new(
        net: &Netlist,
        rate: f64,
        sources: &[f64],
        dev: Devices,
        linear: &[usize],
    ) -> Result<Self, String> {
        // Backward Euler is exact at DC and damps every mode, so a long step
        // settles the slowest networks (about 5 s) in 200 s of circuit time.
        let mut dc = Dk::new(net, 0.1, Integrator::BackwardEuler)?;
        dc.max_iter = 60;
        dc.max_dv = 30.0;
        let mut devices = dev;
        let mut u = sources.to_vec();
        let mut out = [0.0; O];
        let mut failed = 0;
        for i in 0..2000 {
            let ramp = (i as f64 / 100.0).min(1.0);
            for (x, &idle) in u.iter_mut().zip(sources) {
                *x = idle * ramp;
            }
            // The final settled samples must converge.
            if !dc.step(&u, &mut devices, &mut out) && i >= 1500 {
                failed += 1;
            }
        }
        if failed > 0 || !out.iter().all(|v| v.is_finite()) {
            return Err(format!("no DC operating point ({failed} unconverged)"));
        }
        for &t in linear {
            let ports = dc.ports();
            if let Some(tube) = devices.tubes.get_mut(t).and_then(Option::as_mut) {
                tube.linearize(ports[tube.grid], ports[tube.plate]);
            }
        }
        let h = rate.recip();
        let make = |h: f64| -> Result<Dk, String> {
            let mut dk = Dk::new(net, h, Integrator::Trapezoidal)?;
            dk.take_state(&dc);
            dk.max_iter = ITERATION_LIMIT;
            dk.max_dv = 40.0;
            Ok(dk)
        };
        let dk = make(h)?;
        let mut sub = [make(h / 2.0)?, make(h / 4.0)?];
        // The last resort before keeping an iterate gets a larger budget.
        sub[1].max_iter = 3 * ITERATION_LIMIT;
        Ok(Self {
            saved: dk.clone(),
            idle_dk: dk.clone(),
            dk,
            sub,
            devices,
            idle_devices: devices,
            prev_u: sources.to_vec(),
            idle_u: sources.to_vec(),
            scratch_u: sources.to_vec(),
            out,
            idle: out,
            health: Health::default(),
        })
    }

    fn runaway(&self, dk: &Dk) -> bool {
        !(dk.largest_port() < RUNAWAY_V && self.out.iter().all(|x| x.abs() < RUNAWAY_V))
    }

    /// One sample. False when the idle state had to be restored.
    pub fn step(&mut self, sources: &[f64]) -> bool {
        self.saved.take_state(&self.dk);
        let saved_devices = self.devices;
        let converged = self.dk.step(sources, &mut self.devices, &mut self.out);
        if converged && !self.runaway(&self.dk) {
            self.prev_u.copy_from_slice(sources);
            return true;
        }
        self.health.substepped += 1;
        let mut done = false;
        for (level, n) in [2usize, 4].into_iter().enumerate() {
            self.sub[level].take_state(&self.saved);
            self.devices = saved_devices;
            let mut all = true;
            for s in 1..=n {
                let w = s as f64 / n as f64;
                for ((x, &a), &b) in self.scratch_u.iter_mut().zip(&self.prev_u).zip(sources) {
                    *x = a + w * (b - a);
                }
                all &= self.sub[level].step(&self.scratch_u, &mut self.devices, &mut self.out);
            }
            let fine = !self.runaway(&self.sub[level]);
            if (all || level == 1) && fine {
                if !all {
                    self.health.kept += 1;
                }
                self.dk.take_state(&self.sub[level]);
                done = true;
                break;
            }
        }
        if !done {
            self.health.resets += 1;
            self.reset();
            return false;
        }
        self.prev_u.copy_from_slice(sources);
        true
    }

    pub fn reset(&mut self) {
        self.dk.take_state(&self.idle_dk);
        self.devices = self.idle_devices;
        self.out = self.idle;
        self.prev_u.copy_from_slice(&self.idle_u);
    }

    pub fn core_flux(&self) -> f64 {
        self.devices.core.map_or(0.0, |core| core.flux)
    }

    pub fn max_iterations(&self) -> usize {
        self.dk.stats.max_iterations
    }
}

/// Keep the calibration region exact, with a smooth source limit above +12 dBFS.
pub fn input(sample: f64) -> f64 {
    if !sample.is_finite() {
        return 0.0;
    }
    let magnitude = sample.abs();
    if magnitude <= 4.0 {
        sample
    } else {
        sample.signum() * (4.0 + ((magnitude - 4.0) * 2.0).tanh() * 0.5)
    }
}

pub fn output(volts: f64, scale: f64) -> f64 {
    (volts * scale).clamp(-OUTPUT_LIMIT, OUTPUT_LIMIT)
}

/// Small-signal voltage transfer at `hz` (signed by the in-phase part).
/// A sine drives the actual sampled circuit, so the normalisation includes
/// the coupling and feedback.
pub fn gain_at(rate: f64, hz: f64, mut step: impl FnMut(f64) -> f64) -> f64 {
    use std::f64::consts::TAU;
    const AMP: f64 = 1e-3;
    let period = rate / hz;
    let window = ((0.04 * rate / period).ceil() * period).round() as usize;
    // Long enough for the low corners (a few Hz) to settle.
    let warmup = (0.08 * rate).max(3.0 * period).round() as usize;
    let mut sin = 0.0;
    let mut cos = 0.0;
    for i in 0..warmup + window {
        let (s, c) = (TAU * hz * i as f64 / rate).sin_cos();
        let y = step(AMP * s);
        if i >= warmup {
            sin += y * s;
            cos += y * c;
        }
    }
    2.0 * sin.hypot(cos).copysign(sin) / (window as f64 * AMP)
}

pub fn gain(rate: f64, step: impl FnMut(f64) -> f64) -> f64 {
    gain_at(rate, 1000.0, step)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn probe() -> Circuit<1> {
        let mut n = Netlist::default();
        let source = n.node();
        let grid = n.node();
        let plate = n.node();
        n.vsrc(source, 0);
        n.vsrc(plate, 0);
        n.c(source, grid, 1e-6);
        n.r(grid, 0, 100e3);
        n.output(grid, 0);
        let law = super::super::triode_law::LINE_TRIODE;
        let dev = Devices::new(&[Tube::new(&mut n, law, grid, plate, 0)], None);
        Circuit::new(&n, 192_000.0, &[0.0, 200.0], dev, &[]).unwrap()
    }

    #[test]
    fn unconverged_sample_is_substepped_not_reset() {
        let mut circuit = probe();
        let mut reference = circuit.clone();
        // A full-step solve that cannot converge falls back to substeps,
        // which keep the state continuous instead of snapping to idle.
        circuit.dk.max_iter = 0;
        assert!(circuit.step(&[40.0, 200.0]));
        assert!(reference.step(&[40.0, 200.0]));
        assert_eq!(circuit.health.substepped, 1);
        assert_eq!(circuit.health.resets, 0);
        assert!((circuit.out[0] - reference.out[0]).abs() < 1e-3 * reference.out[0].abs());
        circuit.dk.max_iter = ITERATION_LIMIT;
        for step in 0..100 {
            let sources = [40.0 + step as f64 * 0.01, 200.0];
            assert!(circuit.step(&sources));
            assert!(reference.step(&sources));
            let diff = (circuit.out[0] - reference.out[0]).abs();
            assert!(diff < 1e-2 * reference.out[0].abs(), "{step}: {diff}");
        }
    }

    #[test]
    fn runaway_restores_idle() {
        let mut circuit = probe();
        assert!(!circuit.step(&[1e9, 200.0]));
        assert_eq!(circuit.health.resets, 1);
        assert_eq!(circuit.out, circuit.idle);
        assert!(circuit.step(&[0.0, 200.0]));
    }

    #[test]
    fn singular_or_invalid_circuits_are_errors() {
        let mut n = Netlist::default();
        let a = n.node();
        let p = n.node();
        n.vsrc(p, 0);
        n.r(a, 0, -1.0);
        let law = super::super::triode_law::LINE_TRIODE;
        let dev = Devices::new(&[Tube::new(&mut n, law, a, p, 0)], None);
        assert!(Circuit::<0>::new(&n, 48e3, &[100.0], dev, &[]).is_err());
    }
}
