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

/// Compare playback calibrated in actual secondary volts to the
/// corresponding native solver's primary-referred load waveform.
pub(in crate::harmonics::circuit) fn check_set_speaker_tap(
    mut config: audivane_protocol::HarmonicsConfig,
    input_v_peak: f64,
    turns: f64,
    mut primary_at: impl FnMut(f64) -> f64,
) {
    use crate::{Stage, harmonics::Harmonics};
    let rate = 192_000.0;
    let output_v_peak = 8.0;
    for device in &mut config.devices {
        match &mut device.kind {
            audivane_protocol::HarmonicsDeviceKind::Source => {
                device.outputs[0].nominal_peak_v = input_v_peak;
            }
            audivane_protocol::HarmonicsDeviceKind::Load { .. } => {
                device.inputs[0].nominal_peak_v = output_v_peak;
            }
            _ => {}
        }
    }
    let mut stage = Harmonics::try_new(&config, rate, 1).unwrap();
    let mut samples: Vec<_> = (0..(rate * 0.25) as usize)
        .map(|i| 0.01 * (std::f64::consts::TAU * 1000.0 * i as f64 / rate).sin())
        .collect();
    let reference: Vec<_> = samples
        .iter()
        .map(|&x| primary_at(x) / (turns * output_v_peak))
        .collect();
    stage.process(&mut [&mut samples]);
    let mut error = 0.0;
    let mut energy = 0.0;
    for (&actual, &expected) in samples.iter().zip(&reference).skip(samples.len() * 4 / 5) {
        error += (actual - expected).powi(2);
        energy += expected.powi(2);
    }
    assert!(energy > 1e-5, "silent reference");
    assert!(
        (error / energy).sqrt() < 0.002,
        "relative error {}",
        (error / energy).sqrt()
    );
}
