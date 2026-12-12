//! Reports settled whole-stage spectra and sweeps on nominal resistors and
//! shipped loads, the PP rail envelopes, and checks the shipped systems'
//! physical invariants.
//!
//! The catalog tone characterizations (feedback treble tilt, the cathode
//! biased SET, PP folded H3 and sag) and the wider rate and load sweeps run
//! under `--features qualification`: run them after a change to Harmonics
//! physics or to a shipped system.

use crate::common::harmonics_wiring as wiring;

use audivane_dsp_core::harmonics::{
    Harmonics, HarmonicsAnalysisConfig, ReadoutSweeps, readout, spectrum, wiring_readout,
};
use audivane_dsp_core::{Complex64, Stage};
use audivane_protocol::ipc::{
    HarmonicsSpectrumLine, HarmonicsSpectrumTrace, HarmonicsSpectrumWord,
};
use audivane_protocol::{
    CircuitModel, DitherKind, HarmonicsDeviceKind, HarmonicsLayer, ImpedanceCurve, ImpedancePoint,
    LoadRef, harmonics_system,
};
use std::f64::consts::TAU;

const RATE_HZ: f64 = 192_000.0;
const LEVELS: [f64; 4] = [-20.0, -12.0, -6.0, 0.0];

fn flat_resistor(ohm: f64) -> LoadRef {
    LoadRef::Curve(ImpedanceCurve {
        name: format!("{ohm:.0} ohm resistor"),
        points: vec![
            ImpedancePoint {
                hz: 10.0,
                ohm,
                deg: Some(0.0),
            },
            ImpedancePoint {
                hz: 1_000.0,
                ohm,
                deg: Some(0.0),
            },
            ImpedancePoint {
                hz: 25_000.0,
                ohm,
                deg: Some(0.0),
            },
        ],
    })
}

fn analysis_spectrum(
    cfg: &HarmonicsAnalysisConfig,
    rate: f64,
    hz: f64,
    dbfs: f64,
) -> HarmonicsSpectrumLine {
    let word = HarmonicsSpectrumWord {
        bits: 32,
        dither: DitherKind::None,
        source_bits: None,
        source_rate_hz: None,
    };
    spectrum(cfg, rate, hz, dbfs, &[HarmonicsSpectrumTrace::Stage], word)
        .unwrap_or_else(|e| panic!("spectrum failed at {hz} Hz, {dbfs} dBFS: {e}"))
        .lines
        .remove(0)
}

fn harmonic(s: &HarmonicsSpectrumLine, order: u32) -> f64 {
    s.peaks
        .iter()
        .find(|p| p.order == order && !p.aliased)
        .map_or(-200.0, |p| p.level_db)
}

fn analysis_tone_thd(cfg: &HarmonicsAnalysisConfig, hz: f64, dbfs: f64) -> (f64, f64, f64) {
    let s = analysis_spectrum(cfg, RATE_HZ, hz, dbfs);
    (harmonic(&s, 2), harmonic(&s, 3), s.thd_db)
}

fn settled_stage_tone(
    stage: &mut Harmonics,
    rate: f64,
    hz: f64,
    level_db: f64,
) -> ([Complex64; 2], f64) {
    let amp = 10f64.powf(level_db / 20.0);
    let w = TAU * hz / rate;
    let mut signal: Vec<_> = (0..38_400)
        .map(|i| amp * (w * f64::from(i)).cos())
        .collect();
    for block in signal.chunks_mut(256) {
        stage.process(&mut [block]);
    }
    assert!(signal.iter().all(|sample| sample.is_finite()));
    let window = &signal[28_800..];
    let line = |order: f64| {
        window
            .iter()
            .enumerate()
            .map(|(i, &y)| Complex64::from_polar(y, -order * w * i as f64))
            .sum::<Complex64>()
    };
    let one = line(1.0);
    let ratios = [2.0, 3.0]
        .map(|order| line(order) / one.norm() * Complex64::from_polar(1.0, -order * one.arg()));
    let gain = 20.0 * (2.0 * one.norm() / (window.len() as f64 * amp)).log10();
    (ratios, gain)
}

fn sweep_point(
    r: &audivane_protocol::ipc::HarmonicsReadout,
    freq: f64,
    lvl: f64,
) -> &audivane_protocol::ipc::HarmonicsReadoutPoint {
    r.sweep
        .iter()
        .find(|p| (p.freq_hz - freq).abs() < 1.0 && (p.input_dbfs - lvl).abs() < 0.01)
        .unwrap_or_else(|| {
            let have: Vec<_> = r.sweep.iter().map(|p| (p.freq_hz, p.input_dbfs)).collect();
            panic!("missing point {freq} Hz @ {lvl} dBFS in {have:?}")
        })
}

fn bench_readout(id: &str) -> audivane_protocol::ipc::HarmonicsReadout {
    let cfg = bench_config(id);
    if id == "tube_pre_ss_power" {
        // The study used a native line solver followed by a fitted power
        // amp, measured without the power amp's output network.
        return wiring_readout(
            &wiring::reference_preamp_graph(RATE_HZ),
            RATE_HZ,
            Some(ReadoutSweeps {
                level_sweep_hz: Some(1_000.0),
                freq_sweep_dbfs: Some(0.0),
            }),
        )
        .unwrap();
    }
    readout(&cfg, RATE_HZ, true).unwrap()
}

/// H2 and H3 (dBc) of `cfg` for one tone, from the spectrum.
fn tone(cfg: &HarmonicsAnalysisConfig, hz: f64, dbfs: f64) -> (f64, f64) {
    let (h2, h3, _) = analysis_tone_thd(cfg, hz, dbfs);
    (h2, h3)
}

