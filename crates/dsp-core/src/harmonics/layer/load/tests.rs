use super::*;
use crate::Stage;
use crate::harmonics::{Harmonics, peak_reach, validate_load_layers};
use audivane_protocol::output_stage::{
    ImpedanceCurve, ImpedancePoint, LoadRef, output_stage_preset,
};
use audivane_protocol::{HARMONICS_DEFAULT_SIGNS, HarmonicSign, HarmonicsSag};
use rustfft::FftPlanner;

/// The single-ended triode amp's output stage into the default load.
fn set_triode() -> OutputStage {
    output_stage_preset("set_triode")
        .expect("set_triode preset")
        .to_stage(None)
}

fn preset_layer(id: &str) -> ChebyshevLayer {
    match HarmonicsAnalysisConfig::from_preset(id)
        .expect(id)
        .layers
        .remove(0)
    {
        HarmonicsLayer::Chebyshev(l) => l,
        _ => panic!("{id} is not a Chebyshev layer"),
    }
}

/// The SET amp's power stage: the low-mu triode at -6 dB of drive.
fn power(exponent: f64) -> ChebyshevLayer {
    ChebyshevLayer {
        drive_db: -6.0,
        load_law: Some(HarmonicsLoadLaw::new(exponent)),
        ..preset_layer("se_triode_low_mu")
    }
}

/// Every order at -20 dB: a strong curve.
fn strong(exponent: f64, drive_db: f64) -> ChebyshevLayer {
    ChebyshevLayer {
        levels_db: [Some(-20.0); 8],
        signs: HARMONICS_DEFAULT_SIGNS,
        drive_db,
        load_law: Some(HarmonicsLoadLaw::new(exponent)),
        ..preset_layer("se_triode_low_mu")
    }
}

/// A resistive 4 Ω load on a 32 Ω nominal: the emphasis near its limit
/// everywhere.
fn low_load() -> OutputStage {
    OutputStage {
        feedback: None,
        enabled: true,
        preset: None,
        source_ohm: 2.0,
        nominal_ohm: 32.0,
        low_hz: None,
        high: None,
        load: Some(LoadRef::Curve(ImpedanceCurve {
            name: "4 ohm".into(),
            points: [20.0, 1_000.0, 20_000.0]
                .map(|hz| ImpedancePoint {
                    hz,
                    ohm: 4.0,
                    deg: None,
                })
                .to_vec(),
        })),
    }
}

/// Every order at -40 dB at full drive, the law at +1: clipped tones.
fn clipping() -> ChebyshevLayer {
    ChebyshevLayer {
        levels_db: [Some(-40.0); 8],
        drive_db: 0.0,
        ..strong(1.0, 0.0)
    }
}

fn config(layers: Vec<ChebyshevLayer>, output: Option<OutputStage>) -> HarmonicsAnalysisConfig {
    HarmonicsAnalysisConfig {
        enabled: true,
        layers: layers.into_iter().map(HarmonicsLayer::Chebyshev).collect(),
        dc_block: true,
        system: None,
        output_stage: output,
        drive_follows_volume: None,
        volume_position: None,
    }
}

fn without_law(cfg: &HarmonicsAnalysisConfig) -> HarmonicsAnalysisConfig {
    let mut c = cfg.clone();
    for l in &mut c.layers {
        if let HarmonicsLayer::Chebyshev(l) = l {
            l.load_law = None;
        }
    }
    c
}

/// `x` through `stage` in odd-sized blocks (the layers only with
/// `layers_only`).
fn run(stage: &mut Harmonics, x: &mut [f64], layers_only: bool) {
    let mut i = 0;
    let mut b = 1;
    while i < x.len() {
        let e = (i + b).min(x.len());
        if layers_only {
            stage.process_layers(&mut [&mut x[i..e]]);
        } else {
            stage.process(&mut [&mut x[i..e]]);
        }
        i = e;
        b = b % 1021 + 31;
    }
}

