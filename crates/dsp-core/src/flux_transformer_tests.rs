use super::*;
use audivane_protocol::output_stage::OutputStage;
use audivane_protocol::{CoreMaterial, TransformerCore};

const SE: TransformerCore = TransformerCore {
    material: CoreMaterial::GrainOrientedSteel,
    magnetization: TransformerMagnetization::Material,
    gap: 10.0,
    dc_bias: 0.45,
    hysteresis: 1.0,
};
const PP: TransformerCore = TransformerCore {
    material: CoreMaterial::GrainOrientedSteel,
    magnetization: TransformerMagnetization::Material,
    gap: 0.0,
    dc_bias: 0.0,
    hysteresis: 1.0,
};

const SMOOTH_PP: TransformerCore = TransformerCore {
    magnetization: TransformerMagnetization::Smooth,
    dc_bias: -0.107,
    hysteresis: 0.0,
    ..PP
};

fn core(t: TransformerCore, corner: f64, cal: f64, target: f64, rate: f64) -> XfCore {
    XfCore::try_new(&t, corner, cal, target, 1.0, false, rate, None).unwrap()
}

/// `[DC, H1..H5]` complex amplitudes (cosine phase) of `x + path` for
/// `amp cos(2π f n / rate)`, from the audio path, after `settle_s`.
fn measure(x: &XfCore, rate: f64, f: f64, amp: f64, settle_s: f64) -> ([Complex64; 6], f64) {
    let cycles = (f * 0.5).round().max(10.0) as usize;
    let n = ((cycles as f64) * rate / f).round() as usize;
    let f = cycles as f64 * rate / n as f64;
    let settle = ((rate * settle_s / n as f64).ceil() as usize) * n;
    let mut st = XfState::default();
    let mut tail = vec![0.0; n];
    let mut peak = 0.0_f64;
    for i in 0..settle + n {
        let xi = amp * (TAU * f * i as f64 / rate).cos();
        let p = x.tick(&mut st, xi);
        if i >= settle {
            tail[i - settle] = xi + p;
            peak = peak.max(p.abs());
        }
    }
    let mut out = [Complex64::new(0.0, 0.0); 6];
    for (k, o) in out.iter_mut().enumerate() {
        let mut acc = Complex64::new(0.0, 0.0);
        for (i, &v) in tail.iter().enumerate() {
            acc += v * Complex64::from_polar(1.0, -TAU * (k * cycles * i) as f64 / n as f64);
        }
        *o = acc
            * if k == 0 {
                1.0 / n as f64
            } else {
                2.0 / n as f64
            };
    }
    (out, peak)
}

fn dbc(h: &[Complex64], k: usize) -> f64 {
    lin_to_db(h[k].norm() / h[1].norm())
}

#[test]
fn calibration_meets_its_target_on_the_audio_path() {
    for rate in [48_000.0, 192_000.0] {
        for (t, corner, cal, target) in [
            (SE, 15.0, 34.5, -40.0),
            (PP, 10.0, 22.0, -32.0),
            (SE, 20.0, 20.0, -20.0),
            (PP, 14.0, 20.0, -10.0),
        ] {
            let x = core(t, corner, cal, target, rate);
            let (h, _) = measure(&x, rate, cal, 1.0, 1.5);
            let got = dbc(&h, 3);
            assert!(
                (got - target).abs() < 0.15,
                "{t:?} {corner} Hz at {rate}: H3 {got:.3} dBc for {target}"
            );
        }
    }

    // The readout matches the audio path.
    {
        let rate = 96_000.0;
        for (t, corner) in [(SE, 15.0), (PP, 10.0)] {
            let x = core(t, corner, 30.0, -30.0, rate);
            for (f, amp) in [(20.0, 1.0), (40.0, 0.5), (100.0, 1.0), (1000.0, 1.0)] {
                let (h, _) = measure(&x, rate, f, amp, 1.5);
                let tone = x.tone_harmonics(f, rate, amp);
                let h1 = tone[1] + amp;
                for k in 2..=5 {
                    let want = h[k].norm() / h[1].norm();
                    let got = tone[k].norm() / h1.norm();
                    if lin_to_db(want) < -140.0 {
                        continue;
                    }
                    assert!(
                        (lin_to_db(got) - lin_to_db(want)).abs() < 0.3,
                        "{t:?} {f} Hz H{k}: readout {:.2} vs audio {:.2} dBc",
                        lin_to_db(got),
                        lin_to_db(want)
                    );
                }
            }
        }
    }
}

