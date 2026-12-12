//! Tests of the clipping and crossover layer ([`super`]).

use super::*;
use crate::Stage;
use crate::harmonics::{Harmonics, HarmonicsAnalysisConfig, fitted_system};
use audivane_protocol::{
    BiasClass, ClipDevice, CrossoverLaw, HarmonicsClip, HarmonicsCrossover, HarmonicsLayer,
    harmonics_preset,
};
use std::f64::consts::PI;

fn preset_cheb(id: &str) -> ChebyshevLayer {
    match harmonics_preset(id).expect("preset").to_layer() {
        HarmonicsLayer::Chebyshev(l) => l,
        _ => panic!("{id} is not a Chebyshev preset"),
    }
}

fn stage(l: ChebyshevLayer) -> HarmonicsAnalysisConfig {
    HarmonicsAnalysisConfig {
        layers: vec![HarmonicsLayer::Chebyshev(l)],
        ..HarmonicsAnalysisConfig::from_preset("triode").unwrap()
    }
}

/// The stage's output for `input` (blocks of odd sizes).
fn run(cfg: &HarmonicsAnalysisConfig, rate: f64, input: &[f64]) -> (Vec<f64>, usize, f64) {
    let mut h = Harmonics::try_analysis(cfg, rate, 1).unwrap();
    let output = render(&mut h, input);
    (
        output,
        h.latency_frames(),
        crate::math::db::db_to_lin(h.peak_gain_db()),
    )
}

fn render(h: &mut Harmonics, input: &[f64]) -> Vec<f64> {
    let mut buf = input.to_vec();
    let mut i = 0;
    let mut b = 7;
    while i < buf.len() {
        let e = (i + b).min(buf.len());
        h.process(&mut [&mut buf[i..e]]);
        i = e;
        b = b % 509 + 13;
    }
    buf
}

fn tone(rate: f64, hz: f64, amp: f64, n: usize) -> Vec<f64> {
    (0..n)
        .map(|i| amp * (2.0 * PI * hz * i as f64 / rate).sin())
        .collect()
}

/// Harmonic amplitudes `[H1, …, H9]` of the last `n` samples of `y` for a
/// tone at `hz` (coherent: `n` holds whole cycles).
fn harmonics(y: &[f64], rate: f64, hz: f64, n: usize) -> [f64; 9] {
    let tail = &y[y.len() - n..];
    std::array::from_fn(|k| {
        let w = 2.0 * PI * hz * (k + 1) as f64 / rate;
        let (mut re, mut im) = (0.0, 0.0);
        for (i, &v) in tail.iter().enumerate() {
            re += v * (w * i as f64).cos();
            im += v * (w * i as f64).sin();
        }
        2.0 * (re * re + im * im).sqrt() / n as f64
    })
}

fn thd(h: &[f64; 9]) -> f64 {
    h[1..].iter().map(|v| v * v).sum::<f64>().sqrt() / h[0]
}

#[test]
fn clip_load_certificate_covers_the_h6_residual_at_shifted_bias() {
    use audivane_protocol::{HarmonicsBias, HarmonicsLoadLaw, HarmonicsLoadReference};

    let config = fitted_system("set_amp");
    let HarmonicsLayer::Chebyshev(mut layer) = config.layers[0].clone() else {
        panic!("SET layer must be Chebyshev");
    };
    layer.levels_db.fill(None);
    layer.levels_db[4] = Some(-40.0);
    layer.amount = 1.0;
    layer.bias = Some(HarmonicsBias::new(0.2, 5.0, 50.0));
    layer.sag = None;
    layer.shared_supply = None;
    layer.load_law = Some(HarmonicsLoadLaw {
        reference: Some(HarmonicsLoadReference::FlatNominal),
        ..HarmonicsLoadLaw::new(0.75)
    });
    let mut core =
        ClipCore::build_wired(&layer, 768_000.0, false, config.output_stage.as_ref()).unwrap();
    let front = core.front.as_ref().unwrap();
    assert!(front.emphasis.is_some());
    assert_eq!(front.floor, 1.0);

    let bias = 0.2;
    let drive = -0.7;
    assert!(front.b_max >= bias);
    let (rest, slope) = poly(&core.coef, bias);
    let residual = (poly(&core.coef, bias + drive).0 - rest - slope * drive).abs();
    assert!((residual / core.coef[6].abs() - 5.36256).abs() < 1e-10);

    let m = 1.0 - bias;
    let scale = crate::harmonics::layer::load::overdrive(core.gin * front.l1 / m).1;
    let with_law = core.certify(core.reach);
    core.front.as_mut().unwrap().emphasis = None;
    let allowance = with_law - core.certify(core.reach);
    assert!(
        allowance >= 2.0 * scale * residual,
        "load allowance {allowance}"
    );
}

#[test]
fn flat_load_clip_flushes_recursive_filter_state_at_block_end() {
    use audivane_protocol::{HarmonicsLoadLaw, HarmonicsLoadReference};

    let config = fitted_system("set_amp");
    let HarmonicsLayer::Chebyshev(mut layer) = config.layers[0].clone() else {
        panic!("SET power layer must be Chebyshev");
    };
    layer.load_law = Some(HarmonicsLoadLaw {
        reference: Some(HarmonicsLoadReference::FlatNominal),
        ..HarmonicsLoadLaw::new(0.75)
    });
    let core =
        ClipCore::build_wired(&layer, 768_000.0, true, config.output_stage.as_ref()).unwrap();
    let filter = core.front.as_ref().unwrap().emphasis.as_ref().unwrap();
    assert!(filter.poles() > 0);
    let mut state = ClipState::default();
    let recursive = filter.stride() - filter.poles()..filter.stride();
    state.emph[recursive.clone()].fill(f64::from_bits(1));
    state.emph[0] = 0.25;

    core.end_block(&mut state);

    assert!(state.emph[recursive].iter().all(|&sample| sample == 0.0));
    assert_eq!(state.emph[0], 0.25);
}

