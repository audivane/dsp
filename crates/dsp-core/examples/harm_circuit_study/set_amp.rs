//! The single-ended triode amp of the `set_amp` system as a runtime circuit.
//!
//! Driver: medium-mu line triode, constant-current plate load, 200 V plate,
//! -6 V bias (fixed, or a bypassed cathode resistor). Coupling capacitor
//! into the power grid's leak (150 k, the driver's AC load in the preset
//! generator) through a 1 k grid stopper. Power: directly heated low-mu
//! triode, 350 V plate, -73 V bias (fixed, or a bypassed cathode resistor),
//! 63 mA, into a gapped single-ended output transformer (4 k to 8 ohm)
//! whose magnetising inductance carries the DC and saturates, plus its
//! winding resistances, leakage inductance and winding capacitance; the
//! speaker as the default load's own element network (or 8 ohm). Supply:
//! regulated, or a rectifier (tube or silicon) into a CLC filter, from
//! averaged DC or from the mains (full wave, with its ripple).
//!
//! Everything is referred to the primary (`n^2 = 500`). Tube equations:
//! Koren (as `harmonics_presetgen`); grid current `Ig = Gg w^1.5`, `w` a
//! softplus of `Vgk - Vg0` (the 3/2 power law of a positive grid, Child's
//! law; measured triodes fit 1.3 to 1.5: Cohen and Helie, "Measures and
//! parameter estimation of triodes", AES 2009).

use super::dk::{Dk, Integrator, MAXK, Netlist, Nonlinear, StepCtx};

#[derive(Clone, Copy, Debug)]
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

pub const LINE_TRIODE: Koren = Koren {
    mu: 21.5,
    ex: 1.3,
    kg1: 1180.0,
    kp: 84.0,
    kvb: 300.0,
    gg: 2.0e-4,
    vg0: 0.3,
};

pub const POWER_TRIODE: Koren = Koren {
    mu: 3.92,
    ex: 1.5,
    kg1: 2140.3,
    kp: 64.0,
    kvb: 300.0,
    gg: 6.0e-4,
    vg0: 0.5,
};

fn softplus(x: f64) -> f64 {
    if x > 30.0 {
        x
    } else if x < -30.0 {
        x.exp()
    } else {
        x.exp().ln_1p()
    }
}

fn logistic(x: f64) -> f64 {
    if x >= 0.0 {
        1.0 / (1.0 + (-x).exp())
    } else {
        let e = x.exp();
        e / (1.0 + e)
    }
}

impl Koren {
    /// Plate current and its derivatives `(i, di/dvg, di/dvp)`.
    pub fn ip(&self, vg: f64, vp: f64) -> (f64, f64, f64) {
        if vp <= 0.0 {
            return (0.0, 0.0, 0.0);
        }
        let s = (self.kvb + vp * vp).sqrt();
        let a = self.kp * (1.0 / self.mu + vg / s);
        // One exponential for both the softplus and its derivative.
        let e = (-a.abs()).exp();
        let sp = a.max(0.0) + e.ln_1p();
        let sig = if a >= 0.0 {
            1.0 / (1.0 + e)
        } else {
            e / (1.0 + e)
        };
        let e1 = vp / self.kp * sp;
        if e1 <= 1e-30 {
            return (0.0, 0.0, 0.0);
        }
        let de_dvg = vp * sig / s;
        let de_dvp = sp / self.kp - vp * sig * vg * vp / (s * s * s);
        let pw = e1.powf(self.ex - 1.0);
        let i = 2.0 / self.kg1 * pw * e1;
        let di = 2.0 * self.ex / self.kg1 * pw;
        (i, di * de_dvg, di * de_dvp)
    }

    /// Grid current and its derivative.
    pub fn ig(&self, vg: f64) -> (f64, f64) {
        const SW: f64 = 0.1;
        let x = (vg - self.vg0) / SW;
        if x < -40.0 {
            // Far below onset: below 1e-21 A.
            return (0.0, 0.0);
        }
        let w = SW * softplus(x);
        if w <= 1e-30 {
            return (0.0, 0.0);
        }
        let r = w.sqrt();
        (self.gg * w * r, self.gg * 1.5 * r * logistic(x))
    }
}

