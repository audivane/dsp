//! Common-cathode line stage, with or without a directly coupled follower.
//!
//! The plate load and cathode resistor set a physical load line. A cathode
//! bypass capacitor removes AC degeneration above its corner. In the OTL,
//! the driver plate sets the follower grid's DC bias and supplies its grid
//! current on overload. Only the headphone output is AC coupled.

use super::circuit::{Circuit, Devices, Tube, gain, input, output};
use super::loads;
use super::solver::Netlist;
use super::triode_law::{Koren, LINE_TRIODE};

pub const HIGH_MU: Koren = Koren {
    mu: 100.0,
    ex: 1.4,
    kg1: 1060.0,
    kp: 600.0,
    kvb: 300.0,
    gg: 2e-4,
    vg0: 0.3,
};
const FOLLOWER: Koren = Koren {
    mu: 2.0,
    ex: 1.4,
    kg1: 1400.0,
    kp: 14.0,
    kvb: 300.0,
    gg: 6e-4,
    vg0: 0.5,
};

#[derive(Clone, Copy, Debug)]
pub enum Load {
    Resistor(f64),
    Headphone,
}

#[derive(Clone, Copy)]
pub struct CommonCathode {
    pub tube: Koren,
    pub supply_v: f64,
    pub plate_ohm: f64,
    pub cathode_ohm: f64,
    pub bypass_f: Option<f64>,
}

#[derive(Clone, Copy)]
pub struct Follower {
    pub tube: Koren,
    pub plate_to_cathode_v: f64,
    pub grid_to_cathode_v: f64,
}

#[derive(Clone, Copy)]
pub enum Level {
    OutputPeak(f64),
    FollowerGridPeak(f64),
}

#[derive(Clone, Copy)]
pub struct Params {
    pub voltage_stage: CommonCathode,
    pub follower: Option<Follower>,
    pub coupling_f: f64,
    pub load: Load,
    pub level: Level,
    /// Current-law strength of the voltage stage and follower relative to
    /// the tubes the resistors were chosen for (production spread; the
    /// circuit is not re-biased).
    pub spread: (f64, f64),
}

impl Params {
    pub fn line(load_ohm: f64, rms: f64) -> Self {
        Self {
            voltage_stage: CommonCathode {
                tube: LINE_TRIODE,
                supply_v: 250.0,
                plate_ohm: 22e3,
                // Gives -6 V grid bias at no signal.
                cathode_ohm: 1467.27,
                bypass_f: None,
            },
            follower: None,
            coupling_f: 2.2e-6,
            load: Load::Resistor(load_ohm),
            level: Level::OutputPeak(rms * 2f64.sqrt()),
            spread: (1.0, 1.0),
        }
    }

    pub fn otl(load: Load, grid_peak_v: f64) -> Self {
        Self {
            voltage_stage: CommonCathode {
                tube: HIGH_MU,
                supply_v: 300.0,
                plate_ohm: 100e3,
                cathode_ohm: 1590.48,
                bypass_f: Some(2200e-6),
            },
            follower: Some(Follower {
                tube: FOLLOWER,
                plate_to_cathode_v: 135.0,
                grid_to_cathode_v: -45.0,
            }),
            coupling_f: 1000e-6,
            load,
            level: Level::FollowerGridPeak(grid_peak_v),
            spread: (1.0, 1.0),
        }
    }
}

pub const TAP: usize = 0;
pub const GRID: usize = 1;
pub const CATHODE: usize = 2;
pub const GRID_TO_CATHODE: usize = 3;
pub const DRIVER_GRID_TO_CATHODE: usize = 4;
const OUTPUTS: usize = 5;

#[derive(Clone)]
pub struct LineStage {
    solver: Box<Circuit<OUTPUTS>>,
    sources: Vec<f64>,
    pub in_v: f64,
    pub out_units: f64,
    pub resets: u64,
}