#[test]
fn just_past_the_edge_it_is_the_bank_layer() {
    // A hair above 0 dB the clip layer runs; a tone within full scale never
    // reaches past the edge, so it is the bank's curve (delayed by the
    // oversampling, its filters flat to 20 kHz).
    for id in ["se_triode_high_mu", "se_triode_low_mu", "pp_triode"] {
        let bank = stage(preset_cheb(id));
        let clip = stage(ChebyshevLayer {
            drive_db: 1e-9,
            ..preset_cheb(id)
        });
        for rate in [44_100.0, 96_000.0, 192_000.0] {
            let x = tone(rate, 997.0, 0.7, (rate * 0.2) as usize);
            let (a, la, _) = run(&bank, rate, &x);
            let (b, lb, _) = run(&clip, rate, &x);
            assert_eq!(la, 0);
            assert_eq!(lb, factor_latency(rate), "{id} at {rate}");
            let err = a[..a.len() - lb]
                .iter()
                .zip(&b[lb..])
                .skip((rate * 0.05) as usize)
                .fold(0.0f64, |m, (p, q)| m.max((p - q).abs()));
            assert!(err < 2e-5, "{id} at {rate}: {err}");
        }
    }
}

fn factor_latency(rate: f64) -> usize {
    Oversampler::new(rate).map_or(0, |o| o.k)
}

fn devices() -> Vec<(&'static str, ChebyshevLayer)> {
    let mut v = Vec::new();
    for (id, dev) in [
        ("se_triode_low_mu", ClipDevice::Triode),
        ("se_pentode", ClipDevice::Pentode),
        ("solid_state_feedback", ClipDevice::SolidState),
        ("pp_triode", ClipDevice::ClassD),
        ("se_triode_high_mu", ClipDevice::Generic),
    ] {
        let l = preset_cheb(id);
        v.push((
            id,
            ChebyshevLayer {
                clip: Some(HarmonicsClip::for_device(dev)),
                load_law: None,
                ..l
            },
        ));
    }
    v
}

#[test]
fn a_clipping_stage_stays_within_its_bound() {
    for rate in [44_100.0, 192_000.0] {
        let n = (rate * 0.05) as usize;
        let input: Vec<_> = (0..n)
            .map(|i| {
                let magnitude = if i < n / 4 { 0.2 } else { 1.0 };
                if (i / 37).is_multiple_of(2) {
                    magnitude
                } else {
                    -magnitude
                }
            })
            .collect();
        for (id, layer) in devices() {
            let cfg = stage(ChebyshevLayer {
                drive_db: 6.0,
                ..layer
            });
            let mut clipped_stage = Harmonics::try_analysis(&cfg, rate, 1).unwrap();
            assert!(clipped_stage.clips(), "{id} at {rate}");
            let output = render(&mut clipped_stage, &input);
            let bound = crate::math::db::db_to_lin(clipped_stage.peak_gain_db());
            assert!(
                output.iter().all(|v| v.is_finite() && v.abs() <= bound),
                "{id} at {rate}: output exceeded {bound}"
            );
            assert!(bound < 4.0, "{id} at {rate}: bound {bound}");
        }
    }
}

#[cfg(feature = "qualification")]
#[test]
fn qualification_clipping_bounds_across_drives_amounts_and_signals() {
    // Worst cases for a curve past its edge with memory: full-scale
    // squares, steps, alternating samples, noise, from below the edge to
    // the deepest drive, at the lowest and a high rate.
    let mut state = 0x1234_5678_u64;
    let mut noise = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state >> 11) as f64 / (1u64 << 53) as f64 * 2.0 - 1.0
    };
    for rate in [44_100.0, 192_000.0] {
        let n = (rate * 0.05) as usize;
        let inputs: Vec<Vec<f64>> = vec![
            (0..n)
                .map(|i| if (i / 37) % 2 == 0 { 1.0 } else { -1.0 })
                .collect(),
            (0..n)
                .map(|i| if i % 2 == 0 { 1.0 } else { -1.0 })
                .collect(),
            (0..n).map(|i| if i < n / 2 { 1.0 } else { -1.0 }).collect(),
            (0..n).map(|_| noise()).collect(),
            (0..n).map(|_| noise().signum()).collect(),
        ];
        for (id, l) in devices() {
            for drive in [-6.0, 6.0, 24.0] {
                for amount in [1.0, 0.4] {
                    let cfg = stage(ChebyshevLayer {
                        drive_db: drive,
                        amount,
                        ..l.clone()
                    });
                    for x in &inputs {
                        let (y, _, bound) = run(&cfg, rate, x);
                        let peak = y.iter().fold(0.0f64, |m, v| m.max(v.abs()));
                        assert!(
                            peak <= bound,
                            "{id} drive {drive} amount {amount} at {rate}: {peak} > {bound}"
                        );
                        assert!(bound < 4.0, "{id} drive {drive}: bound {bound}");
                    }
                }
            }
        }
    }
}

#[test]
fn non_finite_input_never_poisons_it() {
    for (_, l) in devices() {
        let cfg = stage(ChebyshevLayer {
            drive_db: 18.0,
            crossover: Some(HarmonicsCrossover {
                class: BiasClass::B,
                law: CrossoverLaw::Exponential,
                idle: 0.0,
                feedback_db: 30.0,
                loop_hz: 1000.0,
            }),
            ..l
        });
        let mut x = tone(48_000.0, 1000.0, 1.0, 4800);
        x[100] = f64::NAN;
        x[200] = f64::INFINITY;
        x[300] = f64::NEG_INFINITY;
        let (y, _, bound) = run(&cfg, 48_000.0, &x);
        assert!(y[400..].iter().all(|v| v.is_finite() && v.abs() <= bound));
    }
}

