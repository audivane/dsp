//! The tube line stage and the OTL headphone amp ([`LineStageCircuit`]) as
//! a runtime circuit.
//!
//! A common-cathode voltage stage: a triode on a plate resistor from its
//! supply and a cathode resistor to ground, bypassed or not (unbypassed,
//! the cathode degenerates it: less gain, less distortion), the grid driven
//! through a stopper. Optional directly coupled cathode follower, the OTL
//! headphone amp's output stage: a low-mu triode whose grid sits on the
//! voltage stage's plate (so the plate sets its DC bias and supplies its
//! grid current on overload) and whose cathode resistor carries the bias
//! current, the cathode driving the load through the output coupling
//! capacitor. The load is a resistor (the next stage's input) or the
//! stage's selected load ([`crate::harmonics::output_stage::Load`], the headphones),
//! fitted as a one-port ([`LoadFit`]).
//!
//! Supply: regulated (an ideal rail), or a vacuum or silicon rectifier into
//! a capacitor-input (CLC) or choke-input (LC) filter fed averaged DC or
//! full-wave rectified mains (`|sin|` of the mains, one rectifier port).
//! With a follower the main supply is its plate's; the voltage stage's rail
//! is a decoupled, regulated one below it, as the reference circuit's.
//!
//! **Scaling.** As the SE triode: the input is scaled so the follower grid
//! (without a follower, the output) swings `drive_v` peak for a 0 dBFS
//! 1 kHz sine, the output so the small-signal gain at 1 kHz is 1.
//!
//! The defaults ([`audivane_protocol::circuit::LINE_STAGE_REFERENCE`],
//! [`audivane_protocol::circuit::OTL_REFERENCE`]) are the reference
//! circuits of `examples/harm_circuit_pp_triode_otl/line.rs`: the
//! medium-mu line stage (250 V, 22 k plate, 1.47 k cathode, 2.2 uF into
//! 100 k) and the OTL (100 k plate, bypassed 1.59 k cathode, mu-2 follower
//! at 135 V and -45 V, 1000 uF into the headphones).

use crate::harmonics::circuit::devices::{Koren, MAXOFF, Nonlinear, Rectifier, koren};
use crate::harmonics::circuit::load::{LoadFit, LoadState};
use crate::harmonics::circuit::solver::dk::{
    Dk, DkState, Elem, Integrator, MAXK, Netlist, StepCtx,
};
use crate::harmonics::circuit::solver::newton;
// The solve counters are the solver's, not the circuit's: the SE triode's
// struct serves every circuit.
use crate::harmonics::circuit::se_triode::Stats;
use crate::harmonics::output_stage::Load;
use audivane_protocol::circuit::{LineLoad, LineStageCircuit, SupplyFilter, SupplyKind};

/// Port indices (the follower's ports only exist with a follower).
const P_G: usize = 0;
const P_P: usize = 1;
const P_FG: usize = 2;
const P_FP: usize = 3;

/// Output rows.
const O_TAP: usize = 0;
const O_GRID: usize = 1;
#[cfg_attr(not(test), allow(dead_code, reason = "a diagnostic readout row"))]
const O_CATHODE: usize = 2;
const O_BPLUS: usize = 3;
const O_DRAW: usize = 4;
const O_COUNT: usize = 5;

/// Iterations left below which a sample gets no substep retry (a spent
/// budget).
pub const MIN_SUB_ITER: usize = 8;
/// Most samples one step may span after a spent budget skipped some.
pub const MAX_LAG: usize = 4;
/// The input multiple above full scale the peak bound is probed at: the
/// source limit's asymptote (20 reaches 7.997 of its 8 V, 0.003 dB short),
/// because 0 dBFS at the output is far below this stage's clipping.
pub const PROBE_TOP: f64 = 20.0;
/// Newton iterations per attempt: the full step and each substep. Measured
/// on the reference circuits: music needs 2.0 to 2.4 a sample, a full-scale
/// 19 kHz tone driven to +18 dBFS 3.2 (line) and 3.7 (OTL), the hostile
/// input 11 with substeps; 24 covers them and leaves the substep retry a
/// budget.
pub const ITER: usize = 24;
/// Grid stopper, ohm (both stages).
const STOPPER: f64 = 1e3;
/// The voltage stage's rail's decoupling capacitor when a follower makes
/// its rail separate, F.
const RAIL_CAP: f64 = 10e-6;
/// Bleeder across the filter capacitor, ohm.
const BLEEDER: f64 = 220e3;

