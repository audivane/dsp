use super::*;
mod rectified_supply;

use audivane_protocol::LoadRef;
use audivane_protocol::circuit::{SE_TRIODE_CANCEL, SE_TRIODE_REFERENCE, TriodeType};

fn stock_set(id: &str) -> SeTriodeCircuit {
    let config = audivane_protocol::harmonics_system(id).unwrap().to_config();
    let audivane_protocol::CircuitModel::SeTriode(set) = config.active_circuit().unwrap().model
    else {
        unreachable!()
    };
    set
}

#[test]
fn direct_driver_refuses_a_plate_point_below_the_shunt_current() {
    let mut set = stock_set("set_amp").with_tube(false, TriodeType::HighMu);
    set.grid.coupling = Coupling::Direct;
    set.driver.bias_v = -2.7;
    let load = Load::from_ref(&LoadRef::Archetype {
        id: "ported_2way_8".into(),
    })
    .unwrap();
    let Err(error) = Amp::new(&set, &load, 96_000.0) else {
        panic!("accepted a driver point below the shunt current");
    };
    assert!(
        error.contains("model.driver") && error.contains("shunt"),
        "{error}"
    );
}

#[test]
fn high_mu_power_swap_supports_the_stock_resistor_driver_rail() {
    let mut set = stock_set("set_amp");
    set.driver_load = DriverLoad::Resistor {
        ohm: 22_000.0,
        rail_v: 300.0,
    };
    let load = Load::from_ref(&LoadRef::Archetype {
        id: "ported_2way_8".into(),
    })
    .unwrap();
    for primary_ohm in [set.transformer.primary_ohm, 465.0] {
        set.transformer.primary_ohm = primary_ohm;
        let swapped = set.with_tube(true, TriodeType::HighMu);
        let mut amp = Amp::new(&swapped, &load, 96_000.0).unwrap();
        assert!(amp.vals.bplus > 300.0);
        // Read at idle after the build's calibration tone.
        assert!(amp.step_raw(0.0, 60));
        assert!((amp.out[3] - 300.0).abs() < 0.1, "{:?}", amp.out);
    }

    set.transformer.primary_ohm = 0.0;
    let error = check(&set.with_tube(true, TriodeType::HighMu)).unwrap_err();
    assert!(
        error.contains("model.driver_load.rail_v") && error.contains("feed resistor"),
        "{error}"
    );
}

#[test]
fn tube_plate_voltage_is_checked_for_both_stages() {
    let mut set = stock_set("set_amp_cathode_bias").with_tube(false, TriodeType::HighMu);
    set.driver_load = DriverLoad::Resistor {
        ohm: 22_000.0,
        rail_v: 350.0,
    };
    let error = check(&set).unwrap_err();
    assert!(
        error.contains("model.driver") && error.contains("plate-to-cathode voltage"),
        "{error}"
    );

    let mut set = stock_set("set_amp").with_tube(true, TriodeType::HighMu);
    set.power.plate_v = 301.0;
    let error = check(&set).unwrap_err();
    assert!(
        error.contains("model.power") && error.contains("plate-to-cathode voltage"),
        "{error}"
    );
}

