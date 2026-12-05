//! The `class_a_ss_amp` system as a runtime circuit: a zero-feedback class A
//! MOSFET source follower (reference model, not engine code).
//!
//! Output stage: a vertical power MOSFET as a source follower, drain on the
//! positive rail, its source the output, a constant-current sink to the
//! negative rail as its load (single-ended class A), or a complementary
//! pair biased into class A (push-pull, a bias spreader between the gates).
//! Front end: a JFET common-source stage with source degeneration on its
//! own regulated rails, AC coupled at its gate, its drain driving the
//! MOSFET gate directly through a gate stopper (or an ideal source at the
//! gate, to isolate the output stage). Supply: regulated, or a centre-tapped
//! transformer and bridge into C-R-C reservoirs (averaged, or full-wave from
//! the mains with its ripple). Output: direct with a DC servo (an integrator
//! trimming the front end's bias), or a coupling capacitor.
//!
//! Device equations:
//! - FETs (power MOSFETs and the JFET): the EKV interpolation
//!   `i = K [F(v_gs - V_t) - F(v_gd - V_t)] (1 + lambda |v_ds|)`, `F(x) =
//!   s^2 ln^2(1 + e^(x/s))`, `s = 2 n phi_t`: the square law `K (v_gs -
//!   V_t)^2` in saturation, the triode region when `v_ds` falls below the
//!   overdrive, and an exponential subthreshold tail (slope factor `n`)
//!   below `V_t`, all from one smooth function (Enz, Krummenacher and
//!   Vittoz, "An analytical MOS transistor model valid in all regions of
//!   operation", Analog Integrated Circuits and Signal Processing 8, 1995).
//!   Vertical power MOSFETs follow the square law closely over the class A
//!   currents (a few amps); their mobility reduction at high current is
//!   left out (it would lower H2 slightly at the current peaks).
//! - Gate-drain capacitance: the depletion law of the drain overlap,
//!   `C(v_dg) = C0 / (1 + v_dg / V0)^m` for `v_dg >= 0` (C0 at and below
//!   zero, where the overlap is in accumulation), integrated to a charge
//!   and discretised by the same rule as the linear elements. It falls
//!   about 7x from 0 V to 20 V, as a vertical MOSFET's reverse transfer
//!   capacitance does. Gate-source capacitance is linear (it is bootstrapped
//!   by the follower, so its nonlinearity hardly matters).
//! - Body diodes (MOSFETs, the sink) and the rectifier diodes: a smooth
//!   knee into an on-resistance.
//! - The JFET's two gate junctions (gate-source and gate-drain), each
//!   forward-conducting from 0.55 V and breaking down in reverse at
//!   `JFET_BV` (a 50 V high-voltage audio N-JFET archetype: the small
//!   low-noise parts are rated 25 to 50 V, so this front end's 56 V of rail
//!   span needs the top of that range; a cascode would relieve it), into
//!   200 ohm. A 1 k stopper in series with the gate limits the junctions'
//!   forward current, as in real input stages.
//! - The output MOSFETs' gates (rated +-20 V) are protected by a
//!   bidirectional 15 V zener from gate to source, as real followers fit:
//!   when the front end pulls the gate far past the output it conducts
//!   into the stopper instead of the oxide.
//! - The current sink: `I = I_q tanh(v / v_k)` (its compliance, a regulated
//!   MOSFET sink losing regulation about 1 V from its rail) in parallel
//!   with its output resistance.

use super::dk::{Dk, Integrator, MAXK, Netlist, Nonlinear, StepCtx};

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

/// A junction: a smooth knee at `v0` into the on-resistance `r`.
#[inline]
fn diode(v: f64, v0: f64, r: f64) -> (f64, f64) {
    const VS: f64 = 0.03;
    let x = (v - v0) / VS;
    if x < -40.0 {
        return (0.0, 0.0);
    }
    (VS / r * softplus(x), logistic(x) / r)
}

/// A JFET gate junction at `v` (anode gate): forward from 0.55 V, reverse
/// breakdown at `bv`. Current into the gate.
#[inline]
fn junction(v: f64, bv: f64) -> (f64, f64) {
    let (a, da) = diode(v, 0.55, 100.0);
    let (b, db) = diode(-v, bv, JFET_R_BD);
    (a - b, da + db)
}

/// Bidirectional gate zener at `v_gs` (`vz` infinite: none). Current gate
/// to source.
#[inline]
fn zener(v: f64, vz: f64) -> (f64, f64) {
    if !vz.is_finite() {
        return (0.0, 0.0);
    }
    let (a, da) = diode(v, vz, GATE_ZENER_R);
    let (b, db) = diode(-v, vz, GATE_ZENER_R);
    (a - b, da + db)
}

/// A FET in its own polarity (a P device in mirrored coordinates: `v_sg`,
/// `v_sd`).
#[derive(Clone, Copy, Debug)]
pub struct Fet {
    /// A/V^2: `i = k (v_gs - v_t)^2` in saturation.
    pub k: f64,
    pub vt: f64,
    /// `2 n phi_t`, V.
    pub s: f64,
    pub lambda: f64,
}

impl Fet {
    #[inline]
    fn f(&self, x: f64) -> (f64, f64) {
        let z = x / self.s;
        let l = softplus(z);
        (self.s * self.s * l * l, 2.0 * self.s * l * logistic(z))
    }

    /// Drain current and its derivatives `(i, di/dv_gs, di/dv_ds)`.
    #[inline]
    pub fn id(&self, vgs: f64, vds: f64) -> (f64, f64, f64) {
        let (ff, dff) = self.f(vgs - self.vt);
        let (fr, dfr) = self.f(vgs - vds - self.vt);
        let base = self.k * (ff - fr);
        let m = 1.0 + self.lambda * vds.abs();
        let dm = self.lambda * vds.signum();
        (
            base * m,
            self.k * (dff - dfr) * m,
            self.k * dfr * m + base * dm,
        )
    }

