//! The single-ended triode amp ([`SeTriodeCircuit`]) as a runtime circuit.
//!
//! Driver: a triode (medium-mu on a constant-current plate load, or a
//! resistor-loaded high-mu), fixed or cathode bias. Into the power grid
//! either through a coupling capacitor and grid leak (grid current charges
//! the capacitor: blocking after an overload, recovering with `Cc Rg`) or
//! directly (the power cathode returned to a raised DC bias reference,
//! so grid current loads the driver plate and there is no blocking),
//! then a grid stopper. Power: a directly heated low-mu triode, fixed or
//! cathode bias, into a gapped single-ended output transformer referred to
//! the primary: winding resistances, leakage inductance, winding
//! capacitance, and the magnetising inductance carrying the plate's DC on
//! a saturating core ([`Core`]); the stage's load across the secondary
//! ([`LoadFit`], referred by `n²`). Supply: regulated, or a vacuum or
//! silicon rectifier into a capacitor-input (CLC) or choke-input (LC)
//! filter, fed averaged DC or full-wave rectified mains (`|sin|` of the
//! mains, one rectifier port: a bridge's two conducting diodes in series
//! behave as one with the source's polarity folded).
//!
//! The defaults ([`audivane_protocol::circuit::SE_TRIODE_REFERENCE`]) are
//! the layer system's own operating point: the plate's AC load at the
//! nominal tap is the preset's 4 k, the source impedance at the tap the
//! output stage's 3 ohm, the core calibrated to the flux layer's anchor, so
//! the small-signal response matches the `set_amp` layers with their output
//! stage within 0.1 dB, 10 Hz to 20 kHz (the study).
//!
//! **Scaling.** The input is scaled so that the power grid swings
//! `drive_v` peak for a 0 dBFS 1 kHz sine, the output so that the
//! small-signal gain at 1 kHz is 1 (as the layers with their output stage
//! normalised to the midband).

use super::se_rectified_supply::{BLEEDER, CHOKE_SNUBBER_F, Rail, RailState};
use crate::harmonics::circuit::devices::{
    CCS_HEADROOM, Ccs, Core, Flux, Koren, MAXOFF, Nonlinear, Rectifier, koren,
};
use crate::harmonics::circuit::load::{LoadFit, LoadState};
use crate::harmonics::circuit::solver::dk::{Dk, DkState, Integrator, MAXK, Netlist, StepCtx};
use crate::harmonics::circuit::solver::newton;
use crate::harmonics::output_stage::Load;
use audivane_protocol::circuit::{
    CircuitBias, Coupling, DriverLoad, SE_TRIODE_REFERENCE, SeTriodeCircuit, SupplyFilter,
    SupplyKind, tube_max_plate_v, tube_max_plate_w,
};
use std::sync::atomic::{AtomicBool, Ordering};

pub(super) mod connected;
mod split;

/// Port indices.
/// The output resistance of the driver's current source, ohm (a cascoded
/// source is in the megohms).
const CCS_OUTPUT_OHM: f64 = 10e6;

const P_GD: usize = 0;
const P_PD: usize = 1;
const P_GP: usize = 2;
const P_PP: usize = 3;
const P_LM: usize = 4;
/// Then the driver's current source (when it has one), then the rectifier
/// (when the supply has one): [`Devices::ccs`], [`Devices::rect_port`].
const P_CCS: usize = 5;

/// Output rows.
const O_LOAD: usize = 0;
const O_VGK: usize = 1;
const O_BPLUS: usize = 2;
const O_PRIMARY_DROP: usize = 6;
const O_DRIVER_FEED_DROP: usize = 7;
const O_COUNT: usize = 8;

/// Iterations left below which a sample gets no substep retry (a spent
/// budget).
pub const MIN_SUB_ITER: usize = 8;
/// Most samples one step may span after a spent budget skipped some.
pub const MAX_LAG: usize = 4;
/// Newton iterations per attempt: the full step and each substep. The SE
/// triode measured at most 4 per sample on music, 10 on music driven 20 dB
/// past the reference and up to 56 (with substeps) on full-scale treble
/// at the source limit; at 16 per attempt such samples were held, at 32
/// almost none is.
pub const ITER: usize = 32;
/// Driver grid stopper, ohm.
const DRIVER_STOPPER: f64 = 1e3;
/// The driver rail's decoupling capacitor (resistor load), F.
const RAIL_CAP: f64 = 10e-6;
/// Minimum driver rail feed resistance, ohm.
const DRIVER_FEED_MIN_OHM: f64 = 1.0;

/// The circuit's devices: the nonlinear ports' models and states.
#[derive(Clone, Debug)]
pub struct Devices {
    driver: Koren,
    power: Koren,
    core: Core,
    flux: Flux,
    rectifier: Option<Rectifier>,
    rect_port: usize,
    /// The driver's current source, at port [`P_CCS`].
    ccs: Option<Ccs>,
    grid_current: bool,
    split_fixed: bool,
    split_cathode: bool,
}

impl Devices {
    #[inline]
    fn solve(&mut self, dk: &mut Dk, u: &[f64], out: &mut [f64], limit: usize) -> (usize, bool) {
        if self.split_fixed {
            split::solve(dk, u, self, out, limit)
        } else if self.split_cathode {
            split::solve_cathode(dk, u, self, out, limit)
        } else {
            dk.solve(u, self, out, limit)
        }
    }
}

impl Nonlinear for Devices {
    fn offdiag(&self) -> &[(usize, usize)] {
        // Each plate current depends on its grid.
        split::PLATE_GRID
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
        if self.grid_current {
            (i[P_GD], jd[P_GD]) = self.driver.ig(v[P_GD]);
            (i[P_GP], jd[P_GP]) = self.power.ig(v[P_GP]);
        } else {
            (i[P_GD], jd[P_GD]) = (0.0, 0.0);
            (i[P_GP], jd[P_GP]) = (0.0, 0.0);
        }
        (i[P_PD], jo[0], jd[P_PD]) = self.driver.ip(v[P_GD], v[P_PD]);
        (i[P_PP], jo[1], jd[P_PP]) = self.power.ip(v[P_GP], v[P_PP]);
        let (lam, dlam) = self.flux.at(ctx, v[P_LM]);
        let (im, dim) = self.core.current(lam);
        i[P_LM] = im;
        jd[P_LM] = dim * dlam;
        if let Some(c) = self.ccs {
            (i[P_CCS], jd[P_CCS]) = c.current(v[P_CCS]);
        }
        if let Some(r) = self.rectifier {
            let p = self.rect_port;
            (i[p], jd[p]) = r.current(v[p]);
        }
    }