fn bench_config(id: &str) -> HarmonicsAnalysisConfig {
    let mut cfg = wiring::fitted_system(id);
    cfg.output_stage = None;
    cfg
}

#[test]
fn set_driver_cancels_a_distinct_share_of_power_stage_h2() {
    // 1. Two-stage SET. The driver delivers the power grid's swing, so its
    //    inverted H2 always takes some of the power triode's: set_amp's
    //    low-distortion driver partly (the power tube still leads), the
    //    cancelling variant's matched driver deeply.
    let set = bench_readout("set_amp");
    let cancel = bench_readout("set_amp_cancel");

    let set_sys = wiring::fitted_system("set_amp");
    let power_only_cfg = HarmonicsAnalysisConfig {
        enabled: true,
        layers: vec![set_sys.layers[1].clone()],
        dc_block: true,
        system: None,
        output_stage: None,
        drive_follows_volume: None,
        volume_position: None,
    };
    let power_only = readout(&power_only_cfg, RATE_HZ, true).unwrap();

    for lvl in LEVELS {
        let p = sweep_point(&power_only, 1000.0, lvl).harmonics_db[0];
        let s = sweep_point(&set, 1000.0, lvl);
        let c = sweep_point(&cancel, 1000.0, lvl);
        assert!(
            s.harmonics_db[0] < p - 5.0 && s.harmonics_db[0] > p - 15.0,
            "set_amp H2 ({:.1}) should partly cancel the power triode's ({p:.1}) at {lvl} dBFS",
            s.harmonics_db[0],
        );
        assert!(
            c.harmonics_db[0] < p - 20.0,
            "set_amp_cancel H2 ({:.1}) not deeply below the power triode's ({p:.1}) at {lvl} dBFS",
            c.harmonics_db[0],
        );
    }
    let s_m6 = sweep_point(&set, 1000.0, -6.0);
    assert!(
        s_m6.harmonics_db[0] > s_m6.harmonics_db[1] + 10.0,
        "set_amp H2 ({:.1}) should dominate H3 ({:.1}) at -6 dBFS",
        s_m6.harmonics_db[0],
        s_m6.harmonics_db[1]
    );
    if let (HarmonicsLayer::Chebyshev(drv), HarmonicsLayer::Chebyshev(pwr)) =
        (&set_sys.layers[0], &set_sys.layers[1])
    {
        assert!(!drv.invert_even && pwr.invert_even);
        assert!(pwr.sag.is_none(), "class A draws a steady current");
    } else {
        panic!("set_amp layers 0 and 1 must be Chebyshev");
    }
}

#[test]
fn line_stages_keep_their_small_signal_distortion_trend() {
    // 2. Line stages sit far below clipping with monotonic 1 dB/dB H2 decay.
    for id in [
        "tube_pre_ss_power",
        "tube_output_stage",
        "tube_otl_headphone",
    ] {
        let r = bench_readout(id);
        let p0 = sweep_point(&r, 1000.0, 0.0);
        let p20 = sweep_point(&r, 1000.0, -20.0);
        assert!(
            (-60.0..=-45.0).contains(&p0.harmonics_db[0]),
            "{id} 0 dBFS H2 out of line-stage range: {:.1}",
            p0.harmonics_db[0]
        );
        assert!(
            p0.harmonics_db[1] < -65.0,
            "{id} 0 dBFS H3 too hot: {:.1}",
            p0.harmonics_db[1]
        );
        let drop = p0.harmonics_db[0] - p20.harmonics_db[0];
        assert!(
            (19.0..=21.0).contains(&drop),
            "{id} H2 drop over 20 dB should be ~20 dB, got {drop:.1}"
        );
    }
}

#[test]
fn push_pull_feedback_amp_retains_odd_order_and_bass_response() {
    // 3. Push-pull feedback amp: odd-leaning, clean 1 dB/dB H2 decay, LF rise.
    let pp = bench_readout("pp_amp");
    let pp0 = sweep_point(&pp, 1000.0, 0.0);
    let pp20 = sweep_point(&pp, 1000.0, -20.0);
    let pp0_40 = sweep_point(&pp, 40.0, 0.0);
    assert!(pp0.harmonics_db[1] > pp0.harmonics_db[0] + 10.0);
    assert!((18.5..=21.5).contains(&(pp0.harmonics_db[0] - pp20.harmonics_db[0])));
    // The core's bass rise is divided by the feedback (the output stage's
    // closed-loop source impedance): H3 rises at 40 Hz, gently.
    assert!(pp0_40.harmonics_db[1] > pp0.harmonics_db[1]);
    assert!(pp0_40.harmonics_db[1] < pp0.harmonics_db[1] + 6.0);
}

