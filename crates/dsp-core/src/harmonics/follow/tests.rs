//! Tests of the drive follow ([`super`]).

use super::super::{VolumePosition, coherent_dft, fitted_system, readout, tone_signal};
use super::build::direct_gain;
use super::plan::{fundamental_poly, horner, min_fundamental, signed_levels};
use super::*;
use crate::Stage;
use crate::harmonics::layer::Held;
use crate::harmonics::layer::load::applies as follows_load;
use crate::math::db::lin_to_db;
use audivane_protocol::ipc::{VOLUME_MAX_DB, VOLUME_MIN_DB};
use audivane_protocol::{
    ChebyshevLayer, DriveFollow, FLUX_SINGLE_ENDED_POWER_RATIO, FluxOutputLink, HarmonicSign,
    HarmonicsBias, HarmonicsSag, harmonics_preset,
};

fn preset(id: &str) -> HarmonicsLayer {
    harmonics_preset(id).expect("preset").to_layer()
}

/// `layer` linked to the output stage's transformer (`follow_output` on, at
/// the single-ended core's default ratio): it sits after the volume.
fn linked(layer: HarmonicsLayer) -> HarmonicsLayer {
    let HarmonicsLayer::Flux(mut f) = layer else {
        panic!("a flux layer")
    };
    f.follow_output = Some(FluxOutputLink {
        enabled: true,
        power_ratio: FLUX_SINGLE_ENDED_POWER_RATIO,
        headroom_db: 0.0,
    });
    HarmonicsLayer::Flux(f)
}

/// `c` with its volume control after layer `first_following`.
fn at_position(mut c: HarmonicsAnalysisConfig, first_following: u32) -> HarmonicsAnalysisConfig {
    c.volume_position = Some(VolumePosition { first_following });
    c
}

fn stage_of(layers: Vec<HarmonicsLayer>) -> HarmonicsAnalysisConfig {
    HarmonicsAnalysisConfig {
        enabled: true,
        layers,
        dc_block: true,
        system: None,
        output_stage: None,
        drive_follows_volume: None,
        volume_position: None,
    }
}

fn follow(mut c: HarmonicsAnalysisConfig, reference_db: f64) -> HarmonicsAnalysisConfig {
    c.drive_follows_volume = Some(DriveFollow::new(reference_db));
    c
}

fn cheb(drive_db: f64) -> ChebyshevLayer {
    let HarmonicsLayer::Chebyshev(mut l) = preset("se_triode_high_mu") else {
        panic!("a Chebyshev preset")
    };
    l.drive_db = drive_db;
    l
}

/// A layer with sag and bias at `drive_db`.
fn sagging(drive_db: f64) -> HarmonicsLayer {
    let mut l = cheb(drive_db);
    l.sag = Some(HarmonicsSag::new(2.0, 5.0, 50.0));
    l.bias = Some(HarmonicsBias::new(0.05, 20.0, 200.0));
    HarmonicsLayer::Chebyshev(l)
}

/// `layer` with H4 tilted (a low shelf rising 12 dB below 200 Hz, as its
/// own order's override).
fn tilt_h4(layer: HarmonicsLayer) -> HarmonicsLayer {
    let HarmonicsLayer::Chebyshev(mut l) = layer else {
        panic!("a Chebyshev layer")
    };
    let mut tilt = audivane_protocol::HarmonicsTilt::default();
    tilt.orders[2] = Some(audivane_protocol::OrderTilt {
        low: audivane_protocol::TiltShelf::new(200.0, 12.0),
        high: audivane_protocol::TiltShelf::new(2_000.0, 0.0),
    });
    l.tilt = Some(Box::new(tilt));
    HarmonicsLayer::Chebyshev(l)
}

/// A layer with bias alone (the supply's drive stays 1) at `drive_db`.
fn biased(drive_db: f64) -> HarmonicsLayer {
    let mut l = cheb(drive_db);
    l.bias = Some(HarmonicsBias::new(0.05, 20.0, 200.0));
    HarmonicsLayer::Chebyshev(l)
}

/// `layer` following the load (law at +0.5; with an output stage, a
/// load-following layer).
fn loaded(layer: HarmonicsLayer) -> HarmonicsLayer {
    let HarmonicsLayer::Chebyshev(mut l) = layer else {
        panic!("a Chebyshev layer")
    };
    l.load_law = Some(audivane_protocol::HarmonicsLoadLaw::new(0.5));
    HarmonicsLayer::Chebyshev(l)
}

/// `layers` into the single-ended triode amp's output stage.
fn load_stage(layers: Vec<HarmonicsLayer>) -> HarmonicsAnalysisConfig {
    let mut c = stage_of(layers);
    c.output_stage = Some(
        audivane_protocol::output_stage::output_stage_preset("set_triode")
            .expect("set_triode preset")
            .to_stage(None),
    );
    c
}

/// The number of load-following layers `stage` runs with the follow on (in
/// series, each layer's own stage): in their own cores, or in a clip core
/// with their load's emphasis.
fn following_loads(stage: &Harmonics) -> usize {
    let own: usize = stage
        .groups
        .iter()
        .map(|g| match g {
            LayerGroup::Load(g) if stage.follow.is_some() => g.cores.len(),
            LayerGroup::Clip(g) if stage.follow.is_some() => {
                g.cores.iter().filter(|c| c.emphasised()).count()
            }
            _ => 0,
        })
        .sum();
    own + stage.series.iter().map(following_loads).sum::<usize>()
}

/// A layer with `levels` (dBc, H2..=H9, `None`: off) and `signs` at drive 0.
fn levels(levels_db: [Option<f64>; 8], signs: [HarmonicSign; 8]) -> ChebyshevLayer {
    let mut l = cheb(0.0);
    l.levels_db = levels_db;
    l.signs = signs;
    l.invert_even = false;
    l.tilt = None;
    l.sag = None;
    l.bias = None;
    l.amount = 1.0;
    l
}

/// Music-like test signal: two tones and a low one, peaks near `peak`.
fn music(n: usize, rate: f64, peak: f64) -> Vec<f64> {
    (0..n)
        .map(|i| {
            let t = i as f64 / rate;
            peak * (0.5 * (2.0 * PI * 1_000.0 * t).sin()
                + 0.3 * (2.0 * PI * 3_100.0 * t).sin()
                + 0.2 * (2.0 * PI * 47.0 * t).sin())
        })
        .collect()
}

fn run(stage: &mut Harmonics, x: &[f64]) -> Vec<f64> {
    let mut y = x.to_vec();
    // Odd block sizes, so sub-blocks straddle blocks.
    let mut at = 0;
    for len in [97usize, 512, 33, 1024].iter().cycle() {
        if at >= y.len() {
            break;
        }
        let end = (at + len).min(y.len());
        stage.process(&mut [&mut y[at..end]]);
        at = end;
    }
    y
}

fn max_diff(a: &[f64], b: &[f64]) -> f64 {
    a.iter()
        .zip(b)
        .map(|(x, y)| (x - y).abs())
        .fold(0.0, f64::max)
}

/// [`max_diff`] of `b`, `k` samples late, against `a`, after the first
/// `skip` samples (a clip core's oversampling delay and its filters'
/// start).
fn max_diff_late(a: &[f64], b: &[f64], k: usize, skip: usize) -> f64 {
    max_diff(&a[skip..a.len() - k], &b[skip + k..])
}

use std::f64::consts::PI;

#[test]
fn the_stage_shares_one_offset_capped_at_its_smallest_headroom() {
    // A Chebyshev drive within -40..=+24 dB (past 0 dB it clips in its own
    // core); a flux layer's H3 within -120..=-3 dBc at 2 dB of H3 per dB.
    assert_eq!(
        layer_range(&HarmonicsLayer::Chebyshev(cheb(-6.0))),
        (-34.0, 30.0)
    );
    let HarmonicsLayer::Flux(mut fl) = preset("output_transformer") else {
        panic!("a flux preset")
    };
    fl.target_h3_db = -40.0;
    // Up to -3 dBc: a core may be driven into hard saturation.
    assert_eq!(
        layer_range(&HarmonicsLayer::Flux(fl.clone())),
        (-40.0, 18.5)
    );
    let cfg = follow(
        stage_of(vec![
            HarmonicsLayer::Chebyshev(cheb(-6.0)),
            linked(HarmonicsLayer::Flux(fl)),
            preset("tape_master"),
        ]),
        -20.0,
    );
    let plan = Plan::new(&cfg).unwrap();
    // The volume reaches 0 dB at most: +20 dB.
    assert_eq!(plan.reach, (-100.0, 20.0));
    // One offset for the stages after the volume: the driver goes on past
    // its curve's edge (drive -6 dB, its headroom 6 dB) and clips there; the
    // transformer it feeds stops at the edge.
    assert_eq!(plan.offset(0, 10.0), 10.0);
    assert_eq!(plan.offset(1, 10.0), 6.0);
    // Each keeps its own floor.
    assert_eq!(plan.offset(0, -50.0), -34.0);
    assert_eq!(plan.offset(1, -50.0), -40.0);
    // The tape was recorded before the volume: it holds its drive.
    assert_eq!(plan.offset(2, 10.0), 0.0);
    assert_eq!(plan.offset(2, -50.0), 0.0);
    let r = drive_readout(&at_volume(&cfg, -10.0)).unwrap();
    assert_eq!(r.offset_db, 10.0);
    assert_eq!(r.volume_db, -10.0);
    assert!(r.at_limit);
    assert_eq!(r.layers[0].drive_db, Some(4.0));
    assert!(!r.layers[0].held);
    assert_eq!(r.layers[1].offset_db, 6.0);
    assert!(r.layers[1].held);
    assert_eq!(r.layers[2].offset_db, 0.0);
    assert!(!r.layers[2].held);
    // An unlinked flux layer stands in the source chain ahead of the
    // volume too: it holds its drive like the tape.
    let HarmonicsLayer::Flux(flux) = preset("output_transformer") else {
        panic!("a flux preset")
    };
    let unlinked = follow(
        stage_of(vec![
            HarmonicsLayer::Chebyshev(cheb(-6.0)),
            HarmonicsLayer::Flux(flux),
        ]),
        -20.0,
    );
    let plan = Plan::new(&unlinked).unwrap();
    assert_eq!(plan.offset(1, 10.0), 0.0);
    assert_eq!(plan.offset(1, -50.0), 0.0);
    // Muted to silence (not finite): the offset holds.
    let mut st = Harmonics::try_analysis(&cfg, 48_000.0, 1).unwrap();
    st.set_master_volume_db(-26.0);
    assert_eq!(st.drive_offset_db(), Some(-6.0));
    st.set_master_volume_db(f64::NEG_INFINITY);
    let mut x = music(4_800, 48_000.0, 0.5);
    st.process(&mut [&mut x]);
    assert_eq!(st.drive_offset_db(), Some(-6.0));
    assert_readout_reports_the_played_offset();
}

