//! The file contract: every grammar rule, the limits, the wording and the
//! canonical text's round trip over every fixture deck.

use super::*;
use crate::harmonics::circuit::custom::parts::{bjt, mosfet, pentode, xfmr};
use crate::harmonics::circuit::custom::{fixtures, parts::mosfet::MosfetModel};

/// OTL example deck.
pub(crate) const OTL: &str = "\
.in in 100k 0.24
.out out speaker 6
Vd drv 0 DC 200
Vb b 0 DC 275.570811
R1 in g 1k
R2 drv p 100k
R3 k 0 1.5k
T1 p g k high_mu
R4 p fg 1k
T2 b fg fk otl_mu2
R5 fk 0 3.3k
C1 fk out 220u
.end
";

/// Series resonance deck admitted at 47 k.
pub(crate) const RESONANCE: &str = "\
.in in 47000 1
.out o line 1
L1 in o 0.003809328354704709
C1 o 0 1.724458286421326e-8
V1 a 0 DC 10
D1 in a silicon
.end
";

/// Deck that fails the full trial on a 60 V step.
pub(crate) const STEP_TRIAL: &str = "\
.in in 47000 30
.out o line 30
R1 in o 0.1
C1 o 0 2.89u
V1 a 0 DC 150
D1 in a silicon
.end
";

/// `RESONANCE` deck with L halved and C doubled.
fn resonance_halved() -> String {
    format!(
        ".in in 47000 1\n.out o line 1\nL1 in o {}\nC1 o 0 {}\nV1 a 0 DC 10\nD1 in a silicon\n.end\n",
        0.003809328354704709 / 2.0,
        1.724458286421326e-8 * 2.0
    )
}

/// Parse, print, parse: the same deck and the same text.
fn round_trip(what: &str, deck: &Deck, same_nodes: bool) {
    let first = print(deck).unwrap();
    let parsed = parse(&first).unwrap_or_else(|e| panic!("{what}: {e}\n{first}"));
    let again = print(&parsed.deck).unwrap();
    assert_eq!(first, again, "{what}");
    let reparsed = parse(&again).unwrap();
    assert_eq!(
        format!("{:?}", parsed.deck),
        format!("{:?}", reparsed.deck),
        "{what}"
    );
    assert_eq!(parsed.deck.size(), deck.size(), "{what}");
    if same_nodes {
        assert_eq!(format!("{:?}", parsed.deck), format!("{deck:?}"), "{what}");
    }
}

#[test]
fn every_fixture_deck_round_trips() {
    let decks: Vec<(&str, Deck, bool)> = vec![
        ("otl", fixtures::otl().unwrap(), true),
        (
            "tube_output_stage",
            fixtures::tube_output_stage().unwrap(),
            true,
        ),
        // Its .out comes last, so its node order differs; the text and the
        // reparsed deck still agree.
        ("cascade 4", fixtures::cascade(4).unwrap(), false),
        ("cascade 1", fixtures::cascade(1).unwrap(), false),
        (
            "ce npn",
            bjt::fixtures::common_emitter(false).unwrap(),
            true,
        ),
        ("ce pnp", bjt::fixtures::common_emitter(true).unwrap(), true),
        ("bjt follower", bjt::fixtures::follower().unwrap(), true),
        ("pentode resistive", pentode::se_resistive().unwrap(), true),
        ("pentode choke", pentode::se_choke().unwrap(), true),
        (
            "pentode idle",
            pentode::stock_idle(&pentode::stock_nominal_idle().into()).unwrap(),
            true,
        ),
        (
            "mosfet push-pull",
            mosfet::fixtures::push_pull().unwrap(),
            true,
        ),
        (
            "mosfet cs n",
            mosfet::fixtures::common_source(MosfetModel::ClassAN).unwrap(),
            true,
        ),
        (
            "mosfet cs p",
            mosfet::fixtures::common_source(MosfetModel::ClassAP).unwrap(),
            true,
        ),
        (
            "mosfet clamp",
            mosfet::fixtures::body_clamp().unwrap(),
            true,
        ),
        ("set", xfmr::set_amp(false).unwrap(), true),
        ("set reversed", xfmr::set_amp(true).unwrap(), true),
    ];
    for (what, deck, same) in &decks {
        round_trip(what, deck, *same);
    }
    for (what, text) in [
        ("resonance", RESONANCE.to_string()),
        ("resonance halved", resonance_halved()),
        ("step trial", STEP_TRIAL.to_string()),
        ("note otl", OTL.to_string()),
    ] {
        let parsed = parse(&text).unwrap_or_else(|e| panic!("{what}: {e}"));
        round_trip(what, &parsed.deck, true);
    }
}