    #[inline]
    fn commit(&mut self, ctx: StepCtx, v: &[f64], _: &[f64]) {
        self.flux.commit(ctx, v[P_LM]);
    }
}

/// The operating point and derived element values.
#[derive(Clone, Debug)]
pub struct Values {
    pub n2: f64,
    pub iq_power: f64,
    pub iq_driver: f64,
    driver_plate_ground_v: f64,
    power_cathode_ref_v: f64,
    cathode: audivane_protocol::circuit::SeCathodeNetwork,
    pub bplus: f64,
    /// Supply source: DC, or the mains peak.
    pub e_src: f64,
}

/// The source indices in `u`.
#[derive(Clone, Copy, Debug)]
struct Sources {
    input: usize,
    supply: usize,
    bias: Option<usize>,
    cathode_ref: Option<usize>,
    load: usize,
}

/// A runnable amp: the solver, its devices and sources, the load and the
/// scaling (module docs).
#[derive(Clone, Debug)]
pub struct Amp {
    dk: Dk,
    embedded_supply: Option<super::se_rectified_supply::Rail>,
    dev: Devices,
    u: Vec<f64>,
    src: Sources,
    load: LoadFit,
    load_st: LoadState,
    pub vals: Values,
    /// Input DC (the driver's fixed bias), V.
    input_dc: f64,
    /// Input volts per unit sample.
    in_scale: f64,
    /// Output units per primary-referred load volt.
    out_scale: f64,
    /// Mains: phase increment per sample (rad; 0: averaged DC) and phase.
    mains_dw: f64,
    mains_ph: f64,
    rail: Option<SharedRail>,
    external_rail: Option<f64>,
    out: [f64; O_COUNT],
    /// The last accepted output (held over a sample that does not
    /// converge).
    pub y: f64,
    /// How long a readout tone settles, s: three of the slowest network's
    /// time constants (cathode bypass, coupling, supply filter), 0.3 to
    /// 1.5 s.
    pub settle_s: f64,
    pub(super) probe_top: f64,
    /// The bounded retry: solvers at h/2 and h/4 with the load at their
    /// steps ([`Self::step_iters`]).
    subs: [Sub; 2],
    /// Solvers at 2h, 3h and 4h: one step over the samples a spent budget
    /// skipped ([`Self::tick`]).
    supers: [Sub; MAX_LAG - 1],
    /// Scratch load state for a substep attempt.
    work_load: LoadState,
    /// The last accepted input (volts at the driver grid, around its
    /// bias): substeps interpolate from it.
    v_prev: f64,
    pub stats: Stats,
}

/// A stereo chassis's shared supply as one lane's local copy
/// ([`super::chassis`]): the CLC and the mains phase that feeds it.
#[derive(Clone, Copy, Debug)]
pub(super) struct ChassisRail {
    supply: Rail,
    mains_ph: f64,
    mains_dw: f64,
    peak: f64,
}

impl ChassisRail {
    #[inline]
    pub(super) fn rail(&self) -> f64 {
        self.supply.state.b_plus
    }

    /// One step from all simultaneous channel draws.
    #[inline]
    pub(super) fn advance(&mut self, total_draw: f64) {
        tick_shared(
            &mut self.supply,
            &mut self.mains_ph,
            self.mains_dw,
            self.peak,
            total_draw,
        );
    }
}

/// Step a shared CLC from all simultaneous channel draws, then move the
/// mains on by one sample.
#[inline]
fn tick_shared(supply: &mut Rail, mains_ph: &mut f64, mains_dw: f64, peak: f64, total_draw: f64) {
    let source = if mains_dw > 0.0 {
        peak * mains_ph.sin().abs()
    } else {
        peak
    };
    supply.tick(source, peak, Some(total_draw));
    if mains_dw > 0.0 {
        *mains_ph = (*mains_ph + mains_dw).rem_euclid(std::f64::consts::TAU);
    }
}

#[derive(Clone, Copy, Debug)]
struct SharedRail {
    supply: Rail,
    primary_ohm: f64,
    feed_ohm: Option<f64>,
    ccs_conductance: f64,
    silent_draw: f64,
    last_draw: f64,
}

/// A substep solver: `m` steps of `h / m`.
#[derive(Clone, Debug)]
struct Sub {
    dk: Dk,
    load: LoadFit,
}

/// How the solves went (since the build).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Stats {
    /// Samples solved at the full step, by two and by four substeps.
    pub full: u64,
    pub halves: u64,
    pub quarters: u64,
    /// Steps of two to four samples at once (after a spent budget).
    pub supers: u64,
    /// Samples no attempt solved (the state kept, the output held).
    pub held: u64,
    /// Most Newton iterations a sample took (every attempt together).
    pub max_iter: usize,
    /// Newton iterations in all.
    pub iters: u64,
    /// Solver samples at the clip: the output stage within 12 % of a rail,
    /// or the bounded overload estimate (class AB feedback amp only).
    pub clipped: u64,
}

impl Stats {
    pub(super) fn record_substeps(&mut self, divisions: usize) {
        match divisions {
            2 => self.halves += 1,
            4 => self.quarters += 1,
            _ => unreachable!(),
        }
    }
}

/// A full snapshot of an amp's state (for the reset to rest).
#[derive(Clone, Debug)]
pub struct Snapshot {
    dk: DkState,
    flux: Flux,
    load: LoadState,
    mains_ph: f64,
    y: f64,
    v_prev: f64,
    rail: Option<RailState>,
    last_supply_draw: f64,
}

#[cfg(test)]
#[derive(Debug, PartialEq)]
pub(super) struct EmbeddedSupplyState {
    mains_phase: u64,
    companions: [(u64, u64); 3],
    rectifier_voltage: u64,
}

/// Check `c`'s operating point (cheap: no build).
pub fn check(c: &SeTriodeCircuit) -> Result<(), String> {
    Values::new(c).map(|_| ())
}

// Solve the current through a real self-bias resistor. The driver's
// plate resistor reduces its anode voltage as the cathode voltage rises.
fn cathode_current(tube: Koren, plate_v: f64, plate_loss_ohm: f64, cathode_ohm: f64) -> f64 {
    let (mut low, mut high) = (0.0, 1.0);
    for _ in 0..52 {
        let i = 0.5 * (low + high);
        if tube.ip(-i * cathode_ohm, plate_v - i * plate_loss_ohm).0 > i {
            low = i;
        } else {
            high = i;
        }
    }
    0.5 * (low + high)
}