#[test]
fn push_pull_triode_mismatch_changes_its_signed_h2_balance() {
    // 4. Push-pull triode matched vs mismatched, with deep bass much
    //    closer to the midband than the single-ended transformer.
    let matched = resistive_config("pp_triode_amp");
    let mismatched = resistive_config("pp_triode_amp_mismatched");
    let (matched_h2, matched_h3, _) = analysis_tone_thd(&matched, 1_000.0, 0.0);
    assert!(matched_h3 > matched_h2 + 3.0);
    let se = resistive_config("set_amp");
    let se_bass_rise = tone(&se, 20.0, 0.0).1 - tone(&se, 1_000.0, 0.0).1;
    let pp_bass_rise = tone(&matched, 20.0, 0.0).1 - matched_h3;
    assert!(
        pp_bass_rise.abs() < 4.0 && pp_bass_rise < se_bass_rise,
        "PP 20 Hz vs midband H3 ({pp_bass_rise:.1} dB) should be small beside SE ({se_bass_rise:.1} dB)"
    );
    let (mismatched_h2, _, _) = analysis_tone_thd(&mismatched, 1_000.0, 0.0);
    assert!(
        (2.0..=5.0).contains(&(matched_h2 - mismatched_h2)),
        "the tube mismatch partly cancels splitter H2"
    );
    let (h2, h3, _) = analysis_tone_thd(&mismatched, 1_000.0, -20.0);
    assert!(
        h2 > h3,
        "mismatched PP triode H2 should overtake H3 at -20 dBFS"
    );
}

#[test]
fn the_tube_after_tape_adds_h2() {
    // 5. Tape then tubes: the home triode adds its H2 on top of the tape's
    //    at every level; the tape alone leads with H3.
    let tape = bench_readout("tape_mastering");
    let chain = bench_readout("tape_then_tubes");
    for lvl in LEVELS {
        let t = sweep_point(&tape, 1000.0, lvl);
        let c = sweep_point(&chain, 1000.0, lvl);
        assert!(
            c.harmonics_db[0] > t.harmonics_db[0] + 6.0,
            "tape_then_tubes H2 ({:.1}) should exceed the tape's ({:.1}) at {lvl} dBFS",
            c.harmonics_db[0],
            t.harmonics_db[0]
        );
    }
    let t0 = sweep_point(&tape, 1000.0, 0.0);
    assert!(t0.harmonics_db[1] > t0.harmonics_db[0] + 10.0);
}

#[test]
fn solid_state_class_a_and_d_retain_their_distortion_orders() {
    // 6. Solid state: the zero-feedback class A amp (JFET front end + MOSFET
    //    follower) is H2-led near -58 dBc at 0 dBFS, the class D amp far
    //    cleaner and odd-led.
    let a0 = sweep_point(&bench_readout("class_a_ss_amp"), 1000.0, 0.0).clone();
    assert!(
        (-62.0..=-54.0).contains(&a0.harmonics_db[0]),
        "{:.1}",
        a0.harmonics_db[0]
    );
    assert!(a0.harmonics_db[1] < a0.harmonics_db[0] - 6.0);
    let d = bench_readout("class_d_amp");
    for lvl in LEVELS {
        let p = sweep_point(&d, 1000.0, lvl);
        assert!(
            p.thd_db < -65.0,
            "class D THD {:.1} at {lvl} dBFS",
            p.thd_db
        );
    }
    let d0 = sweep_point(&d, 1000.0, 0.0);
    assert!(d0.harmonics_db[1] > d0.harmonics_db[0] + 6.0);
}

fn resistive_config(id: &str) -> HarmonicsAnalysisConfig {
    let mut cfg = wiring::fitted_system(id);
    if let Some(network) = &mut cfg.output_stage {
        network.load = Some(flat_resistor(network.nominal_ohm));
    }
    cfg
}

fn settled_fit_tone(
    cfg: &HarmonicsAnalysisConfig,
    hz: f64,
    level_db: f64,
) -> ([Complex64; 2], f64) {
    let rate = 48_000.0;
    let mut stage = Harmonics::try_analysis(cfg, rate, 1).unwrap();
    settled_stage_tone(&mut stage, rate, hz, level_db)
}

fn settled_reference_tone(
    cfg: &HarmonicsAnalysisConfig,
    hz: f64,
    level_db: f64,
) -> ([Complex64; 2], f64) {
    let rate = 48_000.0;
    let load = cfg
        .output_stage
        .as_ref()
        .map_or(LoadRef::Resistor { ohm: 100_000.0 }, |network| {
            network.load_ref()
        });
    let graph = wiring::reference_graph(cfg.system.as_deref().unwrap(), load, rate);
    let mut stage = Harmonics::try_new(&graph, rate, 1).unwrap();
    let polarity = stage
        .last_circuit()
        .unwrap()
        .native_voltage_reference()
        .1
        .signum();
    // The reference fits normalize the fundamental to positive polarity.
    // Inverting the whole waveform flips the phase-relative even orders.
    let ([h2, h3], gain) = settled_stage_tone(&mut stage, rate, hz, level_db);
    ([h2 * polarity, h3], gain)
}

#[cfg(feature = "qualification")]
#[test]
fn qualification_cathode_biased_set_adds_midband_h2_and_keeps_the_loaded_circuit() {
    let id = "set_amp_cathode_bias";
    let speaker = wiring::fitted_system(id);
    let resistor = resistive_config(id);
    let HarmonicsLayer::RectifiedSet(layer) = &speaker.layers[0] else {
        panic!("expected a rectified SET");
    };
    assert_eq!(
        wiring::reference_model(id),
        CircuitModel::SeTriode(layer.model)
    );
    assert!(!speaker.output_stage.as_ref().unwrap().enabled);

    for level in [-18.0, -6.0] {
        let ([h2, h3], _) = settled_fit_tone(&speaker, 1_000.0, level);
        assert!(h2.norm() > 5.0 * h3.norm());
        for other in ["set_amp", "set_amp_cancel", "set_amp_rectified"] {
            let other = wiring::fitted_system(other);
            let ([stock_h2, _], _) = settled_fit_tone(&other, 1_000.0, level);
            assert!(h2.norm() > 3.0 * stock_h2.norm());
        }
    }

    let mut bass_gains = Vec::new();
    for cfg in [speaker, resistor] {
        let (layer_h, layer_gain) = settled_fit_tone(&cfg, 20.0, 0.0);
        let (circuit_h, circuit_gain) = settled_reference_tone(&cfg, 20.0, 0.0);
        assert!((layer_gain - circuit_gain).abs() < 0.05);
        for (layer, circuit) in layer_h.into_iter().zip(circuit_h) {
            assert!((layer - circuit).norm() < 0.003);
        }
        bass_gains.push(layer_gain);
    }
    assert!((-5.0..=-3.8).contains(&bass_gains[0]));
    assert!(bass_gains[1] > bass_gains[0] + 0.5);
}

