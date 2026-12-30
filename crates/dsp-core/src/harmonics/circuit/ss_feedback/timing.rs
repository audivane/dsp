use super::load::LoadFit;
use super::ss_feedback::{FeedbackAmp, REFERENCE};
use std::f64::consts::TAU;

#[test]
fn stereo_draw_reaches_both_lanes_through_shared_rails() {
    let rate = 192_000.0;
    let mut stereo = FeedbackAmp::new(REFERENCE, LoadFit::resistor(8.0), rate, 2).unwrap();
    let mut other = stereo.clone();
    let mut mono = FeedbackAmp::new(REFERENCE, LoadFit::resistor(8.0), rate, 1).unwrap();
    for i in 0..(0.05 * rate) as usize {
        let drive = 1.2 * (TAU * 1_000.0 * i as f64 / rate).sin();
        assert!(mono.tick(drive, None, 32).0.is_some());
        let both = stereo.rail();
        assert!(stereo.tick(drive, Some(both), 32).0.is_some());
        assert!(other.tick(drive, Some(both), 32).0.is_some());
        stereo.advance_supply(std::array::from_fn(|r| {
            stereo.draw().0[r] + other.draw().0[r]
        }));
    }
    assert!(mono.rail()[0] > stereo.rail()[0] + 0.5);
}
