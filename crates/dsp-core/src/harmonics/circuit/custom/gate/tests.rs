//! Regression decks for the gate: resonances the render set missed, exact
//! trial accounting, supported rates and deadlines.

use super::super::deck::{Deck, DeckBuilder, OutputLevel};
use super::super::parts::diode::DiodeLaw;
use super::*;

/// A series LC into the 47 k load with a diode to a 10 V rail (the only
/// nonlinear part, reverse biased): a resonance near 19 kHz of Q about
/// 100, at 1 V in and out.
fn resonant(henry: f64, farad: f64) -> Deck {
    let mut d = DeckBuilder::new();
    d.set_input("in", 47e3, 1.0).unwrap();
    d.set_output("o", OutputLevel::Line, 1.0).unwrap();
    d.inductor("l1", "in", "o", henry).unwrap();
    d.capacitor("c1", "o", "0", farad).unwrap();
    d.voltage("v1", "a", "0", 10.0).unwrap();
    d.diode("d1", "in", "a", DiodeLaw::Silicon).unwrap();
    d.finish().unwrap()
}

const L: f64 = 0.003_809_328_354_704_709;
const C: f64 = 1.724_458_286_421_326e-8;

/// The same network damped (Q about 1) is admitted, and the probe
/// reports its gain and the played peak.
#[test]
fn a_damped_network_is_admitted_with_its_response() {
    let mut d = DeckBuilder::new();
    d.set_input("in", 47e3, 1.0).unwrap();
    d.set_output("o", OutputLevel::Line, 1.0).unwrap();
    d.inductor("l1", "in", "m", L).unwrap();
    d.resistor("r1", "m", "o", 470.0).unwrap();
    d.capacitor("c1", "o", "0", C).unwrap();
    d.voltage("v1", "a", "0", 10.0).unwrap();
    d.diode("d1", "in", "a", DiodeLaw::Silicon).unwrap();
    let a = admit(&d.finish().unwrap(), &TerminalLoad::Resistor(47e3), 192e3).unwrap();
    for r in &a.reports {
        let resp = r.response;
        assert!(resp.gain > 1.0 && resp.gain < 1.5, "{resp:?}");
        assert!(resp.peak_v > 0.9 && resp.peak_v < 1.5, "{resp:?}");
        assert!(resp.ticks > 0);
    }
    assert!(a.probe_peak() < MAX_OUTPUT_OVER_PEAK);
}

/// A 0.1 ohm, 2.89 uF low-pass at 30 V: at 384 kHz the +30 V to -30 V step
/// converges out of bounds on the full step once, and the half steps
/// recover it. Admission counts that trial, as a direct replay does.
fn fast_lowpass() -> Deck {
    let mut d = DeckBuilder::new();
    d.set_input("in", 47e3, 30.0).unwrap();
    d.set_output("o", OutputLevel::Line, 30.0).unwrap();
    d.resistor("r1", "in", "o", 0.1).unwrap();
    d.capacitor("c1", "o", "0", 2.89e-6).unwrap();
    d.voltage("v1", "a", "0", 150.0).unwrap();
    d.diode("d1", "in", "a", DiodeLaw::Silicon).unwrap();
    d.finish().unwrap()
}

#[test]
fn a_cancel_from_another_thread_stops_a_running_admission() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};
    let deck = resonant(L, C);
    let load = TerminalLoad::Resistor(47e3);
    let cancel = AtomicBool::new(false);
    let start = Instant::now();
    let full = std::thread::scope(|s| {
        s.spawn(|| {
            std::thread::sleep(Duration::from_millis(5));
            cancel.store(true, Ordering::Relaxed);
        });
        admit_cancellable(&deck, &load, 192e3, &cancel)
    });
    assert_eq!(full.err(), Some(Reject::Cancelled));
    assert!(
        start.elapsed() < Duration::from_secs(5),
        "{:?}",
        start.elapsed()
    );
}

