use super::super::Knob;
use super::super::real_pot::RealPot;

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
