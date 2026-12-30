use audivane_dsp_core::Stage;
use audivane_dsp_core::harmonics::Harmonics;
use audivane_protocol::*;

const RATE: f64 = 48_000.0;
const VOLTS: f64 = 1.0;

fn line_input() -> HarmonicsInputJack {
    HarmonicsInputJack {
        nominal_peak_v: VOLTS,
        ..HarmonicsInputJack::line()
    }
}

fn line(id: &str, in_v: f64, out_v: f64) -> HarmonicsDevice {
    let mut device = HarmonicsDevice::fitted_line(id, Vec::new());
    device.inputs[0].nominal_peak_v = in_v;
    device.outputs[0].nominal_peak_v = out_v;
    device
}

fn speaker(in_v: f64) -> HarmonicsInputJack {
    HarmonicsInputJack {
        level: HarmonicsJackLevel::Speaker,
        impedance: LoadRef::Resistor { ohm: 8.0 },
        nominal_peak_v: in_v,
        ..HarmonicsInputJack::line()
    }
}

fn edge(from: &str, out: &str, to: &str, input: &str) -> HarmonicsEdge {
    HarmonicsEdge {
        from: HarmonicsJackRef {
            device: from.into(),
            jack: out.into(),
        },
        to: HarmonicsJackRef {
            device: to.into(),
            jack: input.into(),
        },
        series_ohm: None,
    }
}

fn sample(config: &HarmonicsConfig, x: f64) -> f64 {
    let mut stage = Harmonics::try_new(config, RATE, 1).unwrap();
    let mut signal = [x];
    stage.process(&mut [&mut signal]);
    signal[0]
}

#[test]
fn follows_edges_and_passes_loaded_volts() {
    let first = line("first", 2.0, 8.0);
    let mut second = line("second", 10.0, 2.0);
    second.inputs[0].impedance = LoadRef::Resistor { ohm: 100_000.0 };
    let mut config = HarmonicsConfig::linear(vec![first, second], line_input(), 2.0);
    let cable = config
        .edges
        .iter_mut()
        .find(|edge| edge.from.device == "first")
        .unwrap();
    cable.series_ohm = Some(300_000.0);
    config.devices.reverse();
    config.edges.reverse();
    // Source 2 V, first output 8 V, 2 V after the line pad, then 0.4 V out.
    assert!((sample(&config, 0.5) - 0.2).abs() < 1e-12);
}

fn fixed_probe(config: &HarmonicsConfig, left_level: f64) -> Vec<f64> {
    let stage = Harmonics::try_new(config, RATE, 2).unwrap();
    let mut stage = stage.clone();
    assert!(stage.split_channels().is_empty());
    let frames = (RATE / 4.0) as usize;
    let mut left: Vec<_> = (0..frames)
        .map(|i| left_level * (std::f64::consts::TAU * 151.0 * i as f64 / RATE).sin())
        .collect();
    let mut right: Vec<_> = (0..frames)
        .map(|i| 0.22 * (std::f64::consts::TAU * 997.0 * i as f64 / RATE).sin())
        .collect();
    for (l, r) in left.chunks_mut(193).zip(right.chunks_mut(193)) {
        stage.process(&mut [l, r]);
    }
    right
}

fn assert_left_drive_moves_right_probe(config: &HarmonicsConfig) {
    let quiet = fixed_probe(config, 0.0);
    let driven = fixed_probe(config, 0.9);
    let delta = quiet
        .iter()
        .zip(&driven)
        .skip(1024)
        .map(|(quiet, driven)| (quiet - driven).abs())
        .fold(0.0, f64::max);
    assert!(quiet.iter().chain(&driven).all(|sample| sample.is_finite()));
    assert!(delta > 1.0e-5, "right-channel difference was {delta}");
}

#[test]
fn native_push_pull_stereo_channels_share_the_rail() {
    use audivane_protocol::circuit::{
        PP_OUTPUT_TRANSFORMER, PP_SILICON_SUPPLY, PP_TRIODE_REFERENCE,
    };
    for model in [
        CircuitModel::PpPentode(PpPentodeCircuit {
            dual_mono: false,
            supply: PP_SILICON_SUPPLY,
            transformer: PP_OUTPUT_TRANSFORMER,
            screen_feed_ohm: 2200.0,
        }),
        CircuitModel::PpTriode(PP_TRIODE_REFERENCE),
    ] {
        let amp = HarmonicsDevice::with_circuit(
            "power",
            HarmonicsCircuitModel {
                model,
                solver_rate: CircuitSolverRate::Standard,
                input_network: None,
            },
            20.0,
        );
        let config = HarmonicsConfig::linear(vec![amp], speaker(20.0), 2.5);
        assert_left_drive_moves_right_probe(&config);
    }
}

