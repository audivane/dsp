use super::*;

const RATES: [f64; 4] = [44_100.0, 48_000.0, 96_000.0, 192_000.0];

/// A custom config (the tests below check its exact peak bound).
fn cfg(mode: CrossfeedMode) -> CrossfeedConfig {
    CrossfeedConfig {
        enabled: true,
        mode,
        cutoff_hz: 1200.0,
        feed_db: 7.5,
        ..CrossfeedConfig::default()
    }
}

fn log_freqs(n: usize) -> Vec<f64> {
    (0..n)
        .map(|i| 20.0 * 1000f64.powf(i as f64 / (n - 1) as f64))
        .collect()
}

/// Reference bs2b responses written straight from the published
/// equations (independent of `bs2b_design`).
fn bs2b_reference(fc: f64, level: f64, fs: f64, f: f64) -> (Complex64, Complex64) {
    let gb_lo = level * -5.0 / 6.0 - 3.0;
    let gb_hi = level / 6.0 - 3.0;
    let g_lo = 10f64.powf(gb_lo / 20.0);
    let g_hi = 1.0 - 10f64.powf(gb_hi / 20.0);
    let gd_hi = 20.0 * g_hi.log10();
    let fc_hi = fc * 2f64.powf((gb_lo - gd_hi) / 12.0);
    let x = (-1.0 / (fs / (2.0 * PI * fc))).exp();
    let xh = (-1.0 / (fs / (2.0 * PI * fc_hi))).exp();
    let zi = Complex64::from_polar(1.0, -2.0 * PI * f / fs);
    let one = Complex64::new(1.0, 0.0);
    let lo = (g_lo * (1.0 - x)) / (one - zi * x);
    let hi = ((1.0 - g_hi * (1.0 - xh)) - zi * xh) / (one - zi * xh);
    (hi, lo)
}

/// Measure direct and cross responses by pushing an impulse through
/// the stage (in odd-sized blocks) and taking the DFT.
fn measured(cf: &mut Crossfeed, freqs: &[f64], fs: f64) -> Vec<(Complex64, Complex64)> {
    let n = 1 << 15;
    let mut l = vec![0.0; n];
    let mut r = vec![0.0; n];
    l[0] = 1.0;
    let mut i = 0;
    let mut b = 1;
    while i < n {
        let e = (i + b).min(n);
        cf.process(&mut [&mut l[i..e], &mut r[i..e]]);
        i = e;
        b = b % 97 + 13;
    }
    freqs
        .iter()
        .map(|&f| {
            let mut d = Complex64::new(0.0, 0.0);
            let mut c = Complex64::new(0.0, 0.0);
            for k in 0..n {
                let w = Complex64::from_polar(1.0, -2.0 * PI * f * k as f64 / fs);
                d += w * l[k];
                c += w * r[k];
            }
            (d, c)
        })
        .collect()
}

/// Group delay (s) of `h(f)` by central difference of its phase.
fn group_delay(h: impl Fn(f64) -> Complex64, f: f64) -> f64 {
    let df = f * 1e-4;
    let p1 = h(f - df).arg();
    let p2 = h(f + df).arg();
    -(p2 - p1) / (2.0 * PI * 2.0 * df)
}