impl Values {
    fn new(c: &SeTriodeCircuit) -> Result<(Self, Koren, Koren), String> {
        let kd = koren(c.driver.tube);
        let kp = koren(c.power.tube);
        let self_bias = c.bias == CircuitBias::Cathode;
        let cathode = c.cathode.filter(|_| self_bias);
        let (iq_power, power_cathode_v) = if let Some(parts) = cathode {
            let i = cathode_current(kp, c.power.plate_v, 0.0, parts.power_ohm);
            (i, i * parts.power_ohm)
        } else {
            let i = kp.ip(c.power.bias_v, c.power.plate_v).0;
            (i, if self_bias { -c.power.bias_v } else { 0.0 })
        };
        if !iq_power.is_finite() || iq_power <= 1e-3 {
            return Err(format!(
                "model.power: the tube is cut off at {} V plate ({:.3} mA)",
                c.power.plate_v,
                iq_power * 1e3
            ));
        }
        let t = &c.transformer;
        let n2 = (t.plate_load_ohm - t.primary_ohm) / (t.nominal_ohm + t.secondary_ohm);
        if !n2.is_finite() || n2 <= 1.0 {
            return Err("model.transformer: primary_ohm leaves no load for the plate".into());
        }

        let (iq_driver, driver_plate_ground_v, driver_cathode_v) = match (c.driver_load, cathode) {
            (DriverLoad::CurrentSource, Some(parts)) => {
                let i = cathode_current(kd, c.driver.plate_v, 0.0, parts.driver_ohm);
                let cathode_v = i * parts.driver_ohm;
                (i, c.driver.plate_v + cathode_v, cathode_v)
            }
            (DriverLoad::Resistor { ohm, rail_v }, Some(parts)) => {
                let i = cathode_current(kd, rail_v, ohm + parts.driver_ohm, parts.driver_ohm);
                (i, rail_v - i * ohm, i * parts.driver_ohm)
            }
            (load, None) => {
                let cathode_v = if self_bias { -c.driver.bias_v } else { 0.0 };
                let vp = match load {
                    DriverLoad::CurrentSource => c.driver.plate_v,
                    DriverLoad::Resistor { ohm, rail_v } => {
                        kd.load_line(c.driver.bias_v, rail_v - cathode_v, ohm)
                    }
                };
                (kd.ip(c.driver.bias_v, vp).0, vp + cathode_v, cathode_v)
            }
        };
        if !iq_driver.is_finite() || iq_driver <= 2e-5 {
            return Err(format!(
                "model.driver: the tube is cut off ({:.3} mA)",
                iq_driver * 1e3
            ));
        }
        let power_cathode_ref_v = if c.grid.coupling == Coupling::Direct {
            if self_bias {
                driver_plate_ground_v
            } else {
                driver_plate_ground_v - c.power.bias_v
            }
        } else {
            0.0
        };
        let bplus =
            c.power.plate_v + power_cathode_ref_v + power_cathode_v + iq_power * t.primary_ohm;
        let cathode = cathode.unwrap_or(audivane_protocol::circuit::SeCathodeNetwork {
            driver_ohm: driver_cathode_v / iq_driver,
            driver_bypass_uf: 100.0,
            power_ohm: power_cathode_v / iq_power,
            power_bypass_uf: 220.0,
        });
        if c.driver_load == DriverLoad::CurrentSource {
            let across = bplus - driver_plate_ground_v;
            if across.is_nan() || across < CCS_HEADROOM {
                return Err(format!(
                    "model.driver.plate_v leaves {across:.0} V across the current source; \
                     it needs at least {CCS_HEADROOM:.0} V below B+ ({bplus:.0} V)"
                ));
            }
            if c.grid.coupling == Coupling::Direct {
                let shunt_i = across / CCS_OUTPUT_OHM;
                if shunt_i > iq_driver {
                    return Err(format!(
                        "model.driver: the Direct current-source shunt supplies {:.1} µA at the requested plate voltage, \
                         more than the tube's {:.1} µA idle current",
                        shunt_i * 1e6,
                        iq_driver * 1e6
                    ));
                }
            }
        }
        if let DriverLoad::Resistor { rail_v, .. } = c.driver_load {
            let drop = bplus - rail_v;
            let min_drop = iq_driver * DRIVER_FEED_MIN_OHM;
            if drop < min_drop {
                return Err(format!(
                    "model.driver_load.rail_v leaves {:.1} mV below B+ ({bplus:.3} V); \
                     the driver feed resistor needs at least {:.1} mV",
                    drop * 1e3,
                    min_drop * 1e3
                ));
            }
        }
        let driver_plate_v = driver_plate_ground_v - driver_cathode_v;
        for (stage, tube, plate_v, idle_i) in [
            ("driver", c.driver.tube, driver_plate_v, iq_driver),
            ("power", c.power.tube, c.power.plate_v, iq_power),
        ] {
            let max_v = tube_max_plate_v(tube);
            if plate_v > max_v {
                return Err(format!(
                    "model.{stage}: plate-to-cathode voltage {plate_v:.2} V exceeds the tube's {max_v:.0} V rating"
                ));
            }
            let plate_w = plate_v * idle_i;
            let max = tube_max_plate_w(tube);
            if plate_w > max {
                return Err(format!(
                    "model.{stage}: plate dissipation {plate_w:.2} W exceeds the tube's {max:.2} W rating"
                ));
            }
        }
        let i_tot = iq_power + iq_driver;
        let s = &c.supply;
        let e_src = match s.kind {
            SupplyKind::Regulated => bplus,
            kind => {
                let r = if kind == SupplyKind::TubeRectifier {
                    Rectifier::Tube
                } else {
                    Rectifier::Silicon
                };
                let dc = bplus + i_tot * (s.winding_ohm + s.choke_ohm) + r.drop(i_tot);
                match (s.mains_hz, s.filter) {
                    // Choke input averages the rectified sine: 2/pi of
                    // its peak.
                    (Some(_), SupplyFilter::ChokeInput) => dc * std::f64::consts::FRAC_PI_2,
                    _ => dc,
                }
            }
        };
        Ok((
            Self {
                n2,
                iq_power,
                iq_driver,
                driver_plate_ground_v,
                power_cathode_ref_v,
                cathode,
                bplus,
                e_src,
            },
            kd,
            kp,
        ))
    }
    fn driver_source(&self, c: &SeTriodeCircuit) -> Option<Ccs> {
        (c.driver_load == DriverLoad::CurrentSource).then(|| {
            let i = if c.grid.coupling == Coupling::Direct {
                let headroom = self.bplus - self.driver_plate_ground_v;
                // The output resistor already supplies part of the idle current.
                let shunt_i = headroom / CCS_OUTPUT_OHM;
                (self.iq_driver - shunt_i) / (Ccs { i: 1.0 }).current(headroom).0
            } else {
                self.iq_driver
            };
            Ccs { i }
        })
    }
}

