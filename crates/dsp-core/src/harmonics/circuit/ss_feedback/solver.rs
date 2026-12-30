//! Bounded nodal solves and their initial voltage guesses.

use super::components::{self, Bjt, DRIVER_N, DRIVER_P, POWER_N, POWER_P, SMALL_P, limit_junction};
#[cfg(feature = "classab-research-solver")]
use super::research;
use super::{
    BIAS_BASE, BIAS_COLLECTOR, BIAS_TOP, BJTS, BUFFERED, CLIP_SOURCE_STEP, DIFF_E_FB, DIFF_E_IN,
    DRIVER_N_BASE, DRIVER_N_EMITTER, DRIVER_P_BASE, DRIVER_P_EMITTER, EN, EP, FEEDBACK,
    FEEDBACK_COLLECTOR, FeedbackAmp, INPUT, ITER, M, MILLER_IN, N, NEG, OUT, OVERLOAD_ITER, POS,
    RAIL_NODES, SLEW_RETRY_ITER, SOURCE, SPEAKER, TAIL, VAS, VAS_BASE, Vector, Voltages,
    matrix::{self, Matrix},
    step::{Frame, History, LimitVoltages, Point, Step},
};
#[cfg(feature = "classab-research-solver")]
use crate::harmonics::circuit::research as settings;
use crate::harmonics::circuit::solver::{
    dk,
    fast_math::Number,
    newton::{self, Budget, FactorReuse},
};
use std::ops::ControlFlow::{Break, Continue};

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

impl Step {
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
        let top = self.fixed[super::BIAS_TOP_RESISTOR].g;
        let compensation = self.fixed[super::BIAS_TOP_RESISTOR + 2].g;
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

