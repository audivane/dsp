use super::*;
use crate::Stage;
use crate::harmonics::{Harmonics, HarmonicsAnalysisConfig, HarmonicsError};

use audivane_protocol::HarmonicsLayer;

/// A lone flux layer of `cfg` in the harmonics stage (as the layer
/// ships), with its core for the core's own numbers.
#[derive(Clone)]
struct Lone {
    stage: Harmonics,
    core: HeadCore,
    enabled: bool,
    state: Vec<HeadState>,
}

/// The harmonics config with `cfg` as its only layer.
fn lone_config(cfg: &FluxConfig) -> HarmonicsAnalysisConfig {
    HarmonicsAnalysisConfig {
        enabled: true,
        layers: vec![HarmonicsLayer::Flux(FluxLayer {
            calibration_thd: false,
            enabled: cfg.enabled,
            preset: None,
            corner_hz: cfg.corner_hz,
            max_boost_db: cfg.max_boost_db,
            target_h3_db: cfg.target_h3_db,
            calibration_hz: cfg.calibration_hz,
            calibration_level_db: cfg.calibration_level_db,
            transformer: cfg.transformer,
            follow_output: None,
        })],
        ..Default::default()
    }
}

impl Lone {
    fn try_new(cfg: &FluxConfig, rate: f64, channels: usize) -> Result<Self, HarmonicsError> {
        let stage = Harmonics::try_analysis(&lone_config(cfg), rate, channels)?;
        let core = if cfg.enabled {
            HeadCore::try_new(cfg, rate).map_err(|e| HarmonicsError::Flux(0, e))?
        } else {
            HeadCore::OFF
        };
        Ok(Self {
            stage,
            core,
            enabled: cfg.enabled,
            state: vec![HeadState::default(); channels],
        })
    }

    fn process(&mut self, chans: &mut [&mut [f64]]) {
        self.stage.process(chans);
    }

    /// The core's certified peak bound (1 when disabled).
    fn peak_bound(&self) -> f64 {
        if self.enabled {
            self.core.peak_bound()
        } else {
            1.0
        }
    }

    fn peak_gain_db(&self) -> f64 {
        self.stage.peak_gain_db()
    }

    fn small_signal_gain_db(&self) -> f64 {
        self.stage.small_signal_gain_db()
    }

    fn loudness_change_db(cfg: &FluxConfig) -> Result<f64, HarmonicsError> {
        Harmonics::analysis_loudness_change_db(&lone_config(cfg))
    }
}

struct Measured {
    /// `[DC, H1, H2, H3, H4, H5]` linear amplitudes.
    amp: [f64; 6],
    peak: f64,
}

impl Measured {
    fn dbc(&self, k: usize) -> f64 {
        lin_to_db(self.amp[k] / self.amp[1])
    }
}

/// Measure a coherent sine at `target_hz` (exact to `< 0.002 Hz`) at peak
/// amplitude `amp` after `settle_s` seconds of settling, processing in
/// varying odd block sizes.
fn measure_sine(cfg: &FluxConfig, rate: f64, target_hz: f64, amp: f64, settle_s: f64) -> Measured {
    let mut stage = Lone::try_new(cfg, rate, 1).unwrap();
    let settle = (rate * settle_s).ceil() as usize;
    // Pick an integer number of cycles spanning >= 0.5 s (and >= 10 cycles)
    // so the coherent bin frequency is within < 0.002 Hz of `target_hz`
    // (and exact for integer Hz at 44.1 / 48 / 192 / 768 kHz).
    let cycles = (target_hz * 0.5).round().max(10.0) as usize;
    let n = ((cycles as f64) * rate / target_hz).round() as usize;
    let f = cycles as f64 * rate / n as f64;
    let mut buf: Vec<f64> = (0..settle + n)
        .map(|i| amp * (2.0 * PI * f * i as f64 / rate).cos())
        .collect();
    let mut i = 0;
    let mut b = 1;
    while i < buf.len() {
        let e = (i + b).min(buf.len());
        stage.process(&mut [&mut buf[i..e]]);
        i = e;
        b = b % 1021 + 31;
    }
    let tail = &buf[settle..];
    let peak = tail.iter().fold(0.0_f64, |m, x| m.max(x.abs()));
    // Exact coherent DFT at bins `k * cycles` for k = 0..6.
    let mut out = [0.0; 6];
    out[0] = tail.iter().sum::<f64>().abs() / n as f64;
    for (k, slot) in out.iter_mut().enumerate().skip(1) {
        let bin = cycles * k;
        if bin * 2 < n {
            let w = 2.0 * PI * bin as f64 / n as f64;
            let (mut re, mut im) = (0.0, 0.0);
            for (idx, &s) in tail.iter().enumerate() {
                let (sin_a, cos_a) = (w * idx as f64).sin_cos();
                re += s * cos_a;
                im -= s * sin_a;
            }
            *slot = 2.0 * re.hypot(im) / n as f64;
        }
    }
    Measured { amp: out, peak }
}