#[test]
fn distortion_rises_with_drive_and_the_peak_holds() {
    let rate = 96_000.0;
    let hz = 1000.0;
    let n = 9600;
    for (id, l) in devices() {
        let mut last = 0.0;
        let mut last_peak = f64::INFINITY;
        for drive in [-20.0, -10.0, 0.5, 6.0, 12.0, 18.0, 24.0] {
            let cfg = stage(ChebyshevLayer {
                drive_db: drive,
                ..l.clone()
            });
            let x = tone(rate, hz, 1.0, 3 * n);
            let (y, _, _) = run(&cfg, rate, &x);
            let h = harmonics(&y, rate, hz, n);
            let t = thd(&h);
            assert!(t > last, "{id}: THD {t} at {drive} dB after {last}");
            last = t;
            if drive > 0.0 {
                // The stage's output peak falls as the drive rises (the amp
                // clips at its limit, the volume after brings it back).
                let peak = y[2 * n..].iter().fold(0.0f64, |m, v| m.max(v.abs()));
                assert!(peak < last_peak * 1.001, "{id}: peak {peak} at {drive} dB");
                last_peak = peak;
            }
        }
    }
}

#[test]
fn a_triode_clips_softer_on_its_grid_current_side() {
    // Driven 12 dB past the edge, the grid-current half of a single-ended
    // triode rounds off, the cutoff half flattens: asymmetric, so H2 stays
    // strong; a solid-state stage clips both halves alike (odd orders).
    let rate = 96_000.0;
    let n = 9600;
    let x = tone(rate, 1000.0, 1.0, 3 * n);
    let at = |l: ChebyshevLayer| {
        let (y, _, _) = run(
            &stage(ChebyshevLayer {
                drive_db: 12.0,
                ..l
            }),
            rate,
            &x,
        );
        harmonics(&y, rate, 1000.0, n)
    };
    let tri = at(devices()[0].1.clone());
    let ss = at(devices()[2].1.clone());
    assert!(tri[1] / tri[0] > 0.03, "triode H2 {}", tri[1] / tri[0]);
    assert!(ss[1] / ss[0] < 0.01, "solid state H2 {}", ss[1] / ss[0]);
    assert!(ss[2] / ss[0] > 0.05, "solid state H3 {}", ss[2] / ss[0]);
}

fn crossover(class: BiasClass, law: CrossoverLaw, idle: f64, fb: f64) -> ChebyshevLayer {
    ChebyshevLayer {
        crossover: Some(HarmonicsCrossover {
            class,
            law,
            idle,
            feedback_db: fb,
            loop_hz: 1000.0,
        }),
        load_law: None,
        tilt: None,
        ..preset_cheb("pp_triode")
    }
}

#[test]
fn class_a_adds_no_crossover_and_ab_adds_it_at_low_level() {
    // Power laws past the overlap where both halves conduct (a square-law
    // pair is linear inside it: class A there); bipolar pairs at a low
    // level, where their gain dip at the crossing dominates.
    let rate = 96_000.0;
    let n = 9600;
    let thd_of = |l: ChebyshevLayer, amp: f64| {
        let x = tone(rate, 1000.0, amp, 3 * n);
        let (y, _, _) = run(&stage(l), rate, &x);
        thd(&harmonics(&y, rate, 1000.0, n))
    };
    let plain = ChebyshevLayer {
        load_law: None,
        ..preset_cheb("pp_triode")
    };
    for (law, amp) in [
        (CrossoverLaw::ThreeHalves, 0.3),
        (CrossoverLaw::Square, 0.3),
        (CrossoverLaw::Exponential, 0.03),
    ] {
        let base = thd_of(plain.clone(), amp);
        let a = thd_of(crossover(BiasClass::A, law, 0.5, 0.0), amp);
        assert!((a - base).abs() < 1e-9 * base.max(1e-12), "{a} vs {base}");
        let ab = thd_of(crossover(BiasClass::Ab, law, 0.2, 0.0), amp);
        let b = thd_of(crossover(BiasClass::B, law, 0.0, 0.0), amp);
        assert!(ab > 3.0 * base, "{law:?}: AB {ab} vs {base}");
        assert!(b > ab, "{law:?}: B {b} vs AB {ab}");
    }
}

/// A sag/bias layer and a load-following layer inside their edge keep
/// their crossover (integration item 6): its error beside their own core,
/// at low level where it dominates, as on a static layer.
#[test]
fn sag_and_load_layers_cross_over() {
    let rate = 96_000.0;
    let n = 9600;
    let thd_of = |cfg: &HarmonicsAnalysisConfig, amp: f64| {
        let x = tone(rate, 1000.0, amp, 3 * n);
        let (y, _, _) = run(cfg, rate, &x);
        thd(&harmonics(&y, rate, 1000.0, n))
    };
    let ab = crossover(BiasClass::Ab, CrossoverLaw::ThreeHalves, 0.2, 0.0);
    let plain = ChebyshevLayer {
        crossover: None,
        ..ab.clone()
    };
    let sag = |l: ChebyshevLayer| ChebyshevLayer {
        sag: Some(audivane_protocol::HarmonicsSag::new(2.0, 5.0, 50.0)),
        drive_db: -3.0,
        ..l
    };
    let (with, without) = (
        thd_of(&stage(sag(ab.clone())), 0.3),
        thd_of(&stage(sag(plain.clone())), 0.3),
    );
    assert!(with > 3.0 * without, "sag: {with} vs {without}");
    let load = |l: ChebyshevLayer| {
        let mut cfg = into_flat(system("pp_amp"), 8.0);
        cfg.layers = vec![HarmonicsLayer::Chebyshev(ChebyshevLayer {
            load_law: preset_cheb("pp_triode").load_law,
            drive_db: -3.0,
            ..l
        })];
        cfg
    };
    let (with, without) = (thd_of(&load(ab), 0.3), thd_of(&load(plain), 0.3));
    assert!(with > 3.0 * without, "load: {with} vs {without}");
}

