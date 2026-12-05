use audivane_dsp_core::Stage;
use audivane_dsp_core::harmonics::{Harmonics, validate_wiring_at, wiring_spectrum};
use audivane_protocol::ipc::{HarmonicsSpectrumTrace, HarmonicsSpectrumWord};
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

fn amp(id: &str, in_v: f64, out_v: f64) -> HarmonicsDevice {
    let mut device = line(id, in_v, out_v);
    device.outputs[0].level = HarmonicsJackLevel::Speaker;
    let HarmonicsDeviceKind::Amplifier(amp) = &mut device.kind else {
        unreachable!()
    };
    amp.approximation.as_mut().unwrap().output_network = Some(HarmonicsOutputNetwork {
        preset: None,
        nominal_ohm: 8.0,
        low_hz: None,
        feedback: None,
        high: None,
    });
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

#[test]
fn speaker_load_box_pads_into_the_receiving_input_impedance() {
    let power = amp("power", 1.0, 20.0);
    let mut pad = line("pad", 20.0, 1.0);
    pad.kind = HarmonicsDeviceKind::LoadBox { pad_db: 20.0 };
    pad.inputs[0] = speaker(20.0);
    pad.outputs[0].impedance_ohm = 100.0;
    let mut pre = line("pre", 1.0, 1.0);
    pre.inputs[0].impedance = LoadRef::Resistor { ohm: 100.0 };
    let config = HarmonicsConfig::linear(vec![power, pad, pre], line_input(), 1.0);
    assert!((sample(&config, 0.25) - 0.25).abs() < 1e-8);

    let direct = HarmonicsConfig::linear(
        vec![amp("power", 1.0, 20.0), line("pre", 1.0, 1.0)],
        line_input(),
        1.0,
    );
    assert!(
        direct
            .validate()
            .unwrap_err()
            .contains("incompatible jack levels")
    );
}

#[test]
fn section_response_cancels_for_an_ideal_amp() {
    let mut config = HarmonicsConfig::linear(vec![amp("power", 1.0, 20.0)], speaker(20.0), 1.0);
    let HarmonicsDeviceKind::Load { sections } = &mut config.devices.last_mut().unwrap().kind
    else {
        unreachable!()
    };
    sections[0].transfer = HarmonicsSectionTransfer::Response {
        points: [(20.0, -30.0), (1000.0, 0.0), (20_000.0, -12.0)]
            .map(|(hz, gain_db)| HarmonicsTransferPoint {
                hz,
                gain_db,
                phase_deg: None,
            })
            .to_vec(),
    };
    assert!((sample(&config, 0.6) - 0.6).abs() < 1e-8);
}

#[test]
fn future_stereo_biwire_round_trips_and_rejects_playback() {
    let mut config = HarmonicsConfig::linear(vec![amp("power", 1.0, 20.0)], speaker(20.0), 1.0);
    let load = config.devices.last_mut().unwrap();
    let mut tweeter = speaker(20.0);
    tweeter.id = "tweeter".into();
    load.inputs.push(tweeter);
    let HarmonicsDeviceKind::Load { sections } = &mut load.kind else {
        unreachable!()
    };
    sections.push(HarmonicsLoadSection {
        input: "tweeter".into(),
        transfer: HarmonicsSectionTransfer::Flat,
    });
    config.edges.push(edge("power", "out", "load", "tweeter"));
    assert_roundtrip_and_unsupported(config);

    // Four monoblocks round trip and are refused for playback too.
    {
        let mut config = HarmonicsConfig::blank();
        config.devices.pop();
        config.edges.pop();
        for (id, first) in [
            ("left-low", 0),
            ("right-low", 1),
            ("left-high", 0),
            ("right-high", 1),
        ] {
            let mut mono = amp(id, 1.0, 20.0);
            mono.channels = HarmonicsChannelSpan { first, count: 1 };
            config.devices.push(mono);
            config.edges.push(edge("crossover", id, id, "in"));
            config.edges.push(edge(id, "out", "load", id));
        }
        let ids = ["left-low", "right-low", "left-high", "right-high"];
        let mut crossover = line("crossover", 1.0, 1.0);
        crossover.outputs = ids
            .map(|id| HarmonicsOutputJack {
                id: id.into(),
                ..HarmonicsOutputJack::line()
            })
            .to_vec();
        crossover.kind = HarmonicsDeviceKind::Crossover {
            mode: HarmonicsCrossoverMode::Active,
            bands: ids
                .map(|id| HarmonicsCrossoverBand {
                    output: id.into(),
                    transfer: HarmonicsSectionTransfer::Flat,
                })
                .to_vec(),
        };
        config.devices.push(crossover);
        config.edges.push(edge("source", "out", "crossover", "in"));
        config.devices.push(HarmonicsDevice {
            id: "load".into(),
            channels: HarmonicsChannelSpan::STEREO,
            outputs: Vec::new(),
            inputs: ids
                .map(|id| HarmonicsInputJack {
                    id: id.into(),
                    ..speaker(20.0)
                })
                .to_vec(),
            kind: HarmonicsDeviceKind::Load {
                sections: ids
                    .map(|id| HarmonicsLoadSection {
                        input: id.into(),
                        transfer: HarmonicsSectionTransfer::Flat,
                    })
                    .to_vec(),
            },
        });
        assert_roundtrip_and_unsupported(config);
    }
}

fn assert_roundtrip_and_unsupported(config: HarmonicsConfig) {
    config.validate().unwrap();
    let wire = serde_json::to_value(&config).unwrap();
    let decoded: HarmonicsConfig = serde_json::from_value(wire).unwrap();
    assert_eq!(decoded, config);
    assert!(Harmonics::try_new(&decoded, RATE, 2).is_err());
}

#[test]
fn rejects_extreme_output_reference_and_unsafe_saved_circuit() {
    let mut config = HarmonicsConfig::linear(vec![amp("power", 1.0, 20.0)], speaker(0.01), 1.0);
    let err = Harmonics::try_new(&config, RATE, 1).unwrap_err();
    assert!(err.to_string().contains("exceed 60 dBFS"), "{err}");

    config = HarmonicsConfig::linear(vec![line("fit", 1.0, 1.0)], line_input(), 1.0);
    let HarmonicsDeviceKind::Amplifier(amp) = &mut config.devices[1].kind else {
        unreachable!()
    };
    amp.circuit = Some(Box::new(HarmonicsCircuitModel {
        model: CircuitModel::LineStage(circuit::LINE_STAGE_REFERENCE),
        solver_rate: CircuitSolverRate::High,
        input_network: None,
    }));
    config.enabled = false;
    assert!(validate_wiring_at(&config, 144_000.0).is_err());
}

#[test]
fn scope_traces_resolve_device_ids() {
    let config = HarmonicsConfig::linear(
        vec![line("first", 1.0, 2.0), line("second", 1.0, 2.0)],
        line_input(),
        1.0,
    );
    let spectrum = wiring_spectrum(
        &config,
        RATE,
        1000.0,
        -18.0,
        &[
            HarmonicsSpectrumTrace::Stage,
            HarmonicsSpectrumTrace::Device {
                device: "second".into(),
                isolated: false,
            },
            HarmonicsSpectrumTrace::Device {
                device: "second".into(),
                isolated: true,
            },
        ],
        HarmonicsSpectrumWord {
            bits: 24,
            dither: DitherKind::None,
        },
    )
    .unwrap();
    assert!((spectrum.lines[0].gain_db - 12.0412).abs() < 1e-3);
    assert!((spectrum.lines[1].gain_db - 6.0206).abs() < 1e-3);
    assert!(spectrum.lines[2].gain_db.abs() < 1e-3);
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
fn fitted_push_pull_stereo_channels_share_the_rail() {
    let mut device = amp("power", 1.0, 20.0);
    device.outputs[0].impedance_ohm = 2.0;
    let HarmonicsDeviceKind::Amplifier(amp) = &mut device.kind else {
        unreachable!()
    };
    let fit = amp.approximation.as_mut().unwrap();
    let mut layer = harmonics_preset("pp_pentode_feedback").unwrap().to_layer();
    let HarmonicsLayer::Chebyshev(curve) = &mut layer else {
        unreachable!()
    };
    curve
        .load_law
        .get_or_insert(HarmonicsLoadLaw::default())
        .supply_gain = Some(1.0);
    fit.layers = vec![layer];
    fit.pp_supply = Some(audivane_protocol::circuit::PP_TUBE_SUPPLY);
    let config = HarmonicsConfig::linear(vec![device], speaker(20.0), 1.0);
    assert_left_drive_moves_right_probe(&config);
}

#[test]
fn rectified_set_stereo_channels_share_the_rail() {
    let model = circuit_preset("se_triode_tube_clc")
        .unwrap()
        .circuit
        .model
        .clone();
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

#[test]
fn stock_wirings_build_for_stereo_playback() {
    for preset in harmonics_systems() {
        let render = matches!(
            preset.id.as_str(),
            "set_amp"
                | "set_amp_rectified"
                | "pp_amp"
                | "pp_triode_amp"
                | "class_ab_ss_amp"
                | "class_a_ss_amp"
                | "class_d_amp"
                | "tube_pre_ss_power"
                | "tube_output_stage"
                | "tube_otl_headphone"
                | "tape_then_tubes"
        );
        stock_wiring_builds(preset, render);
    }

    // The fitted set builds in its stock graph at both rate families.
    {
        let mut wiring = harmonics_system("set_amp").unwrap().to_config();
        let amp = wiring
            .devices
            .iter_mut()
            .find_map(|device| match &mut device.kind {
                HarmonicsDeviceKind::Amplifier(amp) => Some(amp),
                _ => None,
            })
            .unwrap();
        amp.active_model = HarmonicsModelKind::Approximation;
        for rate in [44_100.0, 96_000.0] {
            Harmonics::try_new(&wiring, rate, 2)
                .unwrap_or_else(|error| panic!("stock graph, {rate} Hz: {error}"));
        }
    }
}

#[cfg(feature = "qualification")]
#[test]
fn qualification_all_stock_wirings_build_for_stereo_playback() {
    // Every system builds natively and as its fitted Approximation; the
    // systems are independent, so they build side by side.
    let threads = std::env::var("AUDIVANE_CPUS")
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or_else(|| std::thread::available_parallelism().map_or(4, |n| n.get()))
        .clamp(1, harmonics_systems().len());
    let next = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| {
                let order = std::sync::atomic::Ordering::Relaxed;
                while let Some(preset) = harmonics_systems().get(next.fetch_add(1, order)) {
                    stock_wiring_builds(preset, true);
                }
            });
        }
    });
}

