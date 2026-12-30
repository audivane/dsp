use super::*;
use audivane_protocol::{Band, EqProfile, FilterType};
use rustfft::FftPlanner;

fn band(kind: FilterType, freq_hz: f64, gain_db: f64, q: f64) -> Band {
    Band {
        kind,
        freq_hz,
        gain_db,
        q,
        enabled: true,
    }
}

use crate::math::db::magnitude_to_db;

#[test]
fn standard_filter_shapes() {
    let fs = 48_000.0;
    let f0 = 1000.0;
    let lp = Coeffs::design(&band(FilterType::LowPass, f0, 0.0, 1.0 / 2f64.sqrt()), fs);
    let hp = Coeffs::design(&band(FilterType::HighPass, f0, 0.0, 1.0 / 2f64.sqrt()), fs);
    assert!((magnitude_to_db(lp.response(f0, fs).norm()) + 3.010_299_956_639_812).abs() < 1e-9);
    assert!((magnitude_to_db(hp.response(f0, fs).norm()) + 3.010_299_956_639_812).abs() < 1e-9);
    assert!(magnitude_to_db(lp.response(0.0, fs).norm()).abs() < 1e-12);
    assert!(lp.response(fs / 2.0, fs).norm() < 1e-12);
    assert!(hp.response(0.0, fs).norm() < 1e-12);
    assert!(magnitude_to_db(hp.response(fs / 2.0, fs).norm()).abs() < 1e-12);

    let bp = Coeffs::design(&band(FilterType::BandPass, f0, 0.0, 4.0), fs);
    assert!(magnitude_to_db(bp.response(f0, fs).norm()).abs() < 1e-9);
    assert!(bp.response(0.0, fs).norm() < 1e-12);
    let notch = Coeffs::design(&band(FilterType::Notch, f0, 0.0, 4.0), fs);
    assert!(notch.response(f0, fs).norm() < 1e-12);
    assert!(magnitude_to_db(notch.response(100.0, fs).norm()).abs() < 0.01);

    let ap = Coeffs::design(&band(FilterType::AllPass, f0, 0.0, 2.0), fs);
    for f in [20.0, 100.0, 500.0, 1000.0, 5000.0, 20_000.0] {
        assert!((ap.response(f, fs).norm() - 1.0).abs() < 1e-12);
    }
}

/// Naive direct-form-I difference equation, used as the reference.
fn direct_form_i(c: &Coeffs, x: &[f64]) -> Vec<f64> {
    let mut y = vec![0.0; x.len()];
    let (mut x1, mut x2, mut y1, mut y2) = (0.0f64, 0.0f64, 0.0f64, 0.0f64);
    for (n, &xn) in x.iter().enumerate() {
        let yn = c.b0 * xn + c.b1 * x1 + c.b2 * x2 - c.a1 * y1 - c.a2 * y2;
        y[n] = yn;
        x2 = x1;
        x1 = xn;
        y2 = y1;
        y1 = yn;
    }
    y
}

#[test]
fn transposed_df2_matches_df1_at_extreme_low_frequency() {
    // 20 Hz, Q=10 at 768 kHz: the poles and zeros sit within ~1e-5 of the
    // unit circle and of each other.  TDF-II is not measurably worse than
    // Direct Form I in f64.
    let fs = 768_000.0;
    let b = band(FilterType::Peaking, 20.0, 12.0, 10.0);
    let c = Coeffs::design(&b, fs);
    assert!((magnitude_to_db(c.response(20.0, fs).norm()) - 12.0).abs() < 1e-9);

    let mut profile = EqProfile::default();
    profile.bands.push(b);
    let mut eq = Eq::new(&profile, fs, 1).unwrap();
    let n = 200_000;
    let mut impulse = vec![0.0; n];
    impulse[0] = 1.0;
    let reference = direct_form_i(&c, &impulse);
    let mut processed = impulse.clone();
    eq.process(&mut [&mut processed]);

    let peak = reference.iter().fold(0.0f64, |m, v| m.max(v.abs()));
    let worst = processed
        .iter()
        .zip(&reference)
        .map(|(a, b)| (a - b).abs())
        .fold(0.0, f64::max);
    // ~-225 dB relative to the impulse-response peak.
    assert!(worst / peak < 1e-10, "worst {worst:e}, peak {peak}");
}

#[test]
fn response_matches_fft_of_impulse_response() {
    let fs = 48_000.0;
    let mut profile = EqProfile {
        preamp_db: -3.0,
        ..Default::default()
    };
    profile
        .bands
        .push(band(FilterType::Peaking, 1000.0, 6.0, 2.0));
    profile.bands.push(band(
        FilterType::HighShelf,
        6000.0,
        -4.0,
        std::f64::consts::FRAC_1_SQRT_2,
    ));
    profile.bands.push(band(
        FilterType::LowShelf,
        100.0,
        3.0,
        std::f64::consts::FRAC_1_SQRT_2,
    ));

    let n = 16_384;
    let mut eq = Eq::new(&profile, fs, 1).unwrap();
    let mut impulse = vec![0.0; n];
    impulse[0] = 1.0;
    eq.process(&mut [&mut impulse]);

    let mut spectrum: Vec<Complex64> = impulse.iter().map(|&v| Complex64::new(v, 0.0)).collect();
    FftPlanner::new().plan_fft_forward(n).process(&mut spectrum);

    let mut worst: f64 = 0.0;
    for (k, &bin) in spectrum.iter().enumerate().take(n / 2).skip(1) {
        let f = k as f64 * fs / n as f64;
        let exact = eq.response(f);
        let diff = (bin - exact).norm() / exact.norm().max(1e-12);
        worst = worst.max(diff);
    }
    assert!(worst < 1e-6, "FFT/analytic mismatch {worst:e}");
}

