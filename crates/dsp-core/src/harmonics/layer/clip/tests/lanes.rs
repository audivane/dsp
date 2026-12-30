//! The packed tilt (`clip::lanes`) against the scalar loop, bit for bit:
//! the same core forced onto either, and the core as built.

use super::{preset_cheb, stage};
use crate::Stage;
use crate::harmonics::Harmonics;
use crate::harmonics::layer::LayerKind;
use crate::harmonics::layer::clip::lanes::TiltLanes;
use crate::harmonics::layer::clip::{ClipCore, ClipState};
use crate::harmonics::layer::dispatch::LayerGroup;
use audivane_protocol::{
    AmpProtection, ChebyshevLayer, HARMONICS_ORDERS, HarmonicsConfig, HarmonicsDeviceKind,
    HarmonicsModelKind, HarmonicsTilt, OrderTilt, TiltShelf, harmonics_system,
};

pub(super) fn avx2() -> bool {
    std::arch::is_x86_feature_detected!("avx2")
}

/// `core` with its tilt forced onto the scalar loop or the packed one
/// (call only with AVX2).
pub(super) fn forced(core: &ClipCore, packed: bool) -> ClipCore {
    assert!(!packed || avx2());
    let mut c = core.clone();
    c.tilt_lanes = packed.then(|| Box::new(TiltLanes::pack(&c.tilt)));
    c
}

/// The scalar loop, the core as built and, with AVX2, the packed loop.
pub(super) fn variants(core: &ClipCore) -> Vec<ClipCore> {
    assert_eq!(
        core.tilt_lanes.is_some(),
        avx2() && !core.tilt.is_empty(),
        "the packed tilt is chosen by the CPU at build"
    );
    let mut v = vec![forced(core, false), core.clone()];
    if avx2() {
        v.push(forced(core, true));
    }
    v
}

/// A clip layer 6 dB past its edge with a level on each order `k` of
/// `shapes` and that order's own shelves, `(k, low, high)` their orders (0:
/// none).
pub(super) fn layer(shapes: &[(usize, usize, usize)]) -> ChebyshevLayer {
    let mut tilt = HarmonicsTilt::default();
    let mut levels = [None; HARMONICS_ORDERS];
    for (i, &(k, lo, hi)) in shapes.iter().enumerate() {
        let shelf = |hz: f64, db: f64, n: usize| TiltShelf {
            hz,
            db: if n == 0 { 0.0 } else { db },
            slope: (n > 0).then_some(6 * n as u8),
        };
        levels[k - 2] = Some(-18.0 - 3.0 * i as f64);
        tilt.orders[k - 2] = Some(OrderTilt {
            low: shelf(120.0 + 15.0 * i as f64, 9.0, lo),
            high: shelf(2_500.0, if i % 2 == 0 { 8.0 } else { -6.0 }, hi),
        });
    }
    ChebyshevLayer {
        drive_db: 6.0,
        levels_db: levels,
        tilt: Some(Box::new(tilt)),
        ..preset_cheb("ss_class_b")
    }
}

/// Group shapes covering one to eight groups, absent shelves, every shelf
/// order, the heavy four (order 4 low, 3 or 4 high) with and without a tail,
/// and too few of them.
pub(super) const LAYOUTS: &[&[(usize, usize, usize)]] = &[
    &[(3, 2, 1)],
    &[(2, 0, 1), (3, 2, 1), (4, 0, 1), (5, 2, 1), (7, 0, 1)],
    &[
        (2, 4, 4),
        (3, 4, 4),
        (4, 4, 4),
        (5, 4, 3),
        (6, 0, 1),
        (7, 2, 1),
    ],
    &[(2, 4, 3), (3, 4, 4), (4, 4, 3), (5, 4, 4)],
    &[(2, 4, 4), (3, 4, 3), (4, 4, 4)],
    &[
        (2, 4, 4),
        (3, 4, 3),
        (4, 1, 2),
        (5, 3, 0),
        (6, 0, 3),
        (7, 2, 4),
        (8, 4, 1),
        (9, 3, 3),
    ],
    &[
        (2, 2, 2),
        (3, 2, 3),
        (4, 2, 3),
        (5, 2, 3),
        (7, 2, 3),
        (9, 2, 3),
    ],
];

/// Block lengths, in turn: around the 32-sample flush and off it.
pub(super) const BLOCKS: &[usize] = &[1, 31, 32, 33, 7, 64, 2, 32, 129, 5];

