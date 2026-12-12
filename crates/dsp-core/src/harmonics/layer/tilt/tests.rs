use super::*;
use crate::math::db::lin_to_db;

fn shelves(low: (f64, f64), high: (f64, f64)) -> OrderTilt {
    OrderTilt {
        low: TiltShelf::new(low.0, low.1),
        high: TiltShelf::new(high.0, high.1),
    }
}

/// As [`shelves`], with slopes (dB/oct; `None`: the default).
fn sloped(low: (f64, f64, Option<u8>), high: (f64, f64, Option<u8>)) -> OrderTilt {
    OrderTilt {
        low: TiltShelf {
            hz: low.0,
            db: low.1,
            slope: low.2,
        },
        high: TiltShelf {
            hz: high.0,
            db: high.1,
            slope: high.2,
        },
    }
}

fn gain_db(f: &TiltFilter, hz: f64, rate: f64) -> f64 {
    lin_to_db(f.response(2.0 * PI * hz / rate).norm())
}

/// Brute-force `Σ |g[n]|` over `n` samples.
fn brute_l1(f: &TiltFilter, n: usize) -> f64 {
    let mut st = TiltState::default();
    (0..n)
        .map(|i| f.tick(&mut st, if i == 0 { 1.0 } else { 0.0 }).abs())
        .sum()
}

#[test]
fn shelves_reach_their_amount_and_are_unity_at_k_khz() {
    let rate = 192_000.0;
    for k in [2, 3, 5, 9] {
        let f = TiltFilter::new(&shelves((100.0, 12.0), (2_000.0, 0.0)), k, rate).unwrap();
        assert!(gain_db(&f, k as f64 * 1000.0, rate).abs() < 1e-9);
        // Full rise well below the corner (100 Hz / 2 = 50 Hz, × k).
        let lf = gain_db(&f, k as f64 * 5.0, rate);
        assert!((lf - 12.0).abs() < 0.05, "k {k}: {lf}");
        // 12 dB/oct between the corners.
        let a = gain_db(&f, k as f64 * 60.0, rate);
        let b = gain_db(&f, k as f64 * 30.0, rate);
        assert!(b > a && b - a < 12.5, "{a} {b}");
        let f = TiltFilter::new(&shelves((100.0, 0.0), (1_000.0, 20.0)), k, rate).unwrap();
        let hf = gain_db(&f, k as f64 * 8_000.0, rate);
        // 6 dB/oct: about +16 dB three octaves above the corner, less
        // the 3 dB the shelf has at the corner (the unity point); more
        // near Nyquist (bilinear warping), never past the amount.
        assert!(
            hf > 12.0 && hf < if k < 5 { 14.0 } else { 20.0 },
            "k {k}: {hf}"
        );
        // Cuts mirror boosts.
        let f = TiltFilter::new(&shelves((100.0, -12.0), (20_000.0, -6.0)), k, rate).unwrap();
        let lf = gain_db(&f, k as f64 * 5.0, rate);
        assert!((lf + 12.0).abs() < 0.1, "k {k}: {lf}");
        assert!(gain_db(&f, k as f64 * 1000.0, rate).abs() < 1e-9);
    }
    assert!(TiltFilter::new(&shelves((100.0, 0.0), (2_000.0, 0.0)), 3, rate).is_none());
}

#[test]
fn l1_norm_is_a_tight_upper_bound() {
    for rate in [44_100.0, 192_000.0, 768_000.0] {
        for (low, high) in [
            ((20.0, 24.0), (2_000.0, 0.0)),
            ((100.0, 12.0), (2_000.0, 20.0)),
            ((2_000.0, -24.0), (200.0, -24.0)),
            ((100.0, 0.0), (500.0, 24.0)),
            ((300.0, 6.0), (20_000.0, -12.0)),
        ] {
            for k in [2, 3, 9] {
                let f = TiltFilter::new(&shelves(low, high), k, rate).unwrap();
                let l1 = f.l1_norm();
                // The longest pole here decays within 2 s at any rate.
                let brute = brute_l1(&f, (4.0 * rate) as usize);
                assert!(l1 >= brute, "{rate} {low:?} {high:?} H{k}: {l1} < {brute}");
                assert!(
                    l1 <= brute * (1.0 + 1e-6) + 1e-9,
                    "{rate} {low:?} {high:?} H{k}: {l1} vs {brute}"
                );
                assert!(l1 >= f.dc_gain().abs());
            }
        }
    }
}