/// The netlist of `c` with its values; the load as `g0` plus a current
/// source.
fn netlist(
    c: &SeTriodeCircuit,
    v: &Values,
    load_g0: f64,
    separate_rail: bool,
) -> (Netlist, Sources, bool) {
    let mut n = Netlist::default();
    let t = &c.transformer;
    let s = &c.supply;
    let bp = n.node();
    let (supply, rect_port) = match s.kind {
        SupplyKind::Regulated => (n.vsrc(bp, 0), None),
        _ if separate_rail => (n.vsrc(bp, 0), None),
        _ => {
            let src = n.node();
            let s2 = n.node();
            let n1 = n.node();
            let n1b = n.node();
            let u = n.vsrc(src, 0);
            n.r(src, s2, s.winding_ohm.max(0.1));
            if s.filter == SupplyFilter::CapacitorInput {
                n.c(n1, 0, s.reservoir_uf * 1e-6);
            } else {
                // A small snubber keeps the choke's node defined while the
                // rectifier is off.
                n.c(n1, 0, CHOKE_SNUBBER_F);
            }
            n.l(n1, n1b, s.choke_h);
            n.r(n1b, bp, s.choke_ohm.max(0.1));
            n.c(bp, 0, s.filter_uf * 1e-6);
            n.r(bp, 0, BLEEDER);
            (u, Some((s2, n1)))
        }
    };
    // Driver.
    let gin = n.node();
    let g1 = n.node();
    let p1 = n.node();
    let cathode_bias = c.bias == CircuitBias::Cathode;
    let k1 = if cathode_bias {
        let k = n.node();
        n.r(k, 0, v.cathode.driver_ohm);
        n.c(k, 0, v.cathode.driver_bypass_uf * 1e-6);
        k
    } else {
        0
    };
    let input = n.vsrc(gin, 0);
    n.r(gin, g1, DRIVER_STOPPER);
    let mut ccs_port = None;
    let driver_rail = match c.driver_load {
        DriverLoad::CurrentSource => {
            ccs_port = Some((bp, p1));
            if c.grid.coupling == Coupling::Direct {
                // A real current source's output resistance: with direct
                // coupling nothing else ties the driver plate (and the
                // power grid) to a voltage.
                n.r(bp, p1, CCS_OUTPUT_OHM);
            }
            p1
        }
        DriverLoad::Resistor { ohm, rail_v } => {
            let rail = n.node();
            n.r(bp, rail, driver_feed_ohm(v, rail_v));
            n.c(rail, 0, RAIL_CAP);
            n.r(rail, p1, ohm);
            rail
        }
    };
    // Power grid. In Direct, the stopper connects straight to the driver
    // plate. The power stage's raised cathode reference sets the DC bias.
    let mut bias = None;
    let mut cathode_ref = None;
    let g2a = if c.grid.coupling == Coupling::Direct {
        p1
    } else {
        n.node()
    };
    let g2 = n.node();
    let k2_ref = match c.grid.coupling {
        Coupling::Capacitor => {
            n.c(p1, g2a, c.grid.cap_uf * 1e-6);
            let leak = c.grid.leak_kohm * 1e3;
            if cathode_bias {
                n.r(g2a, 0, leak);
            } else {
                let vb = n.node();
                bias = Some(n.vsrc(vb, 0));
                n.r(g2a, vb, leak);
            }
            0
        }
        Coupling::Direct => {
            let k2_ref = n.node();
            cathode_ref = Some(n.vsrc(k2_ref, 0));
            k2_ref
        }
    };
    n.r(g2a, g2, c.grid.stopper_ohm.max(1.0));
    let k2 = if cathode_bias {
        let k = n.node();
        n.r(k, k2_ref, v.cathode.power_ohm);
        n.c(k, k2_ref, v.cathode.power_bypass_uf * 1e-6);
        k
    } else {
        k2_ref
    };
    let p2 = n.node();
    // Transformer, primary referred: B+ -> [magnetising || leakage, Rsec,
    // load (with the winding capacitance across it)] -> m -> Rpri -> plate.
    let m = n.node();
    n.r(p2, m, t.primary_ohm.max(0.1));
    let x = n.node();
    n.l(m, x, t.leakage_mh * 1e-3);
    let o = n.node();
    n.r(x, o, (t.secondary_ohm * v.n2).max(0.1));
    n.c(o, bp, t.winding_nf * 1e-9);
    n.r(o, bp, 1.0 / load_g0);
    let load_local = n.isrc(o, bp);
    // Ports (order fixed by P_*).
    n.port(g1, k1);
    n.port(p1, k1);
    n.port(g2, k2);
    n.port(p2, k2);
    n.port(bp, m);
    if let Some((a, b)) = ccs_port {
        n.port(a, b);
    }
    if let Some((a, b)) = rect_port {
        n.port(a, b);
    }
    // Outputs (order fixed by O_*).
    n.output(o, bp);
    n.output(g2, k2);
    n.output(bp, 0);
    n.output(p2, k2);
    n.output(k2, 0);
    n.output(p1, k1);
    if separate_rail {
        n.output(m, p2);
        n.output(bp, driver_rail);
    }
    let nv = n.vsrc.len();
    let src = Sources {
        input,
        supply,
        bias,
        cathode_ref,
        load: nv + load_local,
    };
    (n, src, rect_port.is_some())
}

fn driver_feed_ohm(v: &Values, rail_v: f64) -> f64 {
    ((v.bplus - rail_v) / v.iq_driver).max(DRIVER_FEED_MIN_OHM)
}