fn assert_readout_reports_the_played_offset() {
    // set_amp's power triode has 5 dB of headroom above its drive. A
    // reference at -1 dB puts the top of the volume's own range 1 dB up: the
    // stage is not at any edge there, however far up the knob goes.
    let sys = fitted_system("set_amp");
    let shallow = follow(sys.clone(), -1.0);
    let r = drive_readout(&at_volume(&shallow, 0.0)).unwrap();
    assert!(!r.at_limit, "{r:?}");
    assert!((r.applied_db - 1.0).abs() < 1e-9);
    assert!((r.layers[1].offset_db - 1.0).abs() < 1e-9);
    // Referenced at -20 dB and turned up to 0, the volume asks 20 dB: the
    // power stage is past its edge (5 dB up) and clips there, driven the
    // whole 20 dB; its transformer stays at the edge.
    let cfg = follow(sys, -20.0);
    let r = drive_readout(&at_volume(&cfg, 0.0)).unwrap();
    assert!(r.at_limit);
    assert!((r.offset_db - 20.0).abs() < 1e-9);
    assert!((r.applied_db - 20.0).abs() < 1e-9);
    assert!((r.layers[1].offset_db - 20.0).abs() < 1e-9);
    assert!((r.layers[2].offset_db - 5.0).abs() < 1e-9);
    assert!(r.layers[2].held);
    // Below the cap the applied offset is the requested one.
    let r = drive_readout(&at_volume(&cfg, -30.0)).unwrap();
    assert!(!r.at_limit);
    assert!((r.applied_db - r.offset_db).abs() < 1e-9);
}

#[test]
fn the_volume_position_puts_layers_before_or_after_the_control() {
    // A source with its own tape and transformer stage, then a preamp with
    // its volume at the input: the first two layers hold, the triode stage
    // follows.
    let layers = vec![
        preset("tape_master"),
        linked(preset("output_transformer")),
        HarmonicsLayer::Chebyshev(cheb(-6.0)),
    ];
    let driven_tape = 12f64.min(layer_range(&layers[0]).1);
    for (position, expected) in [
        (2, [0.0, 0.0, 12.0]),
        (1, [0.0, 6.0, 12.0]),
        (0, [driven_tape, 6.0, 12.0]),
        (7, [0.0, 0.0, 0.0]),
    ] {
        let cfg = follow(at_position(stage_of(layers.clone()), position), -20.0);
        let plan = Plan::new(&cfg).unwrap();
        assert_eq!(
            std::array::from_fn(|i| plan.offset(i, 12.0)),
            expected,
            "{position}"
        );
    }
    // The tape's follow moves its audio: not the configured stage.
    let rate = 48_000.0;
    let x = music(9_600, rate, 0.5);
    let plain = stage_of(vec![preset("tape_master")]);
    let configured = Harmonics::try_analysis(&plain, rate, 1).unwrap();
    let followed = Harmonics::try_analysis(
        &follow(at_position(stage_of(vec![preset("tape_master")]), 0), -20.0),
        rate,
        1,
    )
    .unwrap();
    let expected = run(&mut configured.clone(), &x);
    let render = |knob| {
        let mut stage = followed.clone();
        stage.set_master_volume_db(knob);
        run(&mut stage, &x)
    };
    let d = max_diff(&expected, &render(-10.0));
    assert!(d > 1e-4, "the tape should move with the volume ({d:e})");
    assert!(max_diff(&expected, &render(-20.0)) < 1e-9);
}

#[test]
fn at_the_reference_the_layers_run_as_configured() {
    let rate = 96_000.0;
    let plain = stage_of(vec![
        HarmonicsLayer::Chebyshev(cheb(-6.0)),
        preset("output_transformer"),
        preset("tape_master"),
        sagging(-3.0),
        tilt_h4(sagging(-8.0)),
        tilt_h4(biased(-4.0)),
    ]);
    // The volume can take the Chebyshev layers past their edge: each runs
    // in a clip core, so at the reference the stage is the configured one
    // late by the oversampling (its filters flat to 20 kHz, the sag/bias
    // envelopes on their own supplies, `crate::harmonics::layer::clip`).
    let cfg = follow(plain.clone(), -20.0);
    let x = music(48_000, rate, 0.9);
    let mut a = Harmonics::try_analysis(&plain, rate, 1).unwrap();
    let mut b = Harmonics::try_analysis(&cfg, rate, 1).unwrap();
    b.set_master_volume_db(-20.0);
    assert!(b.clips());
    let k = b.latency_frames() - a.latency_frames();
    let (ya, yb) = (run(&mut a, &x), run(&mut b, &x));
    // (Each clipping sag layer runs on its own rail rather than the shared
    // supply: within -45 dB of full scale.)
    let d = max_diff_late(&ya, &yb, k, 4_800);
    assert!(d < 5e-3, "max difference {d:e}");
    // A tilted sag/bias layer alone: its harmonics as configured (a 100 Hz
    // tone, where the H4 shelf lifts its term).
    for layer in [tilt_h4(sagging(-6.0)), tilt_h4(biased(-6.0))] {
        let plain = stage_of(vec![layer]);
        let a = Harmonics::try_analysis(&plain, rate, 1).unwrap();
        let mut b = Harmonics::try_analysis(&follow(plain, -20.0), rate, 1).unwrap();
        b.set_master_volume_db(-20.0);
        let (ha, hb) = (
            simulated(&a, rate, 100.0, 0.0),
            simulated(&b, rate, 100.0, 0.0),
        );
        for (k, (x, y)) in ha.iter().zip(&hb).enumerate() {
            let tol = if *x > -80.0 { 0.3 } else { 1.0 };
            assert!((x - y).abs() < tol, "H{}: {y} against {x}", k + 2);
        }
    }
    // A Chebyshev layer alone: the configured curve, late, or with a
    // volume that stops at its edge the bank's terms bit for bit.
    let plain = stage_of(vec![HarmonicsLayer::Chebyshev(cheb(-6.0))]);
    let mut a = Harmonics::try_analysis(&plain, rate, 1).unwrap();
    let mut b = Harmonics::try_analysis(&follow(plain.clone(), -20.0), rate, 1).unwrap();
    b.set_master_volume_db(-20.0);
    let k = b.latency_frames();
    let d = max_diff_late(&run(&mut a, &x), &run(&mut b, &x), k, 4_800);
    assert!(d < 1e-4, "max difference {d:e}");
    let mut a = Harmonics::try_analysis(&plain, rate, 1).unwrap();
    let mut b = Harmonics::try_analysis(&follow(plain, -6.0), rate, 1).unwrap();
    b.set_master_volume_db(-6.0);
    assert_eq!(run(&mut a, &x), run(&mut b, &x));
}

#[test]
fn held_offsets_match_explicitly_shifted_stages() {
    let rate = 96_000.0;
    let input = music(48_000, rate, 0.9);
    assert_static_offsets(rate, &input);
    assert_loaded_offsets(rate, &input);
    assert_linked_flux_offsets(rate, &input);
}

fn assert_static_offsets(rate: f64, x: &[f64]) {
    // Each layer on its own: a static curve (in the bank) and biased or
    // tilted curves (on their own). The drive moves; the direct gain stays
    // the reference's (the stage built there plus the gain's difference
    // times the input).
    for layers in [
        vec![HarmonicsLayer::Chebyshev(cheb(-6.0))],
        vec![biased(-8.0)],
        vec![tilt_h4(biased(-5.0))],
    ] {
        // (Referenced 5 dB below the volume's top: the drives reach their
        // edge and no further, so the layers stay in the bank and their
        // cores.)
        let gain = |c: &HarmonicsAnalysisConfig| {
            Harmonics::try_analysis(c, rate, 1)
                .unwrap()
                .small_signal_gain()
        };
        let plain = stage_of(layers);
        let reference = gain(&plain);
        let followed = Harmonics::try_analysis(&follow(plain.clone(), -5.0), rate, 1).unwrap();
        for o in [-12.0, 4.0, 5.0] {
            let mut shifted = plain.clone();
            for l in &mut shifted.layers {
                if let HarmonicsLayer::Chebyshev(c) = l {
                    c.drive_db = shifted_drive(c.drive_db, o);
                }
            }
            let mut a = Harmonics::try_analysis(&shifted, rate, 1).unwrap();
            let gap = reference - a.small_signal_gain();
            assert!(gap.abs() > 1e-3, "offset {o}: the gain should differ");
            let mut b = followed.clone();
            b.set_master_volume_db(-5.0 + o);
            let ya: Vec<f64> = run(&mut a, x)
                .iter()
                .zip(x)
                .map(|(y, x)| y + gap * x)
                .collect();
            let d = max_diff(&ya, &run(&mut b, x));
            assert!(d < 1e-9, "offset {o}: max difference {d:e}");
        }
    }
}

/// A layer the volume can take past its edge runs in a clip core whose
/// drive the volume sets with the inverse gain after it: within the edge
/// it is the curve at that drive turned down to the reference's
/// small-signal gain (a volume control ahead of an amp, the level put back
/// after), so the stage built there times the two gains' ratio.
#[test]
fn a_clipping_layer_within_its_edge_is_its_curve_turned_down() {
    use HarmonicSign::{Negative as N, Positive as P};
    let rate = 96_000.0;
    let x = music(48_000, rate, 0.9);
    let mut l = levels(
        [
            Some(-30.0),
            Some(-25.0),
            None,
            Some(-50.0),
            None,
            None,
            None,
            None,
        ],
        [P, N, P, P, P, P, P, P],
    );
    l.drive_db = -6.0;
    let plain = stage_of(vec![HarmonicsLayer::Chebyshev(l.clone())]);
    let gain = |c: &HarmonicsAnalysisConfig| {
        Harmonics::try_analysis(c, rate, 1)
            .unwrap()
            .small_signal_gain()
    };
    let reference = gain(&plain);
    let cfg = follow(plain, -20.0);
    for o in [-12.0, -3.0, 0.0] {
        let mut at = l.clone();
        at.drive_db = shifted_drive(l.drive_db, o);
        let shifted = stage_of(vec![HarmonicsLayer::Chebyshev(at)]);
        let scale = reference / gain(&shifted);
        let mut a = Harmonics::try_analysis(&shifted, rate, 1).unwrap();
        let mut b = Harmonics::try_analysis(&cfg, rate, 1).unwrap();
        b.set_master_volume_db(-20.0 + o);
        assert!(b.clips());
        let ya: Vec<f64> = run(&mut a, &x).iter().map(|y| scale * y).collect();
        let k = b.latency_frames();
        let yb = run(&mut b, &x);
        let d = max_diff_late(&ya, &yb, k, 4_800);
        assert!(d < 1e-4, "offset {o}: max difference {d:e}");
        assert!((b.small_signal_gain() - reference).abs() < 1e-12);
    }
}

/// Harmonic levels (dBc, H2..=H5) of `stage` for a cosine at `freq`,
/// `level_db`, simulated through its `process`.
fn simulated(stage: &Harmonics, rate: f64, freq: f64, level_db: f64) -> [f64; 4] {
    let (mut buf, settle, n, w, _) = tone_signal(rate, freq, db_to_lin(level_db), 0.5, 0.25);
    let mut st = stage.clone();
    st.reset();
    st.process(&mut [&mut buf]);
    let h = coherent_dft(&buf[settle..], n, w);
    std::array::from_fn(|i| lin_to_db(h[i + 2].norm() / h[1].norm()))
}