/// One stock system: it builds for stereo playback natively, its catalog
/// fits are current, and its fitted Approximation builds and plays.
fn stock_wiring_builds(preset: &HarmonicsSystem, render: bool) {
    let validate = |config| {
        audivane_dsp_core::harmonics::validate_wiring(config)
            .unwrap_or_else(|error| panic!("{}: {error}", preset.id));
    };
    validate(&preset.config);
    if render {
        Harmonics::try_new(&preset.config, RATE, 2)
            .unwrap_or_else(|error| panic!("{}: {error}", preset.id));
    }
    let mut fitted = preset.to_config();
    for device in &mut fitted.devices {
        let HarmonicsDeviceKind::Amplifier(amp) = &mut device.kind else {
            continue;
        };
        if amp.circuit.is_none() {
            continue;
        }
        let fit = amp
            .approximation
            .as_ref()
            .and_then(|fit| fit.circuit_fit.as_ref())
            .unwrap_or_else(|| panic!("missing catalog fit for {}/{}", preset.id, device.id));
        assert!(
            fit.accuracy.is_some(),
            "missing catalog accuracy for {}/{}",
            preset.id,
            device.id
        );
        assert_eq!(
            fit.source_hash,
            audivane_dsp_core::harmonics::fit::circuit_fit_hash(&preset.config, &device.id)
                .unwrap(),
            "stale catalog fit for {}/{}",
            preset.id,
            device.id
        );
        amp.active_model = HarmonicsModelKind::Approximation;
    }
    validate(&fitted);
    if render && fitted != preset.config {
        let mut approximation = Harmonics::try_new(&fitted, RATE, 2)
            .unwrap_or_else(|error| panic!("{}: {error}", preset.id));
        let mut left: Vec<_> = (0..4096)
            .map(|i| 0.1 * (std::f64::consts::TAU * 1000.0 * f64::from(i) / RATE).sin())
            .collect();
        let mut right = left.clone();
        approximation.process(&mut [&mut left, &mut right]);
        assert!(
            left.iter().chain(&right).all(|sample| sample.is_finite()),
            "{}",
            preset.id
        );
        assert!(
            left[2048..].iter().any(|sample| sample.abs() > 1e-5),
            "{}",
            preset.id
        );
    }
}