#[test]
fn fitted_calibration_preserves_polarity_and_bounds_loaded_gain() {
    let mut device = line("amplifier", 1.0, 1.0);
    let HarmonicsDeviceKind::Amplifier(amp) = &mut device.kind else {
        unreachable!()
    };
    amp.approximation.as_mut().unwrap().circuit_fit = Some(HarmonicsFitCalibration {
        source_hash: "v1-test".into(),
        circuit_name: None,
        load_name: None,
        core_note: None,
        edited: false,
        gain: -2.0,
        source_ohm: 1000.0,
        limitations: Vec::new(),
        accuracy: None,
        across_volume_clean: false,
        across_volume_overdrive: None,
    });
    let mut input = line_input();
    input.impedance = LoadRef::Resistor { ohm: 1000.0 };
    let config = HarmonicsConfig::linear(vec![device], input, 1.0);
    let mut stage = Harmonics::try_new(&config, RATE, 1).unwrap();
    let small = [0.1];
    let mut signal = small;
    stage.process(&mut [&mut signal]);
    assert!((signal[0] + small[0]).abs() < 1e-4, "{signal:?}");
    assert!(stage.peak_gain_db().abs() < 0.01);
    assert!(stage.small_signal_gain_db().abs() < 0.01);
}

/// One unfitted approximation with the se_triode_high_mu curve (its
/// harmonics kept) at `drive_db` (its edge at `1 / d`), clipping like a
/// solid-state device, input and output jacks at 1 V, after a Source at
/// `source_v`: its input reaches `source_v` times the gain switch.
fn unfitted_layer(drive_db: f64, source_v: f64, gain: AmpGain) -> HarmonicsConfig {
    unfitted_layer_with(drive_db, source_v, gain, |_| {})
}

fn unfitted_layer_with(
    drive_db: f64,
    source_v: f64,
    gain: AmpGain,
    edit: impl FnOnce(&mut HarmonicsAmplifier),
) -> HarmonicsConfig {
    let mut device = line("amplifier", 1.0, 1.0);
    let HarmonicsDeviceKind::Amplifier(amp) = &mut device.kind else {
        unreachable!()
    };
    let fit = amp.approximation.as_mut().unwrap();
    fit.layers = vec![HarmonicsLayer::Chebyshev(triode_curve(drive_db))];
    assert!(fit.circuit_fit.is_none());
    edit(amp);
    let mut config = HarmonicsConfig::linear(vec![device], line_input(), source_v);
    config.devices[0].outputs[0].impedance_ohm = 0.0;
    config.amp_gain = gain;
    config
}

fn triode_curve(drive_db: f64) -> ChebyshevLayer {
    let HarmonicsLayer::Chebyshev(mut curve) =
        harmonics_preset("se_triode_high_mu").unwrap().to_layer()
    else {
        unreachable!()
    };
    curve.enabled = true;
    curve.drive_db = drive_db;
    curve.clip = Some(HarmonicsClip::for_device(ClipDevice::SolidState));
    assert!(curve.levels_db.iter().flatten().count() >= 2, "{curve:?}");
    curve
}

fn latency(config: &HarmonicsConfig) -> usize {
    Harmonics::try_new(config, RATE, 1)
        .unwrap()
        .latency_frames()
}

#[test]
fn a_bypassed_preamp_keeps_a_quiet_source_quiet() {
    // 0.1 V at +6 dB through a preamp whose curve is at 0%, into a
    // drive-0 curve on a 0.5 V input: 0.4 of its edge. Taken as full scale
    // at the preamp, it would be twice past it.
    let mut preamp = line("preamp", 1.0, 1.0);
    let HarmonicsDeviceKind::Amplifier(amp) = &mut preamp.kind else {
        unreachable!()
    };
    let mut bypassed = triode_curve(0.0);
    bypassed.amount = 0.0;
    amp.approximation.as_mut().unwrap().layers = vec![HarmonicsLayer::Chebyshev(bypassed)];
    let mut config = unfitted_layer(0.0, 0.1, AmpGain::Plus6);
    config.devices[1].inputs[0].nominal_peak_v = 0.5;
    config.devices.insert(1, preamp);
    config.edges = Vec::new();
    let devices = config.devices.clone();
    for pair in devices.windows(2) {
        config.edges.push(edge(
            &pair[0].id,
            &pair[0].outputs[0].id,
            &pair[1].id,
            &pair[1].inputs[0].id,
        ));
    }
    assert_eq!(latency(&config), 0);
    // A louder Source still passes the edge through it.
    config.devices[0].outputs[0].nominal_peak_v = 0.4;
    assert!(latency(&config) > 0);
}
