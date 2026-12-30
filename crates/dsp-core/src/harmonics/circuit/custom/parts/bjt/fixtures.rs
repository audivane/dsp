//! Hand-built BJT reference decks (tests, benches and the reference
//! runner).
//!
//! No stock circuit fits the deck limits (the stock Class AB amplifier has
//! eleven transistors, 22 ports), so these are small stages around the
//! part, each with an independently written matched-law ngspice deck.

use super::BjtModel;
use crate::harmonics::circuit::custom::deck::{BuildError, Deck, DeckBuilder, OutputLevel};

fn q(
    d: &mut DeckBuilder,
    id: &str,
    [c, b, e]: [&str; 3],
    model: BjtModel,
) -> Result<(), BuildError> {
    d.bjt(id, c, b, e, model)
}

/// A common-emitter line stage on a 24 V rail: 1 k stopper and 1 uF into
/// a 47 k / 10 k divider, 3.3 k collector, 100 ohm unbypassed and 1 k
/// bypassed (100 uF) emitter, 10 uF out. About 3.4 mA and 12.7 V at the
/// collector; gain about 30 into a line load. Driven hard it saturates
/// (the base-collector junction conducts and stores `tr` charge) and cuts
/// off. `pnp` mirrors every polarity: a small_p on a -24 V rail.
pub fn common_emitter(pnp: bool) -> Result<Deck, BuildError> {
    let (rail, model) = if pnp {
        (-24.0, BjtModel::SmallP)
    } else {
        (24.0, BjtModel::SmallN)
    };
    let mut d = DeckBuilder::new();
    d.set_input("in", 10e3, 1.0)?;
    d.set_output("out", OutputLevel::Line, 10.0)?;
    d.voltage("vcc", "vcc", "0", rail)?;
    d.resistor("r0", "in", "x", 1e3)?;
    d.capacitor("c1", "x", "b", 1e-6)?;
    d.resistor("r1", "vcc", "b", 47e3)?;
    d.resistor("r2", "b", "0", 10e3)?;
    q(&mut d, "q1", ["c", "b", "e"], model)?;
    d.resistor("r3", "e", "e2", 100.0)?;
    d.resistor("r4", "e2", "0", 1e3)?;
    d.capacitor("c2", "e2", "0", 100e-6)?;
    d.resistor("r5", "vcc", "c", 3.3e3)?;
    d.capacitor("c3", "c", "out", 10e-6)?;
    d.finish()
}

/// The common-emitter stage's rail, V.
pub const CE_RAIL: f64 = 24.0;

/// The follower's bias sources, V: each lifts its side's base from the
/// input. Their sum sets about 100 mA in the output pair; their difference
/// trims the NPN and PNP mismatch to under 1 mV at the output.
pub const FOLLOWER_BIAS: [f64; 2] = [1.215, 1.215];
/// The follower's rails, V.
pub const FOLLOWER_RAIL: f64 = 30.0;

/// A complementary Darlington output stage into a speaker: driver_n /
/// power_n and driver_p / power_p on +-30 V, each side biased from the
/// input by a source ([`FOLLOWER_BIAS`]) through a 100 ohm stopper, a
/// 220 ohm bridge between the driver emitters, 0.22 ohm emitter resistors
/// and a 10 ohm + 100 nF Zobel. Driven past the rails the drivers and
/// outputs saturate (both junctions forward, storing charge).
pub fn follower() -> Result<Deck, BuildError> {
    let mut d = DeckBuilder::new();
    d.set_input("in", 10e3, 20.0)?;
    d.set_output("out", OutputLevel::Speaker, 20.0)?;
    d.voltage("vp", "vp", "0", FOLLOWER_RAIL)?;
    d.voltage("vn", "vn", "0", -FOLLOWER_RAIL)?;
    d.voltage("vbn", "bn", "in", FOLLOWER_BIAS[0])?;
    d.voltage("vbp", "in", "bp", FOLLOWER_BIAS[1])?;
    d.resistor("r1", "bn", "b1", 100.0)?;
    d.resistor("r2", "bp", "b2", 100.0)?;
    q(&mut d, "q1", ["vp", "b1", "e1"], BjtModel::DriverN)?;
    q(&mut d, "q2", ["vn", "b2", "e2"], BjtModel::DriverP)?;
    d.resistor("r3", "e1", "out", 220.0)?;
    d.resistor("r7", "e2", "out", 220.0)?;
    q(&mut d, "q3", ["vp", "e1", "e3"], BjtModel::PowerN)?;
    q(&mut d, "q4", ["vn", "e2", "e4"], BjtModel::PowerP)?;
    d.resistor("r4", "e3", "out", 0.22)?;
    d.resistor("r5", "e4", "out", 0.22)?;
    d.resistor("r6", "out", "z", 10.0)?;
    d.capacitor("c1", "z", "0", 100e-9)?;
    d.finish()
}