    /// The gate voltage that gives `i` at `vds` (bisection).
    pub fn vgs_for(&self, i: f64, vds: f64) -> f64 {
        let (mut lo, mut hi) = (self.vt - 3.0, self.vt + 40.0);
        for _ in 0..200 {
            let m = 0.5 * (lo + hi);
            if self.id(m, vds).0 < i {
                lo = m;
            } else {
                hi = m;
            }
        }
        0.5 * (lo + hi)
    }

    /// Transconductance and output conductance at `i`, `vds`.
    pub fn small_signal(&self, i: f64, vds: f64) -> (f64, f64) {
        let v = self.vgs_for(i, vds);
        let (_, g, d) = self.id(v, vds);
        (g, d)
    }
}

/// Gate-drain charge `q(w)`, `w = v_d - v_g` (mirrored for a P device).
#[derive(Clone, Copy, Debug)]
pub struct DepletionCap {
    pub c0: f64,
    pub v0: f64,
    pub m: f64,
}

impl DepletionCap {
    #[inline]
    pub fn q(&self, w: f64) -> (f64, f64) {
        if w <= 0.0 {
            (self.c0 * w, self.c0)
        } else {
            let b = 1.0 + w / self.v0;
            let p = b.powf(-self.m);
            (
                self.c0 * self.v0 / (1.0 - self.m) * (b * p - 1.0),
                self.c0 * p,
            )
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Topology {
    /// One N device, a constant-current sink as its load.
    SingleEnded,
    /// A complementary pair, both in class A at idle.
    PushPull,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum FrontEnd {
    /// JFET common-source stage (inverting) on its own regulated rails.
    Jfet,
    /// An ideal voltage source at the gate stopper (the output stage alone).
    Ideal,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Supply {
    Regulated,
    /// Transformer and bridge into C-R-C; `mains_hz` None: averaged DC
    /// behind the rectifier's effective source resistance (sag, no ripple).
    Unregulated {
        mains_hz: Option<f64>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Coupling {
    /// Direct, a DC servo trimming the front end's bias.
    Servo,
    /// A coupling capacitor in series with the load (its DC set once).
    Capacitor,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Cgd {
    Nonlinear,
    /// Fixed at its value at the operating point.
    Linear,
    Off,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Load {
    Resistive(f64),
    /// The default load (`ported_2way_8`) as its element network.
    Speaker,
}

#[derive(Clone, Copy, Debug)]
pub struct Params {
    pub topology: Topology,
    pub front_end: FrontEnd,
    pub supply: Supply,
    pub coupling: Coupling,
    pub cgd: Cgd,
    pub load: Load,
    /// Standing current per output device, A.
    pub iq: f64,
    /// Power rails, +-V.
    pub rail: f64,
    /// Output impedance the stage is designed to (the output stage preset).
    pub source_ohm: f64,
    /// Output devices' channel-length modulation, 1/V.
    pub lambda: f64,
    /// Push-pull: the P device's transconductance over the N's, dB.
    pub pp_mismatch_db: f64,
    /// The sink's output resistance, ohm.
    pub r_ccs: f64,
    /// Push-pull: each device's source resistor to the output, ohm.
    pub pp_rs: f64,
    /// JFET junction breakdown, V (infinite: none).
    pub jfet_bv: f64,
    /// Output gate zener, V (infinite: none).
    pub gate_zener_v: f64,
    /// DC servo time constant, s.
    pub servo_tau: f64,
    /// Output coupling capacitor, F.
    pub c_out: f64,
}

impl Params {
    /// The common real setups.
    pub fn preset(name: &str) -> Option<Params> {
        let base = Params {
            topology: Topology::SingleEnded,
            front_end: FrontEnd::Jfet,
            supply: Supply::Regulated,
            coupling: Coupling::Servo,
            cgd: Cgd::Nonlinear,
            load: Load::Speaker,
            iq: 2.0,
            rail: 20.0,
            source_ohm: 0.27,
            lambda: 0.002,
            pp_mismatch_db: 0.5,
            r_ccs: 2000.0,
            pp_rs: 0.1,
            jfet_bv: JFET_BV,
            gate_zener_v: GATE_ZENER_V,
            servo_tau: 1.0,
            c_out: 10e-3,
        };
        Some(match name {
            // Dual regulated rails, direct coupled with a servo.
            "se_follower" => base,
            // Dual unregulated rails from the mains, direct coupled.
            "se_follower_unregulated" => Params {
                supply: Supply::Unregulated {
                    mains_hz: Some(50.0),
                },
                ..base
            },
            // Unregulated, capacitor coupled (as a single-supply build).
            "se_follower_cap" => Params {
                supply: Supply::Unregulated {
                    mains_hz: Some(50.0),
                },
                coupling: Coupling::Capacitor,
                ..base
            },
            // Complementary pair in class A, 1 A each (the same 1.6 A
            // rated peak as the single-ended stage's 2 A).
            "pp_class_a" => Params {
                topology: Topology::PushPull,
                iq: 1.0,
                ..base
            },
            _ => return None,
        })
    }
}

/// Front-end design values.
/// Enough for the gate to reach the output rail plus its V_gs (+27 V) with
/// margin; any higher only raises the JFET's drain-gate stress.
pub const V_FE_POS: f64 = 36.0;
pub const V_FE_NEG: f64 = -20.0;
pub const JFET_IDSS: f64 = 0.024;
pub const JFET_VP: f64 = -1.2;
pub const JFET_I: f64 = 0.012;
/// JFET degeneration `g_m R_s`.
pub const JFET_DEGEN: f64 = 15.0;
pub const R_GATE_BIAS: f64 = 100e3;
/// The JFET's gate stopper.
pub const R_JSTOP: f64 = 1e3;
/// JFET junction reverse breakdown (both junctions), V, and its slope.
pub const JFET_BV: f64 = 50.0;
pub const JFET_R_BD: f64 = 200.0;
/// Output gate protection: bidirectional zener, V, and its slope.
pub const GATE_ZENER_V: f64 = 15.0;
pub const GATE_ZENER_R: f64 = 5.0;
pub const C_IN: f64 = 4.7e-6;
pub const R_STOP: f64 = 220.0;
pub const CGS: f64 = 1.6e-9;
pub const CGD: DepletionCap = DepletionCap {
    c0: 1.5e-9,
    v0: 1.0,
    m: 0.7,
};
pub const MOSFET_VT: f64 = 4.0;
/// `2 n phi_t`, n = 1.6 at 300 K.
pub const MOSFET_S: f64 = 2.0 * 1.6 * 0.02585;
/// Supply: rectifier source resistance (winding + diode), its averaged
/// equivalent, C-R-C values.
pub const R_WIND: f64 = 0.1;
pub const R_AVG: f64 = 0.4;
pub const C_RES1: f64 = 22e-3;
pub const R_FILT: f64 = 0.1;
pub const C_RES2: f64 = 22e-3;

#[derive(Clone, Copy, Debug)]
struct PortMap {
    n_ds: usize,
    n_gs: usize,
    p_sd: Option<usize>,
    p_sg: Option<usize>,
    ccs: Option<usize>,
    j_ds: Option<usize>,
    j_gs: Option<usize>,
    rect_p: Option<usize>,
    rect_n: Option<usize>,
}

#[derive(Clone, Copy, Debug)]
pub struct Devices {
    pub n: Fet,
    pub p: Fet,
    pub jfet: Fet,
    pub ccs_i: f64,
    pub ccs_vk: f64,
    pub cgd: Option<DepletionCap>,
    pub jfet_bv: f64,
    pub zener_v: f64,
    ports: PortMap,
    /// Nonlinear Cgd states (N, P): charge and current at the last sample.
    cq: [(f64, f64); 2],
    /// Device currents at the last accepted sample (N drain, P drain, sink).
    pub i_dev: [f64; 3],
    pub mon: Monitor,
}

/// Junction stress extremes over accepted samples (reset by the caller).
#[derive(Clone, Copy, Debug, Default)]
pub struct Monitor {
    /// JFET drain-gate and source-gate reverse voltage, V.
    pub j_vdg_max: f64,
    pub j_vsg_max: f64,
    /// JFET gate current extremes (into the gate), A.
    pub j_ig_max: f64,
    pub j_ig_min: f64,
    /// Output gate-source voltage magnitude, V, and zener current, A.
    pub vgs_max: f64,
    pub zener_i_max: f64,
}

impl Devices {
    #[inline]
    fn cgd_current(&self, ctx: StepCtx, which: usize, w: f64) -> (f64, f64, f64) {
        let cap = self.cgd.expect("cgd");
        let (q, c) = cap.q(w);
        let (q0, i0) = self.cq[which];
        match ctx.integ {
            Integrator::Trapezoidal => (2.0 / ctx.h * (q - q0) - i0, 2.0 * c / ctx.h, q),
            Integrator::BackwardEuler => ((q - q0) / ctx.h, c / ctx.h, q),
        }
    }

    /// Output device `which` (0: N, 1: P) on its ports, in its own polarity.
    #[inline]
    fn fet_ports(
        &self,
        ctx: StepCtx,
        which: usize,
        v: &[f64],
        i: &mut [f64],
        jac: &mut [[f64; MAXK]; MAXK],
    ) {
        let pm = self.ports;
        let (fet, ds, gs) = if which == 0 {
            (&self.n, pm.n_ds, pm.n_gs)
        } else {
            (&self.p, pm.p_sd.expect("P"), pm.p_sg.expect("P"))
        };
        i[ds] = 0.0;
        i[gs] = 0.0;
        let (a, dg, dd) = fet.id(v[gs], v[ds]);
        // Body diode (source to drain).
        let (b, db) = diode(-v[ds], 0.6, 0.02);
        i[ds] += a - b;
        jac[ds][gs] += dg;
        jac[ds][ds] += dd + db;
        let (z, dz) = zener(v[gs], self.zener_v);
        i[gs] += z;
        jac[gs][gs] += dz;
        if self.cgd.is_some() {
            let (c, g, _) = self.cgd_current(ctx, which, v[ds] - v[gs]);
            i[ds] += c;
            i[gs] -= c;
            jac[ds][ds] += g;
            jac[ds][gs] -= g;
            jac[gs][ds] -= g;
            jac[gs][gs] += g;
        }
    }
}

impl Nonlinear for Devices {
    fn eval(&self, ctx: StepCtx, v: &[f64], i: &mut [f64], jac: &mut [[f64; MAXK]; MAXK]) {
        let pm = self.ports;
        self.fet_ports(ctx, 0, v, i, jac);
        if pm.p_sd.is_some() {
            self.fet_ports(ctx, 1, v, i, jac);
        }
        if let Some(c) = pm.ccs {
            let x = v[c] / self.ccs_vk;
            let t = x.tanh();
            let (b, db) = diode(-v[c], 0.6, 0.02);
            i[c] = self.ccs_i * t - b;
            jac[c][c] = self.ccs_i / self.ccs_vk * (1.0 - t * t) + db;
        }
        if let (Some(ds), Some(gs)) = (pm.j_ds, pm.j_gs) {
            let (a, dg, dd) = self.jfet.id(v[gs], v[ds]);
            i[ds] = a;
            jac[ds][gs] = dg;
            jac[ds][ds] = dd;
            // Gate-source junction: current into the gate, out at the
            // source (port gs, g to s).
            let (g, dgg) = junction(v[gs], self.jfet_bv);
            // Gate-drain junction, `v_gd = v_gs - v_ds`: current g to d is
            // g to s (port gs) then s to d (against port ds).
            let (h, dh) = junction(v[gs] - v[ds], self.jfet_bv);
            i[gs] = g + h;
            i[ds] -= h;
            jac[gs][gs] = dgg + dh;
            jac[gs][ds] = -dh;
            jac[ds][gs] -= dh;
            jac[ds][ds] += dh;
        }
        for r in [pm.rect_p, pm.rect_n].into_iter().flatten() {
            let (a, d) = diode(v[r], 0.75, 0.01);
            i[r] = a;
            jac[r][r] = d;
        }
    }

    fn commit(&mut self, ctx: StepCtx, v: &[f64]) {
        let pm = self.ports;
        self.i_dev[0] = self.n.id(v[pm.n_gs], v[pm.n_ds]).0;
        if self.cgd.is_some() {
            let (c, _, q) = self.cgd_current(ctx, 0, v[pm.n_ds] - v[pm.n_gs]);
            self.cq[0] = (q, c);
        }
        if let (Some(sd), Some(sg)) = (pm.p_sd, pm.p_sg) {
            self.i_dev[1] = self.p.id(v[sg], v[sd]).0;
            if self.cgd.is_some() {
                let (c, _, q) = self.cgd_current(ctx, 1, v[sd] - v[sg]);
                self.cq[1] = (q, c);
            }
        }
        if let Some(c) = pm.ccs {
            self.i_dev[2] = self.ccs_i * (v[c] / self.ccs_vk).tanh();
        }
        let m = &mut self.mon;
        for gs in [Some(pm.n_gs), pm.p_sg].into_iter().flatten() {
            m.vgs_max = m.vgs_max.max(v[gs].abs());
            m.zener_i_max = m.zener_i_max.max(zener(v[gs], self.zener_v).0.abs());
        }
        if let (Some(ds), Some(gs)) = (pm.j_ds, pm.j_gs) {
            m.j_vdg_max = m.j_vdg_max.max(v[ds] - v[gs]);
            m.j_vsg_max = m.j_vsg_max.max(-v[gs]);
            let ig = junction(v[gs], self.jfet_bv).0 + junction(v[gs] - v[ds], self.jfet_bv).0;
            m.j_ig_max = m.j_ig_max.max(ig);
            m.j_ig_min = m.j_ig_min.min(ig);
        }
    }
}

/// Output rows.
pub const O_OUT: usize = 0;
pub const O_SRC: usize = 1;
pub const O_GATE: usize = 2;
pub const O_VP: usize = 3;
pub const O_VN: usize = 4;
pub const O_DRIVE: usize = 5;

/// Derived values.
#[derive(Clone, Copy, Debug)]
pub struct Values {
    pub n: Fet,
    pub p: Fet,
    pub gm_n: f64,
    pub gm_p: f64,
    pub vgs_n: f64,
    pub vsg_p: f64,
    /// N gate DC (the front end's drain), V.
    pub v_gate: f64,
    pub jfet: Fet,
    pub r_d: f64,
    pub r_sj: f64,
    pub v_gate_bias: f64,
    pub cgd_q: f64,
    pub ccs_i: f64,
    /// Source behind the rectifier (peak or DC), V.
    pub e_src: f64,
    /// The stage's own small-signal output impedance, ohm.
    pub z_out: f64,
}

/// `K` so that `g_m` at `i`, `vds` is `gm`.
fn k_for_gm(gm: f64, i: f64, vds: f64, lambda: f64) -> f64 {
    let (mut lo, mut hi) = (1e-3f64.ln(), 1e3f64.ln());
    for _ in 0..100 {
        let m = 0.5 * (lo + hi);
        let f = Fet {
            k: m.exp(),
            vt: MOSFET_VT,
            s: MOSFET_S,
            lambda,
        };
        if f.small_signal(i, vds).0 < gm {
            lo = m;
        } else {
            hi = m;
        }
    }
    (0.5 * (lo + hi)).exp()
}

pub fn values(p: &Params) -> Values {
    let vds = p.rail;
    // Output conductance target 1/source_ohm = sum of g_m and g_ds (and the
    // sink's 1/R).
    let g_total = 1.0 / p.source_ohm;
    let gds = p.lambda * p.iq / (1.0 + p.lambda * vds);
    let (gm_n, gm_p) = match p.topology {
        Topology::SingleEnded => (g_total - gds - 1.0 / p.r_ccs, 0.0),
        Topology::PushPull => {
            // Each branch: 1/(gm + gds) in series with its source
            // resistor; the two in parallel make source_ohm.
            let r = 10f64.powf(p.pp_mismatch_db / 20.0);
            let z = |gm_n: f64| {
                let b = |gm: f64| 1.0 / (1.0 / (gm + gds) + p.pp_rs);
                1.0 / (b(gm_n) + b(gm_n * r))
            };
            let (mut lo, mut hi) = (1e-3f64, 1e3f64);
            for _ in 0..200 {
                let m = (lo * hi).sqrt();
                if z(m) > p.source_ohm {
                    lo = m;
                } else {
                    hi = m;
                }
            }
            let gm_n = (lo * hi).sqrt();
            (gm_n, gm_n * r)
        }
    };
    let mk = |gm: f64| Fet {
        k: k_for_gm(gm, p.iq, vds, p.lambda),
        vt: MOSFET_VT,
        s: MOSFET_S,
        lambda: p.lambda,
    };
    let n = mk(gm_n);
    let pf = if gm_p > 0.0 { mk(gm_p) } else { n };
    let vgs_n = n.vgs_for(p.iq, vds);
    let vsg_p = pf.vgs_for(p.iq, vds);
    let v_gate = vgs_n;
    let jfet = Fet {
        k: JFET_IDSS / (JFET_VP * JFET_VP),
        vt: JFET_VP,
        s: 2.0 * 1.3 * 0.02585,
        lambda: 0.005,
    };
    // JFET bias: its source on the front end's negative rail through R_sj.
    let r_sj0 = {
        let (g, _) = jfet.small_signal(JFET_I, 15.0);
        JFET_DEGEN / g
    };
    let v_s = V_FE_NEG + JFET_I * r_sj0;
    let vds_j = v_gate - v_s;
    let vgs_j = jfet.vgs_for(JFET_I, vds_j);
    let r_d = (V_FE_POS - v_gate) / JFET_I;
    let cgd_q = CGD.c0 * (1.0 + (p.rail - v_gate) / CGD.v0).powf(-CGD.m);
    let ccs_i = p.iq - (2.0 * p.rail) / p.r_ccs * 0.5;
    let i_pos = p.iq;
    let e_src = match p.supply {
        Supply::Regulated => p.rail,
        Supply::Unregulated { mains_hz: None } => p.rail + i_pos * (R_AVG + R_FILT),
        // Starting guess; refined against the settled rail.
        Supply::Unregulated { mains_hz: Some(_) } => p.rail + 0.75 + i_pos * 4.0 * R_WIND + 1.0,
    };
    let z_out = match p.topology {
        Topology::SingleEnded => 1.0 / (gm_n + gds + 1.0 / p.r_ccs),
        Topology::PushPull => {
            let b = |gm: f64| 1.0 / (1.0 / (gm + gds) + p.pp_rs);
            1.0 / (b(gm_n) + b(gm_p))
        }
    };
    Values {
        n,
        p: pf,
        gm_n,
        gm_p,
        vgs_n,
        vsg_p,
        v_gate,
        jfet,
        r_d,
        r_sj: r_sj0,
        v_gate_bias: v_s + vgs_j,
        cgd_q,
        ccs_i,
        e_src,
        z_out,
    }
}

pub struct Built {
    pub net: Netlist,
    pub dev: Devices,
    pub vals: Values,
    pub u_in: usize,
    /// The bias source the servo trims (JFET gate bias, or the ideal drive).
    pub u_bias: usize,
    pub u_rail: [usize; 2],
    pub u_fe: Option<[usize; 2]>,
    pub u_spread: Option<usize>,
    pub nu: usize,
}

pub fn build(p: &Params) -> Built {
    let vals = values(p);
    let mut n = Netlist::default();
    // Rails.
    let vp = n.node();
    let vn = n.node();
    let mut rect = (None, None);
    let u_rail = match p.supply {
        Supply::Regulated => [n.vsrc(vp, 0), n.vsrc(vn, 0)],
        Supply::Unregulated { mains_hz } => {
            let mut us = [0; 2];
            for (side, rail) in [(0usize, vp), (1, vn)] {
                let t1 = n.node();
                let c1 = n.node();
                us[side] = n.vsrc(t1, 0);
                if mains_hz.is_some() {
                    let t2 = n.node();
                    n.r(t1, t2, R_WIND);
                    if side == 0 {
                        rect.0 = Some((t2, c1));
                    } else {
                        rect.1 = Some((c1, t2));
                    }
                } else {
                    n.r(t1, c1, R_AVG);
                }
                n.c(c1, 0, C_RES1);
                n.r(c1, rail, R_FILT);
                n.c(rail, 0, C_RES2);
                n.r(rail, 0, 1000.0);
            }
            us
        }
    };
    // Front end, its output node `drv` (the N gate stopper's far end).
    let drv = n.node();
    let (u_in, u_bias, u_fe, jports) = match p.front_end {
        FrontEnd::Jfet => {
            let fp = n.node();
            let fneg = n.node();
            let u_fe = [n.vsrc(fp, 0), n.vsrc(fneg, 0)];
            let inp = n.node();
            let jg = n.node();
            let js = n.node();
            let vb = n.node();
            let jc = n.node();
            let u_in = n.vsrc(inp, 0);
            n.c(inp, jc, C_IN);
            let u_bias = n.vsrc(vb, 0);
            n.r(jc, vb, R_GATE_BIAS);
            n.r(jc, jg, R_JSTOP);
            n.r(js, fneg, vals.r_sj);
            n.r(fp, drv, vals.r_d);
            // The JFET's own capacitances (small-signal device).
            n.c(jg, drv, 3e-12);
            n.c(jg, js, 10e-12);
            (u_in, u_bias, Some(u_fe), Some((drv, js, jg)))
        }
        FrontEnd::Ideal => {
            let u = n.vsrc(drv, 0);
            (u, u, None, None)
        }
    };
    // Output devices.
    let out = n.node();
    let pp = p.topology == Topology::PushPull;
    // Source nodes: the output itself, or each device's own source behind
    // its resistor (push-pull).
    let own_sources = pp && p.pp_rs > 0.0;
    let sn = if own_sources { n.node() } else { out };
    let gn = n.node();
    n.r(drv, gn, R_STOP);
    n.c(gn, sn, CGS);
    if p.cgd == Cgd::Linear {
        n.c(gn, vp, vals.cgd_q);
    }
    let (gp, ssp, u_spread) = if pp {
        let ssp = if own_sources {
            n.r(sn, out, p.pp_rs);
            let ssp = n.node();
            n.r(ssp, out, p.pp_rs);
            ssp
        } else {
            out
        };
        let sp = n.node();
        let gp = n.node();
        let u = n.vsrc(drv, sp);
        n.r(sp, gp, R_STOP);
        n.c(gp, ssp, CGS);
        if p.cgd == Cgd::Linear {
            n.c(gp, vn, vals.cgd_q);
        }
        (Some(gp), ssp, Some(u))
    } else {
        n.r(out, vn, p.r_ccs);
        (None, out, None)
    };
    // Load.
    let lo = match p.coupling {
        Coupling::Servo => out,
        Coupling::Capacitor => {
            let lo = n.node();
            n.c(out, lo, p.c_out);
            // Its DC path (the speaker terminal's bleeder).
            n.r(lo, 0, 10e3);
            lo
        }
    };
    match p.load {
        Load::Resistive(r) => n.r(lo, 0, r),
        Load::Speaker => speaker(&mut n, lo, 0),
    }
    // Ports.
    let n_ds = n.port(vp, sn);
    let n_gs = n.port(gn, sn);
    let (p_sd, p_sg, ccs) = match gp {
        Some(gp) => (Some(n.port(ssp, vn)), Some(n.port(ssp, gp)), None),
        None => (None, None, Some(n.port(out, vn))),
    };
    let (j_ds, j_gs) = match jports {
        Some((d, s, g)) => (Some(n.port(d, s)), Some(n.port(g, s))),
        None => (None, None),
    };
    let rect_p = rect.0.map(|(a, b)| n.port(a, b));
    let rect_n = rect.1.map(|(a, b)| n.port(a, b));
    // Outputs (order fixed by O_*).
    n.output(lo, 0);
    n.output(out, 0);
    n.output(gn, 0);
    n.output(vp, 0);
    n.output(vn, 0);
    n.output(drv, 0);
    let nu = n.vsrc.len() + n.isrc.len();
    let dev = Devices {
        n: vals.n,
        p: vals.p,
        jfet: vals.jfet,
        ccs_i: vals.ccs_i,
        ccs_vk: 1.0,
        cgd: (p.cgd == Cgd::Nonlinear).then_some(CGD),
        jfet_bv: p.jfet_bv,
        zener_v: p.gate_zener_v,
        ports: PortMap {
            n_ds,
            n_gs,
            p_sd,
            p_sg,
            ccs,
            j_ds,
            j_gs,
            rect_p,
            rect_n,
        },
        cq: [(0.0, 0.0); 2],
        i_dev: [0.0; 3],
        mon: Monitor::default(),
    };
    Built {
        net: n,
        dev,
        vals,
        u_in,
        u_bias,
        u_rail,
        u_fe,
        u_spread,
        nu,
    }
}

/// The default load (`ported_2way_8`) as elements between `o` and `g`.
pub fn speaker(n: &mut Netlist, o: usize, g: usize) {
    use std::f64::consts::TAU;
    let w1 = n.node();
    let w2 = n.node();
    let w3 = n.node();
    n.r(o, w1, 5.8);
    n.l(w1, w2, 0.55e-3);
    n.l(w2, w3, 0.34e-3);
    n.r(w2, w3, 17.0);
    let (res, fs, qms, fb, alpha, rb) = (39.0, 66.0, 4.8, 47.0, 0.89, 1.3);
    let w0 = TAU * fs;
    let lces = res / (w0 * qms);
    let cmes = 1.0 / (w0 * w0 * lces);
    let lceb = lces / alpha;
    let cmep = 1.0 / ((TAU * fb).powi(2) * lceb);
    n.r(w3, g, res);
    n.l(w3, g, lces);
    n.c(w3, g, cmes);
    let w4 = n.node();
    let w5 = n.node();
    n.r(w3, w4, rb);
    n.l(w4, w5, lceb);
    n.c(w5, g, cmep);
    let t1 = n.node();
    let t2 = n.node();
    n.r(o, t1, 7.4);
    n.c(t1, t2, 4.5e-6);
    n.l(t2, g, 0.033e-3);
}

/// The speaker network's impedance at `f` (ohm, complex as (re, im)).
pub fn speaker_z(f: f64) -> (f64, f64) {
    use std::f64::consts::TAU;
    #[derive(Clone, Copy)]
    struct C(f64, f64);
    let add = |a: C, b: C| C(a.0 + b.0, a.1 + b.1);
    let inv = |a: C| {
        let d = a.0 * a.0 + a.1 * a.1;
        C(a.0 / d, -a.1 / d)
    };
    let par = |a: C, b: C| inv(add(inv(a), inv(b)));
    let w = TAU * f;
    let r = |x: f64| C(x, 0.0);
    let l = |x: f64| C(0.0, w * x);
    let c = |x: f64| C(0.0, -1.0 / (w * x));
    let (res, fs, qms, fb, alpha, rb) = (39.0, 66.0, 4.8, 47.0, 0.89, 1.3);
    let w0 = TAU * fs;
    let lces = res / (w0 * qms);
    let cmes = 1.0 / (w0 * w0 * lces);
    let lceb = lces / alpha;
    let cmep = 1.0 / ((TAU * fb).powi(2) * lceb);
    let port = add(add(r(rb), l(lceb)), c(cmep));
    let motional = par(par(par(r(res), l(lces)), c(cmes)), port);
    let woofer = add(
        add(add(r(5.8), l(0.55e-3)), par(l(0.34e-3), r(17.0))),
        motional,
    );
    let tweeter = add(add(r(7.4), c(4.5e-6)), l(0.033e-3));
    let z = par(woofer, tweeter);
    (z.0, z.1)
}

/// A runnable amp.
#[derive(Clone)]
pub struct Amp {
    pub dk: Dk,
    pub dev: Devices,
    pub u: Vec<f64>,
    pub params: Params,
    pub vals: Values,
    pub rate: f64,
    u_in: usize,
    u_bias: usize,
    u_rail: [usize; 2],
    /// Bias source value before the servo's trim.
    bias0: f64,
    pub servo: f64,
    servo_on: bool,
    /// Servo integration sign (the front end inverts).
    servo_sign: f64,
    /// Input volts per unit sample.
    pub in_scale: f64,
    /// Output units per load volt.
    pub out_scale: f64,
    /// The source's own swing limit (sample units, soft).
    pub in_limit: f64,
    /// Rectifier peak voltage per rail (mains).
    e_src: f64,
    mains_hz: Option<f64>,
    pub t: u64,
    pub out: [f64; 8],
    /// Retry solvers at h/2, h/4, h/8 (audio rate only), built once.
    sub: Vec<Dk>,
    /// Sources of the last accepted sample, and the interpolation scratch.
    u_prev: Vec<f64>,
    u_mid: Vec<f64>,
    pub solve: SolveStats,
}

/// How samples were solved.
#[derive(Clone, Copy, Debug, Default)]
pub struct SolveStats {
    pub samples: u64,
    /// Failed at the full step, then solved by substeps (count per level).
    pub rescued: [u64; 3],
    /// Every retry failed: the last valid state was kept.
    pub held: u64,
}

/// Newton cap per solve (full step and each substep). Worst-case work per
/// sample: (1 + 2 + 4 + 8) caps.
pub const MAX_ITER: usize = 16;

impl Amp {
    /// Build, settle, and calibrate: 0 dBFS at 1 kHz into 8 ohm puts the
    /// rated 1.6 A peak (12.8 V) on the load (the layer preset's +80 %
    /// current swing of the 2 A single-ended stage), and the output is
    /// normalised to unit small-signal gain there. The input scale does not
    /// change with the load (a fixed source).
    pub fn new(params: Params, rate: f64) -> Self {
        let cal = if params.load == Load::Resistive(8.0) {
            None
        } else {
            let twin = Amp::uncalibrated(
                Params {
                    load: Load::Resistive(8.0),
                    ..params
                },
                rate,
            );
            Some(twin.calibration())
        };
        let mut a = Amp::uncalibrated(params, rate);
        let (i, o) = cal.unwrap_or_else(|| a.calibration());
        a.in_scale = i;
        a.out_scale = o;
        a
    }

    fn calibration(&self) -> (f64, f64) {
        let g = self.clone().small_signal_gain(1000.0);
        let v_rated = 12.8;
        (v_rated / g.abs(), g.signum() / v_rated)
    }

    pub fn uncalibrated(params: Params, rate: f64) -> Self {
        let b = build(&params);
        let mut u = vec![0.0; b.nu];
        let (bias0, servo_sign) = match params.front_end {
            FrontEnd::Jfet => (b.vals.v_gate_bias, 1.0),
            FrontEnd::Ideal => (b.vals.v_gate, -1.0),
        };
        if let Some(fe) = b.u_fe {
            u[fe[0]] = V_FE_POS;
            u[fe[1]] = V_FE_NEG;
        }
        if let Some(s) = b.u_spread {
            u[s] = b.vals.vgs_n + b.vals.vsg_p + 2.0 * params.pp_rs * params.iq;
        }
        let mains_hz = match params.supply {
            Supply::Unregulated { mains_hz } => mains_hz,
            Supply::Regulated => None,
        };
        let dc = Dk::new(&b.net, 1e-3, Integrator::BackwardEuler);
        let mut a = Amp {
            dk: dc,
            dev: b.dev,
            u,
            params,
            vals: b.vals,
            rate,
            u_in: b.u_in,
            u_bias: b.u_bias,
            u_rail: b.u_rail,
            bias0,
            servo: 0.0,
            servo_on: true,
            servo_sign,
            in_scale: 1.0,
            out_scale: 1.0,
            in_limit: 8.0,
            e_src: b.vals.e_src,
            mains_hz: None,
            t: 0,
            out: [0.0; 8],
            sub: Vec::new(),
            u_prev: vec![0.0; b.nu],
            u_mid: vec![0.0; b.nu],
            solve: SolveStats::default(),
        };
        a.dk.max_dv = 5.0;
        // DC settle (backward Euler damps every mode): sources ramped, the
        // servo fast, rails held at their source's peak.
        let ramp = 300usize;
        for s in 0..8000usize {
            let r = (s as f64 / ramp as f64).min(1.0);
            a.set_rails(r, None);
            if let Some(fe) = b.u_fe {
                a.u[fe[0]] = V_FE_POS * r;
                a.u[fe[1]] = V_FE_NEG * r;
            }
            a.step_raw(0.0, 0.03, 1e-3);
        }
        // Mains: run the rectifier at a fine step and trim the source peak
        // so the rail averages its nominal value.
        if let Some(hz) = mains_hz {
            let h = 2e-5;
            let mut fine = Dk::new(&b.net, h, Integrator::BackwardEuler);
            fine.max_dv = 5.0;
            fine.take_state(&a.dk);
            a.dk = fine;
            let per = (1.0 / (hz * h)).round() as usize;
            for _ in 0..4 {
                let mut mean = 0.0;
                let n = 15 * per;
                for s in 0..n {
                    let ph = std::f64::consts::TAU * hz * s as f64 * h;
                    a.set_rails(1.0, Some(ph));
                    a.step_raw(0.0, 0.05, h);
                    if s >= n - per {
                        mean += a.out[O_VP] / per as f64;
                    }
                }
                a.e_src *= params.rail / mean;
            }
        }
        let mut dk = Dk::new(&b.net, 1.0 / rate, Integrator::Trapezoidal);
        dk.take_state(&a.dk);
        dk.max_dv = 5.0;
        a.dk = dk;
        a.sub = (1..=3)
            .map(|l| {
                let mut d = Dk::new(
                    &b.net,
                    1.0 / (rate * (1u32 << l) as f64),
                    Integrator::Trapezoidal,
                );
                d.max_dv = 5.0;
                d
            })
            .collect();
        a.set_max_iter(
            std::env::var("DK_MAX_ITER")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(MAX_ITER),
        );
        a.u_prev.copy_from_slice(&a.u);
        a.mains_hz = mains_hz;
        a.t = 0;
        if params.coupling == Coupling::Capacitor {
            // A trimmed bias, not a servo.
            a.servo_on = false;
        }
        for _ in 0..(0.3 * rate) as usize {
            a.tick_volts(0.0);
        }
        a
    }

    fn set_rails(&mut self, r: f64, phase: Option<f64>) {
        let e = match phase {
            Some(ph) => self.e_src * ph.sin().abs(),
            None => self.e_src,
        };
        self.u[self.u_rail[0]] = e * r;
        self.u[self.u_rail[1]] = -e * r;
    }

    /// One solver step with the input `v_in` (volts at the source).
    #[inline]
    fn step_raw(&mut self, v_in: f64, tau: f64, h: f64) {
        match self.params.front_end {
            FrontEnd::Jfet => {
                self.u[self.u_in] = v_in;
                self.u[self.u_bias] = self.bias0 + self.servo;
            }
            FrontEnd::Ideal => {
                self.u[self.u_in] = self.bias0 + self.servo + v_in;
            }
        }
        self.solve.samples += 1;
        let ok = self.dk.step(&self.u, &mut self.dev, &mut self.out) || self.substep();
        if !ok {
            // Keep the last valid state (nothing was committed) and its
            // outputs; the servo does not integrate a sample that was not
            // solved.
            self.solve.held += 1;
            return;
        }
        self.u_prev.copy_from_slice(&self.u);
        if self.servo_on {
            // A linear integrator on the output; its own output is limited
            // (an op-amp's swing, here +-3 V at the injection point), so a
            // clipping or failing stretch cannot wind it up without bound.
            let e = self.out[O_SRC];
            let e = if e.is_finite() { e } else { 0.0 };
            self.servo = (self.servo + self.servo_sign * h / tau * e / self.servo_dc_gain())
                .clamp(-3.0, 3.0);
        }
    }

    /// Retry a failed sample at h/2, h/4, h/8 from the last valid state,
    /// the sources interpolated linearly across it. Every substep must pass
    /// the solver's own acceptance; a level that fails leaves no trace.
    fn substep(&mut self) -> bool {
        let saved = self.dev;
        for lvl in 0..self.sub.len() {
            let n = 2usize << lvl;
            let sd = &mut self.sub[lvl];
            sd.take_state(&self.dk);
            let mut ok = true;
            for j in 1..=n {
                let t = j as f64 / n as f64;
                for ((m, &a), &b) in self.u_mid.iter_mut().zip(&self.u_prev).zip(&self.u) {
                    *m = a + t * (b - a);
                }
                if !sd.step(&self.u_mid, &mut self.dev, &mut self.out) {
                    ok = false;
                    break;
                }
            }
            if ok {
                self.dk.take_state(&self.sub[lvl]);
                self.solve.rescued[lvl] += 1;
                return true;
            }
            self.dev = saved;
        }
        false
    }

    pub fn set_max_iter(&mut self, n: usize) {
        self.dk.max_iter = n;
        for d in &mut self.sub {
            d.max_iter = n;
        }
    }

    /// The source's swing limit applied to a sample: a soft knee
    /// (`x / (1 + (|x|/L)^8)^(1/8)`, transparent below about L/2) written
    /// so that it cannot overflow: above L it is `sign(x) L (1 +
    /// (L/|x|)^8)^(-1/8)`, which tends to the signed limit.
    #[inline]
    pub fn limit(&self, x: f64) -> f64 {
        if !x.is_finite() {
            return 0.0;
        }
        let l = self.in_limit;
        let a = x.abs() / l;
        if a <= 1.0 {
            x / (1.0 + a.powi(8)).powf(0.125)
        } else {
            x.signum() * l * (1.0 + a.recip().powi(8)).powf(-0.125)
        }
    }

    fn servo_dc_gain(&self) -> f64 {
        match self.params.front_end {
            FrontEnd::Jfet => 5.0,
            FrontEnd::Ideal => 1.0,
        }
    }

    #[inline]
    fn tick_volts(&mut self, v_in: f64) {
        if let Some(hz) = self.mains_hz {
            let ph = std::f64::consts::TAU * hz * self.t as f64 / self.rate;
            self.set_rails(1.0, Some(ph));
        }
        self.t += 1;
        let h = 1.0 / self.rate;
        let tau = self.params.servo_tau;
        self.step_raw(v_in, tau, h);
    }

    /// One sample in, the load sample out (all outputs in `self.out`).
    #[inline]
    pub fn tick(&mut self, x: f64) -> f64 {
        // A real source cannot swing without bound.
        let x = self.limit(x);
        self.tick_volts(self.in_scale * x);
        // The load cannot swing past what the rails allow (a body diode
        // beyond them; twice the rail through a charged coupling
        // capacitor): the final guard, past the solver's own acceptance.
        let bound = match self.params.coupling {
            Coupling::Servo => self.params.rail + 2.0,
            Coupling::Capacitor => 2.0 * self.params.rail + 2.0,
        };
        let v = self.out[O_OUT];
        let v = if v.is_finite() {
            v.clamp(-bound, bound)
        } else {
            0.0
        };
        v * self.out_scale
    }

    /// Signed output volts per input volt at `f` (small signal).
    fn small_signal_gain(mut self, f: f64) -> f64 {
        let amp = 0.002;
        let n_settle = (0.2 * self.rate) as usize;
        let n = ((0.1 * self.rate) as usize).max((self.rate / f) as usize);
        let w = std::f64::consts::TAU * f / self.rate;
        let (mut c, mut s) = (0.0, 0.0);
        for k in 0..n_settle + n {
            let x = amp * (w * k as f64).sin();
            self.tick_volts(x);
            if k >= n_settle {
                c += self.out[O_OUT] * (w * k as f64).cos();
                s += self.out[O_OUT] * (w * k as f64).sin();
            }
        }
        s.signum() * 2.0 * c.hypot(s) / n as f64 / amp
    }

    pub fn rails(&self) -> (f64, f64) {
        (self.out[O_VP], self.out[O_VN])
    }

    pub fn source_peak_v(&self) -> f64 {
        self.e_src
    }
}