/// A tube swap brings the new tube's operating point: every driver and
/// power tube pairing holds an operating point in the stock SETs
/// (fixed and cathode bias, current source and resistor driver loads)
/// within the tubes' dissipation ratings, where keeping the previous
/// tube's bias cuts the tube off.
#[test]
fn a_tube_swap_never_leaves_the_tube_cut_off() {
    use audivane_protocol::CircuitModel;
    let tubes = [
        TriodeType::HighMu,
        TriodeType::MediumMu,
        TriodeType::LowMuPower,
    ];
    for id in ["set_amp", "set_amp_cathode_bias", "set_amp_cancel"] {
        let set = stock_set(id);
        for driver in tubes {
            for power in tubes {
                let swapped = set.with_tube(false, driver).with_tube(true, power);
                let point = Values::new(&swapped);
                assert!(
                    point.is_ok(),
                    "{id} {driver:?} into {power:?}: {:?}",
                    point.err()
                );
                // Within the tubes' plate dissipation ratings.
                let (v, _, _) = point.unwrap();
                let driver_w =
                    (v.driver_plate_ground_v - v.iq_driver * v.cathode.driver_ohm) * v.iq_driver;
                let power_w = swapped.power.plate_v * v.iq_power;
                for (stage, tube, w) in [("driver", driver, driver_w), ("power", power, power_w)] {
                    let max = audivane_protocol::circuit::tube_max_plate_w(tube);
                    assert!(
                        w <= max,
                        "{id} {driver:?} into {power:?}: the {stage} dissipates {w:.2} W \
                         ({tube:?} is rated {max} W)"
                    );
                }
            }
        }
    }
    let mut kept_bias = stock_set("set_amp");
    kept_bias.power.tube = TriodeType::HighMu;
    assert!(
        check(&kept_bias)
            .unwrap_err()
            .contains("power: the tube is cut off")
    );
    kept_bias.power.plate_v = 300.0;
    kept_bias.power.bias_v = -0.1;
    assert!(
        check(&kept_bias)
            .unwrap_err()
            .contains("power: plate dissipation")
    );

    // Exercise the three reported edits through a full playback build.
    for (power, tube) in [
        (false, TriodeType::HighMu),
        (true, TriodeType::MediumMu),
        (true, TriodeType::HighMu),
    ] {
        let mut config = audivane_protocol::harmonics_system("set_amp")
            .unwrap()
            .to_config();
        let CircuitModel::SeTriode(set) = &mut config.active_circuits_mut().next().unwrap().model
        else {
            unreachable!()
        };
        *set = set.with_tube(power, tube);
        crate::harmonics::Harmonics::try_new(&config, 48_000.0, 1).unwrap();
    }
}

/// Direct grid coupling on the plain SET (a current-source driver
/// load) builds and plays: the current source's output resistance ties
/// the driver plate down. Without the grid leak loading the driver it
/// plays 0.6 dB louder than capacitor coupling (mu R / (R + rp)).
#[test]
fn direct_coupling_plays_on_a_current_source_driver() {
    use crate::Stage;
    let level = |coupling: Coupling, db: f64| {
        let mut config = audivane_protocol::harmonics_system("set_amp")
            .unwrap()
            .to_config();
        let audivane_protocol::CircuitModel::SeTriode(set) =
            &mut config.active_circuits_mut().next().unwrap().model
        else {
            unreachable!()
        };
        set.grid.coupling = coupling;
        let mut stage = crate::harmonics::Harmonics::try_new(&config, 48_000.0, 1).unwrap();
        let a = 10f64.powf(db / 20.0);
        let mut x: Vec<f64> = (0..9_600)
            .map(|i| a * (std::f64::consts::TAU * i as f64 / 48.0).sin())
            .collect();
        for chunk in x.chunks_mut(256) {
            stage.process(&mut [chunk]);
        }
        let tail = &x[4_800..];
        assert!(tail.iter().all(|v| v.is_finite() && v.abs() < 2.0));
        let rms = (tail.iter().map(|v| v * v).sum::<f64>() / tail.len() as f64).sqrt();
        20.0 * (rms * 2f64.sqrt() / a).log10()
    };
    let gain = level(Coupling::Direct, -20.0) - level(Coupling::Capacitor, -20.0);
    assert!((gain - 0.6).abs() < 0.2, "direct coupling {gain:.2} dB");
    level(Coupling::Direct, 3.0);
}

#[test]
fn direct_grid_dc_matches_driver_plate_in_both_bias_modes() {
    let load = Load::from_ref(&LoadRef::Archetype {
        id: "ported_2way_8".into(),
    })
    .unwrap();
    for (id, cathode_ccs) in [
        ("set_amp", false),
        ("set_amp_rectified", false),
        ("set_amp_cathode_bias", false),
        ("set_amp_cathode_bias", true),
    ] {
        let point = audivane_protocol::harmonics_system(id).unwrap().to_config();
        let audivane_protocol::CircuitModel::SeTriode(mut set) =
            point.active_circuit().unwrap().model
        else {
            unreachable!()
        };
        set.grid.coupling = Coupling::Direct;
        if cathode_ccs {
            set.driver_load = DriverLoad::CurrentSource;
        }
        let mut amp = Amp::new_for_chassis(&set, &load, 96_000.0, 1).unwrap();
        let grid_v = amp.out[O_VGK] + amp.out[4];
        assert!(
            (grid_v - amp.vals.driver_plate_ground_v).abs() < 1.0,
            "{id}: power grid {grid_v:.2} V, driver plate {:.2} V",
            amp.vals.driver_plate_ground_v
        );
        assert!(
            (amp.out[3] - set.power.plate_v).abs() < 2.0,
            "{id}: {:?}",
            amp.out
        );
        for amplitude in [0.1, 1.0, 10f64.powf(3.0 / 20.0)] {
            let mut peak = 0.0f64;
            for i in 0..9600 {
                let input = amplitude * (std::f64::consts::TAU * i as f64 / 96.0).sin();
                let (output, _) = amp.tick(input, 1, ITER, 3 * ITER);
                let output = output.unwrap_or(amp.y);
                assert!(output.is_finite() && output.abs() < 2.0, "{id}: {output}");
                peak = peak.max(output.abs());
            }
            assert!(peak > 0.01, "{id}: {peak}");
        }
        assert_eq!(amp.stats.held, 0, "{id}");
    }
}

