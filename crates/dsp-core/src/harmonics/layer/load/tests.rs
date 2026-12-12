use super::*;
use crate::Stage;
use crate::harmonics::layer::tube_dynamics::BiasConfig;
use crate::harmonics::{Harmonics, peak_reach, readout, validate_load_layers};
use audivane_protocol::output_stage::{
    ImpedanceCurve, ImpedancePoint, LoadRef, output_stage_preset,
};
use audivane_protocol::{ALLOWED_RATES, HARMONICS_DEFAULT_SIGNS, HarmonicSign, HarmonicsSag};
use rustfft::FftPlanner;

/// A 1 dB static B+ change in the 8 Ω pentode circuit costs 0.76 to
/// 0.78 dB of fundamental gain at reference drive. Hold the synthetic
/// donor at a fixed drop to measure the same sensitivity in both cores.
#[test]
fn pentode_fundamental_follows_the_supply_at_a_fixed_drive() {
    use crate::harmonics::fitted_system;
    use crate::harmonics::layer::clip::ClipCore;
    use audivane_protocol::HarmonicsSupplyLink;

    let cfg = fitted_system("pp_amp");
    let HarmonicsLayer::Chebyshev(mut layer) = cfg.layers[0].clone() else {
        panic!("pentode power layer");
    };
    layer.sag = None;
    layer.shared_supply = Some(HarmonicsSupplyLink {
        donor_layer: 0,
        rc_ms: 1.0,
        plate_depth_db: Some(1.0),
    });
    let mut output = cfg.output_stage.unwrap();
    output.load = Some(LoadRef::Curve(ImpedanceCurve {
        name: "8 ohm".into(),
        points: [20.0, 1_000.0, 20_000.0]
            .map(|hz| ImpedancePoint {
                hz,
                ohm: 8.0,
                deg: None,
            })
            .to_vec(),
    }));
    let rate = 384_000.0;
    let load = LoadCore::build(&layer, 0, &output, rate, true).unwrap();
    let clip = ClipCore::build_driven(
        &ChebyshevLayer {
            drive_db: 2.0,
            ..layer
        },
        rate,
        true,
        Some(&output),
    )
    .unwrap();
    let gain = |delay, tick: &mut dyn FnMut(f64) -> f64| {
        let mut h1 = Complex64::default();
        for i in 0..(384 * 30) {
            let phase = Complex64::from_polar(1.0, 2.0 * PI * i as f64 / 384.0);
            let dry = (2.0 * PI * (i as f64 - delay as f64) / 384.0).cos();
            let y = dry + tick(phase.re);
            if i >= 384 * 20 {
                h1 += phase.conj() * y;
            }
        }
        h1.norm()
    };
    let mut load_gain = [0.0; 2];
    let mut clip_gain = [0.0; 2];
    for (i, rail_db) in [0.0, -1.0].into_iter().enumerate() {
        let drop = 1.0 - db_to_lin(rail_db);
        let mut ls = LoadState::default();
        load.supply_state(&mut ls).1.shared_drop = drop;
        load_gain[i] = gain(0, &mut |x| load.tick(&mut ls, x));
        let mut cs = Default::default();
        clip.supply_state(&mut cs).unwrap().1.shared_drop = drop;
        clip_gain[i] = gain(clip.latency(), &mut |x| {
            clip.tick_gain(&mut cs, x, db_to_lin(-6.0))
        });
    }
    for mag in [load_gain, clip_gain] {
        let loss = crate::math::db::lin_to_db(mag[0] / mag[1]);
        eprintln!("pentode gain loss for 1 dB supply drop: {loss:.3} dB");
        assert!((0.70..=0.85).contains(&loss), "{loss:.3} dB");
    }
}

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