#[test]
fn followed_readouts_match_plain_and_loaded_renders() {
    let rate = 96_000.0;
    let plain = stage_of(vec![
        HarmonicsLayer::Chebyshev(cheb(-6.0)),
        linked(preset("output_transformer")),
    ]);
    let loaded = load_stage(vec![
        loaded(HarmonicsLayer::Chebyshev(cheb(-8.0))),
        loaded(tilt_h4(HarmonicsLayer::Chebyshev(cheb(-7.0)))),
    ]);
    for (name, base) in [("plain", plain), ("loaded", loaded)] {
        let cfg = follow(base, -30.0);
        let [quiet, loud] = [(-40.0, -10.0), (-21.0, 9.0)].map(|(volume, offset)| {
            let cfg = at_volume(&cfg, volume);
            let r = readout(&cfg, rate, false).unwrap();
            let stage = Harmonics::try_analysis(&cfg, rate, 1).unwrap();
            assert_eq!(r.drive_follow.as_ref().unwrap().offset_db, offset);
            assert_eq!(stage.drive_offset_db(), Some(offset));
            for p in &r.points {
                let sim = simulated(&stage, rate, p.freq_hz, p.input_dbfs);
                for (i, (&got, &want)) in p.harmonics_db.iter().zip(&sim).enumerate() {
                    if want > -150.0 {
                        assert!(
                            (got - want).abs() < 0.05,
                            "{name}, {volume} dB, {} Hz {} dBFS H{}: readout {got} simulated {want}",
                            p.freq_hz, p.input_dbfs, i + 2
                        );
                    }
                }
            }
            r.points[0].harmonics_db[1]
        });
        assert!(loud > quiet + 6.0, "{name}: H3 at {quiet} and {loud} dBc");
    }
}

#[test]
fn a_volume_jump_ramps_without_a_click() {
    jump_without_a_click(&follow(ramp_load_layers(), -30.0), 48_000.0);
}

#[cfg(feature = "qualification")]
#[test]
fn qualification_an_unloaded_volume_jump_ramps_without_a_click() {
    let layers = vec![
        HarmonicsLayer::Chebyshev(cheb(-6.0)),
        preset("output_transformer"),
        preset("tape_master"),
        sagging(-10.0),
        tilt_h4(sagging(-12.0)),
        tilt_h4(biased(-9.0)),
    ];
    jump_without_a_click(&follow(stage_of(layers), -30.0), 48_000.0);
}

fn ramp_load_layers() -> HarmonicsAnalysisConfig {
    load_stage(vec![
        HarmonicsLayer::Chebyshev(cheb(-6.0)),
        loaded(HarmonicsLayer::Chebyshev(cheb(-8.0))),
        loaded(tilt_h4(HarmonicsLayer::Chebyshev(cheb(-7.0)))),
        loaded(sagging(-10.0)),
        loaded(tilt_h4(biased(-9.0))),
    ])
}

/// A 40 dB volume jump up on `cfg` (follow at -30 dB) ramps at the slew and
/// without a click.
fn jump_without_a_click(cfg: &HarmonicsAnalysisConfig, rate: f64) {
    let mut st = Harmonics::try_analysis(cfg, rate, 1).unwrap();
    st.set_master_volume_db(-50.0);
    let n = 24_000;
    let x: Vec<f64> = (0..n)
        .map(|i| 0.8 * (2.0 * PI * 997.0 * i as f64 / rate).sin())
        .collect();
    let mut y = x.clone();
    let mut offsets = Vec::new();
    for (b, chunk) in y.chunks_mut(256).enumerate() {
        if b == 20 {
            // A 40 dB jump up.
            st.set_master_volume_db(-10.0);
        }
        st.process_layers(&mut [chunk]);
        offsets.push(st.drive_offset_db().unwrap());
    }
    // The offset moves at most the slew per sample.
    let per_block = MAX_SLEW_DB_PER_S * 256.0 / rate;
    for w in offsets.windows(2) {
        assert!((w[1] - w[0]).abs() <= per_block + 1e-9, "{w:?}");
    }
    assert_eq!(*offsets.last().unwrap(), 20.0);
    let bound = db_to_lin(st.peak_gain_db());
    assert!(
        y.iter()
            .all(|v| v.is_finite() && v.abs() <= bound * (1.0 + 1e-12))
    );
    // The distortion `y − x` stays smooth: its second difference never
    // jumps past what the steady tone at the loud end has.
    let e: Vec<f64> = y.iter().zip(&x).map(|(y, x)| y - x).collect();
    let d2 = |r: std::ops::Range<usize>| {
        e[r.clone()]
            .windows(3)
            .map(|w| (w[2] - 2.0 * w[1] + w[0]).abs())
            .fold(0.0, f64::max)
    };
    let steady = d2(n - 4_800..n);
    let ramp = d2(20 * 256..20 * 256 + 9_600);
    // A chain sums its layers' ramps: 10 % over the steady end is still a
    // smooth ramp, not a click (a step would be orders larger).
    assert!(ramp <= 1.15 * steady, "ramp {ramp:e} steady {steady:e}");
}

#[test]
fn the_bound_holds_at_full_volume_and_at_the_clamps() {
    assert_followed_peak_bound([-80.0, -60.0, 0.0, 30.0, 40.0]);
    assert_loaded_layer_knee();
}

#[cfg(feature = "qualification")]
#[test]
fn qualification_the_peak_bound_holds_across_the_offset_sweep() {
    assert_followed_peak_bound((0..=48).map(|k| -80.0 + 2.5 * k as f64));
}

fn assert_followed_peak_bound(offsets: impl IntoIterator<Item = f64>) {
    let rate = 96_000.0;
    let layers = vec![
        HarmonicsLayer::Chebyshev(cheb(-6.0)),
        preset("output_transformer"),
        preset("tape_master"),
        sagging(-12.0),
    ];
    let cfg = follow(stage_of(layers.clone()), -40.0);
    let st = Harmonics::try_analysis(&cfg, rate, 1).unwrap();
    let bound = db_to_lin(st.peak_gain_db());
    assert!(bound.is_finite() && bound >= 1.0);
    // At the reference, the stage as configured is within it.
    let plain = Harmonics::try_analysis(&stage_of(layers.clone()), rate, 1).unwrap();
    assert!(plain.bound <= st.bound * (1.0 + 1e-12));
    // Held at any offset (full volume, +40 dB: every layer at the top of
    // its range; past the Chebyshev layers' clamp), full-scale squares and
    // sines stay within it without the hold.
    for o in offsets {
        let mut stage = st.clone();
        stage.bound = f64::INFINITY;
        stage.set_master_volume_db(-40.0 + o);
        for k in 0..2 {
            let x: Vec<f64> = (0..4_800)
                .map(|i| match k {
                    0 => (2.0 * PI * 41.0 * i as f64 / rate).sin(),
                    _ => {
                        if (i / 37) % 2 == 0 {
                            1.0
                        } else {
                            -1.0
                        }
                    }
                })
                .collect();
            let peak = run(&mut stage, &x)
                .iter()
                .fold(0.0, |m: f64, v| m.max(v.abs()));
            assert!(peak <= st.bound, "offset {o}: {peak} over {}", st.bound);
        }
    }
    // Full-scale squares, sines and steps through volume jumps stay within
    // it; music-like signals never reach it.
    let mut stage = st.clone();
    let mut reached = 0usize;
    for (k, v) in [-100.0, 0.0, -60.0, 0.0, -40.0, 0.0]
        .into_iter()
        .enumerate()
    {
        stage.set_master_volume_db(v);
        let x: Vec<f64> = (0..9_600)
            .map(|i| match k % 3 {
                0 => {
                    if (i / 37) % 2 == 0 {
                        1.0
                    } else {
                        -1.0
                    }
                }
                1 => (2.0 * PI * 41.0 * i as f64 / rate).sin(),
                _ => {
                    if i < 4_800 {
                        1.0
                    } else {
                        -1.0
                    }
                }
            })
            .collect();
        let y = run(&mut stage, &x);
        for &v in &y {
            assert!(v.abs() <= st.bound * (1.0 + 1e-12), "{v} over {}", st.bound);
        }
    }
    let mut stage = st.clone();
    for v in [-40.0, 0.0, -20.0, 0.0] {
        stage.set_master_volume_db(v);
        let x = music(19_200, rate, 0.99);
        let y = run(&mut stage, &x);
        reached += y
            .iter()
            .filter(|v| v.abs() >= st.bound * (1.0 - 1e-9))
            .count();
    }
    assert_eq!(reached, 0, "the hold was reached on music");
}

/// One system per layer family (a SET with its linked core, a PP pentode
/// with its load-following layer, tape into tubes); `qualification` runs
/// every system at more volumes.
#[test]
fn stock_layer_families_build_with_internal_follow() {
    let systems = ["set_amp", "pp_amp", "tape_then_tubes"];
    assert_followed_systems(&systems, &[VOLUME_MIN_DB, VOLUME_MAX_DB], [3, 3]);
}

#[cfg(feature = "qualification")]
#[test]
fn qualification_every_system_builds_with_the_follow() {
    let systems = [
        "set_amp",
        "set_amp_cancel",
        "set_amp_cathode_bias",
        "pp_amp",
        "pp_amp_tube_rectifier",
        "pp_triode_amp",
        "class_d_amp",
        "tape_mastering",
        "tape_then_tubes",
        "tube_pre_ss_power",
    ];
    assert_followed_systems(
        &systems,
        &[VOLUME_MIN_DB, -60.0, -35.0, -5.0, VOLUME_MAX_DB],
        [4, 3],
    );
}