#[test]
fn shelf_and_inverse_cancel_to_machine_precision() {
    for rate in [44_100.0, 192_000.0, 768_000.0] {
        for (fc, boost) in [(20.0, 30.0), (100.0, 24.0), (500.0, 12.0), (100.0, 0.0)] {
            let (pre, de) = FirstOrder::leaky_integrator_pair(fc, boost, rate);
            for f in [0.0, 10.0, 40.0, fc, 1000.0, 10_000.0, 0.45 * rate] {
                let prod = pre.response(f, rate) * de.response(f, rate);
                assert!(
                    (prod - Complex64::new(1.0, 0.0)).norm() < 1e-11,
                    "rate={rate} fc={fc} boost={boost} f={f}: prod={prod}"
                );
            }
            let dc_p = pre.response(0.0, rate).norm();
            let want_g = db_to_lin(boost);
            assert!(
                (dc_p - want_g).abs() < 1e-9 * want_g,
                "DC gain {dc_p} vs {want_g}"
            );
        }
    }
}

#[test]
fn calibration_h3_matches_target_within_0_1_db() {
    let cases = [
        (44_100.0, 100.0, 24.0, 40.0, -40.0),
        (48_000.0, 100.0, 24.0, 40.0, -30.0),
        (48_000.0, 200.0, 30.0, 40.0, -40.0),
        (48_000.0, 100.0, 0.0, 40.0, -40.0),
        (192_000.0, 80.0, 18.0, 20.0, -50.0),
        (192_000.0, 150.0, 24.0, 50.0, -20.0),
        (768_000.0, 100.0, 24.0, 40.0, -40.0),
    ];
    for (rate, corner_hz, max_boost_db, calibration_hz, target_h3_db) in cases {
        let cfg = FluxConfig {
            calibration_thd: false,
            calibration_level_db: 0.0,
            transformer: None,
            enabled: true,
            corner_hz,
            max_boost_db,
            target_h3_db,
            calibration_hz,
        };
        let m = measure_sine(&cfg, rate, calibration_hz, 1.0, 0.6);
        let h3 = m.dbc(3);
        assert!(
            (h3 - target_h3_db).abs() < 0.1,
            "rate={rate} fc={corner_hz} boost={max_boost_db} cal={calibration_hz} target={target_h3_db}: got H3={h3:.4} dBc"
        );
        // Odd saturator: even harmonics and DC must stay at numerical noise floor.
        assert!(
            m.dbc(2) < -130.0,
            "unexpected H2={} dBc for {cfg:?}",
            m.dbc(2)
        );
        assert!(
            m.dbc(4) < -130.0,
            "unexpected H4={} dBc for {cfg:?}",
            m.dbc(4)
        );
        assert!(m.amp[0] < 1e-10, "unexpected DC={} for {cfg:?}", m.amp[0]);
    }
}

