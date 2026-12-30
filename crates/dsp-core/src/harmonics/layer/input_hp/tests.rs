use super::*;
use crate::Complex64;
use std::f64::consts::TAU;

fn hp(corners: &[f64], rate: f64, channels: usize) -> InputHighPass {
    InputHighPass::new(
        &HarmonicsInputHighPass {
            corners_hz: corners.to_vec(),
        },
        rate,
        channels,
    )
    .unwrap()
    .unwrap()
}

fn response(h: &InputHighPass, f: f64, rate: f64) -> Complex64 {
    let zi = Complex64::from_polar(1.0, -TAU * f / rate);
    h.sections
        .iter()
        .map(|s| s.b0 * (1.0 - zi) / (1.0 - s.p * zi))
        .product()
}

/// The L1 norm by brute force: the impulse response summed far past
/// its decay.
fn brute_l1(h: &InputHighPass, rate: f64, corner: f64) -> f64 {
    let mut st = vec![[0.0; 2]; h.sections.len()];
    let n = (40.0 * rate / (TAU * corner)) as usize;
    (0..n)
        .map(|i| {
            let mut y = if i == 0 { 1.0 } else { 0.0 };
            for (s, st) in h.sections.iter().zip(st.iter_mut()) {
                y = s.tick(st, y);
            }
            y.abs()
        })
        .sum()
}

#[test]
fn corners_hold_at_every_rate_and_dc_is_blocked() {
    for rate in [44_100.0, 48_000.0, 96_000.0, 192_000.0, 384_000.0] {
        for corner in [0.01, 0.05, 1.7, 20.0, 50.0] {
            let h = hp(&[corner], rate, 1);
            let at = 20.0 * response(&h, corner, rate).norm().log10();
            assert!((at + 3.0103).abs() < 1e-3, "{rate} {corner}: {at}");
            let mid = 20.0 * response(&h, 1_000.0, rate).norm().log10();
            assert!(mid.abs() < 0.011, "{rate} {corner}: {mid}");
        }
        // A held input settles to exactly 0 through two sections.
        let mut h = hp(&[3.0, 1.0], rate, 2);
        let mut l = vec![0.25; rate as usize * 12];
        let mut r = vec![-0.5; rate as usize * 12];
        l[0] = 0.0;
        r[0] = 0.0;
        for (a, b) in l.chunks_mut(256).zip(r.chunks_mut(256)) {
            h.process(&mut [a, b]);
        }
        assert!(
            l.last().unwrap().abs() < 1e-12,
            "{rate}: {}",
            l.last().unwrap()
        );
        assert!(
            r.last().unwrap().abs() < 1e-12,
            "{rate}: {}",
            r.last().unwrap()
        );
    }
}

#[test]
fn the_bound_is_the_norm() {
    for rate in [44_100.0, 384_000.0] {
        for corners in [
            vec![2.0],
            vec![2.0, 2.0],
            vec![0.7, 3.0],
            vec![1.0, 1.5, 6.0],
            vec![4.0, 4.0, 4.0, 4.0],
        ] {
            let h = hp(&corners, rate, 1);
            let lowest = corners.iter().copied().fold(f64::INFINITY, f64::min);
            let brute = brute_l1(&h, rate, lowest);
            assert!(
                h.l1() >= brute && h.l1() <= brute * (1.0 + 1e-6),
                "{rate} {corners:?}: {} vs {brute}",
                h.l1()
            );
        }
        // One section: exactly `2 b0`.
        let h = hp(&[5.0], rate, 1);
        assert!((h.l1() / (2.0 * h.sections[0].b0) - 1.0).abs() < 1e-8);
    }
    // Two coincident corners: about 2.27 (+7.1 dB), well under the
    // product of the sections' norms (4).
    let h = hp(&[1.0, 1.0], 48_000.0, 1);
    assert!((h.l1() - 2.2707).abs() < 1e-3, "{}", h.l1());
}

