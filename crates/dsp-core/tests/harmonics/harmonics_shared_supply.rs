use crate::common::harmonics_wiring as wiring;

use std::f64::consts::TAU;

use audivane_dsp_core::harmonics::{
    Harmonics, HarmonicsAnalysisConfig, LiveLayer, ReadoutSweeps, VolumePosition, readout_sweeps,
    spectrum,
};
use audivane_dsp_core::{Stage, math::db::db_to_lin};
use audivane_protocol::ipc::{HarmonicsSpectrumTrace, HarmonicsSpectrumWord};
use audivane_protocol::output_stage::{ImpedanceCurve, ImpedancePoint, LoadRef};
use audivane_protocol::{
    ChebyshevLayer, DitherKind, DriveFollow, HarmonicsBias, HarmonicsBiasKind, HarmonicsLayer,
    HarmonicsSag, HarmonicsScreen, HarmonicsSupply, HarmonicsSupplyLink,
};

const RATE: f64 = 48_000.0;

fn layer(config: &mut HarmonicsAnalysisConfig, i: usize) -> &mut ChebyshevLayer {
    let HarmonicsLayer::Chebyshev(layer) = &mut config.layers[i] else {
        panic!("expected a Chebyshev layer")
    };
    layer
}

fn set_config(rc_ms: f64) -> HarmonicsAnalysisConfig {
    let mut config = wiring::fitted_system("set_amp_cancel");
    config.layers.truncate(2);
    layer(&mut config, 0).shared_supply = Some(HarmonicsSupplyLink {
        donor_layer: 1,
        rc_ms,
        plate_depth_db: None,
    });
    layer(&mut config, 1).sag = Some(HarmonicsSag::new(3.0, 5.0, 40.0));
    config
}

fn live(stage: &Harmonics, index: usize) -> LiveLayer {
    let mut buf = [LiveLayer::default(); 8];
    let n = stage.live_layers(&mut buf);
    *buf[..n].iter().find(|p| p.layer == index).unwrap()
}

#[test]
fn a_plate_step_is_causal_and_filtered_by_the_receiver_rc() {
    let mut config = set_config(80.0);
    config.output_stage = None;
    config.dc_block = false;
    let independent = HarmonicsAnalysisConfig::from_preset("pp_pentode_feedback")
        .unwrap()
        .layers
        .remove(0);
    config.layers.insert(0, independent);
    layer(&mut config, 1)
        .shared_supply
        .as_mut()
        .unwrap()
        .donor_layer = 2;
    for i in 0..3 {
        let l = layer(&mut config, i);
        l.levels_db.fill(None);
        l.drive_db = if i == 1 { -20.0 } else { 0.0 };
        l.tilt = None;
        l.bias = None;
        l.crossover = None;
    }
    let mut fixed = HarmonicsBias::new(-0.05, 6.0, 50.0);
    fixed.kind = Some(HarmonicsBiasKind::Fixed);
    layer(&mut config, 1).bias = Some(fixed);
    layer(&mut config, 0).sag = Some(HarmonicsSag::new(1.0, 15.0, 60.0));
    let mut flat = config.clone();
    layer(&mut flat, 1).shared_supply = None;
    let mut independent = Harmonics::try_analysis(&flat, RATE, 1).unwrap();
    let mut stage = Harmonics::try_analysis(&config, RATE, 1).unwrap();
    let alpha = -(-1.0 / (RATE * 0.080)).exp_m1();
    let full_drop = 1.0 - db_to_lin(-3.0);
    let mut expected = 0.0;
    for i in 0..(RATE as usize / 2) {
        let x = if i < 12_000 { 0.8 } else { 0.0 };
        stage.process_layers(&mut [&mut [x]]);
        independent.process_layers(&mut [&mut [x]]);
        let driver = live(&stage, 1);
        let power = live(&stage, 2);
        let driver_plate = db_to_lin(-driver.sag_db);
        assert!((1.0 - driver_plate - expected).abs() < 2e-13, "frame {i}");
        let fixed_bias = -0.05 * 0.46 * (driver_plate.recip() - 1.0) * driver_plate
            / ((1.0 - full_drop).recip() - 1.0);
        assert!((driver.bias - fixed_bias).abs() < 2e-13, "frame {i}");
        assert_eq!(live(&stage, 0), live(&independent, 0));
        if i == 0 {
            assert!(power.sag_db > 0.0 && driver.sag_db == 0.0);
        }
        if i == 2_399 {
            eprintln!(
                "50 ms into the step: donor {:.3} dB, receiver {:.3} dB",
                power.sag_db, driver.sag_db
            );
            assert!(driver.sag_db > 0.5 && driver.sag_db < power.sag_db * 0.6);
        }
        expected += alpha * (1.0 - db_to_lin(-power.sag_db) - expected);
    }
}

