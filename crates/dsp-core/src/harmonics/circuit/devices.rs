//! Device models of the runtime circuits: Koren triodes with grid
//! current, a gapped core's magnetising curve, rectifiers.
//!
//! **Triodes** (N. Koren, "Improved vacuum tube models for SPICE
//! simulations", 1996; the same equations and archetype constants as the
//! layer presets' generator, so both models start from the same tubes):
//! `E1 = Vp / kp · ln(1 + exp(kp (1/mu + Vg / sqrt(kvb + Vp²))))`,
//! `Ip = 2 E1^ex / kg1`, the plate voltage taken through a 1 V softplus
//! so the law has no kink at 0 V. **Grid current** `Ig = Gg w^1.5` with `w` a
//! softplus of `Vgk - Vg0`: the 3/2 power law of a positive grid (Child's
//! law; measured triodes fit 1.3 to 1.5, Cohen and Helie, "Measures and
//! parameter estimation of triodes", AES 2009), onset a few tenths of a
//! volt positive (contact potential).
//!
//! **Core**: flux-controlled magnetising current `i(lambda) = lambda / Lg +
//! core(lambda)`, the gap linear and the steel's anhysteretic curve the
//! Frohlich form `H = a B / (1 - |B| / Bs)` (as flux linkage), continued
//! past `u1` by its tangent at an air-core slope a thousand times the
//! steel's. A single-ended core carries the DC, so the swing sits off
//! centre on this curve: it makes mostly H2 (the study: core-only H2 19 to
//! 23 dB over H3). Hysteresis is not modelled.
//!
//! **Rectifiers**: a vacuum diode by Child's law (50 V at 150 mA), silicon
//! as a 0.7 V knee and 1 ohm.

use super::solver::fast_math::{plate_power, softplus_slope};
use crate::harmonics::circuit::solver::dk::{Integrator, MAXK, StepCtx};
use audivane_protocol::circuit::TriodeType;

/// Most off-diagonal Jacobian entries a model may have. The push-pull
/// pentode uses five per side, including the screen and feedback terms.
pub const MAXOFF: usize = 10;

/// The nonlinear ports' currents `f(v)` and Jacobian.
pub trait Nonlinear {
    /// This model can check the full residual without stamping slopes.
    const CURRENT_ONLY: bool = false;

    fn eval_currents(&self, ctx: StepCtx, v: &[f64], i: &mut [f64]) {
        self.eval(ctx, v, i, &mut [0.0; MAXK], &mut [0.0; MAXOFF]);
    }

    /// The Jacobian's off-diagonal entries `(r, c)` that may be nonzero
    /// (at most [`MAXOFF`]); every other is 0.
    fn offdiag(&self) -> &[(usize, usize)] {
        &[]
    }
    /// Currents into `i`, `d i_r / d v_r` into `jd[r]` (every port) and
    /// the [`Self::offdiag`] entries into `jo`, in its order.
    fn eval(
        &self,
        ctx: StepCtx,
        v: &[f64],
        i: &mut [f64],
        jd: &mut [f64; MAXK],
        jo: &mut [f64; MAXOFF],
    );
    /// The sample is accepted at port voltages `v`.
    fn commit(&mut self, ctx: StepCtx, v: &[f64], currents: &[f64]);
    /// Newton calls [`Self::limit`] after each correction.
    const LIMITS: bool = false;
    /// Pull a Newton correction from `old` to `new` back into the laws'
    /// trust region (SPICE junction limiting). The next evaluation is at
    /// the limited point and convergence is still judged by its residual.
    fn limit(&self, _old: &[f64], _new: &mut [f64]) {}
}

/// Koren triode constants and its grid current.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Koren {
    pub mu: f64,
    pub ex: f64,
    pub kg1: f64,
    pub kp: f64,
    pub kvb: f64,
    /// Grid current: `Gg` (A/V^1.5) and onset `Vg0` (V).
    pub gg: f64,
    pub vg0: f64,
}