#[test]
fn bs2b_matches_published_equations_magnitude_and_phase() {
    let presets = [
        (CrossfeedMode::Bs2bDefault, 700.0, 4.5),
        (CrossfeedMode::Bs2bChuMoy, 700.0, 6.0),
        (CrossfeedMode::Bs2bJanMeier, 650.0, 9.5),
        (CrossfeedMode::Bs2bCustom, 1200.0, 7.5),
    ];
    let freqs = [20.0, 100.0, 700.0, 995.0, 3000.0, 10_000.0, 20_000.0];
    for fs in RATES {
        for (mode, fc, level) in presets {
            let mut cf = Crossfeed::try_new(&cfg(mode), fs, 2).unwrap();
            // The reference responses' L1 norms in closed form (direct
            // 1 - G_hi + 2 G_hi x_h, cross G_lo), times the level, are the
            // stage's peak bound.
            let gb_hi = level / 6.0 - 3.0;
            let g_hi = 1.0 - 10f64.powf(gb_hi / 20.0);
            let g_lo = 10f64.powf((level * -5.0 / 6.0 - 3.0) / 20.0);
            let (_, _, fc_hi) = bs2b_design(fc, level, fs);
            let xh = (-2.0 * PI * fc_hi / fs).exp();
            let s = db_to_lin(cf.level_db());
            let l1 = 1.0 - g_hi + 2.0 * g_hi * xh + g_lo;
            assert!((cf.peak_gain_bound() / (s * l1) - 1.0).abs() < 1e-9);

            let meas = measured(&mut cf, &freqs, fs);
            for (&f, (d, c)) in freqs.iter().zip(meas) {
                let (hi, lo) = bs2b_reference(fc, level, fs, f);
                assert!((d - hi * s).norm() < 1e-9, "{mode:?} {fs} {f}: direct");
                assert!((c - lo * s).norm() < 1e-9, "{mode:?} {fs} {f}: cross");
                // Relative phase cross vs direct.
                let dphi = (c / d).arg() - (lo / hi).arg();
                assert!(dphi.abs() < 1e-7, "{mode:?} {fs} {f}: phase {dphi}");
            }
            // DC ratio is the feed level.
            let ratio = lin_to_db(cf.direct_response(0.0).norm() / cf.cross_response(0.0).norm());
            assert!((ratio - level).abs() < 1e-9, "{mode:?}: ratio {ratio}");
            // Relative LF delay matches the reference equations.
            let tau = group_delay(|f| cf.cross_response(f) / cf.direct_response(f), 100.0);
            let tau_ref = group_delay(
                |f| {
                    let (hi, lo) = bs2b_reference(fc, level, fs, f);
                    lo / hi
                },
                100.0,
            );
            assert!(
                (tau - tau_ref).abs() < 1e-9,
                "{mode:?} {fs}: {tau} vs {tau_ref}"
            );
        }
    }
}

#[test]
fn linkwitz_is_mono_flat_with_0_3_ms_interaural_delay() {
    for fs in RATES {
        let cf = Crossfeed::try_new(&cfg(CrossfeedMode::Linkwitz), fs, 2).unwrap();
        let s = 10f64.powf(cf.level_db() / 20.0);
        for f in log_freqs(200) {
            let dev = lin_to_db(cf.mono_response(f).norm() / s);
            assert!(dev.abs() < 1e-9, "mono deviation {dev} dB at {f} Hz, {fs}");
        }
        let tau = group_delay(|f| cf.cross_response(f) / cf.direct_response(f), 20.0);
        assert!(
            (tau - LINKWITZ_DELAY_S).abs() < 0.003 * LINKWITZ_DELAY_S,
            "{fs}: relative delay {} ms",
            tau * 1e3
        );
        let ratio = lin_to_db(cf.direct_response(0.0).norm() / cf.cross_response(0.0).norm());
        assert!((ratio - 6.0).abs() < 1e-9);
    }
}

#[test]
fn output_stays_within_the_peak_bound_for_worst_case_signals() {
    for fs in RATES {
        for mode in [
            CrossfeedMode::Bs2bDefault,
            CrossfeedMode::Bs2bChuMoy,
            CrossfeedMode::Bs2bJanMeier,
            CrossfeedMode::Linkwitz,
        ] {
            let mut cf = Crossfeed::try_new(&cfg(mode), fs, 2).unwrap();
            let bound = cf.peak_gain_bound();
            // No cut for safety: the matched level goes over.
            assert!(bound > 1.0, "{mode:?} {fs}: bound {bound}");
            // A hard case: L=-1, R=+1 for 256 samples, then flipped.
            let mut l: Vec<f64> = (0..1024)
                .map(|i| if i < 256 { -1.0 } else { 1.0 })
                .collect();
            let mut r: Vec<f64> = l.iter().map(|x| -x).collect();
            cf.process(&mut [&mut l, &mut r]);
            let peak = l.iter().chain(&r).fold(0.0_f64, |m, x| m.max(x.abs()));
            assert!(peak <= bound * (1.0 + 1e-12), "{mode:?} {fs}: peak {peak}");

            // The input that attains the L1 bound for the left output at
            // sample N: L = sign(h_d[N-n]), R = sign(h_c[N-n]).
            cf.reset();
            let n = 4096;
            let mut l: Vec<f64> = vec![-1.0; n];
            let mut r: Vec<f64> = vec![1.0; n];
            l[n - 1] = 1.0;
            cf.process(&mut [&mut l, &mut r]);
            assert!(
                l[n - 1] <= bound * (1.0 + 1e-12) && l[n - 1] > 0.99 * bound,
                "{mode:?}: {} of {bound}",
                l[n - 1]
            );
        }
    }
}

