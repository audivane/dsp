use crate::harmonics::{Harmonics, HarmonicsError};
use audivane_protocol::{CircuitSolverRate, harmonics_system};

fn class_ab(rate: CircuitSolverRate, output: f64) -> Result<Harmonics, HarmonicsError> {
    let mut config = harmonics_system("class_ab_ss_amp").unwrap().to_config();
    for circuit in config.active_circuits_mut() {
        circuit.solver_rate = rate;
    }
    Harmonics::try_new(&config, output, 2)
}

#[test]
fn the_class_ab_amp_refuses_tiers_below_its_floor() {
    let error = class_ab(CircuitSolverRate::Low, 48_000.0)
        .err()
        .unwrap()
        .to_string();
    assert!(error.contains("needs the Standard solver tier"), "{error}");
    assert!(error.contains("Approximation"), "{error}");
    // Match output below the Standard rate is refused too; at it, it runs.
    assert!(class_ab(CircuitSolverRate::Output, 48_000.0).is_err());
    assert!(class_ab(CircuitSolverRate::Output, 192_000.0).is_ok());
}

#[test]
fn the_floor_is_found_by_the_solver_rate_not_the_tier_name() {
    let at_solver_floor = |model: &audivane_protocol::CircuitModel, tier, output| {
        super::super::CircuitPolicy::of(model, tier, output).is_ok_and(|policy| policy.at_floor)
    };
    let model = |id| {
        let config = harmonics_system(id).unwrap().to_config();
        let mut circuits = config.devices.iter().filter_map(|d| match &d.kind {
            audivane_protocol::HarmonicsDeviceKind::Amplifier(amp) => {
                amp.circuit.as_ref().map(|c| c.model.clone())
            }
            _ => None,
        });
        circuits.next().unwrap()
    };
    let triode = model("set_amp");
    let model = model("class_ab_ss_amp");
    assert!(at_solver_floor(&model, CircuitSolverRate::Auto, 48_000.0));
    assert!(at_solver_floor(
        &model,
        CircuitSolverRate::Standard,
        44_100.0
    ));
    assert!(at_solver_floor(
        &model,
        CircuitSolverRate::Output,
        192_000.0
    ));
    assert!(at_solver_floor(
        &model,
        CircuitSolverRate::Output,
        176_400.0
    ));
    assert!(!at_solver_floor(
        &model,
        CircuitSolverRate::Output,
        384_000.0
    ));
    assert!(!at_solver_floor(&model, CircuitSolverRate::High, 48_000.0));
    assert!(!at_solver_floor(&triode, CircuitSolverRate::Low, 48_000.0));
}

#[test]
fn auto_and_reduced_run_the_class_ab_amp_at_its_floor() {
    for rate in [CircuitSolverRate::Auto, CircuitSolverRate::Reduced] {
        let stage = class_ab(rate, 48_000.0).unwrap();
        assert_eq!(stage.last_circuit().unwrap().circuit_rate(), 192_000.0);
    }
    let high = class_ab(CircuitSolverRate::High, 44_100.0).unwrap();
    assert_eq!(high.last_circuit().unwrap().circuit_rate(), 352_800.0);
}