/// High-mu small-signal triode (the generator's).
pub const HIGH_MU: Koren = Koren {
    mu: 100.0,
    ex: 1.4,
    kg1: 1060.0,
    kp: 600.0,
    kvb: 300.0,
    gg: 1.0e-4,
    vg0: 0.3,
};

/// Medium-mu line-stage triode.
pub const MEDIUM_MU: Koren = Koren {
    mu: 21.5,
    ex: 1.3,
    kg1: 1180.0,
    kp: 84.0,
    kvb: 300.0,
    gg: 2.0e-4,
    vg0: 0.3,
};

/// Directly heated low-mu power triode.
pub const LOW_MU_POWER: Koren = Koren {
    mu: 3.92,
    ex: 1.5,
    kg1: 2140.3,
    kp: 64.0,
    kvb: 300.0,
    gg: 6.0e-4,
    vg0: 0.5,
};

/// The constants of a tube archetype.
pub fn koren(t: TriodeType) -> Koren {
    match t {
        TriodeType::HighMu => HIGH_MU,
        TriodeType::MediumMu => MEDIUM_MU,
        TriodeType::LowMuPower => LOW_MU_POWER,
    }
}

impl Koren {
    /// Plate current and its derivatives `(i, di/dvg, di/dvp)`.
    #[inline]
    pub fn ip(&self, vg: f64, vp: f64) -> (f64, f64, f64) {
        // The plate voltage through a 1 V softplus: the law stays smooth
        // with a nonzero slope where an inductive load throws the plate to
        // or below 0 V (a hard `max(vp, 0)` zeroes dIp/dVp there and Newton
        // cycles). Exact (to 1e-13 V) above 30 V.
        const VW: f64 = 1.0;
        let (vp, dvp) = if vp > 30.0 * VW {
            (vp, 1.0)
        } else {
            softplus_slope(vp)
        };
        let s = (self.kvb + vp * vp).sqrt();
        let a = self.kp * (1.0 / self.mu + vg / s);
        let (sp, sig) = softplus_slope(a);
        let e1 = vp / self.kp * sp;
        if e1 <= 1e-30 {
            return (0.0, 0.0, 0.0);
        }
        let de_dvg = vp * sig / s;
        let de_dvp = sp / self.kp - vp * sig * vg * vp / (s * s * s);
        let pw = plate_power(e1, self.ex - 1.0);
        let i = 2.0 / self.kg1 * pw * e1;
        let di = 2.0 * self.ex / self.kg1 * pw;
        (i, di * de_dvg, di * de_dvp * dvp)
    }

    /// Grid current and its derivative.
    #[inline]
    pub fn ig(&self, vg: f64) -> (f64, f64) {
        const SW: f64 = 0.1;
        let x = (vg - self.vg0) / SW;
        if x < -40.0 {
            // Far below onset: below 1e-21 A.
            return (0.0, 0.0);
        }
        let (w, slope) = softplus_slope(x);
        let w = SW * w;
        if w <= 1e-30 {
            return (0.0, 0.0);
        }
        let r = w.sqrt();
        (self.gg * w * r, self.gg * 1.5 * r * slope)
    }

    /// The plate voltage at which a plate load line `vp = rail - i r`
    /// meets the tube at grid bias `vg` (bisection; off the audio thread).
    pub fn load_line(&self, vg: f64, rail: f64, r: f64) -> f64 {
        let (mut lo, mut hi) = (0.0, rail);
        for _ in 0..200 {
            let m = 0.5 * (lo + hi);
            if m + self.ip(vg, m).0 * r < rail {
                lo = m;
            } else {
                hi = m;
            }
        }
        0.5 * (lo + hi)
    }
}

/// Flux-controlled magnetising inductance (module docs, "Core").
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Core {
    pub inv_lg: f64,
    pub inv_lc: f64,
    pub lambda_s: f64,
    pub u1: f64,
    pub inv_lair: f64,
}

