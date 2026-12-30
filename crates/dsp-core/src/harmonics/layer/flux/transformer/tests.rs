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
fn the_low_pass_pole_is_matched() {
    for rate in [44_100.0, 768_000.0] {
        assert!(pole_matches(15.0, rate));
    }
}