/// Complex amplitudes `[DC, H1, …, H9]` of a coherent cosine at about
/// `freq` and peak `amp` through the whole stage, after 1 s of settling.
fn simulate(
    cfg: &HarmonicsAnalysisConfig,
    rate: f64,
    freq: f64,
    amp: f64,
) -> (f64, [Complex64; 10]) {
    let mut stage = Harmonics::try_analysis(cfg, rate, 1).unwrap();
    let settle = rate as usize;
    // A whole number of periods of the exact tone where it has one.
    let period = rate / freq;
    let (n, bin) = if (period - period.round()).abs() < 1e-9 {
        let p = period.round() as usize;
        let m = (65_536 / p).max(1);
        (p * m, m)
    } else {
        let n = 1 << 16;
        (n, ((freq * n as f64) / rate).round().max(1.0) as usize)
    };
    let f = bin as f64 * rate / n as f64;
    let mut buf: Vec<f64> = (0..settle + n)
        .map(|i| amp * (2.0 * PI * f * (i as f64 - settle as f64) / rate).cos())
        .collect();
    run(&mut stage, &mut buf, false);
    let mut spec: Vec<Complex64> = buf[settle..]
        .iter()
        .map(|&s| Complex64::new(s, 0.0))
        .collect();
    FftPlanner::new().plan_fft_forward(n).process(&mut spec);
    let h = std::array::from_fn(|k| spec[(bin * k) % n] * (2.0 / n as f64));
    (f, h)
}

fn db(v: f64) -> f64 {
    20.0 * v.log10()
}

/// A small-signal sine keeps its level and phase within 0.01 dB and 0.1°
/// (the direct path is the layer's, whatever the emphasis), at every
/// frequency, through the whole stage.
#[test]
fn the_linear_response_is_unchanged() {
    for rate in [48_000.0, 192_000.0] {
        let cfg = config(vec![power(0.5)], Some(set_triode()));
        let plain = without_law(&cfg);
        for f in [25.0, 55.0, 120.0, 400.0, 1_000.0, 4_000.0, 15_000.0] {
            let amp = 1e-4;
            let (_, a) = simulate(&cfg, rate, f, amp);
            let (_, b) = simulate(&plain, rate, f, amp);
            let r = a[1] / b[1];
            assert!(
                db(r.norm()).abs() < 0.01,
                "{rate} {f} Hz: {} dB",
                db(r.norm())
            );
            assert!(
                r.arg().to_degrees().abs() < 0.1,
                "{rate} {f} Hz: {}°",
                r.arg().to_degrees()
            );
        }
    }
}

/// Worst-case inputs within full scale never pass the certified bound, with
/// sag, with a static layer beside.
#[test]
fn the_bound_holds_for_worst_case_inputs() {
    let sag = Some(HarmonicsSag::new(3.0, 1.0, 30.0));
    let cases = [
        config(vec![power(0.5)], Some(set_triode())),
        config(vec![strong(1.0, 0.0)], Some(set_triode())),
        config(vec![strong(-1.0, -12.0)], Some(set_triode())),
        config(
            vec![ChebyshevLayer {
                sag,
                ..strong(0.6, -6.0)
            }],
            Some(set_triode()),
        ),
        config(
            vec![preset_layer("se_triode_high_mu"), strong(0.6, -6.0)],
            Some(set_triode()),
        ),
        config(
            vec![
                preset_layer("se_triode_high_mu"),
                ChebyshevLayer {
                    sag,
                    ..strong(0.6, -6.0)
                },
            ],
            Some(set_triode()),
        ),
    ];
    let rate = 48_000.0;
    let len = rate as usize;
    let mut inputs: Vec<Vec<f64>> = Vec::new();
    for f in [
        20.0, 40.0, 55.0, 90.0, 150.0, 400.0, 1_000.0, 3_000.0, 10_000.0,
    ] {
        let p = rate / f;
        inputs.push(
            (0..len)
                .map(|i| {
                    if (i as f64 / p).fract() < 0.5 {
                        1.0
                    } else {
                        -1.0
                    }
                })
                .collect(),
        );
        inputs.push((0..len).map(|i| (2.0 * PI * i as f64 / p).sin()).collect());
    }
    let mut seed = 11u64;
    inputs.push(
        (0..len)
            .map(|_| {
                seed = seed
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                if seed >> 63 == 1 { 1.0 } else { -1.0 }
            })
            .collect(),
    );
    for (i, cfg) in cases.iter().enumerate() {
        let stage = Harmonics::try_analysis(cfg, rate, 1).unwrap();
        let bound = peak_reach(&stage.peak_bounds(), 1.0);
        let mut worst = 0.0f64;
        for x in &inputs {
            let mut s = stage.clone();
            let mut y = x.clone();
            run(&mut s, &mut y, true);
            worst = y.iter().fold(worst, |m, v| m.max(v.abs()));
        }
        assert!(worst <= bound, "peak {worst} over the bound {bound}");
        // The power preset's layer is bounded within 2.5 dB of its worst
        // sine/square/noise input (the triangle inequality plus the smooth
        // overdrive scale for the emphasis's L1 peak, which those smooth
        // test signals do not reach); the strong curves' bounds are over
        // `|v| <= U` (up to 8 dB over what these inputs reach).
        if i == 0 {
            assert!(
                db(bound / worst) < 2.5,
                "bound {bound} far from the peak {worst}"
            );
        }
    }
}

