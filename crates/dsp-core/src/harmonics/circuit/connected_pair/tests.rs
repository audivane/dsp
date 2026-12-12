use super::*;
mod set;

use crate::Complex64;
use crate::harmonics::circuit::{Amp as CircuitAmp, CircuitStage, HarmonicsCircuit};
use audivane_protocol::circuit::{
    LINE_STAGE_REFERENCE as LINE, MOSFET_FOLLOWER_REFERENCE as POWER, OTL_REFERENCE, circuit_preset,
};
use audivane_protocol::{
    CircuitModel, CircuitSolverRate, HARMONICS_LINE_PEAK_V, HarmonicsCircuitModel, HarmonicsConfig,
    HarmonicsDevice, HarmonicsInputJack, HarmonicsJackLevel, ImpedanceCurve, ImpedancePoint,
    LoadRef,
};

const RATE: f64 = 192_000.0;

fn speaker() -> LoadRef {
    LoadRef::Archetype {
        id: "ported_2way_8".into(),
    }
}

fn resistor(ohm: f64) -> LoadRef {
    LoadRef::Curve(ImpedanceCurve {
        name: format!("{ohm} ohm"),
        points: [20.0, 1_000.0, 20_000.0]
            .map(|hz| ImpedancePoint {
                hz,
                ohm,
                deg: Some(0.0),
            })
            .to_vec(),
    })
}

fn push_pull_circuit() -> HarmonicsCircuit {
    HarmonicsCircuit {
        solver_rate: CircuitSolverRate::Standard,
        line_input: Some(LINE),
        input_network: None,
        model: circuit_preset("mosfet_class_a_pp")
            .unwrap()
            .circuit
            .model
            .clone(),
    }
}

fn push_pull_wiring(attached: bool) -> HarmonicsConfig {
    let mut devices = Vec::new();
    if attached {
        devices.push(HarmonicsDevice::with_circuit(
            "preamp",
            HarmonicsCircuitModel {
                model: CircuitModel::LineStage(LINE),
                solver_rate: CircuitSolverRate::Standard,
                input_network: None,
            },
            HARMONICS_LINE_PEAK_V,
        ));
    }
    devices.push(HarmonicsDevice::with_circuit(
        "power",
        circuit_preset("mosfet_class_a_pp").unwrap().circuit.clone(),
        12.0,
    ));
    let load = HarmonicsInputJack {
        level: HarmonicsJackLevel::Speaker,
        impedance: speaker(),
        nominal_peak_v: 12.0,
        ..HarmonicsInputJack::line()
    };
    HarmonicsConfig::linear(devices, load, HARMONICS_LINE_PEAK_V)
}

fn push_pull_power() -> MosfetFollowerCircuit {
    let CircuitModel::MosfetFollower(power) =
        circuit_preset("mosfet_class_a_pp").unwrap().circuit.model
    else {
        unreachable!()
    };
    power
}

fn tone(mut amp: Amp, frequency: f64, drive: f64) -> (f64, [Complex64; 3]) {
    let n = (0.5 * RATE) as usize;
    let mut jack = Complex64::new(0.0, 0.0);
    let mut terminal = [Complex64::new(0.0, 0.0); 3];
    for i in 0..2 * n {
        let phi = TAU * frequency * i as f64 / RATE;
        let x = drive * phi.sin() * (i as f64 / (0.02 * RATE)).min(1.0);
        assert!(amp.tick(x, 1, ITER, 3 * ITER).0.is_some());
        if i >= n {
            let [tap, out] = amp.voltages();
            for (j, sum) in terminal.iter_mut().enumerate() {
                let (s, c) = (((j + 1) as f64) * phi).sin_cos();
                let projection = Complex64::new(s, c) * (2.0 / n as f64);
                *sum += out * projection;
                if j == 0 {
                    jack += tap * projection;
                }
            }
        }
    }
    (jack.norm(), terminal)
}