#[test]
fn fitted_tube_output_tracks_the_loaded_reference() {
    assert_fit_tracks_loaded_circuit("tube_output_stage", None, [(0.3, 2.0), (1.0, 5.0)]);
}

#[test]
fn fitted_otl_tracks_the_loaded_reference() {
    assert_fit_tracks_loaded_circuit("tube_otl_headphone", None, [(1.0, 5.0), (2.0, 5.0)]);
}

#[test]
fn fitted_class_a_tracks_the_loaded_reference() {
    assert_fit_tracks_loaded_circuit("class_a_ss_amp", None, [(4.0, 10.0), (4.0, 45.0)]);
}

#[cfg(feature = "qualification")]
#[test]
fn qualification_otl_tracks_the_lower_impedance_loaded_reference() {
    assert_fit_tracks_loaded_circuit(
        "tube_otl_headphone",
        Some("headphone_dynamic_32"),
        [(1.0, 5.0), (4.0, 5.0)],
    );
}

fn assert_fit_tracks_loaded_circuit(id: &str, load: Option<&str>, tolerance: [(f64, f64); 2]) {
    let mut cfg = wiring::fitted_system(id);
    if let Some(id) = load {
        cfg.output_stage.as_mut().unwrap().load = Some(LoadRef::Archetype { id: id.into() });
    }
    let (layers, _) = settled_fit_tone(&cfg, 1_000.0, 0.0);
    let (circuit, _) = settled_reference_tone(&cfg, 1_000.0, 0.0);
    for ((layer, reference), (max_db, max_deg)) in layers.into_iter().zip(circuit).zip(tolerance) {
        let ratio = layer / reference;
        let db = 20.0 * ratio.norm().log10();
        let deg = ratio.arg().to_degrees();
        assert!(
            db.abs() < max_db && deg.abs() < max_deg,
            "{id}, {load:?}: {db:.2} dB, {deg:.1} deg"
        );
    }
}

#[test]
fn a_reactive_speaker_changes_set_driver_cancellation() {
    // 1. set_amp_cancel: deep H2 null into a flat 8-ohm resistor (even with the
    //    transformer's primary inductance), filled in by the default ported
    //    speaker's phase shift at 1 kHz.
    let res_cancel = analysis_tone_thd(&resistive_config("set_amp_cancel"), 1_000.0, -12.0);
    let real_cancel = analysis_tone_thd(&wiring::fitted_system("set_amp_cancel"), 1_000.0, -12.0);
    let real_set = analysis_tone_thd(&wiring::fitted_system("set_amp"), 1_000.0, -12.0);
    let set_sys = wiring::fitted_system("set_amp");
    let mut power_only_res = resistive_config("set_amp");
    power_only_res.layers = vec![set_sys.layers[1].clone()];
    let pwr_h2 = analysis_tone_thd(&power_only_res, 1_000.0, -12.0).0;
    assert!(
        res_cancel.0 < pwr_h2 - 20.0,
        "set_amp_cancel on 8-ohm resistor H2 ({:.1}) should sit >20 dB under power triode ({pwr_h2:.1})",
        res_cancel.0
    );
    assert!(
        real_cancel.0 > res_cancel.0 + 12.0 && (real_cancel.0 - real_set.0).abs() < 6.0,
        "set_amp_cancel on default speaker H2 ({:.1}) should fill in vs resistor ({:.1}) near set_amp ({:.1})",
        real_cancel.0,
        res_cancel.0,
        real_set.0
    );
}

#[test]
fn a_reactive_speaker_raises_set_bass_h2() {
    // 2. set_amp at 20 Hz into its transformer primary + speaker: asymmetric
    //    load emphasis raises H2 above the same stage into an 8 ohm
    //    resistor without collapsing at 0 dBFS. The biased core's H2 opposes
    //    the tube's (the plate current that drives it also biases it).
    //    Recalibration target: the runtime circuit study's rise, 3.7 dB
    //    (-23.5 dBc resistive, -19.8 into the speaker).
    let bench_20 = analysis_tone_thd(&resistive_config("set_amp"), 20.0, 0.0);
    let real_20 = analysis_tone_thd(&wiring::fitted_system("set_amp"), 20.0, 0.0);
    assert!(
        real_20.0 > bench_20.0 + 0.5 && real_20.2.is_finite() && real_20.2 < -10.0,
        "set_amp 20 Hz H2 real {:.1} (THD {:.1}) vs 8 ohm resistor {:.1}",
        real_20.0,
        real_20.2,
        bench_20.0
    );
}