#[test]
fn unregulated_native_line_stage_and_otl_share_the_rail() {
    use audivane_protocol::circuit::{
        LINE_STAGE_REFERENCE, OTL_REFERENCE, SupplyFilter, SupplyKind,
    };
    for (reference, mains_hz, kind, filter) in [
        (
            LINE_STAGE_REFERENCE,
            Some(50.0),
            SupplyKind::TubeRectifier,
            SupplyFilter::ChokeInput,
        ),
        (
            LINE_STAGE_REFERENCE,
            None,
            SupplyKind::SiliconRectifier,
            SupplyFilter::CapacitorInput,
        ),
        (
            OTL_REFERENCE,
            Some(60.0),
            SupplyKind::TubeRectifier,
            SupplyFilter::CapacitorInput,
        ),
    ] {
        let mut model = reference;
        model.supply.kind = kind;
        model.supply.mains_hz = mains_hz;
        model.supply.filter = filter;
        let circuit = HarmonicsCircuitModel {
            model: CircuitModel::LineStage(model),
            solver_rate: CircuitSolverRate::Standard,
            input_network: None,
        };
        let (load, source) = if model.follower.is_some() {
            (
                HarmonicsInputJack {
                    impedance: LoadRef::Resistor { ohm: 300.0 },
                    ..speaker(6.0)
                },
                0.5,
            )
        } else {
            (HarmonicsInputJack::line(), 1.0)
        };
        let stage = HarmonicsDevice::with_circuit("line", circuit, load.nominal_peak_v);
        let config = HarmonicsConfig::linear(vec![stage], load, source);
        assert_left_drive_moves_right_probe(&config);
    }
}

