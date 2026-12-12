use super::super::Knob;
use super::super::real_pot::RealPot;

/// The wiper sits where the loaded divider gives the attenuation asked
/// for, and the output resistance is `a` times the upper part: most
/// near -6 dB (a quarter of the track unloaded), none at either end.
#[test]
fn the_output_resistance_follows_the_loaded_divider() {
    let unloaded = RealPot::new(100e3, f64::INFINITY, 200e-12, 96e3, 1);
    assert_eq!(unloaded.output_ohm(1.0), 0.0);
    assert_eq!(unloaded.output_ohm(0.0), 0.0);
    assert!((unloaded.output_ohm(0.5) - 25e3).abs() < 1e-6);
    let loaded = RealPot::new(100e3, 47e3, 200e-12, 96e3, 1);
    for a in [0.01, 0.1, 0.3, 0.5, 0.7, 0.99] {
        let rth = loaded.output_ohm(a);
        let upper = rth / a;
        let lower = 100e3 - upper;
        let shunt = lower * 47e3 / (lower + 47e3);
        assert!((shunt / (upper + shunt) - a).abs() < 1e-9, "{a}");
        assert!(rth > 0.0 && rth < unloaded.output_ohm(a), "{a}");
    }
}

/// A knob move changes the pot's treble frame by frame with its gain:
/// the output does not depend on the block size (a coefficient held for
/// a block would step at its boundary).
#[test]
fn the_treble_follows_a_knob_move_frame_by_frame() {
    let rate = 48e3;
    let run = |block: usize| {
        let mut pot = RealPot::new(1e6, 1e6, 162e-12, rate, 1);
        let mut knob = Knob::new(Some(0.0), rate);
        let mut x: Vec<f64> = (0..4_800)
            .map(|i| (std::f64::consts::TAU * 9_000.0 * i as f64 / rate).sin())
            .collect();
        for (n, chunk) in x.chunks_mut(block).enumerate() {
            if n * block >= 960 {
                knob.set_db(-12.0);
            }
            let start = knob;
            knob.apply(&mut [&mut *chunk]);
            pot.process_knob(&mut [chunk], start);
        }
        x
    };
    let (fine, coarse) = (run(1), run(480));
    let worst = fine
        .iter()
        .zip(&coarse)
        .map(|(a, b)| (a - b).abs())
        .fold(0.0_f64, f64::max);
    assert!(worst < 1e-12, "the block size moved the output by {worst}");
}

/// Fully open the pot passes the signal bit for bit; part way down it
/// takes a little treble and leaves the midband.
#[test]
fn part_way_down_it_loses_a_little_treble() {
    let rate = 96e3;
    let gain_at = |a: f64, hz: f64| {
        let mut pot = RealPot::new(100e3, 1e6, 162e-12, rate, 1);
        let n = (rate * 0.2) as usize;
        let mut x: Vec<f64> = (0..n)
            .map(|i| (std::f64::consts::TAU * hz * i as f64 / rate).sin())
            .collect();
        let input = x.clone();
        for block in x.chunks_mut(256) {
            pot.process(&mut [block], a);
        }
        if a == 1.0 {
            assert_eq!(x, input);
        }
        let tail = n / 2;
        let peak = x[tail..].iter().fold(0.0_f64, |m, v| m.max(v.abs()));
        20.0 * peak.log10()
    };
    gain_at(1.0, 20e3);
    let treble = gain_at(0.5, 20e3);
    assert!(treble < -0.3 && treble > -3.0, "{treble}");
    assert!(gain_at(0.5, 1e3).abs() < 0.01);
}
