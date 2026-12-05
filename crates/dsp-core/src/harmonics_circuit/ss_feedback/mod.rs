//! A three-stage class AB power amp based on Self's 50 W emitter-follower
//! design (Electronics World, February 1994, Fig. 4). Feedback is taken
//! before the output coil. The two rail values are positive magnitudes.
//!
//! The output is in physical speaker volts. The intended input calibration
//! is 1.5 V peak for a full-scale sine, about 50 W into the 8 ohm nominal load.
//! Every transistor, including the Vbe multiplier, is in the nodal solve.
//! The tail and VAS supply transistors use a fixed bias reference with
//! finite output resistance and collector-junction compliance.

mod components;
#[cfg(test)]
mod fallback_audit;
mod matrix;
mod release;
#[cfg(feature = "classab-research-solver")]
mod research;
mod supply;
#[cfg(test)]
mod tests;

use super::newton::{self, Budget, FactorReuse};
use super::recovery::Recovery;
use std::ops::ControlFlow::{Break, Continue};

use super::fast_math::Number;
use super::load::{LoadFit, LoadState};
use components::*;
#[cfg(feature = "classab-research-solver")]
pub use research::{TRACE_COLUMNS, take_trace};
pub(super) use supply::Supply;

use audivane_protocol::circuit::FeedbackAmpCircuit as Parts;
#[cfg(test)]
pub(super) use audivane_protocol::circuit::SS_FEEDBACK_REFERENCE as REFERENCE;

pub(super) const ITER: usize = 16;
pub(super) const CLIP_ITER: usize = 64;
const OVERLOAD_ITER: usize = 12;
// Shorter than a 128-frame callback at the adaptive rates. Use a period
// that does not keep probing the same phase of a repeating input.
const NORMAL_RETRY_INTERVAL: u8 = 97;
const NORMAL_RETRY_PASSES: u8 = 2;
const SLEW_RETRY_ITER: usize = 7;
const RAIL_RESERVE: f64 = 64.0;
// A rail transition can borrow evaluations that the preceding samples
// left unused under the lane cap. The ledger holds at most this many.
pub(super) const BORROW_MAX: usize = 32;
// Borrowed evaluations first extend the Newton seed. The remainder is
// held back for the substep retry, which clipping entry needs.
const BORROW_EXTEND: usize = 16;
// Borrow only while the lane keeps this share of its credit reserve.
// Sustained clipping drains the credit, and borrowed work would turn
// its misses into credit skips sooner.
const BORROW_CREDIT_SHARE: f64 = 0.5;
// Release rate of the source drive peak follower: about 10 ms.
const DRIVE_PEAK_RELEASE: f64 = 100.0;
// A lane that skipped within this many fades is short of credit: its
// bounded render keeps following the estimate instead of crossfading into
// each short run of solves (each skip leaves the solved state a sample
// behind the source).
const CREDIT_SHORT_FADES: usize = 2;
const RELEASE_DRIVE: f64 = 0.7;
const CLIP_SOURCE_STEP: f64 = 0.16;
const FAST_RAIL_STEP: f64 = 0.75;
pub(super) const DRIVE_V: f64 = 1.5;
pub(super) const SPEAKER_V: f64 = 28.284271247461902;

// Eliminate local nodes first to keep the Schur complement small.
const SPEAKER: usize = 0;
const EN: usize = 1;
const EP: usize = 2;
const MIRROR_EN: usize = 3;
const MIRROR_EP: usize = 4;
const VAS_BUFFER: usize = 5;
const BIAS_BASE: usize = 6;
const DRIVER_N_BASE: usize = 7;
const DRIVER_P_BASE: usize = 8;
const DRIVER_N_EMITTER: usize = 9;
const DRIVER_P_EMITTER: usize = 10;
const INPUT: usize = 11;
const FEEDBACK: usize = 12;
const DIFF_E_IN: usize = 13;
const DIFF_E_FB: usize = 14;
const TAIL: usize = 15;
const MIRROR: usize = 16;
const MILLER_IN: usize = 17;
const BIAS_TOP: usize = 18;
const BIAS_COLLECTOR: usize = 19;
const VAS: usize = 20;
const OUT: usize = 21;
const N: usize = 22;
const GROUND: usize = N;
const POS: usize = N + 1;
const NEG: usize = N + 2;
const SOURCE: usize = N + 3;
const M: usize = N + 4;
type Matrix<T = f64> = [[T; N]; N];
type Vector<T = f64> = [T; N];
type Voltages<T = f64> = [T; M];

const OUTPUT_STACK: [usize; 12] = [
    SPEAKER,
    EN,
    EP,
    DRIVER_N_BASE,
    DRIVER_P_BASE,
    DRIVER_N_EMITTER,
    DRIVER_P_EMITTER,
    BIAS_BASE,
    BIAS_TOP,
    BIAS_COLLECTOR,
    VAS,
    OUT,
];

#[derive(Clone, Copy, Debug)]
struct Connection(usize, usize);

impl Connection {
    #[inline]
    fn voltage<T: Number>(self, volts: &Voltages<T>) -> T {
        volts[self.0] - volts[self.1]
    }

    #[inline]
    fn current<T: Number>(self, kcl: &mut Voltages<T>, i: T) {
        kcl[self.0] += i;
        kcl[self.1] -= i;
    }

