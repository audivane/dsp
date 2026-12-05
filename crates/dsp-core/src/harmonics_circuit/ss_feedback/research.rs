//! The Class AB amp's research hooks ([`crate::harmonics_circuit::research`]):
//! the per-sample trace, the charge ablations, the accepted-voltage output
//! path, plain Newton and synchronised rails. Feature `classab-research`.

use super::*;
use crate::harmonics_circuit::research::{self as settings, Charge};
use std::cell::RefCell;

/// Columns of a trace row: physical input V, positive and negative rail
/// magnitudes, VAS V, buffer V, pre-coil output V, last accepted speaker V
/// relative to idle, emitted V, charged evaluations, status (0 accepted,
/// 1 failed, 2 skipped), recovery active, damped point, factorizations,
/// strict and relaxed inner accepts, largest accepted inner KCL (A).
pub const TRACE_COLUMNS: usize = 16;

thread_local! {
    static COUNTS: RefCell<[f64; 4]> = const { RefCell::new([0.0; 4]) };
    static TRACE: RefCell<Vec<[f64; TRACE_COLUMNS]>> = const { RefCell::new(Vec::new()) };
}

/// This thread's trace rows since the last call, and a fresh count.
pub fn take_trace() -> Vec<[f64; TRACE_COLUMNS]> {
    COUNTS.with(|counts| *counts.borrow_mut() = [0.0; 4]);
    TRACE.with(|trace| std::mem::take(&mut *trace.borrow_mut()))
}

#[inline]
pub(super) fn factorization() {
    if settings::solver().trace {
        COUNTS.with(|counts| counts.borrow_mut()[0] += 1.0);
    }
}

#[inline]
pub(super) fn accepted(strict: bool, kcl: &Voltages) {
    if settings::solver().trace {
        let largest = kcl[..N].iter().map(|x| x.abs()).fold(0.0, f64::max);
        COUNTS.with(|counts| {
            let mut c = counts.borrow_mut();
            c[if strict { 1 } else { 2 }] += 1.0;
            c[3] = c[3].max(largest);
        });
    }
}

#[inline]
pub(super) fn full_charge() -> bool {
    settings::solver().charge == Charge::Full
}

/// A device evaluation under the selected charge ablation.
#[cold]
#[inline(never)]
pub(super) fn eval_without_charge<T: Number>(
    model: Bjt,
    be: T,
    bc: T,
    charge_g: f64,
) -> Junctions<T> {
    let charge = settings::solver().charge;
    model
        .without_charge(charge.depletion(), charge.diffusion())
        .eval(be, bc, charge_g)
}

struct Raw;

impl LimitVoltages<f64> for Raw {
    fn bjt(&mut self, _: usize, _: Bjt, raw: [f64; 2]) -> [f64; 2] {
        raw
    }

    fn source(&mut self, _: usize, raw: f64, _: f64) -> f64 {
        raw
    }
}

impl FeedbackAmp {
    /// The fine electrical output: commit accepted node voltages, reuse
    /// the last accepted output on a failure, no recovery rendering.
    pub(super) fn research_accepted<const DENSE: bool>(
        &mut self,
        input: f64,
        rails: [f64; 2],
        injection: f64,
        cap: usize,
    ) -> (Option<f64>, usize, bool) {
        let (solved, used, damped) =
            self.solve_frame_from::<DENSE, false>(input, rails, injection, cap, None);
        self.stats.iters += used as u64;
        self.stats.max_iter = self.stats.max_iter.max(used);
        if let Some(output) = solved {
            self.rendered = output - self.idle.volts[SPEAKER];
        } else {
            self.stats.held += 1;
        }
        self.count_clip(rails);
        self.remember_request(input);
        (Some(self.rendered), used, damped)
    }

