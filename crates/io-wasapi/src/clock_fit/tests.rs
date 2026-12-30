//! Synthetic readings at 48 kHz and 1024-frame wakes, against the true
//! QPC time of each wake. No device data: the jitter is the measured
//! pattern's shape, levels of -19, 0 and +19 frames that hold for 5 wakes
//! each (0.32 s a cycle).

use super::*;

const RATE: u32 = 48_000;
const PERIOD: u64 = 1024;

/// The reading error at wake `k`, frames: the measured pattern from
/// `phase` wakes in.
fn level(k: u64, phase: u64) -> f64 {
    [-19.0, 0.0, 19.0][((k + phase) / 5 % 3) as usize]
}

/// Wake `k`'s true QPC time, ns, for a device clock `ppm` fast of QPC.
fn true_ns(k: u64, ppm: f64) -> f64 {
    1e9 + (k * PERIOD) as f64 * 1e9 / (f64::from(RATE) * (1.0 + ppm * 1e-6))
}

/// The first wake at or past `s` seconds of the stream.
fn wake_at(s: f64) -> u64 {
    (s * f64::from(RATE) / PERIOD as f64).ceil() as u64
}

/// One pushed reading.
#[derive(Clone, Copy, Debug)]
struct Out {
    k: u64,
    /// The reading's own time and the one the fit returned, QPC ns.
    raw: u64,
    out: u64,
    /// The returned and the raw time less the true one, frames.
    err: f64,
    raw_err: f64,
    accepted: bool,
    ready: bool,
}

/// Push wakes `ks` with `err(k)` frames of reading error and `step(k)`
/// frames added to the device position.
fn run(
    fit: &mut ClockFit,
    ks: std::ops::Range<u64>,
    ppm: f64,
    err: impl Fn(u64) -> f64,
    step: impl Fn(u64) -> u64,
) -> Vec<Out> {
    let frames = |ns: f64| ns * f64::from(RATE) * 1e-9;
    ks.map(|k| {
        let t = true_ns(k, ppm);
        let raw = (t + err(k) * 1e9 / f64::from(RATE)).round() as u64;
        let stamp = fit.push(k * PERIOD + step(k), raw);
        if ppm == 0.0 && err(k) == 0.0 && step(k) == 0 {
            assert!(
                stamp.is_some(),
                "a clean reading at wake {k} must steer the loop"
            );
        }
        let out = stamp.unwrap_or(raw);
        Out {
            k,
            raw,
            out,
            err: frames(out as f64 - t),
            raw_err: frames(raw as f64 - t),
            accepted: stamp.is_some(),
            ready: fit.ready(),
        }
    })
    .collect()
}

/// The largest error from wake `from` on, frames.
fn worst(outs: &[Out], from: u64) -> f64 {
    outs.iter()
        .filter(|o| o.k >= from)
        .map(|o| o.err.abs())
        .fold(0.0, f64::max)
}

#[test]
fn warm_up_passes_the_first_reading_and_waits_for_the_ready_time() {
    let mut fit = ClockFit::new(RATE);
    assert!(!fit.ready());
    let outs = run(&mut fit, 0..wake_at(2.0), 0.0, |k| level(k, 0), |_| 0);
    assert_eq!(outs[0].out, outs[0].raw);
    let ready = wake_at(FIT_READY_S) as usize;
    assert!(
        outs[..ready].iter().all(|o| !o.ready),
        "{:?}",
        &outs[..ready]
    );
    assert!(outs[ready..].iter().all(|o| o.ready));
}

#[test]
fn a_clean_nominal_clock_passes_through() {
    let mut fit = ClockFit::new(RATE);
    for o in run(&mut fit, 0..wake_at(20.0), 0.0, |_| 0.0, |_| 0) {
        assert!(o.out.abs_diff(o.raw) <= 1, "{o:?}");
    }
}

/// A clean clock 100 ppm off QPC: a little behind while the slope is
/// taken in, then on it.
#[test]
fn a_drifting_clock_is_followed() {
    for ppm in [100.0, -100.0] {
        let mut fit = ClockFit::new(RATE);
        let outs = run(&mut fit, 0..wake_at(20.0), ppm, |_| 0.0, |_| 0);
        assert!(worst(&outs, wake_at(FIT_READY_S)) < 2.5, "{ppm} ppm");
        assert!(worst(&outs, wake_at(5.0)) < 0.01, "{ppm} ppm");
    }
}