/// `(u, rail, makeup)` for each sample: loud past the rail and the edge,
/// signed zeros, the rail and makeup moving, then drives tiny enough to
/// leave the filters near the flush threshold, subnormal ones and silence.
pub(super) fn drives(n: usize, seed: u64) -> Vec<(f64, f64, f64)> {
    let mut r = seed | 1;
    (0..n)
        .map(|i| {
            r ^= r << 13;
            r ^= r >> 7;
            r ^= r << 17;
            let noise = (r >> 11) as f64 / (1u64 << 53) as f64 * 2.0 - 1.0;
            let t = i as f64 / n as f64;
            let tone = 1.6 * (0.031 * i as f64).sin() + 0.3 * noise;
            let u = match (t, i % 53) {
                (_, 0) => 0.0,
                (_, 1) => -0.0,
                (t, _) if t < 0.5 => tone,
                (t, _) if t < 0.65 => 1e-15 * noise,
                (t, _) if t < 0.7 => 1e-310 * noise.signum(),
                // Zero with the tone's sign.
                _ => 0.0 * tone,
            };
            let rail = 1.0 - 0.3 * (0.002 * i as f64).sin().abs();
            let makeup = if t < 0.25 {
                1.0
            } else {
                1.0 / (1.0 - 0.75 * t)
            };
            (u, rail, makeup)
        })
        .collect()
}

/// The same bits (any NaN matches any NaN).
pub(super) fn same_bits(a: f64, b: f64) -> bool {
    a.to_bits() == b.to_bits() || (a.is_nan() && b.is_nan())
}

/// Each of `cores` on its state in `states` through [`ClipCore::tilted`]
/// on `drives`, ending a block after each of `blocks` in turn: the same
/// bits every sample and the same state at every block end (`Debug` prints
/// every value exactly, signed zeros apart).
pub(super) fn same_tilted(
    cores: &[ClipCore],
    states: &mut [ClipState],
    drives: &[(f64, f64, f64)],
    blocks: &[usize],
    what: &str,
) {
    let mut i = 0;
    for (b, &len) in blocks.iter().cycle().enumerate() {
        if i == drives.len() {
            break;
        }
        let end = (i + len).min(drives.len());
        for &(u, rail, makeup) in &drives[i..end] {
            let mut first = None;
            for (core, st) in cores.iter().zip(states.iter_mut()) {
                st.rail.0 = rail;
                let y = core.tilted(st, u, makeup);
                let y0 = *first.get_or_insert(y);
                assert!(
                    same_bits(y0, y),
                    "{what}: sample {i}, u {u:e}: {y0:e} vs {y:e}"
                );
            }
        }
        i = end;
        for (core, st) in cores.iter().zip(states.iter_mut()) {
            core.end_block(st);
        }
        let s0 = format!("{:?}", states[0]);
        for st in &states[1..] {
            assert_eq!(s0, format!("{st:?}"), "{what}: state after block {b}");
        }
    }
}

fn build(shapes: &[(usize, usize, usize)], rate: f64, dc_block: bool) -> ClipCore {
    let core = ClipCore::build(&layer(shapes), rate, dc_block).unwrap();
    assert_eq!(core.tilt.len(), shapes.len(), "one group per order");
    core
}

#[test]
fn packed_tilt_matches_on_extreme_and_non_finite_drives() {
    let cases: &[(&str, (f64, f64, f64))] = &[
        ("NaN drive", (f64::NAN, 1.0, 1.0)),
        ("infinite drive", (f64::INFINITY, 1.0, 1.0)),
        ("negative infinite drive", (f64::NEG_INFINITY, 0.8, 1.0)),
        ("largest drive", (f64::MAX, 1.0, 1.0)),
        ("zero rail", (0.5, 0.0, 1.0)),
        ("zero drive on a zero rail", (0.0, 0.0, 1.0)),
        ("huge makeup", (0.9, 1.0, 1e300)),
        ("infinite makeup", (0.9, 1.0, f64::INFINITY)),
        ("smallest subnormal drive", (-f64::from_bits(1), 1.0, 1.0)),
    ];
    for shapes in [LAYOUTS[2], LAYOUTS[3], LAYOUTS[5]] {
        let cores = variants(&build(shapes, 48_000.0, true));
        for &(what, special) in cases {
            let mut d = drives(300, 17);
            for v in &mut d[100..104] {
                *v = special;
            }
            let mut states = vec![ClipState::default(); cores.len()];
            same_tilted(&cores, &mut states, &d, BLOCKS, what);
        }
    }
}