#[test]
fn unregulated_mosfet_channels_share_both_rails() {
    use audivane_protocol::circuit::{FollowerTopology, MOSFET_FOLLOWER_REFERENCE};
    for (mains, topology) in [
        (None, FollowerTopology::SingleEnded),
        (Some(50.0), FollowerTopology::PushPull),
    ] {
        let mut model = MOSFET_FOLLOWER_REFERENCE;
        model.topology = topology;
        model.lambda = 0.008;
        model.supply.regulated = false;
        model.supply.mains_hz = mains;
        model.supply.series_ohm = 0.68;
        model.supply.winding_ohm = 0.35;
        let circuit = HarmonicsCircuitModel {
            model: CircuitModel::MosfetFollower(model),
            solver_rate: CircuitSolverRate::Standard,
            input_network: None,
        };
        let stage = HarmonicsDevice::with_circuit("power", circuit, 18.0);
        let config = HarmonicsConfig::linear(vec![stage], speaker(18.0), 3.3);
        assert_left_drive_moves_right_probe(&config);
    }
}

#[test]
fn circuit_fit_hash_tracks_the_parts_and_termination() {
    use audivane_dsp_core::harmonics::fit::circuit_fit_hash;

    let mut config = harmonics_system("tube_output_stage").unwrap().to_config();
    let id = "line_stage";
    let original = circuit_fit_hash(&config, id).unwrap();
    config.devices.reverse();
    assert_eq!(circuit_fit_hash(&config, id).unwrap(), original);

    let amp_device = config
        .devices
        .iter_mut()
        .find(|device| device.id == id)
        .unwrap();
    let HarmonicsDeviceKind::Amplifier(amp) = &mut amp_device.kind else {
        unreachable!()
    };
    amp.approximation = None;
    assert_eq!(circuit_fit_hash(&config, id).unwrap(), original);

    let source = config
        .devices
        .iter_mut()
        .find(|device| device.id == "source")
        .unwrap();
    source.outputs[0].nominal_peak_v *= 2.0;
    assert_ne!(circuit_fit_hash(&config, id).unwrap(), original);
    config
        .devices
        .iter_mut()
        .find(|device| device.id == "source")
        .unwrap()
        .outputs[0]
        .nominal_peak_v *= 0.5;

    let load = config
        .devices
        .iter_mut()
        .find(|device| device.id == "load")
        .unwrap();
    let previous = std::mem::replace(
        &mut load.inputs[0].impedance,
        LoadRef::Resistor { ohm: 47_000.0 },
    );
    assert_ne!(circuit_fit_hash(&config, id).unwrap(), original);
    config
        .devices
        .iter_mut()
        .find(|device| device.id == "load")
        .unwrap()
        .inputs[0]
        .impedance = previous;

    let edge = config
        .edges
        .iter_mut()
        .find(|edge| edge.from.device == id)
        .unwrap();
    edge.series_ohm = Some(1000.0);
    assert_ne!(circuit_fit_hash(&config, id).unwrap(), original);
    config
        .edges
        .iter_mut()
        .find(|edge| edge.from.device == id)
        .unwrap()
        .series_ohm = None;

    let amp_device = config
        .devices
        .iter_mut()
        .find(|device| device.id == id)
        .unwrap();
    let HarmonicsDeviceKind::Amplifier(amp) = &mut amp_device.kind else {
        unreachable!()
    };
    let CircuitModel::LineStage(circuit) = &mut amp.circuit.as_mut().unwrap().model else {
        unreachable!()
    };
    circuit.coupling_uf *= 2.0;
    assert_ne!(circuit_fit_hash(&config, id).unwrap(), original);
}