/// The circuit itself (module docs, "Loop"; protocol `flux_link`):
/// `db/dt = ω_sat (x − m(b) / r)` by RK4, its winding voltage
/// `w = x − m(b) / r` (the primary voltage over the nominal divider): the
/// layer on its own (the winding form) must be that voltage.
fn ode(x: &XfCore, f: f64, amp: f64) -> [Complex64; 4] {
    let wl = TAU * x.corner_hz;
    let wsat = wl * x.r;
    let steps = 8192usize;
    let dt = 1.0 / (f * steps as f64);
    let deriv =
        |b: f64, t: f64| wsat * (amp * (TAU * f * t).cos() - x.curve.anhysteretic(b).0 / x.r);
    // Start on the linear solution, settle until it repeats.
    let lin = Complex64::new(wsat, 0.0) / Complex64::new(wl, TAU * f) * amp;
    let mut b = lin.re;
    let mut t = 0.0;
    for _ in 0..(40.0 * f / x.corner_hz).max(30.0) as usize * steps {
        let k1 = deriv(b, t);
        let k2 = deriv(b + 0.5 * dt * k1, t + 0.5 * dt);
        let k3 = deriv(b + 0.5 * dt * k2, t + 0.5 * dt);
        let k4 = deriv(b + dt * k3, t + dt);
        b += dt / 6.0 * (k1 + 2.0 * k2 + 2.0 * k3 + k4);
        t += dt;
    }
    let t0 = t;
    let mut out = [Complex64::new(0.0, 0.0); 4];
    for i in 0..steps {
        let w = amp * (TAU * f * t).cos() - x.curve.anhysteretic(b).0 / x.r;
        let th = TAU * f * (t - t0);
        for (k, o) in out.iter_mut().enumerate() {
            *o += w * Complex64::from_polar(2.0 / steps as f64, -(k as f64) * th);
        }
        let k1 = deriv(b, t);
        let k2 = deriv(b + 0.5 * dt * k1, t + 0.5 * dt);
        let k3 = deriv(b + 0.5 * dt * k2, t + 0.5 * dt);
        let k4 = deriv(b + dt * k3, t + dt);
        b += dt / 6.0 * (k1 + 2.0 * k2 + 2.0 * k3 + k4);
        t += dt;
        let _ = i;
    }
    out
}

fn without_hysteresis(mut x: XfCore) -> XfCore {
    x.curve.h0 -= x.curve.virgin(x.curve.bias).0;
    x.curve.eta = 0.0;
    x.residual = x.bound();
    x
}

fn rel_phase(h: &[Complex64], k: usize) -> f64 {
    let d = (h[k].arg() - k as f64 * h[1].arg()).to_degrees();
    (d + 540.0).rem_euclid(360.0) - 180.0
}