fn assert_followed_systems(
    system_ids: &[&str],
    volumes: &[f64],
    [min_linked, min_loads]: [usize; 2],
) {
    let rate = 96_000.0;
    let (mut linked, mut loads) = (0, 0);
    for &id in system_ids {
        let plain_cfg = fitted_system(id);
        let cfg = follow(plain_cfg.clone(), -20.0);
        validate(&cfg).unwrap_or_else(|e| panic!("{id}: {e}"));
        let st = Harmonics::try_analysis(&cfg, rate, 2).unwrap_or_else(|e| panic!("{id}: {e}"));
        let plain = Harmonics::try_analysis(&plain_cfg, rate, 2).unwrap();
        // Its load-following layers follow too.
        loads += following_loads(&st);
        // Louder reaches more: the bound covers at least the reference.
        assert!(st.peak_gain_db() >= plain.peak_gain_db() - 1e-9, "{id}");
        // At the reference it is the system as configured; across the
        // volume's range it stays finite.
        let x = music(9_600, rate, 0.9);
        let run2 = |st: &mut Harmonics| {
            let (mut l, mut r) = (x.clone(), x.clone());
            st.process(&mut [&mut l, &mut r]);
            l
        };
        // The followed clip core and the plain load or tape core can add
        // different delays. Align whichever render is later.
        let mut at_ref = st.clone();
        at_ref.set_master_volume_db(-20.0);
        let mut p = plain.clone();
        let followed_delay = at_ref.latency_frames();
        let plain_delay = p.latency_frames();
        let followed = run2(&mut at_ref);
        let plain = run2(&mut p);
        let d = if followed_delay >= plain_delay {
            max_diff_late(&plain, &followed, followed_delay - plain_delay, 2_400)
        } else {
            max_diff_late(&followed, &plain, plain_delay - followed_delay, 2_400)
        };
        assert!(d < 2e-3, "{id}: at the reference, max difference {d:e}");
        for &v in volumes {
            let mut s = st.clone();
            s.set_master_volume_db(v);
            let y = run2(&mut s);
            assert!(y.iter().all(|v| v.is_finite()), "{id} at {v} dB");
        }
        // A linked flux layer stops at the stage's clipping edge: it sees no
        // more than the amp's clipped output.
        let resolved = plain_cfg.resolve_flux_links();
        let plan = Plan::new(&follow(resolved.clone().into_owned(), -20.0)).unwrap();
        let readout = drive_readout(&at_volume(&cfg, 0.0)).unwrap();
        // The edge (`None`: a system ahead of the volume throughout, as the
        // tape on its own is).
        let top = plan.top;
        for (i, l) in plain_cfg.layers.iter().enumerate() {
            match l {
                HarmonicsLayer::Flux(f) if f.follow_output.is_some() => {
                    linked += 1;
                    let top = top.expect("a linked core follows the volume");
                    let own = layer_range(&resolved.layers[i]).1.min(plan.reach.1);
                    assert_eq!(plan.ranges[i].1, own.min(top), "{id}");
                    let at = readout.layers.iter().find(|l| l.layer == i as u32).unwrap();
                    assert_eq!(at.offset_db, plan.offset(i, 20.0), "{id}");
                }
                HarmonicsLayer::Hysteresis(_) if top.is_none() => {
                    // A system ahead of the volume throughout (the tape on
                    // its own): every layer holds its drive.
                    assert!(!follows_volume(&plain_cfg, i), "{id}");
                    let at = readout.layers.iter().find(|l| l.layer == i as u32).unwrap();
                    assert_eq!(at.offset_db, 0.0, "{id}");
                }
                HarmonicsLayer::Hysteresis(_) => {
                    // A tape's distortion was fixed before the volume, so a
                    // system only takes it with the pot if the pot is
                    // upstream of the tape.
                    let after = plain_cfg
                        .volume_position
                        .expect("systems set their volume position")
                        .follows(i);
                    assert_eq!(follows_volume(&plain_cfg, i), after, "{id}");
                }
                _ => {}
            }
        }
    }
    assert!(
        linked >= min_linked,
        "the systems' linked flux layers ({linked})"
    );
    assert!(
        loads >= min_loads,
        "the systems' load-following layers ({loads})"
    );
}

#[test]
fn a_linked_core_is_driven_no_further_than_its_power_stage() {
    // set_amp referenced at -20 dB: its power triode (drive -5 dB) reaches
    // its curve's edge 5 dB up. Turned up 15 dB, the tube clips past it and
    // the transformer it feeds stays at the edge (it sees no more than the
    // clipped tube delivers); turned down, the core follows freely.
    let cfg = follow(fitted_system("set_amp"), -20.0);
    let (power, core) = (1, 2);
    assert!(matches!(&cfg.layers[core], HarmonicsLayer::Flux(f) if f.follow_output.is_some()));
    for (volume, tube, want) in [(-5.0, 15.0, 5.0), (-17.0, 3.0, 3.0), (-40.0, -20.0, -20.0)] {
        let r = drive_readout(&at_volume(&cfg, volume)).unwrap();
        let at = |i: usize| r.layers.iter().find(|l| l.layer == i as u32).unwrap();
        assert!((at(power).offset_db - tube).abs() < 1e-9, "{volume}: power");
        assert!((at(core).offset_db - want).abs() < 1e-9, "{volume}: core");
    }
    // The plan holds the core at its feeder's edge, below its own top.
    let resolved = follow(cfg.resolve_flux_links().into_owned(), -20.0);
    let plan = Plan::new(&resolved).unwrap();
    assert!((plan.ranges[core].1 - 5.0).abs() < 1e-12);
    assert!(plan.ranges[core].1 < layer_range(&resolved.layers[core]).1);
    // Past the tube's edge the core puts out exactly what it does at the
    // edge (alone, the edge pinned from the whole system); the tube goes
    // on clipping.
    let rate = 96_000.0;
    let mut alone = super::resolved(&cfg).into_owned();
    alone
        .layers
        .retain(|l| matches!(l, HarmonicsLayer::Flux(_)));
    let mut pair = cfg.clone();
    pair.layers.remove(0);
    let tone: Vec<f64> = (0..48_000)
        .map(|n| 0.9 * (std::f64::consts::TAU * 34.5 * n as f64 / rate).sin())
        .collect();
    let out = |prepared: &Harmonics, v: f64| {
        let mut st = prepared.clone();
        st.set_master_volume_db(v);
        let mut y = tone.clone();
        st.process_layers(&mut [&mut y]);
        // After the offset's ramp settles.
        y.split_off(24_000)
    };
    let alone = Harmonics::try_analysis(&alone, rate, 1).unwrap();
    let pair = Harmonics::try_analysis(&pair, rate, 1).unwrap();
    let d = max_diff(&out(&alone, -5.0), &out(&alone, -15.0));
    assert!(d < 1e-12, "past the edge the core stays put: {d:e}");
    assert!(
        max_diff(&out(&alone, -15.0), &out(&alone, -25.0)) > 1e-4,
        "below it, it moves"
    );
    assert!(
        max_diff(&out(&pair, -5.0), &out(&pair, -15.0)) > 1e-4,
        "past it, the tube clips harder"
    );
    assert_cap_without_an_output_network(&cfg, core);
}

#[test]
fn a_series_layer_keeps_its_place_relative_to_the_volume() {
    // tape_then_tubes: the tape ahead of the pot, the amp and its core
    // after. Moving the pot behind the amp must also hold that middle
    // layer, even though its substage keeps its original layer index.
    let rate = 48_000.0;
    let cfg = follow(fitted_system("tape_then_tubes"), -20.0);
    let st = Harmonics::try_analysis(&cfg, rate, 1).unwrap();
    assert_eq!(st.series.len(), 3, "three active layers in series");
    let at = |v: f64| {
        let mut s = st.clone();
        s.set_master_volume_db(v);
        s.series
            .iter()
            .enumerate()
            .map(|(i, l)| {
                let o = l.drive_offset_db().expect("the follow is on");
                l.follow.as_ref().map_or(o, |f| f.plan.offset(i, o))
            })
            .collect::<Vec<_>>()
    };
    // The tape holds; the amp (drive -6 dB) and the core take the shared
    // offset, the amp clipping past its edge 6 dB up and the core held
    // there.
    for (v, amp, core) in [
        (-32.0, -12.0, -12.0),
        (-14.0, 6.0, 6.0),
        (-10.0, 10.0, 6.0),
        (0.0, 20.0, 6.0),
    ] {
        let o = at(v);
        assert_eq!(o[0], 0.0, "tape at {v} dB: {o:?}");
        assert_eq!(o[1], amp, "amp at {v} dB: {o:?}");
        assert_eq!(o[2], core, "core at {v} dB: {o:?}");
    }
    // The serial reference uses the independently expected offsets:
    // held tape, amp at +10 dB, linked core at its +6 dB cap.
    assert!(st.shared_supply.is_none());
    let input = music(9_600, rate, 0.85);
    let mut reference = input.clone();
    for (mut layer, volume) in st.series.clone().into_iter().zip([-20.0, -10.0, -14.0]) {
        layer.set_master_volume_db(volume);
        layer.process(&mut [&mut reference]);
    }
    let mut actual = input;
    let mut whole = st.clone();
    whole.set_master_volume_db(-10.0);
    whole.process_layers(&mut [&mut actual]);
    assert!(reference.iter().any(|x| x.abs() > 0.1));
    let error = max_diff(&actual, &reference);
    assert!(
        error < 1e-12,
        "serial offset assignments differ by {error:e}"
    );

    let pot_after_amp = at_position(cfg.clone(), 2);
    let st = Harmonics::try_analysis(&pot_after_amp, rate, 1).unwrap();
    let amp = st.series[1].follow.as_ref().unwrap();
    assert_eq!(
        amp.plan.offset(1, -12.0),
        0.0,
        "amp before the pot holds its drive"
    );

    // And playback moves: the amp's H2 of a full-scale 1 kHz tone grows with
    // the volume, and the readout is what it plays. (H3 at 1 kHz stays: the
    // tape ahead of the control leads it at every volume.)
    let h = |v: f64| {
        let c = at_volume(&cfg, v);
        let r = readout(&c, rate, false).unwrap();
        let p = r
            .points
            .iter()
            .find(|p| p.freq_hz == 1_000.0 && p.input_dbfs == 0.0)
            .unwrap();
        let stage = Harmonics::try_analysis(&c, rate, 1).unwrap();
        let sim = simulated(&stage, rate, 1_000.0, 0.0);
        (p.harmonics_db[0], p.harmonics_db[1], sim[0], sim[1])
    };
    let (quiet, loud) = (h(-32.0), h(-10.0));
    assert!(
        loud.0 > quiet.0 + 6.0,
        "1 kHz H2 {:.2} -> {:.2}",
        quiet.0,
        loud.0
    );
    assert!(
        (loud.0 - loud.2).abs() < 0.05 && (loud.1 - loud.3).abs() < 0.05,
        "1 kHz: readout {} / {}, playback {} / {}",
        loud.0,
        loud.1,
        loud.2,
        loud.3
    );
}

#[cfg(feature = "qualification")]
#[test]
fn qualification_tape_layers_hold_their_drive_at_every_volume() {
    // A tape's distortion was fixed when it was recorded: with the volume
    // far down or all the way up, the tape's layer is the configured one,
    // bit for bit, and only the amp stages after the volume move.
    let rate = 48_000.0;
    let x = music(9_600, rate, 0.7);
    for tape in ["tape_master", "tape_vintage"] {
        let plain = stage_of(vec![preset(tape)]);
        let cfg = follow(plain.clone(), -20.0);
        let mut a = Harmonics::try_analysis(&plain, rate, 1).unwrap();
        let ya = run(&mut a, &x);
        for v in [-60.0, -30.0, -20.0, 0.0] {
            let mut b = Harmonics::try_analysis(&cfg, rate, 1).unwrap();
            b.set_master_volume_db(v);
            assert_eq!(b.drive_offset_db(), Some(v + 20.0));
            let d = max_diff(&ya, &run(&mut b, &x));
            assert!(d < 1e-12, "{tape} at {v} dB: max difference {d:e}");
        }
    }
}

#[test]
fn an_unlinked_transformer_stays_before_the_master() {
    let rate = 48_000.0;
    let x = music(9_600, rate, 0.7);
    // An unlinked flux layer is a transformer in the source chain too.
    let plain = stage_of(vec![
        preset("output_transformer"),
        HarmonicsLayer::Chebyshev(cheb(-6.0)),
    ]);
    let cfg = follow(plain.clone(), -20.0);
    let mut a = Harmonics::try_analysis(&plain, rate, 1).unwrap();
    let ya = run(&mut a, &x);
    let mut b = Harmonics::try_analysis(&cfg, rate, 1).unwrap();
    // Below the driver's floor: the flux layer stays put either way.
    b.set_master_volume_db(-70.0);
    let r = drive_readout(&at_volume(&cfg, -70.0)).unwrap();
    assert_eq!(r.layers[0].offset_db, 0.0);
    assert!(!r.layers[0].held);
    // The driver moves, so the whole differs from the configured stage's.
    assert!(max_diff(&ya, &run(&mut b, &x)) > 1e-4);
    // A pot after a tape but before the amp: the tape holds, the amp moves.
    let mut positioned = stage_of(vec![
        preset("tape_master"),
        HarmonicsLayer::Chebyshev(cheb(-6.0)),
    ]);
    positioned.volume_position = Some(VolumePosition { first_following: 1 });
    let cfg = follow(positioned.clone(), -20.0);
    let plan = Plan::new(&cfg).unwrap();
    assert_eq!(plan.offset(0, 10.0), 0.0);
    assert_eq!(plan.offset(1, 10.0), 10.0);
}