impl Core {
    pub fn linear(l: f64) -> Self {
        Core {
            inv_lg: 1.0 / l,
            inv_lc: 0.0,
            lambda_s: 1.0,
            u1: 0.9,
            inv_lair: 0.0,
        }
    }

    /// A gapped core whose incremental inductance at the DC current `idc`
    /// is `l`, the gap carrying `gap_share` of `1/l` and the DC flux at
    /// `dc_flux` of saturation.
    pub fn gapped(l: f64, gap_share: f64, dc_flux: f64, idc: f64) -> Self {
        if gap_share >= 1.0 {
            return Self::linear(l);
        }
        let inv_lg = gap_share / l;
        let q = 1.0 - dc_flux;
        // Core slope at dc_flux: inv_lc / q^2 = (1 - gap_share) / l.
        let inv_lc = (1.0 - gap_share) / l * q * q;
        // i(lambda_dc) = lambda_dc inv_lg + lambda_s inv_lc u / q = idc.
        let per_ls = dc_flux * inv_lg + inv_lc * dc_flux / q;
        // No DC (or none through the core): saturation at the flux of
        // 1 A, so the curve is defined.
        let lambda_s = if per_ls > 0.0 && idc > 0.0 {
            idc / per_ls
        } else {
            l
        };
        let inv_lair = inv_lc * 1000.0;
        let u1 = 1.0 - (inv_lc / inv_lair).sqrt();
        Core {
            inv_lg,
            inv_lc,
            lambda_s,
            u1,
            inv_lair,
        }
    }

    /// Magnetising current at flux linkage `lam`, and `di/dlam`.
    #[inline]
    pub fn current(&self, lam: f64) -> (f64, f64) {
        let mut i = lam * self.inv_lg;
        let mut di = self.inv_lg;
        if self.inv_lc > 0.0 {
            let u = lam / self.lambda_s;
            let au = u.abs();
            if au < self.u1 {
                let q = 1.0 - au;
                i += self.lambda_s * self.inv_lc * u / q;
                di += self.inv_lc / (q * q);
            } else {
                let q = 1.0 - self.u1;
                let i1 = self.lambda_s * self.inv_lc * self.u1 / q;
                let ex = (au - self.u1) * self.lambda_s * self.inv_lair;
                i += u.signum() * (i1 + ex);
                di += self.inv_lair;
            }
        }
        (i, di)
    }

    /// Flux at which the current is `i` (bisection; off the audio thread).
    pub fn flux_for(&self, i: f64) -> f64 {
        if self.inv_lc == 0.0 {
            return i / self.inv_lg;
        }
        let span = 10.0 * self.lambda_s.max(1.0);
        let (mut lo, mut hi) = (-span, span);
        for _ in 0..200 {
            let m = 0.5 * (lo + hi);
            if self.current(m).0 < i {
                lo = m;
            } else {
                hi = m;
            }
        }
        0.5 * (lo + hi)
    }
}

/// The flux state of a magnetising inductance port (its voltage the
/// port's): trapezoidal `lambda[n] = lambda[n-1] + h/2 (v[n] + v[n-1])`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Flux {
    pub lam: f64,
    /// The port voltage at the last sample.
    pub v: f64,
}

impl Flux {
    /// The flux at port voltage `v` this sample, and `dlambda/dv`.
    #[inline]
    pub fn at(&self, ctx: StepCtx, v: f64) -> (f64, f64) {
        match ctx.integ {
            Integrator::Trapezoidal => {
                let w = 0.5 * ctx.h;
                (self.lam + w * (v + self.v), w)
            }
            Integrator::BackwardEuler => (self.lam + ctx.h * v, ctx.h),
        }
    }

    #[inline]
    pub fn commit(&mut self, ctx: StepCtx, v: f64) {
        self.lam = self.at(ctx, v).0;
        self.v = v;
    }
}