    /// Stamp the derivative of this branch's current with respect to the
    /// voltage drop on another branch (possibly this same branch).
    #[inline]
    fn slope<T: Number>(self, wrt: Self, a: &mut Matrix<T>, g: T) {
        if self.0 < N {
            if wrt.0 < N {
                a[self.0][wrt.0] += g;
            }
            if wrt.1 < N {
                a[self.0][wrt.1] -= g;
            }
        }
        if self.1 < N {
            if wrt.0 < N {
                a[self.1][wrt.0] -= g;
            }
            if wrt.1 < N {
                a[self.1][wrt.1] += g;
            }
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct Transistor {
    be: Connection,
    bc: Connection,
    ce: Connection,
    sign: f64,
    model: Bjt,
}

impl Transistor {
    const fn new(b: usize, c: usize, e: usize, sign: f64, model: Bjt) -> Self {
        Self {
            be: Connection(b, e),
            bc: Connection(b, c),
            ce: Connection(c, e),
            sign,
            model,
        }
    }
}

const BJTS: [Transistor; 11] = [
    Transistor::new(INPUT, MILLER_IN, DIFF_E_IN, -1.0, SMALL_P),
    Transistor::new(FEEDBACK, MIRROR, DIFF_E_FB, -1.0, SMALL_P),
    Transistor::new(MIRROR, MILLER_IN, MIRROR_EN, 1.0, SMALL_N),
    Transistor::new(MIRROR, MIRROR, MIRROR_EP, 1.0, SMALL_N),
    Transistor::new(MILLER_IN, GROUND, VAS_BUFFER, 1.0, SMALL_N),
    Transistor::new(VAS_BUFFER, VAS, NEG, 1.0, SMALL_N),
    Transistor::new(BIAS_BASE, BIAS_COLLECTOR, VAS, 1.0, SMALL_N),
    Transistor::new(DRIVER_N_BASE, POS, DRIVER_N_EMITTER, 1.0, DRIVER_N),
    Transistor::new(DRIVER_P_BASE, NEG, DRIVER_P_EMITTER, -1.0, DRIVER_P),
    Transistor::new(DRIVER_N_EMITTER, POS, EN, 1.0, POWER_N),
    Transistor::new(DRIVER_P_EMITTER, NEG, EP, -1.0, POWER_P),
];

#[derive(Clone, Copy, Debug)]
struct Linear {
    branch: Connection,
    g: f64,
    /// Companion current is `g*v + j`. These coefficients advance the
    /// history from the present terminal voltage and current.
    next_v: f64,
    next_i: f64,
}

impl Linear {
    fn resistor(branch: Connection, r: f64) -> Self {
        Self {
            branch,
            g: r.recip(),
            next_v: 0.0,
            next_i: 0.0,
        }
    }

    // Exact series RC / RL companion in terminal coordinates, eliminating
    // the internal node or branch current from the Newton matrix.
    fn rc(branch: Connection, r: f64, c: f64, dt: f64) -> Self {
        if dt.is_infinite() {
            return Self {
                branch,
                g: 0.0,
                next_v: 0.0,
                next_i: 0.0,
            };
        }
        let z = dt / c;
        let g = (r + z).recip();
        Self {
            branch,
            g,
            next_v: -g,
            next_i: g * (r - z),
        }
    }

    fn damped_cap(branch: Connection, c: f64, dt: f64) -> Self {
        let g = 0.5 * c / dt;
        Self {
            branch,
            g,
            next_v: -g,
            next_i: 0.0,
        }
    }

    fn rl(branch: Connection, r: f64, l: f64, dt: f64) -> Self {
        let z = l / dt;
        let g = (r + z).recip();
        Self {
            branch,
            g,
            next_v: g,
            next_i: g * (z - r),
        }
    }

    fn history(self, v: f64, i: f64) -> f64 {
        self.next_v * v + self.next_i * i
    }
}

const FIXED: [Connection; 16] = [
    Connection(INPUT, GROUND),
    Connection(TAIL, DIFF_E_IN),
    Connection(TAIL, DIFF_E_FB),
    Connection(MIRROR_EN, NEG),
    Connection(MIRROR_EP, NEG),
    Connection(VAS_BUFFER, NEG),
    Connection(BIAS_TOP, BIAS_BASE),
    Connection(BIAS_BASE, VAS),
    Connection(BIAS_TOP, BIAS_COLLECTOR),
    Connection(BIAS_COLLECTOR, DRIVER_N_BASE),
    Connection(VAS, DRIVER_P_BASE),
    Connection(DRIVER_N_EMITTER, DRIVER_P_EMITTER),
    Connection(EN, OUT),
    Connection(EP, OUT),
    Connection(OUT, SPEAKER),
    Connection(OUT, FEEDBACK),
];
const REACTIVE_BRANCHES: [Connection; 8] = [
    Connection(INPUT, SOURCE),
    Connection(FEEDBACK, GROUND),
    Connection(MILLER_IN, VAS),
    Connection(BIAS_TOP, VAS),
    Connection(DRIVER_N_EMITTER, DRIVER_P_EMITTER),
    Connection(OUT, GROUND),
    Connection(OUT, SPEAKER),
    Connection(OUT, FEEDBACK),
];

#[derive(Clone, Debug)]
struct Step {
    fixed: [Linear; FIXED.len()],
    reactive: [Linear; REACTIVE_BRANCHES.len()],
    charge_g: f64,
    linear_matrix: Matrix,
    bias_headroom: f64,
    damp_miller: bool,
    load_g: f64,
    parts: Parts,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Point {
    volts: Voltages,
    current: [f64; REACTIVE_BRANCHES.len()],
    charge: [[f64; 2]; BJTS.len()],
    draw: [f64; 2],
}

struct History<T = f64> {
    current: [T; REACTIVE_BRANCHES.len()],
    transistor: [[T; 2]; BJTS.len()],
}

#[derive(Clone, Copy)]
struct Frame<T = f64> {
    load_current: T,
    injection: T,
}

trait LimitVoltages<T: Number> {
    fn bjt(&mut self, index: usize, model: Bjt, raw: [T; 2]) -> [T; 2];
    fn source(&mut self, node: usize, raw: T, emitter_drop: f64) -> T;
}

impl Step {
    fn new(p: Parts, h: f64, load_g: f64, dc: bool, damp_miller: bool) -> Self {
        let dt = if dc { f64::INFINITY } else { 0.5 * h };
        let resistance = [
            p.input_bias_ohm,
            p.input_emitter_ohm,
            p.input_emitter_ohm,
            68.0,
            68.0,
            1000.0,
            p.bias_top_ohm,
            p.bias_bottom_ohm + p.bias_trim_ohm,
            p.bias_compensation_ohm,
            p.driver_base_ohm,
            p.driver_base_ohm,
            p.driver_bridge_ohm,
            p.emitter_ohm,
            p.emitter_ohm,
            p.coil_damping_ohm,
            p.feedback_ohm,
        ];
        let fixed = std::array::from_fn(|i| Linear::resistor(FIXED[i], resistance[i]));
        // The bias and driver bypasses and junction charge use backward
        // Euler to damp the fast modes. A failed trapezoidal Miller step
        // can restart from the same physical state with shorter BE steps.
        let reactive = [
            Linear::rc(REACTIVE_BRANCHES[0], 0.0, p.input_cap_uf * 1e-06, dt),
            Linear::rc(
                REACTIVE_BRANCHES[1],
                p.feedback_ground_ohm,
                p.feedback_cap_uf * 1e-6,
                dt,
            ),
            if damp_miller {
                #[cfg(feature = "classab-research-solver")]
                let p_miller = p.miller_pf * super::research::build().miller_scale;
                #[cfg(not(feature = "classab-research-solver"))]
                let p_miller = p.miller_pf;
                Linear::damped_cap(REACTIVE_BRANCHES[2], p_miller * 1e-12, dt)
            } else {
                Linear::rc(REACTIVE_BRANCHES[2], 0.0, p.miller_pf * 1e-12, dt)
            },
            Linear::damped_cap(REACTIVE_BRANCHES[3], p.bias_bypass_uf * 1e-06, dt),
            Linear::damped_cap(REACTIVE_BRANCHES[4], p.driver_speedup_uf * 1e-06, dt),
            Linear::rc(REACTIVE_BRANCHES[5], p.zobel_ohm, p.zobel_nf * 1e-09, dt),
            Linear::rl(REACTIVE_BRANCHES[6], 0.008, p.output_coil_uh * 1e-06, dt),
            Linear::rc(REACTIVE_BRANCHES[7], 330.0, 15e-12, dt),
        ];
        let mut linear_matrix = [[0.0; N]; N];
        for item in fixed.iter().chain(&reactive) {
            item.branch.slope(item.branch, &mut linear_matrix, item.g);
        }
        linear_matrix[SPEAKER][SPEAKER] += load_g;
        Self {
            fixed,
            reactive,
            charge_g: 0.5 * dt.recip(),
            linear_matrix,
            bias_headroom: 0.12 + p.vas_ma * 0.001 * 100.0,
            damp_miller,
            load_g,
            parts: p,
        }
    }

    #[inline]
    fn evaluate<T: Number>(
        &self,
        volts: &Voltages<T>,
        history: &History<T>,
        frame: Frame<T>,
        limits: &mut impl LimitVoltages<T>,
    ) -> Evaluation<T> {
        let mut result = Evaluation {
            kcl: [T::ZERO; M],
            charges: [[T::ZERO; 2]; BJTS.len()],
            derivatives: [[T::ZERO; 4]; BJTS.len()],
            bends: [Bend::zero(); BJTS.len()],
            compliance: [T::ZERO; 2],
        };
        result.kcl[SPEAKER] =
            T::splat(self.load_g) * volts[SPEAKER] + frame.load_current - frame.injection;
        for item in &self.fixed {
            item.branch.current(
                &mut result.kcl,
                T::splat(item.g) * item.branch.voltage(volts),
            );
        }
        for (item, history) in self.reactive.iter().zip(history.current) {
            item.branch.current(
                &mut result.kcl,
                T::splat(item.g) * item.branch.voltage(volts) + history,
            );
        }
        for (j, (node, current, resistor)) in [
            (TAIL, self.parts.tail_ma * 0.001, 150.0),
            (BIAS_TOP, self.parts.vas_ma * 0.001, 100.0),
        ]
        .into_iter()
        .enumerate()
        {
            let branch = Connection(POS, node);
            let raw = -branch.voltage(volts);
            let limited = limits.source(node, raw, current * resistor);
            let (i, g) = current_source(-limited, current, resistor);
            branch.current(&mut result.kcl, i + g * (limited - raw));
            result.compliance[j] = g;
        }
        result.bjt::<0>(volts, history, self.charge_g, limits);
        result.bjt::<1>(volts, history, self.charge_g, limits);
        result.bjt::<2>(volts, history, self.charge_g, limits);
        result.bjt::<3>(volts, history, self.charge_g, limits);
        result.bjt::<4>(volts, history, self.charge_g, limits);
        result.bjt::<5>(volts, history, self.charge_g, limits);
        result.bjt::<6>(volts, history, self.charge_g, limits);
        result.bjt::<7>(volts, history, self.charge_g, limits);
        result.bjt::<8>(volts, history, self.charge_g, limits);
        result.bjt::<9>(volts, history, self.charge_g, limits);
        result.bjt::<10>(volts, history, self.charge_g, limits);
        result
    }

    fn jacobian<T: Number>(&self, ev: &Evaluation<T>) -> Matrix<T> {
        let mut a = self.linear_matrix.map(|row| row.map(T::splat));
        a[TAIL][TAIL] += ev.compliance[0];
        a[BIAS_TOP][BIAS_TOP] += ev.compliance[1];
        ev.stamp_bjt::<0>(&mut a);
        ev.stamp_bjt::<1>(&mut a);
        ev.stamp_bjt::<2>(&mut a);
        ev.stamp_bjt::<3>(&mut a);
        ev.stamp_bjt::<4>(&mut a);
        ev.stamp_bjt::<5>(&mut a);
        ev.stamp_bjt::<6>(&mut a);
        ev.stamp_bjt::<7>(&mut a);
        ev.stamp_bjt::<8>(&mut a);
        ev.stamp_bjt::<9>(&mut a);
        ev.stamp_bjt::<10>(&mut a);
        a
    }

    /// BIAS_TOP has one nonlinear branch, the high-side current source.
    /// Near compliance, solve that monotone row for the proposed VAS and
    /// bias voltages. A free nodal prediction can forward-bias this source
    /// by volts, leaving the full Newton solve to unwind an exponential.
    #[inline]
    fn seed_bias_top(&self, volts: &mut Voltages, history: &History) {
        let knee = volts[POS] - self.bias_headroom;
        if volts[BIAS_TOP] > knee + 0.04 {
            self.project_bias_top(volts, history, knee);
        }
    }

    #[cold]
    fn project_bias_top(&self, volts: &mut Voltages, history: &History, knee: f64) {
        let standing = self.parts.vas_ma * 0.001;
        let top = self.fixed[6].g;
        let compensation = self.fixed[8].g;
        let bypass = self.reactive[3].g;
        let g = top + compensation + bypass + components::SOURCE_GO;
        let free =
            (top * volts[BIAS_BASE] + compensation * volts[BIAS_COLLECTOR] + bypass * volts[VAS]
                - history.current[3]
                + standing
                + components::SOURCE_GO * (volts[POS] - 37.0))
                / g;
        // In thermal-voltage units, t + k exp(t) = q. Either q or the
        // log bound starts above the root. A few local Newton corrections
        // leave a small seed error for the full KCL solve to check.
        const VT: f64 = 0.04;
        let k = standing / (g * VT);
        let q = (free - knee) / VT;
        let mut t = q.min((q.max(0.0) / k).ln_1p());
        for _ in 0..3 {
            let e = k * Number::exp(t);
            t -= (t + e - q) / (1.0 + e);
        }
        volts[BIAS_TOP] = knee + VT * t;
    }

    fn solve<const DENSE: bool>(
        &self,
        volts: Voltages,
        state: &Point,
        frame: Frame,
        cap: usize,
        work: &mut Budget,
    ) -> Option<Point> {
        self.solve_limited::<DENSE, false, false>(volts, state, frame, cap, work, false)
            .map(|(point, _)| point)
    }

    fn solve_limited<const DENSE: bool, const CACHE_TRIAL: bool, const RETRY_SLEW: bool>(
        &self,
        volts: Voltages,
        state: &Point,
        frame: Frame,
        cap: usize,
        work: &mut Budget,
        allow_relaxed: bool,
    ) -> Option<(Point, bool)> {
        let history = History {
            current: std::array::from_fn(|i| {
                let item = self.reactive[i];
                item.history(item.branch.voltage(&state.volts), state.current[i])
            }),
            transistor: state.charge.map(|q| q.map(|q| -self.charge_g * q)),
        };
        let guess = JunctionLimits::from(&volts);
        let limits = if guess
            .bjt
            .iter()
            .flatten()
            .chain(&guess.source)
            .all(|v| *v < 0.86)
        {
            guess
        } else {
            JunctionLimits::from(&state.volts)
        };
        let mut a = [[0.0; N]; N];
        let mut reuse = FactorReuse(None);
        let (mut volts, mut limits) = (volts, limits);
        let mut checked_trial = None;
        let mut woke_vas = false;
        let leaving_vas_saturation = self.damp_miller
            && state.volts[VAS] - state.volts[NEG] < 0.12
            && volts[SOURCE] > state.volts[SOURCE];
        let mut reseeded_conducting_vas = false;
        let mut previous_residual = 0.0;
        newton::solve(work, cap, |work, iter, can_correct| {
            let ev = match checked_trial.take() {
                Some(trial) if CACHE_TRIAL => trial,
                _ => {
                    self.seed_bias_top(&mut volts, &history);
                    limits.changed = false;
                    self.evaluate(&volts, &history, frame, &mut limits)
                }
            };
            let strict = !limits.changed && ev.kcl[..N].iter().all(|i| i.abs() < 5e-9);
            if (strict
                || (!limits.changed && !can_correct && allow_relaxed && relaxed_residual(&ev.kcl)))
                && volts[..N].iter().all(|v| v.abs() < 200.0)
            {
                #[cfg(feature = "classab-research-solver")]
                research::accepted(strict, &ev.kcl);
                let current = std::array::from_fn(|i| {
                    let item = self.reactive[i];
                    item.g * item.branch.voltage(&volts) + history.current[i]
                });
                let point = Point {
                    volts,
                    current,
                    charge: ev.charges,
                    draw: [ev.kcl[POS], -ev.kcl[NEG]],
                };
                return Break(Some((point, strict)));
            }
            if !can_correct {
                return Break(None);
            }
            if RETRY_SLEW {
                const RETRY_AT: usize = ITER - SLEW_RETRY_ITER;
                if iter == RETRY_AT - 1 || iter == RETRY_AT {
                    // Reserve the alternate seed for a stalled discharge.
                    // A contracting, unlimited residual can reach the
                    // existing acceptance threshold within the sample cap.
                    let residual = ev.kcl[..N].iter().map(|i| i.abs()).fold(0.0, f64::max);
                    if iter == RETRY_AT && (limits.changed || residual >= 0.5 * previous_residual) {
                        return Break(None);
                    }
                    previous_residual = if limits.changed { 0.0 } else { residual };
                }
            }
            let mut delta: Vector = std::array::from_fn(|i| -ev.kcl[i]);
            let reuse_now =
                !limits.changed && reuse.allowed(|previous| merit(&ev.kcl) < previous * 0.04);
            if DENSE {
                if !super::dk::solve_k(&mut self.jacobian(&ev), &mut delta) {
                    return Break(None);
                }
            } else if reuse_now {
                matrix::reuse(&a, &mut delta);
            } else {
                a = self.jacobian(&ev);
                if !matrix::solve(&mut a, &mut delta) {
                    return Break(None);
                }
            }
            // The second Newton step is usually close enough for a
            // Chebyshev correction. Apply the junction curvature using
            // the same LU and check the complete KCL residual next.
            #[cfg(feature = "classab-research-solver")]
            let curvature = super::research::solver().charge == super::research::Charge::Full;
            #[cfg(not(feature = "classab-research-solver"))]
            let curvature = true;
            if curvature
                && !DENSE
                && !reuse_now
                && !limits.changed
                && (iter == 2 || (self.damp_miller && iter >= 3))
                && ev.compliance.iter().all(|g| *g <= 1e-6)
            {
                let mut displacement = [0.0; M];
                displacement[..N].copy_from_slice(&delta);
                if BJTS
                    .iter()
                    .all(|b| b.be.voltage(&displacement).abs() < 0.015)
                    && delta[VAS].abs() < 6.0
                    && delta[MILLER_IN].abs() < 0.35
                {
                    let mut rhs = ev.curvature(&volts, &displacement, self.charge_g);
                    matrix::reuse(&a, &mut rhs);
                    for (total, second) in delta.iter_mut().zip(rhs) {
                        *total += second;
                    }
                }
            }
            // Near cutoff the Miller node can have a weak pivot. Limit
            // its displacement through the LU response so the other nodes
            // can still move and reduce their residuals.
            const MAX_MILLER_STEP: f64 = 0.22;
            if self.damp_miller && !DENSE && delta[MILLER_IN].abs() > MAX_MILLER_STEP {
                let mut column = [0.0; N];
                column[MILLER_IN] = 1.0;
                matrix::reuse(&a, &mut column);
                let response = column[MILLER_IN];
                if response.is_finite() && response.abs() > 1e-9 {
                    let limit = MAX_MILLER_STEP.copysign(delta[MILLER_IN]);
                    let factor = (delta[MILLER_IN] - limit) / response;
                    for (step, response) in delta.iter_mut().zip(column) {
                        *step -= factor * response;
                    }
                }
            }
            // Keep using the factorization while the junction drops
            // change little and the following residual keeps contracting.
            // Keep the fresh Jacobian for the second, Chebyshev step.
            let reusable = !DENSE
                && iter >= 2
                && !limits.changed
                && delta[MILLER_IN].abs() < 0.001
                && [
                    (EN, DRIVER_N_EMITTER),
                    (EP, DRIVER_P_EMITTER),
                    (DRIVER_N_EMITTER, DRIVER_N_BASE),
                    (DRIVER_P_EMITTER, DRIVER_P_BASE),
                    (BIAS_BASE, VAS),
                ]
                .into_iter()
                .all(|(a, b)| (delta[a] - delta[b]).abs() < 0.001);
            reuse.0 = reusable.then(|| merit(&ev.kcl));
            let next = |scale| {
                let mut trial = volts;
                for (v, dv) in trial.iter_mut().zip(delta) {
                    *v += scale * dv;
                }
                trial
            };
            let mut scale = if self.damp_miller {
                let mut value = 1.0_f64;
                let mut displacement = [0.0; M];
                displacement[..N].copy_from_slice(&delta);
                for transistor in BJTS {
                    for junction in [transistor.be, transistor.bc] {
                        let change = transistor.sign * junction.voltage(&displacement);
                        if change > 0.0 {
                            let old = transistor.sign * junction.voltage(&volts);
                            let new = old + change;
                            let limited = transistor
                                .model
                                .limit(old, new)
                                .max(transistor.model.critical_voltage().min(new));
                            if limited < new {
                                value = value.min((limited - old).max(0.0) / change);
                            }
                        }
                    }
                }
                value.max(1e-4)
            } else {
                1.0_f64
                    .min(6.0 / delta[VAS].abs())
                    .min(0.35 / delta[MILLER_IN].abs())
            };
            if !self.damp_miller && !limits.changed && iter > 10 {
                let before = merit(&ev.kcl);
                for _ in 0..work.remaining().min(3) {
                    let mut trial = next(scale);
                    self.seed_bias_top(&mut trial, &history);
                    let mut trial_limits = if CACHE_TRIAL {
                        limits.clone()
                    } else {
                        JunctionLimits::from(&trial)
                    };
                    let evaluation =
                        work.evaluate(|| self.evaluate(&trial, &history, frame, &mut trial_limits));
                    if let Some(evaluation) = evaluation
                        && !trial_limits.changed
                        && merit(&evaluation.kcl) < before
                        && trial[..N].iter().all(|v| v.abs() < 200.0)
                    {
                        if CACHE_TRIAL {
                            volts = trial;
                            limits = trial_limits;
                            checked_trial = Some(evaluation);
                            return Continue(newton::Next::CheckedTrial);
                        }
                        break;
                    }
                    scale *= 0.5;
                }
            }
            // The VAS pair has a nearly floating base while cut off.
            // Its Newton tangent can cross the conducting branch by
            // volts, even when the requested source barely changed.
            // Seed that branch as a pair and check the full KCL next.
            let below_bias = self.damp_miller
                && !(leaving_vas_saturation && reseeded_conducting_vas)
                && volts[OUT] < 0.0
                && volts[INPUT] < volts[FEEDBACK]
                && volts[VAS_BUFFER] - volts[NEG] > 0.45;
            let wake_vas = self.damp_miller
                && !woke_vas
                && volts[VAS_BUFFER] - volts[NEG] < 0.40
                && delta[MILLER_IN] > 0.18
                && volts[MILLER_IN] + delta[MILLER_IN] - volts[NEG] > 1.05;
            volts = next(scale);
            if below_bias && volts[MILLER_IN] - volts[NEG] < 1.10 {
                // Reapplying this projection during release can undo
                // progress toward a root between conduction and cutoff.
                volts[VAS_BUFFER] = volts[NEG] + 0.66;
                volts[MILLER_IN] = volts[NEG] + 1.25;
                reseeded_conducting_vas = true;
            } else if wake_vas {
                volts[VAS_BUFFER] = volts[NEG] + 0.62;
                volts[MILLER_IN] = volts[NEG] + 1.22;
                woke_vas = true;
            }
            if !volts[..N].iter().all(|v| v.abs() < 200.0) {
                return Break(None);
            }
            Continue(newton::Next::Evaluate)
        })
        .flatten()
    }
}

// Scale by the orders of magnitude of the branch currents. Without this,
// a milliamperes-level VAS error can be masked by the emitter resistor.
fn merit(kcl: &Voltages) -> f64 {
    kcl[..N]
        .iter()
        .enumerate()
        .map(|(node, &i)| {
            let weight = match node {
                SPEAKER | EN | EP | OUT => 1.0,
                DRIVER_N_EMITTER | DRIVER_P_EMITTER => 10.0,
                _ => 40.0,
            };
            (weight * i).powi(2)
        })
        .sum()
}

// Linearize each junction at its own limited voltage. The correction
// J*(actual - limited) in the stamps keeps the update in nodal coordinates.
#[derive(Clone)]
struct JunctionLimits {
    bjt: [[f64; 2]; BJTS.len()],
    source: [f64; 2],
    changed: bool,
}
impl JunctionLimits {
    fn from(volts: &Voltages) -> Self {
        Self {
            bjt: BJTS.map(|q| [q.sign * q.be.voltage(volts), q.sign * q.bc.voltage(volts)]),
            source: [volts[TAIL] - volts[POS], volts[BIAS_TOP] - volts[POS]],
            changed: false,
        }
    }
}

impl LimitVoltages<f64> for JunctionLimits {
    #[inline]
    fn bjt(&mut self, index: usize, model: Bjt, raw: [f64; 2]) -> [f64; 2] {
        let old = self.bjt[index];
        let limited = [model.limit(old[0], raw[0]), model.limit(old[1], raw[1])];
        self.changed |= raw != limited;
        self.bjt[index] = limited;
        limited
    }

    #[inline]
    fn source(&mut self, node: usize, raw: f64, emitter_drop: f64) -> f64 {
        let last = &mut self.source[usize::from(node == BIAS_TOP)];
        let offset = 0.12 + emitter_drop;
        if raw <= -offset {
            *last = raw;
            return raw;
        }
        let shifted = raw + offset;
        let limited = limit_junction(*last + offset, shifted, 0.04, 0.0);
        let limited = if limited == shifted {
            raw
        } else {
            limited - offset
        };
        self.changed |= raw != limited;
        *last = limited;
        limited
    }
}

struct Evaluation<T = f64> {
    kcl: Voltages<T>,
    charges: [[T; 2]; BJTS.len()],
    derivatives: [[T; 4]; BJTS.len()],
    bends: [Bend<T>; BJTS.len()],
    compliance: [T; 2],
}

impl<T: Number> Evaluation<T> {
    #[inline(always)]
    fn bjt<const INDEX: usize>(
        &mut self,
        volts: &Voltages<T>,
        history: &History<T>,
        charge_g: f64,
        limits: &mut impl LimitVoltages<T>,
    ) {
        let q = BJTS[INDEX];
        let sign = T::splat(q.sign);
        let raw = [sign * q.be.voltage(volts), sign * q.bc.voltage(volts)];
        let [be, bc] = limits.bjt(INDEX, q.model, raw);
        let [de, dc] = [raw[0] - be, raw[1] - bc];
        // Production keeps the device constants folded inline.
        #[cfg(feature = "classab-research-solver")]
        let t = if research::full_charge() {
            q.model.eval(be, bc, charge_g)
        } else {
            research::eval_without_charge(q.model, be, bc, charge_g)
        };
        #[cfg(not(feature = "classab-research-solver"))]
        let t = q.model.eval(be, bc, charge_g);
        q.ce.current(
            &mut self.kcl,
            sign * (t.transport + t.d_transport[0] * de + t.d_transport[1] * dc),
        );
        for (j, branch) in [q.be, q.bc].into_iter().enumerate() {
            let history = history.transistor[INDEX][j];
            branch.current(
                &mut self.kcl,
                sign * (t.base[j] + history + t.d_base[j] * [de, dc][j]),
            );
        }
        self.charges[INDEX] = t.charge;
        self.derivatives[INDEX] = [t.d_transport[0], t.d_transport[1], t.d_base[0], t.d_base[1]];
        self.bends[INDEX] = t.bend;
    }
    fn curvature(
        &self,
        volts: &Voltages<T>,
        displacement: &Voltages<T>,
        charge_g: f64,
    ) -> Vector<T> {
        let mut kcl = [T::ZERO; M];
        self.stamp_curvature::<0>(volts, displacement, charge_g, &mut kcl);
        self.stamp_curvature::<1>(volts, displacement, charge_g, &mut kcl);
        self.stamp_curvature::<2>(volts, displacement, charge_g, &mut kcl);
        self.stamp_curvature::<3>(volts, displacement, charge_g, &mut kcl);
        self.stamp_curvature::<4>(volts, displacement, charge_g, &mut kcl);
        self.stamp_curvature::<5>(volts, displacement, charge_g, &mut kcl);
        self.stamp_curvature::<6>(volts, displacement, charge_g, &mut kcl);
        self.stamp_curvature::<7>(volts, displacement, charge_g, &mut kcl);
        self.stamp_curvature::<8>(volts, displacement, charge_g, &mut kcl);
        self.stamp_curvature::<9>(volts, displacement, charge_g, &mut kcl);
        self.stamp_curvature::<10>(volts, displacement, charge_g, &mut kcl);
        std::array::from_fn(|i| kcl[i])
    }

    #[inline(always)]
    fn stamp_curvature<const INDEX: usize>(
        &self,
        volts: &Voltages<T>,
        delta: &Voltages<T>,
        charge_g: f64,
        kcl: &mut Voltages<T>,
    ) {
        let q = BJTS[INDEX];
        let sign = T::splat(q.sign);
        let [be, bc] = [sign * q.be.voltage(volts), sign * q.bc.voltage(volts)];
        let [de, dc] = [sign * q.be.voltage(delta), sign * q.bc.voltage(delta)];
        // The correction runs only when limiting left the evaluated
        // junction voltages unchanged, so the bend is at [be, bc].
        let [transport, base_e, base_c] =
            q.model
                .quadratic_current([be, bc], self.bends[INDEX], [de, dc], charge_g);
        q.ce.current(kcl, -sign * transport);
        q.be.current(kcl, -sign * base_e);
        q.bc.current(kcl, -sign * base_c);
    }
    #[inline(always)]
    fn stamp_bjt<const INDEX: usize>(&self, a: &mut Matrix<T>) {
        let q = BJTS[INDEX];
        let [transport_be, transport_bc, base_be, base_bc] = self.derivatives[INDEX];
        q.ce.slope(q.be, a, transport_be);
        q.ce.slope(q.bc, a, transport_bc);
        q.be.slope(q.be, a, base_be);
        q.bc.slope(q.bc, a, base_bc);
    }
}

/// A rendered estimate may outlive the retry budget. Keep its release
/// state until the electrical histories can restart at modest drive.
#[derive(Clone, Copy, Debug, PartialEq)]
struct OverloadOutput {
    capacitor: f64,
    peak: f64,
    blend: usize,
    estimate: f64,
    strict_frames: usize,
    subrail_frames: usize,
    missed_frames: usize,
    until_normal_retry: u8,
    normal_checks: u8,
    restart_retry: bool,
    reseeded: bool,
}

impl OverloadOutput {
    fn qualified(self) -> bool {
        self.normal_checks == NORMAL_RETRY_PASSES
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Snapshot {
    point: Point,
    load: LoadState,
    supply: Supply,
    rendered: f64,
    damped: bool,
    requested: f64,
    request_step: f64,
    clip_holds: usize,
    overload: bool,
    overload_output: Option<OverloadOutput>,
    recovery: Option<Recovery>,
}

#[derive(Clone, Debug)]
pub(crate) struct FeedbackAmp {
    #[cfg(test)]
    fallback_audit: fallback_audit::FallbackAudit,
    steps: [Step; 3],
    damped_steps: [Step; 3],
    h: f64,
    adaptive: bool,
    feedback_gain: f64,
    point: Point,
    idle: Point,
    rendered: f64,
    damped: bool,
    requested: f64,
    request_step: f64,
    clip_holds: usize,
    overload: bool,
    overload_output: Option<OverloadOutput>,
    recovery: Option<Recovery>,
    fade_len: usize,
    pub(super) stats: super::se_triode::Stats,
    loads: [LoadFit; 3],
    load_state: LoadState,
    trial_load: LoadState,
    retry_load: LoadState,
    supply: Supply,
    chassis_lanes: usize,
    /// Evaluations earlier samples of this callback left unused under the
    /// lane cap, at most [`BORROW_MAX`]. Only steps at a rail draw on it,
    /// and it starts empty each callback ([`Self::begin_callback`]), so a
    /// callback never spends more than its own samples' caps.
    spare: usize,
    /// The lane credit after the last sample, when a lane charges one.
    credit: f64,
    /// Peak source request, released over about 10 ms.
    drive_peak: f64,
    /// Samples since the last credit skip.
    since_skip: usize,
}

impl FeedbackAmp {
    pub(super) fn new(
        parts: Parts,
        load: LoadFit,
        rate: f64,
        chassis_lanes: usize,
    ) -> Result<Self, String> {
        parts.validate()?;
        if !(8_000.0..=6_144_000.0).contains(&rate) || !(1..=2).contains(&chassis_lanes) {
            return Err("invalid feedback amplifier circuit rate or chassis".into());
        }
        let supply = Supply::new(parts.supply);
        let h = rate.recip();
        let [pos, neg] = supply.rail();
        let mut volts = [0.0; M];
        volts[POS] = pos;
        volts[NEG] = -neg;
        volts[TAIL] = 0.9;
        volts[DIFF_E_IN] = 0.62;
        volts[DIFF_E_FB] = 0.62;
        volts[MIRROR_EN] = -neg + 0.135;
        volts[MIRROR_EP] = -neg + 0.135;
        volts[MIRROR] = -neg + 0.75;
        volts[MILLER_IN] = -neg + 1.23;
        volts[VAS_BUFFER] = -neg + 0.62;
        volts[VAS] = -1.25;
        volts[DRIVER_P_BASE] = -1.24;
        volts[DRIVER_P_EMITTER] = -0.61;
        volts[DRIVER_N_BASE] = 1.24;
        volts[DRIVER_N_EMITTER] = 0.61;
        volts[BIAS_COLLECTOR] = 1.25;
        volts[BIAS_TOP] = 1.33;
        volts[BIAS_BASE] = -0.61;
        let hint = Point {
            volts,
            current: [0.0; REACTIVE_BRANCHES.len()],
            charge: [[0.0; 2]; BJTS.len()],
            draw: [0.0; 2],
        };
        // DC charge opens capacitors and shorts the winding through its
        // DCR. The DC load comes from the same fitted analog admittance.
        let load_dc = load.dc_conductance();
        let point = Step::new(parts, h, load_dc, true, false).solve::<false>(
            volts,
            &hint,
            Frame {
                load_current: 0.0,
                injection: 0.0,
            },
            100,
            &mut Budget::new(160),
        );
        let point = point.ok_or("feedback amplifier DC solution failed")?;
        let load_state = load.dc_state(point.volts[SPEAKER]);
        let loads = [
            load.at_step(h)
                .map_err(|_| "invalid feedback amplifier load")?,
            load.at_step(h * 0.5)
                .map_err(|_| "invalid feedback amplifier load")?,
            load.at_step(h * 0.25)
                .map_err(|_| "invalid feedback amplifier load")?,
        ];
        let build_steps = |damped| {
            std::array::from_fn(|i| {
                Step::new(parts, h / (1 << i) as f64, loads[i].g0, false, damped)
            })
        };
        let steps = build_steps(false);
        let damped_steps = build_steps(true);
        Ok(Self {
            #[cfg(test)]
            fallback_audit: Default::default(),
            steps,
            damped_steps,
            h,
            adaptive: super::resample::is_low_tier_rate(rate),
            feedback_gain: 1.0 + parts.feedback_ohm / parts.feedback_ground_ohm,
            point,
            idle: point,
            rendered: 0.0,
            damped: false,
            requested: 0.0,
            request_step: 0.0,
            clip_holds: 0,
            overload: false,
            overload_output: None,
            recovery: None,
            fade_len: Recovery::fade_len(rate),
            stats: Default::default(),
            trial_load: load_state.clone(),
            retry_load: load_state.clone(),
            loads,
            load_state,
            supply,
            chassis_lanes,
            spare: 0,
            credit: f64::INFINITY,
            drive_peak: 0.0,
            since_skip: usize::MAX,
        })
    }

    pub(super) fn new_for_chassis(
        parts: Parts,
        load: &crate::output_stage::Load,
        rate: f64,
        chassis_lanes: usize,
    ) -> Result<Self, String> {
        let load = LoadFit::new(load, 1.0, rate.recip())?;
        Self::new(parts, load, rate, chassis_lanes)
    }

    pub(super) fn snapshot(&self) -> Snapshot {
        Snapshot {
            point: self.point,
            load: self.load_state.clone(),
            supply: self.supply,
            rendered: self.rendered,
            damped: self.damped,
            requested: self.requested,
            request_step: self.request_step,
            clip_holds: self.clip_holds,
            overload: self.overload,
            overload_output: self.overload_output,
            recovery: self.recovery,
        }
    }

    pub(super) fn restore(&mut self, snapshot: &Snapshot) {
        self.point = snapshot.point;
        self.load_state.clone_from(&snapshot.load);
        self.supply = snapshot.supply;
        self.rendered = snapshot.rendered;
        self.damped = snapshot.damped;
        self.requested = snapshot.requested;
        self.request_step = snapshot.request_step;
        self.clip_holds = snapshot.clip_holds;
        self.overload = snapshot.overload;
        self.overload_output = snapshot.overload_output;
        self.recovery = snapshot.recovery;
        self.spare = 0;
        self.credit = f64::INFINITY;
        self.drive_peak = 0.0;
        self.since_skip = usize::MAX;
    }

    pub(super) fn mains_hz(&self) -> f64 {
        self.steps[0].parts.supply.mains_hz
    }

    pub(super) fn held(&self) -> f64 {
        self.rendered / SPEAKER_V
    }

    pub(super) fn set_playback_rate(&mut self, output: f64, circuit: f64) {
        // The adaptive overload steps are tuned for the Low tier solving at
        // or above the output rate. A miss renders the bounded estimate at
        // every ratio: upsampling it stays within the stage's peak bound.
        self.adaptive &= output <= circuit;
    }

    pub(super) fn overload_active(&self) -> bool {
        self.overload
    }

    pub(super) fn overload_rendering(&self) -> bool {
        self.overload_active() || self.overload_output.is_some()
    }

    /// Heavy drive into the rail region, even before the first miss.
    /// Modest clipping tails keep the normal recovery credit.
    #[inline]
    pub(super) fn heavy_rail_drive(
        &self,
        input: f64,
        rails: Option<[f64; 2]>,
        overload_drive: f64,
    ) -> bool {
        input.abs() > overload_drive
            && self.drive_or_output_near_rail(
                safe_source(input * DRIVE_V),
                rails.unwrap_or_else(|| self.rail()),
            )
    }

    pub(super) fn adaptive_overload(&self) -> bool {
        self.adaptive
    }

    pub(super) fn normal_retry_due(&self) -> bool {
        self.overload_output
            .is_some_and(|state| !state.qualified() && state.until_normal_retry == 0)
    }

    /// Start a callback with an empty borrowing ledger.
    #[inline]
    pub(super) fn begin_callback(&mut self) {
        self.spare = 0;
    }

    #[cfg(test)]
    pub(super) fn borrow_ledger(&self) -> usize {
        self.spare
    }

    pub(super) fn lane_cap(&self) -> usize {
        if self.overload_active() && self.adaptive {
            OVERLOAD_ITER
        } else {
            ITER
        }
    }

    #[inline]
    pub(super) fn spend_credit(&mut self, credit: f64, evaluations: usize) -> f64 {
        self.credit = self.charge(credit, evaluations);
        self.credit
    }

    #[inline]
    fn charge(&self, credit: f64, evaluations: usize) -> f64 {
        let evaluations = evaluations as f64;
        // A full solve restores the normal iteration cap. Fast steps
        // can still be expensive while the bounded renderer is in use.
        let recovering = self.overload_rendering()
            && (self.request_step > FAST_RAIL_STEP
                || !self.overload_output.is_some_and(OverloadOutput::qualified));
        // The overload spend is tuned for the Low tier rates.
        if recovering && self.adaptive {
            let rails = [self.point.volts[POS], -self.point.volts[NEG]];
            let peak = self
                .overload_output
                .map_or(self.requested.abs(), |state| state.peak);
            if peak > DRIVE_V && self.drive_near_rail(peak, rails) {
                // Rail work can exhaust the reserve before the first
                // failed solve. Bound the spend without arming retries.
                return credit.min(RAIL_RESERVE) - 2.75 * evaluations;
            }
        } else if self.damped && self.adaptive && self.request_step >= CLIP_SOURCE_STEP {
            // Limit fast damped rail solves before the first miss.
            return credit.min(RAIL_RESERVE) - 2.0 * evaluations;
        }
        // A released source can pay for ordinary solves while they
        // qualify the exit, even if the overload latch is still set.
        credit - evaluations
    }

    pub(super) fn tick_normalized(
        &mut self,
        input: f64,
        external: Option<[f64; 2]>,
        cap: usize,
        work_limit: usize,
    ) -> (Option<f64>, usize, bool) {
        let input = safe_source(input * DRIVE_V);
        let rails = external.unwrap_or_else(|| self.rail());
        #[cfg(feature = "classab-research-solver")]
        let research = super::research::solver();
        #[cfg(feature = "classab-research-solver")]
        let cap = research
            .ceiling
            .unwrap_or_else(|| self.sample_cap(input, rails, cap));
        #[cfg(not(feature = "classab-research-solver"))]
        let cap = self.sample_cap(input, rails, cap);
        let cap = cap.min(work_limit);
        #[cfg(feature = "classab-research-solver")]
        let before = self.stats.held;
        #[cfg(feature = "classab-research-solver")]
        if research.sync_rails && external.is_none() {
            return self.research_sync_rails(input, cap);
        }
        let (output, used, damped) =
            self.tick_at_with_limit::<false>(input, rails, 0.0, cap, work_limit);
        if external.is_none() {
            self.advance_local_supply();
        }
        #[cfg(feature = "classab-research-solver")]
        if research.trace {
            let status = u8::from(self.stats.held != before);
            self.research_log(input, rails, output.unwrap_or(self.rendered), used, status);
        }
        (output.map(|v| v / SPEAKER_V), used, damped)
    }

    pub(super) fn skipped(&mut self, input: f64, external: Option<[f64; 2]>) -> f64 {
        let input = safe_source(input * DRIVE_V);
        let rails = external.unwrap_or_else(|| self.rail());
        #[cfg(test)]
        self.fallback_audit.record(true);
        self.since_skip = 0;
        let hold = self.can_hold_clip(input, rails);
        self.prepare_overload_output(input, rails);
        // A skip after recent rail drive would otherwise start a recovery
        // fade inside a clipping waveform.
        let output = if self.overload_rendering()
            || self.recent_rail_drive(rails)
            || self.drive_or_output_near_rail(input, rails)
        {
            // Budget exhaustion can need a clipped render before a
            // failed solve. It does not arm the solver's retry latch.
            self.render_overload(None, input, rails)
        } else if hold {
            self.clip_holds += 1;
            self.rendered
        } else {
            self.begin_recovery();
            self.render_recovery(None)
        };
        self.count_clip(rails);
        self.remember_request(input);
        if external.is_none() {
            self.advance_local_supply();
        }
        #[cfg(feature = "classab-research-solver")]
        if super::research::solver().trace {
            self.research_log(input, rails, output, 0, 2);
        }
        output / SPEAKER_V
    }

    pub(super) fn rail(&self) -> [f64; 2] {
        self.supply.rail()
    }

    #[cfg(test)]
    pub(super) fn mains_phase(&self) -> f64 {
        self.supply.phase()
    }

    pub(super) fn draw(&self) -> ([f64; 2], [f64; 2]) {
        (self.point.draw, self.idle.draw)
    }

    // The shared chassis owns one rectifier in the left lane. Only the
    // signal and load histories affect the right lane's next solve.
    pub(super) fn same_signal_state(&self, other: &Self) -> bool {
        #[cfg(test)]
        if self.fallback_audit != other.fallback_audit {
            return false;
        }
        self.point == other.point
            && self.load_state == other.load_state
            && self.rendered == other.rendered
            && self.damped == other.damped
            && self.requested == other.requested
            && self.request_step == other.request_step
            && self.clip_holds == other.clip_holds
            && self.overload == other.overload
            && self.overload_output == other.overload_output
            && self.recovery == other.recovery
            && self.spare == other.spare
            && self.credit.to_bits() == other.credit.to_bits()
            && self.drive_peak == other.drive_peak
            && self.since_skip == other.since_skip
    }

    pub(super) fn copy_signal_state(&mut self, other: &Self) {
        self.point = other.point;
        self.load_state.clone_from(&other.load_state);
        self.rendered = other.rendered;
        self.damped = other.damped;
        self.requested = other.requested;
        self.request_step = other.request_step;
        self.clip_holds = other.clip_holds;
        self.overload = other.overload;
        self.overload_output = other.overload_output;
        self.recovery = other.recovery;
        self.stats = other.stats;
        self.spare = other.spare;
        self.credit = other.credit;
        self.drive_peak = other.drive_peak;
        self.since_skip = other.since_skip;
        #[cfg(test)]
        {
            self.fallback_audit = other.fallback_audit;
        }
    }

    /// The chassis rectifier this lane owns and its solver step, for a
    /// caller that advances the shared rail itself.
    pub(super) fn supply_mut(&mut self) -> (&mut Supply, f64) {
        (&mut self.supply, self.h)
    }

    pub(super) fn advance_supply(&mut self, draw: [f64; 2]) {
        self.supply.advance(draw, self.h);
    }

    #[cfg(test)]
    pub(super) fn reset(&mut self) {
        self.reset_circuit();
        self.rendered = 0.0;
        self.recovery = None;
    }

    fn reset_circuit(&mut self) {
        self.point = self.idle;
        self.damped = false;
        self.clip_holds = 0;
        self.overload = false;
        self.overload_output = None;
        self.loads[0].reset_dc_state(&mut self.load_state, self.idle.volts[SPEAKER]);
    }

    #[cfg(test)]
    pub(super) fn tick(
        &mut self,
        input: f64,
        external: Option<[f64; 2]>,
        cap: usize,
    ) -> (Option<f64>, usize) {
        let result =
            self.tick_at::<false>(input, external.unwrap_or_else(|| self.rail()), 0.0, cap);
        if external.is_none() {
            self.advance_local_supply();
        }
        result
    }

    fn advance_local_supply(&mut self) {
        let (draw, idle) = self.draw();
        self.advance_supply(std::array::from_fn(|i| {
            draw[i] + idle[i] * (self.chassis_lanes - 1) as f64
        }));
    }

    #[cfg(test)]
    pub(super) fn tick_at<const DENSE: bool>(
        &mut self,
        input: f64,
        rails: [f64; 2],
        injection: f64,
        cap: usize,
    ) -> (Option<f64>, usize) {
        let (output, used, _) =
            self.tick_at_with_limit::<DENSE>(input, rails, injection, cap, usize::MAX);
        (output, used)
    }

    fn tick_at_with_limit<const DENSE: bool>(
        &mut self,
        input: f64,
        rails: [f64; 2],
        injection: f64,
        cap: usize,
        work_limit: usize,
    ) -> (Option<f64>, usize, bool) {
        let input = safe_source(input);
        if work_limit != usize::MAX {
            // The lane's overload limit is engaged: its per-callback work
            // bound wins. Borrow only from what later samples leave unused.
            self.spare = 0;
        }
        if cap == 0 {
            return (None, 0, false);
        }
        #[cfg(feature = "classab-research-solver")]
        if super::research::solver().accepted {
            return self.research_accepted::<DENSE>(input, rails, injection, cap);
        }
        let normal_retry = if self.overload_output.is_some() {
            let due = !DENSE && cap >= OVERLOAD_ITER && self.normal_retry_due();
            self.prepare_overload_output(input, rails);
            due
        } else {
            false
        };
        let drive = self
            .recovery
            .as_ref()
            .map_or(input, |recovery| recovery.drive(input, self.fade_len));
        let (solved, used, damped) = if normal_retry {
            self.retry_normal(drive, rails, injection, work_limit)
        } else {
            self.solve_frame_from::<DENSE, false>(drive, rails, injection, cap, None)
        };
        let output = self.finish_frame(solved, used, input, rails);
        self.remember_request(input);
        (Some(output), used, damped)
    }

    #[cold]
    fn retry_normal(
        &mut self,
        input: f64,
        rails: [f64; 2],
        injection: f64,
        work_limit: usize,
    ) -> (Option<f64>, usize, bool) {
        let state = self.overload_output.expect("scheduled normal retry");
        let restart = state.restart_retry && self.release_drive(state.peak, rails);
        let previous = (self.point, self.damped, self.clip_holds);
        if restart {
            // Test the ordinary predictor from quiescent companions if
            // a full-budget attempt on the last checked point failed.
            // Keep the old electrical state until the new solve commits.
            std::mem::swap(&mut self.load_state, &mut self.retry_load);
            self.point = self.idle;
            self.damped = false;
            self.clip_holds = 0;
            self.loads[0].reset_dc_state(&mut self.load_state, self.idle.volts[SPEAKER]);
        }
        let overload = std::mem::take(&mut self.overload);
        let cap = self.sample_cap(input, rails, ITER).min(work_limit);
        let (solved, used, damped) =
            self.solve_frame_from::<false, true>(input, rails, injection, cap, None);
        if solved.is_none() && restart {
            (self.point, self.damped, self.clip_holds) = previous;
            std::mem::swap(&mut self.load_state, &mut self.retry_load);
        }

        let mut state = self
            .overload_output
            .expect("normal retry keeps the renderer");
        state.until_normal_retry = NORMAL_RETRY_INTERVAL - 1;
        state.restart_retry = solved.is_none() && !restart;
        if solved.is_some() {
            // A full-tolerance commit qualifies even if the output is
            // clipping. The reduced solver and its credit debt cannot
            // invalidate the full solver's result between these probes.
            state.normal_checks += 1;
            if restart {
                state.reseeded = true;
                state.missed_frames = 0;
                state.blend = state.blend.max(self.fade_len);
            }
        } else {
            state.normal_checks = 0;
        }
        self.overload = overload && state.normal_checks < NORMAL_RETRY_PASSES;
        self.overload_output = Some(state);
        (solved, used, damped)
    }

    #[inline]
    fn finish_frame(
        &mut self,
        solved: Option<f64>,
        used: usize,
        input: f64,
        rails: [f64; 2],
    ) -> f64 {
        #[cfg(test)]
        self.fallback_audit.record(
            solved.is_none()
                || self.overload_output.is_some_and(|state| state.blend > 0)
                || self.recovery.is_some(),
        );
        let output = self.finish_solved(solved, used, input, rails);
        self.count_clip(rails);
        output
    }

    /// Counts an output sample at the clip ([`super::se_triode::Stats::clipped`]).
    #[inline]
    fn count_clip(&mut self, rails: [f64; 2]) {
        if self.overload_rendering() || self.output_near_rail(rails) {
            self.stats.clipped += 1;
        }
    }

    fn finish_solved(
        &mut self,
        solved: Option<f64>,
        used: usize,
        input: f64,
        rails: [f64; 2],
    ) -> f64 {
        self.stats.iters += used as u64;
        self.stats.max_iter = self.stats.max_iter.max(used);
        self.spare = (self.spare + self.lane_cap())
            .saturating_sub(used)
            .min(BORROW_MAX);
        if let Some(output) = solved {
            if self.overload_output.is_some() {
                return self.render_overload(Some(output), input, rails);
            }
            let clean = output - self.idle.volts[SPEAKER];
            if self.recovery.is_none() {
                self.rendered = clean;
                clean
            } else {
                self.render_recovery(Some(clean))
            }
        } else {
            self.finish_miss(input, rails)
        }
    }

    #[cold]
    fn finish_miss(&mut self, input: f64, rails: [f64; 2]) -> f64 {
        self.stats.held += 1;
        if !self.overload && self.drive_or_output_near_rail(input, rails) {
            self.overload = true;
            if let Some(state) = &mut self.overload_output {
                state.normal_checks = 0;
            }
        }
        // As for a skip: a miss after recent rail drive (often the release
        // step itself) would otherwise start a recovery fade.
        if self.overload_rendering() || self.recent_rail_drive(rails) {
            return self.render_overload(None, input, rails);
        }
        if self.can_hold_clip(input, rails) {
            self.clip_holds += 1;
            if self.recovery.is_some() {
                return self
                    .render_recovery(Some(self.point.volts[SPEAKER] - self.idle.volts[SPEAKER]));
            }
            return self.rendered;
        }
        self.begin_recovery();
        self.render_recovery(None)
    }

    /// The source drove the rail within about the last 10 ms, or the
    /// last committed sample was on the clip companion.
    fn recent_rail_drive(&self, rails: [f64; 2]) -> bool {
        self.damped || self.drive_near_rail(self.drive_peak, rails)
    }

    fn drive_or_output_near_rail(&self, input: f64, rails: [f64; 2]) -> bool {
        self.drive_near_rail(input.abs().max(self.requested.abs()), rails)
            || self.output_near_rail(rails)
    }

    fn output_near_rail(&self, rails: [f64; 2]) -> bool {
        self.point.volts[OUT] > 0.88 * rails[0] || self.point.volts[OUT] < -0.88 * rails[1]
    }

    fn drive_near_rail(&self, peak: f64, rails: [f64; 2]) -> bool {
        peak * self.feedback_gain >= 0.88 * rails[0].min(rails[1])
    }

    fn release_drive(&self, peak: f64, rails: [f64; 2]) -> bool {
        peak <= DRIVE_V || !self.drive_near_rail(peak, rails)
    }

    fn record_checked_solve(&mut self, strict: bool) {
        if let Some(state) = &mut self.overload_output {
            if strict {
                state.strict_frames = state.strict_frames.saturating_add(1);
                state.subrail_frames = state.subrail_frames.saturating_add(1);
            } else {
                state.strict_frames = 0;
                state.subrail_frames = 0;
            }
        }
    }

    #[cold]
    fn prepare_overload_output(&mut self, input: f64, rails: [f64; 2]) {
        let Some(mut state) = self.overload_output else {
            return;
        };
        // A peak follower and a run of checked sub-rail frames distinguish
        // an ordinary tail from a zero crossing inside a clipping burst.
        // Rail proximity determines when to reseed the electrical histories.
        state.peak = input.abs().max(state.peak * (1.0 - 3_300.0 * self.h));
        state.until_normal_retry = state.until_normal_retry.saturating_sub(1);
        let released = self.release_drive(state.peak, rails);
        // A long gap can leave stale charge in the companions. Let
        // ordinary solves stabilize before reseeding at low drive.
        let stale = state.missed_frames >= 3 * self.fade_len;
        let aligned_clip = stale && state.qualified();
        if !released {
            state.subrail_frames = 0;
        }
        let settled_clip =
            aligned_clip && state.strict_frames >= 8 * self.fade_len && input.abs() < RELEASE_DRIVE;
        if !state.reseeded
            && (state.peak < RELEASE_DRIVE
                || state.subrail_frames >= 2 * self.fade_len
                || settled_clip)
        {
            // Restart the capacitor and load histories once the burst has
            // released. Keep the rail clock and crossfade from the render.
            let overload = self.overload;
            self.reset_circuit();
            self.overload = overload;
            state.reseeded = true;
            state.missed_frames = 0;
            state.blend = self.fade_len;
        }
        self.overload_output = Some(state);
    }

    fn estimate_overload(&self, state: OverloadOutput, input: f64, rails: [f64; 2]) -> f64 {
        let capacitor_mix = ((state.peak - RELEASE_DRIVE) / 0.9).clamp(0.0, 1.0);
        let demand = (input + capacitor_mix * state.capacitor) * self.feedback_gain;
        let [min, max] = Self::overload_bounds(rails);
        demand.clamp(min, max)
    }

    fn overload_bounds(rails: [f64; 2]) -> [f64; 2] {
        [-(rails[1] - 2.4).max(0.0), (rails[0] - 2.4).max(0.0)]
    }

    #[cold]
    fn render_overload(&mut self, solved: Option<f64>, input: f64, rails: [f64; 2]) -> f64 {
        let input = self
            .recovery
            .as_ref()
            .map_or(input, |r| r.drive(input, self.fade_len));
        let state = self.overload_output;
        let previous = &self.point.volts;
        let mut next = state.unwrap_or(OverloadOutput {
            capacitor: previous[INPUT] - previous[SOURCE],
            peak: input.abs().max(self.requested.abs()),
            blend: self.fade_len,
            estimate: 0.0,
            strict_frames: 0,
            subrail_frames: 0,
            missed_frames: 0,
            until_normal_retry: NORMAL_RETRY_INTERVAL - 1,
            normal_checks: 0,
            restart_retry: false,
            reseeded: false,
        });
        if solved.is_none() {
            next.strict_frames = 0;
            next.subrail_frames = 0;
            next.missed_frames = next.missed_frames.saturating_add(1);
            if self.drive_near_rail(next.peak, rails) {
                next.reseeded = false;
            }
        }
        let mut last_estimate = state.map(|state| state.estimate);
        if solved.is_none() && next.blend == 0 {
            if !next.reseeded {
                next.capacitor = previous[INPUT] - previous[SOURCE];
                last_estimate = None;
            }
            next.blend = self.fade_len;
        }
        let estimate = self.estimate_overload(next, input, rails);
        let last_estimate =
            last_estimate.unwrap_or_else(|| self.estimate_overload(next, self.requested, rails));
        let predicted = self.rendered + self.idle.volts[SPEAKER] + (estimate - last_estimate);
        let max_correction = SPEAKER_V / self.fade_len as f64;
        let credit_short = self.since_skip <= CREDIT_SHORT_FADES * self.fade_len;
        let rendered = match solved {
            Some(_) if credit_short => {
                // Stay on the estimate until the lane keeps its credit.
                next.blend = next.blend.max(1);
                let correction = (estimate - predicted) / self.fade_len as f64;
                predicted + correction.clamp(-max_correction, max_correction)
            }
            Some(output) if next.blend > 0 => {
                // Follow the signal estimate from the sample actually heard.
                // Limit the correction even at the end of an interrupted fade.
                let difference = output - predicted;
                if next.blend == 1 && difference.abs() <= max_correction {
                    next.blend = 0;
                    output
                } else {
                    let correction = difference / next.blend as f64;
                    next.blend = (next.blend - 1).max(1);
                    predicted + correction.clamp(-max_correction, max_correction)
                }
            }
            Some(output) => output,
            None => {
                // Missing frames keep the crossfade's place. Remove its
                // offset gently while following the clipped signal.
                let correction = (estimate - predicted) / self.fade_len as f64;
                predicted + correction.clamp(-max_correction, max_correction)
            }
        };
        // The transported correction can carry charge from a previous
        // sample. Keep it within the estimate or checked solve's bounds.
        let [mut min, mut max] = Self::overload_bounds(rails);
        if let Some(output) = solved {
            min = min.min(output);
            max = max.max(output);
        }
        let rendered = rendered.clamp(min, max);
        next.estimate = estimate;
        self.overload_output =
            (next.blend != 0 || self.overload_active() || !next.reseeded).then_some(next);
        self.render_recovery(Some(rendered - self.idle.volts[SPEAKER]))
    }

    fn begin_recovery(&mut self) {
        // The rectifier retains its phase and charge; the next sample
        // starts with quiescent draw and cleared signal histories.
        self.reset_circuit();
        self.recovery = Some(Recovery::begin(self.recovery, self.rendered, self.fade_len));
    }

    fn render_recovery(&mut self, clean: Option<f64>) -> f64 {
        let output = Recovery::render(&mut self.recovery, clean, self.fade_len);
        self.rendered = output;
        self.rendered
    }

    #[inline]
    fn slow_request(&self, input: f64) -> bool {
        self.request_step < CLIP_SOURCE_STEP && (input - self.requested).abs() < CLIP_SOURCE_STEP
    }

    #[inline]
    fn remember_request(&mut self, input: f64) {
        self.request_step = (input - self.requested).abs();
        self.requested = input;
        self.drive_peak = input
            .abs()
            .max(self.drive_peak * (1.0 - DRIVE_PEAK_RELEASE * self.h));
        self.since_skip = self.since_skip.saturating_add(1);
    }

    /// A short miss while the output is already on a rail can retain the
    /// last checked point. Keep the rail clock running and retry on the
    /// next sample. A prolonged miss or a fast-moving input uses recovery.
    fn can_hold_clip(&self, input: f64, rails: [f64; 2]) -> bool {
        if !self.slow_request(input) {
            return self.clip_holds == 0 && self.recovery.is_none() && self.near_rail(input, rails);
        }
        let duration = if self.on_rail(input, rails) {
            3 * self.fade_len
        } else {
            self.fade_len / 2
        };
        self.clip_holds < duration
    }

    fn on_rail(&self, input: f64, rails: [f64; 2]) -> bool {
        let out = self.point.volts[OUT];
        let demand = input * self.feedback_gain;
        (out > rails[0] - 4.0 && demand > rails[0] - 6.0)
            || (out < -rails[1] + 4.0 && demand < -rails[1] + 6.0)
    }

    fn near_rail(&self, input: f64, rails: [f64; 2]) -> bool {
        let p = &self.point.volts;
        let gain = self.feedback_gain;
        let change = input - p[SOURCE];
        let demand = (p[INPUT] + change) * gain;
        // Keep the damped companion for the first frame after clipped
        // drive releases quickly. Later frames follow their own rails.
        p[OUT] > 0.88 * rails[0]
            || p[OUT] < -0.88 * rails[1]
            || demand > 0.88 * rails[0]
            || demand < -0.88 * rails[1]
            || gain * input > rails[0] - 4.5
            || gain * input < -rails[1] + 4.5
            || (self.damped
                && self.requested.abs() > p[SOURCE].abs() + 0.001
                && change.abs() > 0.06)
    }

    /// A slowly driven rail transition can take extra junction-limited
    /// corrections. Keep a fixed ceiling and charge every correction to
    /// the lane credit. Fast source steps use the ordinary ceiling.
    fn sample_cap(&self, input: f64, rails: [f64; 2], cap: usize) -> usize {
        let v = &self.point.volts;
        if cap == ITER
            && !self.overload
            && self.slow_request(input)
            && (v[OUT] > 0.75 * rails[0] || v[OUT] < -0.75 * rails[1])
        {
            if self.clip_holds == 0 { CLIP_ITER } else { 24 }
        } else {
            cap
        }
    }

    /// Seed the degenerated differential pair from the imposed base
    /// voltages and its tail current before taking a large rail step.
    fn seed_differential_pair(volts: &mut Voltages, step: &Step) {
        let tail = step.parts.tail_ma * 0.001;
        let re = step.parts.input_emitter_ohm;
        let vt = SMALL_P.thermal_voltage();
        let re_i = re * tail;
        let difference = volts[FEEDBACK] - volts[INPUT];
        let demand = difference.abs();
        let mut d = demand / (vt + 0.5 * re_i);
        for _ in 0..5 {
            let e = (-d).exp();
            let sum = 1.0 + e;
            let f = vt * d + re_i * (1.0 - e) / sum - demand;
            let g = vt + 2.0 * re_i * e / (sum * sum);
            d = (d - f / g).max(0.0);
        }
        let off = tail / (1.0 + d.exp());
        let input_current = if difference >= 0.0 { tail - off } else { off };
        let feedback = tail - input_current;
        let vi = volts[INPUT]
            + input_current * re
            + SMALL_P.forward_voltage(
                input_current,
                volts[INPUT] - volts[MILLER_IN],
                step.charge_g,
            );
        let vf = volts[FEEDBACK]
            + feedback * re
            + SMALL_P.forward_voltage(feedback, volts[FEEDBACK] - volts[MIRROR], step.charge_g);
        let tail_v = vi + (vf - vi) * (feedback / tail);
        volts[TAIL] = tail_v;
        volts[DIFF_E_IN] = tail_v - input_current * re;
        volts[DIFF_E_FB] = tail_v - feedback * re;
        let mirror_e = volts[NEG] + 68.0 * feedback;
        volts[MIRROR] = mirror_e + SMALL_N.forward_voltage(feedback, 0.0, step.charge_g);
        volts[MIRROR_EP] = mirror_e;
        volts[MIRROR_EN] = mirror_e;
    }

    /// Seed the Newton solve from the linearized differential pair and
    /// Miller current. Use the speaker and Zobel companions to estimate
    /// output current, then invert the active follower junctions.
    /// The nodal residual still decides whether the frame is accepted.
    fn predict(&self, input: f64, rails: [f64; 2], injection: f64, load_j: f64) -> Voltages {
        self.predict_with::<false, false>(
            input,
            rails,
            Frame {
                load_current: load_j,
                injection,
            },
            &self.steps[0],
            &self.point,
            0.0,
        )
    }

    fn predict_with<const CLIPPED: bool, const SLEW: bool>(
        &self,
        input: f64,
        rails: [f64; 2],
        frame: Frame,
        step: &Step,
        point: &Point,
        slew_target: f64,
    ) -> Voltages {
        let Frame {
            load_current: load_j,
            injection,
        } = frame;
        let mut volts = point.volts;
        let delta_source = input - point.volts[SOURCE];
        let d_neg = -rails[1] - point.volts[NEG];
        let parts = self.steps[0].parts;
        let gain = self.feedback_gain;
        // The emitter-follower inverse below assumes forward-active
        // junctions. In saturation it can move the driver and bias
        // voltages further from their actual state every sample. Reuse
        // the last physical point for small changes near a rail.
        let output = volts[OUT];
        let previous_error = volts[INPUT] - volts[FEEDBACK];
        let error = previous_error + delta_source;
        if (output > 0.8 * rails[0] && error > 0.08 && previous_error > 0.05)
            || (output < -0.8 * rails[1] && error < -0.08 && previous_error < -0.05)
        {
            let share = (0.5 - 2.5 * (volts[INPUT] - volts[FEEDBACK])).clamp(0.0, 1.0);
            let emitter_shift = share * delta_source;
            for node in [DIFF_E_IN, DIFF_E_FB, TAIL] {
                volts[node] += emitter_shift;
            }
            volts[INPUT] += delta_source;
            volts[SOURCE] = input;
            volts[POS] = rails[0];
            volts[NEG] = -rails[1];
            return volts;
        }
        let gm = (parts.input_emitter_ohm + 0.052 / (parts.tail_ma * 0.001)).recip();
        let miller = step.reactive[2];
        let dv = (gm * delta_source + miller.g * d_neg - (1.0 - miller.next_i) * point.current[2])
            / (miller.g + gm / gain);
        // The driver and emitter resistors need voltage even in clipping.
        // This limits the initial guess. The accepted swing follows KCL.
        let negative = if CLIPPED {
            2.4_f64.min(0.2 * rails[1])
        } else {
            0.0
        };
        let positive = if CLIPPED {
            (1.8 + 0.1 * parts.vas_ma).min(0.2 * rails[0])
        } else {
            0.0
        };
        let dv = if CLIPPED {
            let feedback_error = point.volts[INPUT] - point.volts[FEEDBACK];
            let previous_overdrive = if point.volts[OUT].abs() > 0.8 * rails[0].min(rails[1]) {
                feedback_error
            } else {
                0.0
            };
            dv + gm * previous_overdrive / (miller.g + gm / gain)
        } else {
            dv
        };
        let target = if SLEW {
            slew_target
        } else {
            point.volts[OUT] + dv
        };
        let target = target.clamp(-rails[1] + negative, rails[0] - positive);
        let dv = target - point.volts[OUT];
        for node in OUTPUT_STACK {
            volts[node] += dv;
        }
        for node in [MIRROR_EN, MIRROR_EP, MIRROR, MILLER_IN, VAS_BUFFER] {
            volts[node] += d_neg;
        }
        volts[INPUT] += delta_source;
        volts[FEEDBACK] += dv / gain;
        volts[DIFF_E_IN] += delta_source;
        volts[DIFF_E_FB] += dv / gain;
        volts[TAIL] += 0.5 * (delta_source + dv / gain);
        let [old_out, old_n, old_p] = [
            point.volts[OUT],
            point.volts[DRIVER_N_EMITTER],
            point.volts[DRIVER_P_EMITTER],
        ];
        let coil = step.reactive[6];
        let coil_g = coil.g + parts.coil_damping_ohm.recip();
        let coil_j = coil.history(coil.branch.voltage(&point.volts), point.current[6]);

        let load_g = step.load_g;
        volts[SPEAKER] = (coil_g * target + coil_j - load_j + injection) / (coil_g + load_g);
        let zobel = step.reactive[5];
        let load = (load_g * volts[SPEAKER] + load_j - injection)
            + zobel.g * target
            + zobel.history(old_out, point.current[5]);
        let sign = if load >= 0.0 { 1.0 } else { -1.0 };
        let (active_em, active_d, inactive_em, inactive_d, power, driver, collector) = if sign > 0.0
        {
            (
                EN,
                DRIVER_N_EMITTER,
                EP,
                DRIVER_P_EMITTER,
                POWER_N,
                DRIVER_N,
                rails[0],
            )
        } else {
            (
                EP,
                DRIVER_P_EMITTER,
                EN,
                DRIVER_N_EMITTER,
                POWER_P,
                DRIVER_P,
                -rails[1],
            )
        };
        let iq = ((self.idle.volts[EN] - self.idle.volts[OUT]) / parts.emitter_ohm).max(1e-4);
        let inactive_i = iq * iq / (iq + load.abs());
        let active_i = load.abs() + inactive_i;
        volts[active_em] = target + sign * parts.emitter_ohm * active_i;
        volts[inactive_em] = target - sign * parts.emitter_ohm * inactive_i;
        let headroom = sign * (collector - volts[active_em]);
        let vbe = power.forward_voltage(active_i, headroom, step.charge_g);
        let driver_gap = old_n - old_p;
        let active_v = volts[active_em] + sign * vbe;
        let active_shift = active_v - volts[active_d];
        for node in [
            DRIVER_N_BASE,
            DRIVER_P_BASE,
            DRIVER_N_EMITTER,
            DRIVER_P_EMITTER,
            BIAS_BASE,
            BIAS_TOP,
            BIAS_COLLECTOR,
            VAS,
        ] {
            volts[node] += active_shift;
        }
        volts[inactive_d] = active_v - sign * driver_gap;
        let base = if sign > 0.0 {
            DRIVER_N_BASE
        } else {
            DRIVER_P_BASE
        };
        let active_ib = active_i / power.gain(headroom, active_i);
        let driver_i = active_ib + driver_gap.max(0.0) / parts.driver_bridge_ohm;
        let base_v = active_v
            + sign * driver.forward_voltage(driver_i, sign * (collector - active_v), step.charge_g);
        let base_shift = base_v - volts[base];
        for node in [
            DRIVER_N_BASE,
            DRIVER_P_BASE,
            BIAS_BASE,
            BIAS_TOP,
            BIAS_COLLECTOR,
            VAS,
        ] {
            volts[node] += base_shift;
        }
        volts[SOURCE] = input;
        volts[POS] = rails[0];
        volts[NEG] = -rails[1];
        volts
    }

    fn shift_output_guess(&self, volts: &mut Voltages, shift: f64) {
        for node in OUTPUT_STACK {
            volts[node] += shift;
        }
        volts[FEEDBACK] += shift / self.feedback_gain;
    }

    fn seed_conducting_vas(&self, volts: &mut Voltages) {
        let rail_change = volts[NEG] - self.idle.volts[NEG];
        volts[VAS_BUFFER] = self.idle.volts[VAS_BUFFER] + rail_change;
        volts[MILLER_IN] = self.idle.volts[MILLER_IN] + rail_change;
    }

    /// Predict the nodal voltages for a rail transition. SOURCE is the
    /// requested voltage throughout the solve. The predictor changes only
    /// the initial guess at the circuit's free nodes.
    fn predict_damped(
        &self,
        input: f64,
        rails: [f64; 2],
        injection: f64,
        load_j: f64,
        level: usize,
        point: &Point,
    ) -> Voltages {
        let primary = &self.damped_steps[level];
        let frame = Frame {
            load_current: load_j,
            injection,
        };
        let free = || {
            self.predict_with::<false, false>(input, rails, frame, &self.steps[level], point, 0.0)
        };
        let change = input - point.volts[SOURCE];
        let prev = &point.volts;
        let old_headroom = prev[VAS] - prev[NEG];
        let error = prev[INPUT] - prev[FEEDBACK];
        let predicted_error = error + change;
        // Rail and load motion are small once the output stage has saturated.
        // Keep the last junction drops and translate their rail references.
        let same_low_rail = old_headroom < 0.1 && error < -0.08 && predicted_error < -0.08;
        let same_high_rail = prev[OUT] > 0.83 * rails[0] && error > 0.12 && predicted_error > 0.12;
        let same_rail = same_low_rail || same_high_rail;
        let release_margin = if change > CLIP_SOURCE_STEP {
            -0.12
        } else {
            -0.025
        };
        let recovering_low =
            old_headroom < 0.75 && change > 0.0 && predicted_error > release_margin;
        // Reverse collector charge can keep the VAS in saturation for
        // the first sample of a release, with its buffer already cutting off.
        let stored_charge = recovering_low
            && (change < 0.4 || predicted_error < 0.32)
            && prev[VAS_BUFFER] - prev[NEG] > 0.70
            && prev[MILLER_IN] - prev[NEG] > 1.30;
        let mut warm = if recovering_low && !stored_charge {
            free()
        } else if change.abs() > 0.12 && !stored_charge && !same_rail {
            self.predict_with::<true, false>(input, rails, frame, primary, point, 0.0)
        } else {
            let mut warm = point.volts;
            if same_rail {
                let d_neg = -rails[1] - warm[NEG];
                let d_rail = if same_low_rail {
                    d_neg
                } else {
                    rails[0] - warm[POS]
                };
                for node in [MILLER_IN, VAS_BUFFER, MIRROR, MIRROR_EN, MIRROR_EP] {
                    warm[node] += d_neg;
                }
                self.shift_output_guess(&mut warm, d_rail);
            }
            let share = (0.5 - 2.5 * (warm[INPUT] - warm[FEEDBACK])).clamp(0.0, 1.0);
            for node in [DIFF_E_IN, DIFF_E_FB, TAIL] {
                warm[node] += change * share;
            }
            warm[INPUT] += change;
            warm[SOURCE] = input;
            warm[POS] = rails[0];
            warm[NEG] = -rails[1];
            warm
        };
        let changing_region = (change.abs() > 0.08 && !same_rail) || recovering_low;
        if changing_region || change.abs() > CLIP_SOURCE_STEP {
            Self::seed_differential_pair(&mut warm, primary);
        }
        if changing_region {
            let error = warm[INPUT] - warm[FEEDBACK];
            if warm[OUT] > 0.8 * rails[0] && error > 0.16 {
                warm[VAS_BUFFER] = warm[NEG] + 0.04;
                warm[MILLER_IN] = warm[NEG] + 0.36;
            } else if !recovering_low && warm[OUT] < -0.8 * rails[1] && warm[VAS] - warm[NEG] < 1.0
            {
                let free = free();
                if change < 0.0 && free[VAS] - free[NEG] > 0.22 {
                    warm = free;
                    self.seed_conducting_vas(&mut warm);
                } else if error < -0.01 && change < 0.0 {
                    // The saturated VAS carries load near its zero
                    // collector-current voltage, a few millivolts above NEG.
                    let shift = warm[NEG] + 0.006 - warm[VAS];
                    self.shift_output_guess(&mut warm, shift);
                    warm[VAS_BUFFER] = warm[NEG] + 0.75;
                    warm[MILLER_IN] = warm[NEG] + 1.46;
                } else {
                    warm[VAS_BUFFER] = warm[NEG] + 0.71;
                    warm[MILLER_IN] = warm[NEG] + 1.38;
                }
            }
        }
        if recovering_low {
            if stored_charge {
                warm[VAS_BUFFER] = warm[NEG] + 0.66;
                warm[MILLER_IN] = warm[NEG] + 0.18;
            } else {
                self.seed_conducting_vas(&mut warm);
            }
        }
        // Bring the VAS pair onto its conducting branch as the
        // differential pair releases the positive rail.
        if change < 0.0
            && point.volts[OUT] > 0.8 * rails[0]
            && warm[BIAS_TOP] < warm[POS] - 1.0
            && warm[INPUT] - warm[FEEDBACK] < 0.02
        {
            self.seed_conducting_vas(&mut warm);
        }
        warm
    }

    #[cfg(test)]
    fn solve_frame<const DENSE: bool>(
        &mut self,
        input: f64,
        rails: [f64; 2],
        injection: f64,
        cap: usize,
    ) -> (Option<f64>, usize) {
        let (output, used, _) =
            self.solve_frame_from::<DENSE, false>(input, rails, injection, cap, None);
        (output, used)
    }

    fn solve_frame_from<const DENSE: bool, const NORMAL: bool>(
        &mut self,
        input: f64,
        rails: [f64; 2],
        injection: f64,
        cap: usize,
        guess: Option<Voltages>,
    ) -> (Option<f64>, usize, bool) {
        #[cfg(feature = "classab-research-solver")]
        let research = super::research::solver();
        #[cfg(feature = "classab-research-solver")]
        let damped = !DENSE && research.damped_companions && self.near_rail(input, rails);
        #[cfg(not(feature = "classab-research-solver"))]
        let damped = !DENSE && self.near_rail(input, rails);
        #[cfg(feature = "classab-research-solver")]
        if let Some(limited) = research.solver.newton() {
            return self.research_newton(input, rails, injection, cap, damped, limited);
        }
        // Entering, holding or leaving a rail can take more corrections
        // than ordinary samples. Fund them from the ledger. Adaptive
        // playback answers a stalled step with its overload controller.
        #[cfg(feature = "classab-research-solver")]
        let borrows = research.solver.borrows();
        #[cfg(not(feature = "classab-research-solver"))]
        let borrows = true;
        let borrow = if borrows
            && (damped || self.damped)
            && !self.adaptive
            && cap >= ITER
            && guess.is_none()
            && !NORMAL
            && !self.overload
            && self.overload_output.is_none()
            && self.credit * self.h >= BORROW_CREDIT_SHARE * super::BUDGET * super::RESERVE_S
        {
            self.spare
        } else {
            0
        };
        let extend = borrow.min(BORROW_EXTEND);
        let held = borrow - extend;
        let mut budget = Budget::new(cap + borrow);
        #[cfg(feature = "classab-research-solver")]
        let releases = research.solver.releases();
        #[cfg(not(feature = "classab-research-solver"))]
        let releases = true;
        let release =
            if releases && self.damped && !DENSE && guess.is_none() && self.near_release_region() {
                self.rail_release(input, rails)
            } else {
                None
            };
        // Backward Euler retains too much reverse diffusion charge when
        // one step spans buffer cutoff or the saturated VAS discharge.
        // Give the existing half-step companions the release seed before
        // spending this sample's budget on a full step. Try this only
        // with the clip budget, which leaves room for another solve.
        #[cfg(feature = "classab-research-solver")]
        let substeps = research.solver.substeps();
        #[cfg(not(feature = "classab-research-solver"))]
        let substeps = true;
        if substeps
            && damped
            && cap > ITER
            && matches!(
                release,
                Some(release::RailRelease::BufferCutoff | release::RailRelease::Discharge)
            )
            && let Some(output) =
                self.solve_damped_halves(input, rails, injection, &mut budget, true)
        {
            return (Some(output), budget.used(), damped);
        }
        // After a missed overload frame, lead with smaller steps on
        // fast rail transitions. Both steps share the original work cap.
        if substeps
            && !NORMAL
            && damped
            && release.is_none()
            && self.overload
            && cap >= OVERLOAD_ITER
            && (input - self.point.volts[SOURCE]).abs() > FAST_RAIL_STEP
            && !self.on_rail(input, rails)
            && let Some(output) =
                self.solve_damped_halves(input, rails, injection, &mut budget, false)
        {
            return (Some(output), budget.used(), damped);
        }
        if budget.used() != 0 && budget.remaining() < OVERLOAD_ITER / 2 {
            return (None, budget.used(), damped);
        }
        let load_j = self.loads[0].history(&self.load_state);
        let primary = if damped {
            &self.damped_steps[0]
        } else {
            &self.steps[0]
        };
        let frame = Frame {
            load_current: load_j,
            injection,
        };
        let voltages = guess.unwrap_or_else(|| {
            if let Some(release) = release {
                self.predict_rail_release(release, input, rails, frame, primary, &self.point)
            } else if damped {
                self.predict_damped(input, rails, injection, load_j, 0, &self.point)
            } else {
                self.predict(input, rails, injection, load_j)
            }
        });
        // The discharge and slew regions meet when the stored base
        // current can just hold the VAS on. Reserve an alternate seed on
        // the ordinary clip budget when the discharge solve stalls.
        let alternate_slew =
            damped && cap == ITER && release == Some(release::RailRelease::Discharge);
        // Adaptive playback already responds to a stalled full step
        // through its overload controller. Preserve its retry timing.
        let continue_discharge = alternate_slew && !self.adaptive;
        let first_cap = if alternate_slew && !continue_discharge {
            ITER - SLEW_RETRY_ITER
        } else if damped && cap > ITER {
            cap.min(24) + extend
        } else {
            cap + extend
        };
        let allow_relaxed = !NORMAL
            && damped
            && release.is_none()
            && self.adaptive
            && (OVERLOAD_ITER..=ITER).contains(&cap)
            && (self.overload || !self.slow_request(input));
        let point = if continue_discharge {
            primary.solve_limited::<DENSE, true, true>(
                voltages,
                &self.point,
                frame,
                first_cap,
                &mut budget,
                allow_relaxed,
            )
        } else if damped {
            primary.solve_limited::<DENSE, true, false>(
                voltages,
                &self.point,
                frame,
                first_cap,
                &mut budget,
                allow_relaxed,
            )
        } else {
            primary
                .solve::<DENSE>(voltages, &self.point, frame, first_cap, &mut budget)
                .map(|point| (point, true))
        };
        if let Some((point, strict)) = point.filter(|(p, _)| accept(p, rails)) {
            self.record_checked_solve(strict);
            self.stats.full += 1;
            self.clip_holds = 0;
            let output = self.commit_full(point, damped);
            return (Some(output), budget.used(), damped);
        }
        if damped && budget.remaining().saturating_sub(held) >= SLEW_RETRY_ITER {
            let warm = if alternate_slew {
                self.predict_rail_release(
                    release::RailRelease::Slew,
                    input,
                    rails,
                    frame,
                    primary,
                    &self.point,
                )
            } else {
                self.predict(input, rails, injection, load_j)
            };
            let limit = budget.remaining().saturating_sub(held).min(24);
            if let Some((point, strict)) = primary
                .solve_limited::<DENSE, true, false>(
                    warm,
                    &self.point,
                    frame,
                    limit,
                    &mut budget,
                    allow_relaxed,
                )
                .filter(|(point, _)| accept(point, rails))
            {
                self.record_checked_solve(strict);
                self.stats.full += 1;
                self.clip_holds = 0;
                let output = self.commit_full(point, damped);
                return (Some(output), budget.used(), damped);
            }
        }

        let output = if substeps {
            self.retry_frame::<DENSE>(input, rails, injection, damped, &mut budget)
        } else {
            None
        };
        (output, budget.used(), damped)
    }

    #[cold]
    fn solve_damped_halves(
        &mut self,
        input: f64,
        rails: [f64; 2],
        injection: f64,
        budget: &mut Budget,
        release: bool,
    ) -> Option<f64> {
        let load = &self.loads[1];
        let step = &self.damped_steps[1];
        self.trial_load.clone_from(&self.load_state);
        let mut point = self.point;
        let mut strict = true;
        let midway = point.volts[SOURCE] + 0.5 * (input - point.volts[SOURCE]);
        for source in [midway, input] {
            let load_current = load.history(&self.trial_load);
            let frame = Frame {
                load_current,
                injection,
            };
            let phase = release
                .then(|| Self::release_at(&point, source, rails, step, self.feedback_gain))
                .flatten();
            let guess = if let Some(phase) = phase {
                self.predict_rail_release(phase, source, rails, frame, step, &point)
            } else {
                self.predict_damped(source, rails, injection, load_current, 1, &point)
            };
            let cap = if release { ITER / 2 } else { OVERLOAD_ITER / 2 };
            let (checked, full_tolerance) = step
                .solve_limited::<false, true, false>(guess, &point, frame, cap, budget, !release)
                .filter(|(p, _)| accept(p, rails))?;
            point = checked;
            strict &= full_tolerance;
            load.commit(&mut self.trial_load, point.volts[SPEAKER]);
        }
        self.record_checked_solve(strict);
        self.stats.record_substeps(2);
        self.point = point;
        self.damped = true;
        self.clip_holds = 0;
        std::mem::swap(&mut self.load_state, &mut self.trial_load);
        Some(point.volts[SPEAKER])
    }

    #[cold]
    fn retry_frame<const DENSE: bool>(
        &mut self,
        input: f64,
        rails: [f64; 2],
        injection: f64,
        damped: bool,
        budget: &mut Budget,
    ) -> Option<f64> {
        let steps = if damped {
            &self.damped_steps
        } else {
            &self.steps
        };
        let source = self.point.volts[SOURCE];
        let (divisions, point) = newton::retry_substeps(
            budget,
            |divisions| 3 * divisions,
            |level, divisions, budget| {
                // Keep the full step's integration rule. Both the
                // electrical point and the load start at the last
                // accepted sample, even after a failed half-step retry.
                let step = &steps[level + 1];
                let load = &self.loads[level + 1];
                self.trial_load.clone_from(&self.load_state);
                let mut trial = self.point;
                for i in 1..=divisions {
                    let mut guess = trial.volts;
                    let x = if i == divisions {
                        input
                    } else {
                        source + (input - source) * i as f64 / divisions as f64
                    };
                    guess[INPUT] += x - guess[SOURCE];
                    guess[SOURCE] = x;
                    guess[POS] = rails[0];
                    guess[NEG] = -rails[1];
                    let frame = Frame {
                        load_current: load.history(&self.trial_load),
                        injection,
                    };
                    trial = step
                        .solve::<DENSE>(guess, &trial, frame, budget.remaining(), budget)
                        .filter(|p| accept(p, rails))?;
                    load.commit(&mut self.trial_load, trial.volts[SPEAKER]);
                }
                Some(trial)
            },
        )?;
        self.record_checked_solve(true);
        self.stats.record_substeps(divisions);
        self.point = point;
        self.damped = damped;
        self.clip_holds = 0;
        std::mem::swap(&mut self.load_state, &mut self.trial_load);
        Some(point.volts[SPEAKER])
    }

    fn commit_full(&mut self, point: Point, damped: bool) -> f64 {
        self.damped = damped;
        self.point = point;
        let output = point.volts[SPEAKER];
        self.loads[0].commit(&mut self.load_state, output);
        output
    }
}

/// At overload only, permit 20 µA at the power nodes and 1 µA at the
/// smaller-signal nodes. Check every nodal residual at the committed
/// voltages without junction limiting, and apply the ordinary bounds.
#[cold]
fn relaxed_residual(kcl: &Voltages) -> bool {
    kcl[..N].iter().enumerate().all(|(node, current)| {
        let limit = match node {
            SPEAKER | EN | EP | OUT => 20e-6,
            _ => 1e-6,
        };
        current.abs() < limit
    })
}

fn accept(p: &Point, rails: [f64; 2]) -> bool {
    // Reject nonphysical solutions transactionally. The stage's peak guard
    // still covers the gain and resampling after the solver.
    p.volts[SPEAKER].abs() <= rails[0].max(rails[1]) + 4.0
        && p.draw.iter().all(|x| x.is_finite() && x.abs() < 100.0)
}

fn safe_source(input: f64) -> f64 {
    if input.is_finite() {
        input.clamp(-12.0, 12.0)
    } else {
        0.0
    }
}