#[test]
fn calibrated_standalone_set_outputs_speaker_volts() {
    let speaker = LoadRef::Archetype {
        id: audivane_protocol::output_stage::DEFAULT_LOAD.into(),
    };
    let circuit = audivane_protocol::HarmonicsCircuitModel {
        model: audivane_protocol::CircuitModel::SeTriode(SE_TRIODE_REFERENCE),
        solver_rate: Default::default(),
        input_network: None,
    };
    let device = audivane_protocol::HarmonicsDevice::with_circuit("set", circuit, 8.0);
    let load_jack = audivane_protocol::HarmonicsInputJack {
        level: audivane_protocol::HarmonicsJackLevel::Speaker,
        impedance: speaker.clone(),
        nominal_peak_v: 8.0,
        ..audivane_protocol::HarmonicsInputJack::line()
    };
    let config = audivane_protocol::HarmonicsConfig::linear(
        vec![device],
        load_jack,
        audivane_protocol::HARMONICS_LINE_PEAK_V,
    );
    let load = Load::from_ref(&speaker).unwrap();
    let mut amp = Amp::new(&SE_TRIODE_REFERENCE, &load, 192_000.0).unwrap();
    super::super::tests::calibration::check_set_speaker_tap(
        config,
        amp.in_scale,
        amp.vals.n2.sqrt(),
        |x| {
            assert!(amp.step_raw(x * amp.in_scale, 60));
            amp.out[O_LOAD]
        },
    );
}

/// In overload the driver's current source loses regulation as its
/// plate nears B+ and its diode holds the plate within a drop of it:
/// the plate never swings past the supply.
#[test]
fn the_driver_plate_stays_below_its_supply_in_overload() {
    let load = Load::from_ref(&LoadRef::Archetype {
        id: "ported_2way_8".into(),
    })
    .unwrap();
    let rate = 192_000.0;
    // Without grid current nothing else clamps the plate: an ideal
    // source would push its current into the grid leak (kilovolts).
    let mut no_grid = SE_TRIODE_REFERENCE;
    no_grid.grid.grid_current = false;
    for c in [SE_TRIODE_REFERENCE, no_grid] {
        let mut a = Amp::new(&c, &load, rate).unwrap();
        let mut top = f64::NEG_INFINITY;
        for i in 0..(rate as usize / 10) {
            // A square at the source limit, 1 kHz.
            let x = if (i / 96) % 2 == 0 { 8.0 } else { -8.0 };
            let (y, _) = a.tick(x, 1, ITER, 3 * ITER);
            assert!(y.is_some(), "sample {i}");
            top = top.max(a.out[5] - a.out[O_BPLUS]);
        }
        println!(
            "grid current {}: driver plate over B+ at most {top:.2} V",
            c.grid.grid_current
        );
        assert!(top < 1.0, "{top}");
    }
}

#[test]
fn operating_points_settle_where_the_values_say() {
    let load = Load::from_ref(&LoadRef::Archetype {
        id: "ported_2way_8".into(),
    })
    .unwrap();
    for c in [SE_TRIODE_REFERENCE, SE_TRIODE_CANCEL] {
        let a = Amp::new(&c, &load, 192_000.0).unwrap();
        eprintln!(
            "{:?}: out {:?} iq {:.2} mA driver {:.3} mA B+ {:.1}",
            c.driver.tube,
            a.out,
            a.vals.iq_power * 1e3,
            a.vals.iq_driver * 1e3,
            a.vals.bplus
        );
        assert!((a.out[O_VGK] - c.power.bias_v).abs() < 0.5, "{:?}", a.out);
        assert!((a.out[O_BPLUS] - a.vals.bplus).abs() < 0.5, "{:?}", a.out);
    }
}
