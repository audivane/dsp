use super::*;

#[path = "../../../../../../../test-support/callback_signal.rs"]
mod callback_signal;

const MODELS: [&str; 3] = [
    "se_triode_tube_clc",
    "pp_pentode_silicon",
    "pp_pentode_tube",
];

fn asymmetric(frames: usize, rate: f64) -> [Vec<f64>; 2] {
    let gain = 10f64.powf(12.0 / 20.0);
    (0..frames)
        .map(|i| {
            let (s, c) = (TAU * 1000.0 * i as f64 / rate).sin_cos();
            (s * gain, c / gain)
        })
        .unzip::<_, _, Vec<_>, Vec<_>>()
        .into()
}

fn process(stage: &mut CircuitStage, input: &[Vec<f64>; 2]) -> [Vec<f64>; 2] {
    let [mut l, mut r] = input.clone();
    for (a, b) in l.chunks_mut(131).zip(r.chunks_mut(131)) {
        stage.process(&mut [a, b]);
    }
    [l, r]
}

fn check_exchange(
    id: &str,
    tier: CircuitSolverRate,
    fresh: &CircuitStage,
    signal: &str,
    input: &[Vec<f64>; 2],
) {
    let mut synchronous = fresh.clone();
    synchronous.couple_every_sample();
    let want = process(&mut synchronous, input);
    for size in [1, 2, 4] {
        let mut stage = fresh.clone();
        // Also probe the rejected sizes and supplies without enabling
        // them for playback.
        let steps = stage.built.rest_rs.max_solver_steps(CHUNK);
        stage.chassis = Some(Box::new(Scheduler::new(
            &mut stage.chans[0].solver,
            steps,
            Coupling::Exchange {
                samples: size,
                joins: false,
            },
        )));
        let out = process(&mut stage, input);
        let mut peak = 0.0f64;
        let mut power = 0.0;
        for (a, b) in out.iter().flatten().zip(want.iter().flatten()) {
            if size == 1 {
                assert_eq!(a.to_bits(), b.to_bits(), "{id} {signal}");
            }
            let delta = (a - b).abs();
            peak = peak.max(delta);
            power += delta * delta;
        }
        let rms = (power / (2 * input[0].len()) as f64).sqrt();
        eprintln!(
            "{id} {signal} {tier:?} {size}: peak {:.2} rms {:.2} dBFS",
            20.0 * peak.log10(),
            20.0 * rms.log10()
        );
        assert!(rms.is_finite(), "{id} {tier:?} {signal} {size}");
        let stats = stage.solve_stats();
        assert_eq!(
            stats.failed + stats.skipped + stats.resets,
            0,
            "{id}: {stats:?}"
        );
        if matches!(fresh.policy.coupling, Coupling::Exchange {samples, ..} if samples == size) {
            let limit = if signal == "music" { -99.0 } else { -90.0 };
            assert!(20.0 * peak.log10() < limit, "{id} {tier:?} {signal}");
        }
        if size == 1 {
            assert_eq!(chassis_rail(&stage), chassis_rail(&synchronous));
            for (a, b) in stage.chans.iter().zip(&synchronous.chans) {
                assert_eq!(lane_bits(&a.solver), lane_bits(&b.solver));
            }
        }
    }
}

fn qualify(rate: f64, load: LoadRef, small: bool) {
    let left = callback_signal::music(rate, 12000);
    let right = callback_signal::quadrature(&left);
    let music = [left, right];
    let asymmetric = asymmetric(4800, rate);
    for id in MODELS.into_iter().chain(["se_triode_choke_input"]) {
        let mut model = preset(id);
        if small {
            match &mut model {
                CircuitModel::SeTriode(amp) => {
                    amp.supply.filter_uf = 10.0;
                    amp.supply.reservoir_uf = 10.0;
                }
                CircuitModel::PpPentode(amp) => {
                    amp.supply.filter_uf = 10.0;
                    amp.supply.reservoir_uf = 10.0;
                }
                _ => unreachable!(),
            }
        }
        let name = format!("{id} {rate} {load:?} small={small}");
        for tier in [CircuitSolverRate::Low, CircuitSolverRate::Standard] {
            let circuit = HarmonicsCircuit {
                solver_rate: tier,
                line_input: None,
                input_network: None,
                model: model.clone(),
            };
            let fresh = CircuitStage::new_wired(&circuit, &load, None, None, rate, 2, 2).unwrap();
            assert_eq!(fresh.splits_lanes(), !small, "{name} {tier:?}");
            if small {
                assert_eq!(fresh.policy.coupling, Coupling::EverySample);
            }
            check_exchange(&name, tier, &fresh, "music", &music);
            check_exchange(&name, tier, &fresh, "asymmetric", &asymmetric);
        }
    }
}

#[test]
fn exchange_accuracy() {
    qualify(RATE, LoadRef::Resistor { ohm: 8.0 }, false);
}

#[test]
fn reactive_exchange_accuracy() {
    qualify(
        44100.0,
        LoadRef::Archetype {
            id: "ported_2way_8".into(),
        },
        false,
    );
}

#[test]
fn smaller_capacitors() {
    qualify(
        44100.0,
        LoadRef::Archetype {
            id: "ported_2way_8".into(),
        },
        true,
    );
}

#[test]
fn below_low_uses_synchronous_coupling() {
    for id in MODELS {
        let circuit = HarmonicsCircuit {
            solver_rate: CircuitSolverRate::Output,
            line_input: None,
            input_network: None,
            model: preset(id),
        };
        let policy =
            super::super::super::policy::CircuitPolicy::resolve(&circuit, 2, RATE).unwrap();
        assert_eq!(policy.coupling, Coupling::EverySample);
        assert!(!policy.chassis_worker);
    }
}

#[test]
fn worker_replay_and_reset() {
    let input = asymmetric(1573, RATE * 4.0);
    for id in MODELS {
        let fresh = stereo_tube(preset(id), RATE * 4.0);
        let mut stage = fresh.clone();
        for lane in &mut stage.chans {
            lane.solver.credit = -40.0;
        }
        let want = render(stage.clone(), &input, 131, Mode::Inline);
        for mode in [
            Mode::Worker,
            Mode::Stalled,
            Mode::Hurried,
            Mode::HeldHandback,
        ] {
            let got = render(stage.clone(), &input, 131, mode);
            assert_same(id, &got, &want);
            assert_eq!(got.2 == 0, matches!(mode, Mode::Worker), "{id}");
        }
        process(&mut stage, &input);
        assert!(stage.solve_stats().skipped > 0);
        stage.reset();
        assert_eq!(
            process(&mut stage, &input),
            process(&mut fresh.clone(), &input),
            "{id}"
        );
    }
}

#[test]
fn rectified_edit_continues_a_partial_exchange() {
    let mut edited = stereo_tube(preset(MODELS[0]), RATE * 4.0);
    let mut playing = edited.clone();
    process(&mut playing, &asymmetric(1573, RATE * 4.0));
    assert_ne!(blocks(&playing).pos, 0);
    edited.inherit_rectified_state(&playing);
    assert_eq!(chassis_rail(&edited), chassis_rail(&playing));
    let input = signal(1024, RATE * 4.0, 0.3);
    assert_eq!(process(&mut edited, &input), process(&mut playing, &input));
}