fn load(config: &mut HarmonicsAnalysisConfig, ohm: f64) {
    let os = config.output_stage.as_mut().unwrap();
    os.load = Some(LoadRef::Curve(ImpedanceCurve {
        name: "Resistive test load".into(),
        points: [20.0, 1_000.0, 20_000.0]
            .map(|hz| ImpedancePoint { hz, ohm, deg: None })
            .to_vec(),
    }));
}

fn tone(freq: f64, amp: f64, frames: usize) -> Vec<f64> {
    (0..frames)
        .map(|i| amp * (TAU * freq * i as f64 / RATE).cos())
        .collect()
}

#[test]
fn linked_plate_takes_the_real_load_and_excludes_the_donor_screen() {
    let run = |ohm, donor_screen: bool, local_screen: bool| {
        let mut config = set_config(60.0);
        load(&mut config, ohm);
        layer(&mut config, 1).sag.as_mut().unwrap().screen =
            donor_screen.then(HarmonicsScreen::default);
        let l = layer(&mut config, 0);
        l.sag = Some(HarmonicsSag {
            screen: local_screen.then(HarmonicsScreen::default),
            ..HarmonicsSag::new(0.0, 20.0, 100.0)
        });
        // A flat receiver keeps the load detector's input constant across
        // its screen settings. The donor's audio never feeds its detector.
        l.levels_db.fill(None);
        let mut fixed = HarmonicsBias::new(-0.05, 6.0, 50.0);
        fixed.kind = Some(HarmonicsBiasKind::Fixed);
        l.bias = Some(fixed);
        let mut stage = Harmonics::try_analysis(&config, RATE, 1).unwrap();
        stage.process_layers(&mut [&mut tone(200.0, 0.9, RATE as usize)]);
        (live(&stage, 0), live(&stage, 1))
    };
    let (low, power) = run(8.0, false, false);
    let (high, _) = run(24.0, false, false);
    assert!(low.sag_db > high.sag_db * 2.0, "{low:?} {high:?}");
    let (same, with_screen) = run(8.0, true, false);
    assert_eq!(low, same);
    assert!(with_screen.sag_db > power.sag_db);
    let (local, _) = run(8.0, false, true);
    assert!(local.sag_db > low.sag_db);
    assert_eq!(local.bias, low.bias);
}

#[test]
fn followed_clip_and_rail_state_match_across_callback_and_channel_splits() {
    let mut config = set_config(15.0);
    let transformer = wiring::fitted_system("set_amp_cancel")
        .layers
        .pop()
        .unwrap();
    config.layers.push(transformer);
    load(&mut config, 8.0);
    config.drive_follows_volume = Some(DriveFollow::new(-18.0));
    config.volume_position = Some(VolumePosition { first_following: 0 });
    layer(&mut config, 0).sag = Some(HarmonicsSag {
        screen: Some(HarmonicsScreen::default()),
        ..HarmonicsSag::new(0.0, 5.0, 20.0)
    });
    let mut graph = wiring::fitted(config);
    // Leave room for the peak certificate while exercising the same drive
    // and load. The load jack reference only changes the output units.
    graph.devices.last_mut().unwrap().inputs[0].nominal_peak_v *= 16.0;
    let mut whole = Harmonics::try_new(&graph, RATE, 2).unwrap();
    whole.set_master_volume_db(-20.0);
    whole.process(&mut [&mut tone(240.0, 1.0, 4_800), &mut tone(900.0, 0.3, 4_800)]);
    let first = live(&whole, 1).sag_db;
    let mut chunked = whole.clone();
    let mut split = whole.clone().split_channels();
    for (target, frames) in [(0.0, 12_285), (-26.0, 61), (-21.0, 6_141)] {
        whole.set_master_volume_db(target);
        chunked.set_master_volume_db(target);
        for s in &mut split {
            s.set_master_volume_db(target);
        }
        let input = [tone(15_000.0, 1.0, frames), tone(63.0, 0.3, frames)];
        let [mut a, mut b] = input.clone();
        whole.process(&mut [&mut a, &mut b]);
        if target == 0.0 {
            assert!(live(&whole, 1).sag_db > first);
        }
        let bound = db_to_lin(whole.peak_gain_db());
        assert!(a.iter().chain(&b).all(|x| x.abs() <= bound));
        let [mut c, mut d] = input.clone();
        for (l, r) in c.chunks_mut(127).zip(d.chunks_mut(127)) {
            chunked.process(&mut [l, r]);
        }
        assert_eq!(a, c);
        assert_eq!(b, d);
        for ((s, mut x), expected) in split.iter_mut().zip(input).zip([a, b]) {
            for block in x.chunks_mut(53) {
                s.process(&mut [block]);
            }
            assert_eq!(x, expected);
            assert_eq!(s.drive_offset_db(), whole.drive_offset_db());
        }
    }
    assert_eq!(live(&whole, 1), live(&chunked, 1));
}

