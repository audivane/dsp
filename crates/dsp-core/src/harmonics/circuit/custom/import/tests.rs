//! Import: a draft's diagnostics, gate refusals with their lines, the
//! rate floor and the reply's shape.

use super::*;
use crate::harmonics::circuit::custom::text::tests::OTL;
use audivane_protocol::HarmonicsJackLevel;

/// A cancel flag never set.
static GO: AtomicBool = AtomicBool::new(false);

#[test]
fn the_note_example_imports_into_an_admitted_draft() {
    let draft = import(
        OTL,
        solver_rate(48_000.0, CircuitSolverRate::Standard),
        |level| {
            assert_eq!(level, OutputLevel::Speaker);
            terminal_load(&LoadRef::Archetype {
                id: "headphone_dynamic_300".into(),
            })
        },
        &GO,
    );
    assert!(draft.diagnostics.is_empty(), "{:?}", draft.diagnostics);
    let wire = draft.to_wire();
    assert!(
        matches!(wire.gate, CustomGate::Admitted { solver_rate_hz, .. } if solver_rate_hz == 192_000.0)
    );
    let input = wire.input.unwrap();
    assert_eq!(input.impedance, LoadRef::Resistor { ohm: 100e3 });
    assert_eq!(input.nominal_peak_v, 0.24);
    let output = wire.output.unwrap();
    assert_eq!(output.level, HarmonicsJackLevel::Speaker);
    assert_eq!(output.nominal_peak_v, 6.0);
    assert_eq!(wire.circuit.unwrap().parts.len(), 10);
}

#[test]
fn large_headphone_deck_cannot_enter_either_fixed_size_kernel_entry() {
    use crate::harmonics::circuit::custom as c;
    let src =
        include_str!("../../../../../../protocol/catalog/circuits/complementary-headphone.txt");
    assert!(c::parse(src).is_err());
    let deck = c::text::parse_offline(src).unwrap().deck;
    assert_eq!(deck.ports(), 28);
    let load = c::TerminalLoad::Resistor(300.);
    assert!(matches!(
        c::compile(&deck, &load, 192000.),
        Err(c::Reject::OfflineOnly)
    ));
    assert!(matches!(
        c::admit(&deck, &load, 192000.),
        Err(c::Reject::OfflineOnly)
    ));
    for rate in [44100., 48000.] {
        let mut renderer = c::offline::Renderer::new(&deck, &load, rate, &|| false).unwrap();
        let offset = renderer.tick(0.).unwrap();
        assert!(offset.abs() < 0.05, "{offset}");
        let mut peak = 0.0f64;
        for i in 0..256 {
            let input = 0.1 * (std::f64::consts::TAU * i as f64 * 1000. / rate).sin();
            peak = peak.max((renderer.tick(input).unwrap() - offset).abs());
        }
        assert!((0.1..0.6).contains(&peak), "{peak}");
    }
}
