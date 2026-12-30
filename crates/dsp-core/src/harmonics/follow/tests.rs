//! Tests of the drive follow ([`super`]).

use super::super::{coherent_dft, fitted_system, tone_signal};
use super::build::direct_gain;
use super::*;
use crate::Stage;
use crate::harmonics::layer::Held;
use crate::harmonics::layer::load::applies as follows_load;
use crate::math::db::lin_to_db;
use audivane_protocol::ipc::VOLUME_MAX_DB;
use audivane_protocol::{
    ChebyshevLayer, DriveFollow, HarmonicSign, HarmonicsBias, HarmonicsSag, harmonics_preset,
};

fn preset(id: &str) -> HarmonicsLayer {
    harmonics_preset(id).expect("preset").to_layer()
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

use std::f64::consts::PI;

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
fn a_volume_jump_ramps_without_a_click() {
    jump_without_a_click(&follow(ramp_load_layers(), -30.0), 48_000.0);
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