#[test]
fn non_finite_input_does_not_poison_state() {
    let mut cf = Crossfeed::try_new(&cfg(CrossfeedMode::Bs2bDefault), 48_000.0, 2).unwrap();
    let mut fresh = Crossfeed::try_new(&cfg(CrossfeedMode::Bs2bDefault), 48_000.0, 2).unwrap();
    let sig = |i: usize| (i as f64 * 0.01).sin() * 0.5;
    let mut l: Vec<f64> = (0..512).map(sig).collect();
    let mut r: Vec<f64> = (0..512).map(|i| sig(i + 7)).collect();
    let (mut l0, mut r0) = (l.clone(), r.clone());
    l[10] = f64::NAN;
    r[20] = f64::INFINITY;
    l0[10] = 0.0;
    r0[20] = 0.0;
    cf.process(&mut [&mut l, &mut r]);
    fresh.process(&mut [&mut l0, &mut r0]);
    assert!(l.iter().chain(&r).all(|x| x.is_finite()));
    assert_eq!(l, l0);
    assert_eq!(r, r0);
}

/// Deterministic uniform noise in (0, 1] (xorshift64*).
struct Noise(u64);

impl Noise {
    fn next(&mut self) -> f64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        let r = self.0.wrapping_mul(0x2545_f491_4f6c_dd1d);
        ((r >> 11) as f64 + 1.0) / (1u64 << 53) as f64
    }
}

fn width_cfg(mode: CrossfeedMode, width: f64, width_shape: StereoWidthShape) -> CrossfeedConfig {
    CrossfeedConfig {
        mode,
        width,
        width_shape,
        ..CrossfeedConfig::default()
    }
}

const WIDTHS: [f64; 8] = [0.0, 0.25, 0.5, 0.75, 1.0, 1.25, 1.5, 2.0];
const SHAPES: [StereoWidthShape; 2] = [StereoWidthShape::Flat, StereoWidthShape::AboveBass];
const WIDTH_MODES: [CrossfeedMode; 4] = [
    CrossfeedMode::None,
    CrossfeedMode::Linkwitz,
    CrossfeedMode::Bs2bDefault,
    CrossfeedMode::Bs2bJanMeier,
];

/// Run `l`, `r` through `cf` in odd-sized blocks.
fn run(cf: &mut Crossfeed, l: &mut [f64], r: &mut [f64]) {
    let mut i = 0;
    let mut b = 1;
    while i < l.len() {
        let e = (i + b).min(l.len());
        cf.process(&mut [&mut l[i..e], &mut r[i..e]]);
        i = e;
        b = b % 97 + 13;
    }
}

#[test]
fn mono_is_bit_exact_at_every_width_and_shape() {
    let sig: Vec<f64> = (0..4096)
        .map(|i| 0.9 * (i as f64 * 0.013).sin() + 0.05 * (i as f64 * 1.7).cos())
        .collect();
    for fs in [44_100.0, 192_000.0] {
        for mode in WIDTH_MODES {
            for shape in SHAPES {
                let reference = {
                    let c = width_cfg(mode, 1.0, shape);
                    let mut cf = Crossfeed::try_new(&c, fs, 2).unwrap();
                    let (mut l, mut r) = (sig.clone(), sig.clone());
                    run(&mut cf, &mut l, &mut r);
                    l
                };
                for k in WIDTHS {
                    let c = width_cfg(mode, k, shape);
                    let mut cf = Crossfeed::try_new(&c, fs, 2).unwrap();
                    let (mut l, mut r) = (sig.clone(), sig.clone());
                    run(&mut cf, &mut l, &mut r);
                    let bits = |v: &[f64]| v.iter().map(|x| x.to_bits()).collect::<Vec<_>>();
                    assert_eq!(bits(&l), bits(&r), "{mode:?} {shape:?} k {k}");
                    if mode == CrossfeedMode::None {
                        // No stage at k = 1: the input itself.
                        assert_eq!(bits(&l), bits(&sig), "{shape:?} k {k}");
                    } else {
                        assert_eq!(bits(&l), bits(&reference), "{mode:?} {shape:?} k {k}");
                    }
                    // The model agrees: mono response is the crossfeed's.
                    let fresh = Crossfeed::try_new(&width_cfg(mode, 1.0, shape), fs, 2).unwrap();
                    for f in [20.0, 700.0, 10_000.0] {
                        let dev = (cf.mono_response(f) - fresh.mono_response(f)).norm();
                        assert!(dev < 1e-12, "{mode:?} {shape:?} k {k} {f} Hz");
                    }
                }
            }
        }
    }
}

