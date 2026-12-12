use super::super::*;
use audivane_protocol::circuit::{CircuitSupply, SE_TRIODE_CANCEL};
use audivane_protocol::{ImpedanceCurve, ImpedancePoint, LoadRef};
use std::f64::consts::TAU;

fn resistor() -> Load {
    Load::new(&ImpedanceCurve {
        name: "8 ohm resistor".into(),
        points: [20., 1000., 20_000.]
            .map(|hz| ImpedancePoint {
                hz,
                ohm: 8.0,
                deg: Some(0.0),
            })
            .into(),
    })
}

#[test]
fn partitioned_b_plus_follows_both_directions_against_the_coupled_circuit() {
    assert_partitioned_b_plus_matches_coupled(false);
}

#[cfg(feature = "qualification")]
#[test]
fn qualification_partitioned_b_plus_matches_coupled_across_loads_and_drives() {
    assert_partitioned_b_plus_matches_coupled(true);
}

fn assert_partitioned_b_plus_matches_coupled(full_matrix: bool) {
    // Compare numerical partitions of the original bench. The stock
    // catalog can change parts without changing the test's load cases.
    let clc = SeTriodeCircuit {
        supply: CircuitSupply {
            kind: SupplyKind::TubeRectifier,
            mains_hz: Some(50.0),
            ..SE_TRIODE_REFERENCE.supply
        },
        ..SE_TRIODE_REFERENCE
    };
    let resistive_driver = SeTriodeCircuit {
        supply: clc.supply,
        ..SE_TRIODE_CANCEL
    };
    let ported = Load::from_ref(&LoadRef::Archetype {
        id: "ported_2way_8".into(),
    })
    .unwrap();

    for (name, c, load, rate) in [
        ("CCS, ported", clc, ported.clone(), 192_000.),
        ("CCS, resistive load", clc, resistor(), 176_400.),
        (
            "Resistor-fed, ported",
            resistive_driver,
            ported.clone(),
            96_000.,
        ),
        (
            "Choke input",
            SeTriodeCircuit {
                supply: CircuitSupply {
                    kind: SupplyKind::SiliconRectifier,
                    filter: SupplyFilter::ChokeInput,
                    mains_hz: Some(60.0),
                    ..clc.supply
                },
                ..clc
            },
            ported.clone(),
            192_000.,
        ),
        (
            "Cathode bias",
            SeTriodeCircuit {
                bias: CircuitBias::Cathode,
                ..clc
            },
            ported.clone(),
            192_000.,
        ),
    ] {
        if !full_matrix && name != "CCS, ported" {
            continue;
        }
        let mut coupled = Amp::new(&c, &load, rate).unwrap();
        let mut partitioned = Amp::new_shared_rail(&c, &load, rate).unwrap();
        assert!((coupled.vals.e_src - partitioned.vals.e_src).abs() < 0.15);
        // Compare the discretizations with identical line voltage, phase
        // and input volts. The separate production calibrations are tested
        // through the stage's normalized public playback path.
        partitioned.vals.e_src = coupled.vals.e_src;
        partitioned.mains_ph = coupled.mains_ph;
        // Both warmups include an integer number of mains periods.
        let warmup = if full_matrix { 1.5 } else { 0.6 };
        for _ in 0..(warmup * rate) as usize {
            assert!(coupled.step_raw(0.0, 32));
            assert!(partitioned.step_raw(0.0, 32));
        }
        // A 300 ms tone from 50 ms, the receiver's draw over its last
        // 150 ms. The idle partitioned rail is one trajectory for all tones.
        let n = (0.4 * rate).round() as usize;
        let mut rest = partitioned.clone();
        let idle: Vec<f64> = (0..n)
            .map(|_| {
                assert!(rest.step_raw(0.0, 32));
                rest.rail.unwrap().supply.state.b_plus
            })
            .collect();
        let mut overall_min = f64::INFINITY;
        let mut overall_max = f64::NEG_INFINITY;
        let tones: &[(f64, f64)] = if full_matrix {
            &[(20., 0.), (73., 12.), (20., 18.), (1000., 0.), (1000., 18.)]
        } else {
            &[(20., 18.), (1000., 18.)]
        };
        for &(hz, db) in tones {
            let mut full = coupled.clone();
            let mut split = partitioned.clone();
            let mut max_v = 0.0_f64;
            let mut max_delta = 0.0_f64;
            let mut errors_sq = 0.0;
            let mut output_sq = 0.0;
            let mut receiver_ma = 0.0;
            let a = full.in_scale * 10.0_f64.powf(db / 20.);
            for (i, &idle) in idle.iter().enumerate() {
                let t = i as f64 / rate;
                let v_in = if (0.05..0.35).contains(&t) {
                    a * (TAU * hz * t).sin()
                } else {
                    0.0
                };
                assert!(full.step_raw(v_in, 32));
                assert!(split.step_raw(v_in, 32));
                let rail_state = split.rail.unwrap().supply.state;
                let delta = rail_state.b_plus - idle;
                overall_min = overall_min.min(delta);
                overall_max = overall_max.max(delta);
                max_v = max_v.max((rail_state.b_plus - full.out[O_BPLUS]).abs());
                max_delta = max_delta.max(delta);
                let out = full.out[O_LOAD] * full.out_scale;
                output_sq += out * out;
                errors_sq += (out - split.out[O_LOAD] * full.out_scale).powi(2);
                if (0.2..0.35).contains(&t) {
                    let rail = split.rail.unwrap();
                    let drop = split.out[O_DRIVER_FEED_DROP];
                    let draw = match rail.feed_ohm {
                        Some(r) => drop / r,
                        None => split.dev.ccs.unwrap().current(drop).0,
                    };
                    receiver_ma += (draw - split.vals.iq_driver) * 1000. / (0.15 * rate);
                }
            }
            let error_db = 10.0 * (errors_sq / output_sq).log10();
            println!(
                "{name}, {rate}, {hz} Hz, {db:+} dB, rail error {max_v:.5} V, audio {error_db:.1} dBr, receiver {receiver_ma:+.4} mA, rise {max_delta:.3} V"
            );
            assert!(max_v < 0.075, "{name}: {max_v} V");
            assert!(error_db < -56.0, "{name}: {error_db} dBr");
            if name == "CCS, ported" && hz == 1000. && db == 18. {
                assert!(receiver_ma < -0.4 && max_delta > 25.0);
            }
        }
        assert!(
            overall_min < -2.0 && overall_max > 2.0,
            "{name}: {overall_min}..{overall_max}"
        );
    }
}