#[test]
fn loaded_tones_match_the_joint_electrical_reference() {
    // Physical peaks and phase-relative harmonics from a joint netlist solve.
    let cases = [
        (
            resistor(8.0),
            [
                (2.8226792, 12.7075798),
                (2.8248713, 12.7174381),
                (2.8230690, 12.6871242),
            ],
            [(-0.00136860, -0.00434324), (0.00136769, 0.00079171)],
        ),
        (
            speaker(),
            [
                (2.8226544, 12.7016258),
                (2.8248708, 12.7914720),
                (2.8230336, 12.6325919),
            ],
            [(-0.00435266, -0.00240244), (0.00060779, -0.00006149)],
        ),
    ];
    let mut reference_scale = None;
    for (spec, peaks, harmonics_1k) in cases {
        let load = Load::from_ref(&spec).unwrap();
        let amp = Amp::new(&LINE, &POWER, &load, RATE).unwrap();
        // Only the terminal simulation depends on the selected load.
        assert_eq!(amp.out_scale, *reference_scale.get_or_insert(amp.out_scale));
        for (frequency, (jack_peak, output_peak)) in
            [20.0, 1_000.0, 10_000.0].into_iter().zip(peaks)
        {
            let (jack, terminal) = tone(amp.clone(), frequency, 1.0);
            let fundamental = terminal[0];
            assert!(
                (jack - jack_peak).abs() < 5e-5,
                "{frequency} Hz jack: {jack}"
            );
            assert!(
                (fundamental.norm() - output_peak).abs() < 5e-4,
                "{frequency} Hz terminal: {fundamental}"
            );
            if frequency == 1_000.0 {
                assert_signed_harmonics(terminal, harmonics_1k);
            }
        }
    }
}

fn assert_signed_harmonics(terminal: [Complex64; 3], expected: [(f64, f64); 2]) {
    let fundamental = terminal[0];
    for (j, (re, im)) in expected.into_iter().enumerate() {
        let phase = -((j + 2) as f64) * fundamental.arg();
        let h = terminal[j + 1] * Complex64::from_polar(1.0, phase) / fundamental.norm();
        assert!(
            (h - Complex64::new(re, im)).norm() < 2e-5,
            "H{}: {h}",
            j + 2
        );
    }
}

// Physical 1 kHz peaks (jack, terminal) and relative complex H2/H3
// from the separately assembled circuit, at 0 and +12 dBFS.
type PushPullReference = [(f64, f64, [(f64, f64); 2]); 2];

#[test]
fn push_pull_matches_the_coupled_reference_into_a_resistor() {
    let load = Load::from_ref(&resistor(8.0)).unwrap();
    let amp = Amp::new(&LINE, &push_pull_power(), &load, RATE).unwrap();
    assert_push_pull_reference(
        amp,
        [
            (
                2.824856252,
                12.818037318,
                [(-0.00003405, -0.00024339), (0.00056919, 0.00139732)],
            ),
            (
                6.441416022,
                21.488238750,
                [(-0.00253028, -0.00933469), (0.28541745, 0.00123442)],
            ),
        ],
    );
}

#[test]
fn push_pull_matches_the_coupled_reference_into_a_speaker() {
    let load = Load::from_ref(&speaker()).unwrap();
    let amp = Amp::new(&LINE, &push_pull_power(), &load, RATE).unwrap();
    let resistor = Load::from_ref(&resistor(8.0)).unwrap();
    let resistive = Amp::new(&LINE, &push_pull_power(), &resistor, RATE).unwrap();
    assert_eq!(amp.out_scale, resistive.out_scale);
    assert_push_pull_reference(
        amp,
        [
            (
                2.824856288,
                12.882255682,
                [(0.00005199, -0.00029705), (0.00054857, 0.00125819)],
            ),
            (
                6.443152926,
                21.593638267,
                [(-0.00458458, -0.00913917), (0.28803729, -0.00969770)],
            ),
        ],
    );
}

