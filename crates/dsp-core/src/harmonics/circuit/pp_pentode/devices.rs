use super::{BIAS_CURRENT, PORT_COUNT, SCREEN_STOPPER};
use crate::harmonics::circuit::devices::{MAXOFF, Nonlinear};
use crate::harmonics::circuit::solver::dk::{Integrator, MAXK, StepCtx, solve_k};
use crate::harmonics::circuit::solver::fast_math::{
    PENTODE_POWER_EXP, plate_power, softplus_slope,
};
use std::f64::consts::{PI, TAU};

const CORE: usize = 4;
const SENSE: usize = 5;
pub(super) const COUPLED_COUNT: usize = SENSE + 1;
pub(super) const SENSE_RATIO: f64 = 1.0 / 1024.0;

const PLATES: [usize; 2] = [0, 2];
const SCREENS: [usize; 2] = [1, 3];
const GRIDS: [usize; 2] = [COUPLED_COUNT, COUPLED_COUNT + 1];

const OFF: [(usize, usize); 10] = {
    let [p0, p1] = PLATES;
    let [s0, s1] = SCREENS;
    let [g0, g1] = GRIDS;
    [
        (p0, g0),
        (p0, s0),
        (s0, p0),
        (s0, g0),
        (g0, SENSE),
        (p1, g1),
        (p1, s1),
        (s1, p1),
        (s1, g1),
        (g1, SENSE),
    ]
};
pub(super) const OFF_COUNT: usize = OFF.len();

pub(super) fn has_isolated_grids(km: &[[f64; MAXK]; MAXK]) -> bool {
    // Each grid is tied to the fixed bias source through its own resistor.
    // Confirm this on the folded linear map before using it in the solve.
    GRIDS.into_iter().all(|g| {
        km[g][g] < 0.0 && (0..PORT_COUNT).all(|c| c == g || (km[g][c] == 0.0 && km[c][g] == 0.0))
    })
}

/// Eliminate the grids from J dv = rhs, where J = K Jf - I. Each grid row
/// couples only to its own grid and the feedback sense. Substitute both
/// rows, pivot the remaining six ports together, then recover the grid steps.
pub(super) fn newton_step(
    km: &[[f64; MAXK]; MAXK],
    jd: &[f64; MAXK],
    jo: &[f64; MAXOFF],
    rhs: &mut [f64; PORT_COUNT],
) -> bool {
    let mut grids = [0.0; 2];
    let mut feedback = [0.0; 2];
    for (side, g) in GRIDS.into_iter().enumerate() {
        let diagonal = km[g][g] * jd[g] - 1.0;
        // The grid conductance is nonnegative, so this pivot is at most -1.
        if !diagonal.is_finite() || diagonal > -1.0 {
            return false;
        }
        let inv = diagonal.recip();
        grids[side] = rhs[g] * inv;
        feedback[side] = km[g][g] * jo[5 * side + 4] * inv;
    }

    let mut a = [[0.0; COUPLED_COUNT]; COUPLED_COUNT];
    let mut b = std::array::from_fn(|q| rhs[q]);
    for (i, row) in a.iter_mut().enumerate() {
        let k = &km[i];
        *row = std::array::from_fn(|c| k[c] * jd[c]);
        row[i] -= 1.0;
        for side in 0..2 {
            let p = PLATES[side];
            let s = SCREENS[side];
            let j = 5 * side;
            // Plate/screen cross derivatives and their shared grid drive.
            row[p] += k[s] * jo[j + 2];
            row[s] += k[p] * jo[j + 1];
            let grid = k[p] * jo[j] + k[s] * jo[j + 3];
            row[SENSE] -= grid * feedback[side];
            b[i] -= grid * grids[side];
        }
    }
    if !solve_k(&mut a, &mut b) {
        return false;
    }
    rhs[..COUPLED_COUNT].copy_from_slice(&b);
    for (side, g) in GRIDS.into_iter().enumerate() {
        rhs[g] = grids[side] - feedback[side] * rhs[SENSE];
    }
    true
}

const KG1: f64 = 890.0;
const KG2: f64 = 4800.0;
const KVB: f64 = 24.0;
const PLATE_SOFT_V: f64 = 2.0;
const COUPLING_F: f64 = 1e-6;
const LTP_R: f64 = 12e3;
const POLE_RATE: f64 = TAU * 4e3;
const STOPS: usize = 6;
const AIR: f64 = 1000.0;
const RISE: f64 = 0.5;