/// Three of the slowest time constants of `c`'s networks, s (0.3 to 1.5).
fn settle_time(c: &SeTriodeCircuit, v: &Values) -> f64 {
    let mut tau = 0.0f64;
    if c.bias == CircuitBias::Cathode {
        tau = tau
            .max(v.cathode.power_ohm * v.cathode.power_bypass_uf * 1e-6)
            .max(v.cathode.driver_ohm * v.cathode.driver_bypass_uf * 1e-6);
    }
    if c.grid.coupling == Coupling::Capacitor {
        tau = tau.max(c.grid.cap_uf * 1e-6 * c.grid.leak_kohm * 1e3);
    }
    if c.supply.kind != SupplyKind::Regulated {
        // The LC filter's ring decays with 2 L / R.
        tau =
            tau.max(2.0 * c.supply.choke_h / (c.supply.choke_ohm + c.supply.winding_ohm).max(1.0));
    }
    (3.0 * tau).clamp(0.3, 1.5)
}

impl Amp {
    #[cfg(feature = "offline-coupled-load")]
    pub(super) fn coupled_trial(
        &mut self,
        prev: &Self,
        input_v: f64,
        j: f64,
        shared: bool,
    ) -> Option<f64> {
        self.dk.inherit_state(&prev.dk);
        self.dev.flux = prev.dev.flux;
        self.rail = prev.rail;
        self.mains_ph = prev.mains_ph;
        let n = self.vals.n2.sqrt();
        self.load.external_j = Some(j / n);
        self.external_rail = if shared { self.supply_voltage() } else { None };
        let (_, ok) = self.step_full(input_v, 64);
        self.external_rail = None;
        ok.then_some(self.out[O_LOAD] / n)
    }

    #[cfg(feature = "offline-coupled-load")]
    pub(super) fn coupled_g(&self) -> f64 {
        self.vals.n2 * self.load.g0
    }

    pub(in crate::harmonics::circuit) fn require_full_residual(&mut self, required: bool) {
        self.dk.require_full_residual(required);
    }

    /// Native full-scale input and terminal voltage references.
    pub(super) fn jack_calibration(&self) -> (f64, f64) {
        (self.in_scale, self.out_scale.recip() / self.vals.n2.sqrt())
    }

    /// Build at `rate`, settle to the operating point and calibrate (module
    /// docs, "Scaling"). Off the audio thread (a few tenths of a second).
    pub fn new(c: &SeTriodeCircuit, load: &Load, rate: f64) -> Result<Self, String> {
        Self::build(c, load, rate, false, 1, &AtomicBool::new(false))
    }

    pub(super) fn new_shared_rail(
        c: &SeTriodeCircuit,
        load: &Load,
        rate: f64,
    ) -> Result<Self, String> {
        Self::build(c, load, rate, true, 1, &AtomicBool::new(false))
    }

    pub(crate) fn new_for_chassis(
        c: &SeTriodeCircuit,
        load: &Load,
        rate: f64,
        chassis_channels: usize,
    ) -> Result<Self, String> {
        Self::new_for_chassis_cancellable(c, load, rate, chassis_channels, &AtomicBool::new(false))
    }

    pub(super) fn new_for_chassis_cancellable(
        c: &SeTriodeCircuit,
        load: &Load,
        rate: f64,
        chassis_channels: usize,
        cancel: &AtomicBool,
    ) -> Result<Self, String> {
        Self::build(
            c,
            load,
            rate,
            c.supply.kind != SupplyKind::Regulated,
            chassis_channels,
            cancel,
        )
    }

