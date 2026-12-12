use super::load::LoadFit;
use super::ss_feedback::{FeedbackAmp, REFERENCE};
use crate::harmonics::output_stage::Load;
use audivane_protocol::LoadRef;
use std::f64::consts::TAU;

#[test]
fn speakers_draw_the_current_of_their_reactive_impedance() {
    fn response<const DENSE: bool>(load: LoadFit, rate: f64) -> (f64, f64) {
        let mut amp = FeedbackAmp::new(REFERENCE, load, rate, 1).unwrap();
        let rail = amp.rail();
        let frequency = 3_000.0;
        let phase = TAU * frequency / rate;
        let n = (rate * 0.04) as usize;
        let (mut sin, mut cos, mut draw) = (0.0, 0.0, 0.0);
        for i in 0..n {
            let (a, b) = (phase * i as f64).sin_cos();
            let voltage = amp.tick_at::<DENSE>(1.2 * a, rail, 0.0, 32).0.unwrap();
            if i >= n / 2 {
                sin += voltage * a;
                cos += voltage * b;
                draw += amp.draw().0.iter().sum::<f64>();
            }
        }
        (4.0 * sin.hypot(cos) / n as f64, 2.0 * draw / n as f64)
    }

    let load = Load::from_ref(&LoadRef::Archetype {
        id: "ported_2way_8".into(),
    })
    .unwrap();
    let fit = LoadFit::new(&load, 1.0, 1.0 / 192_000.0).unwrap();
    let live = response::<false>(fit.clone(), 192_000.0);
    let reference = response::<true>(fit, 768_000.0);
    let resistor = response::<false>(LoadFit::resistor(8.0), 192_000.0);
    eprintln!(
        "Reactive load (Vpeak, A average): {live:?}, reference {reference:?}; resistive {resistor:?}"
    );
    assert!((live.0 / reference.0 - 1.0).abs() < 0.005);
    assert!((live.1 / reference.1 - 1.0).abs() < 0.03);
    assert!((live.1 / resistor.1 - 1.0).abs() > 0.08);
}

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