    pub(super) fn solve<const DENSE: bool>(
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

    pub(super) fn solve_limited<
        const DENSE: bool,
        const CACHE_TRIAL: bool,
        const RETRY_SLEW: bool,
    >(
        &self,
        volts: Voltages,
        state: &Point,
        frame: Frame,
        cap: usize,
        work: &mut Budget,
        allow_relaxed: bool,
    ) -> Option<(Point, bool)> {
        let history = self.history(state);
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
        let mut a = Matrix::zero();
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
                let point = self.point_from_evaluation(volts, &history, &ev);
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
                if !dk::solve_k(&mut self.jacobian(&ev).dense(), &mut delta) {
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
            let curvature = settings::solver().charge == settings::Charge::Full;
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
                    let mut rhs = ev.curvature(&volts, &displacement, self.charge_g, self.simd);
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
            let below_bias = BUFFERED
                && self.damp_miller
                && !(leaving_vas_saturation && reseeded_conducting_vas)
                && volts[OUT] < 0.0
                && volts[INPUT] < volts[FEEDBACK]
                && volts[VAS_BASE] - volts[NEG] > 0.45;
            let wake_vas = BUFFERED
                && self.damp_miller
                && !woke_vas
                && volts[VAS_BASE] - volts[NEG] < 0.40
                && delta[MILLER_IN] > 0.18
                && volts[MILLER_IN] + delta[MILLER_IN] - volts[NEG] > 1.05;
            volts = next(scale);
            if below_bias && volts[MILLER_IN] - volts[NEG] < 1.10 {
                // Reapplying this projection during release can undo
                // progress toward a root between conduction and cutoff.
                volts[VAS_BASE] = volts[NEG] + 0.66;
                volts[MILLER_IN] = volts[NEG] + 1.25;
                reseeded_conducting_vas = true;
            } else if wake_vas {
                volts[VAS_BASE] = volts[NEG] + 0.62;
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
pub(super) struct JunctionLimits {
    bjt: [[f64; 2]; BJTS.len()],
    source: [f64; 2],
    pub(super) changed: bool,
}
impl JunctionLimits {
    pub(super) fn from(volts: &Voltages) -> Self {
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

impl FeedbackAmp {
    /// Seed the degenerated differential pair from the imposed base
    /// voltages and its tail current before taking a large rail step.
    pub(super) fn seed_differential_pair(volts: &mut Voltages, step: &Step) {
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
            + SMALL_P.forward_voltage(
                feedback,
                volts[FEEDBACK] - volts[FEEDBACK_COLLECTOR],
                step.charge_g,
            );
        let tail_v = vi + (vf - vi) * (feedback / tail);
        volts[TAIL] = tail_v;
        volts[DIFF_E_IN] = tail_v - input_current * re;
        volts[DIFF_E_FB] = tail_v - feedback * re;
        if let Some([base, en, ep]) = super::MIRROR_NODES {
            let mirror_e = volts[NEG] + 68.0 * feedback;
            volts[base] =
                mirror_e + components::SMALL_N.forward_voltage(feedback, 0.0, step.charge_g);
            volts[ep] = mirror_e;
            volts[en] = mirror_e;
        }
    }

    /// Seed the Newton solve from the linearized differential pair and
    /// Miller current. Use the speaker and Zobel companions to estimate
    /// output current, then invert the active follower junctions.
    /// The nodal residual still decides whether the frame is accepted.
    pub(super) fn predict(
        &self,
        input: f64,
        rails: [f64; 2],
        injection: f64,
        load_j: f64,
    ) -> Voltages {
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

    pub(super) fn predict_with<const CLIPPED: bool, const SLEW: bool>(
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
        // A single collector contributes half the mirrored pair current.
        let gm = if !BUFFERED { 0.5 * gm } else { gm };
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
        for node in RAIL_NODES {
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

    pub(super) fn shift_output_guess(&self, volts: &mut Voltages, shift: f64) {
        for node in OUTPUT_STACK {
            volts[node] += shift;
        }
        volts[FEEDBACK] += shift / self.feedback_gain;
    }

    pub(super) fn seed_conducting_vas(&self, volts: &mut Voltages) {
        let rail_change = volts[NEG] - self.idle.volts[NEG];
        if BUFFERED {
            volts[VAS_BASE] = self.idle.volts[VAS_BASE] + rail_change;
        }
        volts[MILLER_IN] = self.idle.volts[MILLER_IN] + rail_change;
    }

    /// Predict the nodal voltages for a rail transition. SOURCE is the
    /// requested voltage throughout the solve. The predictor changes only
    /// the initial guess at the circuit's free nodes.
    pub(super) fn predict_damped(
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
        let stored_charge = BUFFERED
            && recovering_low
            && (change < 0.4 || predicted_error < 0.32)
            && prev[VAS_BASE] - prev[NEG] > 0.70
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
                for node in RAIL_NODES {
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
                if BUFFERED {
                    warm[VAS_BASE] = warm[NEG] + 0.04;
                }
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
                    warm[VAS_BASE] = warm[NEG] + 0.75;
                    if BUFFERED {
                        warm[MILLER_IN] = warm[NEG] + 1.46;
                    }
                } else {
                    warm[VAS_BASE] = warm[NEG] + 0.71;
                    if BUFFERED {
                        warm[MILLER_IN] = warm[NEG] + 1.38;
                    }
                }
            }
        }
        if recovering_low {
            if stored_charge {
                if BUFFERED {
                    warm[VAS_BASE] = warm[NEG] + 0.66;
                }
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

    /// Try both damped half steps, updating only the scratch load.
    #[cold]
    pub(super) fn try_damped_halves(
        &mut self,
        input: f64,
        rails: [f64; 2],
        injection: f64,
        budget: &mut Budget,
        release: bool,
    ) -> Option<(Point, bool)> {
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
        Some((point, strict))
    }

    /// Retry from the accepted point with two or four smaller steps.
    #[cold]
    pub(super) fn try_substeps<const DENSE: bool>(
        &mut self,
        input: f64,
        rails: [f64; 2],
        injection: f64,
        damped: bool,
        budget: &mut Budget,
    ) -> Option<(usize, Point)> {
        let steps = if damped {
            &self.damped_steps
        } else {
            &self.steps
        };
        let source = self.point.volts[SOURCE];
        newton::retry_substeps(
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
        )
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

pub(super) fn accept(p: &Point, rails: [f64; 2]) -> bool {
    // Reject nonphysical solutions transactionally. The stage's peak guard
    // still covers the gain and resampling after the solver.
    p.volts[SPEAKER].abs() <= rails[0].max(rails[1]) + 4.0
        && p.draw.iter().all(|x| x.is_finite() && x.abs() < 100.0)
}
