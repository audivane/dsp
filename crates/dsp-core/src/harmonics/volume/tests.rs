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