/// A constant-current plate load (a cascoded depletion-mode source, as
/// built into SE driver stages): its set current while it has headroom,
/// losing regulation as the voltage across it falls toward 0
/// (`I tanh(v / Vc)`, `v` through a 0.5 V softplus, [`CCS_KNEE`] the
/// compliance), and its body diode conducting (0.6 V, 10 ohm) once the
/// plate is pushed past the supply. So the plate can never sit above B+
/// nor swing past it by more than a diode drop.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Ccs {
    /// The set current, A.
    pub i: f64,
}

/// The current source's compliance knee, V: at 3 knees across it the
/// current is within 0.5 % of its setting.
pub const CCS_KNEE: f64 = 5.0;
/// The least quiescent voltage a current source needs across it, V (4
/// knees: within 0.07 %).
pub const CCS_HEADROOM: f64 = 20.0;

impl Ccs {
    /// Current (from the supply into the plate) and its derivative at `v`
    /// across the source (supply minus plate).
    #[inline]
    pub fn current(self, v: f64) -> (f64, f64) {
        const VS: f64 = 0.5;
        const GD: f64 = 0.1;
        const VD: f64 = 0.6;
        const VW: f64 = 0.05;
        if v > 20.0 * CCS_KNEE {
            // tanh is 1 to 1e-17 and the diode far off: in regulation.
            return (self.i, 0.0);
        }
        let (s, ds) = if v > 30.0 * VS {
            (v, 1.0)
        } else {
            let (s, ds) = softplus_slope(v / VS);
            (VS * s, ds)
        };
        let t = (s / CCS_KNEE).tanh();
        let x = (-v - VD) / VW;
        let (d, dd) = if x < -40.0 {
            (0.0, 0.0)
        } else {
            let (s, ds) = softplus_slope(x);
            (GD * VW * s, GD * ds)
        };
        (self.i * t - d, self.i * (1.0 - t * t) / CCS_KNEE * ds + dd)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rectifier {
    Tube,
    Silicon,
}

impl Rectifier {
    /// Current and its derivative at forward voltage `v`.
    #[inline]
    pub fn current(self, v: f64) -> (f64, f64) {
        match self {
            Rectifier::Silicon => {
                const VS: f64 = 0.05;
                const R_ON: f64 = 1.0;
                let x = (v - 0.7) / VS;
                let (s, ds) = softplus_slope(x);
                (VS / R_ON * s, ds / R_ON)
            }
            Rectifier::Tube => {
                // Child's law, 50 V drop at 150 mA.
                const K: f64 = 0.15 / 353.553_390_593_273_8; // 50^1.5
                const SW: f64 = 0.5;
                let x = v / SW;
                let (w, slope) = softplus_slope(x);
                let w = SW * w;
                let r = w.sqrt();
                (K * w * r, K * 1.5 * r * slope)
            }
        }
    }

    /// The forward drop at DC current `i`, V.
    pub fn drop(self, i: f64) -> f64 {
        match self {
            Rectifier::Tube => 50.0 * (i / 0.15).max(0.0).powf(2.0 / 3.0),
            Rectifier::Silicon => 0.7 + i,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_power_triode_sits_at_the_studys_operating_point() {
        let (i, _, dp) = LOW_MU_POWER.ip(-73.0, 350.0);
        assert!((i * 1e3 - 63.4).abs() < 0.1, "{i}");
        assert!((1.0 / dp - 713.0).abs() < 2.0, "{}", 1.0 / dp);
    }

    #[test]
    fn a_gapped_core_has_its_inductance_at_the_operating_point() {
        let c = Core::gapped(9.92, 0.7, 0.3, 0.0634);
        let lam = c.flux_for(0.0634);
        assert!((lam / c.lambda_s - 0.3).abs() < 1e-9);
        let (_, di) = c.current(lam);
        assert!((1.0 / di - 9.92).abs() < 1e-9);
    }
}