#[test]
fn the_class_a_follower_changes_with_load_current() {
    // 3. class_a_ss_amp (JFET front end without load law + MOSFET source
    //    follower with exponent 1.0): the follower alone drops steeply at the
    //    ported speaker's 95 Hz bass peak (~32 ohm), while the full amp floors
    //    at the load-independent front end near -70 dBc and rises strongly in
    //    the 320 Hz dip (~5.9 ohm).
    let ss_sys = wiring::fitted_system("class_a_ss_amp");
    let mut follower_res = resistive_config("class_a_ss_amp");
    follower_res.layers = vec![ss_sys.layers[1].clone()];
    let mut follower_real = ss_sys.clone();
    follower_real.layers = vec![ss_sys.layers[1].clone()];
    let fol_res_95 = analysis_tone_thd(&follower_res, 95.0, -12.0);
    let fol_real_95 = analysis_tone_thd(&follower_real, 95.0, -12.0);
    assert!(
        fol_real_95.0 < fol_res_95.0 - 15.0,
        "class_a_ss_amp follower 95 Hz peak H2 ({:.1}) should drop >15 dB below resistor ({:.1})",
        fol_real_95.0,
        fol_res_95.0
    );
    let ss_real_95 = analysis_tone_thd(&ss_sys, 95.0, -12.0);
    assert!(
        (-74.0..=-66.0).contains(&ss_real_95.0) && ss_real_95.0 > fol_real_95.0 + 10.0,
        "class_a_ss_amp 95 Hz H2 ({:.1}) should floor at the JFET front end above follower alone ({:.1})",
        ss_real_95.0,
        fol_real_95.0
    );
    let ss_res_320 = analysis_tone_thd(&resistive_config("class_a_ss_amp"), 320.0, -12.0);
    let ss_real_320 = analysis_tone_thd(&ss_sys, 320.0, -12.0);
    assert!(
        ss_real_320.0 > ss_res_320.0 + 6.0,
        "class_a_ss_amp 320 Hz dip H2 ({:.1}) should rise >6 dB above resistor ({:.1})",
        ss_real_320.0,
        ss_res_320.0
    );
}

#[test]
fn a_low_impedance_headphone_raises_otl_h2() {
    // 4. tube_otl_headphone (OTL cathode follower, asymmetric 0.60 / 0.45):
    //    driving a 32-ohm dynamic headphone raises H2 to ~2 % (-33 dBc),
    //    matching the Koren cascade without overstating it.
    let otl_300 = analysis_tone_thd(&wiring::fitted_system("tube_otl_headphone"), 1_000.0, 0.0);
    let mut otl_32_cfg = wiring::fitted_system("tube_otl_headphone");
    otl_32_cfg.output_stage.as_mut().unwrap().load = Some(LoadRef::Archetype {
        id: "headphone_dynamic_32".into(),
    });
    let otl_32 = analysis_tone_thd(&otl_32_cfg, 1_000.0, 0.0);
    assert!(
        otl_32.0 > otl_300.0 + 12.0 && (-36.0..=-30.0).contains(&otl_32.0),
        "tube_otl_headphone 32 ohm H2 ({:.1}) should sit near ~2 % (-33 dBc), >12 dB above 300 ohm ({:.1})",
        otl_32.0,
        otl_300.0
    );
}

#[cfg(feature = "qualification")]
#[test]
fn qualification_feedback_h3_rises_with_frequency_before_h2() {
    // 5. Feedback presets' per-order treble tilt: loop gain drops at the
    //    harmonic frequency k * f, so H3 rises at a lower fundamental frequency
    //    than H2 (more rise from 1 kHz to 5 kHz for H3 than for H2). The
    //    pentode layer's tilt alone: the core layer is off.
    let mut pp_cfg = bench_config("pp_amp");
    for l in &mut pp_cfg.layers {
        if let HarmonicsLayer::Flux(f) = l {
            f.enabled = false;
        }
    }
    let pp_1k = analysis_tone_thd(&pp_cfg, 1_000.0, -6.0);
    let pp_5k = analysis_tone_thd(&pp_cfg, 5_000.0, -6.0);
    let pp_dh2 = pp_5k.0 - pp_1k.0;
    let pp_dh3 = pp_5k.1 - pp_1k.1;
    assert!(
        pp_dh2 > 0.5 && pp_dh3 > pp_dh2 + 1.0,
        "pp_amp 1->5 kHz rise: dH2 {pp_dh2:.2}, dH3 {pp_dh3:.2} (H3 should rise sooner than H2)"
    );

    let ss_fb = HarmonicsAnalysisConfig {
        enabled: true,
        layers: vec![
            audivane_protocol::harmonics_preset("solid_state_feedback")
                .unwrap()
                .layer
                .clone(),
        ],
        dc_block: true,
        system: None,
        output_stage: None,
        drive_follows_volume: None,
        volume_position: None,
    };
    let ss_1k = analysis_tone_thd(&ss_fb, 1_000.0, 0.0);
    let ss_5k = analysis_tone_thd(&ss_fb, 5_000.0, 0.0);
    let ss_dh2 = ss_5k.0 - ss_1k.0;
    let ss_dh3 = ss_5k.1 - ss_1k.1;
    assert!(
        ss_dh2 > 3.0 && ss_dh3 > ss_dh2 + 1.5,
        "solid_state_feedback 1->5 kHz rise: dH2 {ss_dh2:.2}, dH3 {ss_dh3:.2}"
    );

    // Preserve the shipped treble rise through the load and transformer
    // for both rectifiers. The circuit rises more steeply.
    for id in ["pp_amp", "pp_amp_tube_rectifier"] {
        let speaker = wiring::fitted_system(id);
        for cfg in [&speaker, &resistive_config(id)] {
            let rise =
                analysis_tone_thd(cfg, 10_000.0, 0.0).1 - analysis_tone_thd(cfg, 1_000.0, 0.0).1;
            assert!(rise > 4.0, "{id}: treble H3 rise {rise:.1} dB");
        }
    }
}