    fn build(
        c: &SeTriodeCircuit,
        load: &Load,
        rate: f64,
        separate_rail: bool,
        chassis_channels: usize,
        cancel: &AtomicBool,
    ) -> Result<Self, String> {
        let (vals, kd, kp) = Values::new(c)?;
        let h = 1.0 / rate;
        let fit = LoadFit::new(load, vals.n2, h)?;
        let (net, src, rect) = netlist(c, &vals, fit.g0, separate_rail);
        let core = Core::gapped(
            c.transformer.primary_h,
            c.transformer.gap_share,
            c.transformer.dc_flux,
            vals.iq_power,
        );
        let rectifier = rect.then(|| {
            if c.supply.kind == SupplyKind::TubeRectifier {
                Rectifier::Tube
            } else {
                Rectifier::Silicon
            }
        });
        let ccs = vals.driver_source(c);
        let mut dev = Devices {
            driver: kd,
            power: kp,
            core,
            flux: Flux {
                lam: core.flux_for(vals.iq_power),
                v: 0.0,
            },
            rectifier,
            rect_port: if ccs.is_some() { P_CCS + 1 } else { P_CCS },
            ccs,
            grid_current: c.grid.grid_current,
            // Regulated and separate rails both prescribe B+ in the audio netlist.
            split_fixed: !rect && c.bias == CircuitBias::Fixed,
            split_cathode: !rect && c.bias == CircuitBias::Cathode && ccs.is_none(),
        };
        let fixed = c.bias == CircuitBias::Fixed;
        let input_dc = if fixed { c.driver.bias_v } else { 0.0 };
        let mut u = vec![0.0; net.sources()];
        let set_dc = |u: &mut [f64], r: f64, e: f64| {
            u[src.input] = input_dc * r;
            u[src.supply] = e * r;
            if let Some(b) = src.bias {
                u[b] = c.power.bias_v * r;
            }
            if let Some(k) = src.cathode_ref {
                u[k] = vals.power_cathode_ref_v * r;
            }
            u[src.load] = 0.0;
        };
        // DC settle with backward Euler (damps every mode), sources ramped:
        // averaged supply (the load's DC voltage is 0: the transformer
        // carries no DC to the secondary, so the load is its g0 alone).
        // First coarse (5 ms steps for 20 s: the slowest networks, a
        // decoupled rail or a big bypass, settle), then fine.
        let mut out = [0.0; O_COUNT];
        let dc_e = match (separate_rail, c.supply.mains_hz, c.supply.filter) {
            (true, _, _) => vals.bplus,
            (false, Some(_), SupplyFilter::ChokeInput) => vals.e_src / std::f64::consts::FRAC_PI_2,
            _ => vals.e_src,
        };
        let mut state = None;
        for (h_dc, seconds, ramp_s) in [(5e-3, 20.0, 1.0), (2e-4, 0.5, 0.0)] {
            let mut dc = Dk::new(&net, h_dc, Integrator::BackwardEuler)?;
            dc.max_dv = 20.0;
            dc.predict = false;
            if let Some(s) = &state {
                dc.set_state(s);
            }
            let steps = (seconds / h_dc) as usize;
            let ramp = ((ramp_s / h_dc) as usize).max(1);
            for s in 0..steps {
                if s.is_multiple_of(256) && cancel.load(Ordering::Relaxed) {
                    return Err("Render cancelled.".into());
                }
                let r = if ramp_s > 0.0 {
                    (s as f64 / ramp as f64).min(1.0)
                } else {
                    1.0
                };
                set_dc(&mut u, r, dc_e);
                if !dev.solve(&mut dc, &u, &mut out, 60).1 {
                    return Err("the circuit has no DC operating point (settle failed)".into());
                }
            }
            state = Some(dc.state());
        }
        let mut dk = Dk::new(&net, h, Integrator::Trapezoidal)?;
        dk.set_state(state.as_ref().expect("settled"));
        let solver = |step: f64| -> Result<Sub, String> {
            let load = fit.at_step(step)?;
            let (net, _, _) = netlist(c, &vals, load.g0, separate_rail);
            Ok(Sub {
                dk: Dk::new(&net, step, Integrator::Trapezoidal)?,
                load,
            })
        };
        let subs = [solver(h / 2.0)?, solver(h / 4.0)?];
        let supers = [solver(2.0 * h)?, solver(3.0 * h)?, solver(4.0 * h)?];
        dev.flux.v = 0.0;
        set_dc(&mut u, 1.0, vals.e_src);
        let settle_s = settle_time(c, &vals);
        let mains_dw = c
            .supply
            .mains_hz
            .filter(|_| rect || separate_rail)
            .map_or(0.0, |f| std::f64::consts::TAU * f * h);
        let idle_draw = vals.iq_driver + vals.iq_power;
        let rail = separate_rail.then(|| SharedRail {
            ccs_conductance: if c.grid.coupling == Coupling::Direct {
                CCS_OUTPUT_OHM.recip()
            } else {
                0.0
            },
            supply: Rail::new(
                c.supply,
                rate,
                vals.bplus,
                idle_draw * chassis_channels.max(1) as f64,
            ),
            silent_draw: idle_draw * chassis_channels.saturating_sub(1) as f64,
            last_draw: idle_draw,
            primary_ohm: c.transformer.primary_ohm.max(0.1),
            feed_ohm: match c.driver_load {
                DriverLoad::Resistor { rail_v, .. } => Some(driver_feed_ohm(&vals, rail_v)),
                DriverLoad::CurrentSource => None,
            },
        });
        let fit_state = fit.state();
        let embedded_supply = rect.then(|| Rail::new(c.supply, rate, vals.bplus, idle_draw));
        let mut amp = Amp {
            dk,
            dev,
            u,
            src,
            load_st: fit.state(),
            load: fit,
            vals,
            input_dc,
            in_scale: 1.0,
            out_scale: 1.0,
            mains_dw,
            mains_ph: 0.0,
            rail,
            embedded_supply,
            external_rail: None,
            out,
            y: 0.0,
            settle_s,
            probe_top: (SE_TRIODE_REFERENCE.drive_v / c.drive_v)
                .clamp(1.0, super::line_stage::PROBE_TOP),
            subs,
            supers,
            work_load: fit_state,
            v_prev: 0.0,
            stats: Stats::default(),
        };
        // Settle in the trapezoid; with a rectifier, trim the source until
        // B+ sits at its target on average (the drops and, with mains, the
        // rectified waveform are not exact in closed form).
        let settle = |amp: &mut Amp, s: f64| -> Result<f64, String> {
            let n = (s * rate) as usize;
            let tail = (0.1 * rate).min(n as f64) as usize;
            let mut acc = 0.0;
            for i in 0..n {
                if i.is_multiple_of(256) && cancel.load(Ordering::Relaxed) {
                    return Err("Render cancelled.".into());
                }
                if !amp.step_raw(0.0, 60) {
                    return Err("the circuit did not settle".into());
                }
                if i >= n - tail {
                    acc += amp.out[O_BPLUS];
                }
            }
            Ok(acc / tail.max(1) as f64)
        };
        if rect || separate_rail {
            for _ in 0..6 {
                let b = settle(&mut amp, 0.5)?;
                let err = amp.vals.bplus - b;
                if err.abs() < 0.2 {
                    break;
                }
                let gain = if amp.mains_dw > 0.0 && c.supply.filter == SupplyFilter::ChokeInput {
                    std::f64::consts::FRAC_PI_2
                } else {
                    1.0
                };
                amp.vals.e_src += err * gain;
                amp.u[amp.src.supply] = amp.vals.e_src;
            }
        }
        // Long enough that the rest is periodic (the hum the drive follow
        // takes out, [`super::Hum`]): the supply filter's ring decays with
        // its own time constant ([`settle_time`] is three of them).
        settle(
            &mut amp,
            if rect || separate_rail {
                (2.0 * settle_s).max(0.6)
            } else {
                0.3
            },
        )?;
        // Calibrate: a small 1 kHz tone, gains to the power grid and out.
        let rest = amp.snapshot();
        let (g_grid, g_out) = amp.small_signal_gain(rate, 1000.0, cancel)?;
        amp.restore(&rest);
        amp.in_scale = c.drive_v / g_grid;
        amp.out_scale = 1.0 / (g_out * amp.in_scale);
        if !(amp.in_scale.is_finite() && amp.out_scale.is_finite()) {
            return Err("the circuit passes no signal".into());
        }
        Ok(amp)
    }

    /// One sample at the raw input (volts at the driver grid, around its
    /// bias), at most `max_iter` Newton iterations; false: not converged
    /// (nothing changed).
    #[inline]
    fn step_raw(&mut self, v_in: f64, max_iter: usize) -> bool {
        self.step_iters(v_in, max_iter, 3 * max_iter).1
    }