/// Flux-controlled magnetising inductance: `i(lambda) = lambda / Lg +
/// core(lambda)`, the gap linear and the core's anhysteretic curve the
/// Frohlich form `H = a B / (1 - |B| / Bs)` (here as flux linkage),
/// continued past `u1` by its tangent at the air-core slope.
#[derive(Clone, Copy, Debug)]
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

    /// `inv_lc` the core's share of `1/L` at zero flux.
    pub fn saturating(inv_lg: f64, inv_lc: f64, lambda_s: f64) -> Self {
        // Air-core inductance a thousandth of the core's: tangent where
        // the core slope (1/Lc)/(1-u)^2 reaches it.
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

    /// Flux at which the current is `i` (bisection).
    pub fn flux_for(&self, i: f64) -> f64 {
        let (mut lo, mut hi) = (
            -10.0 * self.lambda_s.max(1.0),
            10.0 * self.lambda_s.max(1.0),
        );
        if self.inv_lc == 0.0 {
            return i / self.inv_lg;
        }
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

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Load {
    Resistive,
    Speaker,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Rectifier {
    Tube,
    Silicon,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Supply {
    Regulated,
    /// Rectifier into C1, choke, C2; `mains_hz` None: averaged DC source.
    Rectified {
        rectifier: Rectifier,
        mains_hz: Option<f64>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Bias {
    Fixed,
    Cathode,
}

#[derive(Clone, Copy, Debug)]
pub struct Options {
    pub load: Load,
    pub supply: Supply,
    pub bias: Bias,
    /// Gap share of the core: fraction of `1/L` (incremental, at the
    /// operating point) set by the gap; 1.0 is a linear inductor.
    pub gap_share: f64,
    /// Operating flux as a fraction of saturation.
    pub u_dc: f64,
    pub grid_current: bool,
    /// Drive the power grid from an ideal source (the power stage alone).
    pub ideal_driver: bool,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            load: Load::Speaker,
            supply: Supply::Regulated,
            bias: Bias::Fixed,
            // Calibrated (the study's `calib`): the core's own H3 at the
            // flux layer's anchor, -48 dBc at 36 Hz and rated power.
            gap_share: 0.7,
            u_dc: 0.3,
            grid_current: true,
            ideal_driver: false,
        }
    }
}

/// The power triode's AC load line at the nominal 8 ohm (the preset's).
pub const R_AC: f64 = 4000.0;
pub const R_NOM: f64 = 8.0;
pub const PLATE_V: f64 = 350.0;
pub const BIAS_V: f64 = -73.0;
pub const DRIVER_PLATE_V: f64 = 200.0;
pub const DRIVER_BIAS_V: f64 = -6.0;
/// Power grid peak at 0 dBFS, 1 kHz (the system's drive: -5 dB of 71 V).
pub const GRID_PEAK_0DBFS: f64 = 39.9;
pub const R_SEC: f64 = 0.25;
pub const SOURCE_OHM: f64 = 3.0;

/// Port indices.
const P_GD: usize = 0;
const P_PD: usize = 1;
const P_GP: usize = 2;
const P_PP: usize = 3;
const P_LM: usize = 4;
const P_RECT: usize = 5;

#[derive(Clone, Debug)]
pub struct Devices {
    pub driver: Koren,
    pub power: Koren,
    pub core: Core,
    pub rectifier: Option<Rectifier>,
    pub r_on: f64,
    pub grid_current: bool,
    /// Magnetising flux history (trapezoidal: lambda + h/2 v).
    pub lam_hist: f64,
    pub lam: f64,
}

impl Devices {
    fn rect(&self, v: f64) -> (f64, f64) {
        match self.rectifier {
            None => (0.0, 0.0),
            Some(Rectifier::Silicon) => {
                const VS: f64 = 0.05;
                let x = (v - 0.7) / VS;
                (VS / self.r_on * softplus(x), logistic(x) / self.r_on)
            }
            Some(Rectifier::Tube) => {
                // Child's law, 50 V drop at 150 mA; the winding R is a
                // separate resistor.
                const K: f64 = 0.15 / 353.553_390_593_273_8; // 50^1.5
                const SW: f64 = 0.5;
                let x = v / SW;
                let w = SW * softplus(x);
                let r = w.sqrt();
                (K * w * r, K * 1.5 * r * logistic(x))
            }
        }
    }
}

impl Nonlinear for Devices {
    fn eval(&self, ctx: StepCtx, v: &[f64], i: &mut [f64], jac: &mut [[f64; MAXK]; MAXK]) {
        if self.grid_current {
            let (g, dg) = self.driver.ig(v[P_GD]);
            i[P_GD] = g;
            jac[P_GD][P_GD] = dg;
            let (g, dg) = self.power.ig(v[P_GP]);
            i[P_GP] = g;
            jac[P_GP][P_GP] = dg;
        } else {
            i[P_GD] = 0.0;
            i[P_GP] = 0.0;
        }
        let (a, dg, dp) = self.driver.ip(v[P_GD], v[P_PD]);
        i[P_PD] = a;
        jac[P_PD][P_GD] = dg;
        jac[P_PD][P_PD] = dp;
        let (a, dg, dp) = self.power.ip(v[P_GP], v[P_PP]);
        i[P_PP] = a;
        jac[P_PP][P_GP] = dg;
        jac[P_PP][P_PP] = dp;
        let w = match ctx.integ {
            Integrator::Trapezoidal => 0.5 * ctx.h,
            Integrator::BackwardEuler => ctx.h,
        };
        let (im, dim) = self.core.current(self.lam_hist + w * v[P_LM]);
        i[P_LM] = im;
        jac[P_LM][P_LM] = dim * w;
        if v.len() > P_RECT {
            let (a, d) = self.rect(v[P_RECT]);
            i[P_RECT] = a;
            jac[P_RECT][P_RECT] = d;
        }
    }

    fn commit(&mut self, ctx: StepCtx, v: &[f64]) {
        match ctx.integ {
            Integrator::Trapezoidal => {
                self.lam = self.lam_hist + 0.5 * ctx.h * v[P_LM];
                self.lam_hist = self.lam + 0.5 * ctx.h * v[P_LM];
            }
            Integrator::BackwardEuler => {
                self.lam = self.lam_hist + ctx.h * v[P_LM];
                self.lam_hist = self.lam;
            }
        }
    }
}

/// Output rows.
pub const O_SPK: usize = 0;
pub const O_VGK: usize = 1;
pub const O_BPLUS: usize = 2;
pub const O_VPK: usize = 3;
pub const O_VK: usize = 4;
pub const O_VPD: usize = 5;

#[derive(Clone, Debug)]
pub struct Values {
    /// Turns ratio squared.
    pub n2: f64,
    pub iq_power: f64,
    pub iq_driver: f64,
    pub rp: f64,
    pub r_pri: f64,
    pub lm_ss: f64,
    pub lk: f64,
    pub cw: f64,
    pub bplus: f64,
    pub e_src: f64,
    pub core: Core,
}

pub fn values(opt: &Options) -> Values {
    let (iq, _, dp) = POWER_TRIODE.ip(BIAS_V, PLATE_V);
    let rp = 1.0 / dp;
    let (iq_d, _, _) = LINE_TRIODE.ip(DRIVER_BIAS_V, DRIVER_PLATE_V);
    let stage = &audivane_protocol::output_stage::output_stage_preset("set_triode")
        .expect("set_triode")
        .stage;
    let el = stage.elements();
    // Turns ratio and primary resistance so that the plate's AC load at 8
    // ohm is the preset's 4 k and the source impedance at the tap is the
    // output stage's 3 ohm: n^2 = (rp + R_ac) / (R_s + R_nom).
    let n2 = (rp + R_AC) / (SOURCE_OHM + R_NOM);
    let r_pri = R_AC - n2 * (R_NOM + R_SEC);
    let lm_ss = el.primary_h.expect("transformer") * n2;
    let lk = el.series_h * n2;
    let cw = el.shunt_f / n2;
    // Core: incremental 1/L at the operating point = 1/lm_ss, of which
    // the gap carries gap_share; the core's curve at u_dc of saturation.
    let core = if opt.gap_share >= 1.0 {
        Core::linear(lm_ss)
    } else {
        // Solve lambda_s (flux) and inv_lc with i(lambda_dc) = iq,
        // lambda_dc = u_dc lambda_s, slope = 1/lm_ss.
        let inv_lg = opt.gap_share / lm_ss;
        let q = 1.0 - opt.u_dc;
        // Core slope at u_dc: inv_lc / q^2 = (1 - gap_share) / lm_ss.
        let inv_lc = (1.0 - opt.gap_share) / lm_ss * q * q;
        // i(lambda_dc) = lambda_dc inv_lg + lambda_s inv_lc u/q = iq.
        let per_ls = opt.u_dc * inv_lg + inv_lc * opt.u_dc / q;
        let lambda_s = iq / per_ls;
        Core::saturating(inv_lg, inv_lc, lambda_s)
    };
    let cathode = if opt.bias == Bias::Cathode {
        -BIAS_V
    } else {
        0.0
    };
    let bplus = PLATE_V + cathode + iq * r_pri;
    let i_tot = iq + iq_d;
    let e_src = match opt.supply {
        Supply::Regulated => bplus,
        Supply::Rectified { rectifier, .. } => {
            let drop = match rectifier {
                Rectifier::Tube => 50.0 * (i_tot / 0.15f64).powf(2.0 / 3.0),
                Rectifier::Silicon => 0.7 + i_tot * 1.0,
            };
            bplus + i_tot * (R_WIND + R_CHOKE) + drop
        }
    };
    Values {
        n2,
        iq_power: iq,
        iq_driver: iq_d,
        rp,
        r_pri,
        lm_ss,
        lk,
        cw,
        bplus,
        e_src,
        core,
    }
}

pub const R_WIND: f64 = 60.0;
pub const R_CHOKE: f64 = 150.0;
pub const C1: f64 = 40e-6;
pub const L_CHOKE: f64 = 10.0;
pub const C2: f64 = 100e-6;
pub const CC: f64 = 0.47e-6;
pub const RG: f64 = 150e3;

pub struct Built {
    pub net: Netlist,
    pub dev: Devices,
    pub vals: Values,
    /// Source indices in `u`.
    pub u_in: usize,
    pub u_supply: usize,
    pub u_bias: Option<usize>,
    pub u_ccs: usize,
    pub u_direct: Option<usize>,
    pub nu: usize,
}

pub fn build(opt: &Options) -> Built {
    let vals = values(opt);
    let mut n = Netlist::default();
    // Supply.
    let bp = n.node();
    let (u_supply, rect_port) = match opt.supply {
        Supply::Regulated => (n.vsrc(bp, 0), None),
        Supply::Rectified { .. } => {
            let s = n.node();
            let s2 = n.node();
            let n1 = n.node();
            let n1b = n.node();
            let u = n.vsrc(s, 0);
            n.r(s, s2, R_WIND);
            n.c(n1, 0, C1);
            n.l(n1, n1b, L_CHOKE);
            n.r(n1b, bp, R_CHOKE);
            n.c(bp, 0, C2);
            n.r(bp, 0, 220e3);
            (u, Some((s2, n1)))
        }
    };
    // Driver.
    let gin = n.node();
    let g1 = n.node();
    let p1 = n.node();
    let k1 = if opt.bias == Bias::Cathode {
        let k = n.node();
        let rk = -DRIVER_BIAS_V / vals.iq_driver;
        n.r(k, 0, rk);
        n.c(k, 0, 100e-6);
        k
    } else {
        0
    };
    let u_in = n.vsrc(gin, 0);
    n.r(gin, g1, 1e3);
    // Power stage grid.
    let g2a = n.node();
    let g2 = n.node();
    let u_direct = if opt.ideal_driver {
        let d = n.node();
        let u = n.vsrc(d, 0);
        n.c(d, g2a, CC);
        // The idle driver's plate needs a DC path besides its tube.
        n.r(p1, 0, 1e7);
        Some(u)
    } else {
        n.c(p1, g2a, CC);
        None
    };
    let u_bias = if opt.bias == Bias::Fixed {
        let vb = n.node();
        let u = n.vsrc(vb, 0);
        n.r(g2a, vb, RG);
        Some(u)
    } else {
        n.r(g2a, 0, RG);
        None
    };
    n.r(g2a, g2, 1e3);
    let k2 = if opt.bias == Bias::Cathode {
        let k = n.node();
        n.r(k, 0, -BIAS_V / vals.iq_power);
        n.c(k, 0, 220e-6);
        k
    } else {
        0
    };
    let p2 = n.node();
    // Transformer, primary referred.
    let m = n.node();
    n.r(p2, m, vals.r_pri);
    let x = n.node();
    n.l(m, x, vals.lk);
    let o = n.node();
    n.r(x, o, R_SEC * vals.n2);
    n.c(o, bp, vals.cw);
    match opt.load {
        Load::Resistive => n.r(o, bp, R_NOM * vals.n2),
        Load::Speaker => speaker(&mut n, o, bp, vals.n2),
    }
    // Ports (order fixed by P_*).
    n.port(g1, k1);
    n.port(p1, k1);
    n.port(g2, k2);
    n.port(p2, k2);
    n.port(bp, m);
    if let Some((a, b)) = rect_port {
        n.port(a, b);
    }
    // CCS from B+ into the driver plate.
    let u_ccs = n.vsrc.len() + n.isrc(bp, p1);
    // Outputs.
    n.output(bp, o); // speaker, primary referred, polarity: rising with the input
    n.output(g2, k2);
    n.output(bp, 0);
    n.output(p2, k2);
    n.output(k2, 0);
    n.output(p1, k1);
    let nu = n.vsrc.len() + n.isrc.len();
    let (rectifier, r_on) = match opt.supply {
        Supply::Regulated => (None, 1.0),
        Supply::Rectified { rectifier, .. } => (
            Some(rectifier),
            match rectifier {
                Rectifier::Tube => 1.0,
                Rectifier::Silicon => 1.0,
            },
        ),
    };
    let dev = Devices {
        driver: LINE_TRIODE,
        power: POWER_TRIODE,
        core: vals.core,
        rectifier,
        r_on,
        grid_current: opt.grid_current,
        lam_hist: 0.0,
        lam: 0.0,
    };
    Built {
        net: n,
        dev,
        vals,
        u_in,
        u_supply,
        u_bias,
        u_ccs,
        u_direct,
        nu,
    }
}

/// The default load (`ported_2way_8`) as elements, times `k` (n^2).
fn speaker(n: &mut Netlist, o: usize, bp: usize, k: f64) {
    use std::f64::consts::TAU;
    // Woofer: Re + Le + (L2 || R2) + vented motional impedance.
    let w1 = n.node();
    let w2 = n.node();
    let w3 = n.node();
    n.r(o, w1, 5.8 * k);
    n.l(w1, w2, 0.55e-3 * k);
    n.l(w2, w3, 0.34e-3 * k);
    n.r(w2, w3, 17.0 * k);
    let (res, fs, qms, fb, alpha, rb) = (39.0, 66.0, 4.8, 47.0, 0.89, 1.3);
    let w0 = TAU * fs;
    let lces = res / (w0 * qms);
    let cmes = 1.0 / (w0 * w0 * lces);
    let lceb = lces / alpha;
    let cmep = 1.0 / ((TAU * fb).powi(2) * lceb);
    n.r(w3, bp, res * k);
    n.l(w3, bp, lces * k);
    n.c(w3, bp, cmes / k);
    let w4 = n.node();
    let w5 = n.node();
    n.r(w3, w4, rb * k);
    n.l(w4, w5, lceb * k);
    n.c(w5, bp, cmep / k);
    // Tweeter: 7.4 + 4.5 uF + 0.033 mH.
    let t1 = n.node();
    let t2 = n.node();
    n.r(o, t1, 7.4 * k);
    n.c(t1, t2, 4.5e-6 / k);
    n.l(t2, bp, 0.033e-3 * k);
}

/// A runnable amp: the solver, its devices, the sources and the scaling.
#[derive(Clone)]
pub struct Amp {
    pub dk: Dk,
    pub dev: Devices,
    pub u: Vec<f64>,
    pub u_in: usize,
    pub u_supply: usize,
    pub u_direct: Option<usize>,
    pub vals: Values,
    pub rate: f64,
    /// Input volts per unit sample (driver grid peak at 0 dBFS).
    pub in_scale: f64,
    /// Output units per primary-referred volt.
    pub out_scale: f64,
    /// Input soft limit (sample units).
    pub in_limit: f64,
    pub mains_hz: Option<f64>,
    pub t: u64,
    pub out: [f64; 8],
    pub driver_bias: f64,
}

impl Amp {
    /// Build, settle to the operating point, and calibrate the input to the
    /// system's drive and the output to unit small-signal gain at 1 kHz.
    pub fn new(opt: Options, rate: f64) -> Self {
        let b = build(&opt);
        let mut u = vec![0.0; b.nu];
        let driver_bias = if opt.bias == Bias::Fixed {
            DRIVER_BIAS_V
        } else {
            0.0
        };
        if let Some(ub) = b.u_bias {
            u[ub] = BIAS_V;
        }
        u[b.u_ccs] = b.vals.iq_driver;
        let mains_hz = match opt.supply {
            Supply::Rectified { mains_hz, .. } => mains_hz,
            Supply::Regulated => None,
        };
        // DC settle with backward Euler (damps every mode), sources ramped.
        let h_dc = 2e-4;
        let mut dc = Dk::new(&b.net, h_dc, Integrator::BackwardEuler);
        dc.max_dv = 20.0;
        let mut dev = b.dev.clone();
        // Start the core at its DC flux, the plates at their quiescent
        // voltages (the guess).
        dev.lam_hist = dev.core.flux_for(b.vals.iq_power);
        dev.lam = dev.lam_hist;
        let mut out = [0.0; 8];
        let steps = (3.0 / h_dc) as usize;
        let ramp = (0.5 / h_dc) as usize;
        for s in 0..steps {
            let r = (s as f64 / ramp as f64).min(1.0);
            u[b.u_in] = driver_bias * r;
            u[b.u_supply] = b.vals.e_src * r;
            if let Some(ub) = b.u_bias {
                u[ub] = BIAS_V * r;
            }
            u[b.u_ccs] = b.vals.iq_driver * r;
            dc.step(&u, &mut dev, &mut out);
        }
        let mut dk = Dk::new(&b.net, 1.0 / rate, Integrator::Trapezoidal);
        dk.take_state(&dc);
        // Flux history for the trapezoid: lambda (v ~ 0 at DC).
        dev.lam_hist = dev.lam;
        let mut amp = Amp {
            dk,
            dev,
            u,
            u_in: b.u_in,
            u_supply: b.u_supply,
            u_direct: b.u_direct,
            vals: b.vals,
            rate,
            in_scale: 1.0,
            out_scale: 1.0,
            in_limit: std::env::var("CIRCUIT_IN_LIMIT")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(f64::INFINITY),
            mains_hz,
            t: 0,
            out,
            driver_bias,
        };
        // Settle in the trapezoid (the handover is at DC, so this is short).
        for _ in 0..(0.3 * rate) as usize {
            amp.tick(0.0);
        }
        // Calibrate: small 1 kHz tone, gain to the power grid and output.
        let probe = amp.clone();
        let (g_grid, g_out) = probe.small_signal_gain(1000.0);
        amp.in_scale = GRID_PEAK_0DBFS / g_grid;
        amp.out_scale = 1.0 / (g_out * amp.in_scale);
        amp
    }

    /// One sample in, the speaker sample out (all outputs in `self.out`).
    #[inline]
    pub fn tick(&mut self, x: f64) -> f64 {
        // The source's own limit: a real preamp or DAC output cannot swing
        // without bound. Soft, transparent below `in_limit` (+12 dBFS by
        // default; infinity: off).
        let x = if self.in_limit.is_finite() {
            self.in_limit * (x / self.in_limit).tanh()
        } else {
            x
        };
        self.set_input(self.in_scale * x);
        if let Some(f) = self.mains_hz {
            let ph = std::f64::consts::TAU * f * self.t as f64 / self.rate;
            self.u[self.u_supply] = self.vals.e_src * ph.sin().abs();
        }
        self.t += 1;
        self.dk.step(&self.u, &mut self.dev, &mut self.out);
        self.out[O_SPK] * self.out_scale
    }

    /// The input in volts at the driver grid (or the ideal driver).
    #[inline]
    fn set_input(&mut self, v: f64) {
        match self.u_direct {
            Some(d) => {
                self.u[d] = v;
                self.u[self.u_in] = self.driver_bias;
            }
            None => self.u[self.u_in] = self.driver_bias + v,
        }
    }

    /// Gains (volts of power grid, output volts) per input volt at `f`.
    fn small_signal_gain(mut self, f: f64) -> (f64, f64) {
        let amp = 0.01;
        let n_settle = (0.2 * self.rate) as usize;
        let n = (self.rate / f * (f / 10.0).round().max(1.0) * 1.0) as usize;
        let n = n.max((0.1 * self.rate) as usize);
        let w = std::f64::consts::TAU * f / self.rate;
        let mut acc = [(0.0, 0.0); 2];
        let total = n_settle + n;
        for s in 0..total {
            let x = amp * (w * s as f64).sin();
            self.set_input(x);
            self.dk.step(&self.u, &mut self.dev, &mut self.out);
            if s >= n_settle {
                let (c, si) = ((w * s as f64).cos(), (w * s as f64).sin());
                acc[0].0 += self.out[O_VGK] * c;
                acc[0].1 += self.out[O_VGK] * si;
                acc[1].0 += self.out[O_SPK] * c;
                acc[1].1 += self.out[O_SPK] * si;
            }
        }
        // Signed: the sine's own phase is the reference.
        let mag =
            |a: (f64, f64)| a.1.signum() * 2.0 * (a.0 * a.0 + a.1 * a.1).sqrt() / n as f64 / amp;
        (mag(acc[0]).abs(), mag(acc[1]))
    }
}