#[test]
fn the_default_slopes_are_the_unsloped_design_bit_for_bit() {
    for rate in [44_100.0, 768_000.0] {
        for (low, high) in [
            ((60.0, 12.0), (6_000.0, 6.0)),
            ((300.0, -9.0), (200.0, -24.0)),
        ] {
            for k in [2, 5, 9] {
                let a = TiltFilter::new(&shelves(low, high), k, rate).unwrap();
                let b = TiltFilter::new(
                    &sloped((low.0, low.1, Some(12)), (high.0, high.1, Some(6))),
                    k,
                    rate,
                )
                .unwrap();
                assert_eq!(a, b);
                assert_eq!(a.l1_norm().to_bits(), b.l1_norm().to_bits());
            }
        }
    }
}

#[test]
fn sloped_l1_norms_are_tight_upper_bounds() {
    for rate in [44_100.0, 192_000.0, 768_000.0] {
        assert_tight_sloped_l1(rate, 2, (20.0, 24.0), (2_000.0, 0.0), Some(24), Some(6));
        assert_tight_sloped_l1(rate, 2, (2_000.0, -24.0), (200.0, -24.0), Some(6), Some(24));
        assert_tight_sloped_l1(rate, 9, (100.0, 0.0), (500.0, 24.0), Some(6), Some(24));
    }
}

#[cfg(feature = "qualification")]
#[test]
fn qualification_sloped_l1_norms_across_rates_slopes_and_orders() {
    const SLOPES: [Option<u8>; 5] = [None, Some(6), Some(12), Some(18), Some(24)];

    for rate in [44_100.0, 192_000.0, 768_000.0] {
        for slope in SLOPES {
            for (low, high) in [
                ((20.0, 24.0), (2_000.0, 0.0)),
                ((100.0, 12.0), (2_000.0, 20.0)),
                ((2_000.0, -24.0), (200.0, -24.0)),
                ((100.0, 0.0), (500.0, 24.0)),
                ((300.0, 6.0), (20_000.0, -12.0)),
            ] {
                // The slope on both shelves, and on one only.
                for (sl, sh) in [(slope, slope), (slope, Some(24)), (Some(6), slope)] {
                    for k in [2, 9] {
                        assert_tight_sloped_l1(rate, k, low, high, sl, sh);
                    }
                }
            }
        }
    }
}

fn assert_tight_sloped_l1(
    rate: f64,
    k: usize,
    low: (f64, f64),
    high: (f64, f64),
    sl: Option<u8>,
    sh: Option<u8>,
) {
    let f = TiltFilter::new(&sloped((low.0, low.1, sl), (high.0, high.1, sh)), k, rate).unwrap();
    let l1 = f.l1_norm();
    // The slowest pole here (a 6 dB/oct cut of 24
    // dB from H2 of 20 Hz, 2.5 Hz) decays within 2 s.
    let brute = brute_l1(&f, (4.0 * rate) as usize);
    let what = format!("{rate} {low:?}/{sl:?} {high:?}/{sh:?} H{k}");
    assert!(l1 >= brute, "{what}: {l1} < {brute}");
    assert!(l1 <= brute * (1.0 + 1e-6) + 1e-9, "{what}: {l1} vs {brute}");
    assert!(l1 >= f.dc_gain().abs());
}

#[test]
fn sloped_filters_flush_and_stay_finite() {
    let f = TiltFilter::new(
        &sloped((20.0, 24.0, Some(18)), (2_000.0, -24.0, Some(24))),
        9,
        48_000.0,
    )
    .unwrap();
    let mut st = TiltState::default();
    f.tick(&mut st, 1.0);
    for _ in 0..200 {
        for _ in 0..512 {
            let y = f.tick(&mut st, 0.0);
            assert!(y.is_finite());
        }
        st.flush();
    }
    for _ in 0..2_000 {
        for _ in 0..512 {
            f.tick(&mut st, 0.0);
        }
        st.flush();
    }
    assert_eq!(st, TiltState::default());
}