#[test]
fn auto_preamp_tracks_largest_boost() {
    let fs = 48_000.0;
    // A +6 dB peak: the preamp should be about -6 dB.
    let mut profile = EqProfile {
        preamp_db: 0.0,
        ..Default::default()
    };
    profile
        .bands
        .push(band(FilterType::Peaking, 1000.0, 6.0, 2.0));
    let pre = Eq::auto_preamp_db(&profile, fs).unwrap();
    assert!((pre + 6.0).abs() < 0.02, "{pre}");

    // Narrow high-Q band: the grid must not miss the peak.
    let mut profile = EqProfile {
        preamp_db: 0.0,
        ..Default::default()
    };
    profile
        .bands
        .push(band(FilterType::Peaking, 3000.0, 10.0, 20.0));
    let pre = Eq::auto_preamp_db(&profile, fs).unwrap();
    assert!((pre + 10.0).abs() < 0.02, "{pre}");

    // The profile's own preamp is ignored.
    let mut profile = EqProfile {
        preamp_db: -12.0,
        ..Default::default()
    };
    profile
        .bands
        .push(band(FilterType::Peaking, 1000.0, 6.0, 1.0));
    assert!((Eq::auto_preamp_db(&profile, fs).unwrap() + 6.0).abs() < 0.02);

    // Cuts only: no attenuation needed.
    let mut profile = EqProfile {
        preamp_db: 0.0,
        ..Default::default()
    };
    profile
        .bands
        .push(band(FilterType::Peaking, 1000.0, -6.0, 1.0));
    assert_eq!(Eq::auto_preamp_db(&profile, fs).unwrap(), 0.0);

    // Disabled bands are ignored.
    let mut profile = EqProfile {
        preamp_db: 0.0,
        ..Default::default()
    };
    let mut b = band(FilterType::Peaking, 1000.0, 12.0, 1.0);
    b.enabled = false;
    profile.bands.push(b);
    assert_eq!(Eq::auto_preamp_db(&profile, fs).unwrap(), 0.0);

    assert_eq!(Eq::auto_preamp_db(&EqProfile::default(), fs).unwrap(), 0.0);
}

#[test]
fn disabled_sections_are_bit_identical_to_absent() {
    let fs = 48_000.0;
    let src: Vec<f64> = (0..256).map(|i| (i as f64 * 0.19).cos() * 0.4).collect();

    // Profile with all sections populated but disabled, leaving only global preamp.
    let with_disabled = EqProfile {
        name: "disabled".into(),
        preamp_db: -2.0,
        linked_enabled: false,
        bands: vec![band(FilterType::Peaking, 1000.0, 6.0, 1.5)],
        left: Some(audivane_protocol::ChannelEq {
            enabled: false,
            preamp_db: -4.0,
            bands: vec![band(FilterType::LowShelf, 120.0, 5.0, 0.7)],
        }),
        right: Some(audivane_protocol::ChannelEq {
            enabled: false,
            preamp_db: 3.0,
            bands: vec![band(FilterType::HighShelf, 6000.0, -4.0, 0.7)],
        }),
        ..Default::default()
    };
    let absent = EqProfile {
        name: "absent".into(),
        preamp_db: -2.0,
        ..Default::default()
    };

    let mut eq_dis = Eq::new(&with_disabled, fs, 3).unwrap();
    let mut eq_abs = Eq::new(&absent, fs, 3).unwrap();

    let mut d0 = src.clone();
    let mut d1 = src.clone();
    let mut d2 = src.clone();
    let mut a0 = src.clone();
    let mut a1 = src.clone();
    let mut a2 = src;
    eq_dis.process(&mut [&mut d0, &mut d1, &mut d2]);
    eq_abs.process(&mut [&mut a0, &mut a1, &mut a2]);
    assert_eq!(d0, a0);
    assert_eq!(d1, a1);
    assert_eq!(d2, a2);
}

#[test]
fn flat_tone_is_bit_identical_to_none() {
    let fs = 48_000.0;
    let src: Vec<f64> = (0..512).map(|i| (i as f64 * 0.23).sin() * 0.5).collect();
    let base = EqProfile {
        preamp_db: -1.5,
        bands: vec![band(FilterType::Peaking, 1000.0, 4.0, 1.2)],
        right: Some(audivane_protocol::ChannelEq {
            bands: vec![band(FilterType::LowShelf, 90.0, 2.0, 0.7)],
            ..Default::default()
        }),
        ..Default::default()
    };
    let flat = EqProfile {
        tone: Some(audivane_protocol::ToneConfig::default()),
        ..base.clone()
    };
    let run = |p: &EqProfile| {
        let mut eq = Eq::new(p, fs, 3).unwrap();
        let mut ch = [src.clone(), src.clone(), src.clone()];
        let [a, b, c] = &mut ch;
        eq.process(&mut [a, b, c]);
        ch
    };
    assert_eq!(run(&flat), run(&base));
    assert_eq!(
        Eq::auto_preamp_db(&flat, fs).unwrap(),
        Eq::auto_preamp_db(&base, fs).unwrap()
    );
}