#[test]
fn silence_flushes_and_channels_split() {
    let mut h = hp(&[1.0], 48_000.0, 2);
    let mut l = vec![1.0; 4800];
    let mut r = vec![-1.0; 4800];
    h.process(&mut [&mut l, &mut r]);
    let split = h.split_channels();
    assert_eq!(split.len(), 2);
    assert_eq!(split[0].state[0], h.state[0]);
    assert_eq!(split[1].state[0], h.state[1]);
    // Silence decays to exactly 0 (never subnormal) in one long block.
    let mut tail = vec![0.0; 48_000 * 60];
    let mut other = vec![0.0; 1];
    h.process(&mut [&mut tail, &mut other]);
    assert!(tail.iter().all(|v| *v == 0.0 || v.abs() >= FLUSH_BELOW));
    assert_eq!(*tail.last().unwrap(), 0.0);
    h.reset();
    assert!(h.state.iter().all(|s| *s == [0.0; 2]));
}

#[test]
fn a_handover_continues_the_playing_filter() {
    // Ten seconds of a held offset with music on top, then 100 ms more.
    const N: usize = 480_000;
    let left = |i: usize| 0.1 + 0.3 * (TAU * 997.0 * i as f64 / 48_000.0).sin();
    let history = || -> (Vec<f64>, Vec<f64>) { ((0..N).map(left).collect(), vec![-0.2; N]) };
    let next =
        || -> (Vec<f64>, Vec<f64>) { ((N..N + 4_800).map(left).collect(), vec![-0.2; 4_800]) };
    let mut playing = hp(&[0.6356], 48_000.0, 2).owned_by(Some("system"), "amp");
    let (mut l, mut r) = history();
    playing.process(&mut [&mut l, &mut r]);
    for corners in [vec![0.6356], vec![0.6356 + 0.001]] {
        let mut handed = hp(&corners, 48_000.0, 2).owned_by(Some("system"), "amp");
        // Channel by channel, crossed over: a split stage's channel is
        // its own channel 0.
        assert!(handed.inherit_channel(0, &playing, 1));
        assert!(handed.inherit_channel(1, &playing, 0));
        assert_eq!(handed.owner(), playing.owner());
        assert_eq!(handed.split_channels()[1].owner(), playing.owner());
        let (mut got_r, mut got_l) = next();
        handed.process(&mut [&mut got_l, &mut got_r]);
        // As if the new corners had always played: the offset stays
        // held back, and the music goes on.
        let mut always = hp(&corners, 48_000.0, 2);
        let (mut l, mut r) = history();
        always.process(&mut [&mut l, &mut r]);
        let (mut want_l, mut want_r) = next();
        always.process(&mut [&mut want_l, &mut want_r]);
        let worst = got_l
            .iter()
            .zip(&want_r)
            .chain(got_r.iter().zip(&want_l))
            .fold(0.0_f64, |m, (g, w)| m.max((g - w).abs()));
        assert!(worst < 1e-4, "{corners:?}: {worst}");
    }
    assert_ne!(
        playing.owner(),
        hp(&[0.6356], 48_000.0, 2)
            .owned_by(Some("other"), "amp")
            .owner()
    );
    // Another rate or number of sections, or a corner further away,
    // starts at rest.
    for (corners, rate) in [
        (vec![0.6356], 96_000.0),
        (vec![0.6356, 3.0], 48_000.0),
        (vec![0.6356 * 1.02], 48_000.0),
    ] {
        let mut other = hp(&corners, rate, 2);
        assert!(!other.inherit_channel(0, &playing, 0));
        assert!(other.state.iter().all(|s| *s == [0.0; 2]));
    }
}

/// A large corner change starts at rest: what the playing filter held
/// back of a bass tone is not DC (review: 5 Hz to 0.01 Hz on a 20 Hz
/// tone left a 0.16 FS mean).
#[test]
fn rejected_bass_never_becomes_dc() {
    let tone = |i: usize| 0.8 * (TAU * 20.0 * i as f64 / 48_000.0).sin();
    let mut playing = hp(&[5.0], 48_000.0, 1);
    let mut x: Vec<f64> = (0..480_000).map(tone).collect();
    playing.process(&mut [&mut x]);
    let mut next = hp(&[0.01], 48_000.0, 1);
    assert!(!next.inherit_channel(0, &playing, 0));
    let mut y: Vec<f64> = (480_000..480_000 + 2_400).map(tone).collect();
    next.process(&mut [&mut y]);
    let mean = y.iter().sum::<f64>() / y.len() as f64;
    assert!(mean.abs() < 1e-3, "{mean}");
}
