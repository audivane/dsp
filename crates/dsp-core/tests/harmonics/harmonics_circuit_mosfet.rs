//! The harmonics stage's class A MOSFET follower circuit
//! (`class_a_ss_amp`'s runtime circuit) against the circuit study's oracle
//! numbers (`examples/harm_circuit_mosfet/main.rs`, a 384 kHz solver of the same
//! circuit).
//!
//! ```text
//! cargo nextest run -p audivane-dsp-core --release --test harmonics --no-capture \
//!     -E 'test(/^harmonics_circuit_mosfet::/)'
//! ```
//!
//! prints the comparison tables.

use audivane_dsp_core::Stage;
use audivane_dsp_core::harmonics::{Harmonics, wiring_readout};
use audivane_protocol::circuit::{MOSFET_FOLLOWER_REFERENCE, MosfetFollowerCircuit};
use audivane_protocol::{
    CircuitModel, CircuitSolverRate, HarmonicsCircuitModel, HarmonicsConfig, HarmonicsDevice,
    HarmonicsDeviceKind, HarmonicsInputJack, HarmonicsJackLevel, ImpedanceCurve, ImpedancePoint,
    LoadRef,
};
use std::f64::consts::TAU;

const RATE: f64 = 192_000.0;

fn config(resistive: bool, model: MosfetFollowerCircuit, active: bool) -> HarmonicsConfig {
    let circuit = HarmonicsCircuitModel {
        model: CircuitModel::MosfetFollower(model),
        solver_rate: CircuitSolverRate::Standard,
        input_network: None,
    };
    let amp = HarmonicsDevice::with_circuit("power", circuit, 12.8);
    let impedance = if resistive {
        LoadRef::Curve(ImpedanceCurve {
            name: "8 ohm".into(),
            points: [10.0, 1000.0, 100_000.0]
                .iter()
                .map(|&hz| ImpedancePoint {
                    hz,
                    ohm: 8.0,
                    deg: Some(0.0),
                })
                .collect(),
        })
    } else {
        LoadRef::Archetype {
            id: audivane_protocol::output_stage::DEFAULT_LOAD.into(),
        }
    };
    let load = HarmonicsInputJack {
        level: HarmonicsJackLevel::Speaker,
        impedance,
        nominal_peak_v: 12.8,
        ..HarmonicsInputJack::line()
    };
    let mut cfg = HarmonicsConfig::linear(vec![amp], load, model.drive_v);
    cfg.enabled = active;
    cfg
}

fn run(stage: &mut Harmonics, x: &[f64]) -> Vec<f64> {
    let mut y = x.to_vec();
    for c in y.chunks_mut(512) {
        stage.process(&mut [c]);
    }
    y
}

/// `amp cos(w t)` from the start (a 30 ms fade-in): `settle` s then a
/// 0.25 s window (whole cycles for multiples of 4 Hz).
fn tone(rate: f64, f: f64, amp: f64, settle: f64) -> (Vec<f64>, usize) {
    let ns = (settle * rate) as usize;
    let nw = (0.25 * rate).round() as usize;
    let fade = (0.03 * rate) as usize;
    let w = TAU * f / rate;
    let x = (0..ns + nw)
        .map(|s| {
            let g = if s < fade {
                0.5 - 0.5 * (std::f64::consts::PI * s as f64 / fade as f64).cos()
            } else {
                1.0
            };
            g * amp * (w * s as f64).cos()
        })
        .collect();
    (x, ns)
}

/// Magnitude of `y[from..]` at `f`.
fn mag(y: &[f64], from: usize, rate: f64, f: f64) -> f64 {
    let seg = &y[from..];
    let w = TAU * f / rate;
    let (mut re, mut im) = (0.0, 0.0);
    for (i, &s) in seg.iter().enumerate() {
        let ph = w * (i + from) as f64;
        re += s * ph.cos();
        im += s * ph.sin();
    }
    2.0 * re.hypot(im) / seg.len() as f64
}

fn db(x: f64) -> f64 {
    20.0 * x.abs().max(1e-12).log10()
}

struct Tone {
    h: Vec<f64>,
    amp: f64,
}

impl Tone {
    fn dbc(&self, k: usize) -> f64 {
        db(self.h[k] / self.h[1])
    }
    fn thd(&self) -> f64 {
        let p: f64 = self.h[2..].iter().map(|x| x * x).sum();
        10.0 * (p / (self.h[1] * self.h[1])).max(1e-24).log10()
    }
    fn gain(&self) -> f64 {
        db(self.h[1] / self.amp)
    }
}

