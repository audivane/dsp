use super::*;
use rustfft::FftPlanner;
use std::time::Instant;

use crate::math::db::magnitude_to_db;

/// Independent sharp target from the config alone: flat 0 dB below the
/// start, the configured slope to the (clamped) end, flat above, shifted
/// so the pivot is 0 dB.
fn target_db(cfg: &TiltConfig, fs: f64, f: f64) -> f64 {
    let a = cfg.start_hz;
    let b = cfg.end_hz.min(0.45 * fs);
    let s = cfg.effective_slope_db_per_oct().unwrap();
    let raw = |f: f64| {
        let oct = if f <= a { 0.0 } else { (f / a).log2() };
        s * oct.min((b / a).log2())
    };
    let offset = match cfg.pivot {
        TiltPivot::Start => 0.0,
        TiltPivot::End => raw(b),
        TiltPivot::Center => raw((a * b).sqrt()),
        TiltPivot::Hz(hz) => raw(hz),
    };
    raw(f) - offset
}

fn config(slope: f64, start: f64, end: f64, pivot: TiltPivot) -> TiltConfig {
    TiltConfig {
        enabled: true,
        slope_db_per_oct: Some(slope),
        total_db: None,
        start_hz: start,
        end_hz: end,
        pivot,
    }
}

struct Measured {
    outside: f64,
    inside: f64,
    delivered: f64,
    requested: f64,
    sections: usize,
    ms: f64,
}

fn assert_stable_min_phase(t: &TiltFilter) {
    for c in &t.shelves {
        assert!(c.a1.abs() < 1.0, "unstable pole: {c:?}");
        assert!((c.b1 / c.b0).abs() < 1.0, "non-minimum-phase zero: {c:?}");
    }
    // Second-order: both roots of 1 + c1 z^-1 + c2 z^-2 inside the unit
    // circle iff |c2| < 1 and |c1| < 1 + c2.
    for c in &t.corners {
        assert!(
            c.a2.abs() < 1.0 && c.a1.abs() < 1.0 + c.a2,
            "unstable: {c:?}"
        );
        let (n1, n2) = (c.b1 / c.b0, c.b2 / c.b0);
        assert!(
            n2.abs() < 1.0 && n1.abs() < 1.0 + n2,
            "non-min-phase: {c:?}"
        );
    }
}

fn measure(cfg: &TiltConfig, fs: f64) -> Measured {
    let t0 = Instant::now();
    let tilt = TiltFilter::design(cfg, fs).unwrap_or_else(|e| panic!("{cfg:?} at {fs}: {e}"));
    let ms = t0.elapsed().as_secs_f64() * 1e3;
    assert_stable_min_phase(&tilt);
    let a = cfg.start_hz;
    let b = cfg.end_hz.min(0.45 * fs);
    let fmax = 20_000.0_f64.min(0.45 * fs);
    let (mut outside, mut inside) = (0.0_f64, 0.0_f64);
    // Denser than the designer's own validation, log and linear grids.
    for i in 0..=8192 {
        for f in [
            20.0 * (fmax / 20.0).powf(i as f64 / 8192.0),
            20.0 + (fmax - 20.0) * i as f64 / 8192.0,
        ] {
            let e = (magnitude_to_db(tilt.response(f).norm().max(1e-300)) - target_db(cfg, fs, f))
                .abs();
            if (f / a).log2().abs() < 1.0 / 6.0 || (f / b).log2().abs() < 1.0 / 6.0 {
                inside = inside.max(e);
            } else {
                outside = outside.max(e);
            }
        }
    }
    let delivered = magnitude_to_db(tilt.response(b).norm().max(1e-300))
        - magnitude_to_db(tilt.response(a).norm().max(1e-300));
    let requested = cfg.effective_slope_db_per_oct().unwrap() * (b / a).log2();
    let s = cfg.effective_slope_db_per_oct().unwrap().abs();
    assert!(
        outside <= MAX_ERROR_DB,
        "{cfg:?} at {fs}: outside {outside:.4}"
    );
    assert!(
        inside <= MAX_ERROR_DB + CORNER_ALLOWANCE_PER_SLOPE * s,
        "{cfg:?} at {fs}: corner {inside:.4}"
    );
    assert!(
        (delivered - requested).abs() <= MAX_TOTAL_ERROR_DB,
        "{cfg:?} at {fs}: delivered {delivered:.4} of {requested:.4}"
    );
    Measured {
        outside,
        inside,
        delivered,
        requested,
        sections: tilt.section_count(),
        ms,
    }
}