/// The follower's tube: a low-mu (about 2) regulator triode, the reference
/// OTL's, its current law the archetypes' (Koren, grid current as
/// [`crate::harmonics::circuit::devices`]).
const FOLLOWER: Koren = Koren {
    mu: 2.0,
    ex: 1.4,
    kg1: 1400.0,
    kp: 14.0,
    kvb: 300.0,
    gg: 6e-4,
    vg0: 0.5,
};

/// The circuit's devices: the two tubes' models and the rectifier.
#[derive(Clone, Debug)]
pub struct Devices {
    stage: Koren,
    follower: Option<Koren>,
    rectifier: Option<Rectifier>,
    rect_port: usize,
    offs: [(usize, usize); 2],
    noff: usize,
    grid_current: bool,
}

impl Devices {
    #[inline]
    fn evaluate_ports<const SLOPES: bool>(
        &self,
        v: &[f64],
        i: &mut [f64],
        jd: &mut [f64; MAXK],
        jo: &mut [f64; MAXOFF],
    ) {
        let tubes = [
            (Some(&self.stage), P_G, P_P),
            (self.follower.as_ref(), P_FG, P_FP),
        ];
        for (index, (tube, grid, plate)) in tubes.into_iter().enumerate() {
            let Some(tube) = tube else { continue };
            let (ig, dg) = if self.grid_current {
                tube.ig(v[grid])
            } else {
                (0.0, 0.0)
            };
            let (ip, dvg, dvp) = tube.ip(v[grid], v[plate]);
            i[grid] = ig;
            i[plate] = ip;
            if SLOPES {
                jd[grid] = dg;
                jd[plate] = dvp;
                jo[index] = dvg;
            }
        }
        if let Some(r) = self.rectifier {
            let p = self.rect_port;
            let (current, slope) = r.current(v[p]);
            i[p] = current;
            if SLOPES {
                jd[p] = slope;
            }
        }
    }
}

impl Nonlinear for Devices {
    const CURRENT_ONLY: bool = true;

    fn offdiag(&self) -> &[(usize, usize)] {
        &self.offs[..self.noff]
    }

    #[inline]
    fn eval(
        &self,
        _: StepCtx,
        v: &[f64],
        i: &mut [f64],
        jd: &mut [f64; MAXK],
        jo: &mut [f64; MAXOFF],
    ) {
        self.evaluate_ports::<true>(v, i, jd, jo);
    }

    #[inline]
    fn eval_currents(&self, _: StepCtx, v: &[f64], i: &mut [f64]) {
        self.evaluate_ports::<false>(v, i, &mut [0.0; MAXK], &mut [0.0; MAXOFF]);
    }

    fn commit(&mut self, _: StepCtx, _: &[f64], _: &[f64]) {}
}

/// The operating point and derived element values.
#[derive(Clone, Copy, Debug)]
#[allow(dead_code, reason = "readouts and tests: the settled operating point")]
pub struct Values {
    /// The voltage stage's plate current, A.
    pub iq_stage: f64,
    /// Its cathode's voltage above ground, V.
    pub vk_stage: f64,
    /// Its plate voltage, plate to cathode, V.
    pub vp_stage: f64,
    /// The follower's plate current, A (0: no follower).
    pub iq_follower: f64,
    /// Its cathode's voltage above ground, V (0: no follower).
    pub vk_follower: f64,
    /// Its cathode resistor, ohm (0: no follower).
    pub rk_follower: f64,
    /// The main B+ (the follower's plate, else the voltage stage's rail),
    /// V.
    pub bplus: f64,
    /// Supply source: DC, or the mains peak.
    pub e_src: f64,
}

/// The source indices in `u`.
#[derive(Clone, Copy, Debug)]
struct Sources {
    input: usize,
    supply: usize,
    /// The voltage stage's separate rail (with a follower).
    rail: Option<usize>,
    load: usize,
}

/// The netlist's nodes and sources the amp drives.
struct Layout {
    src: Sources,
    /// The rectifier's port, when the supply has one.
    rect_port: Option<usize>,
}

#[derive(Clone, Copy, Debug)]
struct ChassisRail {
    filter: super::se_rectified_supply::Rail,
    idle: f64,
    last: f64,
    silent: f64,
}