#[test]
fn feedback_lowers_crossover_less_as_frequency_rises() {
    let rate = 192_000.0;
    let l = crossover(BiasClass::B, CrossoverLaw::Exponential, 0.0, 40.0);
    let at = |hz: f64| {
        let n = (rate / hz * 50.0).round() as usize;
        let x = tone(rate, hz, 0.1, 3 * n);
        let (y, _, _) = run(&stage(l.clone()), rate, &x);
        thd(&harmonics(&y, rate, hz, n))
    };
    let (lo, mid, hi) = (at(100.0), at(1000.0), at(10_000.0));
    assert!(mid > 2.0 * lo, "{lo} {mid}");
    assert!(hi > 4.0 * mid, "{mid} {hi}");
}

#[test]
fn blocking_shifts_the_bias_and_recovers() {
    // A burst 12 dB past the edge charges the coupling capacitor; a quiet
    // tone right after it shows the shift as extra even distortion, gone
    // once the grid leak has discharged it.
    let rate = 96_000.0;
    let l = ChebyshevLayer {
        drive_db: 12.0,
        ..devices()[0].1.clone()
    };
    let tau = l
        .clip
        .as_ref()
        .unwrap()
        .blocking
        .as_ref()
        .unwrap()
        .recover_ms
        * 1e-3;
    let burst = (0.2 * rate) as usize;
    let probe = 9600;
    let mut x = tone(rate, 1000.0, 1.0, burst);
    let quiet = tone(rate, 1000.0, 0.05, (10.0 * tau * rate) as usize + probe);
    x.extend_from_slice(&quiet);
    let (y, lat, _) = run(&stage(l.clone()), rate, &x);
    let h2 = |at: usize| {
        let seg = &y[at + lat..at + lat + probe];
        let h = harmonics(seg, rate, 1000.0, probe);
        h[1] / h[0]
    };
    let early = h2(burst);
    let late = h2(x.len() - probe - lat);
    assert!(early > 2.0 * late, "H2 right after {early}, later {late}");
}

fn system(id: &str) -> HarmonicsAnalysisConfig {
    fitted_system(id)
}

/// A series chain at the normalized input edge: the driver's output peaks past 1,
/// and the next layers continue their curves there (module docs of
/// `harmonics`, "Series edge"), so the high orders do not jump against
/// -0.1 dBFS (they did by about 30 dB with the excess passed at unity).
#[test]
fn a_series_chain_has_no_spectral_spike_at_the_normalized_edge() {
    let rate = 96_000.0;
    let n = 9_600;
    let at_edge = (0..4 * n)
        .map(|i| (2.0 * PI * 1000.0 * i as f64 / rate).cos())
        .collect::<Vec<_>>();
    let with = system("set_amp");
    for cfg in [
        with.clone(),
        HarmonicsAnalysisConfig {
            output_stage: None,
            ..with
        },
    ] {
        let prepared = Harmonics::try_analysis(&cfg, rate, 1).unwrap();
        let bound = crate::math::db::db_to_lin(prepared.peak_gain_db());
        let spectrum = |db: f64| {
            let amp = crate::math::db::db_to_lin(db);
            let x = at_edge.iter().map(|v| amp * v).collect::<Vec<_>>();
            let y = render(&mut prepared.clone(), &x);
            assert!(
                y.iter().all(|v| v.is_finite() && v.abs() <= bound),
                "the normalized edge stays within {bound}"
            );
            let h = harmonics(&y, rate, 1000.0, n);
            h.map(|v| 20.0 * (v / h[0]).log10())
        };
        let (below, at) = (spectrum(-0.1), spectrum(0.0));
        for k in 6..=8 {
            assert!(
                at[k] < -100.0 && at[k] < below[k] + 20.0,
                "H{}: {:.1} dBc at 0 dBFS, {:.1} at -0.1 (output stage: {})",
                k + 1,
                at[k],
                below[k],
                cfg.output_stage.is_some()
            );
        }
    }
}

/// A series chain driven past full scale: every layer reads its own curve
/// there (its polynomial to its edge, then its device's clip curve), so
/// the output saturates instead of growing with the input, within the
/// chain's certified reach.
#[test]
fn a_series_chain_clips_past_full_scale_within_its_reach() {
    let rate = 96_000.0;
    let mut cfg = system("set_amp");
    cfg.output_stage = None;
    cfg.layers.truncate(2);
    for l in &mut cfg.layers {
        if let HarmonicsLayer::Chebyshev(c) = l {
            c.load_law = None;
            c.clip = c.preset.as_deref().and_then(|id| preset_cheb(id).clip);
        }
    }
    let st = Harmonics::try_analysis(&cfg, rate, 1).unwrap();
    assert!(st.is_series());
    let bounds = st.peak_bounds();
    let input = (0..38_400)
        .map(|i| (2.0 * PI * 1000.0 * i as f64 / rate).cos())
        .collect::<Vec<_>>();
    let peaks = [1.5, 3.0, 6.0, 12.0].map(|amp| {
        let x = input.iter().map(|x| amp * x).collect::<Vec<_>>();
        let y = render(&mut st.clone(), &x);
        let peak = y.iter().fold(0.0f64, |m, v| m.max(v.abs()));
        let reach = crate::harmonics::peak_reach(&bounds, amp);
        assert!(
            peak.is_finite() && peak <= reach,
            "{amp}: peak {peak} over {reach}"
        );
        assert!(y.iter().all(|v| v.is_finite()), "{amp}");
        peak
    });
    // Inside the curves at 1.5 (both drives are below 0 dB, their edges past
    // full scale); saturating from there on.
    assert!(peaks[0] > 1.3, "{peaks:?}");
    assert!(
        peaks[3] < 1.2 * peaks[2] && peaks[3] < 0.3 * 12.0,
        "{peaks:?}"
    );
}

/// `set_amp`'s driver and power triode (no load law, transformer or output
/// stage: the circuit study's 8 ohm bench) with both drives raised by `x`
/// dB: the amp driven `x` dB past 0 dBFS.
fn set_amp_bench(x: f64) -> HarmonicsAnalysisConfig {
    bench("set_amp", 2, x)
}

