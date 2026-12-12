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
fn saved_match_output_below_the_floor_does_not_block_approximation_playback() {
    let mut config = harmonics_system("class_ab_ss_amp").unwrap().to_config();
    config.enabled = true;
    config.active_circuits_mut().next().unwrap().solver_rate = CircuitSolverRate::Output;
    assert!(Harmonics::try_new(&config, RATE, 2).is_err());

    let HarmonicsDeviceKind::Amplifier(amp) = &mut config.devices[1].kind else {
        unreachable!()
    };
    amp.active_model = HarmonicsModelKind::Approximation;
    let stage = Harmonics::try_new(&config, RATE, 2).unwrap();
    assert!(stage.last_circuit().is_none());
    assert!(
        validate_wiring_at(&config, RATE)
            .unwrap_err()
            .to_string()
            .contains("below its")
    );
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
            source_bits: None,
            source_rate_hz: None,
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

/// Every system's wiring and catalog fit validate; one per family (SET,
/// PP pentode, feedback solid state, tape into tubes) also builds in
/// stereo. `qualification` builds them all.
#[test]
fn stock_wirings_build_for_stereo_playback() {
    for preset in harmonics_systems() {
        let render = matches!(
            preset.id.as_str(),
            "set_amp" | "pp_amp" | "class_ab_ss_amp" | "tape_then_tubes"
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
        * audivane_dsp_core::math::db::db_to_lin(config.devices[index].input_gain_db())
        / 0.025;
    let playback_db = audivane_dsp_core::math::db::lin_to_db(full_scale);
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

/// Each solver geometry once: oversampled at x1, x6 at x3 and run below
/// the output rate at x8. Both feedback presets at every ratio and rate
/// family run under `qualification`.
#[test]
fn feedback_power_amp_builds_at_each_solver_geometry() {
    assert_feedback_solver_rates(
        "class_ab_ss_amp",
        &[(48_000.0, 1.0), (44_100.0, 3.0), (48_000.0, 8.0)],
    );
}

#[cfg(feature = "qualification")]
#[test]
fn qualification_feedback_amp_presets_build_at_each_upsampling_ratio() {
    for id in ["class_ab_ss_amp", "tube_pre_ss_power"] {
        let geometries: Vec<_> = [44_100.0, 48_000.0]
            .into_iter()
            .flat_map(|native| [1.0, 2.0, 3.0, 4.0, 8.0].map(|ratio| (native, ratio)))
            .collect();
        assert_feedback_solver_rates(id, &geometries);
    }
}

fn assert_feedback_solver_rates(id: &str, geometries: &[(f64, f64)]) {
    let config = harmonics_system(id).unwrap().to_config();
    audivane_dsp_core::harmonics::validate_wiring(&config).unwrap();
    for &(native, ratio) in geometries {
        let output = native * ratio;
        let stage = Harmonics::try_new(&config, output, 2)
            .unwrap_or_else(|error| panic!("{id} at {output} Hz: {error}"));
        // Auto runs at the Standard floor: the lowest
        // integer-compatible rate at or above 176.4/192 kHz.
        let expected = native * if ratio == 3.0 { 6.0 } else { 4.0 };
        assert_eq!(stage.last_circuit().unwrap().circuit_rate(), expected);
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

/// The fundamental and H3 amplitudes of a settled 1 kHz sine of peak `x`
/// at the device's input (in units of its 1 V jack), in the same units.
fn tone(stage: &Harmonics, source_v: f64, x: f64) -> (f64, f64) {
    let mut stage = stage.clone();
    let period = 48;
    let n = 100 * period;
    let mut audio: Vec<f64> = (0..2 * n)
        .map(|i| x / source_v * (std::f64::consts::TAU * i as f64 / period as f64).sin())
        .collect();
    for block in audio.chunks_mut(256) {
        stage.process(&mut [block]);
    }
    let tail = &audio[n..];
    let bin = |k: f64| {
        let (re, im) = tail
            .iter()
            .enumerate()
            .fold((0.0, 0.0), |(re, im), (i, y)| {
                let w = std::f64::consts::TAU * k * i as f64 / period as f64;
                (re + y * w.cos(), im + y * w.sin())
            });
        2.0 * re.hypot(im) / n as f64
    };
    (bin(1.0), bin(3.0))
}

#[test]
fn unfitted_layer_plays_its_clip_core_only_when_the_input_passes_its_edge() {
    // Drive -6 dB: the curve's own edge is at x = 1.995 (6 dB). The gate
    // allows 0.01 dB for rounding in the reach.
    let edge = |db: f64| 10f64.powf((6.0 + db) / 20.0);
    for (source_v, gain, core) in [
        (1.5, AmpGain::Unity, false),
        (edge(0.0), AmpGain::Unity, false),
        (edge(0.009), AmpGain::Unity, false),
        (edge(0.011), AmpGain::Unity, true),
        (4.0, AmpGain::Unity, true),
        // The gain switch moves the reach: 1.5 V at +6 dB passes the edge.
        (1.5, AmpGain::Plus6, true),
    ] {
        let frames = latency(&unfitted_layer(-6.0, source_v, gain));
        assert_eq!(frames > 0, core, "{source_v} V, {gain:?}: latency {frames}");
    }
    // A quiet Source keeps its level through the gain switch: 0.1 V at
    // +6 dB reaches 0.2 of a drive-0 curve's edge.
    assert_eq!(latency(&unfitted_layer(0.0, 0.1, AmpGain::Plus6)), 0);
    assert!(latency(&unfitted_layer(0.0, 0.8, AmpGain::Plus6)) > 0);
}

#[test]
fn unfitted_layer_clip_core_uses_the_default_clip_curve() {
    // The editor shows the default curve when none is stored: the gate
    // plays the core either way.
    let stored = unfitted_layer(0.0, 1.0, AmpGain::Plus6);
    let implicit = unfitted_layer_with(0.0, 1.0, AmpGain::Plus6, |amp| {
        let HarmonicsLayer::Chebyshev(curve) = &mut amp.approximation.as_mut().unwrap().layers[0]
        else {
            unreachable!()
        };
        curve.clip = None;
    });
    assert!(latency(&stored) > 0);
    assert_eq!(latency(&implicit), latency(&stored));
}

#[test]
fn unfitted_layer_reads_the_same_curve_in_the_bank_as_in_its_core() {
    // Reach 1.5 (inside the edge at 1.995): the bank, past full scale
    // reading the curve and then the clip curve. Reach 4: the clip core.
    let bank = Harmonics::try_new(&unfitted_layer(-6.0, 1.5, AmpGain::Unity), RATE, 1).unwrap();
    let core = Harmonics::try_new(&unfitted_layer(-6.0, 4.0, AmpGain::Unity), RATE, 1).unwrap();
    assert_eq!(bank.latency_frames(), 0);
    assert!(core.latency_frames() > 0);
    // Both sides of full scale (x = 1) and of the curve's edge (x = 1/d).
    for x in [0.9, 1.1, 1.8, 2.2] {
        let (f_bank, h_bank) = tone(&bank, 1.5, x);
        let (f_core, h_core) = tone(&core, 4.0, x);
        assert!(h_core > 1e-4 * x, "{x}: the curve has harmonics ({h_core})");
        assert!(
            (f_bank / f_core - 1.0).abs() < 0.02,
            "{x}: {f_bank} against {f_core}"
        );
        assert!(
            (h_bank / h_core - 1.0).abs() < 0.25,
            "{x}: H3 {h_bank} against {h_core}"
        );
    }
    // Past the edge it saturates: from x = 3 to 6 the output grows by
    // under a tenth of the input's growth.
    let grow = tone(&bank, 1.5, 6.0).0 - tone(&bank, 1.5, 3.0).0;
    assert!(grow < 0.1 * 3.0, "{grow}");
    // An over far past the reach (as from an upstream device) is held
    // near the clip, not passed at unity.
    let (held, _) = tone(&bank, 1.5, 4.0);
    assert!(held < 3.0, "{held}");
}

#[test]
fn a_picked_approximation_plays_its_own_input_gain() {
    // The device's gain (+12 dB, its circuit's) would take a drive-0 curve
    // 4x past its edge; the approximation's own gain puts it at the edge.
    let own = |gain: Option<f64>| {
        unfitted_layer_with(0.0, 1.0, AmpGain::Unity, |amp| {
            amp.input_gain_db = 12.0;
            amp.approximation.as_mut().unwrap().input_gain_db = gain;
        })
    };
    assert!(latency(&own(None)) > 0);
    assert_eq!(latency(&own(Some(0.0))), 0);
    let stage = Harmonics::try_new(&own(Some(0.0)), RATE, 1).unwrap();
    let (f, _) = tone(&stage, 1.0, 0.5);
    assert!((f - 0.5).abs() < 0.01, "{f}");
    // The circuit keeps the device's own gain.
    let HarmonicsDeviceKind::Amplifier(amp) = &own(Some(0.0)).devices[1].kind else {
        unreachable!()
    };
    assert_eq!(amp.input_gain_db_for(HarmonicsModelKind::Circuit), 12.0);
    assert_eq!(
        amp.input_gain_db_for(HarmonicsModelKind::Approximation),
        0.0
    );
    // Within the gain range, and never on a recording device.
    assert!(own(Some(41.0)).validate().is_err());
    let mut tape = harmonics_system("tape_mastering").unwrap().to_config();
    for device in &mut tape.devices {
        if let HarmonicsDeviceKind::Amplifier(amp) = &mut device.kind
            && let Some(fit) = &mut amp.approximation
        {
            fit.input_gain_db = Some(0.0);
        }
    }
    assert!(tape.validate().is_err());
}

#[test]
fn a_recording_over_full_scale_does_not_open_the_gate_after_the_source() {
    // Tape, then the power amp as an unfitted drive-0 curve whose input
    // sits exactly at the Source's full scale. The virtual DAC clips the
    // tape's output, so only the gain switch can take the curve past its
    // edge: +3 dB adds the clip core's latency, Gain 0 does not.
    let mut config = harmonics_system("tape_then_tubes").unwrap().to_config();
    config.enabled = true;
    let source_v = config.devices[0].outputs[0].nominal_peak_v;
    let power = config
        .devices
        .iter_mut()
        .find(|device| device.id == "power")
        .unwrap();
    power.inputs[0].nominal_peak_v = source_v;
    let HarmonicsDeviceKind::Amplifier(amp) = &mut power.kind else {
        unreachable!()
    };
    amp.input_gain_db = 0.0;
    amp.active_model = HarmonicsModelKind::Approximation;
    let fit = amp.approximation.as_mut().unwrap();
    fit.circuit_fit = None;
    fit.layers = vec![HarmonicsLayer::Chebyshev(triode_curve(0.0))];
    // No input high-pass: its gain on a sub-sonic step would take the
    // curve past its edge at any gain.
    fit.input_high_pass = None;
    let unity = latency(&config);
    config.amp_gain = AmpGain::Plus3;
    let plus3 = latency(&config);
    assert_eq!(plus3 - unity, 39, "{unity} -> {plus3}");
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

#[test]
fn the_circuit_fit_hash_does_not_follow_the_selected_model() {
    use audivane_dsp_core::harmonics::fit::circuit_fit_hash;
    use audivane_protocol::circuit::{LINE_STAGE_REFERENCE, MOSFET_FOLLOWER_REFERENCE};

    // A regulated line stage couples directly into a regulated MOSFET amp
    // at the circuit's own input gain (0 dB). The approximation's own
    // gain (-6 dB) must not uncouple them for the circuit's fit.
    let line_stage = HarmonicsDevice::with_circuit(
        "line",
        HarmonicsCircuitModel {
            model: CircuitModel::LineStage(LINE_STAGE_REFERENCE),
            solver_rate: CircuitSolverRate::Standard,
            input_network: None,
        },
        2.0,
    );
    let mut power = HarmonicsDevice::with_circuit(
        "power",
        HarmonicsCircuitModel {
            model: CircuitModel::MosfetFollower(MOSFET_FOLLOWER_REFERENCE),
            solver_rate: CircuitSolverRate::Standard,
            input_network: None,
        },
        18.0,
    );
    power.inputs[0].nominal_peak_v = 2.0;
    let HarmonicsDeviceKind::Amplifier(amp) = &mut power.kind else {
        unreachable!()
    };
    amp.approximation = Some(HarmonicsApproximation {
        layers: vec![HarmonicsLayer::Chebyshev(triode_curve(0.0))],
        output_network: Some(HarmonicsOutputNetwork {
            preset: None,
            nominal_ohm: 8.0,
            low_hz: None,
            feedback: None,
            high: None,
        }),
        pp_supply: None,
        circuit_fit: None,
        input_gain_db: Some(-6.0),
        input_high_pass: None,
    });
    let mut config = HarmonicsConfig::linear(vec![line_stage, power], speaker(18.0), 1.0);
    config.validate().unwrap();
    let hash = |config: &HarmonicsConfig, model| {
        let mut config = config.clone();
        let device = config.devices.iter_mut().find(|d| d.id == "power").unwrap();
        let HarmonicsDeviceKind::Amplifier(amp) = &mut device.kind else {
            unreachable!()
        };
        amp.active_model = model;
        circuit_fit_hash(&config, "power").unwrap()
    };
    let circuit = hash(&config, HarmonicsModelKind::Circuit);
    assert_eq!(hash(&config, HarmonicsModelKind::Approximation), circuit);
    // The circuit's own gain still counts.
    let device = config.devices.iter_mut().find(|d| d.id == "power").unwrap();
    let HarmonicsDeviceKind::Amplifier(amp) = &mut device.kind else {
        unreachable!()
    };
    amp.input_gain_db = -6.0;
    assert_ne!(hash(&config, HarmonicsModelKind::Circuit), circuit);
}

#[test]
fn wired_readout_refreshes_each_sweep_independently() {
    use audivane_dsp_core::harmonics::{ReadoutSweeps, wiring_readout};

    let config = HarmonicsConfig::linear(vec![line("pre", 1.0, 1.0)], line_input(), 1.0);
    let read = |hz, dbfs| {
        wiring_readout(
            &config,
            RATE,
            Some(ReadoutSweeps {
                level_sweep_hz: Some(hz),
                freq_sweep_dbfs: Some(dbfs),
            }),
        )
        .unwrap()
    };
    let first = read(1_000.0, -18.0);
    let moved = read(400.0, -18.0);
    assert_eq!(moved.sweep[0].freq_hz, 400.0);
    assert_eq!(moved.freq_sweep, first.freq_sweep);
    let next = read(400.0, -6.0);
    assert_eq!(next.freq_sweep[0].input_dbfs, -6.0);
    assert_eq!(next.sweep, moved.sweep);
    assert_eq!(next.points, first.points);
    let off = wiring_readout(&config, RATE, None).unwrap();
    assert!(off.sweep.is_empty() && off.freq_sweep.is_empty());
    let defaults = wiring_readout(&config, RATE, Some(ReadoutSweeps::default())).unwrap();
    assert_eq!(defaults.sweep.len(), 2 * first.sweep.len());
    assert_eq!(defaults.freq_sweep.len(), 2 * first.freq_sweep.len());
}

#[test]
fn the_readout_lists_a_clip_core_the_wiring_opens() {
    use audivane_dsp_core::harmonics::wiring_readout;

    let mut config = harmonics_system("class_d_amp").unwrap().to_config();
    config.enabled = true;
    assert!(
        wiring_readout(&config, RATE, None)
            .unwrap()
            .clipping
            .is_empty()
    );
    config.amp_gain = AmpGain::Plus6;
    let clipping = wiring_readout(&config, RATE, None).unwrap().clipping;
    assert_eq!(clipping.len(), 1, "{clipping:?}");
    assert_eq!(clipping[0].latency_frames, 39);
    assert!(clipping[0].onset_dbfs > 0.0, "{clipping:?}");
}

/// The clip-core choice counts an approximation's input high-pass, which
/// plays ahead of its curve and can take a sub-sonic step up to twice as
/// far (review: a line approximation at -3 dB curve drive reached about
/// 1.98x nominal after the filter, past its 1.41x edge, yet played its
/// static curve). It plays the wired clip core, as the readout lists it.
#[test]
fn the_clip_core_choice_counts_the_input_high_pass() {
    use audivane_dsp_core::harmonics::wiring_readout;

    let mut config = harmonics_system("tube_output_stage").unwrap().to_config();
    config.enabled = true;
    config.volume_db = Some(0.0);
    config.amp_protection = AmpProtection::Off;
    for device in &mut config.devices {
        if let HarmonicsDeviceKind::Amplifier(amp) = &mut device.kind {
            amp.active_model = HarmonicsModelKind::Approximation;
            let fit = amp.approximation.as_mut().unwrap();
            assert!(fit.input_high_pass.is_some());
            fit.circuit_fit = None;
            let HarmonicsLayer::Chebyshev(curve) = &mut fit.layers[0] else {
                unreachable!()
            };
            curve.drive_db = -3.0;
            curve.clip = None;
        }
    }
    let stage = Harmonics::try_new(&config, RATE, 1).unwrap();
    assert!(stage.latency_frames() > 0, "plays its clip core");
    let clipping = wiring_readout(&config, RATE, None).unwrap().clipping;
    assert_eq!(clipping.len(), 1, "{clipping:?}");
    assert_eq!(clipping[0].latency_frames as usize, stage.latency_frames());

    // Without the high-pass its reach stays inside the edge: the static
    // curve, no latency.
    for device in &mut config.devices {
        if let HarmonicsDeviceKind::Amplifier(amp) = &mut device.kind {
            amp.approximation.as_mut().unwrap().input_high_pass = None;
        }
    }
    assert_eq!(
        Harmonics::try_new(&config, RATE, 1)
            .unwrap()
            .latency_frames(),
        0
    );
}