/// Spectrum and THD from the same coherent render. THD is the power
/// ratio of H2 through H15 to the fundamental.
fn spectrum_and_thd(config: &HarmonicsAnalysisConfig, rate: f64) -> ([f64; 4], f64) {
    let mut stage = Harmonics::try_analysis(config, rate, 1).unwrap();
    let (mut buf, settle, n, w, _) = tone_signal(rate, 1_000.0, 1.0, 0.5, 0.25);
    stage.process(&mut [&mut buf]);
    let h = coherent_dft(&buf[settle..], n, w);
    let f = h[1].norm();
    let thd = h[2..16].iter().map(|v| (v.norm() / f).powi(2)).sum();
    (std::array::from_fn(|i| lin_to_db(h[i + 2].norm() / f)), thd)
}

/// H2..H5 (dBc) of a full-scale 1 kHz tone through `config`.
fn harmonics_at_1k(config: &HarmonicsAnalysisConfig, rate: f64) -> [f64; 4] {
    let stage = Harmonics::try_analysis(config, rate, 1).unwrap();
    simulated(&stage, rate, 1_000.0, 0.0)
}

#[test]
fn distortion_rises_towards_the_loaded_set_knee() {
    assert_distortion_trend("set_amp", -15.0, &[-35.0, -20.0, -16.0]);
}

#[cfg(feature = "qualification")]
#[test]
fn qualification_distortion_never_falls_as_the_volume_rises() {
    for (id, edge) in [
        ("set_amp", -15.0),
        ("set_amp_cancel", -16.5),
        ("pp_triode_amp", -16.0),
    ] {
        assert_distortion_trend(
            id,
            edge,
            &[-40.0, -35.0, -30.0, -25.0, -20.0, -15.0, -10.0, -5.0, 0.0],
        );
    }
}

fn assert_distortion_trend(id: &str, edge: f64, volumes: &[f64]) {
    // Every stage after the volume is driven harder as it goes up, and past
    // its edge each clips the way its device does, so distortion never
    // falls as the volume goes up (an amp that gets cleaner as it is turned
    // up would be a driver's inverted H2 cancelling more of a power stage's
    // that stopped). Up to 5 dB past the edge THD, H2 and H3 each rise.
    // Further up a single-ended stage blocked toward cutoff clips
    // one-sided, its H3 giving way to the even orders (a half-wave's
    // spectrum has none), and a push-pull pair's blocking pulls both halves
    // toward cutoff: its crossover's H3 cancels the clipping's for a few dB
    // on a steady overload (THD dips by about 2 dB 10 to 15 dB past the
    // edge, then rises again; without blocking it rises throughout).
    let rate = 48_000.0;
    let power = |h: &[f64; 4]| h.iter().map(|d| db_to_lin(2.0 * d)).sum::<f64>();
    let cfg = follow(fitted_system(id), -20.0);
    let mut last: Option<[f64; 4]> = None;
    let mut last_thd = 0.0;
    for &v in volumes {
        let (h, thd) = spectrum_and_thd(&at_volume(&cfg, v), rate);
        let floor = if v <= edge + 5.0 { 1.0 } else { 0.5 };
        assert!(
            thd >= floor * last_thd,
            "{id} at {v} dB: THD {last_thd:e} to {thd:e}"
        );
        last_thd = thd;
        if let Some(prev) = last {
            // H2 and H3 (the orders the cancellation acts on). Higher
            // orders can still cancel between the stages.
            for (k, (now, was)) in h.iter().zip(&prev).enumerate().take(2) {
                if *was > -150.0 && v <= edge + 5.0 {
                    assert!(
                        *now >= was - 0.1,
                        "{id} at {v} dB: H{} fell from {was:.1} to {now:.1}",
                        k + 2
                    );
                }
            }
        }
        last = Some(h);
    }
    // Past the edge it clips: the low orders' sum rises fast.
    let at_edge = power(&harmonics_at_1k(&at_volume(&cfg, edge), rate));
    let above = power(&harmonics_at_1k(&at_volume(&cfg, edge + 10.0), rate));
    assert!(
        above > 4.0 * at_edge,
        "{id}: {at_edge:e} at the edge, {above:e} above"
    );
}

fn assert_cap_without_an_output_network(base: &HarmonicsAnalysisConfig, core: usize) {
    // The linked core's cap comes from the feeder even when the output
    // network is disabled or absent.
    let mut off = base.clone();
    off.output_stage.as_mut().unwrap().enabled = false;
    let mut none = base.clone();
    none.output_stage = None;
    let offset = |c: &HarmonicsAnalysisConfig| {
        let r = drive_readout(c).unwrap();
        assert!(r.at_limit);
        r.layers
            .iter()
            .find(|l| l.layer == core as u32)
            .unwrap()
            .offset_db
    };
    let h3 = |c: &HarmonicsAnalysisConfig| {
        let stage = Harmonics::try_analysis(c, 96_000.0, 1).unwrap();
        simulated(&stage, 96_000.0, 40.0, 0.0)[1]
    };
    let (on_off, on_none) = (
        offset(&at_volume(&off, 0.0)),
        offset(&at_volume(&none, 0.0)),
    );
    assert!((offset(&at_volume(base, 0.0)) - 5.0).abs() < 1e-9);
    assert!((on_off - 5.0).abs() < 1e-9, "stage off: {on_off}");
    assert!((on_none - 5.0).abs() < 1e-9, "no stage: {on_none}");
    let (h3_on, h3_off) = (h3(base), h3(&off));
    assert!(
        h3_off < -40.0,
        "stage off, capped: H3 {h3_off} dBc (uncapped it was -16.4)"
    );
    // The stage on shapes the bass across 40 Hz (the fundamental more than
    // its third harmonic): the difference is the response, not the cap.
    assert!(h3_on > h3_off, "{h3_on} against {h3_off}");
}

#[test]
fn a_readout_keys_on_its_cores_caps() {
    // Trace the linked core with the cap pinned from its feeder.
    // The only difference between the readouts is that cap.
    let mut before =
        super::resolved(&at_volume(&follow(fitted_system("set_amp"), -20.0), -5.0)).into_owned();
    before
        .layers
        .retain(|l| matches!(l, HarmonicsLayer::Flux(_)));
    before.drive_follows_volume.as_mut().unwrap().stage_cap_db = Some(5.0);
    let h3_at_40 = |c: &HarmonicsAnalysisConfig| {
        let r = readout(c, 48_000.0, false).unwrap();
        r.points
            .iter()
            .find(|p| p.freq_hz == 40.0 && p.input_dbfs == 0.0)
            .unwrap()
            .harmonics_db[1]
    };
    let mut after = before.clone();
    after.drive_follows_volume.as_mut().unwrap().stage_cap_db = Some(0.0);
    crate::harmonics::clear_readout_caches();
    let first = h3_at_40(&before);
    let warm = h3_at_40(&after);
    crate::harmonics::clear_readout_caches();
    let cold = h3_at_40(&after);
    assert!(
        (first - cold).abs() > 1.0,
        "the cap must change H3: {first} vs {cold}"
    );
    assert_eq!(warm.to_bits(), cold.to_bits());
}

fn assert_linked_flux_offsets(rate: f64, x: &[f64]) {
    let mut plain = fitted_system("set_amp");
    plain
        .layers
        .retain(|l| matches!(l, HarmonicsLayer::Flux(f) if f.follow_output.is_some()));
    plain.layers.truncate(1);
    // The systems store the fields their link derives; move the stored
    // target so the derivation shows.
    if let HarmonicsLayer::Flux(f) = &mut plain.layers[0] {
        f.target_h3_db += 6.0;
    }
    let resolved = plain.resolve_flux_links().into_owned();
    let (HarmonicsLayer::Flux(own), HarmonicsLayer::Flux(run)) =
        (&plain.layers[0], &resolved.layers[0])
    else {
        panic!("a flux layer")
    };
    assert_ne!(
        own.target_h3_db, run.target_h3_db,
        "the link derives the target"
    );
    let cfg = follow(plain.clone(), -30.0);
    let followed = Harmonics::try_analysis(&cfg, rate, 1).unwrap();
    let layers_only = |st: &mut Harmonics| {
        let mut y = x.to_vec();
        st.process_layers(&mut [&mut y]);
        y
    };
    for o in [-9.0, 6.0] {
        let h = db_to_lin(o);
        let mut a =
            Harmonics::try_single_layer_scaled(&resolved, rate, 1, &[h], &[], true, None).unwrap();
        let mut b = followed.clone();
        b.set_master_volume_db(-30.0 + o);
        let d = max_diff(&layers_only(&mut a), &layers_only(&mut b));
        assert!(d < 1e-9, "offset {o}: max difference {d:e}");
    }
    // Its range is the derived target's.
    let r = drive_readout(&at_volume(&cfg, VOLUME_MAX_DB)).unwrap();
    let (_, hi) = layer_range(&resolved.layers[0]);
    assert!((r.layers[0].offset_db - hi.min(30.0)).abs() < 1e-12);
}

#[test]
fn split_channels_follow_the_volume_as_the_whole() {
    let rate = 48_000.0;
    let cfg = follow(
        stage_of(vec![
            HarmonicsLayer::Chebyshev(cheb(-6.0)),
            preset("tape_master"),
        ]),
        -30.0,
    );
    let mut whole = Harmonics::try_analysis(&cfg, rate, 2).unwrap();
    let mut parts = whole.clone().split_channels();
    let l = music(9_600, rate, 0.7);
    let r = music(9_600, rate, 0.5);
    let (mut wl, mut wr) = (l.clone(), r.clone());
    let (mut pl, mut pr) = (l.clone(), r.clone());
    for (i, ((a, b), (c, d))) in wl
        .chunks_mut(480)
        .zip(wr.chunks_mut(480))
        .zip(pl.chunks_mut(480).zip(pr.chunks_mut(480)))
        .enumerate()
    {
        let v = if i % 4 < 2 { -40.0 } else { -12.0 };
        whole.set_master_volume_db(v);
        for p in &mut parts {
            p.set_master_volume_db(v);
        }
        whole.process(&mut [a, b]);
        parts[0].process(&mut [c]);
        parts[1].process(&mut [d]);
    }
    assert_eq!(wl, pl);
    assert_eq!(wr, pr);
}

#[test]
fn the_fundamental_polynomial_is_the_curves() {
    let mut raw = [0.0; HARMONICS_ORDERS];
    for (i, r) in raw.iter_mut().enumerate() {
        *r = if i % 3 == 0 { -0.07 } else { 0.05 } / (i + 1) as f64;
    }
    let c = fundamental_poly(&raw);
    for d in [1.0, 0.7, 0.3, 0.05] {
        let g = harmonic_amplitudes(raw, d)[1] / d;
        assert!((horner(&c, d * d) - g).abs() < 1e-14, "drive {d}");
    }
    assert!((horner(&c, 1.0) - 1.0).abs() < 1e-14);
}

