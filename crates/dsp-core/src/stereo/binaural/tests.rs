use super::*;
use crate::Stage;
use crate::stereo::crossfeed::Crossfeed;
use audivane_protocol::{CrossfeedConfig, CrossfeedMode};

fn pos(az: f64) -> BinauralPosition {
    BinauralPosition {
        azimuth_deg: az,
        elevation_deg: 0.0,
        requested_azimuth_deg: az,
        requested_elevation_deg: 0.0,
        distance_deg: 0.0,
        distance_m: 1.4,
    }
}

fn short(seed: u64, len: usize) -> Vec<f64> {
    let mut s = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    (0..len)
        .map(|n| {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            let x = ((s >> 11) as f64 / (1u64 << 53) as f64) - 0.5;
            x * (-(n as f64) / 24.0).exp()
        })
        .collect()
}

fn set(rate: u32) -> BinauralSet {
    BinauralSet {
        irs: [short(1, 96), short(2, 80), short(3, 90), short(4, 70)],
        sample_rate: rate,
        left: pos(30.0),
        right: pos(-30.0),
        source: "test".into(),
        note: None,
    }
}

fn binaural(rate: f64, max_block: usize) -> Crossfeed {
    let s = set(rate as u32);
    let cfg = CrossfeedConfig {
        enabled: true,
        mode: CrossfeedMode::Binaural,
        ..CrossfeedConfig::default()
    };
    Crossfeed::try_new_with(&cfg, rate, 2, max_block, Some(&s)).unwrap()
}

fn convolve(x: &[f64], h: &[f64]) -> Vec<f64> {
    let mut y = vec![0.0; x.len()];
    for (n, yn) in y.iter_mut().enumerate() {
        let k = h.len().min(n + 1);
        let mut acc = 0.0;
        for j in 0..k {
            acc += h[j] * x[n - j];
        }
        *yn = acc;
    }
    y
}

fn run(cf: &mut Crossfeed, l: &mut [f64], r: &mut [f64], max_block: usize) {
    let mut i = 0;
    let mut b = 1;
    while i < l.len() {
        let e = (i + b).min(l.len());
        cf.process(&mut [&mut l[i..e], &mut r[i..e]]);
        i = e;
        b = (b * 7 + 3) % max_block + 1;
    }
}

#[test]
fn rendering_matches_naive_matrix_convolution_at_every_rate() {
    for rate in [44_100.0, 48_000.0, 96_000.0] {
        let max_block = 64;
        let mut cf = binaural(rate, max_block);
        let native = set(rate as u32);
        let staged = Binaural::try_new(&native, rate, max_block)
            .unwrap()
            .with_side(SideStep::new(1.0, None, None));
        let paths = staged.paths().clone();
        let lat = cf.latency_frames();
        let n = 4096;
        let mut l: Vec<f64> = (0..n).map(|i| 0.5 * (i as f64 * 0.031).sin()).collect();
        let mut r: Vec<f64> = (0..n).map(|i| 0.4 * (i as f64 * 0.017).cos()).collect();
        let (in_l, in_r) = (l.clone(), r.clone());
        run(&mut cf, &mut l, &mut r, max_block);
        // The stage's paths are after resampling and the level rule; the
        // naive reference convolves them exactly.
        let ll = convolve(&in_l, &paths[LL]);
        let rl = convolve(&in_r, &paths[RL]);
        let lr = convolve(&in_l, &paths[LR]);
        let rr = convolve(&in_r, &paths[RR]);
        let mut peak = 0.0f64;
        let mut err = 0.0f64;
        for i in 0..n {
            let want_l = ll[i] + rl[i];
            let want_r = lr[i] + rr[i];
            if i + lat < n {
                err = err.max((l[i + lat] - want_l).abs());
                err = err.max((r[i + lat] - want_r).abs());
            }
            peak = peak.max(want_l.abs()).max(want_r.abs());
        }
        assert!(
            err <= 1e-12 * peak.max(1e-6),
            "{rate}: err {err:e}, peak {peak}"
        );
    }
}

#[test]
fn peak_bound_holds_and_is_the_row_l1_without_width() {
    let cf = binaural(48_000.0, 64);
    let bound = cf.peak_gain_bound();
    let staged = Binaural::try_new(&set(48_000), 48_000.0, 64)
        .unwrap()
        .with_side(SideStep::new(1.0, None, None));
    let p = staged.paths();
    let l1 = |v: &[f64]| v.iter().map(|x| x.abs()).sum::<f64>();
    let exact = (l1(&p[LL]) + l1(&p[RL])).max(l1(&p[LR]) + l1(&p[RR]));
    assert!((bound / exact - 1.0).abs() < 1e-12);

    // The input that reaches the bound: L = sign(LL[N-1-n]),
    // R = sign(RL[N-1-n]).
    // Drive the louder output's row at its own bound.
    let (direct, cross) = if l1(&p[LL]) + l1(&p[RL]) >= l1(&p[LR]) + l1(&p[RR]) {
        (LL, RL)
    } else {
        (LR, RR)
    };
    let sign = |x: f64| if x < 0.0 { -1.0 } else { 1.0 };
    let tap = |ir: usize, n: usize| {
        let h = &p[ir];
        if n < h.len() { h[n] } else { 0.0 }
    };
    let taps = p[direct].len().max(p[cross].len());
    let mut cf = binaural(48_000.0, 64);
    let lat = cf.latency_frames();
    let n = taps + lat;
    let mut l: Vec<f64> = (0..n)
        .map(|i| {
            if i < taps {
                sign(tap(direct, taps - 1 - i))
            } else {
                0.0
            }
        })
        .collect();
    let mut r: Vec<f64> = (0..n)
        .map(|i| {
            if i < taps {
                sign(tap(cross, taps - 1 - i))
            } else {
                0.0
            }
        })
        .collect();
    run(&mut cf, &mut l, &mut r, 64);
    let out = if direct == LL { &l } else { &r };
    assert!(
        out[taps - 1 + lat].abs() > bound * (1.0 - 2e-9),
        "{} of {bound}",
        out[taps - 1 + lat].abs()
    );
}

#[test]
fn non_finite_taps_are_refused() {
    for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        for path in 0..4 {
            let mut s = set(48_000);
            s.irs[path][7] = bad;
            let err = Binaural::try_new(&s, 48_000.0, 64).err().expect("refused");
            assert_eq!(err, BinauralError::NonFiniteIr(path), "{bad}");
        }
    }
    // The stage's guard is the loader's too: a set that reached it any
    // other way cannot run NaN taps for good.
    let mut s = set(48_000);
    s.irs[LR][0] = f64::NAN;
    let cfg = CrossfeedConfig {
        enabled: true,
        mode: CrossfeedMode::Binaural,
        ..CrossfeedConfig::default()
    };
    let err = Crossfeed::try_new_with(&cfg, 48_000.0, 2, 64, Some(&s)).unwrap_err();
    assert!(err.to_string().contains("non-finite"), "{err}");
}