fn measure(cfg: &HarmonicsConfig, rate: f64, f: f64, dbfs: f64) -> Tone {
    let mut st = Harmonics::try_new(cfg, rate, 1).expect("stage");
    let amp = 10f64.powf(dbfs / 20.0);
    let (x, from) = tone(rate, f, amp, 0.4);
    let y = run(&mut st, &x);
    let h = (0..=9)
        .map(|k| {
            if (k as f64) * f < 0.5 * rate {
                mag(&y, from, rate, k as f64 * f)
            } else {
                0.0
            }
        })
        .collect();
    Tone { h, amp }
}

fn par<T: Send>(n: usize, f: impl Fn(usize) -> T + Sync) -> Vec<T> {
    std::thread::scope(|s| {
        let hs: Vec<_> = (0..n)
            .map(|i| {
                s.spawn({
                    let f = &f;
                    move || f(i)
                })
            })
            .collect();
        hs.into_iter().map(|h| h.join().unwrap()).collect()
    })
}

/// The study's small-signal response at -40 dBFS: dB re its own 1 kHz, and
/// the 8 ohm level it starts from. The circuit's 1 kHz level moves with the
/// load (1/gm into Z), which the layers re-normalise away; this checks the
/// circuit's own curve.
#[test]
fn small_signal_response_matches_the_study() {
    let cases = [
        // (load, 1 kHz level re 8 ohm, 20 Hz, 20 kHz)
        (true, 0.000, 0.000, -0.041),
        (false, 0.045, -0.039, -0.151),
    ];
    for &(resistive, level, lo, hi) in &cases {
        let c = config(resistive, MOSFET_FOLLOWER_REFERENCE, true);
        let rows = par(4, |j| match j {
            0 => measure(&c, RATE, 1000.0, -40.0),
            1 => measure(&c, RATE, 20.0, -40.0),
            2 => measure(&c, RATE, 20_000.0, -40.0),
            _ => measure(&c, RATE, 100.0, -40.0),
        });
        let re1 = rows[0].gain();
        let at20 = rows[1].gain() - re1;
        let at20k = rows[2].gain() - re1;
        println!(
            "{}: 1 kHz {:+.3} dB (study {level:+.3}), 20 Hz {at20:+.3} (study {lo:+.3}), \
             20 kHz {at20k:+.3} (study {hi:+.3}), 100 Hz {:+.3}",
            if resistive { "8 ohm" } else { "speaker" },
            re1,
            rows[3].gain() - re1
        );
        let tol = 0.2;
        assert!((re1 - level).abs() < tol, "1 kHz {re1} vs {level}");
        assert!((at20 - lo).abs() < tol, "20 Hz {at20} vs {lo}");
        assert!((at20k - hi).abs() < tol, "20 kHz {at20k} vs {hi}");
    }
}

/// The study's 1 kHz harmonics at two levels on both loads, and the
/// compression at +6 and +12 dBFS (8 ohm).
#[test]
fn steady_harmonics_and_compression_match_the_study() {
    let levels = [(-12.0, -68.2, -83.3), (0.0, -52.5, -56.0)];
    let c = config(true, MOSFET_FOLLOWER_REFERENCE, true);
    let rows = par(levels.len(), |i| measure(&c, RATE, 1000.0, levels[i].0));
    for (t, &(l, h2, h3)) in rows.iter().zip(&levels) {
        println!(
            "8 ohm 1 kHz {l:+} dBFS: H2 {:.1} (study {h2}) H3 {:.1} (study {h3}) THD {:.1} gain {:+.2}",
            t.dbc(2),
            t.dbc(3),
            t.thd(),
            t.gain()
        );
        assert!(
            (t.dbc(2) - h2).abs() < 0.2,
            "8 ohm {l}: H2 {} vs {h2}",
            t.dbc(2)
        );
        assert!(
            (t.dbc(3) - h3).abs() < 0.2,
            "8 ohm {l}: H3 {} vs {h3}",
            t.dbc(3)
        );
    }
    // The speaker's 1 kHz points (the front end partly cancels the
    // follower's second harmonic there).
    let s = config(false, MOSFET_FOLLOWER_REFERENCE, true);
    let speaker = [(-12.0, -61.5, -90.0), (0.0, -47.3, -64.5)];
    let rows = par(speaker.len(), |i| measure(&s, RATE, 1000.0, speaker[i].0));
    for (t, &(l, h2, h3)) in rows.iter().zip(&speaker) {
        println!(
            "speaker 1 kHz {l:+} dBFS: H2 {:.1} (study {h2}) H3 {:.1} (study {h3}) gain {:+.2}",
            t.dbc(2),
            t.dbc(3),
            t.gain()
        );
        assert!(
            (t.dbc(2) - h2).abs() < 0.2,
            "speaker {l}: H2 {} vs {h2}",
            t.dbc(2)
        );
        assert!(
            (t.dbc(3) - h3).abs() < 0.3,
            "speaker {l}: H3 {} vs {h3}",
            t.dbc(3)
        );
    }
    // Compression: gain re small signal at +6 and +12 dBFS (8 ohm).
    let over = [(6.0, -2.10), (12.0, -7.76)];
    let rows = par(over.len(), |i| measure(&c, RATE, 1000.0, over[i].0));
    for (t, &(l, g)) in rows.iter().zip(&over) {
        println!(
            "{l:+} dBFS: gain {:+.2} (study {g:+.2}) H2 {:.1} H3 {:.1} THD {:.1}",
            t.gain(),
            t.dbc(2),
            t.dbc(3),
            t.thd()
        );
        assert!((t.gain() - g).abs() < 0.2, "{l}: gain {} vs {g}", t.gain());
    }
}