#[test]
fn a_cancelled_fundamental_anywhere_in_reach_is_refused() {
    use HarmonicSign::{Negative as N, Positive as P};
    // H3, H5, H7, H9 at -25 dBc, signs + - + -: the normalised fundamental
    // crosses zero at drive -13.353 dB, between the 3 dB grid's points.
    let l = levels(
        [
            None,
            Some(-25.0),
            None,
            Some(-25.0),
            None,
            Some(-25.0),
            None,
            Some(-25.0),
        ],
        [P, P, P, N, P, P, P, N],
    );
    let c = fundamental_poly(&signed_levels(&l));
    let (min, at) = min_fundamental(&c, db_to_lin(-40.0), 1.0);
    assert_eq!(min, 0.0);
    let (root, _) = min_fundamental(&c, db_to_lin(-13.36), db_to_lin(-13.34));
    assert_eq!(root, 0.0, "the root is at -13.353 dB");
    assert!(
        (lin_to_db(at) + 13.353).abs() < 0.05,
        "at {}",
        lin_to_db(at)
    );
    // Referenced at the top of the volume, so the drive only falls and the
    // layer stays in the bank.
    let cfg = follow(
        stage_of(vec![HarmonicsLayer::Chebyshev(l.clone())]),
        VOLUME_MAX_DB,
    );
    let e = validate(&cfg).unwrap_err();
    assert!(e.contains("layer 0") && e.contains("-13.3"), "{e}");
    assert!(Harmonics::try_analysis(&cfg, 48_000.0, 1).is_err());
    // A volume that can take it past its edge runs it in a clip core (the
    // curve itself, its small-signal gain held: nothing is renormalised).
    let past = follow(stage_of(vec![HarmonicsLayer::Chebyshev(l.clone())]), -20.0);
    assert!(validate(&past).is_ok());
    assert!(Harmonics::try_analysis(&past, 48_000.0, 1).is_ok());
    // As configured (drive 0) it builds; with the follow, a drive range
    // that stays above the root (drive -10 dB, the reference at the bottom
    // of the volume, so the drive only rises) is fine.
    assert!(
        Harmonics::try_analysis(
            &stage_of(vec![HarmonicsLayer::Chebyshev(l.clone())]),
            48_000.0,
            1
        )
        .is_ok()
    );
    let mut high = l;
    high.drive_db = -10.0;
    let cfg = follow(
        stage_of(vec![HarmonicsLayer::Chebyshev(high)]),
        VOLUME_MIN_DB,
    );
    assert!(validate(&cfg).is_ok());
    assert!(Harmonics::try_analysis(&cfg, 48_000.0, 1).is_ok());
}

#[test]
fn small_signal_gain_holds_while_the_nonlinear_drive_moves() {
    use HarmonicSign::Positive as P;
    let rate = 48_000.0;
    // One positive H3 at -20 dBc, drive 0: -3.10 dB for small signals at
    // the reference, held 30 dB below it while the distortion falls away.
    let l = levels(
        [None, Some(-20.0), None, None, None, None, None, None],
        [P; 8],
    );
    let cfg = follow(stage_of(vec![HarmonicsLayer::Chebyshev(l.clone())]), -20.0);
    let small = |st: &mut Harmonics| {
        let x: Vec<f64> = (0..4_800)
            .map(|i| 1e-3 * (2.0 * PI * 1_000.0 * i as f64 / rate).sin())
            .collect();
        let y = run(st, &x);
        // Aligned with the clip core's oversampling delay.
        let k = st.latency_frames();
        let (a, b) = (&x[2_400 - k..x.len() - k], &y[2_400..]);
        let num: f64 = a.iter().zip(b).map(|(x, y)| x * y).sum();
        let den: f64 = a.iter().map(|x| x * x).sum();
        lin_to_db(num / den)
    };
    let prepared = Harmonics::try_analysis(&cfg, rate, 1).unwrap();
    let at_volume = |stage: &Harmonics, volume| {
        let mut stage = stage.clone();
        stage.set_master_volume_db(volume);
        stage
    };
    let mut at_ref = at_volume(&prepared, -20.0);
    let mut low = at_volume(&prepared, -50.0);
    assert!((at_ref.small_signal_gain_db() + 3.10).abs() < 0.01);
    assert!((low.small_signal_gain_db() - at_ref.small_signal_gain_db()).abs() < 1e-12);
    let (g_ref, g_low) = (small(&mut at_ref), small(&mut low));
    assert!((g_ref + 3.10).abs() < 0.01, "{g_ref}");
    assert!((g_low - g_ref).abs() < 1e-3, "{g_low} vs {g_ref}");
    // A sag/bias layer's held the same way.
    let cfg = follow(stage_of(vec![sagging(-6.0)]), -20.0);
    let mut a = Harmonics::try_analysis(&cfg, rate, 1).unwrap();
    a.set_master_volume_db(-20.0);
    let mut b = Harmonics::try_analysis(&cfg, rate, 1).unwrap();
    b.set_master_volume_db(-45.0);
    assert!((a.small_signal_gain_db() - b.small_signal_gain_db()).abs() < 1e-12);
    // Large signals move with the drive: this positive H3 expands, so a
    // full-scale sine comes out louder at the reference than 40 dB below.
    let mut hot = at_volume(&prepared, -20.0);
    let mut cold = at_volume(&prepared, -60.0);
    let fund = |st: &mut Harmonics| {
        let x: Vec<f64> = (0..4_800)
            .map(|i| (2.0 * PI * 1_000.0 * i as f64 / rate).sin())
            .collect();
        let y = run(st, &x);
        let k = st.latency_frames();
        let (a, b) = (&x[2_400 - k..x.len() - k], &y[2_400..]);
        a.iter().zip(b).map(|(x, y)| x * y).sum::<f64>() / a.iter().map(|x| x * x).sum::<f64>()
    };
    let (f_hot, f_cold) = (fund(&mut hot), fund(&mut cold));
    assert!(f_hot > f_cold, "{f_hot} vs {f_cold}");

    let loaded = follow(
        load_stage(vec![loaded(HarmonicsLayer::Chebyshev(l))]),
        -20.0,
    );
    let loaded = Harmonics::try_analysis(&loaded, rate, 1).unwrap();
    let mut loud = at_volume(&loaded, -20.0);
    let mut quiet = at_volume(&loaded, -50.0);
    assert!((loud.small_signal_gain_db() - quiet.small_signal_gain_db()).abs() < 1e-12);
    let h3_hot = simulated(&loud, rate, 1_000.0, 0.0)[1];
    let h3_cold = simulated(&quiet, rate, 1_000.0, 0.0)[1];
    assert!(h3_hot > h3_cold + 6.0);
    let g_hot = small(&mut loud);
    let g_cold = small(&mut quiet);
    assert!((g_hot - g_cold).abs() < 1e-3, "{g_hot} vs {g_cold}");
}

/// The most a load-following stage's error `|y − x|` may reach after its
/// drive drops from the reference (0 dB) to 45 dB below, on `x` a 50 Hz
/// tone (offsets in 0.5 dB steps; `cfg` with the follow on).
///
/// Two things move. The law can distort more at a volume on the way down
/// than at the reference (its range `U` and the clamp move): held at offset
/// `o`, the error is `e(o)`. And the even orders' DC moves with the drive,
/// not monotonically (the law's terms are not monotone in it). The DC
/// blockers (5 Hz; each tilted order's before its filter, and the curve's)
/// pass that change and let it decay over tens of ms. A blocker's output
/// is its input minus a low-pass of it, and that low-pass is a convex
/// average of the input (its impulse response is positive and sums to 1),
/// so at `o` it lies within the DC `m(o')` of the offsets already passed,
/// `o' ∈ [o, 0]`, where `m` is what the blockers remove when held (the
/// mean of the stage without them, held there). The bound is the most of
/// `e(o) + max |m(o) − m(o')|`. This is the blockers' own response to the
/// change at their input, not their stored state rescaled: without them
/// the drop tracks the stage held at each offset, and with them the excess
/// over it is the blockers' low-pass of `m` along the path (to the small
/// share of the tone's harmonics the low-pass passes).
fn drop_bar(cfg: &HarmonicsAnalysisConfig, x: &[f64], rate: f64) -> f64 {
    let per = (rate / 50.0) as usize;
    let mut open = cfg.clone();
    open.dc_block = false;
    let (st, st_open) = (
        Harmonics::try_analysis(cfg, rate, 1).unwrap(),
        Harmonics::try_analysis(&open, rate, 1).unwrap(),
    );
    let held = |st: &Harmonics, k: usize| {
        let mut h = st.clone();
        h.bound = f64::INFINITY;
        h.set_master_volume_db(-0.5 * k as f64);
        let mut z = x.to_vec();
        h.process_layers(&mut [&mut z]);
        z.drain(..x.len() - per);
        z
    };
    let tail = &x[x.len() - per..];
    let mut m: Vec<f64> = Vec::new();
    let mut bar = 0.0f64;
    for k in 0..=90 {
        let err = held(&st, k)
            .iter()
            .zip(tail)
            .map(|(y, x)| (y - x).abs())
            .fold(0.0, f64::max);
        m.push(held(&st_open, k).iter().sum::<f64>() / per as f64);
        let moved = m.iter().map(|v| (m[k] - v).abs()).fold(0.0, f64::max);
        bar = bar.max(err + moved);
    }
    bar
}

/// Sol's case: a downward volume step must not lift a sag/bias layer's
/// filter tails (the drive's renormalisation is applied before the DC
/// blockers and tilt filters, never to their stored history).
#[test]
fn a_volume_drop_never_lifts_a_filter_tail() {
    let [_, h24] = tail_layers();
    assert_filter_tail_drop(load_stage(vec![loaded(h24)]), true);
}

fn tail_layers() -> [HarmonicsLayer; 2] {
    use HarmonicSign::Positive as P;
    // H2 at -20 dBc with 0.1 dB of sag; the same with H4 tilted and bias.
    let mut h2 = levels(
        [Some(-20.0), None, None, None, None, None, None, None],
        [P; 8],
    );
    h2.sag = Some(HarmonicsSag::new(0.1, 5.0, 50.0));
    let mut h24 = h2.clone();
    h24.levels_db[2] = Some(-26.0);
    h24.bias = Some(HarmonicsBias::new(0.05, 20.0, 200.0));
    [
        HarmonicsLayer::Chebyshev(h2),
        tilt_h4(HarmonicsLayer::Chebyshev(h24)),
    ]
}

#[cfg(feature = "qualification")]
#[test]
fn qualification_volume_drop_never_lifts_a_filter_tail() {
    let [h2, h24] = tail_layers();
    let mut cfgs = vec![
        stage_of(vec![h2.clone()]),
        stage_of(vec![h24.clone()]),
        load_stage(vec![loaded(h2)]),
        load_stage(vec![loaded(h24.clone())]),
    ];
    // The tilted layer on every other load too.
    let set = audivane_protocol::output_stage::output_stage_preset("set_triode").unwrap();
    for p in audivane_protocol::output_stage::load_presets() {
        if p.id != set.default_load {
            let mut c = stage_of(vec![loaded(h24.clone())]);
            let load = audivane_protocol::output_stage::LoadRef::Archetype { id: p.id.clone() };
            c.output_stage = Some(set.to_stage(Some(load)));
            cfgs.push(c);
        }
    }
    for cfg in cfgs {
        assert_filter_tail_drop(cfg, false);
    }
}

