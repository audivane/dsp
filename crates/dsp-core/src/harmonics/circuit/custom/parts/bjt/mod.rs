//! `Q collector base emitter model`: the six Class AB transistors.
//!
//! The law is the stock Class AB one ([`components`]), called directly so
//! stock and custom evaluate the same code: Gummel-Poon transport with
//! Early effect and high-injection roll-off, reverse BE avalanche, and on
//! each junction a diffusion charge (`tf` forward, `tr` reverse: the
//! saturation storage that delays recovery from a hard clip) plus a
//! voltage-dependent depletion charge with SPICE's forward-bias tangent.
//! Each junction's exponential continues linearly above 40 thermal
//! voltages, as in the stock law, so an overshooting Newton step stays
//! finite.
//!
//! # Ports
//!
//! Two signed ports, both from the base: port 0 base to emitter, port 1
//! base to collector. A PNP part evaluates the NPN law at the negated port
//! voltages and negates the currents, so its slopes equal the NPN's. The
//! transport current `It` (collector to emitter) is distributed by KCL:
//! `+It` on the base-emitter port and `-It` on the base-collector port
//! leave the base unchanged, take `It` out of the collector and deliver it
//! to the emitter. Both ports couple: the transport depends on both
//! junctions.
//!
//! # Limiting
//!
//! After each Newton correction ([`Model::limit`]) a junction's rise of
//! more than two thermal voltages above [`LIMIT_FLOOR`]'s voltage moves by
//! the logarithm of the linearly predicted current step, so a one-sample
//! jump settles within the lane's evaluation cap; falls pass. Convergence
//! is still judged at the limited point, so the law is unchanged.
//!
//! # Charge
//!
//! The two junction charges (diffusion plus depletion) and their currents
//! are the part's state. Each port current carries its junction's charge
//! current by the theta method at the tick's own step,
//! `i = (q(v) - q_prev) / (THETA h) - (1 - THETA) / THETA * i_prev`, with
//! [`THETA`] between backward Euler (1, the stock solver's choice) and
//! trapezoidal (1/2, the deck's capacitors). Backward Euler's phase lag on
//! the collector junction's Miller capacitance cost the small_p stage
//! 0.15 dB at 20 kHz at 176.4 kHz; trapezoidal left the stiff saturation
//! charge chattering at Nyquist in clipping. The DC search integrates by
//! backward Euler. On commit the charges and currents advance to the
//! accepted point.
//!
//! [`components`]: crate::harmonics::circuit::ss_feedback::components

use crate::harmonics::circuit::custom::model::Model;
use crate::harmonics::circuit::solver::dk::{Integrator, StepCtx};
use crate::harmonics::circuit::ss_feedback::components::{
    self as law, BjtLanes, DRIVER_N, DRIVER_P, POWER_N, POWER_P, SMALL_N, SMALL_P,
};

pub mod fixtures;
#[cfg(test)]
mod tests;

/// The junction current from which a rise is limited, A. Below it a
/// Newton step rises freely (a junction this weakly on carries no useful
/// slope); above it the step follows the logarithm of the linear current
/// step. Measured as the most evaluations any tick of the gate's render
/// set needs, over the fixtures at 176.4, 192, 352.8 and 384 kHz: 20 to
/// 50 uA left the follower's 20 V one-sample impulse at 13, 200 uA the
/// common-emitter stages at 12; 100 uA gives 11 and 12. SPICE's limiting
/// from the critical voltage needed 13 to 19 on the common-emitter
/// saturation entry.
const LIMIT_FLOOR: f64 = 100e-6;

/// The charge integration's theta (module docs, "Charge"). Measured on the
/// fixtures against matched-law ngspice: 1 failed the 20 kHz gain on the
/// small_p stage at 176.4 and 192 kHz (-0.15 dB); 0.5 passed every metric
/// but left 3 mV (median) of Nyquist chatter on the clipping stage and
/// 17 mV (90th percentile) on the follower's held step; 0.6 and 0.65 failed
/// the gate on the follower by one evaluation; 0.7 passes both with the
/// chatter at backward Euler's level (under 1 uV median).
pub const THETA: f64 = 0.7;

/// The deck's transistor models: the six Class AB parts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BjtModel {
    /// MPSA06 class small-signal NPN.
    SmallN,
    /// MPSA56 class small-signal PNP.
    SmallP,
    /// MJE15032 class driver NPN.
    DriverN,
    /// MJE15033 class driver PNP.
    DriverP,
    /// NJW0281 class output NPN.
    PowerN,
    /// NJW0302 class output PNP.
    PowerP,
}