#[test]
fn push_pull_triode_keeps_the_small_signal_circuit_response() {
    // Check the whole PP triode system at small signal. The linked flux
    // layer and the output filter must together follow the circuit response.
    let triode = resistive_config("pp_triode_amp");
    let gain = |hz| analysis_spectrum(&triode, RATE_HZ, hz, -60.0).gain_db;
    let midband = gain(1_000.0);
    let bass = gain(10.0) - midband;
    let treble = gain(20_000.0) - midband;
    assert!(
        (-1.06..=-0.84).contains(&bass),
        "PP triode: 10 Hz gain {bass:.3} dB"
    );
    assert!(
        (-0.43..=-0.23).contains(&treble),
        "PP triode: 20 kHz gain {treble:.3} dB"
    );
}

/// `[H1, H3, H5]` amplitudes of `y` at `hz` (an integer number of cycles).
fn tone_lines(y: &[f64], hz: f64, rate: f64) -> [f64; 3] {
    let n = y.len() as f64;
    [1.0, 3.0, 5.0].map(|k| {
        let w = 2.0 * std::f64::consts::PI * k * hz / rate;
        let (mut re, mut im) = (0.0, 0.0);
        for (i, &v) in y.iter().enumerate() {
            re += v * (w * i as f64).cos();
            im -= v * (w * i as f64).sin();
        }
        2.0 * (re * re + im * im).sqrt() / n
    })
}

/// On a resistor here; the reactive speaker load runs under
/// `qualification`.
#[test]
fn pp_triode_signed_h2_tracks_the_pair_and_core_imbalance() {
    assert_pp_triode_signed_h2(true);
}

#[cfg(feature = "qualification")]
#[test]
fn qualification_pp_triode_signed_h2_tracks_the_imbalance_on_a_speaker() {
    assert_pp_triode_signed_h2(false);
}

fn assert_pp_triode_signed_h2(resistor: bool) {
    let base = harmonics_system("pp_triode_amp").unwrap().to_config();
    let phase = [20.0, 1_000.0].map(|hz| {
        let render = |mismatch, winding_direction| {
            let mut cfg = base.clone();
            let power = cfg.devices.iter_mut().find(|d| d.id == "power").unwrap();
            let HarmonicsDeviceKind::Amplifier(amp) = &mut power.kind else {
                unreachable!();
            };
            let CircuitModel::PpTriode(c) = &mut amp.circuit.as_mut().unwrap().model else {
                unreachable!();
            };
            c.mismatch_db = mismatch;
            let t = &mut c.transformer;
            let mean = 0.5 * (t.left_winding_ohm + t.right_winding_ohm);
            let offset = 0.5 * (t.right_winding_ohm - t.left_winding_ohm);
            t.left_winding_ohm = mean - winding_direction * offset;
            t.right_winding_ohm = mean + winding_direction * offset;
            if resistor {
                cfg.devices.iter_mut().find(|d| d.id == "load").unwrap().inputs[0].impedance =
                    LoadRef::Resistor { ohm: 8.0 };
            }
            let rate = 48_000.0;
            let mut stage = Harmonics::try_new(&cfg, rate, 1).unwrap();
            settled_stage_tone(&mut stage, rate, hz, -12.0).0
        };

        let [h2, h3] = render(0.0, 0.0);
        let changes = |plus: [Complex64; 2], minus: [Complex64; 2], name| {
            let positive = plus[0] - h2;
            let negative = minus[0] - h2;
            assert!(
                (positive + negative).norm() < 0.25 * positive.norm(),
                "resistor={resistor}, {hz} Hz, {name}: H2 changes {positive:?}, {negative:?}"
            );
            for altered_h3 in [plus[1], minus[1]] {
                let change = 20.0 * (altered_h3 / h3).norm().log10();
                assert!(
                    change.abs() < 1.0,
                    "resistor={resistor}, {hz} Hz, {name}: H3 changed {change:.2} dB"
                );
            }
            positive
        };
        let pair = changes(render(1.0, 0.0), render(-1.0, 0.0), "tube strength");
        let winding = changes(render(0.0, 1.0), render(0.0, -1.0), "winding DCR");
        assert!(
            winding.norm() > 0.01 * h2.norm() && pair.norm() > 3.0 * winding.norm(),
            "resistor={resistor}, {hz} Hz: pair contribution {pair:?}, winding contribution {winding:?}"
        );
        (-pair / winding).arg().to_degrees()
    });
    let [bass, midband] = phase;
    assert!(
        midband.abs() < 10.0 && (bass - midband).abs() > 15.0,
        "resistor={resistor}: relative H2 phase {bass:.1} degrees at 20 Hz, {midband:.1} degrees at 1 kHz"
    );
}

fn pp_folded_h3_db(cfg: &HarmonicsAnalysisConfig, rate: f64, input_dbfs: f64) -> f64 {
    let mut stage = Harmonics::try_analysis(cfg, rate, 1).unwrap();
    let hz = 10_015.0;
    let amp = 10f64.powf(input_dbfs / 20.0);
    let period: Vec<_> = (0..(rate / 5.0) as usize)
        .map(|i| amp * (std::f64::consts::TAU * hz * i as f64 / rate).cos())
        .collect();
    let mut out = period.repeat(15);
    for block in out.chunks_mut(256) {
        stage.process(&mut [block]);
    }
    let [h1, h3, _] = tone_lines(&out[out.len() - period.len()..], hz, rate);
    20.0 * (h3 / h1).log10()
}