#[test]
fn the_loop_is_the_circuit() {
    let rate = 192_000.0;
    // A single-ended core (gapped, biased: H2 and H3), a push-pull one, and
    // one driven into hard saturation.
    let cases = [
        (
            "SE 15 Hz",
            without_hysteresis(core(SE, 15.0, 34.5, -40.0, rate)),
            1.0,
        ),
        (
            "PP 10 Hz",
            without_hysteresis(core(PP, 10.0, 22.0, -36.0, rate)),
            1.0,
        ),
        (
            "PP hard",
            without_hysteresis(core(PP, 10.0, 22.0, -36.0, rate)).scaled(4.0),
            1.0,
        ),
        (
            "PP series edge",
            without_hysteresis(core(PP, 10.0, 22.0, -36.0, rate)),
            1.125,
        ),
    ];
    for (name, mut x, amp) in cases {
        if amp > 1.0 {
            assert_eq!(x.enable_series_input(false), Some(1.0));
        }
        for f in [20.0, 40.0, 100.0] {
            // The audio path at the rate (its tone exact to < 0.002 Hz).
            let (tone, _) = measure(&x, rate, f, amp, 2.0);
            let layer = [Complex64::new(0.0, 0.0), tone[1], tone[2], tone[3]];
            let o = ode(&x, f, amp);
            for k in [2, 3] {
                let (a, b) = (dbc(&layer, k), dbc(&o, k));
                if b < -130.0 {
                    continue;
                }
                let (pa, pb) = (rel_phase(&layer, k), rel_phase(&o, k));
                let dp = ((pa - pb + 540.0).rem_euclid(360.0) - 180.0).abs();
                println!(
                    "{name} {f:>4} Hz H{k}: layer {a:7.2} dBc {pa:7.1} deg, circuit {b:7.2} dBc {pb:7.1} deg"
                );
                assert!(
                    (a - b).abs() < 0.1,
                    "{name} {f} Hz H{k}: {a:.3} vs {b:.3} dBc"
                );
                assert!(dp < 1.0, "{name} {f} Hz H{k}: {pa:.2} vs {pb:.2} deg");
            }
        }
    }
}

#[test]
fn core_harmonics_land_in_quadrature_and_fall_with_the_knee_order() {
    // Gapped, unbiased. A knee of order k puts |t|^k first in the curve's
    // series: nickel's (k = 2) cubic term falls 18 dB per octave above the
    // corner, steel's (k = 1) |t|t term 12 dB per octave.
    for (material, slope) in [
        (CoreMaterial::Nickel50, 18.0),
        (CoreMaterial::GrainOrientedSteel, 12.0),
    ] {
        let t = TransformerCore {
            material,
            dc_bias: 0.0,
            ..SE
        };
        let x = without_hysteresis(core(t, 10.0, 40.0, -60.0, 192_000.0));
        let h = |f: f64| {
            let tone = x.tone_harmonics(f, 192_000.0, 0.1);
            let v = [Complex64::new(0.0, 0.0), tone[1] + 0.1, tone[2], tone[3]];
            (dbc(&v, 3), rel_phase(&v, 3))
        };
        let (a, pa) = h(80.0);
        let (b, _) = h(160.0);
        // H3 relative to cos 3ωt: in quadrature above the corner (+90° while
        // the permeability still rises with flux, −90° once the knee leads;
        // the tube's compressive H3 is 180°, so the two add in power).
        assert!(
            (pa.abs() - 90.0).abs() < 12.0,
            "{material:?}: phase {pa:.1}"
        );
        assert!(
            (a - b - slope).abs() < 1.5,
            "{material:?}: {a:.2} -> {b:.2} dBc per octave"
        );
    }
}

#[test]
fn smooth_core_has_passive_air_extension_and_signed_imbalance() {
    let c = Curve::new(&SMOOTH_PP);
    let (h, d) = c.rev(c.air_from);
    assert!((d / c.air - 1.0).abs() < 1e-10);
    let over = c.rev(c.air_from + 0.01);
    assert!((over.0 - h - 0.01 * c.air).abs() < 1e-10);
    assert_eq!(over.1, c.air);

    let rate = 48_000.0;
    let h2 = |bias: f64| {
        let t = TransformerCore {
            dc_bias: bias,
            ..SMOOTH_PP
        };
        let x = core(t, 4.8, 20.0, -50.0, rate);
        measure(&x, rate, 20.0, 0.25, 0.5).0[2]
    };
    let negative = h2(SMOOTH_PP.dc_bias);
    let positive = h2(-SMOOTH_PP.dc_bias);
    assert!(h2(0.0).norm() < 1e-10);
    assert!(negative.norm() > 1e-5);
    assert!((positive / negative + 1.0).norm() < 0.15);
}