fn assert_filter_tail_drop(cfg: HarmonicsAnalysisConfig, quiet_continuation: bool) {
    const RATE: f64 = 48_000.0;
    const STEP: usize = 24_000;
    let cfg = follow(cfg, 0.0);
    let st = Harmonics::try_analysis(&cfg, RATE, 1).unwrap();
    let n = 2 * STEP;
    let x: Vec<f64> = (0..n)
        .map(|i| 0.9 * (2.0 * PI * 50.0 * i as f64 / RATE).sin())
        .collect();
    // Both variants start from exactly the same energized filter state.
    let mut prepared = st.clone();
    prepared.bound = f64::INFINITY;
    prepared.set_master_volume_db(0.0);
    let mut prefix = x[..STEP].to_vec();
    for block in prefix.chunks_mut(240) {
        prepared.process_layers(&mut [block]);
    }
    let before = prefix[STEP - 4_800..]
        .iter()
        .zip(&x[STEP - 4_800..STEP])
        .map(|(y, x)| (y - x).abs())
        .fold(0.0, f64::max);
    assert!(before > 1e-4, "the loud prefix must energize the filter");

    for level in [1.0, 0.0, 0.05] {
        if level == 0.05 && !quiet_continuation {
            continue;
        }
        let mut stage = prepared.clone();
        stage.set_master_volume_db(-45.0);
        let input = x[STEP..].iter().map(|x| x * level).collect::<Vec<_>>();
        let mut output = input.clone();
        for block in output.chunks_mut(240) {
            stage.process_layers(&mut [block]);
        }
        assert_eq!(stage.drive_offset_db(), Some(-45.0));
        let peak = |a: usize, b: usize| {
            output[a..b]
                .iter()
                .zip(&input[a..b])
                .map(|(y, x)| (y - x).abs())
                .fold(0.0, f64::max)
        };
        assert!(
            prefix.iter().chain(&output).all(|v| v.abs() <= st.bound),
            "continuation {level}: the hold would clip"
        );
        let bar = if cfg.output_stage.is_some() && level == 1.0 {
            drop_bar(&cfg, &x, RATE).max(before) * 1.01
        } else {
            before * (1.0 + 1e-9)
        };
        let after = peak(0, STEP);
        assert!(
            after <= bar,
            "continuation {level}: {after} after {before}, bar {bar}"
        );
        if level == 0.0 {
            let early = peak(0, 480);
            let later = peak(2_400, STEP);
            assert!(later < early, "tail {later} after {early}");
        }
    }
}

/// Held at the reference, a tilted sag/bias layer runs in the configured
/// core's own form (each order's filter scaled by its amplitude, orders at
/// amplitude 0 skipped once drained): the configured layer bit for bit
/// (referenced where the volume's top takes it to its edge and no further,
/// so it stays out of a clip core).
#[test]
fn a_held_follow_at_the_reference_is_the_configured_layer_bit_for_bit() {
    use HarmonicSign::Positive as P;
    let rate = 96_000.0;
    // H8 and H9 at drive 0 with every order tilted and bias (the lower
    // orders a drive can reach carry amplitude 0 here).
    let mut high = levels(
        [None, None, None, None, None, None, Some(-60.0), Some(-62.0)],
        [P; 8],
    );
    high.bias = Some(HarmonicsBias::new(0.05, 20.0, 200.0));
    high.tilt = Some(Box::new(audivane_protocol::HarmonicsTilt {
        low: audivane_protocol::TiltShelf::new(100.0, 6.0),
        high: audivane_protocol::TiltShelf::new(2_000.0, -3.0),
        low_even: true,
        orders: [None; 8],
    }));
    let x = music(48_000, rate, 0.9);
    for layer in [
        HarmonicsLayer::Chebyshev(high),
        tilt_h4(sagging(-6.0)),
        tilt_h4(biased(-6.0)),
    ] {
        let HarmonicsLayer::Chebyshev(l) = &layer else {
            unreachable!()
        };
        let reference = VOLUME_MAX_DB + l.drive_db;
        let plain = stage_of(vec![layer]);
        let mut a = Harmonics::try_analysis(&plain, rate, 2).unwrap();
        let mut b = Harmonics::try_analysis(&follow(plain, reference), rate, 2).unwrap();
        assert!(!b.clips());
        b.set_master_volume_db(reference);
        let stereo = |st: &mut Harmonics| {
            let (mut l, mut r) = (x.clone(), x.iter().map(|v| -0.5 * v).collect::<Vec<_>>());
            for (a, b) in l.chunks_mut(500).zip(r.chunks_mut(500)) {
                st.process(&mut [a, b]);
            }
            (l, r)
        };
        assert_eq!(stereo(&mut a), stereo(&mut b));
    }
}

/// Sol's case: the follow's filters on orders the configured layer has
/// none for (H4 alone, H2 tilted, the drive 6 dB down) flush their tails at
/// block end. Unflushed, the H2 term's 5 Hz blocker decays about 14 decades
/// a second into subnormals after some 22 s of silence; flushed, it is
/// exactly 0 well before.
#[test]
fn the_follows_own_filters_never_leave_a_subnormal_tail() {
    use HarmonicSign::Positive as P;
    let rate = 96_000.0;
    let mut l = levels(
        [None, None, Some(-30.0), None, None, None, None, None],
        [P; 8],
    );
    l.sag = Some(HarmonicsSag::new(2.0, 5.0, 50.0));
    let mut tilt = audivane_protocol::HarmonicsTilt::default();
    tilt.orders[0] = Some(audivane_protocol::OrderTilt {
        low: audivane_protocol::TiltShelf::new(200.0, 12.0),
        high: audivane_protocol::TiltShelf::new(2_000.0, 0.0),
    });
    l.tilt = Some(Box::new(tilt));
    let cfg = follow(stage_of(vec![HarmonicsLayer::Chebyshev(l)]), -20.0);
    let mut st = Harmonics::try_analysis(&cfg, rate, 1).unwrap();
    st.set_master_volume_db(-26.0);
    let n = (25.0 * rate) as usize;
    let mut y: Vec<f64> = (0..n)
        .map(|i| {
            if i < 2_000 {
                0.9 * (2.0 * PI * 300.0 * i as f64 / rate).sin()
            } else {
                0.0
            }
        })
        .collect();
    for chunk in y.chunks_mut(512) {
        st.process(&mut [chunk]);
    }
    // The tail is above the flush threshold for under 3 s.
    let tail = &y[(3.0 * rate) as usize..];
    let subnormal = tail
        .iter()
        .filter(|v| **v != 0.0 && v.abs() < f64::MIN_POSITIVE)
        .count();
    assert_eq!(subnormal, 0, "subnormal samples in the silence");
    assert!(tail.iter().all(|v| *v == 0.0), "the tail is not flushed");
}

/// The reference's bias reach and direct gain of every load-following layer
/// of `config` ([`Held`]).
fn load_held(config: &HarmonicsAnalysisConfig, rate: f64) -> Vec<Held> {
    let stage = Harmonics::try_analysis(config, rate, 1).unwrap();
    let mut held = vec![Held::default(); config.layers.len()];
    fn reaches(stage: &Harmonics, held: &mut [Held]) {
        if stage.series.is_empty() {
            for g in &stage.groups {
                if let LayerGroup::Load(g) = g {
                    for (c, &i) in g.cores.iter().zip(&g.indices) {
                        held[i].reach = Some(c.layer_reach());
                    }
                }
            }
        } else {
            for layer in &stage.series {
                reaches(layer, held);
            }
        }
    }
    reaches(&stage, &mut held);
    for (i, l) in config.layers.iter().enumerate() {
        if let HarmonicsLayer::Chebyshev(l) = l
            && follows_load(l, config)
        {
            held[i].linear = Some(direct_gain(&super::super::layer_amplitudes(l).unwrap()));
        }
    }
    held
}

fn run_layers(stage: &mut Harmonics, x: &[f64]) -> Vec<f64> {
    let mut y = x.to_vec();
    let mut at = 0;
    for len in [97usize, 512, 33, 1024].iter().cycle() {
        if at >= y.len() {
            break;
        }
        let end = (at + len).min(y.len());
        stage.process_layers(&mut [&mut y[at..end]]);
        at = end;
    }
    y
}

/// A load-following layer held at an offset is the layer built at its drive
/// there with the reference's direct gain and bias reach (static, tilted,
/// with sag and with bias).
fn assert_loaded_offsets(rate: f64, x: &[f64]) {
    for layer in [
        loaded(HarmonicsLayer::Chebyshev(cheb(-8.0))),
        loaded(tilt_h4(HarmonicsLayer::Chebyshev(cheb(-7.0)))),
        loaded(sagging(-10.0)),
        loaded(tilt_h4(biased(-5.0))),
    ] {
        let biased = matches!(&layer, HarmonicsLayer::Chebyshev(c) if c.bias.is_some());
        let plain = load_stage(vec![layer]);
        let held = load_held(&plain, rate);
        assert_eq!(
            held.iter().any(|h| h.reach.is_some_and(|r| r != 0.0)),
            biased
        );
        // Referenced 5 dB below the volume's top: its power stage (drive
        // -5 dB) reaches its edge there and no further, so the layer stays
        // in its own core.
        let cfg = follow(plain.clone(), -5.0);
        let st = Harmonics::try_analysis(&cfg, rate, 1).unwrap();
        assert!(!st.clips());
        assert_eq!(following_loads(&st), 1);
        let mut r = st.clone();
        r.set_master_volume_db(-5.0);
        let reference = run_layers(&mut r, x);
        for o in [-12.0, 0.0, 4.0, 5.0] {
            let mut shifted = plain.clone();
            for l in &mut shifted.layers {
                if let HarmonicsLayer::Chebyshev(c) = l {
                    c.drive_db = shifted_drive(c.drive_db, o);
                }
            }
            let mut a =
                Harmonics::try_single_layer_scaled(&shifted, rate, 1, &[], &held, true, None)
                    .unwrap();
            let mut b = st.clone();
            b.set_master_volume_db(-5.0 + o);
            let ya = run_layers(&mut a, x);
            let yb = run_layers(&mut b, x);
            let d = max_diff(&ya, &yb);
            assert!(d < 1e-9, "offset {o}: max difference {d:e}");
            // And the layer moves: louder, more distortion.
            if o != 0.0 {
                let e = max_diff(&reference, &yb);
                assert!(e > 1e-4, "offset {o}: the layers should move ({e:e})");
            }
        }
    }
}

