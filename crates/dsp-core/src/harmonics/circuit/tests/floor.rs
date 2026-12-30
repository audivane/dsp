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
fn auto_and_reduced_run_the_class_ab_amp_at_its_floor() {
    for rate in [CircuitSolverRate::Auto, CircuitSolverRate::Reduced] {
        let stage = class_ab(rate, 48_000.0).unwrap();
        assert_eq!(stage.last_circuit().unwrap().circuit_rate(), 192_000.0);
    }
    let high = class_ab(CircuitSolverRate::High, 44_100.0).unwrap();
    assert_eq!(high.last_circuit().unwrap().circuit_rate(), 352_800.0);
}
