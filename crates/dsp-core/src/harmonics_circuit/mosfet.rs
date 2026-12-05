//! The zero-feedback class A MOSFET follower amp
//! ([`MosfetFollowerCircuit`]) as a runtime circuit.
//!
//! Output stage: a vertical power MOSFET as a source follower, drain on the
//! positive rail, its source the output, a constant-current sink to the
//! negative rail as its load (single-ended class A), or a complementary
//! pair biased into class A (push-pull, a bias spreader between the gates,
//! each source through its own resistor to the shared output node). Front
//! end: an N-JFET common-source stage with source degeneration on its own
//! regulated rails, AC coupled at its gate (4.7 uF into a 100 k bias), its
//! drain driving the MOSFET gate through a 220 ohm stopper. Supply:
//! regulated, or a transformer and bridge into C-R-C reservoirs per rail,
//! fed from the mains (ripple) or with the rectifier's drop and resistance
//! averaged out. Output: direct with a DC servo (an integrator trimming the
//! front end's bias, its own output limited to +-3 V), or a 10 mF coupling
//! capacitor.
//!
//! Device equations:
//! - FETs (the power MOSFETs and the JFET): the EKV interpolation
//!   `i = K [F(v_gs - V_t) - F(v_gd - V_t)] (1 + lambda |v_ds|)`,
//!   `F(x) = s^2 ln^2(1 + e^(x/s))`, `s = 2 n phi_t`. One smooth function
//!   gives the square law in saturation, the triode region below it and an
//!   exponential subthreshold tail (Enz, Krummenacher and Vittoz, "An
//!   analytical MOS transistor model valid in all regions of operation",
//!   Analog Integrated Circuits and Signal Processing 8, 1995). Vertical
//!   power MOSFETs follow the square law over the class A currents (a few
//!   amps); their mobility reduction at high current is left out (it would
//!   lower H2 slightly at the current peaks).
//! - Gate-drain capacitance: the depletion law of the drain overlap,
//!   `C(v_dg) = C0 / (1 + v_dg / V0)^0.7` for `v_dg >= 0` (C0 at and below
//!   zero, where the overlap is in accumulation), integrated to a charge
//!   and discretised by the same rule as the linear elements. It falls
//!   about 7x from 0 V to 20 V, as a vertical MOSFET's reverse transfer
//!   capacitance does. The gate-source capacitance is linear (the follower
//!   bootstraps it, so its nonlinearity hardly matters).
//! - Body diodes (the MOSFETs and the sink), the output gate's zener and
//!   the rectifier diodes: a smooth knee into an on-resistance.
//! - The JFET's two gate junctions (gate-source and gate-drain), each
//!   forward-conducting from 0.55 V and breaking down in reverse at the
//!   configured rating into 200 ohm. A 1 k stopper limits their forward
//!   current, as in real input stages. The drain-gate avalanche is what
//!   sets the DC the input capacitor keeps after a hard clip (the
//!   blocking), so the rating is a parameter.
//! - The output gates (rated +-20 V) are protected by a bidirectional
//!   zener from gate to source, as real followers fit: when the front end
//!   pulls the gate far past the output it conducts into the stopper
//!   instead of the oxide.
//! - The current sink: `I = I_q tanh(v / 1 V)` (a regulated sink losing
//!   regulation about 1 V from its rail) in parallel with its output
//!   resistance and its body diode.
//!
//! **Scaling.** The source drives `drive_v` peak for a 0 dBFS 1 kHz sine
//! (a fixed source: the input scale does not follow the load), and the
//! output is normalised so the small-signal gain at 1 kHz into the nominal
//! 8 ohm is 1 (as the layers with their output stage normalised to the
//! midband). So 0 dBFS at 1 kHz gives 12.8 V peak into 8 ohm at the
//! reference drive, and the 1 kHz level follows `1/gm` into other loads,
//! as the hardware's does.

use super::fast_math::softplus_slope;
use super::mosfet_supply::{BLEEDER, R_AVG, Rail};
use crate::harmonics_circuit::devices::{MAXOFF, Nonlinear};
use crate::harmonics_circuit::dk::{Dk, DkState, Elem, Integrator, MAXK, Netlist, StepCtx};
use crate::harmonics_circuit::load::{LoadFit, LoadState};
use crate::harmonics_circuit::newton;
use crate::output_stage::Load;
use audivane_protocol::circuit::{FollowerTopology, MosfetFollowerCircuit, OutputCoupling};
use audivane_protocol::{ImpedanceCurve, ImpedancePoint};
use std::collections::HashMap;
use std::f64::consts::TAU;
use std::sync::{Mutex, OnceLock};

/// Iterations left below which a sample gets no substep retry (a spent
/// budget).
pub const MIN_SUB_ITER: usize = 8;
/// Most samples one step may span after a spent budget skipped some.
pub const MAX_LAG: usize = 4;
/// Newton iterations per attempt: the full step and each substep. Music
/// takes 2.0 to 2.5 a sample. At 16 (the study's cap, with one more retry
/// level than this engine's two) a +40 dBFS square held about a tenth of
/// its samples at 96 kHz; at 32, as for the SE triode, no attempt on it
/// fails (only a few samples a probe are held in all). The budget keeps the
/// cost, not the cap: a failed sample's work is paid back by skipped ones
/// ([`crate::harmonics_circuit`] module docs, "Bounded work").
pub const ITER: usize = 32;

/// First Newton step radius per port, V: the study's 5 V on this circuit.
const MAX_DV: f64 = 5.0;

// Output rows.
const O_OUT: usize = 0;
const O_SRC: usize = 1;
const O_VP: usize = 2;
const O_POS_CURRENT: usize = 3;
const O_NEG_CURRENT: usize = 4;
const O_COUNT: usize = 5;

/// The servo's approximate DC gain to the bias injection, V/V: it turns
/// the integrator's time constant into `servo_tau`.
const SERVO_DC_GAIN: f64 = 5.0;
/// The servo's own output limit (an op-amp's swing), V.
const SERVO_LIMIT: f64 = 3.0;

/// Front-end design values (all rail-referred, as the study's).
/// The front end's positive rail sits this far above the output rail:
/// enough for the gate to reach the output rail plus its V_gs with margin
/// (36 V on the study's 20 V rails), so the positive half clips at the
/// output rail whatever it is.
const V_FE_ABOVE_RAIL: f64 = 16.0;
const V_FE_NEG: f64 = -20.0;
const JFET_IDSS: f64 = 0.024;
const JFET_VP: f64 = -1.2;
const JFET_I: f64 = 0.012;
/// JFET degeneration `g_m R_s`.
const JFET_DEGEN: f64 = 15.0;
/// The JFET's gate bias resistor (its DC path) and stopper.
const R_GATE_BIAS: f64 = 100e3;
const R_JSTOP: f64 = 1e3;
/// The input capacitor.
const C_IN: f64 = 4.7e-6;
/// JFET junction reverse breakdown's on-resistance, ohm.
const JFET_R_BD: f64 = 200.0;
/// Output gate stopper, ohm.
const R_STOP: f64 = 220.0;
/// Output gate-source capacitance, F.
const CGS: f64 = 1.6e-9;
/// Gate-drain depletion capacitance: C0 (F), V0 (V) and the exponent.
const CGD: DepletionCap = DepletionCap {
    c0: 1.5e-9,
    v0: 1.0,
    m: 0.7,
};
/// Output MOSFET threshold and `2 n phi_t`, V (n = 1.6 at 300 K).
const MOSFET_VT: f64 = 4.0;
const MOSFET_S: f64 = 2.0 * 1.6 * 0.02585;
/// A junction: a smooth knee at `v0` into the on-resistance `r`.
#[inline]
pub(super) fn diode(v: f64, v0: f64, r: f64) -> (f64, f64) {
    const VS: f64 = 0.03;
    let x = (v - v0) / VS;
    if x < -40.0 {
        return (0.0, 0.0);
    }
    let (s, ds) = softplus_slope(x);
    (VS / r * s, ds / r)
}