/// Impulse responses of the stage's direct and cross paths.
fn paths_ir(cfg: &CrossfeedConfig, fs: f64, n: usize) -> (Vec<f64>, Vec<f64>) {
    let mut cf = Crossfeed::try_new(cfg, fs, 2).unwrap();
    cf.reset();
    let mut l = vec![0.0; n];
    let mut r = vec![0.0; n];
    l[0] = 1.0;
    run(&mut cf, &mut l, &mut r);
    (l, r)
}

#[test]
fn width_filter_state_flushes_instead_of_going_subnormal() {
    // An impulse then silence left the above-bass high-pass state
    // stuck in subnormals (slow on x86).
    let c = width_cfg(CrossfeedMode::None, 2.0, StereoWidthShape::AboveBass);
    let mut cf = Crossfeed::try_new(&c, 768_000.0, 2).unwrap();
    let n = 768_000 / 2;
    let mut l = vec![0.0; n];
    let mut r = vec![0.0; n];
    l[0] = 1.0;
    run(&mut cf, &mut l, &mut r);
    for x in l.iter().chain(&r) {
        assert!(*x == 0.0 || x.is_normal(), "{x:e}");
    }
    assert_eq!((l[n - 1], r[n - 1]), (0.0, 0.0));
}

#[test]
fn width_peak_bound_is_reached_and_not_exceeded() {
    let n = 8192;
    for fs in [44_100.0, 96_000.0] {
        for mode in WIDTH_MODES {
            for shape in SHAPES {
                for k in WIDTHS {
                    let c = width_cfg(mode, k, shape);
                    if !c.is_active() {
                        continue;
                    }
                    let tag = format!("{mode:?} {shape:?} k {k} @{fs}");
                    let cf = Crossfeed::try_new(&c, fs, 2).unwrap();
                    let bound = cf.peak_gain_bound();
                    let (hd, hc) = paths_ir(&c, fs, n);
                    let l1: f64 = hd.iter().chain(&hc).map(|x| x.abs()).sum();
                    assert!((l1 - bound).abs() < 2e-9 * bound, "{tag}: {l1} vs {bound}");
                    // The input that reaches the bound at the last
                    // sample: L = sign(h_D′[N−1−n]), R = sign(h_C′[N−1−n]).
                    let sign = |x: f64| if x < 0.0 { -1.0 } else { 1.0 };
                    let mut l: Vec<f64> = (0..n).map(|i| sign(hd[n - 1 - i])).collect();
                    let mut r: Vec<f64> = (0..n).map(|i| sign(hc[n - 1 - i])).collect();
                    let mut run_cf = Crossfeed::try_new(&c, fs, 2).unwrap();
                    run(&mut run_cf, &mut l, &mut r);
                    let peak = l.iter().chain(&r).fold(0.0_f64, |m, x| m.max(x.abs()));
                    assert!(peak <= bound + 1e-12, "{tag}: {peak} > {bound}");
                    assert!(
                        l[n - 1] > bound * (1.0 - 2e-9),
                        "{tag}: {} < {bound}",
                        l[n - 1]
                    );
                    // Random full-scale ±1 never goes over it.
                    let mut noise = Noise(3);
                    let mut l: Vec<f64> = (0..n).map(|_| sign(noise.next() - 0.5)).collect();
                    let mut r: Vec<f64> = (0..n).map(|_| sign(noise.next() - 0.5)).collect();
                    let mut run_cf = Crossfeed::try_new(&c, fs, 2).unwrap();
                    run(&mut run_cf, &mut l, &mut r);
                    let peak = l.iter().chain(&r).fold(0.0_f64, |m, x| m.max(x.abs()));
                    assert!(peak <= bound + 1e-12, "{tag}: noise {peak} > {bound}");
                }
            }
        }
    }
    // Width alone, flat: max(1, k).
    for k in WIDTHS {
        let c = width_cfg(CrossfeedMode::None, k, SHAPES[0]);
        let cf = Crossfeed::try_new(&c, 48_000.0, 2).unwrap();
        assert!(
            (cf.peak_gain_bound() - k.max(1.0)).abs() < 2e-9 * k.max(1.0),
            "k {k}"
        );
    }
}

