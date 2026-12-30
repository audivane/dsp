//! The stored form: protocol round trips over every fixture, the stable
//! model names, version refusal and the storage and playback contracts.

use super::*;
use crate::harmonics::circuit::custom::fixtures;

#[test]
fn another_version_and_broken_node_tables_are_refused() {
    let (circuit, jacks) = wire_from_deck(&fixtures::otl().unwrap()).unwrap();
    let build = |c: &CustomCircuit| deck_from_wire(c, &jacks.input, &jacks.output).map(drop);

    let mut c = circuit.clone();
    c.version = 2;
    assert_eq!(
        build(&c),
        Err(WireError::Version(CustomVersionError { found: 2 }))
    );
    assert_eq!(
        c.validate().unwrap_err(),
        "version: custom circuit version 2 requires expert"
    );

    let mut c = circuit.clone();
    c.nodes.push("spare".into());
    assert_eq!(
        build(&c),
        Err(WireError::UnusedNode {
            node: "spare".into()
        })
    );
    let mut c = circuit.clone();
    c.nodes.retain(|n| n != "fg");
    assert_eq!(build(&c), Err(WireError::UnknownNode { node: "fg".into() }));
    let mut c = circuit.clone();
    c.nodes.push("0".into());
    assert!(matches!(build(&c), Err(WireError::NodeList { .. })));
    let mut c = circuit.clone();
    c.nodes.push("g".into());
    assert!(matches!(build(&c), Err(WireError::NodeList { .. })));
    // Every builder rule still holds.
    let mut c = circuit.clone();
    if let CustomPart::Capacitor { farad, .. } = c.parts.last_mut().unwrap() {
        *farad = 2.0;
    }
    assert!(matches!(
        build(&c),
        Err(WireError::Build(BuildError::OutOfRange { .. }))
    ));
    let mut input = jacks.input.clone();
    input.impedance = LoadRef::Archetype {
        id: "headphone_dynamic_300".into(),
    };
    assert_eq!(
        deck_from_wire(&circuit, &input, &jacks.output).map(drop),
        Err(WireError::InputImpedance)
    );
}

#[test]
fn installing_a_deck_replaces_sensitivity_and_keeps_user_trim() {
    use audivane_protocol::{HarmonicsDevice, HarmonicsDeviceKind};
    let mut d = HarmonicsDevice::fitted_line("line", vec![]);
    let HarmonicsDeviceKind::Amplifier(a) = &mut d.kind else {
        unreachable!()
    };
    a.input_gain_db = 13.41;
    a.trim_db = -3.0;
    a.preset = Some("stock".into());
    let (circuit, jacks) = wire_from_deck(&fixtures::otl().unwrap()).unwrap();
    let mut previous = None;
    for _ in 0..2 {
        install(&mut d, circuit.clone(), &jacks).unwrap();
        let HarmonicsDeviceKind::Amplifier(a) = &d.kind else {
            unreachable!()
        };
        assert_eq!(a.input_gain_db, 0.);
        assert_eq!(a.trim_db, -3.);
        assert_eq!(a.preset, None);
        assert!(a.import_revision.is_some());
        assert_ne!(a.import_revision, previous);
        previous = a.import_revision.clone();
    }
}