impl BjtModel {
    pub const ALL: [BjtModel; 6] = [
        BjtModel::SmallN,
        BjtModel::SmallP,
        BjtModel::DriverN,
        BjtModel::DriverP,
        BjtModel::PowerN,
        BjtModel::PowerP,
    ];

    /// The name in a deck.
    pub const fn name(self) -> &'static str {
        match self {
            BjtModel::SmallN => "small_n",
            BjtModel::SmallP => "small_p",
            BjtModel::DriverN => "driver_n",
            BjtModel::DriverP => "driver_p",
            BjtModel::PowerN => "power_n",
            BjtModel::PowerP => "power_p",
        }
    }

    /// PNP parts.
    pub const fn pnp(self) -> bool {
        matches!(
            self,
            BjtModel::SmallP | BjtModel::DriverP | BjtModel::PowerP
        )
    }

    const fn law(self) -> law::Bjt {
        match self {
            BjtModel::SmallN => SMALL_N,
            BjtModel::SmallP => SMALL_P,
            BjtModel::DriverN => DRIVER_N,
            BjtModel::DriverP => DRIVER_P,
            BjtModel::PowerN => POWER_N,
            BjtModel::PowerP => POWER_P,
        }
    }

    /// Ratings at rest: collector dissipation (W, on its heatsink for the
    /// driver and output parts), collector to emitter voltage (V), and
    /// the largest current any terminal may carry in a valid point (A, the
    /// datasheet peak with margin; beyond it the junction is on its linear
    /// continuation and the point is not physical).
    const fn ratings(self) -> (f64, f64, f64) {
        match self {
            BjtModel::SmallN | BjtModel::SmallP => (0.625, 80.0, 2.0),
            BjtModel::DriverN | BjtModel::DriverP => (50.0, 250.0, 20.0),
            BjtModel::PowerN | BjtModel::PowerP => (150.0, 250.0, 60.0),
        }
    }
}

/// The charge integration's theta at this step: backward Euler for the
/// DC search.
#[inline(always)]
fn theta(ctx: StepCtx) -> f64 {
    match ctx.integ {
        Integrator::Trapezoidal => THETA,
        Integrator::BackwardEuler => 1.0,
    }
}

/// `Q collector base emitter model` (module docs).
#[derive(Clone, Copy, Debug)]
pub struct Bjt {
    pub model: BjtModel,
    law: BjtLanes,
    /// +1 NPN, -1 PNP.
    sign: f64,
    /// Junction reverse breakdown the stock law models, V.
    breakdown: f64,
    /// The depletion charge at 1 V reverse per junction, C: the gate's
    /// perturbation scale.
    charge_scale: [f64; 2],
    nvt: f64,
    floor: f64,
}

impl Bjt {
    pub fn new(model: BjtModel) -> Self {
        Self::tuned(model, None)
    }
    pub(crate) fn tuned(model: BjtModel, bf: Option<f64>) -> Self {
        let mut raw = model.law();
        if let Some(v) = bf {
            raw.bf = v;
        }
        let law = raw.lanes();
        let reverse = law.eval(-1.0, -1.0, 0.0).charge;
        Self {
            model,
            law,
            sign: if model.pnp() { -1.0 } else { 1.0 },
            breakdown: match model {
                BjtModel::SmallN | BjtModel::SmallP => 4.0,
                _ => 5.0,
            },
            charge_scale: reverse.map(f64::abs),
            nvt: model.law().thermal_voltage(),
            floor: model.law().thermal_voltage()
                * (LIMIT_FLOOR / model.law().saturation_current()).ln(),
        }
    }

    /// The junction charges `[base-emitter, base-collector]` at port
    /// voltages `v`, C (NPN sign: positive is forward stored charge).
    pub fn charges(&self, v: &[f64]) -> [f64; 2] {
        self.law
            .eval(self.sign * v[0], self.sign * v[1], 0.0)
            .charge
    }

    /// Junction limiting: a rise of more than two thermal voltages moves
    /// by the logarithm of the linear current step, from the higher of the
    /// old voltage and the junction's floor. Falls pass.
    #[inline]
    fn limit_junction(&self, old: f64, new: f64) -> f64 {
        let nvt = self.nvt;
        let base = old.max(self.floor);
        if new - old <= 2.0 * nvt || new <= base {
            new
        } else {
            base + nvt * ((new - base) / nvt).ln_1p()
        }
    }