#[test]
fn an_ungapped_core_follows_rayleigh_at_low_flux() {
    // Nickel: its knee's first term is cubic (2 dB per dB), so the
    // hysteresis's 1 dB per dB stands out below it.
    let pp = core(
        TransformerCore {
            material: CoreMaterial::Nickel50,
            ..PP
        },
        10.0,
        22.0,
        -36.0,
        192_000.0,
    );
    let h3 = |x: &XfCore, db: f64| {
        let a = db_to_lin(db);
        let mut t = x.tone_harmonics(40.0, 192_000.0, a);
        t[1] += a;
        dbc(&t, 3)
    };
    let slope = |x: &XfCore, lo: f64| (h3(x, lo + 10.0) - h3(x, lo)) / 10.0;
    let s = slope(&pp, -50.0);
    assert!((0.7..=1.3).contains(&s), "ungapped: {s:.2} dB per dB");
    // Higher up the cubic term takes over: 2 dB per dB.
    let s = slope(&without_hysteresis(pp.clone()), -50.0);
    assert!(
        (1.7..=2.3).contains(&s),
        "without hysteresis: {s:.2} dB per dB"
    );
}

fn db_to_lin(db: f64) -> f64 {
    10f64.powf(db / 20.0)
}

#[test]
fn a_biased_core_makes_h2_and_a_balanced_one_none() {
    let se = core(SE, 15.0, 34.5, -40.0, 192_000.0);
    let pp = core(PP, 10.0, 22.0, -36.0, 192_000.0);
    let s = se.tone_harmonics(30.0, 192_000.0, 1.0);
    let p = pp.tone_harmonics(30.0, 192_000.0, 1.0);
    let h =
        |t: &crate::harmonics::ToneSpectrum, k: usize| lin_to_db(t[k].norm() / (t[1] + 1.0).norm());
    assert!(h(&s, 2) > -60.0, "SE H2 {:.1}", h(&s, 2));
    assert!(h(&p, 2) < -200.0, "PP H2 {:.1}", h(&p, 2));
}

/// A single-ended triode stage turning at `corner` Hz into the default
/// two-way speaker.
fn speaker_stage(corner: f64) -> OutputStage {
    let mut s = audivane_protocol::output_stage::output_stage_preset("set_triode")
        .unwrap()
        .stage
        .clone();
    s.enabled = true;
    s.low_hz = Some(corner);
    s
}

/// Inputs that push the flux to its limits.
fn worst_inputs(rate: f64) -> Vec<Vec<f64>> {
    let mut v = Vec::new();
    for f_sq in [1.0, 3.0, 10.0, 30.0] {
        let period = (rate / f_sq).round() as usize;
        v.push(
            (0..(rate * 2.5) as usize)
                .map(|i| if (i % period) < period / 2 { 1.0 } else { -1.0 })
                .collect(),
        );
    }
    for f in [5.0, 20.0, 50.0, 1000.0] {
        v.push(
            (0..(rate * 1.5) as usize)
                .map(|i| (TAU * f * i as f64 / rate).sin())
                .collect(),
        );
    }
    // Held at full scale, then flipped and alternated at Nyquist.
    let mut s = vec![1.0; (rate * 2.0) as usize];
    s.extend(std::iter::repeat_n(-1.0, (rate * 0.3) as usize));
    s.extend((0..4096).map(|i| if i % 2 == 0 { 1.0 } else { -1.0 }));
    v.push(s);
    v
}

