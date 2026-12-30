//! `U plate grid screen cathode pp_pentode`: the stock push-pull
//! amplifier's power pentode as a custom circuit part.
//!
//! The laws are the stock ones at unit scale (`pp_pentode/law.rs`, shared
//! with the stock amplifier): the plate and screen share one space current
//! set by the grid and screen voltages, the plate takes its share through
//! a soft knee and the screen collects the rest; the grid conducts on a
//! 3/2 law above the cathode. The stock amplifier's splitter, coupling,
//! feedback sense and tube mismatch stay in its own device code. The part
//! stores nothing.
//!
//! Ports, all to the cathode: 0 grid, 1 plate, 2 screen. The plate and
//! screen rows depend on all three voltages (four couplings). A deck holds
//! at most two pentodes: six of its eight ports, eight of its ten
//! couplings. The rating rejects a rest point with the plate or screen
//! below the cathode, where the laws are a Newton continuation only.

use crate::harmonics::circuit::custom::deck::{BuildError, Deck, DeckBuilder, OutputLevel};
use crate::harmonics::circuit::custom::model::Model;
use crate::harmonics::circuit::pp_pentode::law::{grid, pentode};
use crate::harmonics::circuit::solver::dk::StepCtx;

#[cfg(any(test, feature = "custom-circuit-research"))]
pub use crate::harmonics::circuit::pp_pentode::NominalIdle;

#[cfg(test)]
mod tests;

/// Plate dissipation rating, W.
pub const MAX_PLATE_W: f64 = 25.0;
/// Screen dissipation rating, W.
pub const MAX_SCREEN_W: f64 = 8.0;
/// Plate to cathode rating, V.
pub const MAX_PLATE_V: f64 = 800.0;
/// Screen to cathode rating, V.
pub const MAX_SCREEN_V: f64 = 500.0;

const GRID: usize = 0;
const PLATE: usize = 1;
const SCREEN: usize = 2;

/// The `pp_pentode` model (module docs).
#[derive(Clone, Copy, Debug, Default)]
pub struct Pentode;

impl Model for Pentode {
    fn letter(&self) -> char {
        'u'
    }
    fn name(&self) -> &'static str {
        "pp_pentode"
    }
    fn terminals(&self) -> &'static [&'static str] {
        &["plate", "grid", "screen", "cathode"]
    }
    fn ports(&self) -> &'static [(usize, usize)] {
        &[(1, 3), (0, 3), (2, 3)]
    }
    fn couplings(&self) -> &'static [(usize, usize)] {
        &[
            (PLATE, GRID),
            (PLATE, SCREEN),
            (SCREEN, GRID),
            (SCREEN, PLATE),
        ]
    }
    #[inline]
    fn eval(
        &self,
        _: StepCtx,
        v: &[f64],
        _: &[f64],
        i: &mut [f64],
        jd: &mut [f64],
        jo: &mut [f64],
    ) {
        let (plate, screen) = pentode(v[PLATE], v[GRID], v[SCREEN], 1.0);
        let (ig, dg) = grid(v[GRID]);
        i[GRID] = ig;
        i[PLATE] = plate[0];
        i[SCREEN] = screen[0];
        jd[GRID] = dg;
        jd[PLATE] = plate[1];
        jd[SCREEN] = screen[3];
        jo[0] = plate[2];
        jo[1] = plate[3];
        jo[2] = screen[2];
        jo[3] = screen[1];
    }
    #[inline]
    fn eval_currents(&self, _: StepCtx, v: &[f64], _: &[f64], i: &mut [f64]) {
        let (plate, screen) = pentode(v[PLATE], v[GRID], v[SCREEN], 1.0);
        i[GRID] = grid(v[GRID]).0;
        i[PLATE] = plate[0];
        i[SCREEN] = screen[0];
    }
    fn rating(&self, v: &[f64], i: &[f64], _: &[f64]) -> Result<(), String> {
        let plate_w = v[PLATE] * i[PLATE];
        if plate_w > MAX_PLATE_W {
            return Err(format!(
                "dissipates {plate_w:.2} W on the plate at rest, above {MAX_PLATE_W} W"
            ));
        }
        let screen_w = v[SCREEN] * i[SCREEN];
        if screen_w > MAX_SCREEN_W {
            return Err(format!(
                "dissipates {screen_w:.2} W on the screen at rest, above {MAX_SCREEN_W} W"
            ));
        }
        if v[PLATE] > MAX_PLATE_V {
            return Err(format!("has {:.0} V plate to cathode", v[PLATE]));
        }
        if v[SCREEN] > MAX_SCREEN_V {
            return Err(format!("has {:.0} V screen to cathode", v[SCREEN]));
        }
        // Below the cathode the plate law is only a Newton continuation and
        // the screen law floors its voltage at 1 V: neither is physical.
        if v[PLATE] < 0.0 || v[SCREEN] < 0.0 {
            return Err(format!(
                "is reverse biased ({:.0} V plate, {:.0} V screen to cathode)",
                v[PLATE], v[SCREEN]
            ));
        }
        if v[GRID] > 0.0 {
            return Err(format!("draws grid current at rest ({:.2} V)", v[GRID]));
        }
        Ok(())
    }
}