/// A runnable stage: the solver, its devices and sources, the load and the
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
    /// Input volts per unit sample.
    in_scale: f64,
    /// Output units per load volt.
    out_scale: f64,
    /// Mains: phase increment per sample (rad; 0: averaged DC) and phase.
    mains_dw: f64,
    mains_ph: f64,
    chassis: Option<ChassisRail>,
    out: [f64; O_COUNT],
    /// The last accepted output (held over a sample that does not
    /// converge).
    pub y: f64,
    /// How long a readout tone settles, s: three of the slowest network's
    /// time constants, 0.3 to 1.5.
    pub settle_s: f64,
    /// The bounded retry: solvers at h/2 and h/4 with the load at their
    /// steps.
    subs: [Sub; 2],
    /// Solvers at 2h, 3h and 4h: one step over the samples a spent budget
    /// skipped.
    supers: [Sub; MAX_LAG - 1],
    /// Scratch load state for a substep attempt.
    work_load: LoadState,
    /// The last accepted input (volts at the grid): substeps interpolate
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

/// A full snapshot of an amp's state (for the reset to rest).
#[derive(Clone, Debug)]
pub struct Snapshot {
    dk: DkState,
    load: LoadState,
    mains_ph: f64,
    chassis: Option<ChassisRail>,
    y: f64,
    v_prev: f64,
}

impl Values {
    fn new(c: &LineStageCircuit) -> Result<Self, String> {
        let stage = koren(c.tube);
        // The plate node's voltage where the tube's current meets the plate
        // resistor's, the cathode following it (bisection).
        let supply = c.bplus_v;
        let (mut lo, mut hi) = (0.0, supply);
        for _ in 0..80 {
            let v = 0.5 * (lo + hi);
            let i = (supply - v) / c.plate_ohm;
            // The tube's current rises with the plate's node voltage (more
            // plate volts, less cathode bias) while the resistor's falls.
            if stage.ip(-i * c.cathode_ohm, v - i * c.cathode_ohm).0 > i {
                hi = v;
            } else {
                lo = v;
            }
        }
        let v = 0.5 * (lo + hi);
        let iq_stage = (supply - v) / c.plate_ohm;
        let vk_stage = iq_stage * c.cathode_ohm;
        let vp_stage = v - vk_stage;
        if !iq_stage.is_finite() || iq_stage <= 2e-5 || vp_stage <= 1.0 {
            return Err(format!(
                "model: no operating point with {} ohm on the plate and {} ohm on the cathode \
                 ({:.3} mA, {:.1} V plate to cathode)",
                c.plate_ohm,
                c.cathode_ohm,
                iq_stage * 1e3,
                vp_stage
            ));
        }
        let (iq_follower, vk_follower, rk_follower, bplus) = match c.follower {
            Some(f) => {
                let (iq, vk) = if let Some(ohm) = f.cathode_ohm {
                    let (mut low, mut high) = (0.0, 1.0);
                    // The directly coupled driver's plate is the follower
                    // grid's DC voltage. Raising the cathode lowers current.
                    for _ in 0..52 {
                        let i = 0.5 * (low + high);
                        if FOLLOWER.ip(v - i * ohm, f.plate_v).0 > i {
                            low = i;
                        } else {
                            high = i;
                        }
                    }
                    let i = 0.5 * (low + high);
                    (i, i * ohm)
                } else {
                    (FOLLOWER.ip(f.bias_v, f.plate_v).0, v - f.bias_v)
                };
                if !iq.is_finite() || iq <= 1e-3 {
                    return Err(format!(
                        "model.follower: the tube is cut off at {} V bias and {} V plate \
                         ({:.1} mA)",
                        f.bias_v,
                        f.plate_v,
                        iq * 1e3
                    ));
                }
                if !vk.is_finite() || vk <= 1.0 {
                    return Err(
                        "model.follower.bias_v leaves the cathode at or below ground".into(),
                    );
                }
                (iq, vk, vk / iq, vk + f.plate_v)
            }
            None => (0.0, 0.0, 0.0, supply),
        };
        let i_tot = iq_stage + iq_follower;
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
                    // Choke input averages the rectified sine: 2/pi of its
                    // peak.
                    (Some(_), SupplyFilter::ChokeInput) => dc * std::f64::consts::FRAC_PI_2,
                    _ => dc,
                }
            }
        };
        Ok(Self {
            iq_stage,
            vk_stage,
            vp_stage,
            iq_follower,
            vk_follower,
            rk_follower,
            bplus,
            e_src,
        })
    }
}

