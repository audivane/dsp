//! Hand-built reference decks (the parser is a later step).

use super::deck::{BuildError, Deck, DeckBuilder, OutputLevel};
use super::parts::triode::TriodeModel;

/// OTL fixture: the stock `tube_otl_headphone` amplifier. A high-mu stage on a 100 k plate from a 200 V driver rail,
/// 1.5 k unbypassed cathode, directly coupled to a mu-2 follower whose
/// 3.3 k cathode resistor sets 53.203 mA at 100 V plate to cathode, hence
/// 275.570811 V B+, into the load through 220 uF.
pub fn otl() -> Result<Deck, BuildError> {
    let mut d = DeckBuilder::new();
    d.set_input("in", 100e3, 0.24)?;
    d.set_output("out", OutputLevel::Speaker, 6.0)?;
    d.voltage("vd", "drv", "0", 200.0)?;
    d.voltage("vb", "b", "0", OTL_BPLUS)?;
    d.resistor("r1", "in", "g", 1e3)?;
    d.resistor("r2", "drv", "p", 100e3)?;
    d.resistor("r3", "k", "0", 1.5e3)?;
    d.triode("t1", "p", "g", "k", TriodeModel::HighMu)?;
    d.resistor("r4", "p", "fg", 1e3)?;
    d.triode("t2", "b", "fg", "fk", TriodeModel::Follower)?;
    d.resistor("r5", "fk", "0", 3.3e3)?;
    d.capacitor("c1", "fk", "out", 220e-6)?;
    d.finish()
}

/// The OTL fixture's B+, V.
pub const OTL_BPLUS: f64 = 275.570811;

/// The stock `tube_output_stage` line stage: medium-mu on 22 k from 250 V,
/// 1.5 k unbypassed cathode (the catalog's), 2.2 uF into the next stage.
pub fn tube_output_stage() -> Result<Deck, BuildError> {
    let mut d = DeckBuilder::new();
    d.set_input("in", 100e3, 0.5)?;
    d.set_output("out", OutputLevel::Line, 2.83)?;
    d.voltage("vb", "b", "0", 250.0)?;
    d.resistor("r1", "in", "g", 1e3)?;
    d.resistor("r2", "b", "p", 22e3)?;
    d.resistor("r3", "k", "0", 1.5e3)?;
    d.triode("t1", "p", "g", "k", TriodeModel::MediumMu)?;
    d.capacitor("c1", "p", "out", 2.2e-6)?;
    d.finish()
}

/// [`tube_output_stage`] on an `r2` ohm plate resistor with `inject` amps
/// driven into the output: a family of decks wired alike, for live value
/// edits (enough injected current refuses at admission's output DC check).
pub fn trimmed_output_stage(r2: f64, inject: f64) -> Result<Deck, BuildError> {
    let mut d = DeckBuilder::new();
    d.set_input("in", 100e3, 0.5)?;
    d.set_output("out", OutputLevel::Line, 2.83)?;
    d.voltage("vb", "b", "0", 250.0)?;
    d.resistor("r1", "in", "g", 1e3)?;
    d.resistor("r2", "b", "p", r2)?;
    d.resistor("r3", "k", "0", 1.5e3)?;
    d.triode("t1", "p", "g", "k", TriodeModel::MediumMu)?;
    d.capacitor("c1", "p", "out", 2.2e-6)?;
    d.current("i9", "0", "out", inject)?;
    d.finish()
}

/// The sizing probe's cascade: `stages` medium-mu stages (stopper, 22 k
/// plate, 1467.27 ohm cathode, 2.2 uF coupling, 100 pF shunt, a
/// 45 k / 45 k / 10 k divider with 100 pF between stages), 250 V, for a
/// 100 k load. Four stages are the 24 node / 8 port / 8 reactive ceiling.
pub fn cascade(stages: usize) -> Result<Deck, BuildError> {
    let mut d = DeckBuilder::new();
    d.set_input("in", 100e3, 0.5)?;
    d.voltage("vb", "b", "0", 250.0)?;
    let mut x = "in".to_string();
    for j in 0..stages {
        let (g, p, k, y) = (
            format!("g{j}"),
            format!("p{j}"),
            format!("k{j}"),
            format!("y{j}"),
        );
        d.resistor(&format!("rs{j}"), &x, &g, 1e3)?;
        d.resistor(&format!("rp{j}"), "b", &p, 22e3)?;
        d.resistor(&format!("rk{j}"), &k, "0", 1467.27)?;
        d.capacitor(&format!("cc{j}"), &p, &y, 2.2e-6)?;
        d.triode(&format!("t{j}"), &p, &g, &k, TriodeModel::MediumMu)?;
        if j + 1 == stages {
            d.capacitor(&format!("cs{j}"), &y, "0", 100e-12)?;
            x = y;
        } else {
            let (mid, next) = (format!("m{j}"), format!("x{j}"));
            d.resistor(&format!("ra{j}"), &y, &mid, 45e3)?;
            d.resistor(&format!("rb{j}"), &mid, &next, 45e3)?;
            d.capacitor(&format!("cs{j}"), &mid, "0", 100e-12)?;
            d.resistor(&format!("rg{j}"), &next, "0", 10e3)?;
            x = next;
        }
    }
    d.set_output(&x, OutputLevel::Line, 2.83)?;
    d.finish()
}