#[cfg(feature = "qualification")]
#[test]
fn refit_reaches_the_playback_voltage_above_a_small_jack_reference() {
    use audivane_dsp_core::harmonics::fit::fit_circuit;

    let mut config = harmonics_system("tube_output_stage").unwrap().to_config();
    let index = config
        .devices
        .iter()
        .position(|device| device.id == "line_stage")
        .unwrap();
    config.devices[index].inputs[0].nominal_peak_v = 0.025;
    let circuit = Harmonics::try_new(&config, RATE, 2).unwrap();
    let fit = fit_circuit(&config, "line_stage", |_| {}).unwrap();
    let full_scale = config.devices[0].outputs[0].nominal_peak_v
        * audivane_dsp_core::db_to_lin(config.devices[index].input_gain_db())
        / 0.025;
    let playback_db = audivane_dsp_core::lin_to_db(full_scale);
    assert!(playback_db > 12.0);
    assert!(fit.points.iter().any(|point| point.hz == 1000
        && point.level_db >= playback_db - 0.01
        && (point.circuit.gain_db - point.approximation.gain_db).abs() <= 0.5));

    let HarmonicsDeviceKind::Amplifier(amp) = &mut config.devices[index].kind else {
        unreachable!()
    };
    amp.approximation = Some(fit.approximation);
    amp.active_model = HarmonicsModelKind::Approximation;
    let approximation = Harmonics::try_new(&config, RATE, 2).unwrap();
    assert_eq!(circuit.measure_amp_clip_db(), None);
    assert_eq!(approximation.measure_amp_clip_db(), None);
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

#[test]
fn wired_fit_clips_above_its_input_jack_reference() {
    let HarmonicsLayer::Chebyshev(mut curve) =
        harmonics_preset("se_triode_high_mu").unwrap().to_layer()
    else {
        unreachable!()
    };
    curve.drive_db = -6.0;
    curve.levels_db.fill(None);
    curve.clip = Some(HarmonicsClip::for_device(ClipDevice::SolidState));
    let mut device = line("amplifier", 1.0, 1.0);
    let HarmonicsDeviceKind::Amplifier(amp) = &mut device.kind else {
        unreachable!()
    };
    let fit = amp.approximation.as_mut().unwrap();
    fit.layers = vec![HarmonicsLayer::Chebyshev(curve)];
    fit.circuit_fit = Some(HarmonicsFitCalibration {
        source_hash: "v2-test".into(),
        circuit_name: None,
        load_name: None,
        core_note: None,
        edited: false,
        gain: 1.0,
        source_ohm: 0.0,
        limitations: Vec::new(),
        accuracy: None,
        across_volume_clean: false,
        across_volume_overdrive: None,
    });
    let mut config = HarmonicsConfig::linear(vec![device], line_input(), 4.0);
    config.devices[0].outputs[0].impedance_ohm = 0.0;
    let stage = Harmonics::try_new(&config, RATE, 1).unwrap();
    let steady = |level| {
        let mut stage = stage.clone();
        let mut audio = [level / 4.0; 4096];
        stage.process(&mut [&mut audio]);
        audio[4095]
    };
    for level in [0.8, 1.6] {
        let actual = steady(level);
        assert!((actual - level).abs() < 1e-4, "{level}: {actual}");
    }
    let limited = steady(4.0);
    assert!((1.9..2.8).contains(&limited), "{limited}");
}

#[test]
fn feedback_power_amp_builds_at_each_solver_geometry() {
    assert_feedback_solver_rates("class_ab_ss_amp", &[1.0, 3.0, 8.0]);
}

#[test]
fn feedback_amp_with_tube_preamp_builds_at_each_solver_geometry() {
    assert_feedback_solver_rates("tube_pre_ss_power", &[1.0, 3.0, 8.0]);
}

#[cfg(feature = "qualification")]
#[test]
fn qualification_feedback_amp_presets_build_at_each_upsampling_ratio() {
    for id in ["class_ab_ss_amp", "tube_pre_ss_power"] {
        assert_feedback_solver_rates(id, &[1.0, 2.0, 3.0, 4.0, 8.0]);
    }
}

fn assert_feedback_solver_rates(id: &str, ratios: &[f64]) {
    let config = harmonics_system(id).unwrap().to_config();
    audivane_dsp_core::harmonics::validate_wiring(&config).unwrap();
    for native in [44_100.0, 48_000.0] {
        for &ratio in ratios {
            let output = native * ratio;
            let stage = Harmonics::try_new(&config, output, 2)
                .unwrap_or_else(|error| panic!("{id} at {output} Hz: {error}"));
            // Auto runs at the Standard floor: the lowest
            // integer-compatible rate at or above 176.4/192 kHz.
            let expected = native * if ratio == 3.0 { 6.0 } else { 4.0 };
            assert_eq!(stage.last_circuit().unwrap().circuit_rate(), expected);
        }
    }
}

#[test]
fn feedback_amp_input_bias_sets_the_preamp_load() {
    let render_rms = |bias, jack| {
        let mut config = harmonics_system("tube_pre_ss_power").unwrap().to_config();
        let power = config.devices.iter_mut().find(|d| d.id == "power").unwrap();
        let HarmonicsDeviceKind::Amplifier(amp) = &mut power.kind else {
            unreachable!();
        };
        let CircuitModel::SsFeedback(parts) = &mut amp.circuit.as_mut().unwrap().model else {
            unreachable!();
        };
        parts.input_bias_ohm = bias;
        power.inputs[0].impedance = LoadRef::Resistor { ohm: jack };
        let mut stage = Harmonics::try_new(&config, RATE, 2).unwrap();
        let mut left = [0.0; 128];
        let mut right = [0.0; 128];
        let mut sum = 0.0;
        for block in 0..60 {
            for (i, sample) in left.iter_mut().enumerate() {
                let n = (block * 128 + i) as f64;
                let ramp = 0.5 - 0.5 * (std::f64::consts::PI * (n / 480.0).min(1.0)).cos();
                *sample = 0.25 * ramp * (std::f64::consts::TAU * 1000.0 * n / RATE).sin();
            }
            right.copy_from_slice(&left);
            stage.process(&mut [&mut left, &mut right]);
            if block >= 30 {
                sum += left.iter().map(|v| v * v).sum::<f64>();
            }
        }
        (sum / (30.0 * left.len() as f64)).sqrt()
    };
    let standard = render_rms(10_000.0, 10_000.0);
    let edited = render_rms(100_000.0, 10_000.0);
    let matching = render_rms(100_000.0, 100_000.0);
    assert_eq!(
        edited, matching,
        "a stored jack value cannot load the preamp"
    );
    assert!((2.0..2.2).contains(&(edited / standard)));
}