/// The same four levels into 4 ohm: the stage runs out of standing current
/// long before the rail on the negative half (the study: at 0 dBFS the gain
/// is -1.42 dB, H2 -18.9, H3 -23.4).
#[test]
fn the_load_law_shows_into_four_ohm() {
    let mut cfg = config(true, MOSFET_FOLLOWER_REFERENCE, true);
    let load_dev = cfg
        .devices
        .iter_mut()
        .find(|d| matches!(d.kind, HarmonicsDeviceKind::Load { .. }))
        .unwrap();
    load_dev.inputs[0].impedance = LoadRef::Curve(ImpedanceCurve {
        name: "4 ohm".into(),
        points: [10.0, 1000.0, 100_000.0]
            .iter()
            .map(|&hz| ImpedancePoint {
                hz,
                ohm: 4.0,
                deg: Some(0.0),
            })
            .collect(),
    });
    let t = measure(&cfg, RATE, 1000.0, 0.0);
    println!(
        "4 ohm 1 kHz 0 dBFS: gain {:+.2} (study -1.42) H2 {:.1} (study -18.9) H3 {:.1} (study -23.4)",
        t.gain(),
        t.dbc(2),
        t.dbc(3)
    );
    assert!((t.gain() + 1.42).abs() < 0.2, "{}", t.gain());
    assert!((t.dbc(2) + 18.9).abs() < 0.5, "{}", t.dbc(2));
}

/// NaN, infinities, huge samples, a full-scale square, Nyquist, white
/// noise and sustained treble stay finite within the probed bound. The
/// stage recovers its small-signal gain after silence.
#[test]
fn hostile_input_stays_finite_bounded_and_recovers() {
    assert_hostile_input_recovers(false);
}

#[cfg(feature = "qualification")]
#[test]
fn qualification_hostile_input_recovers_after_sustained_stress() {
    assert_hostile_input_recovers(true);
}