#[test]
fn pp_triode_load_fit_does_not_fold_treble_h3() {
    for id in ["pp_triode_amp", "pp_triode_amp_mismatched"] {
        let cfg = wiring::fitted_system(id);
        for rate in [44_100.0, 48_000.0] {
            let h3_db = pp_folded_h3_db(&cfg, rate, 0.0);
            assert!(
                h3_db < -110.0,
                "{id}, {rate:.0} Hz: folded H3 {h3_db:.2} dBc"
            );
        }
    }
}

#[cfg(feature = "qualification")]
#[test]
fn qualification_pp_pentode_folded_h3_stays_below_shipped_limits() {
    for id in ["pp_amp", "pp_amp_tube_rectifier"] {
        let cfg = wiring::fitted_system(id);
        for (rate, quiet_limit, full_scale_limit) in
            [(44_100.0, -64.0, -44.0), (48_000.0, -62.0, -42.0)]
        {
            for (input_dbfs, limit_db) in [(-12.0, quiet_limit), (0.0, full_scale_limit)] {
                let h3_db = pp_folded_h3_db(&cfg, rate, input_dbfs);
                let case = format!("{id}, {rate:.0} Hz, {input_dbfs:.0} dBFS");
                println!("{case}: {h3_db:.2} dBc");
                assert!(
                    h3_db <= limit_db,
                    "{case}: folded H3 {h3_db:.2} dBc exceeds {limit_db:.0} dBc"
                );
            }
        }
    }
}

/// One amp at the two rates either side of the switch; both pentode amps
/// across the rates run under `qualification`.
#[test]
fn pp_pentode_load_oversampling_stops_at_high_playback_rates() {
    assert_pp_pentode_load_oversampling(&["pp_amp"], &[(220_500.0, 78), (240_000.0, 0)]);
}

#[cfg(feature = "qualification")]
#[test]
fn qualification_pp_pentode_load_oversampling_stops_at_high_playback_rates() {
    assert_pp_pentode_load_oversampling(
        &["pp_amp", "pp_amp_tube_rectifier"],
        &[
            (48_000.0, 78),
            (220_500.0, 78),
            (240_000.0, 0),
            (288_000.0, 0),
            (336_000.0, 0),
        ],
    );
}

fn assert_pp_pentode_load_oversampling(ids: &[&str], rates: &[(f64, usize)]) {
    for &id in ids {
        let cfg = wiring::fitted_system(id);
        let mut native = cfg.clone();
        let HarmonicsLayer::Chebyshev(layer) = &mut native.layers[0] else {
            panic!("{id} power stage must be a load-following layer");
        };
        layer.load_law.as_mut().unwrap().oversample = false;
        for &(rate, added_latency) in rates {
            let stage = Harmonics::try_analysis(&cfg, rate, 1).unwrap();
            let baseline = Harmonics::try_analysis(&native, rate, 1).unwrap();
            assert_eq!(
                stage.latency_frames(),
                baseline.latency_frames() + added_latency,
                "{id} at {rate} Hz"
            );
        }
    }
}

#[cfg(feature = "qualification")]
fn sag_tones(
    cfg: &HarmonicsAnalysisConfig,
    volume_db: f64,
) -> ([[f64; 3]; 3], audivane_dsp_core::harmonics::LiveLayer) {
    use audivane_dsp_core::harmonics::LiveLayer;

    let rate = 96_000.0;
    let run = |silence: usize, tone: usize| -> (Vec<f64>, LiveLayer) {
        let mut st = Harmonics::try_analysis(cfg, rate, 1).expect("builds");
        st.set_master_volume_db(volume_db);
        let mut out = Vec::with_capacity(silence + tone);
        let mut i = 0;
        while i < silence + tone {
            let len = 960.min(silence + tone - i);
            let mut buf: Vec<f64> = (i..i + len)
                .map(|j| {
                    if j < silence {
                        0.0
                    } else {
                        (2.0 * std::f64::consts::PI * 1000.0 * (j - silence) as f64 / rate).cos()
                    }
                })
                .collect();
            st.process(&mut [&mut buf]);
            out.extend_from_slice(&buf);
            i += len;
        }
        let mut live = [LiveLayer::default(); 1];
        st.live_layers(&mut live);
        out.drain(..silence);
        (out, live[0])
    };
    let (steady, live) = run(0, 3 * 96_000);
    let (burst, _) = run(96_000, 4_800);
    (
        [
            tone_lines(&steady[steady.len() - 19_200..], 1000.0, rate),
            tone_lines(&burst[..960], 1000.0, rate),
            tone_lines(&burst[3_840..4_800], 1000.0, rate),
        ],
        live,
    )
}

#[cfg(feature = "qualification")]
fn sag_pair(id: &str) -> (HarmonicsAnalysisConfig, HarmonicsAnalysisConfig) {
    use audivane_protocol::{DriveFollow, HarmonicsSupply};

    let mut cfg = wiring::fitted_system(id);
    cfg.drive_follows_volume = Some(DriveFollow::new(-20.0));
    let mut regulated = cfg.clone();
    for layer in &mut regulated.layers {
        if let HarmonicsLayer::Chebyshev(c) = layer
            && let Some(s) = &mut c.sag
        {
            s.supply = Some(HarmonicsSupply::Regulated);
        }
    }
    (cfg, regulated)
}