/// The netlist of `c` with its values; the load as `g0` plus a current
/// source.
fn netlist(
    c: &LineStageCircuit,
    v: &Values,
    load_g0: f64,
    separate_rail: bool,
) -> (Netlist, Layout) {
    let mut n = Netlist::default();
    // The signal source first, so its index is fixed.
    let inode = n.node();
    let input = n.vsrc(inode, 0);
    let bp = n.node();
    let s = &c.supply;
    let (supply, rect) = match s.kind {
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
                n.c(n1, 0, 10e-9);
            }
            n.l(n1, n1b, s.choke_h);
            n.r(n1b, bp, s.choke_ohm.max(0.1));
            n.c(bp, 0, s.filter_uf * 1e-6);
            n.r(bp, 0, BLEEDER);
            (u, Some((s2, n1)))
        }
    };
    // The voltage stage's rail: the main B+ without a follower, else its
    // own decoupled rail below it.
    let rail = c.follower.map(|_| {
        let dr = n.node();
        let u = n.vsrc(dr, 0);
        n.c(dr, 0, RAIL_CAP);
        (dr, u)
    });
    let dr = rail.map_or(bp, |(dr, _)| dr);
    let g = n.node();
    n.r(inode, g, STOPPER);
    let p = n.node();
    n.r(dr, p, c.plate_ohm);
    let k = n.node();
    n.r(k, 0, c.cathode_ohm);
    if let Some(uf) = c.bypass_uf {
        n.c(k, 0, uf * 1e-6);
    }
    // The follower: its grid on the plate through a stopper, its plate on
    // the main B+, its cathode resistor carrying the bias current.
    let follower = c.follower.map(|_| {
        let fg = n.node();
        n.r(p, fg, STOPPER);
        let fk = n.node();
        n.r(fk, 0, v.rk_follower);
        (fg, fk)
    });
    let out_node = follower.map_or(p, |(_, fk)| fk);
    let tap = n.node();
    n.c(out_node, tap, c.coupling_uf * 1e-6);
    n.r(tap, 0, 1.0 / load_g0);
    let load_local = n.isrc(tap, 0);
    // Ports (order fixed by P_*).
    n.port(g, k);
    n.port(p, k);
    if let Some((fg, fk)) = follower {
        n.port(fg, fk);
        n.port(bp, fk);
    }
    let rect_port = rect.map(|(a, b)| n.port(a, b));
    // Outputs (order fixed by O_*).
    n.output(tap, 0);
    n.output(follower.map_or(g, |(fg, _)| fg), 0);
    n.output(follower.map_or(k, |(_, fk)| fk), 0);
    n.output(bp, 0);
    if separate_rail {
        n.supplied_current(supply);
    }
    let layout = Layout {
        src: Sources {
            input,
            supply,
            rail: rail.map(|(_, u)| u),
            load: n.vsrc.len() + load_local,
        },
        rect_port,
    };
    (n, layout)
}

/// Three of the slowest time constants of `c`'s networks, s (0.3 to 1.5).
/// `load_r`: the load's resistance at rest, ohm.
fn settle_time(c: &LineStageCircuit, v: &Values, load_r: f64) -> f64 {
    let mut tau = 0.0f64;
    if let Some(uf) = c.bypass_uf {
        // The cathode sees its resistor in parallel with the tube's
        // cathode resistance (Ra + ra) / (mu + 1).
        let (_, gm, go) = koren(c.tube).ip(-v.vk_stage, v.vp_stage);
        let ra = 1.0 / go.max(1e-12);
        let cathode = (c.plate_ohm + ra) / (gm / go.max(1e-12) + 1.0);
        let rac = cathode * c.cathode_ohm / (cathode + c.cathode_ohm);
        tau = tau.max(uf * 1e-6 * rac);
    }
    tau = tau.max(
        c.coupling_uf
            * 1e-6
            * match c.follower {
                // The capacitor sees the load and the cathode resistor to ground.
                Some(_) => {
                    let rk = v.rk_follower.max(1.0);
                    load_r * rk / (load_r + rk)
                }
                None => load_r + c.plate_ohm,
            },
    );
    if c.supply.kind != SupplyKind::Regulated {
        // The LC filter's ring decays with 2 L / R.
        tau =
            tau.max(2.0 * c.supply.choke_h / (c.supply.choke_ohm + c.supply.winding_ohm).max(1.0));
    }
    (3.0 * tau).clamp(0.3, 1.5)
}

impl Amp {
    pub(in crate::harmonics::circuit) fn require_full_residual(&mut self, required: bool) {
        self.dk.require_full_residual(required);
    }

    /// Native full-scale input and terminal voltage references.
    pub(super) fn jack_calibration(&self) -> (f64, f64) {
        (self.in_scale, self.out_scale.recip())
    }

    /// The exact same netlist and clock remain in operation after a chain edit.
    pub(super) fn inherit_state(&mut self, previous: &Self) {
        self.dk.inherit_state(&previous.dk);
        self.load_st.clone_from(&previous.load_st);
        self.mains_ph = previous.mains_ph;
        self.chassis = previous.chassis;
        self.out = previous.out;
        self.y = previous.y;
        self.v_prev = previous.v_prev;
    }