fn assert_push_pull_reference(amp: Amp, rows: PushPullReference) {
    for (drive, (jack_peak, output_peak, signed)) in
        [1.0, 10f64.powf(12.0 / 20.0)].into_iter().zip(rows)
    {
        let (jack, terminal) = tone(amp.clone(), 1_000.0, drive);
        assert!((jack - jack_peak).abs() < 5e-5, "jack: {jack}");
        assert!(
            (terminal[0].norm() - output_peak).abs() < 5e-4,
            "terminal: {}",
            terminal[0]
        );
        assert_signed_harmonics(terminal, signed);
    }
}

#[test]
fn push_pull_plays_at_each_solver_tier() {
    let mut circuit = push_pull_circuit();
    for (tier, output, solver) in [
        (CircuitSolverRate::Standard, 48_000.0, 192_000.0),
        (CircuitSolverRate::High, 44_100.0, 352_800.0),
        (CircuitSolverRate::Highest, 48_000.0, 768_000.0),
    ] {
        circuit.solver_rate = tier;
        let mut stage =
            CircuitStage::new_wired(&circuit, &speaker(), None, None, output, 1, 1).unwrap();
        assert_eq!(stage.circuit_rate(), solver);
        let mut signal =
            std::array::from_fn::<_, 1024, _>(|i| 0.5 * (TAU * 1000.0 * i as f64 / output).sin());
        stage.process(&mut [&mut signal]);
        assert!(
            signal
                .iter()
                .all(|x| x.is_finite() && x.abs() <= stage.bound())
        );
        assert!(signal[512..].iter().any(|x| x.abs() > 0.4));
        let stats = stage.solve_stats();
        assert_eq!((stats.failed, stats.skipped, stats.resets), (0, 0, 0));
    }
}

#[test]
fn push_pull_spectrum_and_playback_follow_the_circuit_switch() {
    use crate::Stage;
    use crate::harmonics::{Harmonics, wiring_spectrum};
    use audivane_protocol::DitherKind;
    use audivane_protocol::ipc::HarmonicsSpectrumWord;

    let rate = 48_000.0;
    let config = push_pull_wiring(true);
    let detached = push_pull_wiring(false);
    let word = HarmonicsSpectrumWord {
        bits: 24,
        dither: DitherKind::Tpdf,
        source_bits: None,
        source_rate_hz: None,
    };
    let spec = |config| wiring_spectrum(config, rate, 1000.0, -6.0, &[], word).unwrap();
    let render = |config| {
        let mut stage = Harmonics::try_new(config, rate, 1).unwrap();
        let mut signal = std::array::from_fn::<_, 512, _>(|i| 0.5 * (TAU * i as f64 / 48.0).sin());
        stage.process(&mut [&mut signal]);
        signal
    };

    assert_ne!(render(&config), render(&detached));
    let attached = spec(&config);
    assert_ne!(attached.lines[0].wave, spec(&detached).lines[0].wave);

    let mut off = config.clone();
    off.enabled = false;
    assert_ne!(render(&config), render(&off));
}

#[test]
fn component_parameters_drive_the_shared_solve() {
    let line = LineStageCircuit {
        drive_v: LINE.drive_v * 0.5,
        ..LINE
    };
    let power = MosfetFollowerCircuit {
        rail: 24.0,
        source_ohm: 1.0,
        servo_tau: 2.0,
        ..POWER
    };
    assert!(Amp::supports(&line, &power));
    assert!(!Amp::supports(&OTL_REFERENCE, &power));
    let load = Load::from_ref(&resistor(8.0)).unwrap();
    let amp = Amp::new(&line, &power, &load, RATE).unwrap();
    let (jack, terminal) = tone(amp, 1_000.0, 1.0);
    assert!((jack - line.drive_v).abs() < 0.01, "{jack}");
    assert!((terminal[0].norm() - 12.7174381 * 0.5).abs() > 0.1);
}