/// Stable at every rate: built, its emphasis fitted, and a burst decays to
/// exact silence.
#[test]
fn stable_at_native_and_high_dac_rates() {
    assert_stable_at_rates([44_100, 48_000, 705_600, 768_000]);
}

fn assert_stable_at_rates(rates: impl IntoIterator<Item = u32>) {
    let cfg = config(vec![power(0.5)], Some(set_triode()));
    for rate in rates {
        let rate = f64::from(rate);
        if rate > 800_000.0 {
            continue;
        }
        let mut s = Harmonics::try_analysis(&cfg, rate, 1).unwrap();
        let mut x: Vec<f64> = (0..(rate * 0.05) as usize)
            .map(|i| (2.0 * PI * 60.0 * i as f64 / rate).sin())
            .chain(std::iter::repeat_n(0.0, (rate * 2.0) as usize))
            .collect();
        let bound = db_to_lin(s.peak_gain_db());
        run(&mut s, &mut x, true);
        assert!(
            x.iter().all(|v| v.is_finite() && v.abs() <= bound + 1e-12),
            "{rate}"
        );
        assert!(
            x[..(rate * 0.1) as usize].iter().any(|v| v.abs() > 0.1),
            "{rate}: the burst plays"
        );
        let tail = &x[x.len() - 4096..];
        assert!(
            tail.iter().all(|&v| v.abs() < 1e-20),
            "{rate}: {:?}",
            &tail[..4]
        );
    }
}