/// System `id`'s first `n` layers on the circuit's resistive bench (no load
/// law or output stage), every drive raised by `x` dB.
fn bench(id: &str, n: usize, x: f64) -> HarmonicsAnalysisConfig {
    let mut cfg = system(id);
    cfg.output_stage = None;
    cfg.layers.truncate(n);
    for l in &mut cfg.layers {
        if let HarmonicsLayer::Chebyshev(c) = l {
            c.load_law = None;
            c.drive_db += x;
            if c.clip.is_none() {
                c.clip = c.preset.as_deref().and_then(|id| preset_cheb(id).clip);
            }
        }
    }
    cfg
}

/// The fundamental's gain of `cfg` at 1 kHz for amplitude `amp` (settled),
/// and the output's peak.
fn gain_and_peak(cfg: &HarmonicsAnalysisConfig, rate: f64, amp: f64) -> (f64, f64, [f64; 9]) {
    let n = (rate / 10.0) as usize;
    let x: Vec<f64> = (0..6 * n)
        .map(|i| amp * (2.0 * PI * 1000.0 * i as f64 / rate).cos())
        .collect();
    let (y, _, _) = run(cfg, rate, &x);
    let h = harmonics(&y, rate, 1000.0, n);
    let peak = y[y.len() - n..].iter().fold(0.0f64, |m, v| m.max(v.abs()));
    (h[0] / amp, peak, h)
}

/// `cfg`'s gain, dB, for a -32 dB tone `ms` after a 300 ms full-level
/// burst (the circuit study's +12 dBFS burst on -20 dBFS), against the
/// same tone settled.
fn after_burst(cfg: &HarmonicsAnalysisConfig, rate: f64, ms: &[f64]) -> Vec<f64> {
    let probe = crate::math::db::db_to_lin(-32.0);
    let burst = (0.3 * rate) as usize;
    let tail = (0.4 * rate) as usize;
    let x: Vec<f64> = (0..burst + tail)
        .map(|i| {
            let a = if i < burst { 1.0 } else { probe };
            a * (2.0 * PI * 1000.0 * i as f64 / rate).cos()
        })
        .collect();
    let (y, lat, _) = run(cfg, rate, &x);
    let (g_ref, _, _) = gain_and_peak(cfg, rate, probe);
    ms.iter()
        .map(|ms| {
            let at = burst + lat + (ms * 1e-3 * rate) as usize;
            let w = (rate / 1000.0) as usize * 2;
            let seg = &y[at - w / 2..at + w / 2];
            let (mut re, mut im) = (0.0, 0.0);
            for (i, &v) in seg.iter().enumerate() {
                let ph = 2.0 * PI * 1000.0 * (at - w / 2 + i - lat) as f64 / rate;
                re += v * ph.cos();
                im += v * ph.sin();
            }
            let a = 2.0 * (re * re + im * im).sqrt() / w as f64;
            20.0 * (a / probe / g_ref).log10()
        })
        .collect()
}

/// The single-ended amp's power triode, blocked by a burst, runs on curves
/// around its shifted operating point: cut off right after the burst, the
/// circuit study's compression while it lasts (load line following the
/// transformer's current), back in step with the circuit as it recovers.
#[test]
fn set_amp_blocks_like_its_circuit() {
    let rate = 48_000.0;
    let ms = [10.0, 30.0, 100.0];
    let g = after_burst(&set_amp_bench(12.0), rate, &ms);
    println!("after the burst {g:.2?} (circuit -18.6, -8.1, -0.86)");
    assert!(g[0] < -15.0, "10 ms after: {:.2} dB", g[0]);
    assert!((g[1] + 8.1).abs() < 2.0, "30 ms after: {:.2} dB", g[1]);
    assert!((g[2] + 0.86).abs() < 0.5, "100 ms after: {:.2} dB", g[2]);
    for (x, circuit) in [(8.0, -1.97), (10.0, -4.15), (12.0, -6.41)] {
        let cfg = set_amp_bench(x);
        let (g0, _, _) = gain_and_peak(&cfg, rate, 1e-3);
        let (g, _, _) = gain_and_peak(&cfg, rate, 1.0);
        let c = 20.0 * (g / g0).log10();
        println!("+{x} dBFS: compression {c:.2} dB (circuit {circuit})");
        assert!((c - circuit).abs() < 1.25, "+{x}: {c:.2} dB");
    }
}

/// One extreme finite sample (review finding 5): the chain plays the next
/// ordinary samples, finite and at their level, with no reset.
#[test]
fn an_extreme_sample_does_not_silence_the_chain() {
    let rate = 48_000.0;
    for id in ["set_amp", "class_a_ss_amp", "pp_amp"] {
        let cfg = system(id);
        let mut st = Harmonics::try_analysis(&cfg, rate, 1).unwrap();
        for big in [1e308, -1e308, f64::MAX, 1e200] {
            let mut x = vec![0.0; 4800];
            x[10] = big;
            for (i, v) in x.iter_mut().enumerate().skip(11) {
                *v = 0.3 * (2.0 * PI * 1000.0 * i as f64 / rate).sin();
            }
            st.process(&mut [&mut x]);
            let bad: Vec<usize> = (0..x.len()).filter(|&i| !x[i].is_finite()).collect();
            assert!(
                bad.is_empty(),
                "{id} {big:e}: not finite at {:?} of {}",
                &bad[..bad.len().min(5)],
                bad.len()
            );
            // The next ordinary samples play (from the second millisecond on,
            // past the oversampling's latency and the DC blockers' first step).
            let tail = &x[11 + 96..];
            let rms = (tail.iter().map(|v| v * v).sum::<f64>() / tail.len() as f64).sqrt();
            assert!(rms > 0.15, "{id} {big}: rms {rms} after the extreme sample");
        }
    }
}