    /// [`Self::step_raw`] with the iterations used: the full step (at
    /// most `cap` iterations), then (`limit` iterations in all, at least
    /// [`MIN_SUB_ITER`] left) the bounded retry, two and then four
    /// substeps with the input interpolated, each from the last accepted
    /// state; a failed attempt changes nothing (the solver keeps its state,
    /// the flux and the load are restored), so a sample no attempt solves
    /// leaves the last valid state in place.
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
        self.done(v_in, used, ok)
    }

    #[inline]
    fn done(&mut self, v_in: f64, used: usize, ok: bool) -> (usize, bool) {
        self.stats.max_iter = self.stats.max_iter.max(used);
        self.stats.iters += used as u64;
        if ok {
            self.v_prev = v_in;
        } else {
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
        let flux0 = self.dev.flux;
        let mut used = 0;
        for i in 1..=m {
            let t = i as f64 / m as f64;
            self.u[self.src.input] = self.input_dc + self.v_prev + (v_in - self.v_prev) * t;
            if self.rail.is_none() && self.mains_dw > 0.0 {
                // The sample's own phase at its end (as a full step).
                let ph = self.mains_ph + self.mains_dw * (t - 1.0);
                self.u[self.src.supply] = self.vals.e_src * ph.sin().abs();
            }
            self.u[self.src.load] = sub.load.history(&self.work_load);
            let left = limit.saturating_sub(used);
            let (it, ok) = if left == 0 {
                (0, false)
            } else {
                self.dev
                    .solve(&mut sub.dk, &self.u, &mut self.out, cap.min(left))
            };
            used += it;
            if !ok {
                self.dev.flux = flux0;
                return (used, false);
            }
            sub.load.commit(&mut self.work_load, self.out[O_LOAD]);
        }
        self.dk.copy_state_from(&sub.dk);
        self.load_st.clone_from(&self.work_load);
        self.finish_step(1);
        (used, true)
    }

    /// One step over `lag` samples (2 to [`MAX_LAG`]) from the last
    /// accepted state to this sample's input (the samples between were
    /// skipped: the circuit's time stays the music's). `behind` samples
    /// have passed since the last accepted one (more than `lag` only once
    /// a spent budget skipped past [`MAX_LAG`]): the mains moves on by
    /// them, so its phase stays the music's time.
    fn step_super(
        &mut self,
        lag: usize,
        behind: usize,
        v_in: f64,
        max_iter: usize,
    ) -> (usize, bool) {
        self.set_rail_input();
        let sup = &mut self.supers[lag - 2];
        sup.dk.copy_state_from(&self.dk);
        self.work_load.clone_from(&self.load_st);
        self.u[self.src.input] = self.input_dc + v_in;
        if self.rail.is_none() && self.mains_dw > 0.0 {
            let ph = self.mains_ph + self.mains_dw * (behind - 1) as f64;
            self.u[self.src.supply] = self.vals.e_src * ph.sin().abs();
        }
        self.u[self.src.load] = sup.load.history(&self.work_load);
        let (used, ok) = self
            .dev
            .solve(&mut sup.dk, &self.u, &mut self.out, max_iter);
        if ok {
            sup.load.commit(&mut self.work_load, self.out[O_LOAD]);
            self.dk.copy_state_from(&sup.dk);
            self.load_st.clone_from(&self.work_load);
            self.finish_step(behind);
            self.stats.supers += 1;
        }
        self.done(v_in, used, ok)
    }

    #[inline]
    fn advance_mains(&mut self, samples: usize) {
        if self.mains_dw > 0.0 {
            self.mains_ph =
                (self.mains_ph + self.mains_dw * samples as f64).rem_euclid(std::f64::consts::TAU);
        }
    }

    #[inline]
    fn set_rail_input(&mut self) {
        if let Some(rail) = &self.rail {
            self.u[self.src.supply] = self.external_rail.unwrap_or(rail.supply.state.b_plus);
        }
    }

    #[inline]
    fn finish_step(&mut self, behind: usize) {
        if let Some(rail) = &mut self.rail {
            let power = self.out[O_PRIMARY_DROP] / rail.primary_ohm;
            let drop = self.out[O_DRIVER_FEED_DROP];
            let driver = match rail.feed_ohm {
                Some(r) => drop / r,
                None => {
                    self.dev.ccs.expect("current-source driver").current(drop).0
                        + drop * rail.ccs_conductance
                }
            };
            let draw = driver + power;
            if draw.is_finite() {
                rail.last_draw = draw;
            }
            self.advance_rail();
        } else {
            self.advance_mains(behind);
        }
    }

    #[inline]
    fn advance_rail(&mut self) {
        if self.external_rail.is_none()
            && let Some(rail) = &self.rail
        {
            self.advance_shared_supply(rail.last_draw + rail.silent_draw);
        }
    }

    pub(crate) fn supply_voltage(&self) -> Option<f64> {
        self.rail.map(|rail| rail.supply.state.b_plus)
    }

    pub(crate) fn idle_supply_draw(&self) -> f64 {
        self.vals.iq_driver + self.vals.iq_power
    }

    pub(crate) fn last_supply_draw(&self) -> f64 {
        self.rail
            .map_or_else(|| self.idle_supply_draw(), |rail| rail.last_draw)
    }

    /// Advance the shared CLC once from all simultaneous channel draws.
    pub(crate) fn advance_shared_supply(&mut self, total_draw: f64) {
        if let Some(rail) = &mut self.rail {
            tick_shared(
                &mut rail.supply,
                &mut self.mains_ph,
                self.mains_dw,
                self.vals.e_src,
                total_draw,
            );
        }
    }

    /// The shared chassis supply this lane owns.
    pub(super) fn chassis_rail(&self) -> Option<ChassisRail> {
        self.rail.map(|rail| ChassisRail {
            supply: rail.supply,
            mains_ph: self.mains_ph,
            mains_dw: self.mains_dw,
            peak: self.vals.e_src,
        })
    }

    pub(super) fn set_chassis_rail(&mut self, chassis: &ChassisRail) {
        if let Some(rail) = &mut self.rail {
            rail.supply = chassis.supply;
            self.mains_ph = chassis.mains_ph;
        }
    }

    /// Take the signal state of `other`, an amp of the same build, in the
    /// existing buffers: a stereo chassis lane handed between threads.
    pub(super) fn copy_signal_state(&mut self, other: &Self) {
        self.dk.inherit_lane(&other.dk);
        self.embedded_supply = other.embedded_supply;
        self.dev.flux = other.dev.flux;
        self.u.copy_from_slice(&other.u);
        self.load_st.clone_from(&other.load_st);
        self.mains_ph = other.mains_ph;
        self.rail = other.rail;
        self.external_rail = other.external_rail;
        self.out = other.out;
        self.y = other.y;
        self.v_prev = other.v_prev;
        self.stats = other.stats;
    }

    pub(super) fn skipped(&mut self) {
        if self.rail.is_some() {
            self.advance_rail();
        } else {
            if let Some(supply) = &mut self.embedded_supply {
                let peak = self.vals.e_src;
                let voltage = if self.mains_dw > 0.0 {
                    peak * self.mains_ph.sin().abs()
                } else {
                    peak
                };
                supply.advance_coupled(&mut self.dk, self.dev.rect_port, voltage, peak);
            }
            self.advance_mains(1);
        }
    }

    /// The supply's mains frequency, Hz, when it is fed rectified mains
    /// (its ripple is then at the output: [`super::Hum`]).
    pub fn mains_hz(&self, rate: f64) -> Option<f64> {
        (self.mains_dw > 0.0).then(|| self.mains_dw * rate / std::f64::consts::TAU)
    }

    /// One full step.
    #[inline]
    fn step_full(&mut self, v_in: f64, max_iter: usize) -> (usize, bool) {
        self.u[self.src.input] = self.input_dc + v_in;
        if self.rail.is_some() {
            self.set_rail_input();
        } else if self.mains_dw > 0.0 {
            self.u[self.src.supply] = self.vals.e_src * self.mains_ph.sin().abs();
        }
        self.u[self.src.load] = self.load.history(&self.load_st);
        let (iters, ok) = self
            .dev
            .solve(&mut self.dk, &self.u, &mut self.out, max_iter);
        if ok {
            self.load.commit(&mut self.load_st, self.out[O_LOAD]);
            self.finish_step(1);
        }
        (iters, ok)
    }

    /// One sample in sample units (0 dBFS = 1), the output in sample units,
    /// `lag` samples after the last accepted one (1: the next; more: the
    /// samples between were skipped, one step of `lag` samples, at most
    /// [`MAX_LAG`]; past that the circuit falls behind, its mains does not), at most `cap` Newton iterations an attempt and `limit`
    /// in all; on a sample that does not converge `None` is returned (the
    /// last output stays in [`Self::y`]), with the iterations used.
    /// Real-time safe.
    #[inline]
    pub fn tick(&mut self, x: f64, lag: usize, cap: usize, limit: usize) -> (Option<f64>, usize) {
        self.tick_with_rail(x, lag, cap, limit, None)
    }

    #[inline]
    pub(crate) fn tick_with_rail(
        &mut self,
        x: f64,
        lag: usize,
        cap: usize,
        limit: usize,
        external_rail: Option<f64>,
    ) -> (Option<f64>, usize) {
        self.external_rail = external_rail;
        let v = self.in_scale * x;
        let (used, ok) = if lag <= 1 {
            self.step_iters(v, cap, limit)
        } else {
            self.step_super(lag.min(MAX_LAG), lag, v, cap.min(limit))
        };
        if !ok && external_rail.is_none() {
            self.skipped();
        }
        self.external_rail = None;
        if ok {
            let y = self.out[O_LOAD] * self.out_scale;
            if y.is_finite() {
                self.y = y;
                return (Some(y), used);
            }
        }
        (None, used)
    }

    pub(super) fn inherit_shared_rail(&mut self, previous: &Self) {
        self.dk.inherit_state(&previous.dk);
        self.dev.flux = previous.dev.flux;
        self.load_st.clone_from(&previous.load_st);
        self.mains_ph = previous.mains_ph;
        self.y = previous.y;
        self.v_prev = previous.v_prev;
        self.out = previous.out;
        if let (Some(rail), Some(previous)) = (&mut self.rail, previous.rail) {
            rail.last_draw = previous.last_draw;
            rail.supply
                .set_state(previous.supply.state, self.vals.e_src);
        }
    }

    #[cfg(test)]
    pub(super) fn recovery_test_state(&self) -> (&LoadState, EmbeddedSupplyState) {
        assert!(self.dev.rectifier.is_some());
        let supply = EmbeddedSupplyState {
            mains_phase: self.mains_phase().to_bits(),
            companions: self
                .dk
                .rectified_supply_histories()
                .map(|(v, i)| (v.to_bits(), i.to_bits())),
            rectifier_voltage: self.dk.port_voltage(self.dev.rect_port).to_bits(),
        };
        (&self.load_st, supply)
    }

    pub(super) fn mains_phase(&self) -> f64 {
        self.mains_ph
    }

    pub fn snapshot(&self) -> Snapshot {
        Snapshot {
            dk: self.dk.state(),
            flux: self.dev.flux,
            load: self.load_st.clone(),
            mains_ph: self.mains_ph,
            y: self.y,
            v_prev: self.v_prev,
            rail: self.rail.map(|rail| rail.supply.state),
            last_supply_draw: self.last_supply_draw(),
        }
    }

    /// Back to a snapshot. Real-time safe (copies into the existing
    /// buffers).
    pub fn restore(&mut self, s: &Snapshot) {
        self.restore_state(s, false);
    }

    pub(in crate::harmonics::circuit) fn recover_signal(&mut self, s: &Snapshot) {
        self.restore_state(s, true);
    }

    fn restore_state(&mut self, s: &Snapshot, keep_supply: bool) {
        let rectifier = (keep_supply && self.dev.rectifier.is_some()).then_some(self.dev.rect_port);
        self.dk.set_signal_state(&s.dk, rectifier);
        self.dev.flux = s.flux;
        self.load_st.clone_from(&s.load);
        if !keep_supply {
            self.mains_ph = s.mains_ph;
        }
        self.y = s.y;
        self.v_prev = s.v_prev;
        if !keep_supply && let (Some(rail), Some(state)) = (&mut self.rail, s.rail) {
            rail.last_draw = s.last_supply_draw;
            rail.supply.state = state;
        }
    }

    /// Gains (volts of power grid, output volts) per volt at the driver
    /// grid at `f`, signed by the output's polarity.
    fn small_signal_gain(
        &mut self,
        rate: f64,
        f: f64,
        cancel: &AtomicBool,
    ) -> Result<(f64, f64), String> {
        let a = 0.01;
        let settle = (0.2 * rate) as usize;
        let n = (0.1 * rate) as usize;
        let w = std::f64::consts::TAU * f / rate;
        let (mut g, mut o) = ((0.0, 0.0), (0.0, 0.0));
        for s in 0..settle + n {
            if s.is_multiple_of(256) && cancel.load(Ordering::Relaxed) {
                return Err("Render cancelled.".into());
            }
            let ph = w * s as f64;
            if !self.step_raw(a * ph.sin(), 60) {
                return Err("the circuit did not converge on a small tone".into());
            }
            if s >= settle {
                let (si, co) = ph.sin_cos();
                g.0 += self.out[O_VGK] * si;
                g.1 += self.out[O_VGK] * co;
                o.0 += self.out[O_LOAD] * si;
                o.1 += self.out[O_LOAD] * co;
            }
        }
        let mag = |p: (f64, f64)| 2.0 * (p.0 * p.0 + p.1 * p.1).sqrt() / n as f64 / a;
        Ok((mag(g), mag(o) * o.0.signum()))
    }
}

#[cfg(test)]
mod tests;