    /// The numerical source guard sits beyond the input voltage needed
    /// to drive the first grid into conduction. Changing the digital
    /// calibration alone must not bring that guard into the audio swing.
    pub(super) fn source_scale(&self) -> f64 {
        (self.vals.vk_stage / self.in_scale.abs()).max(1.0)
    }

    /// Build at `rate`, settle to the operating point and calibrate (module
    /// docs, "Scaling"). Off the audio thread (a few tenths of a second).
    pub fn new(c: &LineStageCircuit, load: &Load, rate: f64) -> Result<Self, String> {
        Self::new_for_chassis(c, load, rate, 1)
    }

    pub(super) fn new_for_chassis(
        c: &LineStageCircuit,
        load: &Load,
        rate: f64,
        chassis_channels: usize,
    ) -> Result<Self, String> {
        let mut vals = Values::new(c)?;
        let separate = chassis_channels > 1 && c.supply.kind != SupplyKind::Regulated;
        let chassis = separate.then(|| {
            // With a cathode follower the voltage stage has its own rail.
            let idle = if c.follower.is_some() {
                vals.iq_follower
            } else {
                vals.iq_stage
            };
            let total_idle = idle * chassis_channels as f64;
            let s = c.supply;
            let draw = total_idle + vals.bplus / BLEEDER;
            let rectifier = if s.kind == SupplyKind::TubeRectifier {
                Rectifier::Tube
            } else {
                Rectifier::Silicon
            };
            vals.e_src = vals.bplus + draw * (s.winding_ohm + s.choke_ohm) + rectifier.drop(draw);
            if s.mains_hz.is_some() && s.filter == SupplyFilter::ChokeInput {
                vals.e_src *= std::f64::consts::FRAC_PI_2;
            }
            ChassisRail {
                filter: super::se_rectified_supply::Rail::new(s, rate, vals.bplus, total_idle),
                idle,
                last: idle,
                silent: total_idle - idle,
            }
        });
        let h = 1.0 / rate;
        let fit = match c.load {
            LineLoad::Resistor { ohm } => LoadFit::resistor(ohm),
            LineLoad::OutputStage => LoadFit::new(load, 1.0, h)?,
        };
        let (net, layout) = netlist(c, &vals, fit.g0, separate);
        let stage = koren(c.tube);
        let follower = c.follower.map(|_| FOLLOWER);
        let rectifier = layout.rect_port.map(|_| {
            if c.supply.kind == SupplyKind::TubeRectifier {
                Rectifier::Tube
            } else {
                Rectifier::Silicon
            }
        });
        let mut dev = Devices {
            stage,
            follower,
            rectifier,
            rect_port: layout.rect_port.unwrap_or(0),
            offs: [(P_P, P_G), (P_FP, P_FG)],
            noff: if follower.is_some() { 2 } else { 1 },
            grid_current: c.grid_current,
        };
        let src = layout.src;
        let mut u = vec![0.0; net.sources()];
        let set_dc = |u: &mut [f64], r: f64, e: f64| {
            u[src.input] = 0.0;
            u[src.supply] = e * r;
            if let Some(rail) = src.rail {
                u[rail] = c.bplus_v * r;
            }
            u[src.load] = 0.0;
        };
        let mut out = [0.0; O_COUNT];
        // DC settle with backward Euler (damps every mode), sources ramped
        // over 1 s: 20 s of circuit time at 5 ms steps covers the bypass
        // and coupling networks, then 0.5 s fine.
        let dc_e = if separate {
            vals.bplus
        } else {
            match (c.supply.mains_hz, c.supply.filter) {
                (Some(_), SupplyFilter::ChokeInput) => vals.e_src / std::f64::consts::FRAC_PI_2,
                _ => vals.e_src,
            }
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
                let r = if ramp_s > 0.0 {
                    (s as f64 / ramp as f64).min(1.0)
                } else {
                    1.0
                };
                set_dc(&mut u, r, dc_e);
                if !dc.solve(&u, &mut dev, &mut out, 60).1 {
                    return Err("the circuit has no DC operating point (settle failed)".into());
                }
            }
            state = Some(dc.state());
        }
        let mut dk = Dk::new(&net, h, Integrator::Trapezoidal)?;
        dk.set_state(state.as_ref().expect("settled"));
        let solver = |step: f64| -> Result<Sub, String> {
            let load = fit.at_step(step)?;
            let (net, _) = netlist(c, &vals, load.g0, separate);
            Ok(Sub {
                dk: Dk::new(&net, step, Integrator::Trapezoidal)?,
                load,
            })
        };
        let subs = [solver(h / 2.0)?, solver(h / 4.0)?];
        let supers = [solver(2.0 * h)?, solver(3.0 * h)?, solver(4.0 * h)?];
        set_dc(&mut u, 1.0, if separate { vals.bplus } else { vals.e_src });
        let settle_s = settle_time(c, &vals, 1.0 / fit.g0);
        let mains_dw = c
            .supply
            .mains_hz
            .filter(|_| separate || rectifier.is_some())
            .map_or(0.0, |f| std::f64::consts::TAU * f * h);
        let fit_state = fit.state();
        let embedded_supply = rectifier.is_some().then(|| {
            let idle = if c.follower.is_some() {
                vals.iq_follower
            } else {
                vals.iq_stage
            };
            super::se_rectified_supply::Rail::new(c.supply, rate, vals.bplus, idle)
        });
        let mut amp = Amp {
            dk,
            dev,
            u,
            src,
            load_st: fit.state(),
            load: fit,
            vals,
            in_scale: 1.0,
            out_scale: 1.0,
            mains_dw,
            mains_ph: 0.0,
            chassis,
            embedded_supply,
            out,
            y: 0.0,
            settle_s,
            subs,
            supers,
            work_load: fit_state,
            v_prev: 0.0,
            stats: Stats::default(),
        };
        // With a rectifier, trim the source until B+ sits at its target on
        // average (its drops and waveform are not exact in closed form).
        if separate || rectifier.is_some() {
            for _ in 0..6 {
                let b = amp.settle(rate, 0.5)?;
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
        amp.settle(
            rate,
            if separate || rectifier.is_some() {
                (2.0 * settle_s).max(0.6)
            } else {
                0.3
            },
        )?;
        // Calibrate: a small 1 kHz tone, gains at the level row and the
        // output.
        let rest = amp.snapshot();
        let (g_level, g_out) = amp.small_signal_gain(rate, 1000.0)?;
        amp.restore(&rest);
        amp.in_scale = c.drive_v / g_level;
        amp.out_scale = 1.0 / (g_out * amp.in_scale);
        if !(amp.in_scale.is_finite()
            && amp.out_scale.is_finite()
            && amp.in_scale != 0.0
            && amp.out_scale != 0.0)
        {
            return Err("the circuit passes no signal".into());
        }
        Ok(amp)
    }

    /// One sample at the raw input (volts at the voltage stage's grid), at
    /// most `max_iter` Newton iterations; false: not converged (nothing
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
        let mut used = 0;
        for i in 1..=m {
            let t = i as f64 / m as f64;
            self.u[self.src.input] = self.v_prev + (v_in - self.v_prev) * t;
            if self.chassis.is_none() && self.mains_dw > 0.0 {
                // The sample's own phase at its end (as a full step).
                let ph = self.mains_ph + self.mains_dw * (t - 1.0);
                self.u[self.src.supply] = self.vals.e_src * ph.sin().abs();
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
                return (used, false);
            }
            sub.load.commit(&mut self.work_load, self.out[O_TAP]);
        }
        self.dk.copy_state_from(&sub.dk);
        self.load_st.clone_from(&self.work_load);
        if self.chassis.is_none() {
            self.advance_mains(1);
        }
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
        let sup = &mut self.supers[lag - 2];
        sup.dk.copy_state_from(&self.dk);
        self.work_load.clone_from(&self.load_st);
        self.u[self.src.input] = v_in;
        if self.chassis.is_none() && self.mains_dw > 0.0 {
            let ph = self.mains_ph + self.mains_dw * (behind - 1) as f64;
            self.u[self.src.supply] = self.vals.e_src * ph.sin().abs();
        }
        self.u[self.src.load] = sup.load.history(&self.work_load);
        let (used, ok) = sup
            .dk
            .solve(&self.u, &mut self.dev, &mut self.out, max_iter);
        if ok {
            sup.load.commit(&mut self.work_load, self.out[O_TAP]);
            self.dk.copy_state_from(&sup.dk);
            self.load_st.clone_from(&self.work_load);
            if self.chassis.is_none() {
                self.advance_mains(behind);
            }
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

    /// The supply's mains frequency, Hz, when it is fed rectified mains
    /// (its ripple is then at the output: [`super::Hum`]).
    pub fn mains_hz(&self, rate: f64) -> Option<f64> {
        (self.mains_dw > 0.0).then(|| self.mains_dw * rate / std::f64::consts::TAU)
    }

    /// One full step.
    #[inline]
    fn step_full(&mut self, v_in: f64, max_iter: usize) -> (usize, bool) {
        self.u[self.src.input] = v_in;
        if self.chassis.is_none() && self.mains_dw > 0.0 {
            self.u[self.src.supply] = self.vals.e_src * self.mains_ph.sin().abs();
        }
        self.u[self.src.load] = self.load.history(&self.load_st);
        let (iters, ok) = self
            .dk
            .solve(&self.u, &mut self.dev, &mut self.out, max_iter);
        if ok {
            self.load.commit(&mut self.load_st, self.out[O_TAP]);
            if self.chassis.is_none() {
                self.advance_mains(1);
            }
        }
        (iters, ok)
    }

    /// One sample in sample units (0 dBFS = 1), the output in sample units,
    /// `lag` samples after the last accepted one (1: the next; more: the
    /// samples between were skipped, one step of `lag` samples, at most
    /// [`MAX_LAG`]; past that the circuit falls behind, its mains does
    /// not), at most `cap` Newton iterations an attempt and `limit` in all;
    /// on a sample that does not converge `None` is returned (the last
    /// output stays in [`Self::y`]), with the iterations used. Real-time
    /// safe.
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
        rail: Option<f64>,
    ) -> (Option<f64>, usize) {
        let (used, ok) = self.solve_with_supply(self.in_scale * x, lag, cap, limit, rail);
        if ok {
            let y = self.out[O_TAP] * self.out_scale;
            if y.is_finite() {
                self.y = y;
                return (Some(y), used);
            }
        }
        (None, used)
    }

    fn solve_with_supply(
        &mut self,
        volts: f64,
        lag: usize,
        cap: usize,
        limit: usize,
        external: Option<f64>,
    ) -> (usize, bool) {
        if let Some(rail) = external.or_else(|| self.supply_voltage()) {
            self.u[self.src.supply] = rail;
        }
        let (used, ok) = if lag <= 1 {
            self.step_iters(volts, cap, limit)
        } else {
            self.step_super(lag.min(MAX_LAG), lag, volts, cap.min(limit))
        };
        if let Some(chassis) = &mut self.chassis {
            if ok && self.out[O_DRAW].is_finite() {
                chassis.last = self.out[O_DRAW];
            }
            if external.is_none() {
                let draw = chassis.last + chassis.silent;
                self.advance_shared_supply(draw);
            }
        } else if !ok && external.is_none() && lag <= 1 {
            self.skipped();
        }
        (used, ok)
    }

    pub(super) fn supply_voltage(&self) -> Option<f64> {
        self.chassis
            .as_ref()
            .map(|chassis| chassis.filter.state.b_plus)
    }

    pub(super) fn supply_draw(&self) -> (f64, f64) {
        self.chassis
            .as_ref()
            .map_or((0.0, 0.0), |chassis| (chassis.last, chassis.idle))
    }

    pub(super) fn advance_shared_supply(&mut self, draw: f64) {
        if let Some(chassis) = &mut self.chassis {
            let peak = self.vals.e_src;
            let voltage = if self.mains_dw > 0.0 {
                peak * self.mains_ph.sin().abs()
            } else {
                peak
            };
            chassis.filter.tick(voltage, peak, Some(draw));
            self.advance_mains(1);
        }
    }

    pub(super) fn skipped(&mut self) {
        if let Some(chassis) = self.chassis {
            self.advance_shared_supply(chassis.last + chassis.silent);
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

    pub fn snapshot(&self) -> Snapshot {
        Snapshot {
            dk: self.dk.state(),
            load: self.load_st.clone(),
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

    pub(in crate::harmonics::circuit) fn recover_signal(&mut self, s: &Snapshot) {
        self.restore_state(s, true);
    }

    fn restore_state(&mut self, s: &Snapshot, keep_supply: bool) {
        let rectifier = (keep_supply && self.dev.rectifier.is_some()).then_some(self.dev.rect_port);
        self.dk.set_signal_state(&s.dk, rectifier);
        self.load_st.clone_from(&s.load);
        if !keep_supply {
            self.mains_ph = s.mains_ph;
            self.chassis = s.chassis;
        }
        self.y = s.y;
        self.v_prev = s.v_prev;
    }

    /// The stage at rest for `seconds`, its mean B+ over the last 0.1 s.
    fn settle(&mut self, rate: f64, seconds: f64) -> Result<f64, String> {
        let n = (seconds * rate) as usize;
        let tail = (0.1 * rate).min(n as f64) as usize;
        let mut acc = 0.0;
        for i in 0..n {
            if !self.step_raw(0.0, 60) {
                return Err("the circuit did not settle".into());
            }
            if i >= n - tail {
                acc += self.out[O_BPLUS];
            }
        }
        Ok(acc / tail.max(1) as f64)
    }

    /// Gains (volts at the level row, output volts) per volt at the grid at
    /// `f`, signed by the output's polarity.
    fn small_signal_gain(&mut self, rate: f64, f: f64) -> Result<(f64, f64), String> {
        let a = 0.01;
        let settle = (0.2 * rate) as usize;
        let n = (0.1 * rate) as usize;
        let w = std::f64::consts::TAU * f / rate;
        let row = if self.dev.follower.is_some() {
            O_GRID
        } else {
            O_TAP
        };
        let (mut g, mut o) = ((0.0, 0.0), (0.0, 0.0));
        for s in 0..settle + n {
            let ph = w * s as f64;
            if !self.step_raw(a * ph.sin(), 60) {
                return Err("the circuit did not converge on a small tone".into());
            }
            if s >= settle {
                let (si, co) = ph.sin_cos();
                g.0 += self.out[row] * si;
                g.1 += self.out[row] * co;
                o.0 += self.out[O_TAP] * si;
                o.1 += self.out[O_TAP] * co;
            }
        }
        let mag = |p: (f64, f64)| 2.0 * (p.0 * p.0 + p.1 * p.1).sqrt() / n as f64 / a;
        Ok((mag(g), mag(o) * o.0.signum()))
    }
}

pub(super) struct ConnectedParts {
    pub net: Netlist,
    pub dev: Devices,
    pub u: Vec<f64>,
    pub in_scale: f64,
    pub source_scale: f64,
}

/// Keep the line stage's source calibration into its nominal resistor,
/// then expose the coupling capacitor's jack for the physical input load.
pub(super) fn connected_parts(
    c: &LineStageCircuit,
    load: &Load,
    rate: f64,
) -> Result<ConnectedParts, String> {
    let a = Amp::new(c, load, rate)?;
    let source_scale = a.source_scale();
    let (mut net, layout) = netlist(c, &a.vals, a.load.g0, false);
    let jack = net.outputs[O_TAP].0;
    net.outputs.truncate(1);
    net.elems
        .retain(|elem| !matches!(*elem, Elem::R(a, 0, _) if a == jack));
    let mut u = a.u;
    net.isrc.remove(layout.src.load - net.vsrc.len());
    u.remove(layout.src.load);
    u[layout.src.input] = 0.0;
    Ok(ConnectedParts {
        net,
        dev: a.dev,
        u,
        in_scale: a.in_scale,
        source_scale,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use audivane_protocol::LoadRef;
    use audivane_protocol::circuit::{LINE_STAGE_REFERENCE, OTL_REFERENCE};

    fn load(id: &str) -> Load {
        Load::from_ref(&LoadRef::Archetype { id: id.into() }).unwrap()
    }

    /// A gain tube swap brings the tube's plate and cathode resistors: an
    /// operating point for every tube, with and without the follower.
    #[test]
    fn a_tube_swap_holds_an_operating_point() {
        use audivane_protocol::circuit::TriodeType;
        for c in [LINE_STAGE_REFERENCE, OTL_REFERENCE] {
            for tube in [
                TriodeType::HighMu,
                TriodeType::MediumMu,
                TriodeType::LowMuPower,
            ] {
                let swapped = c.with_tube(tube);
                assert!(swapped.validate().is_ok(), "{tube:?}");
                let point = Values::new(&swapped);
                assert!(point.is_ok(), "{tube:?}: {:?}", point.err());
            }
        }
    }

    /// The operating points settle where the values say.
    #[test]
    fn operating_points_settle_where_the_values_say() {
        for (c, l) in [
            (LINE_STAGE_REFERENCE, "ported_2way_8"),
            (OTL_REFERENCE, "headphone_dynamic_300"),
        ] {
            let a = Amp::new(&c, &load(l), 192_000.0).unwrap();
            println!(
                "iq {:.3} mA, Vk {:.2} V, Vp {:.1} V, follower {:.1} mA at {:.1} V, B+ {:.1} V",
                a.vals.iq_stage * 1e3,
                a.vals.vk_stage,
                a.vals.vp_stage,
                a.vals.iq_follower * 1e3,
                a.vals.vk_follower,
                a.vals.bplus
            );
            // The DC operating point from the netlist at rest matches.
            assert!((a.out[O_CATHODE] - a.vals.vk_follower.max(a.vals.vk_stage)).abs() < 1.0);
            assert!((a.out[O_BPLUS] - a.vals.bplus).abs() < 1.0);
        }
    }
}