/// The measured ±19-frame pattern, at every phase and with drift: the
/// fit never restarts on it and lands within a few frames of the clock.
#[test]
fn the_measured_jitter_is_smoothed() {
    for phase in [0, 5, 10] {
        for ppm in [0.0, 100.0, -100.0] {
            let mut fit = ClockFit::new(RATE);
            let outs = run(&mut fit, 0..wake_at(20.0), ppm, |k| level(k, phase), |_| 0);
            let at = format!("phase {phase}, {ppm} ppm");
            let raw = outs.iter().map(|o| o.raw_err.abs()).fold(0.0, f64::max);
            assert!(raw > 18.9, "{at}: raw {raw}");
            let ready = wake_at(FIT_READY_S);
            assert!(outs[ready as usize..].iter().all(|o| o.ready), "{at}");
            assert!(worst(&outs, ready) < 7.0, "{at}");
            assert!(worst(&outs, wake_at(5.0)) < 2.5, "{at}");
            assert!(worst(&outs, wake_at(10.0)) < 1.0, "{at}");
        }
    }
}

/// The device position steps 200 frames and stays: two readings are
/// rejected, the third starts the line again from there.
#[test]
fn a_sustained_step_starts_the_line_again() {
    let s = wake_at(6.0);
    for ppm in [0.0, 100.0] {
        let mut fit = ClockFit::new(RATE);
        let step = |k| if k >= s { 200 } else { 0 };
        let outs = run(&mut fit, 0..wake_at(20.0), ppm, |k| level(k, 0), step);
        let o = |k: u64| outs[k as usize];
        assert!(worst(&outs[..s as usize], wake_at(5.0)) < 2.5, "{ppm} ppm");
        for k in s..s + 2 {
            assert!(o(k).ready && !o(k).accepted, "{ppm} ppm: {:?}", o(k));
        }
        let restart = s + u64::from(FIT_JUMP_READINGS) - 1;
        assert_eq!(o(restart).out, o(restart).raw, "{ppm} ppm");
        let ready = restart + wake_at(FIT_READY_S);
        assert!((restart..ready).all(|k| !o(k).ready), "{ppm} ppm");
        assert!(outs[ready as usize..].iter().all(|o| o.ready), "{ppm} ppm");
        assert!(worst(&outs, ready) < 7.0, "{ppm} ppm");
        assert!(worst(&outs, restart + wake_at(5.0)) < 2.5, "{ppm} ppm");
    }
}

/// One reading 200 frames late, and later two in a row (fewer than a
/// step): neither can steer sync, and the line carries on without them.
#[test]
fn late_readings_are_ignored_without_losing_the_fit() {
    let s = wake_at(6.0);
    let late = [s, s + 30, s + 31];
    let mut fit = ClockFit::new(RATE);
    let err = |k| level(k, 0) + if late.contains(&k) { 200.0 } else { 0.0 };
    let outs = run(&mut fit, 0..wake_at(20.0), 0.0, err, |_| 0);
    let ready = wake_at(FIT_READY_S) as usize;
    assert!(outs[ready..].iter().all(|o| o.ready));
    for k in late {
        assert!(!outs[k as usize].accepted);
    }
    let rest: Vec<Out> = outs
        .iter()
        .copied()
        .filter(|o| !late.contains(&o.k))
        .collect();
    assert!(worst(&rest, wake_at(5.0)) < 2.5);
}

/// Readings earlier than the last, or than the first, are ignored.
#[test]
fn readings_out_of_order_are_rejected() {
    let mut fit = ClockFit::new(RATE);
    run(&mut fit, 0..wake_at(2.0), 0.0, |_| 0.0, |_| 0);
    let last = true_ns(wake_at(2.0) - 1, 0.0) as u64;
    assert_eq!(fit.push(PERIOD, last - 5_000_000), None);
    assert_eq!(fit.push(0, 1), None);
    for o in run(&mut fit, wake_at(2.0)..wake_at(4.0), 0.0, |_| 0.0, |_| 0) {
        assert!(o.ready && o.out.abs_diff(o.raw) <= 1, "{o:?}");
    }
}