#[test]
fn tilt_accuracy_benchmarks_across_sample_rates() {
    let cases = [
        (
            "-0.7/oct 20-20k pivot 1k",
            config(-0.7, 20.0, 20_000.0, TiltPivot::Hz(1000.0)),
        ),
        (
            "-0.7/oct 20-20k start",
            config(-0.7, 20.0, 20_000.0, TiltPivot::Start),
        ),
        (
            "+1/oct 200-20k start",
            config(1.0, 200.0, 20_000.0, TiltPivot::Start),
        ),
        (
            "-3/oct 2k-10k center",
            config(-3.0, 2000.0, 10_000.0, TiltPivot::Center),
        ),
        (
            "+6/oct 1k-2k start",
            config(6.0, 1000.0, 2000.0, TiltPivot::Start),
        ),
        (
            "+6/oct 1/6 oct 1k",
            config(6.0, 1000.0, 1000.0 * 2f64.powf(1.0 / 6.0), TiltPivot::Start),
        ),
        (
            "+6/oct 10k-20k end",
            config(6.0, 10_000.0, 20_000.0, TiltPivot::End),
        ),
    ];
    eprintln!(
        "| setting | fs | max err outside | max err corners | delivered / requested | sections | ms |"
    );
    for (name, cfg) in cases {
        for fs in [44_100.0, 48_000.0, 96_000.0, 192_000.0, 384_000.0] {
            let m = measure(&cfg, fs);
            eprintln!(
                "| {name} | {fs:.0} | {:.4} | {:.4} | {:+.3} / {:+.3} | {} | {:.2} |",
                m.outside, m.inside, m.delivered, m.requested, m.sections, m.ms
            );
        }
    }
    // The edges the sharp target promises: bass under a "start" pivot is
    // untouched, and the band edge delivers its full value.
    let t = TiltFilter::design(&config(1.0, 200.0, 20_000.0, TiltPivot::Start), 48_000.0).unwrap();
    assert!(magnitude_to_db(t.response(100.0).norm().max(1e-300)).abs() < 0.02);
    assert!(magnitude_to_db(t.response(200.0).norm().max(1e-300)).abs() < 0.05);
}

#[test]
fn extremes_meet_target() {
    for fs in [44_100.0, 48_000.0, 96_000.0, 192_000.0, 384_000.0] {
        for total in [-24.0, -0.003, 0.003, 24.0] {
            let cfg = TiltConfig {
                slope_db_per_oct: None,
                total_db: Some(total),
                ..config(0.0, 20.0, 20_000.0, TiltPivot::Hz(20.0))
            };
            measure(&cfg, fs);
        }
        for slope in [-6.0, 6.0] {
            measure(&config(slope, 20.0, 160.0, TiltPivot::Hz(20.0)), fs);
            let top = (0.45 * fs).min(TILT_MAX_HZ);
            let a = top / 2f64.powf(1.0 / 6.0);
            measure(&config(slope, a, top, TiltPivot::End), fs);
            measure(
                &config(slope, 20.0, 20.0 * 2f64.powf(1.0 / 6.0), TiltPivot::Start),
                fs,
            );
        }
    }
}

#[test]
fn pivots_are_exact_and_continuous_including_band_edges() {
    for fs in [44_100.0, 48_000.0, 96_000.0, 192_000.0] {
        for slope in [-3.0, -0.3, 0.3, 1.0, 3.0] {
            let cfg = config(slope, 200.0, 20_000.0, TiltPivot::Start);
            for (pivot, anchor) in [
                (TiltPivot::Start, 0.0),
                (TiltPivot::End, fs / 2.0),
                (
                    TiltPivot::Center,
                    (200.0 * 20_000.0_f64.min(0.45 * fs)).sqrt(),
                ),
                (TiltPivot::Hz(200.0), 200.0),
                (TiltPivot::Hz(210.0), 210.0),
                // Above the clamped end (44.1 kHz) it is the end pivot.
                (
                    TiltPivot::Hz(20_000.0),
                    if 20_000.0 > 0.45 * fs {
                        fs / 2.0
                    } else {
                        20_000.0
                    },
                ),
            ] {
                let t = TiltFilter::design(&TiltConfig { pivot, ..cfg }, fs).unwrap();
                assert!(
                    magnitude_to_db(t.response(anchor).norm().max(1e-300)).abs() < 1e-10,
                    "{pivot:?} at {fs}"
                );
            }
            let at = |p: f64| {
                let t = TiltFilter::design(
                    &TiltConfig {
                        pivot: TiltPivot::Hz(p),
                        ..cfg
                    },
                    fs,
                )
                .unwrap();
                magnitude_to_db(t.response(1000.0).norm().max(1e-300))
            };
            assert!((at(219.99) - at(220.01)).abs() < 0.001);
        }
    }
}

#[test]
fn a_fit_that_cannot_meet_the_target_is_an_error() {
    // Equal fixed frequencies with zero total can only produce identity.
    // The incompatible target must exhaust damping and return an error.
    let err = refine(&mut vec![0.0, 0.0], &[vec![1.0, 1.0]], &[1.0], 0.0).unwrap_err();
    assert!(err.contains("did not converge"));
}

#[test]
fn tilt_process_matches_analytic_response() {
    let fs = 48_000.0;
    let tilt = TiltFilter::design(&config(-3.0, 200.0, 2000.0, TiltPivot::Center), fs).unwrap();
    let n = 1 << 16;
    let mut buf = vec![0.0_f64; n];
    buf[0] = 1.0;
    let mut state = tilt.new_state();
    // Odd block sizes, including empty blocks.
    let mut pos = 0;
    for len in [0, 1, 7, 300, 0, 4096].iter().cycle() {
        if pos >= n {
            break;
        }
        let end = (pos + len).min(n);
        tilt.process_channel(&mut buf[pos..end], &mut state);
        pos = end;
    }
    let mut planner = FftPlanner::<f64>::new();
    let fft = planner.plan_fft_forward(n);
    let mut spectrum: Vec<Complex64> = buf.iter().map(|&x| Complex64::new(x, 0.0)).collect();
    fft.process(&mut spectrum);
    for bin in [10, 270, 273, 300, 2731, 3000, 6000] {
        let f = bin as f64 * fs / n as f64;
        let exact = tilt.response(f);
        assert!((exact - spectrum[bin]).norm() < 1e-6, "at {f:.1} Hz");
    }
    state.reset();
    assert_eq!(state, tilt.new_state());
}