#[cfg(feature = "qualification")]
fn assert_sag(id: &str, [[high_gain, high_h3], [ref_gain, ref_h3], [idle_gain, _]]: [[f64; 2]; 3]) {
    assert!(ref_gain < -0.005, "{id}: sag at reference {ref_gain:.3} dB");
    assert!(ref_h3 > 0.0, "{id}: H3 under sag {ref_h3:+.2} dB");
    assert!(
        high_gain <= ref_gain + 1e-6,
        "{id}: {high_gain:.3} vs {ref_gain:.3}"
    );
    assert!(
        high_h3 > 0.0,
        "{id}: H3 under sag at +6 dB {high_h3:+.2} dB"
    );
    assert!(
        idle_gain.abs() < 0.02,
        "{id}: sag at -60 dB volume {idle_gain:.3} dB"
    );
}

/// Compare coherent windows until the gain and H3 have settled. One window
/// spans 100 tone cycles and both supported mains periods an integer number
/// of times. The previous window is discarded at each new drive.
#[cfg(feature = "qualification")]
#[test]
fn qualification_pp_amp_sag_settles_at_each_volume() {
    const RATE: f64 = 96_000.0;
    const WINDOW: usize = 9_600;
    let id = "pp_amp";
    let (cfg, regulated) = sag_pair(id);
    let mut sagging = Harmonics::try_analysis(&cfg, RATE, 1).unwrap();
    let mut regulated = Harmonics::try_analysis(&regulated, RATE, 1).unwrap();
    let source: Vec<_> = (0..WINDOW).map(|i| (TAU * i as f64 / 96.0).cos()).collect();
    let mut output = source.clone();
    let db = |v: f64| 20.0 * v.log10();
    let rows = [-14.0, -20.0, -60.0].map(|volume| {
        for stage in [&mut sagging, &mut regulated] {
            stage.set_master_volume_db(volume);
            stage.reset();
        }
        let mut previous: Option<[[f64; 2]; 2]> = None;
        for window in 0..30 {
            let spectra = [&mut sagging, &mut regulated].map(|stage| {
                output.copy_from_slice(&source);
                for block in output.chunks_mut(960) {
                    stage.process(&mut [block]);
                }
                let [h1, h3, _] = tone_lines(&output, 1000.0, RATE);
                [db(h1), db(h3 / h1)]
            });
            if let Some(old) = previous
                && spectra.iter().zip(old).all(|([h1, h3], [old_h1, old_h3])| {
                    (h1 - old_h1).abs() < 0.001 && (h3 - old_h3).abs() < 0.05
                })
            {
                let [[s1, s3], [r1, r3]] = spectra;
                println!(
                    "{id} at {volume} dB settled after {} frames",
                    (window + 1) * WINDOW
                );
                return [s1 - r1, s3 - r3];
            }
            previous = Some(spectra);
        }
        panic!("{id} at {volume} dB did not settle");
    });
    assert_sag(id, rows);
}

/// The push-pull amps' supplies under the drive follow: at the reference,
/// 6 dB above it and 20 and 40 dB below, steady and on a tone burst,
/// against the same amp on a regulated supply. A sagging rail makes loud
/// passages quieter and more distorted, and it follows the effective volume
/// back to idle as the drive falls.
#[cfg(feature = "qualification")]
#[test]
fn qualification_pp_amp_sag_follows_the_effective_volume() {
    let db = |v: f64| 20.0 * v.log10();
    for id in ["pp_amp", "pp_amp_tube_rectifier"] {
        let (cfg, regulated) = sag_pair(id);
        println!(
            "\n=== {id} sag (ported_2way_8, 96 kHz playback, 1 kHz, 0 dBFS, reference -20 dB; vs regulated) ==="
        );
        println!(
            "  {:>6} | {:>8} {:>6} {:>6} {:>6} {:>6} | {:>8} {:>8} {:>6} | {:>8}",
            "volume", "steady", "H3", "dH3", "H5", "dH5", "onset", "40 ms", "dH3", "rail dB"
        );
        let mut rows = Vec::new();
        for volume in [-14.0, -20.0, -40.0, -60.0] {
            let ([s, b0, b40], live) = sag_tones(&cfg, volume);
            let ([r, r0, r40], _) = sag_tones(&regulated, volume);
            let gain = db(s[0] / r[0]);
            let dh3 = db(s[1] / s[0]) - db(r[1] / r[0]);
            println!(
                "  {:>6.0} | {:>+8.3} {:>6.1} {:>+6.2} {:>6.1} {:>+6.2} | {:>+8.3} {:>+8.3} {:>+6.2} | {:>8.3}",
                volume,
                gain,
                db(s[1] / s[0]),
                dh3,
                db(s[2] / s[0]),
                db(s[2] / s[0]) - db(r[2] / r[0]),
                db(b0[0] / r0[0]),
                db(b40[0] / r40[0]),
                db(b40[1] / b40[0]) - db(r40[1] / r40[0]),
                live.sag_db,
            );
            rows.push((volume, gain, dh3));
        }
        let mut resistor = resistive_config(id);
        resistor.drive_follows_volume = cfg.drive_follows_volume;
        let (_, live) = sag_tones(&resistor, -20.0);
        println!(
            "  Nominal resistor at reference volume, combined rail loss {:.3} dB",
            live.sag_db
        );
        // Louder and closer to the edge: the rail sags more, and the sag
        // adds distortion rather than removing it; well below the reference
        // the supply stays near idle.
        assert_sag(
            id,
            [-14.0, -20.0, -60.0].map(|target| {
                let (_, gain, h3) = rows.iter().find(|(volume, ..)| *volume == target).unwrap();
                [*gain, *h3]
            }),
        );
    }
}