/// After a reset nothing of the old line remains, its slope included,
/// and the rate is kept.
#[test]
fn reset_forgets_the_line() {
    let mut fit = ClockFit::new(RATE);
    run(&mut fit, 0..wake_at(10.0), 100.0, |k| level(k, 0), |_| 0);
    assert!(fit.ready());
    fit.reset();
    assert!(!fit.ready());
    // A new stream: a nominal clean clock from a later origin.
    let from = wake_at(30.0);
    let outs = run(&mut fit, from..from + wake_at(10.0), 0.0, |_| 0.0, |_| 0);
    assert_eq!(outs[0].out, outs[0].raw);
    let ready = wake_at(FIT_READY_S) as usize;
    assert!(outs[..ready].iter().all(|o| !o.ready));
    assert!(outs[ready..].iter().all(|o| o.ready));
    for o in &outs {
        assert!(o.out.abs_diff(o.raw) <= 1, "{o:?}");
    }
}

/// The queue's depth moves a period and back (an extra write, a skipped
/// one) while the position holds its line against QPC, as measured in
/// playback: the tracker counts resyncs of its lead, and the line, fed
/// through [`ClockFit::sync_time`] on the tracker's settled position,
/// goes on through them. A real step of the position later restarts it
/// once, and it locks again on the new line. (The pattern's phase puts
/// the line's start and restart where the tests above bound them.)
#[test]
fn a_moving_queue_depth_keeps_the_line_and_a_real_step_restarts_it() {
    const WORK_NS: f64 = 100_000.0;
    let mut tracker = crate::tracker::DacTracker::new(PERIOD as u32, RATE, PERIOD as u32);
    let mut fit = ClockFit::new(RATE);
    let s = wake_at(20.0);
    let mut resyncs_at_step = 0;
    // The prime, before `Start`.
    assert!(!tracker.wrote(PERIOD as u32, 0));
    let outs: Vec<Out> = (0..wake_at(30.0))
        .map(|k| {
            let t = true_ns(k, 0.0);
            let raw = (t + level(k, 4) * 1e9 / f64::from(RATE)).round() as u64;
            let position = k * PERIOD + if k >= s { 200 } else { 0 };
            if k == s {
                resyncs_at_step = tracker.resyncs();
            }
            let settled = tracker.position_stable();
            tracker.at_wakeup(position, t as u64);
            let stamp = fit.sync_time(settled, position, raw);
            let writes = match k % 200 {
                50 => 2,
                150 => 0,
                _ => 1,
            };
            for _ in 0..writes {
                assert!(
                    !tracker.wrote(PERIOD as u32, (t + WORK_NS) as u64),
                    "wake {k}"
                );
            }
            let out = stamp.unwrap_or(raw);
            let frames = |ns: f64| ns * f64::from(RATE) * 1e-9;
            Out {
                k,
                raw,
                out,
                err: frames(out as f64 - t),
                raw_err: frames(raw as f64 - t),
                accepted: stamp.is_some(),
                ready: fit.ready(),
            }
        })
        .collect();
    let o = |k: u64| outs[k as usize];
    assert_eq!(tracker.underruns(), 0);
    assert!(resyncs_at_step >= 8, "{resyncs_at_step} resyncs");
    assert!(tracker.resyncs() > resyncs_at_step);
    // Ready once after the start, then on through every resync.
    let first = outs.iter().position(|x| x.ready).expect("ready") as u64;
    assert!(first <= wake_at(1.0), "ready at wake {first}");
    assert!((first..s).all(|k| o(k).ready && o(k).accepted));
    assert!(worst(&outs[..s as usize], first) < 7.0);
    assert!(worst(&outs[..s as usize], first + wake_at(5.0)) < 2.5);
    // The step: two readings off the line, the third starts it again.
    for k in s..s + 2 {
        assert!(o(k).ready && !o(k).accepted, "{:?}", o(k));
    }
    let restart = s + u64::from(FIT_JUMP_READINGS) - 1;
    let ready = restart + wake_at(FIT_READY_S);
    assert!((restart..ready).all(|k| !o(k).ready && !o(k).accepted));
    assert!(outs[ready as usize..].iter().all(|x| x.ready && x.accepted));
    assert!(worst(&outs, ready) < 7.0);
    assert!(worst(&outs, restart + wake_at(5.0)) < 2.5);
}