/// A curve whose fundamental changes sign between the layer's drive and the
/// raised drive (high odd orders of alternating sign): validated and built,
/// its distortion the layer's own.
#[test]
fn a_fundamental_that_crosses_zero_builds() {
    use HarmonicSign::{Negative as N, Positive as P};
    let layer = ChebyshevLayer {
        levels_db: [
            None,
            Some(-20.0),
            None,
            Some(-20.0),
            None,
            Some(-20.0),
            None,
            Some(-20.0),
        ],
        signs: [P, P, P, N, P, P, P, N],
        drive_db: -12.0,
        load_law: Some(HarmonicsLoadLaw::new(1.0)),
        ..preset_layer("se_triode_low_mu")
    };
    let cfg = config(vec![layer.clone()], Some(low_load()));
    validate_load_layers("h", &cfg).unwrap();
    let rate = 48_000.0;
    let core = LoadCore::build(&layer, 0, &low_load(), rate, true).unwrap();
    // The fundamental of the curve read at the two drives has opposite signs.
    let mut full = layer.clone();
    full.drive_db = 0.0;
    full.load_law = None;
    let a0 = layer_amplitudes(&full).unwrap();
    let d = db_to_lin(-12.0);
    let c1 = |level: f64| harmonic_amplitudes(a0, level)[1];
    assert!(c1(d) * c1(d * core.u) < 0.0, "{} {}", c1(d), c1(d * core.u));
    // Its quiet distortion is the layer's own where the load is nominal
    // (emphasis 1): `δ_d(v) = κ δ_core(v / U)`.
    let own = layer_amplitudes(&layer).unwrap();
    let curve = |a: &[f64], v: f64| -> f64 {
        (2..LEN)
            .map(|k| {
                let t = (k as f64 * v.acos()).cos();
                a[k - 2] * (t - T_SLOPE_0[k] * v - T_AT_0[k])
            })
            .sum()
    };
    let raised: Vec<f64> = core.terms.iter().fold(vec![0.0; 8], |mut a, t| {
        a[t.k - 2] = t.weight;
        a
    });
    for v in [-0.9, -0.3, 0.05, 0.4, 0.8] {
        let want = curve(&own, v);
        let got = curve(&raised, v / core.u);
        assert!((want - got).abs() < 1e-12, "{v}: {want} vs {got}");
    }
    let mut s = Harmonics::try_analysis(&cfg, rate, 1).unwrap();
    let mut x: Vec<f64> = (0..48_000)
        .map(|i| 0.9 * (2.0 * PI * 200.0 * i as f64 / rate).sin())
        .collect();
    run(&mut s, &mut x, false);
    assert!(x.iter().all(|v| v.is_finite()));
}

/// H3 alone at -20 dB, full drive, the law at +1 into the low load: a
/// full-scale tone clips hard.
fn clipped_h3() -> ChebyshevLayer {
    let mut levels = [None; 8];
    levels[1] = Some(-20.0);
    ChebyshevLayer {
        levels_db: levels,
        ..clipping()
    }
}

/// A clipped 8 kHz tone at 48 kHz: its products fold onto the fundamental
/// and H2. The readout holds each sampled bin once, and an ordinary H5
/// layer's alias at 8 kHz counts in the fundamental, as playback samples
/// it.
#[test]
fn folded_bins_are_counted_once() {
    use crate::harmonics::{ReadoutSweeps, readout_sweeps};
    let rate = 48_000.0;
    let mut h5 = preset_layer("se_triode_high_mu");
    h5.levels_db = [None; 8];
    h5.levels_db[3] = Some(-20.0);
    h5.load_law = None;
    for layers in [vec![clipped_h3()], vec![clipped_h3(), h5]] {
        let cfg = config(layers, Some(low_load()));
        let sweeps = ReadoutSweeps {
            level_sweep_hz: Some(8_000.0),
            ..ReadoutSweeps::default()
        };
        let r = readout_sweeps(&cfg, rate, sweeps).unwrap();
        let p = r
            .sweep
            .iter()
            .find(|p| p.input_dbfs == 0.0)
            .expect("0 dBFS at 8 kHz in the sweep");
        let mut seen: Vec<f64> = Vec::new();
        for a in &p.aliased {
            assert!(
                !seen.contains(&a.freq_hz) && a.freq_hz != 8_000.0 && a.freq_hz != 16_000.0,
                "{:?}",
                p.aliased
            );
            seen.push(a.freq_hz);
        }
        let (_, h) = simulate(&cfg, rate, 8_000.0, 1.0);
        let gain = db(h[1].norm());
        assert!(
            (gain - p.gain_db).abs() < 0.05,
            "gain: sim {gain} vs readout {}",
            p.gain_db
        );
        // H3 lands on Nyquist (a real bin); H2 (16 kHz) carries H4's alias
        // when there is one.
        let h2 = db(h[2].norm() / h[1].norm()).max(-200.0);
        assert!(
            (h2 - p.harmonics_db[0]).abs() < 0.05 || (h2 < -110.0 && p.harmonics_db[0] < -110.0),
            "H2: sim {h2} vs readout {}",
            p.harmonics_db[0]
        );
    }
}
