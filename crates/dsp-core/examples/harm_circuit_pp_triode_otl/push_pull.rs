//! Class A and AB1 push-pull power triodes with an ungapped transformer,
//! the whole amp in one nodal solve.
//!
//! Front end (default): a high-mu common-cathode input stage with an
//! unbypassed cathode resistor (where global feedback enters), direct
//! coupled to a long-tailed-pair phase splitter and driver (resistor tail
//! or a current source), as in the classic direct-coupled LTP amps; its
//! second grid is held at the first grid's DC through 1 Mohm and AC
//! grounded by a capacitor. Option: an ideal split into two independent
//! common-cathode drivers (as an interstage transformer would feed them).
//! Drive: RC coupling into the power grid leaks (default) or cathode
//! followers DC coupled to the power grids (their cathode resistors return
//! to a negative rail, so the power grids can be driven positive).
//! Each power grid has a stopper and its Miller capacitance; the driver
//! and input plates carry their wiring and Miller loads, which set the
//! loop's high poles.
//!
//! The output transformer is a centre-tapped primary and a secondary
//! wound on one core: ideal 1:1 couplings from a core winding (per-half
//! turns) to each half and an ideal step-down to the secondary, with the
//! saturating magnetising inductance and core loss on the core winding,
//! copper resistance in each winding, and leakage and winding capacitance
//! on the secondary. The core sees the difference of the plate currents,
//! the supply their sum. The supply reservoir (averaged rectifier) is in
//! the solve. Driver rails are ideal (decoupled and regulated).

use super::circuit::{Circuit, CoreGeometry, Devices, Tube, gain, gain_at, input, output};
use super::line::HIGH_MU;
use super::loads;
use super::solver::Netlist;
use super::triode_law::{Koren, LINE_TRIODE, POWER_TRIODE};
use audivane_protocol::output_stage::output_stage_preset;
use std::f64::consts::TAU;

const PLATE_V: f64 = 350.0;
const NOMINAL_GRID_V: f64 = -70.0;
/// Power-grid swing at 0 dBFS (small signal): 6.55 W into 8 ohm in class
/// A, the system's level, on this transformer's 5.9 kohm primary.
const GRID_PEAK: f64 = 49.1;
const R_NOM: f64 = 8.0;
/// Copper per primary half and on the secondary (a large 5 to 6 kohm
/// push-pull transformer).
pub const WINDING_OHM: f64 = 40.0;
const SECONDARY_OHM: f64 = 0.15;
/// Core loss across the full primary (grain-oriented steel near 1 T).
const CORE_LOSS_OHM: f64 = 150e3;
/// Fixed-bias limit for directly heated power triodes is 50 to 100 kohm.
const GRID_LEAK: f64 = 100e3;
const POWER_MILLER_F: f64 = 70e-12;
const STOPPER: f64 = 1e3;
/// LTP second-grid decoupling with its 1 Mohm: far below the loop's other
/// low corners.
const GRID_B_F: f64 = 4.7e-6;
/// Input coupling and grid leak (outside the loop; blocks DC at 0.34 Hz).
const INPUT_COUPLING_F: f64 = 1e-6;
const INPUT_LEAK: f64 = 470e3;
// Input stage.
const INPUT_SUPPLY: f64 = 200.0;
const INPUT_PLATE_OHM: f64 = 150e3;
const INPUT_CATHODE_OHM: f64 = 1.2e3;
const INPUT_PLATE_F: f64 = 30e-12;
// Long-tailed pair (or the split drivers).
const DRIVER_SUPPLY: f64 = 450.0;
const DRIVER_PLATE_OHM: f64 = 22e3;
const TAIL_OHM: f64 = 10e3;
const TAIL_CCS_A: f64 = 11.85e-3;
const CCS_OHM: f64 = 1e6;
const DRIVER_PLATE_F: f64 = 10e-12;
const SPLIT_GRID_V: f64 = -14.5;
/// LTP grid DC with no input stage (the input stage plate otherwise).
const LTP_GRID_V: f64 = 112.0;
// Cathode followers.
const FOLLOWER_SUPPLY: f64 = 250.0;
const FOLLOWER_RAIL: f64 = -250.0;
const FOLLOWER_K_OHM: f64 = 22e3;
const FOLLOWER_LEAK: f64 = 470e3;

#[derive(Clone, Copy, Debug)]
pub enum Load {
    Resistor,
    Speaker,
}

#[derive(Clone, Copy, Debug)]
pub enum Bias {
    Fixed,
    Cathode { bypass_f: Option<f64> },
}