/// A full-wet clipping layer driven past full scale (review finding 1):
/// its output is the held wet curve plus only the configured dry fraction,
/// never the excess input at unity, alone and in series.
#[test]
fn full_wet_clipping_holds_past_full_scale() {
    let rate = 48_000.0;
    for amount in [1.0, 0.5] {
        let l = ChebyshevLayer {
            drive_db: 24.0,
            amount,
            ..preset_cheb("class_d")
        };
        let alone = stage(l.clone());
        let mut chain = alone.clone();
        chain.layers.insert(
            0,
            HarmonicsLayer::Chebyshev(preset_cheb("se_triode_driver")),
        );
        for cfg in [alone, chain] {
            let st = Harmonics::try_analysis(&cfg, rate, 1).unwrap();
            let mut at = Vec::new();
            for level in [1.0, 2.0, 8.0] {
                // A constant input after a ramp up (the DC blockers settle on
                // the wet part; the dry part is DC itself).
                let x: Vec<f64> = (0..4800)
                    .map(|i| level * (i as f64 / 480.0).min(1.0))
                    .collect();
                let (y, _, _) = run(&cfg, rate, &x);
                let peak = y.iter().fold(0.0f64, |m, v| m.max(v.abs()));
                let reach = crate::harmonics::peak_reach(&st.peak_bounds(), level);
                assert!(peak <= reach, "{amount} {level}: peak {peak} over {reach}");
                at.push(peak);
            }
            println!(
                "amount {amount}, {} layers: peaks at 1/2/8 {at:?}",
                cfg.layers.len()
            );
            // Growth with the input is only the dry fraction's.
            let growth = (at[2] - at[1]) / 6.0;
            assert!(
                growth <= (1.0 - amount) + 0.02,
                "amount {amount}: grows {growth} per unit ({at:?})"
            );
        }
    }
}

/// A clipping layer takes the stage's whole input, so its bound covers
/// the curve's whole range past full scale: a full-wet clipper just past
/// its edge, at 384 kHz (no oversampling) and 48 kHz, stays within the
/// stage's reported reach for sines over full scale.
#[test]
fn clipping_past_full_scale_stays_within_its_bound() {
    for rate in [384_000.0, 48_000.0] {
        for (id, clip) in [
            ("se_triode_driver", None),
            ("class_d", preset_cheb("class_d").clip),
            ("se_triode_low_mu", preset_cheb("se_triode_low_mu").clip),
        ] {
            for drive_db in [0.1, 6.0] {
                let cfg = stage(ChebyshevLayer {
                    drive_db,
                    amount: 1.0,
                    clip: clip.clone(),
                    ..preset_cheb(id)
                });
                let st = Harmonics::try_analysis(&cfg, rate, 1).unwrap();
                for level in [1.25, 2.0, 8.0] {
                    let x = tone(rate, 1000.0, level, (rate / 10.0) as usize);
                    let (y, _, _) = run(&cfg, rate, &x);
                    let peak = y.iter().fold(0.0f64, |m, v| m.max(v.abs()));
                    let reach = crate::harmonics::peak_reach(&st.peak_bounds(), level);
                    println!(
                        "{id} +{drive_db} dB at {rate}, {level}: peak {peak:.5}, reach {reach:.5}"
                    );
                    assert!(
                        peak <= reach,
                        "{id} +{drive_db} dB at {rate}: peak {peak} over {reach} ({level})"
                    );
                }
            }
        }
    }
}

/// A balanced push-pull pair with blocking (review finding 3): each half's
/// coupling capacitor charges on its own half-cycle, so the pair stays odd
/// (no H2 beyond the floor) while the blocking still lowers the gain of a
/// quiet tone right after a burst.
#[test]
fn a_push_pull_pair_blocks_symmetrically() {
    let rate = 96_000.0;
    for id in ["pp_triode", "pp_pentode_feedback"] {
        let l = ChebyshevLayer {
            drive_db: 12.0,
            crossover: None,
            ..preset_cheb(id)
        };
        assert!(l.clip.as_ref().unwrap().blocking.is_some());
        let cfg = stage(l.clone());
        let n = 9600;
        let x = tone(rate, 1000.0, 1.0, 6 * n);
        let (y, _, _) = run(&cfg, rate, &x);
        let h = harmonics(&y, rate, 1000.0, n);
        let h2 = 20.0 * (h[1] / h[0]).log10();
        // The same pair without blocking: its own mismatch's H2.
        let mut plain = l.clone();
        plain.clip.as_mut().unwrap().blocking = None;
        let (y0, _, _) = run(&stage(plain), rate, &x);
        let h0 = harmonics(&y0, rate, 1000.0, n);
        let h2_plain = 20.0 * (h0[1] / h0[0]).log10();
        println!(
            "{id}: H2 {h2:.1} dBc (without blocking {h2_plain:.1}), H3 {:.1}",
            20.0 * (h[2] / h[0]).log10()
        );
        assert!(
            h2 < -80.0 || h2 < h2_plain + 1.0,
            "{id}: H2 {h2:.1} dBc, {h2_plain:.1} without blocking"
        );
        // The blocking itself: a quiet tone after a burst plays lower than
        // at rest.
        let burst = (0.3 * rate) as usize;
        let mut x = tone(rate, 1000.0, 1.0, burst);
        x.extend(tone(rate, 1000.0, 0.05, n));
        let (y, lat, _) = run(&cfg, rate, &x);
        let (rest, _, _) = run(&cfg, rate, &tone(rate, 1000.0, 0.05, burst + n));
        let level = |y: &[f64]| {
            let seg = &y[burst + lat + 96..burst + lat + 96 + 960];
            (seg.iter().map(|v| v * v).sum::<f64>() / seg.len() as f64).sqrt()
        };
        let dip = 20.0 * (level(&y) / level(&rest)).log10();
        println!("{id}: gain 1 ms after the burst {dip:.2} dB");
        assert!(dip < -0.5, "{id}: {dip} dB");
    }
}