/// Catalog system `id` on its fitted models wherever it has them.
pub(super) fn fitted(id: &str) -> HarmonicsConfig {
    let mut h = harmonics_system(id).unwrap().to_config();
    h.enabled = true;
    h.system = Some(id.into());
    h.volume_db = Some(0.0);
    h.amp_protection = AmpProtection::Off;
    for device in &mut h.devices {
        if let HarmonicsDeviceKind::Amplifier(amp) = &mut device.kind
            && amp.approximation.is_some()
        {
            amp.active_model = HarmonicsModelKind::Approximation;
        }
    }
    h
}

/// `f` on every clip core of `h` and its series stages.
pub(super) fn each_clip_core(h: &mut Harmonics, f: &mut dyn FnMut(&mut ClipCore)) {
    for g in &mut h.groups {
        if let LayerGroup::Clip(g) = g {
            g.cores.iter_mut().for_each(&mut *f);
        }
    }
    for s in &mut h.series {
        each_clip_core(s, f);
    }
}

/// The tilt group counts of `h`'s clip cores that carry one.
pub(super) fn tilted_cores(h: &mut Harmonics) -> Vec<usize> {
    let mut groups = Vec::new();
    each_clip_core(h, &mut |c| {
        if !c.tilt.is_empty() {
            variants(c);
            groups.push(c.tilt.len());
        }
    });
    groups
}

/// A stereo programme in `frames`: loud tones past full scale with
/// non-finite and extreme samples, then quieter, then silence.
fn programme(rate: f64, frames: usize) -> [Vec<f64>; 2] {
    let tone =
        |hz: f64, amp: f64, i: usize| amp * (std::f64::consts::TAU * hz * i as f64 / rate).sin();
    let mut l: Vec<f64> = (0..frames)
        .map(|i| match i * 8 / frames {
            0..=2 => tone(997.0, 1.4, i) + tone(5_003.0, 0.2, i),
            3..=4 => tone(211.0, 0.3, i),
            _ => 0.0,
        })
        .collect();
    let r: Vec<f64> = (0..frames)
        .map(|i| match i * 8 / frames {
            0..=3 => tone(1_499.0, 0.9, i),
            _ => -0.0,
        })
        .collect();
    for (i, v) in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, 1e300, -f64::MAX]
        .into_iter()
        .enumerate()
    {
        l[frames / 16 + 37 * i] = v;
    }
    [l, r]
}

/// `h` forced onto the scalar tilt and as built play `programme` in blocks
/// of irregular length to the same bits.
pub(super) fn same_programme(mut h: Harmonics, rate: f64, frames: usize, what: &str) {
    let mut scalar = h.clone();
    each_clip_core(&mut scalar, &mut |c| *c = forced(c, false));
    let channels = h.channels;
    let mut a = Vec::from(programme(rate, frames));
    a.truncate(channels);
    let mut b = a.clone();
    let mut i = 0;
    for &len in BLOCKS.iter().cycle() {
        if i == frames {
            break;
        }
        let e = (i + len * 3).min(frames);
        let mut ca: Vec<&mut [f64]> = a.iter_mut().map(|c| &mut c[i..e]).collect();
        let mut cb: Vec<&mut [f64]> = b.iter_mut().map(|c| &mut c[i..e]).collect();
        h.process(&mut ca);
        scalar.process(&mut cb);
        i = e;
    }
    for (c, (x, y)) in a.iter().zip(&b).enumerate() {
        for (j, (&x, &y)) in x.iter().zip(y).enumerate() {
            assert!(
                same_bits(x, y),
                "{what}: channel {c} frame {j}: {x:e} vs {y:e}"
            );
        }
    }
}

#[test]
fn loaded_systems_and_presets_play_the_scalar_bits() {
    for id in [
        "tube_pre_ss_power",
        "pp_amp",
        "class_a_ss_amp",
        "class_d_amp",
    ] {
        for rate in [44_100.0, 48_000.0, 768_000.0] {
            let mut h = Harmonics::try_new(&fitted(id), rate, 2).unwrap();
            // The stock Class D system leaves the tilt outside the clip core.
            // The driven Class D preset below exercises that core directly.
            assert_eq!(tilted_cores(&mut h).is_empty(), id == "class_d_amp", "{id}");
            same_programme(
                h,
                rate,
                (rate / 20.0) as usize,
                &format!("{id} at {rate} Hz"),
            );
        }
    }
    for id in ["solid_state_feedback", "pp_pentode_low_feedback", "class_d"] {
        let cfg = stage(ChebyshevLayer {
            drive_db: 6.0,
            ..preset_cheb(id)
        });
        let rate = 48_000.0;
        let mut h = Harmonics::try_analysis(&cfg, rate, 1).unwrap();
        assert!(!tilted_cores(&mut h).is_empty(), "{id}");
        same_programme(h, rate, 4_800, id);
    }
}