#[test]
fn partial_substep_leaves_the_last_accepted_state_intact() {
    let load = Load::from_ref(&speaker()).unwrap();
    for power in [POWER, push_pull_power()] {
        check_partial_substep(Amp::new(&LINE, &power, &load, RATE).unwrap());
    }
}

fn check_partial_substep(mut amp: Amp) {
    let mut control = amp.clone();
    let mut trial = amp.clone();
    let volts = amp.in_scale * 4.0;

    let sub = &mut trial.subs[0];
    sub.dk.copy_state_from(&trial.full.dk);
    let (limit, ok) = sub.step(&mut trial.src, &mut trial.state, volts / 2.0, ITER);
    assert!(ok);

    let (used, ok) = amp.subs[0].step_from(
        &mut amp.full.dk,
        &mut amp.src,
        &mut amp.state,
        &mut amp.work,
        0.0,
        volts,
        2,
        ITER,
        limit,
    );
    assert_eq!((used, ok), (limit, false));
    for i in 0..256 {
        let x = (0.1 * i as f64).sin();
        assert_eq!(
            amp.tick(x, 1, ITER, 3 * ITER),
            control.tick(x, 1, ITER, 3 * ITER)
        );
        assert_eq!(amp.voltages(), control.voltages());
    }
}

#[test]
fn stage_split_preserves_channel_state_and_reset_returns_to_rest() {
    let stage =
        CircuitStage::new_wired(&push_pull_circuit(), &speaker(), None, None, 48_000.0, 2, 1)
            .unwrap();
    assert!(matches!(
        &stage.chans[0].solver.amp,
        CircuitAmp::ConnectedPair(_)
    ));
    let mut stereo = stage.clone();
    let signal = [
        std::array::from_fn::<_, 512, _>(|i| 4.0 * (0.1 * i as f64).sin()),
        std::array::from_fn::<_, 512, _>(|i| 0.1 * (0.6 * i as f64).sin()),
    ];
    let [mut left, mut right] = signal;
    stereo.process(&mut [&mut left, &mut right]);
    assert_ne!(left, right);

    let mut split = stereo.clone().split_channels();
    assert_eq!(split.len(), 2);
    let [mut left, mut right] = signal;
    stereo.process(&mut [&mut left, &mut right]);
    for ((channel, mut input), expected) in split.iter_mut().zip(signal).zip([left, right]) {
        channel.process(&mut [&mut input]);
        assert_eq!(input, expected);
    }

    stereo.reset();
    let [mut left, mut right] = signal;
    stereo.process(&mut [&mut left, &mut right]);
    let [mut fresh_left, mut fresh_right] = signal;
    stage
        .clone()
        .process(&mut [&mut fresh_left, &mut fresh_right]);
    assert_eq!([left, right], [fresh_left, fresh_right]);
}

#[test]
fn push_pull_retains_the_connection_guards() {
    let mut circuit = push_pull_circuit();
    circuit.validate().unwrap();
    let power = push_pull_power();
    for (line, power) in [
        (OTL_REFERENCE, power),
        (
            LINE,
            MosfetFollowerCircuit {
                output_coupling: OutputCoupling::Capacitor,
                ..power
            },
        ),
        (
            LINE,
            MosfetFollowerCircuit {
                supply: audivane_protocol::circuit::FollowerSupply {
                    regulated: false,
                    ..power.supply
                },
                ..power
            },
        ),
    ] {
        circuit.line_input = Some(line);
        circuit.model = CircuitModel::MosfetFollower(power);
        let err = circuit.validate().unwrap_err();
        assert!(err.contains("line_input"), "{err}");
        assert!(CircuitStage::new_wired(&circuit, &speaker(), None, None, 48_000.0, 1, 1).is_err());
    }
}