impl LineStage {
    pub fn new(params: Params, rate: f64) -> Result<Self, String> {
        let mut net = Netlist::default();
        let input = net.node();
        let g = net.node();
        let p = net.node();
        let k = net.node();
        let supply = net.node();
        let stage = params.voltage_stage;
        net.vsrc(input, 0);
        net.vsrc(supply, 0);
        net.r(input, g, 1e3);
        net.r(supply, p, stage.plate_ohm);
        net.r(k, 0, stage.cathode_ohm);
        if let Some(c) = stage.bypass_f {
            net.c(k, 0, c);
        }
        let spread = |law: Koren, x: f64| Koren {
            kg1: law.kg1 / x,
            ..law
        };
        let gain_tube = Tube::new(&mut net, spread(stage.tube, params.spread.0), g, p, k);

        let mut sources = [0.0, stage.supply_v, 0.0];
        let (follower, grid, cathode, out_node) = if let Some(f) = params.follower {
            let fg = net.node();
            let fp = net.node();
            let fk = net.node();
            let (mut lo, mut hi) = (0.0, stage.supply_v);
            // Solve the driver's idle plate voltage, including cathode bias.
            for _ in 0..48 {
                let v = 0.5 * (lo + hi);
                let i = (stage.supply_v - v) / stage.plate_ohm;
                let vk = i * stage.cathode_ohm;
                if stage.tube.ip(-vk, v - vk).0 > i {
                    hi = v;
                } else {
                    lo = v;
                }
            }
            let idle_k = 0.5 * (lo + hi) - f.grid_to_cathode_v;
            let idle_i = f.tube.ip(f.grid_to_cathode_v, f.plate_to_cathode_v).0;
            net.vsrc(fp, 0);
            sources[2] = idle_k + f.plate_to_cathode_v;
            net.r(p, fg, 1e3);
            net.r(fk, 0, idle_k / idle_i);
            let law = spread(f.tube, params.spread.1);
            (Some(Tube::new(&mut net, law, fg, fp, fk)), fg, fk, fk)
        } else {
            (None, g, k, p)
        };
        let tap = net.node();
        net.c(out_node, tap, params.coupling_f);
        match params.load {
            Load::Resistor(r) => net.r(tap, 0, r),
            Load::Headphone => loads::headphone(&mut net, tap),
        }
        net.output(tap, 0);
        net.output(grid, 0);
        net.output(cathode, 0);
        net.output(grid, cathode);
        net.output(g, k);
        let (tubes, sources) = match follower {
            Some(f) => (vec![gain_tube, f], &sources[..]),
            None => (vec![gain_tube], &sources[..2]),
        };
        let dev = Devices::new(&tubes, None);
        let solver = Box::new(Circuit::new(&net, rate, sources, dev, &[])?);
        let sources = sources.to_vec();

        let mut this = Self {
            solver,
            sources,
            in_v: 1.0,
            out_units: 1.0,
            resets: 0,
        };
        let (row, target) = match params.level {
            Level::OutputPeak(v) => (TAP, v),
            Level::FollowerGridPeak(v) => (GRID, v),
        };
        let drive_gain = gain(rate, |x| this.volts(x)[row]).abs();
        this.in_v = target / drive_gain;
        this.reset();
        // Invert the common-cathode stage at the reference's I/O boundary.
        this.out_units = gain(rate, |x| this.volts(x)[TAP]).recip();
        this.reset();
        Ok(this)
    }

    fn volts(&mut self, x: f64) -> [f64; OUTPUTS] {
        self.sources[0] = self.in_v * input(x);
        // The follower is in the same nodal solve as the voltage stage.
        if !self.solver.step(&self.sources) {
            self.resets += 1;
        }
        let c = &self.solver;
        std::array::from_fn(|i| c.out[i] - c.idle[i])
    }

    pub fn tick(&mut self, x: f64) -> f64 {
        let v = self.volts(x)[TAP];
        output(v, self.out_units)
    }

    pub fn observe(&self) -> [f64; OUTPUTS] {
        self.solver.out
    }

    pub fn max_iterations(&self) -> usize {
        self.solver.max_iterations()
    }

    pub fn health(&self) -> super::circuit::Health {
        self.solver.health
    }

    pub fn reset(&mut self) {
        self.solver.reset();
    }
}