/// Validation takes a load-following layer to every drive the volume can
/// reach: one whose levels cancel the fundamental there is refused.
#[test]
fn a_load_layer_is_validated_over_the_reachable_drives() {
    use HarmonicSign::{Negative as N, Positive as P};
    // The odd orders at -25 dBc, signs + - + -: the fundamental cancels at
    // drive -13.353 dB (`a_cancelled_fundamental_anywhere_in_reach_is_refused`).
    let mut l = levels(
        [
            None,
            Some(-25.0),
            None,
            Some(-25.0),
            None,
            Some(-25.0),
            None,
            Some(-25.0),
        ],
        [P, P, P, N, P, P, P, N],
    );
    l.load_law = Some(audivane_protocol::HarmonicsLoadLaw::new(0.5));
    let plain = load_stage(vec![HarmonicsLayer::Chebyshev(l)]);
    crate::harmonics::validate_load_layers("h", &plain).unwrap();
    // The drive only falls (past its edge a clip core runs it, which
    // renormalises nothing).
    let cfg = follow(plain, VOLUME_MAX_DB);
    let e = validate(&cfg).unwrap_err();
    assert!(e.contains("layer 0") && e.contains("-13.3"), "{e}");
    let e = crate::harmonics::validate_load_layers("h", &cfg).unwrap_err();
    assert!(e.contains("layers[0]"), "{e}");
    assert!(Harmonics::try_analysis(&cfg, 96_000.0, 1).is_err());
    // A layer that builds at every drive it reaches passes both.
    let ok = follow(load_stage(vec![loaded(sagging(-10.0))]), -30.0);
    validate(&ok).unwrap();
    crate::harmonics::validate_load_layers("h", &ok).unwrap();
}

/// Peak of `stage`'s layers (before the output stage) over full-scale
/// tones from 20 Hz to 20 kHz.
fn tone_peak(stage: &Harmonics, rate: f64) -> f64 {
    let n = (0.25 * rate) as usize;
    let mut peak: f64 = 0.0;
    let mut f = 20.0;
    while f <= 20_000.0 {
        let mut s = stage.clone();
        let mut y: Vec<f64> = (0..n)
            .map(|i| (2.0 * PI * f * i as f64 / rate).sin())
            .collect();
        s.process_layers(&mut [&mut y]);
        peak = y[n / 2..].iter().fold(peak, |m, v| m.max(v.abs()));
        f *= 2f64.powf(1.0 / 6.0);
    }
    peak
}

/// Held at the knee of its load range (`d = 1/‖g‖₁`, between the grid's
/// points), an H2-only load-following layer is the layer built there, and
/// the bound holds its peak without the runtime's hold touching it.
fn assert_loaded_layer_knee() {
    use HarmonicSign::Positive as P;
    let rate = 48_000.0;
    let mut l = levels(
        [Some(-20.0), None, None, None, None, None, None, None],
        [P; 8],
    );
    l.load_law = Some(audivane_protocol::HarmonicsLoadLaw::new(1.0));
    // A resistive 4 Ω load on a 32 Ω nominal: a wide emphasis.
    use audivane_protocol::output_stage::{ImpedanceCurve, ImpedancePoint, LoadRef};
    let stage = audivane_protocol::OutputStage {
        feedback: None,
        enabled: true,
        preset: None,
        source_ohm: 2.0,
        nominal_ohm: 32.0,
        low_hz: None,
        high: None,
        load: Some(LoadRef::Curve(ImpedanceCurve {
            name: "4 ohm".into(),
            points: [20.0, 1_000.0, 20_000.0]
                .map(|hz| ImpedancePoint {
                    hz,
                    ohm: 4.0,
                    deg: None,
                })
                .to_vec(),
        })),
    };
    // The emphasis's range at the bottom of the drive range is `‖g‖₁`.
    let at = |drive_db: f64| {
        let mut l = l.clone();
        l.drive_db = drive_db;
        let mut c = stage_of(vec![HarmonicsLayer::Chebyshev(l)]);
        c.output_stage = Some(stage.clone());
        c
    };
    let bottom = Harmonics::try_analysis(&at(-40.0), rate, 1).unwrap();
    let l1 = bottom
        .groups
        .iter()
        .find_map(|g| match g {
            LayerGroup::Load(g) => Some(g.cores[0].units()),
            _ => None,
        })
        .unwrap();
    assert!(l1 > 1.05, "the emphasis has a range ({l1})");
    let knee = -lin_to_db(l1);
    // Configured 7 dB below the knee, the follow held at the knee (the
    // volume's top, so it stays in its own core).
    let base = at(knee - 7.0);
    let cfg = follow(base, VOLUME_MAX_DB - 7.0);
    let mut st = Harmonics::try_analysis(&cfg, rate, 1).unwrap();
    assert!(!st.clips());
    st.set_master_volume_db(VOLUME_MAX_DB);
    let built = Harmonics::try_single_layer_scaled(
        &at(knee),
        rate,
        1,
        &[],
        &load_held(&cfg, rate),
        true,
        None,
    )
    .unwrap();
    let peak = tone_peak(&built, rate);
    assert!(
        peak <= st.bound,
        "the layer at its knee peaks at {peak}, over the bound {}",
        st.bound
    );
    // And the follow there runs it unclipped.
    let x = music(24_000, rate, 0.99);
    let (mut a, mut b) = (built.clone(), st.clone());
    let d = max_diff(&run_layers(&mut a, &x), &run_layers(&mut b, &x));
    assert!(d < 1e-9, "max difference {d:e}");
    let mut unheld = st.clone();
    unheld.bound = f64::INFINITY;
    assert_eq!(tone_peak(&st, rate), tone_peak(&unheld, rate));
}

/// The live operating point of a biased load-following layer is the bias it
/// plays at the drive now (in the layer's units), as the layer built there
/// reports it.
#[test]
fn a_load_layers_live_bias_is_what_it_plays() {
    let rate = 48_000.0;
    let HarmonicsLayer::Chebyshev(mut l) = biased(-6.0) else {
        unreachable!()
    };
    l.bias = Some(HarmonicsBias::new(0.1, 5.0, 50.0));
    l.amount = 1.0;
    l.load_law = Some(audivane_protocol::HarmonicsLoadLaw::new(0.5));
    let plain = load_stage(vec![HarmonicsLayer::Chebyshev(l.clone())]);
    let live = |st: &Harmonics| {
        let mut b = None;
        for g in &st.groups {
            g.live(0, |_, _, op| b = Some(op));
        }
        b.unwrap()
    };
    let steady = |st: &mut Harmonics| {
        let mut x = vec![0.8; 96_000];
        st.process_layers(&mut [&mut x]);
    };
    // (Referenced where the volume's top takes it to its edge: its own
    // core.)
    let cfg = follow(plain.clone(), -6.0);
    let mut st = Harmonics::try_analysis(&cfg, rate, 1).unwrap();
    assert!(!st.clips());
    st.set_master_volume_db(-26.0);
    steady(&mut st);
    // The layer built 20 dB lower with the reference's reach.
    let mut low = l.clone();
    low.drive_db = shifted_drive(l.drive_db, -20.0);
    let mut built = Harmonics::try_single_layer_scaled(
        &load_stage(vec![HarmonicsLayer::Chebyshev(low.clone())]),
        rate,
        1,
        &[],
        &load_held(&plain, rate),
        true,
        None,
    )
    .unwrap();
    steady(&mut built);
    let (got, want) = (live(&st), live(&built));
    // The bias follows the effective grid swing: depth × level × drive.
    let expect = 0.1 * 0.8 * crate::math::db::db_to_lin(low.drive_db);
    assert!(
        (want - expect).abs() < 1e-3 * expect,
        "plays {want}, expected {expect}"
    );
    assert!((got - want).abs() < 1e-9, "reports {got}, plays {want}");
}

/// A series stage with a load-following layer reads out what it plays at
/// the output rate: a high tone's harmonics where playback has them, none
/// folded in from a lower simulation rate.
#[test]
fn a_series_readout_with_a_load_layer_is_taken_at_the_output_rate() {
    use HarmonicSign::Positive as P;
    let rate = 192_000.0;
    let mut h2 = levels(
        [Some(-20.0), None, None, None, None, None, None, None],
        [P; 8],
    );
    h2.load_law = Some(audivane_protocol::HarmonicsLoadLaw::new(0.5));
    let mut h3 = levels(
        [None, Some(-60.0), None, None, None, None, None, None],
        [P; 8],
    );
    h3.drive_db = -6.0;
    let cfg = load_stage(vec![
        HarmonicsLayer::Chebyshev(h2),
        HarmonicsLayer::Chebyshev(h3),
    ]);
    let r = crate::harmonics::readout_sweeps(
        &cfg,
        rate,
        crate::harmonics::ReadoutSweeps {
            level_sweep_hz: Some(16_000.0),
            freq_sweep_dbfs: Some(0.0),
        },
    )
    .unwrap();
    let stage = Harmonics::try_analysis(&cfg, rate, 1).unwrap();
    assert!(stage.is_series());
    // The level sweep at 16 kHz (H4 and H5 below the Nyquist frequency at
    // the output rate, above it at 96 kHz) and the high end of the sweep
    // against frequency.
    let high: Vec<_> = r
        .sweep
        .iter()
        .chain(&r.freq_sweep)
        .filter(|p| p.freq_hz > 12_000.0 && p.input_dbfs > -12.0)
        .collect();
    assert!(
        high.iter()
            .any(|p| p.freq_hz == 16_000.0 && p.input_dbfs == 0.0)
    );
    for p in high {
        let sim = simulated(&stage, rate, p.freq_hz, p.input_dbfs);
        for (i, (&got, &want)) in p.harmonics_db.iter().zip(&sim).enumerate() {
            // (Orders above the Nyquist frequency are not read out.)
            if (i + 2) as f64 * p.freq_hz >= 0.5 * rate {
                continue;
            }
            let what = format!("{} Hz H{}: readout {got} playback {want}", p.freq_hz, i + 2);
            if want > -140.0 {
                assert!((got - want).abs() < 0.1, "{what}");
            } else {
                assert!(got < -130.0, "{what}");
            }
        }
    }
}

/// The sag and bias detectors see the drive the follow applies: a layer
/// after the volume control at its drive there (here past its edge, in its
/// clip core), one before it at its configured drive, whatever the volume.
#[test]
fn sag_and_bias_detectors_see_the_applied_drive() {
    let rate = 48_000.0;
    let cfg = follow(stage_of(vec![sagging(-10.0), sagging(-6.0)]), -20.0);
    let cfg = at_position(cfg, 1);
    let mut st = Harmonics::try_analysis(&cfg, rate, 1).unwrap();
    // 15 dB over the reference: the second layer runs 9 dB past its edge.
    st.set_master_volume_db(-5.0);
    let mut x = vec![0.8; 2 * 48_000];
    st.process(&mut [&mut x]);
    let mut live = [crate::harmonics::LiveLayer::default(); 4];
    let n = st.live_layers(&mut live);
    let bias = |i: usize| live[..n].iter().find(|l| l.layer == i).unwrap().bias;
    // Depth 0.05 times the level times the drive each detector sees.
    let before = 0.05 * 0.8 * crate::math::db::db_to_lin(-10.0);
    assert!(
        (bias(0) - before).abs() < 1e-3 * before,
        "{} vs {before}",
        bias(0)
    );
    // The second layer's input is the first's output (about 0.8), its grid
    // swing past full at +9 dB.
    let after = 0.05 * (0.8 * crate::math::db::db_to_lin(9.0)).min(1.0);
    assert!(
        (bias(1) - after).abs() < 0.03 * after,
        "{} vs {after}",
        bias(1)
    );
}