#[test]
fn output_stays_within_full_scale_for_sines_steps_and_low_freq_square() {
    let configs = [
        FluxConfig {
            calibration_thd: false,
            calibration_level_db: 0.0,
            transformer: None,
            enabled: true,
            corner_hz: 100.0,
            max_boost_db: 0.0,
            target_h3_db: -20.0,
            calibration_hz: 40.0,
        },
        FluxConfig {
            calibration_thd: false,
            calibration_level_db: 0.0,
            transformer: None,
            enabled: true,
            corner_hz: 100.0,
            max_boost_db: 12.0,
            target_h3_db: -30.0,
            calibration_hz: 40.0,
        },
        FluxConfig {
            calibration_thd: false,
            calibration_level_db: 0.0,
            transformer: None,
            enabled: true,
            corner_hz: 100.0,
            max_boost_db: 24.0,
            target_h3_db: -40.0,
            calibration_hz: 40.0,
        },
        FluxConfig {
            calibration_thd: false,
            calibration_level_db: 0.0,
            transformer: None,
            enabled: true,
            corner_hz: 200.0,
            max_boost_db: 30.0,
            target_h3_db: -20.0,
            calibration_hz: 40.0,
        },
        FluxConfig {
            calibration_thd: false,
            calibration_level_db: 0.0,
            transformer: None,
            enabled: true,
            corner_hz: 500.0,
            max_boost_db: 24.0,
            target_h3_db: -15.0,
            calibration_hz: 100.0,
        },
    ];
    let rate = 48_000.0;
    for cfg in &configs {
        // Nothing scales the output: it stays within the bound.
        let b = db_to_lin(Lone::try_new(cfg, rate, 1).unwrap().peak_gain_db());
        // 1. Full-scale sines across frequency.
        for f in [20.0, 40.0, 100.0, 1000.0, 10_000.0] {
            let m = measure_sine(cfg, rate, f, 1.0, 0.5);
            assert!(m.peak <= b, "{cfg:?} sine {f} Hz peak {} > {b}", m.peak);
        }

        // 2. Settled steps (+1 -> -1, -1 -> +1, 0 -> +1) and saturate-then-Nyquist pulse.
        for (from, to) in [(1.0, -1.0), (-1.0, 1.0), (0.0, 1.0), (0.0, -1.0)] {
            let mut st = Lone::try_new(cfg, rate, 1).unwrap();
            let mut buf = vec![from; (rate * 0.6) as usize];
            buf.extend(std::iter::repeat_n(to, 4096));
            st.process(&mut [&mut buf]);
            let peak = buf.iter().fold(0.0_f64, |m, x| m.max(x.abs()));
            assert!(peak <= b, "{cfg:?} step {from}->{to} peak {peak} > {b}");
        }
        {
            let mut st = Lone::try_new(cfg, rate, 1).unwrap();
            let mut buf = vec![1.0; (rate * 0.6) as usize];
            for i in 0..1024 {
                buf.push(if i % 2 == 0 { -1.0 } else { 1.0 });
            }
            st.process(&mut [&mut buf]);
            let peak = buf.iter().fold(0.0_f64, |m, x| m.max(x.abs()));
            assert!(peak <= b, "{cfg:?} saturate-then-Nyquist peak {peak} > {b}");
        }

        // 3. Low-frequency full-scale square waves.
        for f_sq in [10.0, 20.0, 40.0, 100.0] {
            let mut st = Lone::try_new(cfg, rate, 1).unwrap();
            let period = (rate / f_sq).round() as usize;
            let half = period / 2;
            let mut buf: Vec<f64> = (0..(rate * 0.8) as usize)
                .map(|i| if (i % period) < half { 1.0 } else { -1.0 })
                .collect();
            st.process(&mut [&mut buf]);
            let peak = buf.iter().fold(0.0_f64, |m, x| m.max(x.abs()));
            assert!(peak <= b, "{cfg:?} square {f_sq} Hz peak {peak} > {b}");
        }
    }

    // Verify the certified bound is substantially tighter than the naive
    // `1 + ‖p⁻¹‖₁ |D(‖p‖₁)|` bound at high boost.
    let cfg = FluxConfig::default();
    let st = Lone::try_new(&cfg, 48_000.0, 1).unwrap();
    let u_max = st.core.pre.l1_norm();
    let naive = 1.0 + st.core.de.l1_norm() * (-d0_tanh_diff(st.core.drive * u_max) / st.core.drive);
    assert!(
        st.peak_bound() < 0.3 * naive,
        "bound {} should beat naive {naive}",
        st.peak_bound()
    );
}

#[test]
fn non_finite_input_does_not_poison_state() {
    let cfg = FluxConfig::default();
    let mut st = Lone::try_new(&cfg, 48_000.0, 1).unwrap();
    let mut fresh = st.clone();
    let mut a: Vec<f64> = (0..512).map(|i| (i as f64 * 0.05).sin() * 0.8).collect();
    let mut b = a.clone();
    a[7] = f64::NAN;
    a[9] = f64::NEG_INFINITY;
    a[11] = f64::INFINITY;
    b[7] = 0.0;
    b[9] = 0.0;
    b[11] = 0.0;
    st.process(&mut [&mut a]);
    fresh.process(&mut [&mut b]);
    assert!(a.iter().all(|x| x.is_finite()));
    assert_eq!(a, b);
}

#[test]
fn silence_after_an_impulse_leaves_no_subnormal_state() {
    for rate in [48_000.0, 768_000.0] {
        let mut f = Lone::try_new(&FluxConfig::default(), rate, 1).unwrap();
        let mut buf = vec![0.0; 8192];
        buf[0] = 1.0;
        for _ in 0..(rate as usize * 40 / 8192) {
            f.process(&mut [&mut buf[..]]);
            buf.fill(0.0);
            let st = &f.state[0];
            for v in [st.pre_z1, st.de_z1, buf[8191]] {
                assert!(!v.is_subnormal(), "subnormal {v:e} at {rate} Hz");
            }
        }
    }
}

#[test]
fn disabled_stage_is_passthrough_and_reports_zero_level_change() {
    let cfg = FluxConfig {
        enabled: false,
        ..Default::default()
    };
    let mut st = Lone::try_new(&cfg, 48_000.0, 1).unwrap();
    assert_eq!(st.peak_gain_db(), 0.0);
    assert_eq!(st.small_signal_gain_db(), 0.0);
    assert_eq!(Lone::loudness_change_db(&cfg).unwrap(), 0.0);
    let orig = vec![0.1, -0.7, 1.3];
    let mut buf = orig.clone();
    st.process(&mut [&mut buf]);
    assert_eq!(buf, orig);
}