#[derive(Clone, Copy, Debug)]
pub enum Supply {
    Regulated,
    SiliconRectified,
    TubeRectified,
}

impl Supply {
    /// Averaged reservoir: winding plus rectifier resistance, capacitor.
    /// The tube value includes the incremental diode drop near idle.
    fn reservoir(self) -> Option<(f64, f64)> {
        match self {
            Self::Regulated => None,
            Self::SiliconRectified => Some((45.0, 680e-6)),
            Self::TubeRectified => Some((240.0, 330e-6)),
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub enum Tail {
    /// The second plate resistor over the first, trimming the resistor
    /// tail's natural imbalance (about 15 % here); 1.12 is a typical trim,
    /// leaving about 3 %.
    Resistor { trim: f64 },
    /// Balanced by itself (1 Mohm output resistance).
    CurrentSource,
}

pub const RESISTOR_TAIL: Tail = Tail::Resistor { trim: 1.12 };

#[derive(Clone, Copy, Debug)]
pub enum Splitter {
    LongTailedPair(Tail),
    /// Two independent grounded-cathode drivers behind an ideal split.
    IdealSplit,
}

#[derive(Clone, Copy, Debug)]
pub enum Drive {
    RcCoupled,
    CathodeFollower,
}

/// Diagnostics: replace tubes by their DC tangents.
#[derive(Clone, Copy, Debug, Default)]
pub struct Linear {
    /// Input stage, splitter/driver and followers.
    pub front: bool,
    pub power: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct Params {
    pub load: Load,
    pub idle_a: f64,
    pub bias: Bias,
    pub supply: Supply,
    pub splitter: Splitter,
    /// The input stage before the long-tailed pair (needed for feedback).
    pub input_stage: bool,
    pub drive: Drive,
    /// Extra splitter imbalance (any topology): the second driver plate
    /// resistor is scaled by this, on top of a resistor tail's trim.
    pub split_trim: f64,
    /// Second power tube current-law strength relative to the first, dB.
    pub mismatch_db: f64,
    /// Global feedback: loop gain reduction at 1 kHz into 8 ohm, dB (0:
    /// none). The divider is the secondary to the input cathode resistor.
    pub feedback_db: f64,
    /// Lead capacitor across the feedback resistor: its zero, Hz.
    pub lead_hz: f64,
    /// With feedback, a step (lag-lead) network from the input plate to
    /// ground: series R and C whose zero sits here, sized so the open-loop
    /// gain steps down by the feedback amount (loop gain near 0 dB above
    /// the zero, below the transformer's resonance).
    pub step_hz: f64,
    /// Driver to power-grid (or follower-grid) coupling capacitor. With
    /// the 100 kohm leak, 0.33 uF blocks for 33 ms; feedback amps use a
    /// smaller one so its low corner sits well above the transformer's
    /// (two close low poles in the loop peak).
    pub coupling_f: f64,
    /// A Zobel network across the secondary (feedback amps fit one so a
    /// speaker's rising impedance does not unload the loop at the
    /// transformer's resonance).
    pub zobel: bool,
    /// Output transformer core, referred to the full primary.
    pub core: CoreGeometry,
    /// Treat the core as linear (same incremental inductance).
    pub linear_core: bool,
    pub linear: Linear,
}

/// An ungapped grain-oriented EI core for a 5 to 6 kohm push-pull primary
/// rated near 20 W: 38 mm tongue, 50 mm stack (A = 18 cm2, l = 0.22 m),
/// interleaved so the incremental mu_r is about 5000, 1.7 T saturation,
/// 1400 primary turns: 102 H across the full primary. The anhysteretic
/// curve has no DC-biased permeability drop, so this core tolerates more
/// DC imbalance (25 % inductance loss at 46 mA) than a real ungapped one
/// (a few to about 10 mA): mismatch results are a lower bound on the core
/// part.
pub const UNGAPPED_CORE: CoreGeometry = CoreGeometry {
    area_m2: 1.805e-3,
    path_m: 0.217,
    mu_r: 5000.0,
    b_sat: 1.7,
    turns: 1400.0,
};

impl Params {
    pub fn class_a(load: Load) -> Self {
        Self {
            load,
            idle_a: POWER_TRIODE.ip(NOMINAL_GRID_V, PLATE_V).0,
            bias: Bias::Fixed,
            supply: Supply::Regulated,
            splitter: Splitter::LongTailedPair(RESISTOR_TAIL),
            input_stage: true,
            drive: Drive::RcCoupled,
            split_trim: 1.0,
            mismatch_db: 0.0,
            feedback_db: 0.0,
            lead_hz: 60e3,
            step_hz: 60e3,
            coupling_f: 0.33e-6,
            zobel: false,
            core: UNGAPPED_CORE,
            linear_core: false,
            linear: Linear::default(),
        }
    }

    /// Global feedback with the coupling a designer pairs with it.
    pub fn with_feedback(self, db: f64) -> Self {
        Self {
            feedback_db: db,
            coupling_f: if db > 10.0 { 0.1e-6 } else { self.coupling_f },
            zobel: db > 0.0,
            ..self
        }
    }

    pub fn class_ab1(load: Load) -> Self {
        Self {
            idle_a: 0.030,
            ..Self::class_a(load)
        }
    }
}

pub const TAP: usize = 0;
pub const GRID_L: usize = 1;
pub const GRID_R: usize = 2;
pub const DROP_L: usize = 3;
pub const DROP_R: usize = 4;
pub const BPLUS: usize = 5;
const OUTPUTS: usize = 6;

/// Grid voltage for a plate current at a plate voltage.
fn bias_for(law: Koren, current: f64, plate: f64) -> f64 {
    let (mut lo, mut hi) = (-300.0, 0.0);
    for _ in 0..60 {
        let v = 0.5 * (lo + hi);
        if law.ip(v, plate).0 < current {
            lo = v;
        } else {
            hi = v;
        }
    }
    0.5 * (lo + hi)
}

#[derive(Clone)]
pub struct PushPull {
    circuit: Box<Circuit<OUTPUTS>>,
    sources: Vec<f64>,
    /// Source rows driven by the signal and their DC values.
    inputs: [(usize, f64, f64); 2],
    in_v: f64,
    pub out_units: f64,
    /// Full primary to secondary turns ratio.
    pub ratio: f64,
    pub feedback_ohm: f64,
    pub resets: u64,
}

impl PushPull {
    pub fn new(params: Params, rate: f64) -> Result<Self, String> {
        if params.feedback_db < 0.0 || !params.feedback_db.is_finite() {
            return Err("feedback must be a finite, non-negative dB amount".into());
        }
        if params.feedback_db > 0.0 && !(params.input_stage && Self::is_ltp(params)) {
            return Err("feedback needs the input stage and long-tailed pair".into());
        }
        if params.feedback_db == 0.0 {
            return Self::build(params, rate, None, true);
        }
        // Size the feedback resistor into the nominal resistor, as a
        // designer does; the same resistor then works into any load.
        let design = Params {
            load: Load::Resistor,
            ..params
        };
        let gain = |r: f64, open: bool| -> Result<f64, String> {
            let mut m = Self::build(design, rate, Some((r, open)), false)?;
            Ok(m.gain_1k(rate))
        };
        let open = gain(1e5, true)?;
        let target = open / 10f64.powf(params.feedback_db / 20.0);
        // Secant in (1 / R, 1 / gain), nearly linear for a divider into a
        // high-gain loop: 1 / G = 1 / A + beta.
        let mut a = (1e-5, 1.0 / gain(1e5, false)?);
        let mut b = (1.0 / 3e4, 1.0 / gain(3e4, false)?);
        for _ in 0..8 {
            if (b.1 * target - 1.0).abs() < 1e-3 {
                break;
            }
            let x = b.0 + (1.0 / target - b.1) * (b.0 - a.0) / (b.1 - a.1);
            let x = x.clamp(1e-7, 0.5);
            a = b;
            b = (x, 1.0 / gain(1.0 / x, false)?);
        }
        Self::build(params, rate, Some((1.0 / b.0, false)), true)
    }

    fn is_ltp(params: Params) -> bool {
        matches!(params.splitter, Splitter::LongTailedPair(_))
    }

    fn gain_1k(&mut self, rate: f64) -> f64 {
        let g = gain(rate, |x| self.volts(x)[TAP]) / self.in_v;
        self.reset();
        g
    }

    /// `feedback`: the feedback resistor, and whether its far end is
    /// grounded (to measure the open loop with the network's loading).
    fn build(
        params: Params,
        rate: f64,
        feedback: Option<(f64, bool)>,
        normalise: bool,
    ) -> Result<Self, String> {
        if !(params.idle_a > 0.0 && params.idle_a < 0.2) {
            return Err(format!("idle current {} A out of range", params.idle_a));
        }
        let trim = match params.splitter {
            Splitter::LongTailedPair(Tail::Resistor { trim }) => trim,
            _ => 1.0,
        };
        if !(params.split_trim * trim > 0.2 && params.split_trim * trim < 5.0) {
            return Err(format!("split trim {} out of range", params.split_trim));
        }
        let ltp = Self::is_ltp(params);
        let input_stage = params.input_stage && ltp;
        let stage = &output_stage_preset("pp_triode").expect("PP triode").stage;
        let el = stage.elements();
        // The transformer is fixed hardware: its ratio gives the system's
        // output impedance with class A plate resistance and copper.
        let (_, _, go) = POWER_TRIODE.ip(NOMINAL_GRID_V, PLATE_V);
        let n_full = (2.0 * (go.recip() + WINDING_OHM) / (stage.source_ohm - SECONDARY_OHM)).sqrt();
        let bias_v = bias_for(POWER_TRIODE, params.idle_a, PLATE_V);
        let fixed = matches!(params.bias, Bias::Fixed);
        let strong = POWER_TRIODE.kg1 / 10f64.powf(params.mismatch_db / 20.0);
        let law_b = Koren {
            kg1: strong,
            ..POWER_TRIODE
        };

        let mut net = Netlist::default();
        let mut vs: Vec<f64> = Vec::new();
        let mut is: Vec<f64> = Vec::new();
        let rail = |net: &mut Netlist, vs: &mut Vec<f64>, value: f64| {
            let n = net.node();
            net.vsrc(n, 0);
            vs.push(value);
            (n, vs.len() - 1)
        };
        let mut tubes: Vec<Tube> = Vec::new();
        let mut front: Vec<usize> = Vec::new();

        // Transformer.
        let m = net.node();
        let ct = net.node();
        let ends = [net.node(), net.node()];
        net.xfmr(m, 0, ct, ends[0], 1.0);
        net.xfmr(m, 0, ends[1], ct, 1.0);
        let s1 = net.node();
        net.xfmr(m, 0, s1, 0, n_full / 2.0);
        net.r(m, 0, CORE_LOSS_OHM / 4.0);
        let s2 = net.node();
        let tap = net.node();
        net.r(s1, s2, SECONDARY_OHM);
        net.l(s2, tap, el.series_h);
        net.c(tap, 0, el.shunt_f);
        match params.load {
            Load::Resistor => net.r(tap, 0, R_NOM),
            Load::Speaker => loads::speaker(&mut net, tap, 1.0),
        }
        if params.zobel {
            let z = net.node();
            net.r(tap, z, 8.2);
            net.c(z, 0, 0.22e-6);
        }

        // Supply.
        let idle_total = POWER_TRIODE.ip(bias_v, PLATE_V).0 + law_b.ip(bias_v, PLATE_V).0;
        let b_plus = PLATE_V + params.idle_a * WINDING_OHM - if fixed { 0.0 } else { bias_v };
        match params.supply.reservoir() {
            None => {
                net.vsrc(ct, 0);
                vs.push(b_plus);
            }
            Some((r, c)) => {
                let (raw, _) = rail(&mut net, &mut vs, b_plus + r * idle_total);
                net.r(raw, ct, r);
                net.c(ct, 0, c);
            }
        }

        // Signal input(s).
        let mut inputs = [(0usize, 0.0, 0.0); 2];
        let (driver_grids, tail) = if ltp {
            let grid_a = if input_stage {
                let (vin, row) = rail(&mut net, &mut vs, 0.0);
                inputs[0] = (row, 0.0, 1.0);
                let (b1, _) = rail(&mut net, &mut vs, INPUT_SUPPLY);
                let gin = net.node();
                let g1 = net.node();
                let p1 = net.node();
                let k1 = net.node();
                net.c(vin, gin, INPUT_COUPLING_F);
                net.r(gin, 0, INPUT_LEAK);
                net.r(gin, g1, STOPPER);
                net.r(b1, p1, INPUT_PLATE_OHM);
                net.r(k1, 0, INPUT_CATHODE_OHM);
                net.c(p1, 0, INPUT_PLATE_F);
                if let Some((r, open)) = feedback {
                    let far = if open { 0 } else { tap };
                    net.r(far, k1, r);
                    net.c(far, k1, 1.0 / (TAU * params.lead_hz * r));
                    // Output resistance of the input stage at its DC point.
                    let mut lo = 0.0;
                    let mut hi = INPUT_SUPPLY / INPUT_PLATE_OHM;
                    for _ in 0..60 {
                        let i = 0.5 * (lo + hi);
                        let vk = i * INPUT_CATHODE_OHM;
                        let vp = INPUT_SUPPLY - i * INPUT_PLATE_OHM - vk;
                        if HIGH_MU.ip(-vk, vp).0 > i {
                            lo = i;
                        } else {
                            hi = i;
                        }
                    }
                    let i = 0.5 * (lo + hi);
                    let vk = i * INPUT_CATHODE_OHM;
                    let (_, gm, go) = HIGH_MU.ip(-vk, INPUT_SUPPLY - i * INPUT_PLATE_OHM - vk);
                    let rk = 1.0 / (1.0 / INPUT_CATHODE_OHM + 1.0 / r);
                    let ra = go.recip() + (gm / go + 1.0) * rk;
                    let zout = ra * INPUT_PLATE_OHM / (ra + INPUT_PLATE_OHM);
                    let step = 10f64.powf(params.feedback_db / 20.0);
                    let rs = zout / (step - 1.0).max(1e-3);
                    let sn = net.node();
                    net.r(p1, sn, rs);
                    net.c(sn, 0, 1.0 / (TAU * params.step_hz * rs));
                }
                front.push(tubes.len());
                tubes.push(Tube::new(&mut net, HIGH_MU, g1, p1, k1));
                p1
            } else {
                let (vin, row) = rail(&mut net, &mut vs, 0.0);
                inputs[0] = (row, 0.0, 1.0);
                let (bias, _) = rail(&mut net, &mut vs, LTP_GRID_V);
                let gin = net.node();
                net.c(vin, gin, INPUT_COUPLING_F);
                net.r(gin, bias, INPUT_LEAK);
                gin
            };
            let ga = net.node();
            let gb = net.node();
            let t = net.node();
            net.r(grid_a, ga, STOPPER);
            net.r(gb, grid_a, 1e6);
            net.c(gb, 0, GRID_B_F);
            match params.splitter {
                Splitter::LongTailedPair(Tail::Resistor { .. }) => net.r(t, 0, TAIL_OHM),
                _ => {
                    net.isrc(t, 0);
                    is.push(TAIL_CCS_A);
                    net.r(t, 0, CCS_OHM);
                }
            }
            ([ga, gb], t)
        } else {
            let grids = [0, 1].map(|i| {
                let (vin, row) = rail(&mut net, &mut vs, SPLIT_GRID_V);
                inputs[i] = (row, SPLIT_GRID_V, if i == 0 { 1.0 } else { -1.0 });
                let g = net.node();
                net.r(vin, g, STOPPER);
                g
            });
            (grids, 0)
        };
        let (bd, _) = rail(&mut net, &mut vs, DRIVER_SUPPLY);
        let driver_plates = [0, 1].map(|i| {
            let p = net.node();
            let trim = match params.splitter {
                Splitter::LongTailedPair(Tail::Resistor { trim }) => trim,
                _ => 1.0,
            };
            let r = DRIVER_PLATE_OHM
                * if i == 1 {
                    params.split_trim * trim
                } else {
                    1.0
                };
            net.r(bd, p, r);
            net.c(p, 0, DRIVER_PLATE_F);
            p
        });
        for i in 0..2 {
            front.push(tubes.len());
            tubes.push(Tube::new(
                &mut net,
                LINE_TRIODE,
                driver_grids[i],
                driver_plates[i],
                tail,
            ));
        }

        // Drive into the power grids.
        let grid_dc = if fixed { bias_v } else { 0.0 };
        let power_grids: [usize; 2] = match params.drive {
            Drive::RcCoupled => {
                let (leak_ref, _) = rail(&mut net, &mut vs, grid_dc);
                driver_plates.map(|p| {
                    let pg = net.node();
                    net.c(p, pg, params.coupling_f);
                    net.r(pg, leak_ref, GRID_LEAK);
                    pg
                })
            }
            Drive::CathodeFollower => {
                let current = (grid_dc - FOLLOWER_RAIL) / FOLLOWER_K_OHM;
                let vgk = bias_for(LINE_TRIODE, current, FOLLOWER_SUPPLY - grid_dc);
                let (leak_ref, _) = rail(&mut net, &mut vs, grid_dc + vgk);
                let (fp, _) = rail(&mut net, &mut vs, FOLLOWER_SUPPLY);
                let (neg, _) = rail(&mut net, &mut vs, FOLLOWER_RAIL);
                let mut out = [0; 2];
                for (i, &p) in driver_plates.iter().enumerate() {
                    let cg = net.node();
                    let ck = net.node();
                    net.c(p, cg, params.coupling_f);
                    net.r(cg, leak_ref, FOLLOWER_LEAK);
                    net.r(ck, neg, FOLLOWER_K_OHM);
                    front.push(tubes.len());
                    tubes.push(Tube::new(&mut net, LINE_TRIODE, cg, fp, ck));
                    out[i] = ck;
                }
                out
            }
        };

        // Power pair.
        let mut power = Vec::new();
        let mut grid_k = [(0, 0); 2];
        let mut drops = [(0, 0); 2];
        for i in 0..2 {
            let g = net.node();
            let p = net.node();
            net.r(power_grids[i], g, STOPPER);
            let k = match params.bias {
                Bias::Fixed => 0,
                Bias::Cathode { bypass_f } => {
                    let k = net.node();
                    net.r(k, 0, -bias_v / params.idle_a);
                    if let Some(c) = bypass_f {
                        net.c(k, 0, c);
                    }
                    k
                }
            };
            net.c(g, k, POWER_MILLER_F);
            net.r(ends[i], p, WINDING_OHM);
            let law = if i == 0 { POWER_TRIODE } else { law_b };
            power.push(tubes.len());
            tubes.push(Tube::new(&mut net, law, g, p, k));
            grid_k[i] = (g, k);
            drops[i] = (ends[i], p);
        }
        net.output(tap, 0);
        net.output(grid_k[0].0, grid_k[0].1);
        net.output(grid_k[1].0, grid_k[1].1);
        net.output(drops[0].0, drops[0].1);
        net.output(drops[1].0, drops[1].1);
        net.output(ct, 0);
        let core_geometry = CoreGeometry {
            turns: params.core.turns / 2.0,
            ..params.core
        };
        let saturation = if params.linear_core {
            f64::INFINITY
        } else {
            core_geometry.saturation()
        };
        let core =
            super::circuit::Core::new(net.port(m, 0), core_geometry.inductance(), saturation);
        let mut linear = Vec::new();
        if params.linear.front {
            linear.extend(&front);
        }
        if params.linear.power {
            linear.extend(&power);
        }
        let devices = Devices::new(&tubes, Some(core));
        let mut sources = vs;
        sources.extend(is);
        let circuit = Circuit::new(&net, rate, &sources, devices, &linear)?;
        let mut this = Self {
            circuit: Box::new(circuit),
            sources,
            inputs,
            in_v: 1.0,
            out_units: 1.0,
            ratio: n_full,
            feedback_ohm: feedback.map_or(f64::INFINITY, |f| f.0),
            resets: 0,
        };
        if !normalise {
            return Ok(this);
        }
        this.in_v = GRID_PEAK / gain(rate, |x| this.volts(x)[GRID_L]).abs();
        this.reset();
        this.out_units = gain(rate, |x| this.volts(x)[TAP]).recip();
        this.reset();
        Ok(this)
    }

    fn volts(&mut self, x: f64) -> [f64; OUTPUTS] {
        let v = self.in_v * input(x);
        for &(row, dc, sign) in &self.inputs {
            if sign != 0.0 {
                self.sources[row] = dc + sign * v;
            }
        }
        if !self.circuit.step(&self.sources) {
            self.resets += 1;
        }
        std::array::from_fn(|i| self.circuit.out[i] - self.circuit.idle[i])
    }

    pub fn tick(&mut self, x: f64) -> f64 {
        let v = self.volts(x)[TAP];
        output(v, self.out_units)
    }

    /// Small-signal gain at `hz` relative to 1 kHz (`tick` is normalised
    /// to unity there), dB.
    pub fn response_db(&mut self, rate: f64, hz: f64) -> f64 {
        let g = gain_at(rate, hz, |x| self.tick(x));
        self.reset();
        20.0 * g.abs().log10()
    }

    pub fn observe(&self) -> [f64; OUTPUTS] {
        self.circuit.out
    }

    pub fn idle(&self) -> [f64; OUTPUTS] {
        self.circuit.idle
    }

    pub fn core_flux(&self) -> f64 {
        self.circuit.core_flux()
    }

    pub fn health(&self) -> super::circuit::Health {
        self.circuit.health
    }

    pub fn max_iterations(&self) -> usize {
        self.circuit.max_iterations()
    }

    pub fn reset(&mut self) {
        self.circuit.reset();
    }
}