/// Resistance-loaded single-ended stage: 4.7 k plate load from 300 V,
/// 2.2 k screen feed bypassed by 22 uF, 1 k cathode bypassed by
/// 100 uF, a 10 k grid stopper straight from the input, 0.47 uF into the
/// load (100 k nominal).
pub fn se_resistive() -> Result<Deck, BuildError> {
    let mut d = DeckBuilder::new();
    d.set_input("in", 100e3, 2.0)?;
    d.set_output("out", OutputLevel::Line, 50.0)?;
    d.voltage("vb", "b", "0", 300.0)?;
    d.resistor("rg", "in", "g", 10e3)?;
    d.resistor("rp", "b", "p", 4.7e3)?;
    d.resistor("rs", "b", "s", 2.2e3)?;
    d.capacitor("cs", "s", "0", 22e-6)?;
    d.resistor("rk", "k", "0", 1e3)?;
    d.capacitor("ck", "k", "0", 100e-6)?;
    d.pentode("u1", "p", "g", "s", "k")?;
    d.capacitor("cc", "p", "out", 0.47e-6)?;
    d.finish()
}

/// Choke-loaded single-ended output stage: 20 H (150 ohm) plate choke
/// from 300 V, so the plate swings above the rail; 1 k screen feed
/// bypassed by 22 uF; 330 ohm cathode bypassed by 100 uF; the grid fed
/// through 0.22 uF with a 220 k leak and a 1 k stopper, so grid current
/// charges the coupling and the stage blocks and recovers; 4.7 uF into
/// the load (5 k nominal).
pub fn se_choke() -> Result<Deck, BuildError> {
    let mut d = DeckBuilder::new();
    d.set_input("in", 100e3, 10.0)?;
    d.set_output("out", OutputLevel::Line, 200.0)?;
    d.voltage("vb", "b", "0", 300.0)?;
    d.capacitor("ci", "in", "x", 0.22e-6)?;
    d.resistor("rl", "x", "0", 220e3)?;
    d.resistor("rg", "x", "g", 1e3)?;
    d.inductor("lp", "b", "c", 20.0)?;
    d.resistor("rc", "c", "p", 150.0)?;
    d.resistor("rs", "b", "s", 1e3)?;
    d.capacitor("cs", "s", "0", 22e-6)?;
    d.resistor("rk", "k", "0", 330.0)?;
    d.capacitor("ck", "k", "0", 100e-6)?;
    d.pentode("u1", "p", "g", "s", "k")?;
    d.capacitor("cc", "p", "out", 4.7e-6)?;
    d.finish()
}

/// One tube of the stock push-pull pair at DC, with the stock nominal
/// idle's rail, plate winding resistance, screen feed and fixed grid bias
/// (cathode grounded). The input drives the grid through the stock 150 k
/// grid resistor on top of the bias source.
pub fn stock_idle(idle: &NominalIdleValues) -> Result<Deck, BuildError> {
    let mut d = DeckBuilder::new();
    d.set_input("in", 100e3, 1.0)?;
    d.set_output("out", OutputLevel::Line, 1.0)?;
    d.voltage("vb", "b", "0", idle.rail_v)?;
    d.voltage("vg", "bias", "in", idle.grid_v)?;
    d.resistor("rg", "bias", "g", 150e3)?;
    d.resistor("rp", "b", "p", idle.plate_ohm)?;
    d.resistor("rs", "b", "s", idle.screen_ohm)?;
    d.pentode("u1", "p", "g", "s", "0")?;
    d.capacitor("cc", "p", "out", 1e-6)?;
    d.finish()
}

/// The values [`stock_idle`] builds from (the stock nominal idle's).
#[derive(Clone, Copy, Debug)]
pub struct NominalIdleValues {
    pub rail_v: f64,
    pub plate_ohm: f64,
    pub screen_ohm: f64,
    pub grid_v: f64,
}

/// The stock nominal idle of one tube of the catalog's silicon-supply
/// push-pull amplifier.
#[cfg(any(test, feature = "custom-circuit-research"))]
pub fn stock_nominal_idle() -> NominalIdle {
    use audivane_protocol::circuit::{PP_OUTPUT_TRANSFORMER, PP_SILICON_SUPPLY, PpPentodeCircuit};
    crate::harmonics::circuit::pp_pentode::nominal_idle(&PpPentodeCircuit {
        dual_mono: false,
        supply: PP_SILICON_SUPPLY,
        transformer: PP_OUTPUT_TRANSFORMER,
        screen_feed_ohm: 2200.0,
    })
}

#[cfg(any(test, feature = "custom-circuit-research"))]
impl From<NominalIdle> for NominalIdleValues {
    fn from(n: NominalIdle) -> Self {
        Self {
            rail_v: n.rail_v,
            plate_ohm: n.plate_ohm,
            screen_ohm: n.screen_ohm,
            grid_v: n.grid_v,
        }
    }
}