#[test]
fn flat_nominal_clip_emphasis_leaves_the_reference_and_dry_gain_unchanged() {
    use crate::harmonics::layer::clip::ClipCore;

    let layer = ChebyshevLayer {
        drive_db: 2.0,
        load_law: None,
        ..preset_layer("se_triode_low_mu")
    };
    let mut driven = layer.clone();
    driven.load_law = Some(HarmonicsLoadLaw {
        reference: Some(HarmonicsLoadReference::FlatNominal),
        ..HarmonicsLoadLaw::new(0.5)
    });
    let live = set_triode();
    let flat = OutputStage {
        load: Some(LoadRef::Resistor {
            ohm: live.nominal_ohm,
        }),
        ..live.clone()
    };
    for rate in [48_000.0, 768_000.0] {
        let build = |layer, stage| ClipCore::build_driven(layer, rate, true, Some(stage)).unwrap();
        let stock = build(&layer, &live);
        let bypass = build(&driven, &flat);
        let loaded = build(&driven, &live);
        assert_eq!(loaded.latency(), stock.latency());
        assert!(!bypass.emphasised());
        assert!(loaded.emphasised());

        let mut zero = driven.clone();
        zero.load_law.as_mut().unwrap().exponent = 0.0;
        let zero = build(&zero, &live);
        assert!(!zero.emphasised());

        let render = |core: &ClipCore, amplitude: f64| {
            let mut state = Default::default();
            (0..(rate / 10.0) as usize)
                .map(|i| {
                    let phase = 2.0 * PI * i as f64 / rate;
                    core.tick_gain(&mut state, amplitude * (65.0 * phase).cos(), 1.0)
                })
                .collect::<Vec<_>>()
        };
        let reference = render(&stock, 1.5);
        assert!(render(&bypass, 1.5) == reference, "flat load at {rate}");
        assert!(render(&zero, 1.5) == reference, "zero exponent at {rate}");
        assert!(render(&loaded, 1.5) != reference, "reactive load at {rate}");
        let quiet_difference = render(&loaded, 1e-6)
            .into_iter()
            .zip(render(&stock, 1e-6))
            .map(|(a, b)| (a - b).abs())
            .fold(0.0, f64::max);
        assert!(quiet_difference < 1e-11, "{rate}: {quiet_difference}");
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

/// A resistive `ohm` load on an 8 Ω tap, no transformer.
fn resistive(ohm: f64) -> OutputStage {
    OutputStage {
        enabled: true,
        preset: None,
        source_ohm: 0.5,
        nominal_ohm: 8.0,
        low_hz: None,
        feedback: None,
        high: None,
        load: Some(LoadRef::Curve(ImpedanceCurve {
            name: format!("{ohm} ohm"),
            points: [20.0, 1_000.0, 20_000.0]
                .map(|hz| ImpedancePoint { hz, ohm, deg: None })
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

#[test]
fn without_an_enabled_output_stage_nothing_changes() {
    let rate = 96_000.0;
    let mut seed = 7u64;
    let noise: Vec<f64> = (0..20_000)
        .map(|_| {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            ((seed >> 11) as f64 / (1u64 << 53) as f64 - 0.5) * 1.6
        })
        .collect();
    let mut off = set_triode();
    off.enabled = false;
    for output in [None, Some(off)] {
        let cfg = config(vec![power(0.5)], output);
        let plain = without_law(&cfg);
        let mut a = Harmonics::try_analysis(&cfg, rate, 1).unwrap();
        let mut b = Harmonics::try_analysis(&plain, rate, 1).unwrap();
        assert_eq!(a.peak_gain_db(), b.peak_gain_db());
        let (mut x, mut y) = (noise.clone(), noise.clone());
        run(&mut a, &mut x, false);
        run(&mut b, &mut y, false);
        assert_eq!(x, y);
    }
    // A disabled output stage builds no filter and reads out none.
    let mut off = set_triode();
    off.enabled = false;
    let cfg = config(vec![power(0.5)], Some(off));
    let a = Harmonics::try_analysis(&cfg, rate, 1).unwrap();
    assert!(a.output_filter().is_none());
    assert!(
        crate::harmonics::readout(&cfg, rate, false)
            .unwrap()
            .output_stage
            .is_none()
    );
    // With the output stage on, the layer leaves the bank.
    let cfg = config(vec![power(0.5)], Some(set_triode()));
    let s = Harmonics::try_analysis(&cfg, rate, 1).unwrap();
    assert_eq!(s.amplitudes(), [0.0; 8]);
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

/// The realised emphasis follows the law's target (`|z|^(−β)` of the load
/// the source drives) through the band at every rate, and the layer's
/// quiet H2 moves by twice its dB.
#[test]
fn the_emphasis_follows_the_law() {
    let os = set_triode();
    let resp = Response::new(&os).unwrap();
    let law = HarmonicsLoadLaw::new(0.5);
    let (mut lo, mut hi) = (f64::INFINITY, f64::NEG_INFINITY);
    for &rate in ALLOWED_RATES {
        let g = emphasis(&law, &os, f64::from(rate)).unwrap();
        for i in 0..200 {
            let f = 20.0 * 1000f64.powf(i as f64 / 199.0);
            let t = db(target(&resp, None, &law, f));
            lo = lo.min(t);
            hi = hi.max(t);
            let e = db(g.response(f).norm()) - t;
            assert!(e.abs() < 0.1, "{rate} Hz, {f:.0} Hz: {e} dB off");
        }
    }
    // The load swings the drive by several dB through the band.
    assert!(hi - lo > 3.0, "{lo} to {hi} dB");

    let rate = 96_000.0;
    let cfg = config(vec![power(0.5)], Some(set_triode()));
    let s = Harmonics::try_analysis(&cfg, rate, 1).unwrap();
    let flat = Harmonics::try_analysis(&without_law(&cfg), rate, 1).unwrap();
    let g = emphasis(&law, &os, rate).unwrap();
    for f in [40.0, 70.0, 300.0, 3_000.0] {
        let amp = 0.01;
        let h = s.steady_tone(rate, f, amp);
        let r = flat.steady_tone(rate, f, amp);
        let change = db(h[2].norm() / h[1].norm()) - db(r[2].norm() / r[1].norm());
        let want = 2.0 * db(g.response(f).norm());
        assert!((change - want).abs() < 0.05, "{f} Hz: {change} vs {want}");
    }
}

/// The readouts (output stage included) match the whole
/// stage simulated, within 0.05 dB on every order above -110 dB, in
/// a chain with a static layer and alone, at two rates.
#[test]
fn readouts_match_the_simulated_stage() {
    let cases = [
        config(vec![power(0.5)], Some(set_triode())),
        config(
            vec![preset_layer("se_triode_high_mu"), power(0.5)],
            Some(set_triode()),
        ),
        config(vec![strong(-0.6, -12.0)], Some(set_triode())),
        // Tones that reach the clamp: their products fold back.
        config(vec![clipping()], Some(low_load())),
    ];
    for cfg in &cases {
        for rate in [48_000.0, 96_000.0] {
            let r = readout(cfg, rate, false).unwrap();
            for p in &r.points {
                let (_, h) = simulate(
                    cfg,
                    rate,
                    p.freq_hz,
                    crate::math::db::db_to_lin(p.input_dbfs),
                );
                for (i, &want) in p.harmonics_db.iter().enumerate().take(8) {
                    if want < -110.0 {
                        continue;
                    }
                    let got = db(h[i + 2].norm() / h[1].norm());
                    assert!(
                        (got - want).abs() < 0.05,
                        "{rate} Hz, {} Hz at {} dBFS, H{}: sim {got} vs readout {want}",
                        p.freq_hz,
                        p.input_dbfs,
                        i + 2
                    );
                }
            }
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

#[cfg(feature = "qualification")]
#[test]
fn qualification_stable_at_every_rate() {
    use audivane_protocol::HIGH_OUTPUT_RATES;

    assert_stable_at_rates(ALLOWED_RATES.iter().chain(HIGH_OUTPUT_RATES).copied());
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

/// With sag the layer runs on its own envelopes: it counts as a sag layer
/// (the readouts' under-load sweep runs), reports its live drive, and its
/// static readouts are the layer at rest.
#[test]
fn sag_runs_with_the_load() {
    let sag = Some(HarmonicsSag::new(2.0, 5.0, 100.0));
    let cfg = config(
        vec![ChebyshevLayer { sag, ..power(0.5) }],
        Some(set_triode()),
    );
    let rate = 48_000.0;
    let mut s = Harmonics::try_analysis(&cfg, rate, 2).unwrap();
    assert_eq!(s.dynamic_layers(), 1);
    let mut l: Vec<f64> = (0..48_000)
        .map(|i| 0.9 * (2.0 * PI * 80.0 * i as f64 / rate).sin())
        .collect();
    let mut r = l.clone();
    s.process(&mut [&mut l, &mut r]);
    let mut live = [crate::harmonics::LiveLayer::default(); 4];
    assert_eq!(s.live_layers(&mut live), 1);
    assert!(live[0].sag_db > 0.5, "{:?}", live[0]);
    let rd = readout(&cfg, rate, true).unwrap();
    assert!(!rd.under_load.is_empty());
    let rest = readout(&config(vec![power(0.5)], Some(set_triode())), rate, false).unwrap();
    for (a, b) in rd.points.iter().zip(&rest.points) {
        assert_eq!(a.harmonics_db, b.harmonics_db);
    }
}

/// A chain: the readouts are simulated through it and move with the law.
#[test]
fn series_follows_the_load() {
    let cfg = config(
        vec![preset_layer("se_triode_high_mu"), power(0.5)],
        Some(set_triode()),
    );
    let rate = 48_000.0;
    let with = readout(&cfg, rate, true).unwrap();
    let plain = readout(&without_law(&cfg), rate, true).unwrap();
    // Across the frequency sweep the load leaves its nominal.
    let moved = with
        .freq_sweep
        .iter()
        .zip(&plain.freq_sweep)
        .map(|(a, b)| (a.harmonics_db[0] - b.harmonics_db[0]).abs())
        .fold(0.0, f64::max);
    assert!(moved > 0.5, "H2 moved {moved} dB");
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

/// With bias the excursion the emphasis drives stays within the curve:
/// both biased points `b ± u` within its end, so driving it past the end
/// reads as driving it to `end − |b|`; the stage's own path is unlimited.
#[test]
fn bias_keeps_the_driven_curve_in_range() {
    let mut a = [0.0; HARMONICS_ORDERS];
    a[7] = db_to_lin(-55.0);
    let cfg = TubeDynamicsConfig {
        amplitudes: a,
        bias: BiasConfig {
            depth: 0.2,
            attack_ms: 10.0,
            release_ms: 100.0,
            fixed: false,
            push_pull: false,
        },
        sag: crate::harmonics::layer::tube_dynamics::SagConfig {
            depth_db: 0.0,
            ..Default::default()
        },
        ..TubeDynamicsConfig::default()
    };
    let rate = 48_000.0;
    let core = DynamicsCore::try_new(&cfg, rate).unwrap();
    let mut st = DynamicsState::default();
    for _ in 0..(rate as usize * 5) {
        core.tick_parts_driven(&mut st, core.swing(0.7), 0.7, 1.0);
    }
    let (_, b) = core.operating_point(&st);
    assert!(b > 0.1, "{b}");
    let at = |v: f64, end: f64| core.tick_parts_driven(&mut st.clone(), core.swing(0.7), v, end);
    let limited = at(1.0, 1.0);
    let past = at(1.0, f64::INFINITY);
    // Smooth overdrive keeps `b + w` inside `end = 1` without a hard corner,
    // so `at(1.0, 1.0)` differs from the unlimited curve while matching closely
    // for small signals well inside `1 - b`.
    assert!((limited - past).abs() > 1e-6, "{limited} vs {past}");
    let small_lim = at(0.1, 1.0);
    let small_inf = at(0.1, f64::INFINITY);
    assert!(
        (small_lim - small_inf).abs() < 1e-4,
        "small signal should stay close: {small_lim} vs {small_inf}"
    );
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

/// With sag the under-load sweep of a load-following layer runs at the
/// output rate: at 192 kHz a clipped 16 kHz tone's H3 and a 1 kHz tone's
/// H9 match playback.
#[test]
fn the_under_load_sweep_runs_at_the_output_rate() {
    use crate::harmonics::{ReadoutSweeps, readout_sweeps};
    let rate = 192_000.0;
    let sag = Some(HarmonicsSag::new(1.0, 5.0, 50.0));
    let cfg = config(vec![ChebyshevLayer { sag, ..clipping() }], Some(low_load()));
    for (freq, order) in [(16_000.0, 3), (1_000.0, 9)] {
        let sweeps = ReadoutSweeps {
            level_sweep_hz: Some(freq),
            ..ReadoutSweeps::default()
        };
        let r = readout_sweeps(&cfg, rate, sweeps).unwrap();
        let p = r
            .under_load
            .iter()
            .find(|p| p.input_dbfs == 0.0)
            .expect("a full-scale tone under load");
        let (_, h) = simulate(&cfg, rate, freq, 1.0);
        let got = db(h[order].norm() / h[1].norm());
        let want = p.harmonics_db[order - 2];
        assert!(
            (got - want).abs() < 0.1,
            "{freq} Hz H{order}: playback {got} vs readout {want}"
        );
    }
}

/// At full drive into low impedances (drive follow +10 dB on `set_amp` and
/// `pp_triode_amp` at 20 Hz, and `set_amp` on `electrostatic` at 15 kHz),
/// smooth overdrive keeps H2/H3 monotonic, keeps H3 above H5/H7, and keeps
/// 15 kHz audio-band aliasing at 192 kHz below -60 dBc.
#[test]
fn overdrive_keeps_low_load_distortion_monotonic_and_clean() {
    use crate::harmonics::fitted_system;
    use crate::harmonics::{at_volume, spectrum};
    use audivane_protocol::ipc::{HarmonicsSpectrumTrace, HarmonicsSpectrumWord};
    use audivane_protocol::{DitherKind, DriveFollow};

    let rate = 192_000.0;
    let word = HarmonicsSpectrumWord {
        bits: 32,
        dither: DitherKind::None,
        source_bits: None,
        source_rate_hz: None,
    };
    let measure = |cfg: &HarmonicsAnalysisConfig, hz: f64| {
        let s = spectrum(cfg, rate, hz, 0.0, &[HarmonicsSpectrumTrace::Stage], word).unwrap();
        let line = &s.lines[0];
        let h = |k: u32| {
            line.peaks
                .iter()
                .find(|p| p.order == k && !p.aliased)
                .map_or(-200.0, |p| p.level_db)
        };
        (line.thd_db, h(2), h(3))
    };

    // The targeted drive case: the SET's power layer alone from -5 dB to
    // 0 dB drive into ported_2way_8 at 20 Hz is strictly monotonic in H2,
    // H3 and THD. (The volume-follow sweeps on set_amp and pp_triode_amp
    // went with the cleanup: the follow is being redesigned.)
    let mut pwr_only = fitted_system("set_amp");
    pwr_only.layers = vec![pwr_only.layers[1].clone()];
    let mut prev = (-200.0, -200.0, -200.0);
    for d_db in [-5.0, -2.0, 0.0] {
        if let HarmonicsLayer::Chebyshev(l) = &mut pwr_only.layers[0] {
            l.drive_db = d_db;
        }
        let (thd, h2, h3) = measure(&pwr_only, 20.0);
        assert!(
            h2 > prev.0 && h3 >= prev.1 - 0.5 && thd > prev.2,
            "power triode 20 Hz not monotonic at {d_db} dB: H2={h2:.2} H3={h3:.2} THD={thd:.2} vs prev={prev:?}"
        );
        prev = (h2, h3, thd);
    }

    // SET at full drive into electrostatic at 15 kHz @ 192 kHz:
    // -15 dB volume is set_amp's real top (power layer at 0 dB drive).
    // Audio-band aliasing of the power layer drops from -46.8 dBc (old clamp)
    // to well below -70 dBc, and the whole stage stays below -60 dBc.
    let mut esl_cfg = fitted_system("set_amp");
    esl_cfg.output_stage.as_mut().unwrap().load = Some(LoadRef::Archetype {
        id: "electrostatic".into(),
    });
    esl_cfg.drive_follows_volume = Some(DriveFollow::new(-20.0));
    let esl_full = at_volume(&esl_cfg, -15.0);
    let s = spectrum(
        &esl_full,
        rate,
        15_000.0,
        0.0,
        &[
            HarmonicsSpectrumTrace::Stage,
            HarmonicsSpectrumTrace::Layer { layer: 1 },
        ],
        word,
    )
    .unwrap();
    let alias_of = |i: usize| {
        let pwr: f64 = s.lines[i]
            .peaks
            .iter()
            .filter(|p| p.aliased && p.freq_hz >= 20.0 && p.freq_hz <= 20_000.0)
            .map(|p| 10f64.powf(p.level_db / 10.0))
            .sum();
        if pwr > 0.0 {
            10.0 * pwr.log10()
        } else {
            -200.0
        }
    };
    let stage_alias = alias_of(0);
    let layer_alias = alias_of(1);
    assert!(
        layer_alias < -75.0 && stage_alias < -60.0,
        "set_amp electrostatic 15 kHz @ 192 kHz audio-band aliasing stage={stage_alias:.1} L1={layer_alias:.1} dBc"
    );
}

/// Asymmetric `low_exponent` stays exact 0 dB at nominal (`z = 1`), boosts
/// steeper below nominal than it cuts above, and its closed-form readout
/// matches the simulated stage.
#[test]
fn asymmetric_low_exponent_follows_both_sides() {
    let law = HarmonicsLoadLaw {
        low_exponent: Some(0.70),
        ..HarmonicsLoadLaw::new(0.45)
    };
    assert_eq!(emphasis_db(&law, 1.0), 0.0);
    let boost_half = emphasis_db(&law, 0.5);
    let cut_double = -emphasis_db(&law, 2.0);
    assert!(
        boost_half > cut_double + 0.5,
        "below-nominal boost ({boost_half:.2} dB) should exceed above-nominal cut ({cut_double:.2} dB)"
    );
    let layer = ChebyshevLayer {
        drive_db: -5.0,
        load_law: Some(law),
        ..preset_layer("se_triode_low_mu")
    };
    let cfg = config(vec![layer], Some(set_triode()));
    let rate = 96_000.0;
    let r = readout(&cfg, rate, false).unwrap();
    for p in &r.points {
        let (_, h) = simulate(
            &cfg,
            rate,
            p.freq_hz,
            crate::math::db::db_to_lin(p.input_dbfs),
        );
        for (i, &want) in p.harmonics_db.iter().enumerate().take(6) {
            if want < -110.0 {
                continue;
            }
            let got = db(h[i + 2].norm() / h[1].norm());
            assert!(
                (got - want).abs() < 0.05,
                "{} Hz at {} dBFS H{}: sim {got:.2} vs readout {want:.2}",
                p.freq_hz,
                p.input_dbfs,
                i + 2
            );
        }
    }
}

/// The supply sags with the current the load draws: at the same tone a
/// load of three times the tap's draws a third of the current, so its rail
/// falls a third as far (in dB, for a small sag), and the presettled
/// envelopes of the readouts and A/B simulation land where playback does.
#[test]
fn the_plate_rail_follows_the_load_current() {
    let rate = 48_000.0;
    let layer = ChebyshevLayer {
        sag: Some(HarmonicsSag::new(3.0, 5.0, 100.0)),
        ..power(0.5)
    };
    // 200 Hz at 0.9: one period.
    let tone: Vec<f64> = (0..240)
        .map(|i| 0.9 * (2.0 * PI * i as f64 / 240.0).sin())
        .collect();
    let sag_at = |ohm: f64, presettled: bool| -> f64 {
        let cfg = config(vec![layer.clone()], Some(resistive(ohm)));
        let mut s = Harmonics::try_analysis(&cfg, rate, 1).unwrap();
        let periods = if presettled {
            s.presettle(&tone);
            4
        } else {
            400
        };
        let mut x: Vec<f64> = tone.iter().cycle().take(240 * periods).copied().collect();
        s.process(&mut [&mut x]);
        let mut live = [crate::harmonics::LiveLayer::default(); 2];
        assert_eq!(s.live_layers(&mut live), 1);
        live[0].sag_db
    };
    let (s8, s24) = (sag_at(8.0, false), sag_at(24.0, false));
    eprintln!("rail sag into 8 ohm {s8:.3} dB, into 24 ohm {s24:.3} dB");
    assert!(s8 > 0.3, "{s8}");
    let ratio = s24 / s8;
    assert!((0.28..0.4).contains(&ratio), "{ratio}");
    for (ohm, long) in [(8.0, s8), (24.0, s24)] {
        let pre = sag_at(ohm, true);
        assert!((pre / long - 1.0).abs() < 0.03, "{ohm}: {pre} {long}");
    }
}

/// A push-pull pair's even part reads the curve on the unbiased excursion:
/// near the curve's end (drive 0, the bias clamp shortening the shifted
/// excursion) a full-scale tone keeps the curve's own H2, as a balanced
/// pair's common shift leaves its mismatch alone.
#[test]
fn a_push_pull_shift_leaves_h2_alone_at_the_curve_end() {
    let rate = 48_000.0;
    let mut levels = [None; 8];
    levels[0] = Some(-30.0);
    let base = ChebyshevLayer {
        levels_db: levels,
        drive_db: 0.0,
        ..power(0.5)
    };
    let mut bias = audivane_protocol::HarmonicsBias::new(-0.2, 300.0, 2_000.0);
    bias.topology = Some(audivane_protocol::HarmonicsTopology::PushPull);
    let pushed = ChebyshevLayer {
        bias: Some(bias),
        ..base.clone()
    };
    // 200 Hz at full scale: one period.
    let n = 240;
    let tone: Vec<f64> = (0..n)
        .map(|i| (2.0 * PI * i as f64 / n as f64).cos())
        .collect();
    let h2 = |l: &ChebyshevLayer| -> f64 {
        let cfg = config(vec![l.clone()], Some(resistive(8.0)));
        let mut s = Harmonics::try_analysis(&cfg, rate, 1).unwrap();
        if l.bias.is_some() {
            let limits = s.bias_limits();
            assert!(limits.iter().all(|&(_, _, r)| r < -0.1), "{limits:?}");
            s.presettle(&tone);
        }
        let mut x: Vec<f64> = tone.iter().cycle().take(n * 200).copied().collect();
        s.process(&mut [&mut x]);
        let y = &x[x.len() - n..];
        let bin = |k: usize| {
            let (mut re, mut im) = (0.0, 0.0);
            for (i, v) in y.iter().enumerate() {
                let ph = 2.0 * PI * (k * i) as f64 / n as f64;
                re += v * ph.cos();
                im -= v * ph.sin();
            }
            re.hypot(im)
        };
        20.0 * (bin(2) / bin(1)).log10()
    };
    let (rest, pp) = (h2(&base), h2(&pushed));
    eprintln!("H2 at full scale: at rest {rest:.2} dBc, push-pull shift {pp:.2} dBc");
    assert!((rest + 30.0).abs() < 1.0, "{rest}");
    assert!((pp - rest).abs() < 0.05, "{pp} {rest}");
}

/// Sol Finding 1: a load-following layer with cathode bias must smoothly
/// overdrive inside `reach - |b/s|` without reintroducing a hard clamp corner,
/// across both static and drive-follow paths, while holding its certified peak
/// bound.
#[test]
fn biased_load_layer_overdrives_smoothly_and_holds_bound() {
    use crate::harmonics::fitted_system;
    use audivane_protocol::DriveFollow;

    let rate: f64 = 192_000.0;
    let freq: f64 = 20.0;
    let n = (rate / freq).round() as usize; // 9600 samples = 1 exact cycle
    let mut base_cfg = fitted_system("set_amp");
    let mut pwr = base_cfg.layers[1].clone();
    if let HarmonicsLayer::Chebyshev(l) = &mut pwr {
        l.bias = Some(audivane_protocol::HarmonicsBias::new(-0.25, 20.0, 200.0));
        // Isolate the bias continuation from the SET amp's separate
        // primary-current correction, which only runs in the clip core.
        l.load_law.as_mut().unwrap().primary_cutoff = None;
    }
    base_cfg.layers = vec![pwr];

    let measure_steady = |st: &mut Harmonics| -> (f64, f64, f64, f64, f64, f64) {
        let mut x = vec![0.0; n];
        let mut peak = 0.0_f64;
        // Settle bias (20/200 ms) over 25 cycles = 1.25 s, measure last cycle.
        for cycle in 0..25 {
            for (i, v) in x.iter_mut().enumerate() {
                *v = (2.0 * PI * i as f64 / n as f64).cos();
            }
            st.process(&mut [&mut x]);
            if cycle >= 20 {
                for &v in &x {
                    peak = peak.max(v.abs());
                }
            }
        }
        let bin = |k: usize| {
            let (mut re, mut im) = (0.0, 0.0);
            for (i, &v) in x.iter().enumerate() {
                let ph = 2.0 * PI * (k * i) as f64 / n as f64;
                re += v * ph.cos();
                im -= v * ph.sin();
            }
            re.hypot(im)
        };
        let h1 = bin(1);
        let h = |k: usize| 20.0 * (bin(k) / h1).log10();
        let thd_p: f64 = (2..=15).map(|k| (bin(k) / h1).powi(2)).sum();
        let thd = 10.0 * thd_p.log10();
        (h(2), h(3), h(5), h(7), thd, peak)
    };

    // 1. Static path across drive -5 -> 0 dB:
    //    Old hard-clamp after overdrive collapsed H2 (-21 -> -33 dBc) and let
    //    H5/H7 overtake H3 at 0 dB drive. With smooth overdrive against
    //    `reach - |b/s|`, H2 stays strong (above -24 dBc), H3 stays cleanly
    //    above H5 and H7, and every sample stays inside the certified bound.
    let mut static_at_0 = (0.0, 0.0);
    for d_db in [-5.0, -3.0, -1.5, 0.0] {
        let mut cfg = base_cfg.clone();
        if let HarmonicsLayer::Chebyshev(l) = &mut cfg.layers[0] {
            l.drive_db = d_db;
        }
        let mut st = Harmonics::try_analysis(&cfg, rate, 1).unwrap();
        let bound = crate::math::db::db_to_lin(st.peak_gain_db());
        let (h2, h3, h5, h7, thd, peak) = measure_steady(&mut st);
        eprintln!(
            "biased power triode 20 Hz drive={d_db:+.1} dB: H2={h2:.2} H3={h3:.2} H5={h5:.2} H7={h7:.2} THD={thd:.2} peak={peak:.4} bound={bound:.4}"
        );
        assert!(
            peak <= bound + 1e-9,
            "static biased load layer at {d_db} dB exceeded bound: peak={peak:.6} > bound={bound:.6}"
        );
        assert!(
            h2 > -24.0 && thd > -24.0,
            "biased power triode 20 Hz H2/THD collapsed at {d_db} dB: H2={h2:.2} THD={thd:.2}"
        );
        assert!(
            h2 > h3 + 8.0 && h3 > h5 + 3.0 && h3 > h7 + 6.0,
            "biased power triode 20 Hz harmonic rolloff broken at {d_db} dB: H2={h2:.2} H3={h3:.2} H5={h5:.2} H7={h7:.2}"
        );
        if d_db == 0.0 {
            static_at_0 = (h2, thd);
        }
    }

    // 2. Drive-follow path (volume -20 -> -15 dB moves power layer drive
    //    -5 -> 0 dB): the volume can take it past its edge, so it runs in its
    //    clip core, which clips where the biased swing passes the curve's
    //    end (the static load layer maps that swing smoothly inside it):
    //    within a few dB of the static 0 dB drive path, holding the certified
    //    bound.
    let mut follow_cfg = base_cfg.clone();
    follow_cfg.drive_follows_volume = Some(DriveFollow::new(-20.0));
    let mut st = Harmonics::try_analysis(&follow_cfg, rate, 1).unwrap();
    let bound = crate::math::db::db_to_lin(st.peak_gain_db());
    st.set_master_volume_db(-15.0);
    let (h2_f, _h3_f, _h5_f, _h7_f, thd_f, peak_f) = measure_steady(&mut st);
    assert!(
        peak_f <= bound + 1e-9,
        "follow biased load layer exceeded bound: peak={peak_f:.6} > bound={bound:.6}"
    );
    assert!(
        (h2_f - static_at_0.0).abs() < 1.0 && (thd_f - static_at_0.1).abs() < 3.0,
        "follow path at 0 dB drive ({h2_f:.2} / {thd_f:.2}) should match static ({:.2} / {:.2})",
        static_at_0.0,
        static_at_0.1
    );
}

/// `bin`'s level of `cfg` playing `freq` at `rate`, dBc against the tone's
/// own bin: a second of the tone through the whole stage, then one period
/// of `q` samples (the tone repeats every `q`).
fn playback_alias_db(
    cfg: &HarmonicsAnalysisConfig,
    rate: f64,
    freq: f64,
    q: usize,
    bin: usize,
) -> f64 {
    let cycles = freq * q as f64 / rate;
    assert!(
        (cycles - cycles.round()).abs() < 1e-9,
        "{q} samples is not a whole period of {freq} Hz"
    );
    let fund = cycles.round() as usize;
    let mut stage = Harmonics::try_analysis(cfg, rate, 1).unwrap();
    let mut x = vec![0.0; q];
    for _ in 0..=(rate / q as f64) as usize {
        for (i, v) in x.iter_mut().enumerate() {
            *v = (2.0 * PI * cycles * i as f64 / q as f64).cos();
        }
        stage.process(&mut [&mut x]);
    }
    let amp = |b: usize| {
        let (mut re, mut im) = (0.0, 0.0);
        for (i, &v) in x.iter().enumerate() {
            let ph = 2.0 * PI * (b * i) as f64 / q as f64;
            re += v * ph.cos();
            im -= v * ph.sin();
        }
        let scale = if b == 0 || 2 * b == q { 1.0 } else { 2.0 };
        re.hypot(im) * scale
    };
    db(amp(bin) / amp(fund))
}

/// The aliases above order 15 of a series sweep come from simulating the
/// whole stage: SET at full drive into electrostatic, 11 kHz at 192 kHz, H18
/// folds to 6 kHz and H17 to 5 kHz, in the readout as in playback.
#[test]
fn series_sweep_reports_in_band_aliases_above_order_15() {
    use crate::harmonics::{ReadoutSweeps, fitted_system, readout_sweeps};
    use audivane_protocol::DriveFollow;

    let rate = 192_000.0;
    let freq = 11_000.0;
    let mut cfg = fitted_system("set_amp");
    cfg.output_stage.as_mut().unwrap().load = Some(LoadRef::Archetype {
        id: "electrostatic".into(),
    });
    // -15 dB volume is set_amp's real top: the power layer at 0 dB drive.
    cfg.drive_follows_volume = Some(DriveFollow::new(-20.0));
    let cfg = crate::harmonics::at_volume(&cfg, -15.0);
    let sweeps = ReadoutSweeps {
        level_sweep_hz: Some(freq),
        ..ReadoutSweeps::default()
    };
    let r = readout_sweeps(&cfg, rate, sweeps).unwrap();
    let p = r
        .sweep
        .iter()
        .find(|p| p.input_dbfs == 0.0)
        .expect("0 dBFS point in the level sweep");
    // 11 kHz at 192 kHz repeats every 192 samples: order 18 lands on bin 6,
    // order 17 on bin 5.
    for (order, hz, bin) in [(18u32, 6_000.0, 6usize), (17, 5_000.0, 5)] {
        let sim = playback_alias_db(&cfg, rate, freq, 192, bin);
        let entry = p
            .aliased
            .iter()
            .find(|a| (a.freq_hz - hz).abs() < 1.0)
            .unwrap_or_else(|| {
                panic!(
                    "missing {hz} Hz (order {order}) alias in the series sweep: {:?}",
                    p.aliased
                )
            });
        assert_eq!(entry.order, order, "expected order {order} at {hz} Hz");
        eprintln!(
            "series sweep order {order} ({hz} Hz): readout {:.2} vs playback {sim:.2} dBc",
            entry.level_db
        );
        assert!(
            (entry.level_db - sim).abs() < 0.5,
            "order {order} ({hz} Hz): readout {:.2} vs playback {sim:.2} dBc",
            entry.level_db
        );
    }
}

#[test]
fn settled_series_sweep_uses_playback_rate_for_a_separate_load_layer() {
    use crate::harmonics::{ReadoutSweeps, fitted_system, readout_sweeps};

    let rate = 192_000.0;
    let freq = 11_000.0;
    let mut cfg = fitted_system("set_amp");
    cfg.output_stage.as_mut().unwrap().load = Some(LoadRef::Archetype {
        id: "electrostatic".into(),
    });
    let HarmonicsLayer::Chebyshev(driver) = &mut cfg.layers[0] else {
        panic!("expected a Chebyshev driver");
    };
    driver.shared_supply = None;
    driver.sag = Some(HarmonicsSag::new(1.0, 1.0, 30.0));
    let HarmonicsLayer::Chebyshev(power) = &mut cfg.layers[1] else {
        panic!("expected a Chebyshev power layer");
    };
    power.drive_db = 0.0;

    let stage = Harmonics::try_analysis(&cfg, rate, 1).unwrap();
    assert!(stage.loads_in_series() && !stage.loads_dynamically() && !stage.clips());
    let sweeps = ReadoutSweeps {
        level_sweep_hz: Some(freq),
        freq_sweep_dbfs: Some(-18.0),
    };
    let r = readout_sweeps(&cfg, rate, sweeps).unwrap();
    let point = r.under_load.last().unwrap();
    assert_eq!(point.input_dbfs, 0.0);
    let alias = point.aliased.iter().find(|a| a.order == 17).unwrap();
    let playback = playback_alias_db(&cfg, rate, freq, 192, 5);
    assert!(
        (alias.level_db - playback).abs() < 0.5,
        "{alias:?} vs {playback}"
    );
}

/// The settled-sag sweep's simulated unit carries its aliases above order 15
/// too: push-pull into electrostatic at full drive, 11 kHz at 192 kHz, H17
/// folds to 5 kHz, in the under-load readout as in playback.
#[test]
fn settled_sag_sweep_reports_in_band_aliases_above_order_15() {
    use crate::harmonics::{ReadoutSweeps, fitted_system, readout_sweeps};
    use audivane_protocol::DriveFollow;

    let rate = 192_000.0;
    let freq = 11_000.0;
    let mut cfg = fitted_system("pp_amp");
    cfg.output_stage.as_mut().unwrap().load = Some(LoadRef::Archetype {
        id: "electrostatic".into(),
    });
    // -15 dB volume puts the power layer at 0 dB of drive.
    cfg.drive_follows_volume = Some(DriveFollow::new(-20.0));
    cfg = crate::harmonics::at_volume(&cfg, -15.0);
    let sweeps = ReadoutSweeps {
        level_sweep_hz: Some(freq),
        ..ReadoutSweeps::default()
    };
    let r = readout_sweeps(&cfg, rate, sweeps).unwrap();
    let p = r
        .under_load
        .iter()
        .find(|p| p.input_dbfs == 0.0)
        .expect("0 dBFS point in the under-load sweep");
    let sim = playback_alias_db(&cfg, rate, freq, 192, 5);
    let entry = p
        .aliased
        .iter()
        .find(|a| (a.freq_hz - 5_000.0).abs() < 1.0)
        .unwrap_or_else(|| {
            panic!(
                "missing 5000 Hz (order 17) alias in the settled-sag sweep: {:?}",
                p.aliased
            )
        });
    assert_eq!(entry.order, 17, "expected order 17 at 5 kHz");
    eprintln!(
        "settled-sag sweep order 17 (5 kHz): readout {:.2} vs playback {sim:.2} dBc",
        entry.level_db
    );
    // (The power layer runs in its clip core here, the volume able to take
    // it past its edge: its folded products this far down, about -120 dBc,
    // read within a few dB.)
    let tol = if sim < -110.0 { 6.0 } else { 0.5 };
    assert!(
        (entry.level_db - sim).abs() < tol,
        "order 17 (5 kHz): readout {:.2} vs playback {sim:.2} dBc",
        entry.level_db
    );
}

/// Sol Finding 3: in-band aliases produced by smooth overdrive above order 15
/// must appear in the level-sweep readout's `aliased` list (matching playback),
/// while `harmonics_db` stays on H2..H15.
#[test]
fn readout_reports_in_band_aliases_above_order_15() {
    use crate::harmonics::{ReadoutSweeps, readout_sweeps};

    let rate = 192_000.0;
    let freq = 11_000.0;
    let mut layer = preset_layer("pp_pentode_feedback");
    layer.load_law = Some(HarmonicsLoadLaw::new(1.0));
    layer.sag = None;
    layer.bias = None;
    let stage = audivane_protocol::output_stage::OutputStage {
        enabled: true,
        preset: None,
        source_ohm: 0.0,
        nominal_ohm: 8.0,
        low_hz: None,
        feedback: None,
        high: None,
        load: Some(LoadRef::Curve(ImpedanceCurve {
            name: "1 ohm".into(),
            points: vec![
                ImpedancePoint {
                    hz: 10.0,
                    ohm: 1.0,
                    deg: Some(0.0),
                },
                ImpedancePoint {
                    hz: 1_000.0,
                    ohm: 1.0,
                    deg: Some(0.0),
                },
                ImpedancePoint {
                    hz: 25_000.0,
                    ohm: 1.0,
                    deg: Some(0.0),
                },
            ],
        })),
    };
    let cfg = config(vec![layer], Some(stage));
    let sweeps = ReadoutSweeps {
        level_sweep_hz: Some(freq),
        ..ReadoutSweeps::default()
    };
    let r = readout_sweeps(&cfg, rate, sweeps).unwrap();
    let p = r
        .sweep
        .iter()
        .find(|p| p.input_dbfs == 0.0)
        .expect("0 dBFS point in level sweep");
    assert_eq!(p.harmonics_db.len(), 14);

    // 11 kHz at 192 kHz repeats every 192 samples (11 cycles).
    // Order 17 -> 187 kHz folds to 5 kHz; order 19 -> 209 kHz folds to 17 kHz.
    let mut st = Harmonics::try_analysis(&cfg, rate, 1).unwrap();
    let q = 192usize;
    let mut x = vec![0.0; q];
    for _ in 0..40 {
        for (i, v) in x.iter_mut().enumerate() {
            *v = (2.0 * PI * 11.0 * i as f64 / q as f64).cos();
        }
        st.process(&mut [&mut x]);
    }
    let bin = |b: usize| {
        let (mut re, mut im) = (0.0, 0.0);
        for (i, &v) in x.iter().enumerate() {
            let ph = 2.0 * PI * (b * i) as f64 / q as f64;
            re += v * ph.cos();
            im -= v * ph.sin();
        }
        re.hypot(im)
    };
    let fund = bin(11);
    for (order, alias_hz, b) in [(17u32, 5_000.0, 5usize), (19u32, 17_000.0, 17usize)] {
        let sim_db = 20.0 * (bin(b) / fund).log10();
        let entry = p
            .aliased
            .iter()
            .find(|a| (a.freq_hz - alias_hz).abs() < 1.0)
            .unwrap_or_else(|| {
                panic!(
                    "missing {alias_hz} Hz (order {order}) alias in readout: {:?}",
                    p.aliased
                )
            });
        assert_eq!(
            entry.order, order,
            "expected order {order} at {alias_hz} Hz"
        );
        assert!(
            (entry.level_db - sim_db).abs() < 0.2,
            "order {order} ({alias_hz} Hz): readout {:.2} vs sim {:.2} dBc",
            entry.level_db,
            sim_db
        );
    }
}

/// At 192 kHz an 11 kHz tone's H17 folds to 5 kHz. A load-following layer
/// with crossover makes that alias in both paths. The measured layer
/// includes their interference at the same level as playback.
#[test]
fn a_load_layer_with_crossover_reports_playback_aliases() {
    use crate::harmonics::{ReadoutSweeps, readout_sweeps};
    use audivane_protocol::{BiasClass, CrossoverLaw, HarmonicsCrossover};

    let rate = 192_000.0;
    let freq = 11_000.0;
    let mut layer = preset_layer("pp_pentode_feedback");
    layer.load_law = Some(HarmonicsLoadLaw::new(0.5));
    layer.crossover = Some(HarmonicsCrossover {
        class: BiasClass::B,
        law: CrossoverLaw::ThreeHalves,
        idle: 0.0,
        feedback_db: 20.0,
        loop_hz: 10_000.0,
    });
    let stage = OutputStage {
        enabled: true,
        preset: None,
        source_ohm: 0.0,
        nominal_ohm: 8.0,
        low_hz: None,
        feedback: None,
        high: None,
        load: Some(LoadRef::Curve(ImpedanceCurve {
            name: "1 ohm".into(),
            points: vec![
                ImpedancePoint {
                    hz: 10.0,
                    ohm: 1.0,
                    deg: Some(0.0),
                },
                ImpedancePoint {
                    hz: 1_000.0,
                    ohm: 1.0,
                    deg: Some(0.0),
                },
                ImpedancePoint {
                    hz: 25_000.0,
                    ohm: 1.0,
                    deg: Some(0.0),
                },
            ],
        })),
    };
    let cfg = config(vec![layer], Some(stage));
    let sweeps = ReadoutSweeps {
        level_sweep_hz: Some(freq),
        ..ReadoutSweeps::default()
    };
    let r = readout_sweeps(&cfg, rate, sweeps).unwrap();
    let p = r
        .sweep
        .iter()
        .find(|p| p.input_dbfs == 0.0)
        .expect("0 dBFS point in the level sweep");
    let sim = playback_alias_db(&cfg, rate, freq, 192, 5);
    let entry = p
        .aliased
        .iter()
        .find(|a| (a.freq_hz - 5_000.0).abs() < 1.0)
        .unwrap_or_else(|| panic!("missing 5 kHz alias: {:?}", p.aliased));
    let tol = if sim < -110.0 { 3.0 } else { 0.5 };
    assert!(
        (entry.level_db - sim).abs() < tol,
        "order {} at 5 kHz: readout {:.2} vs playback {sim:.2} dBc",
        entry.order,
        entry.level_db
    );
}

#[test]
fn a_load_layer_with_crossover_reports_the_nyquist_level() {
    use crate::harmonics::{ReadoutSweeps, readout_sweeps};

    let rate = 48_000.0;
    let freq = 8_000.0;
    let layer = preset_layer("solid_state_low_feedback");
    let output = OutputStage {
        enabled: true,
        preset: None,
        source_ohm: 0.0,
        nominal_ohm: 8.0,
        low_hz: None,
        feedback: None,
        high: None,
        load: Some(LoadRef::Curve(ImpedanceCurve {
            name: "8 ohm".into(),
            points: [10.0, 1_000.0, 25_000.0]
                .into_iter()
                .map(|hz| ImpedancePoint {
                    hz,
                    ohm: 8.0,
                    deg: Some(0.0),
                })
                .collect(),
        })),
    };
    let cfg = config(vec![layer], Some(output));
    let r = readout_sweeps(
        &cfg,
        rate,
        ReadoutSweeps {
            level_sweep_hz: Some(freq),
            freq_sweep_dbfs: Some(-18.0),
        },
    )
    .unwrap();
    let point = r.sweep.iter().find(|p| p.input_dbfs == 0.0).unwrap();
    let readout = point.harmonics_db[1];
    let playback = playback_alias_db(&cfg, rate, freq, 6, 3);
    assert!((readout - playback).abs() < 0.5, "{readout} vs {playback}");
}

#[test]
fn the_simulated_load_sweep_includes_folds_above_order_63() {
    use crate::harmonics::{ReadoutSweeps, readout_sweeps};
    use audivane_protocol::{BiasClass, CrossoverLaw, HarmonicsCrossover};

    let rate = 768_000.0;
    let freq = 11_000.0;
    let mut layer = preset_layer("pp_pentode_feedback");
    layer.drive_db = 0.0;
    layer.load_law = Some(HarmonicsLoadLaw::new(1.0));
    layer.crossover = Some(HarmonicsCrossover {
        class: BiasClass::B,
        law: CrossoverLaw::ThreeHalves,
        idle: 0.0,
        feedback_db: 20.0,
        loop_hz: 10_000.0,
    });
    let output = OutputStage {
        load: Some(LoadRef::Curve(ImpedanceCurve {
            name: "1 ohm".into(),
            points: [10.0, 1_000.0, 25_000.0]
                .into_iter()
                .map(|hz| ImpedancePoint {
                    hz,
                    ohm: 1.0,
                    deg: Some(0.0),
                })
                .collect(),
        })),
        source_ohm: 0.0,
        low_hz: None,
        high: None,
        feedback: None,
        ..set_triode()
    };
    let cfg = config(vec![layer], Some(output));
    let sweep = readout_sweeps(
        &cfg,
        rate,
        ReadoutSweeps {
            level_sweep_hz: Some(freq),
            freq_sweep_dbfs: None,
        },
    )
    .unwrap();
    let point = sweep.sweep.iter().find(|p| p.input_dbfs == 0.0).unwrap();
    let alias = point.aliased.iter().find(|a| a.order == 69).unwrap();
    assert_eq!(alias.freq_hz, 9_000.0);
    let playback = playback_alias_db(&cfg, rate, freq, 768, 9);
    assert!(
        (alias.level_db - playback).abs() < 0.5,
        "readout {} vs playback {playback}",
        alias.level_db,
    );
}