#[test]
fn the_path_stays_within_its_bound() {
    let rate = 48_000.0;
    for (t, corner, cal, target, scale) in [
        (SE, 15.0, 34.5, -40.0, 1.0),
        (SE, 15.0, 34.5, -40.0, 20.0),
        (PP, 10.0, 22.0, -36.0, 1.0),
        (PP, 6.0, 20.0, -20.0, 30.0),
        (SMOOTH_PP, 4.8, 20.0, -45.0, 20.0),
        (
            TransformerCore {
                material: CoreMaterial::NonOrientedSteel,
                magnetization: TransformerMagnetization::Material,
                gap: 0.0,
                dc_bias: 0.3,
                hysteresis: 1.0,
            },
            25.0,
            50.0,
            -25.0,
            5.0,
        ),
    ] {
        // On its own (its winding), and linked into a speaker.
        let speaker = speaker_stage(corner);
        for stage in [None, Some(&speaker)] {
            let x = XfCore::try_new(&t, corner, cal, target, 1.0, false, rate, stage)
                .unwrap()
                .scaled(scale);
            let r = x.residual();
            assert!(r.is_finite() && r < 4.0, "{t:?}: residual {r}");
            for input in worst_inputs(rate) {
                let mut st = XfState::default();
                let mut peak = 0.0_f64;
                for &xi in &input {
                    let p = x.tick(&mut st, xi);
                    assert!(p.is_finite());
                    peak = peak.max(p.abs());
                }
                assert!(
                    peak <= r,
                    "{t:?} x{scale} linked {}: peak {peak} > bound {r}",
                    stage.is_some()
                );
            }
        }
    }
}

#[test]
fn hard_saturation_is_reached_and_stays_finite() {
    // A small core on a deep tone at rated level and 24 dB over it: the
    // flux runs into the air line and the current spikes (THD past 25 %).
    let x = core(PP, 10.0, 22.0, -36.0, 96_000.0);
    for scale in [1.0, 16.0] {
        let y = x.scaled(scale);
        let (h, _) = measure(&y, 96_000.0, 15.0, 1.0, 1.5);
        let h3 = dbc(&h, 3);
        let thd = (2..6).map(|k| h[k].norm_sqr()).sum::<f64>().sqrt() / h[1].norm();
        assert!(h3.is_finite() && thd.is_finite());
        if scale > 1.0 {
            assert!(
                h3 > -14.0 && thd > 0.25,
                "hard: H3 {h3:.1} dBc, THD {thd:.3}"
            );
        }
    }
}

#[test]
fn non_finite_input_and_silence_leave_clean_state() {
    let x = core(SE, 15.0, 34.5, -40.0, 48_000.0);
    let mut a = XfState::default();
    let mut b = XfState::default();
    for i in 0..4096 {
        let v = (i as f64 * 0.01).sin() * 0.8;
        let (va, vb) = match i {
            7 => (f64::NAN, 0.0),
            9 => (f64::INFINITY, 0.0),
            11 => (f64::NEG_INFINITY, 0.0),
            _ => (v, v),
        };
        assert_eq!(x.tick(&mut a, va).to_bits(), x.tick(&mut b, vb).to_bits());
    }
    for _ in 0..(48_000 * 20 / 512) {
        for _ in 0..512 {
            let p = x.tick(&mut a, 0.0);
            assert!(!p.is_subnormal());
        }
        x.end_block(&mut a);
        assert!(!a.b.is_subnormal());
    }
}

#[test]
fn the_hysteresis_stays_within_its_width() {
    // Random reversals at every scale, biased and not: `q = p + ρ_R t`
    // never leaves `±η b_h²`, and closing a minor loop returns `p` exactly.
    for bias in [0.0, 0.45] {
        let c = Curve::new(&TransformerCore {
            dc_bias: bias,
            ..PP
        });
        let rho = 2.0 * c.eta * c.hyst_to;
        let w = c.eta * c.hyst_to * c.hyst_to;
        let mut h = Hyst::at_rest(&c);
        let mut seed = 12345u64;
        let mut t = bias;
        for _ in 0..200_000 {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let r = (seed >> 11) as f64 / (1u64 << 53) as f64;
            let step = (r - 0.5)
                * 0.02
                * if (seed >> 7).is_multiple_of(7) {
                    30.0
                } else {
                    1.0
                };
            let next = (t + step).clamp(-1.5, 1.5);
            let s = if next > t { 1.0 } else { -1.0 };
            h.commit(&c, s, next);
            t = next;
            let q = h.p + rho * t;
            assert!(q.abs() <= w * (1.0 + 1e-9), "q {q} beyond {w}");
        }
        // A minor loop closes.
        let (a, b) = (t, t + 0.05);
        h.commit(&c, 1.0, b);
        let at_b = h.p;
        h.commit(&c, -1.0, a);
        h.commit(&c, 1.0, b);
        assert!((h.p - at_b).abs() < 1e-15, "{} vs {at_b}", h.p);
    }
}