/// A clipping layer's readouts at a high rate (review finding 6): the
/// frequency sweep simulates at the output rate, so a full-scale 20 kHz
/// tone reads what playback makes (a 96 kHz copy missed its folding).
#[test]
fn high_rate_clipping_sweeps_read_playback() {
    let rate = 384_000.0;
    let l = ChebyshevLayer {
        drive_db: 24.0,
        ..preset_cheb("class_d")
    };
    let cfg = stage(l);
    let r = crate::harmonics::readout(&cfg, rate, true).unwrap();
    let p = r
        .freq_sweep
        .iter()
        .filter(|p| p.input_dbfs == 0.0)
        .min_by(|a, b| {
            (a.freq_hz - 20_000.0)
                .abs()
                .total_cmp(&(b.freq_hz - 20_000.0).abs())
        })
        .expect("a full-scale point near 20 kHz");
    // Playback of the same tone, whole cycles.
    let n = (rate / p.freq_hz * 200.0).round() as usize;
    let x: Vec<f64> = (0..4 * n)
        .map(|i| (2.0 * PI * p.freq_hz * i as f64 / rate).cos())
        .collect();
    let (y, _, _) = run(&cfg, rate, &x);
    let h = harmonics(&y, rate, p.freq_hz, n);
    let played = 20.0 * (h[2] / h[0]).log10();
    let read = p.harmonics_db[1];
    println!(
        "{} Hz: playback H3 {played:.2} dBc, sweep {read:.2}",
        p.freq_hz
    );
    assert!(
        (played - read).abs() < 0.5,
        "playback {played:.2}, sweep {read:.2}"
    );
}

/// A system with every Chebyshev drive raised by `x` dB (the volume turned
/// up past where the system's 0 dBFS sits), output stage and load laws on.
fn system_driven(id: &str, x: f64) -> HarmonicsAnalysisConfig {
    let mut cfg = system(id);
    cfg.drive_follows_volume = None;
    let nosag = std::env::var_os("NOSAG").is_some();
    for l in &mut cfg.layers {
        if let HarmonicsLayer::Chebyshev(c) = l {
            if nosag {
                c.sag = None;
            }
            c.drive_db = (c.drive_db + x).min(audivane_protocol::HARMONICS_MAX_DRIVE_DB);
        }
    }
    cfg
}

/// `id`'s output stage into a flat load of `ohm`.
fn into_flat(mut cfg: HarmonicsAnalysisConfig, ohm: f64) -> HarmonicsAnalysisConfig {
    use audivane_protocol::output_stage::{ImpedanceCurve, ImpedancePoint, LoadRef};
    let o = cfg.output_stage.as_mut().expect("an output stage");
    o.load = Some(LoadRef::Curve(ImpedanceCurve {
        name: format!("{ohm} ohm"),
        points: [20.0, 1000.0, 20_000.0]
            .map(|hz| ImpedancePoint { hz, ohm, deg: None })
            .to_vec(),
    }));
    cfg
}

/// Past its edge a load-following layer clips where its load puts it
/// (integration item 3): the class A MOSFET follower (its sink limit
/// `I_q R`) into 4 ohm off an 8 ohm tap clips about one load's worth
/// earlier than into 8 ohm, and both clip with their H2 (the sink side
/// first), as the reference does. Sag on a driven layer compresses more
/// than without it.
#[test]
fn a_load_following_layer_clips_where_its_load_puts_it() {
    let rate = 48_000.0;
    let at = |ohm: f64, x: f64| {
        let mut cfg = into_flat(system("class_a_ss_amp"), ohm);
        cfg.layers.remove(0);
        if let HarmonicsLayer::Chebyshev(c) = &mut cfg.layers[0] {
            c.drive_db = x;
        }
        let (g0, _, _) = gain_and_peak(&cfg, rate, 1e-3);
        let (g, _, h) = gain_and_peak(&cfg, rate, 1.0);
        (20.0 * (g / g0).log10(), 20.0 * (h[1] / h[0]).log10())
    };
    // The drive where each first compresses by 0.5 dB.
    let onset = |ohm: f64| {
        let mut x = 0.0;
        while x < 18.0 && at(ohm, x).0 > -0.5 {
            x += 0.5;
        }
        x
    };
    let (o8, o4) = (onset(8.0), onset(4.0));
    println!("0.5 dB compression at +{o8} dB into 8 ohm, +{o4} into 4 ohm");
    assert!(o8 - o4 >= 3.0, "4 ohm clips at +{o4}, 8 ohm at +{o8}");
    let (c, h2) = at(8.0, o8 + 3.0);
    println!("8 ohm, 3 dB past: {c:.2} dB, H2 {h2:.1} dBc");
    assert!(h2 > -30.0, "the follower clips one-sided: H2 {h2:.1}");
    // Sag on a driven layer: the rail falls with the current it draws.
    let driven = |sag: bool| {
        let mut cfg = system_driven("pp_amp", 10.0);
        if !sag {
            for l in &mut cfg.layers {
                if let HarmonicsLayer::Chebyshev(c) = l {
                    c.sag = None;
                }
            }
        }
        let (g0, _, _) = gain_and_peak(&cfg, rate, 1e-3);
        let (g, _, _) = gain_and_peak(&cfg, rate, 1.0);
        20.0 * (g / g0).log10()
    };
    let (with, without) = (driven(true), driven(false));
    println!("pp_amp +10 dB: {with:.2} dB with sag, {without:.2} without");
    assert!(with < without - 0.3, "sag {with:.2} vs {without:.2}");
}