fn assert_hostile_input_recovers(sustained: bool) {
    let rate = 96_000.0;
    let n = (0.25 * rate) as usize;
    let short = (0.025 * rate) as usize;
    let w = TAU * 1000.0 / rate;
    let probes: Vec<(&str, Vec<f64>)> = vec![
        (
            "square +40 dBFS",
            (0..n)
                .map(|i| {
                    if (i as f64 * 1000.0 / rate).rem_euclid(1.0) < 0.5 {
                        100.0
                    } else {
                        -100.0
                    }
                })
                .collect(),
        ),
        ("NaN", vec![f64::NAN; n]),
        ("1e300", vec![1e300; n]),
        ("Inf", vec![f64::INFINITY; n]),
        ("1e12", vec![1e12; n]),
        (
            "full-scale square",
            (0..n)
                .map(|i| {
                    if (i as f64 * 1000.0 / rate).rem_euclid(1.0) < 0.5 {
                        1.0
                    } else {
                        -1.0
                    }
                })
                .collect(),
        ),
        (
            "Nyquist",
            (0..n)
                .map(|i| if i % 2 == 0 { 1.0 } else { -1.0 })
                .collect(),
        ),
        (
            "20 kHz +12 dBFS",
            (0..n)
                .map(|i| 4.0 * (TAU * 20_000.0 * i as f64 / rate).sin())
                .collect(),
        ),
        (
            "white noise",
            (0..n)
                .map(|i| {
                    let mut z = (i as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
                    z ^= z >> 31;
                    z = z.wrapping_mul(0xBF58_476D_1CE4_E5B9);
                    z ^= z >> 29;
                    (z >> 11) as f64 / (1u64 << 53) as f64 * 2.0 - 1.0
                })
                .collect(),
        ),
        ("1 kHz tone", (0..n).map(|i| (w * i as f64).cos()).collect()),
    ];
    for model in [
        MOSFET_FOLLOWER_REFERENCE,
        MosfetFollowerCircuit {
            supply: audivane_protocol::circuit::FollowerSupply {
                regulated: false,
                mains_hz: Some(50.0),
                ..MOSFET_FOLLOWER_REFERENCE.supply
            },
            ..MOSFET_FOLLOWER_REFERENCE
        },
        MosfetFollowerCircuit {
            topology: audivane_protocol::circuit::FollowerTopology::PushPull,
            iq: 1.0,
            ..MOSFET_FOLLOWER_REFERENCE
        },
    ] {
        let c = config(false, model, true);
        let mut st = Harmonics::try_new(&c, rate, 2).unwrap();
        let bound = 10f64.powf(st.peak_gain_db() / 20.0);
        let mut missed_before = 0;
        let mut recoveries_before = 0;
        for (name, x) in &probes {
            // These two probes take the solver into its recovery budget.
            // Preserve their full duration and shorten the other inputs.
            let frames = if sustained || matches!(*name, "Nyquist" | "20 kHz +12 dBFS") {
                x.len()
            } else {
                short
            };
            let mut l = x[..frames].to_vec();
            let mut r = l.clone();
            r.reverse();
            st.process(&mut [l.as_mut_slice(), r.as_mut_slice()]);
            let s = st.last_circuit().unwrap().solve_stats();
            let peak = l.iter().chain(&r).fold(0.0f64, |m, &y| m.max(y.abs()));
            println!(
                "{:?} {name:<20} peak {peak:.2} of bound {bound:.2} dB, {s:?}",
                model.topology
            );
            let missed = s.failed + s.skipped;
            assert!(missed - missed_before < 6000, "{name}: {s:?}");
            assert!(s.resets - recoveries_before <= 8, "{name}: {s:?}");
            missed_before = missed;
            recoveries_before = s.resets;
            for y in l.iter().chain(&r) {
                assert!(
                    y.is_finite() && y.abs() <= bound * (1.0 + 1e-9),
                    "{name}: {y} over {bound}"
                );
            }
        }
        assert!(
            missed_before > 0,
            "hostile probes must spend the solver budget"
        );
        // The quiet gain comes back after silence and a full coherent
        // measurement window past the tone's onset.
        let silence = if sustained { 1.0 } else { 0.15 };
        let mut z = vec![0.0; (silence * rate) as usize];
        let mut z2 = z.clone();
        st.process(&mut [z.as_mut_slice(), z2.as_mut_slice()]);
        let (mut x, from) = tone(rate, 1000.0, 0.01, if sustained { 0.2 } else { 0.08 });
        if !sustained {
            x.truncate(from + rate as usize / 25);
        }
        let mut a = x.clone();
        let mut b = x.clone();
        st.process(&mut [a.as_mut_slice(), b.as_mut_slice()]);
        let g = db(mag(&a, from, rate, 1000.0) / 0.01);
        println!("gain after the hostile input: {g:+.2} dB");
        assert!(g.abs() < 0.3, "gain after {g}");
    }
}

/// Readouts run through playback's own path and report the stage's
/// latency and bound.
#[test]
fn the_readout_matches_the_audio_path() {
    let c = config(false, MOSFET_FOLLOWER_REFERENCE, true);
    for rate in [44_100.0, 96_000.0] {
        let r = wiring_readout(&c, rate, None).unwrap();
        let st = Harmonics::try_new(&c, rate, 1).unwrap();
        assert!(st.latency_frames() > 0, "{rate}");
        let t = measure(&c, rate, 1000.0, 0.0);
        let p = &r.points[0];
        assert_eq!((p.freq_hz, p.input_dbfs), (1000.0, 0.0));
        println!(
            "{rate}: readout H2 {:.2} H3 {:.2} THD {:.2} | path H2 {:.2} H3 {:.2}; latency {} frames, peak gain {:.2} dB, level change {:.2} dB, aliasing {:.1} dB",
            p.harmonics_db[0],
            p.harmonics_db[1],
            p.thd_db,
            t.dbc(2),
            t.dbc(3),
            st.latency_frames(),
            r.peak_gain_db,
            r.level_vs_off_db,
            r.aliasing.level_db
        );
        assert!(
            (p.harmonics_db[0] - t.dbc(2)).abs() < 0.3,
            "{} {}",
            p.harmonics_db[0],
            t.dbc(2)
        );
        assert!(
            (p.harmonics_db[1] - t.dbc(3)).abs() < 0.6,
            "{} {}",
            p.harmonics_db[1],
            t.dbc(3)
        );
        assert!(r.output_stage.is_none());
    }
}