    /// Transport and port currents at port voltages `v` with step `h` and
    /// committed state `q` (charges, then charge currents).
    #[inline(always)]
    fn currents(&self, ctx: StepCtx, v: &[f64], q: &[f64]) -> law::Junctions<f64> {
        let s = self.sign;
        let th = theta(ctx);
        let cg = 1.0 / (th * ctx.h);
        let mut j = self.law.eval(s * v[0], s * v[1], cg);
        let keep = (1.0 - th) / th;
        for k in 0..2 {
            j.base[k] -= cg * q[k] + keep * q[2 + k];
        }
        j
    }
}

impl Model for Bjt {
    fn letter(&self) -> char {
        'q'
    }
    fn name(&self) -> &'static str {
        self.model.name()
    }
    fn terminals(&self) -> &'static [&'static str] {
        &["collector", "base", "emitter"]
    }
    fn ports(&self) -> &'static [(usize, usize)] {
        &[(1, 2), (1, 0)]
    }
    fn couplings(&self) -> &'static [(usize, usize)] {
        &[(0, 1), (1, 0)]
    }
    fn states(&self) -> usize {
        4
    }
    /// Slots: the two junction charges, then their currents (scaled as
    /// that charge moved in 5 us).
    fn state_scale(&self, slot: usize) -> f64 {
        if slot < 2 {
            self.charge_scale[slot]
        } else {
            self.charge_scale[slot - 2] / 5e-6
        }
    }
    #[inline]
    fn eval(
        &self,
        ctx: StepCtx,
        v: &[f64],
        state: &[f64],
        i: &mut [f64],
        jd: &mut [f64],
        jo: &mut [f64],
    ) {
        let j = self.currents(ctx, v, state);
        let s = self.sign;
        i[0] = s * (j.transport + j.base[0]);
        i[1] = s * (j.base[1] - j.transport);
        // d(s f(s v))/dv = f'(s v): the slopes do not change sign.
        jd[0] = j.d_transport[0] + j.d_base[0];
        jd[1] = j.d_base[1] - j.d_transport[1];
        jo[0] = j.d_transport[1];
        jo[1] = -j.d_transport[0];
    }
    #[inline]
    fn eval_currents(&self, ctx: StepCtx, v: &[f64], state: &[f64], i: &mut [f64]) {
        let j = self.currents(ctx, v, state);
        let s = self.sign;
        i[0] = s * (j.transport + j.base[0]);
        i[1] = s * (j.base[1] - j.transport);
    }
    fn limits(&self) -> bool {
        true
    }
    #[inline]
    fn limit(&self, old: &[f64], new: &mut [f64]) {
        let s = self.sign;
        for (new, &old) in new.iter_mut().zip(old) {
            *new = s * self.limit_junction(s * old, s * *new);
        }
    }
    #[inline]
    fn commit(&self, ctx: StepCtx, v: &[f64], _: &[f64], state: &mut [f64]) {
        let q = self.charges(v);
        let th = theta(ctx);
        for k in 0..2 {
            state[2 + k] = (q[k] - state[k]) / (th * ctx.h) - (1.0 - th) / th * state[2 + k];
            state[k] = q[k];
        }
    }
    #[inline]
    fn valid(&self, v: &[f64], i: &[f64], state: &[f64]) -> bool {
        let max = self.model.ratings().2;
        v.iter().all(|v| v.is_finite() && v.abs() < 1e4)
            && i.iter().all(|i| i.is_finite() && i.abs() <= max)
            && (i[0] + i[1]).abs() <= max
            && state.iter().all(|q| q.is_finite())
    }
    fn rating(&self, v: &[f64], i: &[f64], _: &[f64]) -> Result<(), String> {
        let (watts_max, vce_max, _) = self.model.ratings();
        // The ports carry every terminal current, so their power is the
        // part's.
        let watts = v[0] * i[0] + v[1] * i[1];
        if watts > watts_max {
            return Err(format!(
                "dissipates {watts:.2} W at rest, above {watts_max} W"
            ));
        }
        let vce = self.sign * (v[1] - v[0]);
        if vce.abs() > vce_max {
            return Err(format!(
                "has {vce:.0} V collector to emitter, above {vce_max} V"
            ));
        }
        let reverse = -self.sign * v[0];
        if reverse > self.breakdown {
            return Err(format!(
                "has its base-emitter junction reverse biased by {reverse:.1} V at rest, \
                 beyond its {} V breakdown",
                self.breakdown
            ));
        }
        Ok(())
    }
}