/// A tilted layer driven past its edge keeps its tilt on its distortion
/// (integration item 6): just past the edge, a quiet tone's H3 at 5 kHz
/// against 1 kHz rises as the same layer's inside the edge does (the
/// feedback presets' loop gain falling), and clipped hard the tilt never
/// boosts the clipped wave (its peak stays within the bound, H3 below the
/// fundamental).
#[test]
fn a_driven_layer_keeps_its_tilt() {
    let rate = 96_000.0;
    let l = preset_cheb("solid_state_feedback");
    assert!(l.tilt.is_some());
    let h3 = |drive_db: f64, f: f64, amp: f64| {
        let cfg = stage(ChebyshevLayer {
            drive_db,
            crossover: None,
            ..l.clone()
        });
        let n = (rate / 10.0) as usize;
        let x = tone(rate, f, amp, 6 * n);
        let (y, _, bound) = run(&cfg, rate, &x);
        let peak = y.iter().fold(0.0f64, |m, v| m.max(v.abs()));
        assert!(
            peak <= bound,
            "{drive_db} dB, {f} Hz: peak {peak} over {bound}"
        );
        let h = harmonics(&y, rate, f, n);
        20.0 * (h[2] / h[0]).log10()
    };
    // At 5 kHz (H3 at 15 kHz, where the bank's 96 kHz shelf is not yet
    // bent by its warp; the core's runs oversampled).
    let inside = h3(0.0, 5000.0, 0.3) - h3(0.0, 1000.0, 0.3);
    let past = h3(0.1, 5000.0, 0.3) - h3(0.1, 1000.0, 0.3);
    println!("H3 rise 1 kHz to 5 kHz: {inside:.2} dB inside the edge, {past:.2} driven");
    assert!(inside > 6.0 && (past - inside).abs() < 1.5);
    let hard = h3(18.0, 10_000.0, 1.0);
    println!("+18 dB at 10 kHz: H3 {hard:.1} dBc");
    assert!(hard < 0.0);
}

#[test]
fn even_tilt_in_a_followed_clip_core_obeys_dc_block() {
    use audivane_protocol::{DriveFollow, HarmonicsTilt, TiltShelf};

    let rate = 48_000.0;
    let mut cfg = stage(ChebyshevLayer {
        drive_db: -3.0,
        levels_db: [Some(-25.0), None, None, None, None, None, None, None],
        amount: 1.0,
        tilt: Some(Box::new(HarmonicsTilt {
            low: TiltShelf::new(100.0, 12.0),
            low_even: true,
            ..HarmonicsTilt::default()
        })),
        ..preset_cheb("se_triode_high_mu")
    });
    cfg.drive_follows_volume = Some(DriveFollow::new(-20.0));
    let x = tone(rate, 1000.0, 0.9, 48_000);
    for dc_block in [false, true] {
        cfg.dc_block = dc_block;
        let (y, latency, _) = run(&cfg, rate, &x);
        assert_eq!(latency, factor_latency(rate));
        let tail = &y[24_000..];
        let mean = tail.iter().sum::<f64>() / tail.len() as f64;
        if dc_block {
            assert!(mean.abs() < 1e-6, "mean with DC block: {mean}");
        } else {
            assert!(mean.abs() > 1e-2, "mean without DC block: {mean}");
        }
    }
}

#[test]
fn a_followed_clip_core_keeps_its_filter_tail_at_the_original_gain() {
    use audivane_protocol::DriveFollow;

    let rate = 48_000.0;
    let mut cfg = stage(preset_cheb("se_triode_high_mu"));
    cfg.dc_block = true;
    cfg.drive_follows_volume = Some(DriveFollow::new(-20.0));
    let mut held = Harmonics::try_analysis(&cfg, rate, 1).unwrap();
    held.set_master_volume_db(0.0);
    let mut burst = tone(rate, 80.0, 0.95, 24_000);
    held.process(&mut [&mut burst]);
    let mut dropped = held.clone();
    dropped.set_master_volume_db(-20.0);

    let mut quiet_held = vec![0.0; 4_800];
    let mut quiet_dropped = quiet_held.clone();
    for (a, b) in quiet_held
        .chunks_mut(240)
        .zip(quiet_dropped.chunks_mut(240))
    {
        held.process(&mut [a]);
        dropped.process(&mut [b]);
    }
    // The single layer isolates its blocker from tails fed by other
    // devices. Compare after the follow ramp and FIR history have cleared.
    let tail_peak = |x: &[f64]| x[1_920..].iter().map(|v| v.abs()).fold(0.0, f64::max);
    let at_held_drive = tail_peak(&quiet_held);
    let at_lower_drive = tail_peak(&quiet_dropped);
    assert!(at_held_drive > 1e-4, "held tail: {at_held_drive}");
    assert!(
        (at_lower_drive - at_held_drive).abs() < 1e-5,
        "tail at lower drive: {at_lower_drive}, held: {at_held_drive}"
    );
}

#[test]
fn crossover_preserves_a_series_bank_layers_clipping() {
    use audivane_protocol::{
        HARMONICS_LINE_PEAK_V, HarmonicsConfig, HarmonicsDevice, HarmonicsDeviceKind,
        HarmonicsInputJack,
    };

    // A driven series curve inside one amplifier gets its own clipping edge.
    let mut driver = preset_cheb("triode");
    driver.levels_db.fill(None);
    driver.clip = None;
    let mut layers = vec![HarmonicsLayer::Chebyshev(driver)];
    layers.extend(crate::harmonics::preamp_power_curves());
    let cfg = HarmonicsConfig::linear(
        vec![HarmonicsDevice::fitted_line("amp", layers)],
        HarmonicsInputJack::line(),
        HARMONICS_LINE_PEAK_V,
    );
    let rate = 48_000.0;
    let mut without_crossing = cfg.clone();
    let HarmonicsDeviceKind::Amplifier(amp) = &mut without_crossing.devices[1].kind else {
        panic!("expected the fitted amplifier");
    };
    let HarmonicsLayer::Chebyshev(power) = &mut amp.approximation.as_mut().unwrap().layers[1]
    else {
        panic!("expected the solid-state power stage");
    };
    assert!(power.crossover.take().is_some());

    let x = tone(rate, 1000.0, 2.0, 12_000);
    let third = |cfg: &HarmonicsConfig| {
        let mut stage = Harmonics::try_new(cfg, rate, 1).unwrap();
        let mut y = x.clone();
        stage.process(&mut [&mut y]);
        let h = harmonics(&y, rate, 1000.0, 6_000);
        crate::math::db::lin_to_db(h[2] / h[0])
    };
    let with = third(&cfg);
    let without = third(&without_crossing);
    assert!(with > -32.0, "H3 with crossover: {with:.1} dBc");
    assert!(
        (with - without).abs() < 1.0,
        "H3 with and without crossover: {with:.1}/{without:.1} dBc"
    );
}