#[test]
fn the_low_pass_pole_is_matched() {
    for rate in [44_100.0, 768_000.0] {
        assert!(pole_matches(15.0, rate));
    }
}

/// A stage with an `rs` ohm source on an 8 ohm tap turning at `corner` Hz
/// into a resistor of `load` ohm (no leakage).
fn resistor_stage(rs: f64, corner: f64, load: f64) -> OutputStage {
    use audivane_protocol::output_stage::{ImpedanceCurve, ImpedancePoint, LoadRef};
    let mut s = speaker_stage(corner);
    s.source_ohm = rs;
    s.high = None;
    s.load = Some(LoadRef::Curve(ImpedanceCurve {
        name: "resistor".into(),
        points: [10.0, 1_000.0, 100_000.0]
            .map(|hz| ImpedancePoint {
                hz,
                ohm: load,
                deg: Some(0.0),
            })
            .to_vec(),
    }));
    s
}

#[test]
fn a_linked_core_into_a_light_load_is_the_loaded_circuit() {
    // 8 ohm source on an 8 ohm tap, 10 Hz corner: into 32 ohm the primary
    // sees 6.4 ohm, not 4, so its flux pole sits 1.6 times higher, and the
    // magnetising current's drop goes through that loaded network too. The
    // reference integrates the circuit itself (the nominal loop with the
    // loaded pole), the layer runs its fitted flux path on its whole output.
    let rate = 48_000.0;
    let t = TransformerCore {
        hysteresis: 0.0,
        ..SE
    };
    for load in [8.0, 32.0] {
        let stage = resistor_stage(8.0, 10.0, load);
        let x = XfCore::try_new(&t, 10.0, 100.0, -40.0, 1.0, true, rate, Some(&stage)).unwrap();
        let par = |a: f64, b: f64| a * b / (a + b);
        let rho = par(8.0, load) / par(8.0, 8.0);
        let ca = pole_c(10.0 * rho, rate);
        for f in [20.0, 40.0] {
            let (h, _) = measure(&x, rate, f, 1.0, 3.0);
            // The circuit, on the same window.
            let cycles = (f * 0.5).round().max(10.0) as usize;
            let n = ((cycles as f64) * rate / f).round() as usize;
            let fw = cycles as f64 * rate / n as f64;
            let settle = ((rate * 3.0 / n as f64).ceil() as usize) * n;
            let mut b = 0.0_f64;
            let mut tail = vec![0.0; n];
            for i in 0..settle + n {
                let xi = (TAU * fw * i as f64 / rate).cos();
                // b = (1 − c) b_prev + c r (x − (m(b) − b) / r), by Newton.
                let prev = b;
                for _ in 0..60 {
                    let (m, d) = x.curve.anhysteretic(b);
                    let f0 = (1.0 - ca) * b + ca * m - ((1.0 - ca) * prev + ca * x.r * xi);
                    b -= f0 / (1.0 - ca + ca * d);
                    if f0.abs() < 1e-15 {
                        break;
                    }
                }
                if i >= settle {
                    tail[i - settle] = xi - (x.curve.anhysteretic(b).0 - b) / x.r;
                }
            }
            let bin = |k: usize| {
                tail.iter()
                    .enumerate()
                    .fold(Complex64::new(0.0, 0.0), |a, (i, &v)| {
                        a + v * Complex64::from_polar(
                            1.0,
                            -TAU * (k * cycles * i) as f64 / n as f64,
                        )
                    })
            };
            let c = [bin(0), bin(1), bin(2), bin(3)];
            for k in [2, 3] {
                let (a, b) = (dbc(&h, k), dbc(&c, k));
                println!("{load} ohm {f} Hz H{k}: layer {a:.2} circuit {b:.2} dBc");
                assert!(
                    (a - b).abs() < 0.5,
                    "{load} ohm {f} Hz H{k}: {a:.2} vs {b:.2} dBc"
                );
            }
        }
    }
}