/// Plate and screen rows, each [current, d/dVp, d/dVg, d/dVs].
/// The screen collects the space current the plate misses below its knee.
#[inline]
fn pentode(vp: f64, vg: f64, vs: f64, scale: f64) -> ([f64; 4], [f64; 4]) {
    let s = vs.max(1.0);
    let (log, sig) = softplus_slope(60.0 * (1.0 / 7.9 + vg / s));
    let e = s / 60.0 * log;
    let pow = plate_power(e, PENTODE_POWER_EXP) * scale;
    let q = e * pow;
    let dqg = 1.35 * pow * sig;
    let dqs = if vs > 1.0 {
        1.35 * pow * (log / 60.0 - sig * vg / s)
    } else {
        0.0
    };
    let x = vp / PLATE_SOFT_V;
    // Above 37, exp(-x) is below half an ulp at both 1 and x. The
    // softplus and its slope round to x and 1 exactly in f64.
    let (soft, dsoft) = if x >= 37.0 {
        (x, 1.0)
    } else {
        softplus_slope(x)
    };
    let t = soft * PLATE_SOFT_V / KVB;
    let mut plate = 2.0 / KG1 * t.atan();
    let mut dp = 2.0 / KG1 * dsoft / (KVB * (1.0 + t * t));
    let screen = PI / KG1 + 1.0 / KG2 - plate;
    let ds = -dp;
    // Continue the plate conductance below zero to give Newton a path
    // out of a negative-voltage trial. The screen keeps its physical law.
    if vp < 0.0 {
        plate += 2.0 / KG1 * vp / KVB;
        dp += 2.0 / KG1 / KVB;
    }
    (
        [q * plate, q * dp, dqg * plate, dqs * plate],
        [q * screen, q * ds, dqg * screen, dqs * screen],
    )
}

#[inline]
fn grid(v: f64) -> (f64, f64) {
    let root = v.max(0.0).sqrt() * 0.00085;
    (v.max(0.0) * root, 1.5 * root)
}

/// Nominal fixed bias and screen current of one tube, before mismatch.
pub(super) fn idle(rail: f64, screen_feed_ohm: f64, plate_dcr: f64) -> (f64, f64) {
    let vp = rail - BIAS_CURRENT * plate_dcr;
    let r = 2.0 * screen_feed_ohm + SCREEN_STOPPER;
    let currents = |vg: f64| {
        let (mut lo, mut hi) = (1.0, rail);
        for _ in 0..48 {
            let vs = (lo + hi) * 0.5;
            if vs + r * pentode(vp, vg, vs, 1.0).1[0] > rail {
                hi = vs;
            } else {
                lo = vs;
            }
        }
        let (p, s) = pentode(vp, vg, (lo + hi) * 0.5, 1.0);
        (p[0], s[0])
    };
    let (mut lo, mut hi) = (-90.0, 0.0);
    for _ in 0..48 {
        let vg = (lo + hi) * 0.5;
        if currents(vg).0 > BIAS_CURRENT {
            hi = vg;
        } else {
            lo = vg;
        }
    }
    let vg = (lo + hi) * 0.5;
    (vg, currents(vg).1)
}

#[derive(Clone, Copy, Debug, Default)]
struct Coupling {
    voltage: f64,
    current: f64,
}

#[derive(Clone, Copy, Debug)]
struct Core {
    saturation: f64,
    primary_h: f64,
    half_arm_h: f64,
    air_from: f64,
    air_h: f64,
    thresholds: [f64; STOPS],
    flux: f64,
    voltage: f64,
    stops: [f64; STOPS],
}

struct CoreTrial {
    i: f64,
    di: f64,
    flux: f64,
    stops: [f64; STOPS],
}

impl Core {
    fn new(saturation: f64, primary_h: f64, half_arm_h: f64) -> Self {
        let air_from = (1.0 - AIR.powf(-2.0 / 3.0)).sqrt();
        Self {
            saturation,
            primary_h,
            half_arm_h,
            air_from,
            air_h: air_from / (1.0 - air_from * air_from).sqrt(),
            thresholds: std::array::from_fn(|i| 0.04 * (i as f64 + 0.5) / STOPS as f64),
            flux: 0.0,
            voltage: 0.0,
            stops: [0.0; STOPS],
        }
    }

    #[inline]
    fn trial(&self, ctx: StepCtx, v: f64) -> CoreTrial {
        let trap = ctx.integ == Integrator::Trapezoidal;
        let dt = if trap { ctx.h * 0.5 } else { ctx.h };
        let flux = self.flux + dt * (v + if trap { self.voltage } else { 0.0 });
        let t = flux / self.saturation;
        let a = t.abs();
        // Second-order Frohlich curve for grain-oriented steel, tangent
        // continuation at the air-core slope. Six Rayleigh stops model
        // minor loops from the last accepted flux.
        let (h, d) = if a < self.air_from {
            let q = (1.0 - a * a).sqrt().recip();
            (a * q, q * q * q)
        } else {
            (self.air_h + AIR * (a - self.air_from), AIR)
        };
        let mut current = h.copysign(t) - RISE * t;
        let mut slope = d - RISE;
        let mut stops = self.stops;
        let delta = (flux - self.flux) / self.saturation;
        let w = RISE / STOPS as f64;
        for (state, &r) in stops.iter_mut().zip(&self.thresholds) {
            let trial = *state + delta;
            *state = trial.clamp(-r, r);
            current += w * *state;
            if trial.abs() < r {
                slope += w;
            }
        }
        // The linear T arms already carry part of the magnetising current.
        let arms = 0.5 / self.half_arm_h;
        let core_amps = self.saturation / self.primary_h;
        CoreTrial {
            i: core_amps * current - flux * arms,
            di: (slope / self.primary_h - arms) * dt,
            flux,
            stops,
        }
    }
}