/// A full step out of bounds whose half steps never finish, sustained for
/// a window with no accepted tick, is a runaway (playback mutes): the
/// step above with the pair's cap at 1 never gets past its first tick. An
/// accepted tick or a restore starts the count again.
#[test]
fn a_sustained_out_of_bounds_failure_is_a_runaway() {
    use super::super::lane::{TICK_EVALS, WINDOW_TICKS};
    let c = compile(&fast_lowpass(), &TerminalLoad::Resistor(47e3), 384e3).unwrap();
    let step = (STEP_S * c.rate).round() as usize;
    let mut lane = Lane::new(&c).with_caps(TICK_EVALS, 1);
    let hold = |lane: &mut Lane| {
        for _ in 0..step {
            assert!(lane.tick(30.0).out.is_some());
        }
    };
    let fail = |lane: &mut Lane, n: usize| {
        for t in 1..=n {
            let tick = lane.tick(-30.0);
            assert!(tick.reason.is_some(), "{t}: {tick:?}");
            let want = if t < WINDOW_TICKS {
                TickKind::Failed
            } else {
                TickKind::Runaway
            };
            assert_eq!(tick.kind, want, "{t}: {tick:?}");
        }
    };
    hold(&mut lane);
    fail(&mut lane, WINDOW_TICKS);
    // Nothing changed: the held level is still accepted, and counts anew.
    assert_eq!(lane.tick(30.0).kind, TickKind::Full);
    fail(&mut lane, WINDOW_TICKS - 1);
    assert_eq!(lane.tick(30.0).kind, TickKind::Full);
    fail(&mut lane, WINDOW_TICKS - 1);
    lane.restore();
    hold(&mut lane);
    fail(&mut lane, WINDOW_TICKS);
    assert_eq!(lane.stats.runaway, 2, "{:?}", lane.stats);
}

/// A series LC below the grid's 5 Hz edge (2 Hz, Q 20; 3 Hz, Q 10): the
/// poles find it; it cannot play to steady state within the probe, and
/// its predicted 20 V (10 V) refuses.
fn subsonic(henry: f64, farad: f64) -> Deck {
    let mut d = DeckBuilder::new();
    d.set_input("in", 47e3, 1.0).unwrap();
    d.set_output("o", OutputLevel::Line, 1.0).unwrap();
    d.inductor("l1", "in", "o", henry).unwrap();
    d.capacitor("c1", "o", "0", farad).unwrap();
    d.voltage("v1", "a", "0", 10.0).unwrap();
    d.diode("d1", "in", "a", DiodeLaw::Silicon).unwrap();
    d.finish().unwrap()
}

#[test]
fn a_resonance_below_the_grid_is_refused() {
    // f = 1 / (2 pi sqrt(LC)), Q = R / sqrt(L / C) with R = 47 k.
    let q10_3hz = {
        let z = 47e3 / 10.0;
        let w = TAU * 3.0;
        (z / w, 1.0 / (z * w))
    };
    for ((henry, farad), (hz, q)) in [((187.0, 3.386e-5), (2.0, 20.0)), (q10_3hz, (3.0, 10.0))] {
        for rate in [192e3, 384e3] {
            match admit(&subsonic(henry, farad), &TerminalLoad::Resistor(47e3), rate) {
                Err(Reject::Resonance { hz: at, gain, .. }) => {
                    assert!((at - hz).abs() < 0.1, "{hz} Hz at {rate}: {at}");
                    assert!((gain / q - 1.0).abs() < 0.05, "{hz} Hz at {rate}: {gain}");
                }
                other => panic!("{hz} Hz at {rate}: {other:?}"),
            }
        }
    }
}

#[test]
fn mandatory_drive_has_a_unity_region_and_a_smooth_finite_ceiling() {
    for peak in [0.001, 0.16, 2.12132, 80.0] {
        let mut previous = 0.0;
        for j in 0..=2048 {
            let x = peak * j as f64 / 1024.0;
            let y = bounded_drive(x, peak);
            assert!(y >= previous && y <= x && y <= DRIVE_CAP * peak);
            assert_eq!(bounded_drive(-x, peak), -y);
            if x <= peak {
                assert_eq!(y, x);
            }
            if x >= 1.5 * peak {
                assert_eq!(y, DRIVE_CAP * peak);
            }
            previous = y;
        }
        assert_eq!(bounded_drive(f64::MAX, peak), DRIVE_CAP * peak);
        assert_eq!(bounded_drive(f64::NEG_INFINITY, peak), 0.0);
        assert_eq!(bounded_drive(f64::NAN, peak), 0.0);
    }
}
