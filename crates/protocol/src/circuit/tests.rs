use super::*;

#[test]
fn presets_validate_and_round_trip() {
    for p in circuit_presets() {
        p.circuit
            .validate()
            .unwrap_or_else(|e| panic!("{}: {e}", p.id));
        let value = serde_json::to_value(p).unwrap();
        let circuit = &value["circuit"];
        let keys = circuit.as_object().unwrap().keys();
        assert!(
            keys.into_iter()
                .all(|key| matches!(key.as_str(), "model" | "solver_rate" | "input_network")),
            "{value}"
        );
        let back: crate::HarmonicsCircuitModel = serde_json::from_value(circuit.clone()).unwrap();
        assert_eq!(back, p.circuit, "{value}");
    }
}

#[test]
fn an_out_of_range_follower_field_is_named() {
    let mut c = MOSFET_FOLLOWER_REFERENCE;
    c.servo_tau = 0.0;
    let h = crate::HarmonicsCircuitModel {
        input_network: None,
        solver_rate: Default::default(),
        model: CircuitModel::MosfetFollower(c),
    };
    let e = h.validate().unwrap_err();
    assert!(e.starts_with("model.servo_tau"), "{e}");
}

#[test]
fn out_of_range_fields_are_named() {
    let mut c = SE_TRIODE_REFERENCE;
    c.transformer.gap_share = 0.0;
    let h = crate::HarmonicsCircuitModel {
        input_network: None,
        solver_rate: Default::default(),
        model: CircuitModel::SeTriode(c),
    };
    let e = h.validate().unwrap_err();
    assert!(e.starts_with("model.transformer.gap_share"), "{e}");
}