/// A JFET gate junction at `v` (anode gate): forward from 0.55 V, reverse
/// breakdown at `bv`. Current into the gate.
#[inline]
fn junction(v: f64, bv: f64) -> (f64, f64) {
    let (a, da) = diode(v, 0.55, 100.0);
    let (b, db) = diode(-v, bv, JFET_R_BD);
    (a - b, da + db)
}

/// Bidirectional gate zener at `v_gs`, into 5 ohm. Current gate to source.
#[inline]
fn zener(v: f64, vz: f64) -> (f64, f64) {
    const R: f64 = 5.0;
    let (a, da) = diode(v, vz, R);
    let (b, db) = diode(-v, vz, R);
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
        let (l, dl) = softplus_slope(z);
        (self.s * self.s * l * l, 2.0 * self.s * l * dl)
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

/// The nonlinear ports by name (assigned in the netlist's fixed order).
#[derive(Clone, Copy, Debug)]
struct PortMap {
    n_ds: usize,
    n_gs: usize,
    p_sd: Option<usize>,
    p_sg: Option<usize>,
    ccs: Option<usize>,
    j_ds: usize,
    j_gs: usize,
    rect_p: Option<usize>,
    rect_n: Option<usize>,
}

/// Off-diagonal Jacobian slots, in the order of [`Devices::offdiag`].
const J_N_DS_GS: usize = 0;
const J_N_GS_DS: usize = 1;
/// Push-pull adds its pair here; without it the JFET's sit at 2 and 3.
const J_P_SD_SG: usize = 2;
const J_P_SG_SD: usize = 3;

/// The circuit's devices: the nonlinear ports' models and states.
#[derive(Clone, Debug)]
pub struct Devices {
    n: Fet,
    p: Fet,
    jfet: Fet,
    ccs_i: f64,
    cgd: DepletionCap,
    jfet_bv: f64,
    zener_v: f64,
    ports: PortMap,
    pp: bool,
    /// Nonlinear Cgd states (N, P): charge and current at the last sample.
    cq: [(f64, f64); 2],
    offdiag: [(usize, usize); MAXOFF],
    noff: usize,
}

impl Devices {
    fn new(c: &MosfetFollowerCircuit, v: &Values, ports: PortMap) -> Self {
        let pp = ports.p_sd.is_some();
        let mut offdiag = [(0, 0); MAXOFF];
        offdiag[J_N_DS_GS] = (ports.n_ds, ports.n_gs);
        offdiag[J_N_GS_DS] = (ports.n_gs, ports.n_ds);
        let mut noff = 2;
        if let (Some(sd), Some(sg)) = (ports.p_sd, ports.p_sg) {
            offdiag[J_P_SD_SG] = (sd, sg);
            offdiag[J_P_SG_SD] = (sg, sd);
            noff += 2;
        }
        offdiag[noff] = (ports.j_ds, ports.j_gs);
        offdiag[noff + 1] = (ports.j_gs, ports.j_ds);
        noff += 2;
        Self {
            n: v.n,
            p: v.p,
            jfet: v.jfet,
            ccs_i: v.ccs_i,
            cgd: CGD,
            jfet_bv: c.jfet_bv,
            zener_v: c.gate_zener_v,
            ports,
            pp,
            cq: [(0.0, 0.0); 2],
            offdiag,
            noff,
        }
    }

    #[inline]
    fn cgd_current(&self, ctx: StepCtx, which: usize, w: f64) -> (f64, f64, f64) {
        let (q, c) = self.cgd.q(w);
        let (q0, i0) = self.cq[which];
        match ctx.integ {
            Integrator::Trapezoidal => (2.0 / ctx.h * (q - q0) - i0, 2.0 * c / ctx.h, q),
            Integrator::BackwardEuler => ((q - q0) / ctx.h, c / ctx.h, q),
        }
    }

    /// Output device `which` (0: N, 1: P) on its ports, in its own
    /// polarity.
    #[inline]
    fn fet_ports(
        &self,
        ctx: StepCtx,
        which: usize,
        v: &[f64],
        i: &mut [f64],
        jd: &mut [f64; MAXK],
        jo: &mut [f64; MAXOFF],
    ) {
        let pm = self.ports;
        let (fet, ds, gs, slot) = if which == 0 {
            (&self.n, pm.n_ds, pm.n_gs, J_N_DS_GS)
        } else {
            (&self.p, pm.p_sd.expect("P"), pm.p_sg.expect("P"), J_P_SD_SG)
        };
        let (a, dg, dd) = fet.id(v[gs], v[ds]);
        // Body diode (source to drain).
        let (b, db) = diode(-v[ds], 0.6, 0.02);
        i[ds] += a - b;
        jd[ds] += dd + db;
        jo[slot] += dg;
        let (z, dz) = zener(v[gs], self.zener_v);
        i[gs] += z;
        jd[gs] += dz;
        let (c, g, _) = self.cgd_current(ctx, which, v[ds] - v[gs]);
        i[ds] += c;
        i[gs] -= c;
        jd[ds] += g;
        jd[gs] += g;
        jo[slot] -= g;
        jo[slot + 1] -= g;
    }
}

impl Nonlinear for Devices {
    fn offdiag(&self) -> &[(usize, usize)] {
        &self.offdiag[..self.noff]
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
        let pm = self.ports;
        i.fill(0.0);
        jd.fill(0.0);
        jo.fill(0.0);
        self.fet_ports(ctx, 0, v, i, jd, jo);
        if pm.p_sd.is_some() {
            self.fet_ports(ctx, 1, v, i, jd, jo);
        }
        if let Some(c) = pm.ccs {
            // `I tanh(v / 1 V)` with its body diode.
            let t = v[c].tanh();
            let (b, db) = diode(-v[c], 0.6, 0.02);
            i[c] = self.ccs_i * t - b;
            jd[c] = self.ccs_i * (1.0 - t * t) + db;
        }
        let (ds, gs) = (pm.j_ds, pm.j_gs);
        let (a, dg, dd) = self.jfet.id(v[gs], v[ds]);
        // Gate-source junction: current into the gate, out at the source
        // (port gs, g to s). Gate-drain junction, `v_gd = v_gs - v_ds`:
        // current g to d is g to s (port gs) then s to d (against port ds).
        let (g, dgg) = junction(v[gs], self.jfet_bv);
        let (h, dh) = junction(v[gs] - v[ds], self.jfet_bv);
        i[ds] += a - h;
        i[gs] += g + h;
        jd[ds] += dd + dh;
        jd[gs] += dgg + dh;
        let jslot = if self.pp { 4 } else { 2 };
        jo[jslot] += dg - dh;
        jo[jslot + 1] -= dh;
        for r in [pm.rect_p, pm.rect_n].into_iter().flatten() {
            let (a, d) = diode(v[r], 0.75, 0.01);
            i[r] = a;
            jd[r] = d;
        }
    }

    #[inline]
    fn commit(&mut self, ctx: StepCtx, v: &[f64], _: &[f64]) {
        let pm = self.ports;
        let (c, _, q) = self.cgd_current(ctx, 0, v[pm.n_ds] - v[pm.n_gs]);
        self.cq[0] = (q, c);
        if let (Some(sd), Some(sg)) = (pm.p_sd, pm.p_sg) {
            let (c, _, q) = self.cgd_current(ctx, 1, v[sd] - v[sg]);
            self.cq[1] = (q, c);
        }
    }
}

/// The operating point and derived element values.
#[derive(Clone, Copy, Debug)]
struct Values {
    n: Fet,
    p: Fet,
    jfet: Fet,
    /// The N gate's quiescent voltage, V.
    vgs_n: f64,
    vsg_p: f64,
    r_d: f64,
    r_sj: f64,
    /// The JFET gate's bias at rest, V.
    v_gate_bias: f64,
    /// The front end's positive rail, V ([`V_FE_ABOVE_RAIL`]).
    v_fe_pos: f64,
    ccs_i: f64,
    /// The supply's source (peak or DC), V, before trimming.
    e_src: f64,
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

impl Values {
    fn new(c: &MosfetFollowerCircuit) -> Result<Self, String> {
        let vds = c.rail;
        // Output conductance target 1/source_ohm = sum of g_m and g_ds (and
        // the sink's 1/R).
        let g_total = 1.0 / c.source_ohm;
        let gds = c.lambda * c.iq / (1.0 + c.lambda * vds);
        let (gm_n, gm_p) = match c.topology {
            FollowerTopology::SingleEnded => (g_total - gds - 1.0 / c.sink_ohm, 0.0),
            FollowerTopology::PushPull => {
                // Each branch: 1/(gm + gds) in series with its source
                // resistor; the two in parallel make source_ohm.
                let r = 10f64.powf(c.mismatch_db / 20.0);
                let z = |gm_n: f64| {
                    let b = |gm: f64| 1.0 / (1.0 / (gm + gds) + c.source_resistor_ohm);
                    1.0 / (b(gm_n) + b(gm_n * r))
                };
                // Even an unbounded g_m leaves the two source resistors in
                // parallel: below that the target cannot be reached.
                if z(1e3) > c.source_ohm {
                    return Err(format!(
                        "model.source_ohm: {:.3} ohm is below what a pair with {:.2} ohm \
                         source resistors can reach at {} A",
                        c.source_ohm, c.source_resistor_ohm, c.iq
                    ));
                }
                let (mut lo, mut hi) = (1e-3f64, 1e3f64);
                for _ in 0..200 {
                    let m = (lo * hi).sqrt();
                    if z(m) > c.source_ohm {
                        lo = m;
                    } else {
                        hi = m;
                    }
                }
                let gm_n = (lo * hi).sqrt();
                (gm_n, gm_n * r)
            }
        };
        if !(gm_n.is_finite() && gm_n > 0.0) {
            return Err(format!(
                "model.source_ohm: {:.3} ohm cannot be reached at {} A and +-{} V",
                c.source_ohm, c.iq, c.rail
            ));
        }
        let mk = |gm: f64| Fet {
            k: k_for_gm(gm, c.iq, vds, c.lambda),
            vt: MOSFET_VT,
            s: MOSFET_S,
            lambda: c.lambda,
        };
        let n = mk(gm_n);
        let pf = if gm_p > 0.0 { mk(gm_p) } else { n };
        let vgs_n = n.vgs_for(c.iq, vds);
        let vsg_p = pf.vgs_for(c.iq, vds);
        let v_gate = vgs_n;
        let jfet = Fet {
            k: JFET_IDSS / (JFET_VP * JFET_VP),
            vt: JFET_VP,
            s: 2.0 * 1.3 * 0.02585,
            lambda: 0.005,
        };
        // The JFET's bias: its source on the front end's negative rail
        // through R_s, its gate set by the drain voltage the MOSFET gate
        // needs.
        let r_sj = {
            let (g, _) = jfet.small_signal(JFET_I, 15.0);
            JFET_DEGEN / g
        };
        let v_s = V_FE_NEG + JFET_I * r_sj;
        let vds_j = v_gate - v_s;
        let vgs_j = jfet.vgs_for(JFET_I, vds_j);
        let v_fe_pos = c.rail + V_FE_ABOVE_RAIL;
        let r_d = (v_fe_pos - v_gate) / JFET_I;
        if !(r_d.is_finite() && r_d > 0.0) {
            return Err(format!(
                "model.rail: the gate at {v_gate:.1} V leaves no drop across the \
                 front end's drain resistor on its +{v_fe_pos:.0} V rail"
            ));
        }
        let ccs_i = c.iq - (2.0 * c.rail) / c.sink_ohm * 0.5;
        let i_pos = c.iq;
        let s = &c.supply;
        let e_src = if s.regulated {
            c.rail
        } else {
            match s.mains_hz {
                None => c.rail + i_pos * (R_AVG + s.series_ohm),
                // Starting guess; refined against the settled rail.
                Some(_) => c.rail + 0.75 + i_pos * 4.0 * s.winding_ohm + 1.0,
            }
        };
        Ok(Values {
            n,
            p: pf,
            jfet,
            vgs_n,
            vsg_p,
            r_d,
            r_sj,
            v_gate_bias: v_s + vgs_j,
            v_fe_pos,
            ccs_i,
            e_src,
        })
    }
}

/// The source indices in `u`.
#[derive(Clone, Copy, Debug)]
struct Sources {
    input: usize,
    bias: usize,
    fe: [usize; 2],
    rails: [usize; 2],
    spread: Option<usize>,
    load: usize,
}

/// The netlist of `c` with its values; the load as `g0` plus a current
/// source. Returns its ports and whether the supply is mains-fed.
fn netlist(
    c: &MosfetFollowerCircuit,
    v: &Values,
    load_g0: f64,
    separate_rail: bool,
) -> (Netlist, Sources, PortMap, bool) {
    let mut n = Netlist::default();
    let s = &c.supply;
    let vp = n.node();
    let vn = n.node();
    let mut rect = (None, None);
    let u_rail = if s.regulated || separate_rail {
        [n.vsrc(vp, 0), n.vsrc(vn, 0)]
    } else {
        let mut us = [0; 2];
        for (side, rail) in [(0usize, vp), (1, vn)] {
            let t1 = n.node();
            let c1 = n.node();
            us[side] = n.vsrc(t1, 0);
            if s.mains_hz.is_some() {
                let t2 = n.node();
                n.r(t1, t2, s.winding_ohm.max(0.01));
                if side == 0 {
                    rect.0 = Some((t2, c1));
                } else {
                    rect.1 = Some((c1, t2));
                }
            } else {
                n.r(t1, c1, R_AVG);
            }
            n.c(c1, 0, s.reservoir_uf * 1e-6);
            n.r(c1, rail, s.series_ohm.max(0.01));
            n.c(rail, 0, s.filter_uf * 1e-6);
            n.r(rail, 0, BLEEDER);
        }
        us
    };
    // Front end: an N-JFET common source on its own rails, its drain
    // `drv` (the N gate stopper's far end).
    let drv = n.node();
    let fp = n.node();
    let fneg = n.node();
    let u_fe = [n.vsrc(fp, 0), n.vsrc(fneg, 0)];
    let inp = n.node();
    let jg = n.node();
    let js = n.node();
    let vb = n.node();
    let jc = n.node();
    let input = n.vsrc(inp, 0);
    n.c(inp, jc, C_IN);
    let bias = n.vsrc(vb, 0);
    n.r(jc, vb, R_GATE_BIAS);
    n.r(jc, jg, R_JSTOP);
    n.r(js, fneg, v.r_sj);
    n.r(fp, drv, v.r_d);
    // The JFET's own capacitances (small-signal device).
    n.c(jg, drv, 3e-12);
    n.c(jg, js, 10e-12);
    // Output devices.
    let out = n.node();
    let pp = c.topology == FollowerTopology::PushPull;
    // Source nodes: the output itself, or each device's own source behind
    // its resistor (push-pull).
    let own_sources = pp && c.source_resistor_ohm > 0.0;
    let sn = if own_sources { n.node() } else { out };
    let gn = n.node();
    n.r(drv, gn, R_STOP);
    n.c(gn, sn, CGS);
    let (gp, ssp, u_spread) = if pp {
        let ssp = if own_sources {
            n.r(sn, out, c.source_resistor_ohm);
            let ssp = n.node();
            n.r(ssp, out, c.source_resistor_ohm);
            ssp
        } else {
            out
        };
        let sp = n.node();
        let gp = n.node();
        let u = n.vsrc(drv, sp);
        n.r(sp, gp, R_STOP);
        n.c(gp, ssp, CGS);
        (Some(gp), ssp, Some(u))
    } else {
        n.r(out, vn, c.sink_ohm);
        (None, out, None)
    };
    // Load.
    let lo = match c.output_coupling {
        OutputCoupling::Servo => out,
        OutputCoupling::Capacitor => {
            let lo = n.node();
            n.c(out, lo, c.cap_mf * 1e-3);
            // Its DC path (the speaker terminal's bleeder).
            n.r(lo, 0, 10e3);
            lo
        }
    };
    n.r(lo, 0, 1.0 / load_g0);
    let load_local = n.isrc(lo, 0);
    // Ports, in the order the map names them.
    let ports = PortMap {
        n_ds: n.port(vp, sn),
        n_gs: n.port(gn, sn),
        p_sd: gp.map(|_| n.port(ssp, vn)),
        p_sg: gp.map(|_| n.port(ssp, gp.unwrap_or(0))),
        ccs: gp.is_none().then(|| n.port(out, vn)),
        j_ds: n.port(drv, js),
        j_gs: n.port(jg, js),
        rect_p: rect.0.map(|(a, b)| n.port(a, b)),
        rect_n: rect.1.map(|(a, b)| n.port(a, b)),
    };
    // Outputs (order fixed by O_*).
    n.output(lo, 0);
    n.output(out, 0);
    n.output(vp, 0);
    if separate_rail {
        n.supplied_current(u_rail[0]);
        n.supplied_current(u_rail[1]);
    }
    let nv = n.vsrc.len();
    let src = Sources {
        input,
        bias,
        fe: u_fe,
        rails: u_rail,
        spread: u_spread,
        load: nv + load_local,
    };
    (n, src, ports, ports.rect_p.is_some())
}

#[inline]
pub(super) fn servo_correction(previous: f64, seconds: f64, tau: f64, output: f64) -> f64 {
    let e = if output.is_finite() { output } else { 0.0 };
    (previous + seconds / tau * e / SERVO_DC_GAIN).clamp(-SERVO_LIMIT, SERVO_LIMIT)
}

fn source_values(c: &MosfetFollowerCircuit, vals: &Values, src: Sources, len: usize) -> Vec<f64> {
    let mut u = vec![0.0; len];
    let spread = vals.vgs_n + vals.vsg_p + 2.0 * c.source_resistor_ohm * c.iq;
    // The bias, the front-end rails and the input at rest; the supply's
    // source is ramped in the DC settle.
    u[src.input] = 0.0;
    u[src.bias] = vals.v_gate_bias;
    u[src.rails[0]] = vals.e_src;
    u[src.rails[1]] = -vals.e_src;
    u[src.fe[0]] = vals.v_fe_pos;
    u[src.fe[1]] = V_FE_NEG;
    if let Some(s) = src.spread {
        u[s] = spread;
    }
    u[src.load] = 0.0;
    u
}

pub(super) struct ConnectedParts {
    pub net: Netlist,
    pub dev: Devices,
    pub u: Vec<f64>,
    pub input: usize,
    pub bias: usize,
    pub load: usize,
}

pub(super) fn connected_parts(
    c: &MosfetFollowerCircuit,
    load_g0: f64,
    input_ohm: Option<f64>,
) -> Result<ConnectedParts, String> {
    let vals = Values::new(c)?;
    let (mut net, src, ports, _) = netlist(c, &vals, load_g0, false);
    if let Some(ohm) = input_ohm {
        let (bias, _) = net.vsrc[src.bias];
        let resistor = net
            .elems
            .iter_mut()
            .find_map(|elem| match elem {
                Elem::R(_, to, value) if *to == bias => Some(value),
                _ => None,
            })
            .ok_or("missing MOSFET input bias resistor")?;
        *resistor = ohm;
    }
    let dev = Devices::new(c, &vals, ports);
    let u = source_values(c, &vals, src, net.sources());
    Ok(ConnectedParts {
        net,
        dev,
        u,
        input: src.input,
        bias: src.bias,
        load: src.load,
    })
}

/// Three of the slowest time constants of `c`'s networks, s (0.3 to 1.5).
fn settle_time(c: &MosfetFollowerCircuit) -> f64 {
    let mut tau = C_IN * R_GATE_BIAS;
    if c.output_coupling == OutputCoupling::Servo {
        tau = tau.max(c.servo_tau);
    } else {
        // The capacitor into the nominal 8 ohm load.
        tau = tau.max(c.cap_mf * 1e-3 * 8.0);
    }
    (3.0 * tau).clamp(0.3, 1.5)
}

/// The small-signal gain at 1 kHz into the 8 ohm reference, signed: the
/// circuit is calibrated there whatever load it drives (the input scale
/// does not follow the load). Cached per circuit and rate.
fn small_signal_gain_8_ohm(c: &MosfetFollowerCircuit, rate: f64) -> Result<f64, String> {
    fn cache() -> &'static Mutex<HashMap<String, f64>> {
        static C: OnceLock<Mutex<HashMap<String, f64>>> = OnceLock::new();
        C.get_or_init(|| Mutex::new(HashMap::new()))
    }
    let key = format!("{c:?}|{rate}");
    if let Some(g) = cache().lock().unwrap_or_else(|e| e.into_inner()).get(&key) {
        return Ok(*g);
    }
    let load = Load::new(&ImpedanceCurve {
        name: "8 ohm (reference)".into(),
        points: [10.0, 1000.0, 100_000.0]
            .iter()
            .map(|&hz| ImpedancePoint {
                hz,
                ohm: 8.0,
                deg: Some(0.0),
            })
            .collect(),
    });
    let mut a = Amp::uncalibrated(c, &load, rate)?;
    let g = a.small_signal_gain(1000.0);
    if !(g.is_finite() && g != 0.0) {
        return Err("the circuit passes no signal".into());
    }
    let mut m = cache().lock().unwrap_or_else(|e| e.into_inner());
    if m.len() >= 64 {
        m.clear();
    }
    m.insert(key, g);
    Ok(g)
}

/// A full snapshot of an amp's state (for the reset to rest).
#[derive(Clone, Debug)]
pub struct Snapshot {
    dk: DkState,
    cq: [(f64, f64); 2],
    load: LoadState,
    servo: f64,
    mains_ph: f64,
    chassis: Option<ChassisRails>,
    y: f64,
    v_prev: f64,
}

/// A runnable amp: the solver, its devices and sources, the load and the
/// scaling (module docs).
#[derive(Clone, Copy, Debug)]
struct ChassisRails {
    filters: [Rail; 2],
    idle: f64,
    last: [f64; 2],
    silent: f64,
}

#[derive(Clone, Debug)]
pub struct Amp {
    dk: Dk,
    dev: Devices,
    u: Vec<f64>,
    src: Sources,
    load: LoadFit,
    load_st: LoadState,
    h: f64,
    /// The JFET's gate bias before the servo's trim, V.
    bias0: f64,
    /// The servo's integrator, V at the bias injection, and its sign (the
    /// front end inverts, so a positive output raises the bias).
    servo: f64,
    servo_sign: f64,
    servo_on: bool,
    servo_tau: f64,
    /// Input volts per unit sample and output units per load volt.
    in_scale: f64,
    out_scale: f64,
    /// Mains: phase increment per sample (rad; 0: averaged DC) and phase.
    mains_dw: f64,
    mains_ph: f64,
    chassis: Option<ChassisRails>,
    /// The supply's source (peak or DC), V.
    e_src: f64,
    out: [f64; O_COUNT],
    /// The last accepted output (held over a sample that does not
    /// converge).
    pub y: f64,
    /// How long a readout tone settles, s.
    pub settle_s: f64,
    /// The bounded retry: solvers at h/2 and h/4 with the load at their
    /// steps ([`Self::step_iters`]).
    subs: [Sub; 2],
    /// Solvers at 2h, 3h and 4h: one step over the samples a spent budget
    /// skipped ([`Self::tick`]).
    supers: [Sub; MAX_LAG - 1],
    /// Scratch load state for a substep attempt.
    work_load: LoadState,
    /// The last accepted input (volts at the source): substeps interpolate
    /// from it.
    v_prev: f64,
    pub stats: Stats,
}

/// A substep solver: `m` steps of `h / m`.
#[derive(Clone, Debug)]
struct Sub {
    dk: Dk,
    load: LoadFit,
}

/// The solve counters every circuit shares.
pub type Stats = crate::harmonics_circuit::se_triode::Stats;

impl Amp {
    pub(in crate::harmonics_circuit) fn require_full_residual(&mut self, required: bool) {
        self.dk.require_full_residual(required);
    }

    /// Native full-scale input and terminal voltage references.
    pub(super) fn jack_calibration(&self) -> (f64, f64) {
        (self.in_scale, self.out_scale.recip())
    }

    /// Build at `rate`, settle to the operating point and calibrate (module
    /// docs, "Scaling"). Off the audio thread (up to a second).
    pub fn new(c: &MosfetFollowerCircuit, load: &Load, rate: f64) -> Result<Self, String> {
        Self::new_for_chassis(c, load, rate, 1)
    }

    pub(super) fn new_for_chassis(
        c: &MosfetFollowerCircuit,
        load: &Load,
        rate: f64,
        chassis_channels: usize,
    ) -> Result<Self, String> {
        let g8 = small_signal_gain_8_ohm(c, rate)?;
        let mut amp = Self::uncalibrated_for_chassis(c, load, rate, chassis_channels)?;
        let in_scale = c.drive_v;
        let out_scale = 1.0 / (g8 * in_scale);
        if !(in_scale.is_finite() && out_scale.is_finite()) {
            return Err("the circuit passes no signal".into());
        }
        amp.in_scale = in_scale;
        amp.out_scale = out_scale;
        Ok(amp)
    }

    /// The settled circuit with unity scaling.
    fn uncalibrated(c: &MosfetFollowerCircuit, load: &Load, rate: f64) -> Result<Self, String> {
        Self::uncalibrated_for_chassis(c, load, rate, 1)
    }

    fn uncalibrated_for_chassis(
        c: &MosfetFollowerCircuit,
        load: &Load,
        rate: f64,
        chassis_channels: usize,
    ) -> Result<Self, String> {
        let mut vals = Values::new(c)?;
        let separate = chassis_channels > 1 && !c.supply.regulated;
        let chassis = separate.then(|| {
            let idle = c.iq;
            let total_idle = idle * chassis_channels as f64;
            let total_source_draw = total_idle + c.rail / BLEEDER;
            vals.e_src = if c.supply.mains_hz.is_some() {
                c.rail + 0.75 + total_source_draw * 4.0 * c.supply.winding_ohm + 1.0
            } else {
                c.rail + total_source_draw * (R_AVG + c.supply.series_ohm.max(0.01))
            };
            ChassisRails {
                filters: [Rail::new(c.supply, rate, c.rail, total_idle); 2],
                idle,
                last: [idle; 2],
                silent: total_idle - idle,
            }
        });
        let h = 1.0 / rate;
        let fit = LoadFit::new(load, 1.0, h)?;
        let (net, src, ports, rect) = netlist(c, &vals, fit.g0, separate);
        let mut dev = Devices::new(c, &vals, ports);
        let mut u = source_values(c, &vals, src, net.sources());
        let mut out = [0.0; O_COUNT];
        let mut servo = 0.0f64;
        let servo_sign = 1.0f64;
        // DC settle with backward Euler (its damping kills every mode),
        // sources ramped: the servo trims the front end's bias as the rails
        // come up. First coarse (5 ms steps for 20 s: the servo, the input
        // coupling and the reservoirs settle), then fine.
        let mut state = None;
        for (h_dc, seconds, ramp_s) in [(5e-3, 20.0, 1.0), (2e-4, 0.5, 0.0)] {
            let mut dc = Dk::new(&net, h_dc, Integrator::BackwardEuler)?;
            dc.max_dv = MAX_DV;
            dc.predict = false;
            if let Some(s) = &state {
                dc.set_state(s);
            }
            let steps = (seconds / h_dc) as usize;
            let ramp = ((ramp_s / h_dc) as usize).max(1);
            for s in 0..steps {
                let r = if ramp_s > 0.0 {
                    (s as f64 / ramp as f64).min(1.0)
                } else {
                    1.0
                };
                let rail = if separate { c.rail } else { vals.e_src };
                u[src.rails[0]] = rail * r;
                u[src.rails[1]] = -rail * r;
                u[src.fe[0]] = vals.v_fe_pos * r;
                u[src.fe[1]] = V_FE_NEG * r;
                u[src.bias] = vals.v_gate_bias + servo;
                if !dc.solve(&u, &mut dev, &mut out, 60).1 {
                    return Err("the circuit has no DC operating point (settle failed)".into());
                }
                let e = out[O_SRC];
                let e = if e.is_finite() { e } else { 0.0 };
                servo = (servo + servo_sign * h_dc / c.servo_tau * e / SERVO_DC_GAIN)
                    .clamp(-SERVO_LIMIT, SERVO_LIMIT);
            }
            state = Some(dc.state());
        }
        let mut dk = Dk::new(&net, h, Integrator::Trapezoidal)?;
        dk.max_dv = MAX_DV;
        dk.set_state(state.as_ref().expect("settled"));
        let load_st = fit.state();
        let work_load = fit.state();
        let solver = |step: f64| -> Result<Sub, String> {
            let load = fit.at_step(step)?;
            let (net, _, _, _) = netlist(c, &vals, load.g0, separate);
            let mut dk = Dk::new(&net, step, Integrator::Trapezoidal)?;
            dk.max_dv = MAX_DV;
            Ok(Sub { dk, load })
        };
        let subs = [solver(h / 2.0)?, solver(h / 4.0)?];
        let supers = [solver(2.0 * h)?, solver(3.0 * h)?, solver(4.0 * h)?];
        let mains_dw = c
            .supply
            .mains_hz
            .filter(|_| rect || separate)
            .map_or(0.0, |f| TAU * f * h);
        let settle_s = settle_time(c);
        let mut amp = Amp {
            dk,
            dev,
            u,
            src,
            load_st,
            load: fit,
            h,
            bias0: vals.v_gate_bias,
            servo,
            servo_sign,
            servo_on: c.output_coupling == OutputCoupling::Servo,
            servo_tau: c.servo_tau,
            in_scale: 1.0,
            out_scale: 1.0,
            mains_dw,
            mains_ph: 0.0,
            chassis,
            e_src: vals.e_src,
            out,
            y: 0.0,
            settle_s,
            subs,
            supers,
            work_load,
            v_prev: 0.0,
            stats: Stats::default(),
        };
        // Settle in the trapezoid; a mains-fed supply is trimmed until the
        // rail averages its nominal value (the conduction angle and the
        // drops are not exact in closed form).
        if amp.mains_dw > 0.0 {
            for _ in 0..6 {
                let mean = amp.settle(0.5)?;
                let err = c.rail - mean;
                if err.abs() < 0.02 {
                    break;
                }
                amp.e_src += err;
            }
        }
        amp.settle(if rect || separate {
            (2.0 * settle_s).max(0.6)
        } else {
            0.3
        })?;
        Ok(amp)
    }

    /// Run `float` seconds at rest, the supply and the servo on; the mean
    /// `+rail` over the last 0.1 s.
    fn settle(&mut self, seconds: f64) -> Result<f64, String> {
        let n = ((seconds / self.h) as usize).max(1);
        let tail = ((0.1 / self.h) as usize).min(n);
        let mut acc = 0.0;
        for i in 0..n {
            if !self.step_raw(0.0, 60) {
                return Err("the circuit did not settle".into());
            }
            if i >= n - tail {
                acc += self.out[O_VP];
            }
        }
        Ok(acc / tail.max(1) as f64)
    }

    /// One sample at the raw input (volts at the source), at most
    /// `max_iter` Newton iterations; false: not converged (nothing
    /// changed).
    #[inline]
    fn step_raw(&mut self, v_in: f64, max_iter: usize) -> bool {
        self.solve_with_supply(v_in, 1, max_iter, 3 * max_iter, None)
            .1
    }

    /// [`Self::step_raw`] with the iterations used: the full step (at most
    /// `cap` iterations), then (`limit` iterations in all, at least
    /// [`MIN_SUB_ITER`] left) the bounded retry, two and then four
    /// substeps with the input interpolated, each from the last accepted
    /// state; a failed attempt changes nothing, so a sample no attempt
    /// solves leaves the last valid state in place.
    #[inline]
    fn step_iters(&mut self, v_in: f64, cap: usize, limit: usize) -> (usize, bool) {
        let (used, ok) = self.step_full(v_in, cap.min(limit));
        let (used, ok) = if ok {
            self.stats.full += 1;
            (used, true)
        } else {
            let (used, divisions) =
                newton::retry_dk(limit, used, MIN_SUB_ITER, |level, m, remaining| {
                    self.step_sub(level, m, v_in, cap, remaining)
                });
            if let Some(m) = divisions {
                self.stats.record_substeps(m);
            }
            (used, divisions.is_some())
        };
        self.stats.max_iter = self.stats.max_iter.max(used);
        self.stats.iters += used as u64;
        if !ok {
            self.stats.held += 1;
        }
        (used, ok)
    }

    /// `m` substeps of solver `j`, from the last accepted state, each at
    /// most `cap` iterations and `limit` in all; on success the state moves
    /// to the end of the sample.
    fn step_sub(
        &mut self,
        j: usize,
        m: usize,
        v_in: f64,
        cap: usize,
        limit: usize,
    ) -> (usize, bool) {
        let sub = &mut self.subs[j];
        sub.dk.copy_state_from(&self.dk);
        self.work_load.clone_from(&self.load_st);
        let cq0 = self.dev.cq;
        let mut used = 0;
        for i in 1..=m {
            let t = i as f64 / m as f64;
            self.u[self.src.input] = self.v_prev + (v_in - self.v_prev) * t;
            if self.chassis.is_none() && self.mains_dw > 0.0 {
                // The sample's own phase at its end (as a full step).
                let ph = self.mains_ph + self.mains_dw * (t - 1.0);
                self.u[self.src.rails[0]] = self.e_src * ph.sin().abs();
                self.u[self.src.rails[1]] = -self.e_src * ph.sin().abs();
            }
            self.u[self.src.load] = sub.load.history(&self.work_load);
            let left = limit.saturating_sub(used);
            let (it, ok) = if left == 0 {
                (0, false)
            } else {
                sub.dk
                    .solve(&self.u, &mut self.dev, &mut self.out, cap.min(left))
            };
            used += it;
            if !ok {
                self.dev.cq = cq0;
                return (used, false);
            }
            sub.load.commit(&mut self.work_load, self.out[O_OUT]);
        }
        self.dk.copy_state_from(&sub.dk);
        self.load_st.clone_from(&self.work_load);
        if self.chassis.is_none() {
            self.advance_mains(1);
        }
        self.integrate_servo(self.h);
        (used, true)
    }

    /// One step over `lag` samples (2 to [`MAX_LAG`]) from the last
    /// accepted state to this sample's input (the samples between were
    /// skipped: the circuit's time stays the music's). `behind` samples
    /// have passed since the last accepted one: the mains and the servo
    /// move on by them.
    fn step_super(
        &mut self,
        lag: usize,
        behind: usize,
        v_in: f64,
        max_iter: usize,
    ) -> (usize, bool) {
        let sup = &mut self.supers[lag - 2];
        sup.dk.copy_state_from(&self.dk);
        self.work_load.clone_from(&self.load_st);
        let cq0 = self.dev.cq;
        self.u[self.src.input] = v_in;
        if self.chassis.is_none() && self.mains_dw > 0.0 {
            let ph = self.mains_ph + self.mains_dw * (behind - 1) as f64;
            self.u[self.src.rails[0]] = self.e_src * ph.sin().abs();
            self.u[self.src.rails[1]] = -self.e_src * ph.sin().abs();
        }
        self.u[self.src.load] = sup.load.history(&self.work_load);
        let (used, ok) = sup
            .dk
            .solve(&self.u, &mut self.dev, &mut self.out, max_iter);
        if ok {
            sup.load.commit(&mut self.work_load, self.out[O_OUT]);
            self.dk.copy_state_from(&sup.dk);
            self.load_st.clone_from(&self.work_load);
            if self.chassis.is_none() {
                self.advance_mains(behind);
            }
            self.integrate_servo(self.h * behind as f64);
            self.stats.supers += 1;
        } else {
            self.dev.cq = cq0;
        }
        self.stats.max_iter = self.stats.max_iter.max(used);
        self.stats.iters += used as u64;
        if !ok {
            self.stats.held += 1;
        }
        (used, ok)
    }

    /// One full step.
    #[inline]
    fn step_full(&mut self, v_in: f64, max_iter: usize) -> (usize, bool) {
        self.u[self.src.input] = v_in;
        if self.chassis.is_none() && self.mains_dw > 0.0 {
            let e = self.e_src * self.mains_ph.sin().abs();
            self.u[self.src.rails[0]] = e;
            self.u[self.src.rails[1]] = -e;
        }
        self.u[self.src.load] = self.load.history(&self.load_st);
        let (iters, ok) = self
            .dk
            .solve(&self.u, &mut self.dev, &mut self.out, max_iter);
        if ok {
            self.load.commit(&mut self.load_st, self.out[O_OUT]);
            if self.chassis.is_none() {
                self.advance_mains(1);
            }
            self.integrate_servo(self.h);
        }
        (iters, ok)
    }

    #[inline]
    fn advance_mains(&mut self, samples: usize) {
        if self.mains_dw > 0.0 {
            self.mains_ph = (self.mains_ph + self.mains_dw * samples as f64).rem_euclid(TAU);
        }
    }

    /// The servo's integrator, over `dh` seconds: a linear integrator on
    /// the output, its own output limited (an op-amp's swing, +-3 V at the
    /// bias injection), so a clipping or failing stretch cannot wind it up
    /// without bound.
    #[inline]
    fn integrate_servo(&mut self, dh: f64) {
        if !self.servo_on || !(dh.is_finite() && dh > 0.0) {
            return;
        }
        self.servo = servo_correction(
            self.servo,
            self.servo_sign * dh,
            self.servo_tau,
            self.out[O_SRC],
        );
        self.u[self.src.bias] = self.bias0 + self.servo;
    }

    /// The supply's mains frequency, Hz, when it is fed rectified mains
    /// (its ripple is then at the output: [`super::Hum`]).
    pub fn mains_hz(&self, rate: f64) -> Option<f64> {
        (self.mains_dw > 0.0).then(|| self.mains_dw * rate / TAU)
    }

    /// One sample in sample units (0 dBFS = 1), the output in sample units,
    /// `lag` samples after the last accepted one (1: the next; more: the
    /// samples between were skipped, one step of `lag` samples, at most
    /// [`MAX_LAG`]), at most `cap` Newton iterations an attempt and `limit`
    /// in all; on a sample that does not converge `None` is returned (the
    /// last output stays in [`Self::y`]), with the iterations used.
    /// Real-time safe.
    #[inline]
    pub fn tick(&mut self, x: f64, lag: usize, cap: usize, limit: usize) -> (Option<f64>, usize) {
        self.tick_with_rail(x, lag, cap, limit, None)
    }

    pub(super) fn tick_with_rail(
        &mut self,
        x: f64,
        lag: usize,
        cap: usize,
        limit: usize,
        rails: Option<[f64; 2]>,
    ) -> (Option<f64>, usize) {
        let v = self.in_scale * x;
        let (used, ok) = self.solve_with_supply(v, lag, cap, limit, rails);
        if ok {
            // The input substeps interpolate from (the state accepted).
            self.v_prev = v;
            let y = self.out[O_OUT] * self.out_scale;
            if y.is_finite() {
                self.y = y;
                return (Some(y), used);
            }
        }
        (None, used)
    }

    /// Signed output volts per input volt at `f` (small signal), from the
    /// state now.
    fn small_signal_gain(&mut self, f: f64) -> f64 {
        let rate = 1.0 / self.h;
        let a = 0.002;
        let settle = (0.2 * rate) as usize;
        let n = ((0.1 * rate) as usize).max((rate / f) as usize);
        let w = TAU * f * self.h;
        let (mut c, mut s) = (0.0, 0.0);
        for k in 0..settle + n {
            let x = a * (w * k as f64).sin();
            if !self.step_raw(x, 60) {
                return 0.0;
            }
            if k >= settle {
                let (si, co) = (w * k as f64).sin_cos();
                c += self.out[O_OUT] * co;
                s += self.out[O_OUT] * si;
            }
        }
        s.signum() * 2.0 * c.hypot(s) / n as f64 / a
    }

    fn solve_with_supply(
        &mut self,
        volts: f64,
        lag: usize,
        cap: usize,
        limit: usize,
        external: Option<[f64; 2]>,
    ) -> (usize, bool) {
        if let Some(rails) = external.or_else(|| self.supply_voltage()) {
            self.u[self.src.rails[0]] = rails[0];
            self.u[self.src.rails[1]] = -rails[1];
        }
        let (used, ok) = if lag <= 1 {
            self.step_iters(volts, cap, limit)
        } else {
            self.step_super(lag.min(MAX_LAG), lag, volts, cap.min(limit))
        };
        if let Some(chassis) = &mut self.chassis {
            let draw = [self.out[O_POS_CURRENT], -self.out[O_NEG_CURRENT]];
            if ok && draw.iter().all(|x| x.is_finite()) {
                chassis.last = draw;
            }
            if external.is_none() {
                let draw = chassis.last.map(|draw| draw + chassis.silent);
                self.advance_shared_supply(draw);
            }
        }
        (used, ok)
    }

    pub(super) fn supply_voltage(&self) -> Option<[f64; 2]> {
        self.chassis
            .as_ref()
            .map(|chassis| std::array::from_fn(|i| chassis.filters[i].voltage()))
    }

    pub(super) fn supply_draw(&self) -> ([f64; 2], [f64; 2]) {
        self.chassis
            .as_ref()
            .map_or(([0.0; 2], [0.0; 2]), |chassis| {
                (chassis.last, [chassis.idle; 2])
            })
    }

    pub(super) fn advance_shared_supply(&mut self, draw: [f64; 2]) {
        if let Some(chassis) = &mut self.chassis {
            let peak = self.e_src;
            let voltage = if self.mains_dw > 0.0 {
                peak * self.mains_ph.sin().abs()
            } else {
                peak
            };
            for (filter, current) in chassis.filters.iter_mut().zip(draw) {
                filter.advance(voltage, peak, current);
            }
            self.advance_mains(1);
        }
    }

    pub(super) fn skipped(&mut self) {
        if let Some(chassis) = self.chassis {
            self.advance_shared_supply(chassis.last.map(|draw| draw + chassis.silent));
        }
    }

    pub fn snapshot(&self) -> Snapshot {
        Snapshot {
            dk: self.dk.state(),
            cq: self.dev.cq,
            load: self.load_st.clone(),
            servo: self.servo,
            mains_ph: self.mains_ph,
            chassis: self.chassis,
            y: self.y,
            v_prev: self.v_prev,
        }
    }

    /// Back to a snapshot. Real-time safe (copies into the existing
    /// buffers).
    pub fn restore(&mut self, s: &Snapshot) {
        self.restore_state(s, false);
    }

    pub(in crate::harmonics_circuit) fn recover_signal(&mut self, s: &Snapshot) {
        self.restore_state(s, true);
    }

    fn restore_state(&mut self, s: &Snapshot, keep_supply: bool) {
        self.dk.set_state(&s.dk);
        self.dev.cq = s.cq;
        self.load_st.clone_from(&s.load);
        self.servo = s.servo;
        if !keep_supply {
            self.mains_ph = s.mains_ph;
        }
        if !keep_supply {
            self.chassis = s.chassis;
        } else if let (Some(chassis), Some(rest)) = (&mut self.chassis, s.chassis) {
            chassis.last = rest.last;
        }
        self.y = s.y;
        self.v_prev = s.v_prev;
        self.u[self.src.bias] = self.bias0 + self.servo;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use audivane_protocol::circuit::{
        MOSFET_FOLLOWER_REFERENCE, MosfetFollowerCircuit, OutputCoupling,
    };

    fn load8() -> Load {
        Load::new(&ImpedanceCurve {
            name: "8 ohm".into(),
            points: [10.0, 1000.0, 100_000.0]
                .iter()
                .map(|&hz| ImpedancePoint {
                    hz,
                    ohm: 8.0,
                    deg: Some(0.0),
                })
                .collect(),
        })
    }

    /// The settled point, against the study's report: K_n 1.645 A/V^2
    /// (3.699 S, V_gs 5.081 V), R_d 2577, R_s 511, gate bias -14.25 V, Cgd
    /// at idle 216 pF, the sink 1.99 A, out DC 0.002 V.
    #[test]
    fn operating_points_settle_where_the_values_say() {
        for (name, c) in [
            ("se", MOSFET_FOLLOWER_REFERENCE),
            (
                "cap",
                MosfetFollowerCircuit {
                    output_coupling: OutputCoupling::Capacitor,
                    supply: audivane_protocol::circuit::FollowerSupply {
                        regulated: false,
                        mains_hz: Some(50.0),
                        ..MOSFET_FOLLOWER_REFERENCE.supply
                    },
                    ..MOSFET_FOLLOWER_REFERENCE
                },
            ),
            (
                "pp",
                MosfetFollowerCircuit {
                    topology: FollowerTopology::PushPull,
                    iq: 1.0,
                    ..MOSFET_FOLLOWER_REFERENCE
                },
            ),
        ] {
            let a = Amp::new(&c, &load8(), 192_000.0).unwrap();
            let (vp, out) = (a.out[O_VP], a.out[O_SRC]);
            let v = Values::new(&c).unwrap();
            let gm = v.n.small_signal(c.iq, c.rail).0;
            let cgd = CGD.c0 * (1.0 + (c.rail - v.vgs_n) / CGD.v0).powf(-CGD.m);
            println!(
                "{name}: K_n {:.3} A/V^2 (g_m {gm:.3} S, V_gs {:.3} V); R_d {:.0} R_s {:.0}, \
                 gate bias {:.2} V; Cgd {:.0} pF; +rail {vp:+.2} V, out DC {out:+.4} V, \
                 servo {:+0.4} V, sink {:.3} A, e_src {:.2} V",
                v.n.k,
                v.vgs_n,
                v.r_d,
                v.r_sj,
                v.v_gate_bias,
                cgd * 1e12,
                a.servo,
                v.ccs_i,
                v.e_src,
            );
            assert!((out - 0.0).abs() < 0.05, "{name}: out DC {out}");
            assert!((vp - c.rail).abs() < 0.1, "{name}: +rail {vp}");
        }
    }

    /// The designed output impedance and threshold match the study's
    /// devices.
    #[test]
    fn the_output_device_is_the_studys() {
        for (c, k, gm) in [
            (MOSFET_FOLLOWER_REFERENCE, 1.645, 3.699),
            (
                MosfetFollowerCircuit {
                    topology: FollowerTopology::PushPull,
                    iq: 1.0,
                    ..MOSFET_FOLLOWER_REFERENCE
                },
                1.170,
                2.206,
            ),
        ] {
            let v = Values::new(&c).unwrap();
            println!("K_n {:.3} (study {k:.3}), V_gs {:.3}", v.n.k, v.vgs_n);
            assert!((v.n.k - k).abs() < 0.01, "{} vs {k}", v.n.k);
            assert!((v.n.small_signal(c.iq, c.rail).0 - gm).abs() < 0.01);
        }
        let v = Values::new(&MOSFET_FOLLOWER_REFERENCE).unwrap();
        assert!((v.vgs_n - 5.081).abs() < 0.01);
        assert!((v.v_gate_bias + 14.25).abs() < 0.05);
    }

    /// A mains-fed supply puts its ripple at the output (the study: 100 Hz
    /// at -101 dBFS single-ended, 200 Hz lower) and reports its mains for
    /// the hum table; an averaged-DC supply reports none.
    #[test]
    fn a_mains_supply_hums_at_its_ripple() {
        let mains = MosfetFollowerCircuit {
            supply: audivane_protocol::circuit::FollowerSupply {
                regulated: false,
                mains_hz: Some(50.0),
                ..MOSFET_FOLLOWER_REFERENCE.supply
            },
            ..MOSFET_FOLLOWER_REFERENCE
        };
        let rate = 192_000.0;
        let mut a = Amp::new(&mains, &load8(), rate).unwrap();
        assert_eq!(a.mains_hz(rate), Some(50.0));
        let n = rate as usize;
        let mut y = Vec::with_capacity(n);
        for _ in 0..n {
            let held = a.y;
            y.push(a.tick(0.0, 1, ITER, 3 * ITER).0.unwrap_or(held));
        }
        let mag = |f: f64| {
            let w = TAU * f / rate;
            let seg = &y[n / 2..];
            let (mut re, mut im) = (0.0, 0.0);
            for (i, &v) in seg.iter().enumerate() {
                let ph = w * (i + n / 2) as f64;
                re += v * ph.cos();
                im += v * ph.sin();
            }
            2.0 * re.hypot(im) / seg.len() as f64
        };
        // The sample out is normalised to 12.8 V peak at 0 dBFS.
        let h100 = 20.0 * (mag(100.0) * 12.8 / 12.8).log10();
        let h50 = 20.0 * mag(50.0).log10();
        println!("idle hum: 50 Hz {h50:.1} dBFS, 100 Hz {h100:.1} dBFS (study about -101)");
        assert!((-130.0..=-60.0).contains(&h100), "{h100}");
        assert!(h50 < h100 - 6.0, "{h50} vs {h100}");
        let averaged = MosfetFollowerCircuit {
            supply: audivane_protocol::circuit::FollowerSupply {
                mains_hz: None,
                ..mains.supply
            },
            ..mains
        };
        let b = Amp::new(&averaged, &load8(), rate).unwrap();
        assert_eq!(b.mains_hz(rate), None);
    }

    /// An operating point the stage cannot reach is refused, by name.
    #[test]
    fn an_impossible_operating_point_is_refused() {
        // A complementary pair's source resistors floor its output
        // impedance (2 x 0.1 ohm in parallel): 0.04 ohm cannot be reached.
        let mut c = MOSFET_FOLLOWER_REFERENCE;
        c.topology = FollowerTopology::PushPull;
        c.iq = 1.0;
        c.source_ohm = 0.04;
        let e = Values::new(&c).err().unwrap();
        println!("{e}");
        assert!(e.contains("model.source_ohm"), "{e}");
        // A single-ended stage whose gm would have to be negative (past the
        // sink's own conductance) is refused too.
        let mut c = MOSFET_FOLLOWER_REFERENCE;
        c.source_ohm = 300.0;
        assert!(Values::new(&c).is_err());
    }

    /// A +12 dBFS 1 kHz sine into 8 ohm clips the way the study's does:
    /// the positive half at the rail (+19.8 V), the negative where the JFET
    /// leaves saturation (-14.7 V, before the sink's -I_q R at -16 V).
    #[test]
    fn clipping_reaches_the_rails_and_the_jfet_leaves_saturation_first() {
        let rate = 192_000.0;
        let mut a = Amp::new(&MOSFET_FOLLOWER_REFERENCE, &load8(), rate).unwrap();
        let w = TAU * 1000.0 / rate;
        let (mut hi, mut lo) = (f64::MIN, f64::MAX);
        for i in 0..(0.4 * rate) as usize {
            let _ = a.tick(4.0 * (w * i as f64).cos(), 1, ITER, 3 * ITER);
            // The physical load voltage (the outputs are in volts; the
            // sample out is normalised).
            let v = a.out[O_OUT];
            hi = hi.max(v);
            lo = lo.min(v);
        }
        println!("+12 dBFS 1 kHz 8 ohm: load peaks {hi:+.2} / {lo:+.2} V (study +19.78 / -14.71)");
        assert!((19.4..=20.0).contains(&hi), "{hi}");
        assert!((-15.2..=-14.3).contains(&lo), "{lo}");
    }
}
