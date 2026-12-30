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

/// One extreme finite sample: the chain plays the next ordinary samples,
/// finite and at their level, with no reset.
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

#[cfg(target_arch = "x86_64")]
mod lanes;
