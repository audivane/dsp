use super::super::*;
use crate::harmonics::circuit::line_stage;
use crate::harmonics::output_stage::Load;
use audivane_protocol::circuit::{LINE_STAGE_REFERENCE, LineLoad};

#[test]
fn voltage_references_recover_signed_loaded_gain() {
    let load = Load::from_ref(&LoadRef::Archetype {
        id: "ported_2way_8".into(),
    })
    .unwrap();
    let volts = |ohm| {
        let config = audivane_protocol::circuit::LineStageCircuit {
            load: LineLoad::Resistor { ohm },
            ..LINE_STAGE_REFERENCE
        };
        let amp = Amp::LineStage(Box::new(
            line_stage::Amp::new(&config, &load, 192_000.0).unwrap(),
        ));
        let scale = Calibration::new(&amp, Some(2.0), Some(4.0));
        scale.input * scale.output
    };
    let high_load = volts(100_000.0);
    let low_load = volts(1_000.0);
    assert!(
        high_load < low_load && low_load < 0.0,
        "{high_load} {low_load}"
    );
    assert!(
        high_load.abs() > 2.0 * low_load.abs(),
        "{high_load} {low_load}"
    );
}