#[test]
fn dormant_and_disabled_donors_and_invalid_topologies() {
    let mut config = set_config(100.0);
    let mut plain = config.clone();
    layer(&mut plain, 0).shared_supply = None;
    for disabled in [false, true] {
        for c in [&mut config, &mut plain] {
            let donor = layer(c, 1);
            donor.enabled = !disabled;
            donor.sag = Some(HarmonicsSag::of_supply(HarmonicsSupply::Regulated));
        }
        let mut stage = Harmonics::try_analysis(&config, RATE, 1).unwrap();
        let mut baseline = Harmonics::try_analysis(&plain, RATE, 1).unwrap();
        let mut a = tone(193.0, 1.0, 512);
        let mut b = a.clone();
        stage.process(&mut [&mut a]);
        baseline.process(&mut [&mut b]);
        assert_eq!(a, b);
    }
    for donor_layer in [0, 2] {
        layer(&mut config, 0)
            .shared_supply
            .as_mut()
            .unwrap()
            .donor_layer = donor_layer;
        assert!(
            Harmonics::try_analysis(&config, RATE, 1)
                .unwrap_err()
                .to_string()
                .contains("donor_layer")
        );
    }
    let tap = layer(&mut config, 0).shared_supply.as_mut().unwrap();
    tap.donor_layer = 1;
    tap.rc_ms = f64::NAN;
    assert!(
        Harmonics::try_analysis(&config, RATE, 1)
            .unwrap_err()
            .to_string()
            .contains("rc_ms")
    );
}

#[test]
fn settled_spectrum_and_sweep_use_the_playing_supply() {
    let mut config = set_config(25.0);
    config.output_stage = None;
    layer(&mut config, 1).invert_even = false;
    let hz = 85.0 * RATE / 4096.0;
    let r = readout_sweeps(
        &config,
        RATE,
        ReadoutSweeps {
            level_sweep_hz: Some(hz),
            freq_sweep_dbfs: Some(0.0),
        },
    )
    .unwrap();
    let p = r.under_load.iter().find(|p| p.input_dbfs == 0.0).unwrap();
    let trace = HarmonicsSpectrumTrace::After { layer: 0 };
    let words = HarmonicsSpectrumWord {
        bits: 32,
        dither: DitherKind::None,
        source_bits: None,
        source_rate_hz: None,
    };
    let traces = [
        HarmonicsSpectrumTrace::Stage,
        trace,
        HarmonicsSpectrumTrace::Layer { layer: 0 },
    ];
    let s = spectrum(&config, RATE, hz, 0.0, &traces, words).unwrap();
    let h2 = |i: usize| {
        s.lines[i]
            .peaks
            .iter()
            .find(|p| p.order == 2 && !p.aliased)
            .unwrap()
            .level_db
    };
    // The sweep and the full spectrum have different measurement windows,
    // but both settle the same physical loop on a tone near 1 kHz.
    assert!(
        (h2(0) - p.harmonics_db[0]).abs() < 0.05,
        "{} {}",
        h2(0),
        p.harmonics_db[0]
    );
    assert!(h2(1) > h2(2) + 0.25, "{} {}", h2(1), h2(2));
}