fn mono_bass_cfg(
    mode: CrossfeedMode,
    width: f64,
    width_shape: StereoWidthShape,
    mono_bass_hz: f64,
) -> CrossfeedConfig {
    CrossfeedConfig {
        mono_bass: true,
        mono_bass_hz,
        ..width_cfg(mode, width, width_shape)
    }
}

/// Analog second-order Butterworth high-pass magnitude, dB.
fn butterworth_db(f: f64, fc: f64) -> f64 {
    -10.0 * (1.0 + (fc / f).powi(4)).log10()
}

#[test]
fn mono_bass_keeps_mono_bit_exact_and_turns_the_stage_on() {
    let sig: Vec<f64> = (0..4096)
        .map(|i| 0.9 * (i as f64 * 0.013).sin() + 0.05 * (i as f64 * 1.7).cos())
        .collect();
    let bits = |v: &[f64]| v.iter().map(|x| x.to_bits()).collect::<Vec<_>>();
    for fs in [44_100.0, 192_000.0] {
        for mode in WIDTH_MODES {
            for shape in SHAPES {
                for k in [0.5, 1.0, 1.5] {
                    let off = width_cfg(mode, k, shape);
                    let on = mono_bass_cfg(mode, k, shape, 100.0);
                    assert!(on.is_active());
                    let mut a = Crossfeed::try_new(&off, fs, 2).unwrap();
                    let mut b = Crossfeed::try_new(&on, fs, 2).unwrap();
                    let (mut la, mut ra) = (sig.clone(), sig.clone());
                    let (mut lb, mut rb) = (sig.clone(), sig.clone());
                    run(&mut a, &mut la, &mut ra);
                    run(&mut b, &mut lb, &mut rb);
                    let tag = format!("{mode:?} {shape:?} k {k} @{fs}");
                    assert_eq!(bits(&lb), bits(&rb), "{tag}");
                    if off.is_active() {
                        assert_eq!(bits(&lb), bits(&la), "{tag}");
                    } else {
                        assert_eq!(bits(&lb), bits(&sig), "{tag}");
                    }
                }
            }
        }
    }
}

#[test]
fn mono_bass_side_attenuation_is_second_order_butterworth() {
    for fs in [44_100.0, 48_000.0, 192_000.0] {
        for fc in [40.0, 100.0, 300.0] {
            let c = mono_bass_cfg(CrossfeedMode::None, 1.0, StereoWidthShape::Flat, fc);
            let mut cf = Crossfeed::try_new(&c, fs, 2).unwrap();
            let freqs = [fc / 2.0, fc, 4.0 * fc];
            let m = measured(&mut cf, &freqs, fs);
            for (&f, (d, c)) in freqs.iter().zip(&m) {
                // Side in, side out: D − C. Mid: D + C.
                let side_db = lin_to_db((d - c).norm());
                let want = butterworth_db(f, fc);
                assert!(
                    (side_db - want).abs() < 0.1,
                    "{fc} Hz corner @{fs}, {f} Hz: {side_db:.3} vs {want:.3} dB"
                );
                assert!((d + c - 1.0).norm() < 1e-9, "mid moved at {f} Hz");
                // The model the readouts use agrees.
                let (md, mc) = (cf.path_response(0, 0, f), cf.path_response(0, 1, f));
                assert!((md - d).norm() < 1e-6 && (mc - c).norm() < 1e-6, "{f} Hz");
            }
        }
    }
}
