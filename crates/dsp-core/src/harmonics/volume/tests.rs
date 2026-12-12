use super::protect::PeakLimiter;
use super::*;

mod pot;

#[test]
fn ramp_is_monotone_and_bounded() {
    let mut k = Knob::new(Some(-40.0), 48_000.0);
    k.apply(&mut [&mut [1.0][..]]);
    k.set_db(-6.0);
    let mut buf = vec![1.0; 2_000];
    k.apply(&mut [&mut buf]);
    let lo = db_to_lin(-40.0);
    let hi = db_to_lin(-6.0);
    assert!(buf.windows(2).all(|w| w[1] >= w[0]));
    assert!(buf.iter().all(|&g| g >= lo - 1e-15 && g <= hi + 1e-15));
    assert_eq!(*buf.last().unwrap(), hi);
}

#[test]
fn silent_until_a_level_arrives() {
    let mut k = Knob::silent(48_000.0);
    let mut buf = vec![1.0; 64];
    k.apply(&mut [&mut buf]);
    assert!(buf.iter().all(|&x| x == 0.0));
    k.set_db(f64::NAN);
    let mut buf = vec![1.0; 64];
    k.apply(&mut [&mut buf]);
    assert!(buf.iter().all(|&x| x == 0.0));
    k.set_db(-20.0);
    let mut buf = vec![1.0; 1_000];
    k.apply(&mut [&mut buf]);
    assert!(buf[0] < 1e-3 && (buf[999] - 0.1).abs() < 1e-12);
}

#[test]
fn a_change_mid_ramp_starts_from_where_it_is() {
    let mut k = Knob::new(Some(0.0), 48_000.0);
    k.apply(&mut [&mut [1.0][..]]);
    k.set_db(-60.0);
    let mut buf = vec![1.0; 240];
    k.apply(&mut [&mut buf]);
    let mid = k.current();
    k.set_db(0.0);
    let mut next = vec![1.0; 1];
    k.apply(&mut [&mut next]);
    assert!((next[0] - mid).abs() < 1e-6);
}

#[test]
fn a_knob_that_played_nothing_jumps() {
    let mut k = Knob::new(Some(0.0), 48_000.0);
    k.set_db(-40.0);
    let mut buf = vec![1.0; 4];
    k.apply(&mut [&mut buf]);
    assert!(buf.iter().all(|&g| g == db_to_lin(-40.0)));
    k.set_db(0.0);
    let mut buf = vec![1.0; 4];
    k.apply(&mut [&mut buf]);
    assert!(buf[3] < 0.02, "{buf:?}");
}

#[test]
fn source_clips_at_full_scale_and_counts_peaks_before_gain() {
    let mut s = SourcePoint::new(Some(Knob::new(Some(-6.0), 48_000.0)), 48_000.0);
    s.clip = true;
    let mut buf = vec![3.0, -3.0, 0.5, f64::NAN];
    s.process(&mut [&mut buf]);
    assert_eq!(buf[0], 1.0);
    assert_eq!(buf[1], -1.0);
    assert!((buf[2] - 0.5 * db_to_lin(-6.0)).abs() < 1e-12);
    assert_eq!(buf[3], 0.0);
    assert_eq!(s.take_peak(), 3.0);
    assert_eq!(s.take_clips(), 2);
}

/// The review's case: with 12 dB of headroom learnt, turning a
/// Source-position knob from 0 to -12 dB lowers the knob and raises the
/// headroom at once. Played as one product, the level never goes above
/// both ends (it was 3.85 dB above them with two ramps).
#[test]
fn a_knob_move_during_a_headroom_change_never_overshoots() {
    let rate = 48_000.0;
    for (from, to) in [(0.0, -12.0), (-12.0, 0.0), (0.0, -6.0), (-3.0, -20.0)] {
        let mut s = SourcePoint::new(Some(Knob::new(Some(from), rate)), rate);
        s.clip = true;
        let headroom = |knob: f64| (12.0 + knob).clamp(0.0, 12.0);
        s.headroom.set_db(-headroom(from));
        let mut before = [0.5];
        s.process(&mut [&mut before]);
        s.headroom.set_db(-headroom(to));
        s.knob.as_mut().unwrap().set_db(to);
        let mut ramp = vec![0.5; 2_000];
        s.process(&mut [&mut ramp]);
        let top = before[0].max(*ramp.last().unwrap());
        let peak = ramp.iter().copied().fold(0.0, f64::max);
        assert!(
            peak <= top * (1.0 + 1e-12),
            "{from}->{to}: {peak} above {top}"
        );
    }
}

/// A hot sample entering the look-ahead: the gain comes down over the
/// look-ahead (no step), and the output never passes the ceiling.
#[test]
fn the_limiter_never_steps_its_gain() {
    let lookahead = 96;
    let ceiling = 0.25;
    let mut l = PeakLimiter::new(ceiling, -12.0, lookahead, 0.000_42, 1);
    let at = 480;
    let x: Vec<f64> = (0..2_000)
        .map(|i| if i == at { 1.0 } else { 0.2 })
        .collect();
    let mut y = x.clone();
    l.process(&mut [&mut y]);
    // The gain each output frame got (where the input is not near 0).
    let mut last = 1.0_f64;
    for i in lookahead..y.len() {
        let inp = x[i - lookahead];
        assert!(y[i].abs() <= ceiling + 1e-12, "{i}: {}", y[i]);
        if i - lookahead != at {
            let g = y[i] / inp;
            assert!(
                last - g <= 1.0 / lookahead as f64 + 1e-9,
                "{i}: {last} -> {g}"
            );
            last = g;
        }
    }
}