    /// Solve until the rails the sample solved against match the rails its
    /// own draw gives (at most four passes), else hold.
    pub(super) fn research_sync_rails(
        &mut self,
        input: f64,
        cap: usize,
    ) -> (Option<f64>, usize, bool) {
        let initial = self.snapshot();
        let stats = self.stats;
        let ledger = (self.spare, self.credit, self.drive_peak, self.since_skip);
        let restore = |amp: &mut Self| {
            amp.restore(&initial);
            amp.stats = stats;
            (amp.spare, amp.credit, amp.drive_peak, amp.since_skip) = ledger;
        };
        let (draw, idle) = self.draw();
        let mut target = self.supply;
        target.advance(
            std::array::from_fn(|i| draw[i] + idle[i] * (self.chassis_lanes - 1) as f64),
            self.h,
        );
        let mut work = 0;
        let mut charged_damped = false;
        let trace = settings::solver().trace;
        for _ in 0..4 {
            restore(self);
            let rails = target.rail();
            let (out, used, damped) =
                self.solve_frame_from::<false, false>(input, rails, 0.0, cap, None);
            work += used;
            charged_damped |= damped;
            let Some(out) = out else {
                break;
            };
            self.advance_local_supply();
            target = self.supply;
            if rails
                .iter()
                .zip(target.rail())
                .all(|(a, b)| (a - b).abs() <= 1e-7)
            {
                self.rendered = out - self.idle.volts[SPEAKER];
                self.stats.iters += work as u64;
                self.stats.max_iter = self.stats.max_iter.max(work);
                self.count_clip(rails);
                self.remember_request(input);
                if trace {
                    self.research_log(input, rails, self.rendered, work, 0);
                }
                return (Some(self.rendered / SPEAKER_V), work, charged_damped);
            }
        }
        restore(self);
        self.stats.held += 1;
        self.stats.iters += work as u64;
        self.stats.max_iter = self.stats.max_iter.max(work);
        self.advance_local_supply();
        self.remember_request(input);
        if trace {
            self.research_log(input, self.rail(), self.rendered, work, 1);
        }
        (Some(self.rendered / SPEAKER_V), work, charged_damped)
    }

    pub(super) fn research_log(
        &self,
        input: f64,
        rails: [f64; 2],
        emitted: f64,
        used: usize,
        status: u8,
    ) {
        let [factors, strict, relaxed, residual] = COUNTS.with(|counts| counts.replace([0.0; 4]));
        TRACE.with(|trace| {
            trace.borrow_mut().push([
                input,
                rails[0],
                rails[1],
                self.point.volts[VAS],
                self.point.volts[VAS_BUFFER],
                self.point.volts[OUT],
                self.point.volts[SPEAKER] - self.idle.volts[SPEAKER],
                emitted,
                used as f64,
                f64::from(status),
                f64::from(self.overload_output.is_some() || self.recovery.is_some()),
                f64::from(self.damped),
                factors,
                strict,
                relaxed,
                residual,
            ]);
        });
    }

    /// Plain Newton from the last point (`limited`: with junction limits
    /// and a step clamp), the strict residual only.
    pub(super) fn research_newton(
        &mut self,
        input: f64,
        rails: [f64; 2],
        injection: f64,
        cap: usize,
        damped: bool,
        limited: bool,
    ) -> (Option<f64>, usize, bool) {
        let step = if damped {
            &self.damped_steps[0]
        } else {
            &self.steps[0]
        };
        let state = &self.point;
        let history = History {
            current: std::array::from_fn(|i| {
                let item = step.reactive[i];
                item.history(item.branch.voltage(&state.volts), state.current[i])
            }),
            transistor: state.charge.map(|q| q.map(|q| -step.charge_g * q)),
        };
        let frame = Frame {
            load_current: self.loads[0].history(&self.load_state),
            injection,
        };
        let mut volts = state.volts;
        volts[SOURCE] = input;
        volts[POS] = rails[0];
        volts[NEG] = -rails[1];
        let mut limits = JunctionLimits::from(&state.volts);
        for used in 1..=cap {
            limits.changed = false;
            let ev = if limited {
                step.evaluate(&volts, &history, frame, &mut limits)
            } else {
                step.evaluate(&volts, &history, frame, &mut Raw)
            };
            if !limits.changed && ev.kcl[..N].iter().all(|i| i.abs() < 5e-9) {
                let point = Point {
                    volts,
                    charge: ev.charges,
                    draw: [ev.kcl[POS], -ev.kcl[NEG]],
                    current: std::array::from_fn(|i| {
                        let item = step.reactive[i];
                        item.g * item.branch.voltage(&volts) + history.current[i]
                    }),
                };
                if accept(&point, rails) && volts[..N].iter().all(|v| v.abs() < 200.0) {
                    accepted(true, &ev.kcl);
                    self.stats.full += 1;
                    return (Some(self.commit_full(point, damped)), used, damped);
                }
                return (None, used, damped);
            }
            if used == cap {
                break;
            }
            let mut delta: Vector = std::array::from_fn(|i| -ev.kcl[i]);
            if !matrix::solve(&mut step.jacobian(&ev), &mut delta) {
                return (None, used, damped);
            }
            let scale = if limited {
                1.0_f64
                    .min(6.0 / delta[VAS].abs())
                    .min(0.35 / delta[MILLER_IN].abs())
            } else {
                1.0
            };
            for (v, dv) in volts.iter_mut().zip(delta) {
                *v += scale * dv;
            }
            if !volts[..N].iter().all(|v| v.is_finite()) {
                return (None, used, damped);
            }
        }
        (None, cap, damped)
    }
}