#[derive(Clone, Copy, Default, Debug)]
pub struct Observed {
    pub plate_a: [f64; 2],
    pub screen_bus_v: f64,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Devices {
    beta: f64,
    pole: f64,
    caps: [Coupling; 2],
    core: Core,
    pub rail: f64,
    pub observed: Observed,
}

impl Devices {
    pub fn new(rail: f64, saturation: f64, primary_h: f64, half_arm_h: f64) -> Self {
        Self {
            beta: 1.0 / SENSE_RATIO,
            pole: 0.0,
            caps: [Coupling::default(); 2],
            core: Core::new(saturation, primary_h, half_arm_h),
            rail,
            observed: Observed::default(),
        }
    }

    pub fn set_feedback(&mut self, beta: f64) {
        self.beta = if beta > 0.0 { beta } else { 1.0 } / SENSE_RATIO;
    }

    #[inline]
    fn pole(&self, ctx: StepCtx, sense: f64) -> (f64, f64) {
        let g = POLE_RATE
            * ctx.h
            * if ctx.integ == Integrator::Trapezoidal {
                0.5
            } else {
                1.0
            };
        let a = g / (1.0 + g);
        (
            self.pole + a * (sense * self.beta - self.pole),
            a * self.beta,
        )
    }

    #[inline]
    fn splitter(&self, pole: f64) -> (f64, f64) {
        let t = (pole / 155.0).tanh();
        let swing = self.rail * 0.30;
        let limited = (155.0 * t / swing.max(1.0)).tanh();
        (
            swing * limited,
            (1.0 - t * t) * (1.0 - limited * limited) * swing / swing.max(1.0),
        )
    }

    #[inline]
    fn coupling(&self, ctx: StepCtx, side: usize, vg: f64, drive: f64) -> (Coupling, f64) {
        let trap = ctx.integ == Integrator::Trapezoidal;
        let r = ctx.h / (if trap { 2.0 } else { 1.0 } * COUPLING_F);
        let last = self.caps[side];
        let history = last.voltage + if trap { r * last.current } else { 0.0 };
        let g = (LTP_R + r).recip();
        let current = (drive - vg - history) * g;
        (
            Coupling {
                current,
                voltage: history + r * current,
            },
            g,
        )
    }
}

#[inline]
fn sign(side: usize) -> f64 {
    if side == 0 { 1.0 } else { -1.0 }
}

impl Nonlinear for Devices {
    fn offdiag(&self) -> &[(usize, usize)] {
        &OFF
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
        let (pole, d_pole) = self.pole(ctx, v[SENSE]);
        let (drive, d_drive) = self.splitter(pole);
        for side in 0..2 {
            let p = PLATES[side];
            let g = GRIDS[side];
            let s = SCREENS[side];
            let polarity = sign(side);
            let (plate, screen) = pentode(v[p], v[g], v[s], 1.0 + polarity * 0.005);
            let (cap, conductance) = self.coupling(ctx, side, v[g], polarity * drive);
            let (ig, dig) = grid(v[g]);
            i[p] = plate[0];
            i[g] = ig - cap.current;
            i[s] = screen[0];
            jd[p] = plate[1];
            jd[g] = dig + conductance;
            jd[s] = screen[3];
            let j = 5 * side;
            jo[j..j + 5].copy_from_slice(&[
                plate[2],
                plate[3],
                screen[1],
                screen[2],
                -conductance * polarity * d_drive * d_pole,
            ]);
        }
        let core = self.core.trial(ctx, v[CORE]);
        i[CORE] = core.i;
        jd[CORE] = core.di;
        i[SENSE] = 0.0;
        jd[SENSE] = 0.0;
    }

    #[inline]
    fn commit(&mut self, ctx: StepCtx, v: &[f64], currents: &[f64]) {
        let pole = self.pole(ctx, v[SENSE]).0;
        let drive = self.splitter(pole).0;
        self.pole = if ctx.integ == Integrator::Trapezoidal {
            2.0 * pole - self.pole
        } else {
            pole
        };
        let core = self.core.trial(ctx, v[CORE]);
        self.core.flux = core.flux;
        self.core.stops = core.stops;
        self.core.voltage = v[CORE];
        self.observed.plate_a = PLATES.map(|p| currents[p]);
        // The screen stopper's drop recovers the shared bus.
        self.observed.screen_bus_v = v[SCREENS[0]] + SCREEN_STOPPER * currents[SCREENS[0]];
        self.caps = std::array::from_fn(|side| {
            self.coupling(ctx, side, v[GRIDS[side]], sign(side) * drive)
                .0
        });
    }
}
