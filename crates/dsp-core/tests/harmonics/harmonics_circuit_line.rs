//! The harmonics stage's line-stage and OTL runtime circuits against the
//! circuit example's own numbers (`examples/harm_circuit_pp_triode_otl`,
//! `line.rs` at 192 kHz) and, where they overlap, the layer systems.
//!
//! ```text
//! cargo nextest run -p audivane-dsp-core --release --test harmonics --no-capture \
//!     -E 'test(/^harmonics_circuit_line::/)'
//! ```
//!
//! prints the comparison tables.

use crate::common::harmonics_wiring as wiring;

use audivane_dsp_core::Stage;
use audivane_dsp_core::harmonics::{Harmonics, wiring_readout};
use audivane_protocol::circuit::{
    LINE_STAGE_REFERENCE, LineLoad, LineStageCircuit, OTL_REFERENCE, circuit_preset,
};
use audivane_protocol::{
    CircuitModel, HarmonicsConfig, HarmonicsDeviceKind, ImpedanceCurve, ImpedancePoint, LoadRef,
    harmonics_system,
};
use std::f64::consts::TAU;

const RATE: f64 = 192_000.0;

/// A flat `ohm` curve, the example's resistive headphone loads.
fn resistive(ohm: f64) -> LoadRef {
    LoadRef::Curve(ImpedanceCurve {
        name: format!("{ohm:.0} ohm"),
        points: [5.0, 1000.0, 100_000.0]
            .iter()
            .map(|&hz| ImpedancePoint {
                hz,
                ohm,
                deg: Some(0.0),
            })
            .collect(),
    })
}

/// `system`'s wired graph with `model` and optional `load` override.
fn config(
    system: &str,
    model: LineStageCircuit,
    active: bool,
    load: Option<&str>,
) -> HarmonicsConfig {
    let mut cfg = harmonics_system(system).expect(system).to_config();
    cfg.enabled = active;
    for d in &mut cfg.devices {
        if let HarmonicsDeviceKind::Amplifier(amp) = &mut d.kind {
            amp.circuit.as_mut().expect("circuit").model = CircuitModel::LineStage(model);
        }
        if let Some(id) = load
            && matches!(d.kind, HarmonicsDeviceKind::Load { .. })
        {
            d.inputs[0].impedance = match id.parse::<f64>() {
                Ok(ohm) => resistive(ohm),
                Err(_) => LoadRef::Archetype { id: id.into() },
            };
        }
    }
    if active {
        wiring::calibrate_native(cfg, RATE)
    } else {
        cfg
    }
}

fn run(stage: &mut Harmonics, x: &[f64]) -> Vec<f64> {
    let mut y = x.to_vec();
    for c in y.chunks_mut(512) {
        stage.process(&mut [c]);
    }
    y
}

#[test]
fn fixed_solver_rate_uses_the_exact_rational_output_rate() {
    use audivane_dsp_core::chain::{Chain, ChainSpec};
    use audivane_dsp_core::upsampling::resample::ManualConfig;
    use audivane_protocol::{ChainConfig, CircuitSolverRate, RateTarget, TapsUnit};

    let config = ChainConfig {
        harmonics: Some(wiring::native(
            CircuitModel::LineStage(LINE_STAGE_REFERENCE),
            CircuitSolverRate::High,
        )),
        upsampler: ManualConfig {
            target: RateTarget::Rate(48_000),
            taps: 64,
            taps_unit: TapsUnit::Input,
            ..Default::default()
        }
        .into_upsampler_config()
        .unwrap(),
        ..ChainConfig::neutral()
    };
    let chain = Chain::try_new(ChainSpec {
        config,
        sample_rate: 44_100,
        channels: 2,
        max_block: 512,
        irs: None,
    })
    .unwrap();
    assert_eq!(chain.output_rate(), 48_000);

    // Readout and playback build at the selected solver rate.
    {
        use audivane_protocol::CircuitSolverRate;

        let mut cfg = self::config("tube_output_stage", LINE_STAGE_REFERENCE, true, None);
        let rate = 192_000.0;
        for (tier, expected) in [
            (CircuitSolverRate::Standard, 192_000.0),
            (CircuitSolverRate::High, 384_000.0),
            (CircuitSolverRate::Standard, 192_000.0),
        ] {
            for c in cfg.active_circuits_mut() {
                c.solver_rate = tier;
            }
            let stage = Harmonics::try_new(&cfg, rate, 1).unwrap();
            assert_eq!(stage.last_circuit().unwrap().circuit_rate(), expected);
            assert_eq!(
                wiring_readout(&cfg, rate, None).unwrap().solver_rate_hz,
                Some(expected)
            );
        }
    }
}

/// `amp cos(w t)` with a 30 ms fade-in: `settle` s then 0.25 s (whole
/// cycles for multiples of 4 Hz).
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
    fn gain(&self) -> f64 {
        db(self.h[1] / self.amp)
    }
}

/// 1.8 s of settle (the OTL's 2.2 mF bypass is the slowest network) and a
/// quarter second measured.
fn measure(cfg: &HarmonicsConfig, rate: f64, f: f64, dbfs: f64) -> Tone {
    let mut st = Harmonics::try_new(cfg, rate, 1).expect("stage");
    measure_prepared(&mut st, rate, f, dbfs)
}

fn measure_prepared(stage: &mut Harmonics, rate: f64, f: f64, dbfs: f64) -> Tone {
    let amp = 10f64.powf(dbfs / 20.0);
    let (x, from) = tone(rate, f, amp, 1.8);
    let y = run(stage, &x);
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

fn close(got: f64, want: f64, tol: f64, what: &str) {
    assert!((got - want).abs() < tol, "{what}: {got:+.2} vs {want:+.2}");
}

/// The line stage at 1 kHz: the example's H2 and H3 at -12 and 0 dBFS, and
/// its compression at +6 and +12.
#[test]
fn the_line_stage_matches_the_example() {
    let c = config("tube_output_stage", LINE_STAGE_REFERENCE, true, None);
    // 1 kHz H2/H3 dBc (the example, 100 k load) and gain re its own 1 kHz.
    let oracle = [
        (-12.0, -64.3, -121.4),
        (0.0, -52.3, -97.4),
        (6.0, -46.3, -85.4),
        (12.0, -40.3, -73.4),
    ];
    let rows = par(oracle.len(), |i| measure(&c, RATE, 1000.0, oracle[i].0));
    for (t, &(l, h2, h3)) in rows.iter().zip(&oracle) {
        println!(
            "line {l:+} dBFS: H2 {:.1} H3 {:.1} gain {:+.2} (example {h2} {h3})",
            t.dbc(2),
            t.dbc(3),
            t.gain()
        );
        close(t.dbc(2), h2, 0.3, &format!("line {l} H2"));
        if l <= 0.0 {
            close(t.dbc(3), h3, 1.0, &format!("line {l} H3"));
        }
    }
    // Compression: the example has -0.00 at +6 and -0.01 at +12 dBFS.
    close(rows[2].gain(), 0.0, 0.1, "line +6 gain");
    close(rows[3].gain(), -0.01, 0.1, "line +12 gain");
    // Response re 1 kHz at -60 dBFS: the example -0.004 at 20 Hz, +0.000 at
    // 20 kHz.
    let freqs = [20.0, 20_000.0];
    let rows = par(freqs.len(), |i| measure(&c, RATE, freqs[i], -60.0));
    for (t, &f) in rows.iter().zip(&freqs) {
        println!("line {f:.0} Hz: {:+.3} dB re 1 kHz", t.gain());
        close(
            t.gain(),
            if f < 100.0 { -0.004 } else { 0.0 },
            0.2,
            "line response",
        );
    }
}

/// The OTL into a plain 300 ohm and 32 ohm load: the example's H2/H3 at 0
/// and +12 dBFS (the 300 ohm H2 is a cancellation of the driver's and the
/// follower's) and its compression.
#[test]
fn the_otl_matches_the_example_on_both_headphone_loads() {
    let cases = [("300", 300.0), ("32", 32.0)];
    let rows = par(cases.len() * 2, |j| {
        let (id, _) = cases[j / 2];
        let c = config("tube_otl_headphone", OTL_REFERENCE, true, Some(id));
        measure(&c, RATE, 1000.0, if j % 2 == 0 { 0.0 } else { 12.0 })
    });
    // Example (1 kHz, 7.5 V at the follower grid): 300 ohm -53.7/-71.5 at
    // 0 dBFS and -43.0/-47.0 at +12; 32 ohm -33.5/-55.8 and -18.7/-31.0.
    for (i, (id, _)) in cases.iter().enumerate() {
        let (a, b) = (&rows[2 * i], &rows[2 * i + 1]);
        let want = if *id == "300" {
            [(-53.7, -71.5), (-43.0, -47.0)]
        } else {
            [(-33.5, -55.8), (-18.7, -31.0)]
        };
        println!(
            "otl {id} ohm 0 dBFS: H2 {:.1} H3 {:.1}; +12: H2 {:.1} H3 {:.1} gain {:+.2}",
            a.dbc(2),
            a.dbc(3),
            b.dbc(2),
            b.dbc(3),
            b.gain()
        );
        close(a.dbc(2), want[0].0, 0.6, &format!("otl {id} H2"));
        close(a.dbc(3), want[0].1, 1.2, &format!("otl {id} H3"));
        close(b.dbc(2), want[1].0, 0.8, &format!("otl {id} +12 H2"));
        close(b.dbc(3), want[1].1, 1.2, &format!("otl {id} +12 H3"));
        // The example's compression table covers the 300 ohm and default
        // loads (only it measures a reference gain): -0.11 dB at +12 into
        // 300 ohm. At 32 ohm its own table's H2/H3 imply about a dB.
        if *id == "300" {
            close(b.gain(), -0.11, 0.15, "otl 300 +12 gain");
        }
    }
}

/// The OTL on the system's own default load (300 ohm dynamics) and its
/// response: the follower's output impedance against the headphone's bass
/// resonance and rising voice coil.
#[test]
fn the_otl_follows_its_headphone_load() {
    let c = config("tube_otl_headphone", OTL_REFERENCE, true, None);
    let t = measure(&c, RATE, 1000.0, 0.0);
    println!(
        "otl default 0 dBFS: H2 {:.1} H3 {:.1} (example -54.4 -71.2)",
        t.dbc(2),
        t.dbc(3)
    );
    close(t.dbc(2), -54.4, 0.7, "otl default H2");
    close(t.dbc(3), -71.2, 1.2, "otl default H3");
    let freqs = [20.0, 95.0, 20_000.0];
    let want = [0.063, 1.222, 0.791];
    let rows = par(freqs.len(), |i| measure(&c, RATE, freqs[i], -60.0));
    for (i, (t, &f)) in rows.iter().zip(&freqs).enumerate() {
        println!("otl default {f:.0} Hz: {:+.3} dB re 1 kHz", t.gain());
        close(t.gain(), want[i], 0.2, "otl response");
    }
}

/// The supply variants: the line stage and the OTL on a vacuum rectifier
/// and a CLC filter from 50 Hz mains build, settle and put hum at their
/// outputs (a follower passes it, a plate output inverts it), with the
/// signal where the regulated reference's is.
#[test]
fn the_rectified_supply_variants_build_and_hum() {
    let rate = 48_000.0;
    for (id, model) in [
        ("line_stage_tube_clc", LINE_STAGE_REFERENCE),
        ("otl_tube_clc", OTL_REFERENCE),
    ] {
        let preset = circuit_preset(id).unwrap();
        let CircuitModel::LineStage(m) = preset.circuit.model else {
            unreachable!("{id}")
        };
        let c = config(
            if model.follower.is_some() {
                "tube_otl_headphone"
            } else {
                "tube_output_stage"
            },
            m,
            true,
            None,
        );
        let mut st = Harmonics::try_new(&c, rate, 1).expect(id);
        let y = run(&mut st, &vec![0.0; (2.0 * rate) as usize]);
        let tail = (1.0 * rate) as usize;
        let rms = |y: &[f64]| {
            (y[tail..].iter().map(|v| v * v).sum::<f64>() / (y.len() - tail) as f64).sqrt()
        };
        println!("{id}: idle hum {:.1} dBFS", db(rms(&y)));
        // A full-scale 1 kHz tone still plays at about the stage's gain.
        let t = measure(&c, rate, 1000.0, 0.0);
        println!(
            "{id}: 1 kHz 0 dBFS gain {:+.2} dB, H2 {:.1}",
            t.gain(),
            t.dbc(2)
        );
        assert!(t.gain().abs() < 0.5, "{id}: gain {}", t.gain());
        assert!(y.iter().all(|v| v.is_finite()));
    }
}

/// Hostile input (a square, NaN, 1e300, infinity, 1e12, Nyquist at full
/// scale, silence): no return to rest, finite and inside the bound, and
/// the small-signal gain back afterwards. The OTL is the larger circuit.
#[test]
fn hostile_input_stays_finite_bounded_and_recovers() {
    let c = config("tube_otl_headphone", OTL_REFERENCE, true, Some("32"));
    let rate = 96_000.0;
    let mut st = Harmonics::try_new(&c, rate, 2).unwrap();
    let bound = 10f64.powf(st.peak_gain_db() / 20.0);
    let n = rate as usize;
    let mut l: Vec<f64> = (0..n)
        .map(|i| match i / (n / 8) {
            0 => 100.0 * if (i / 100) % 2 == 0 { 1.0 } else { -1.0 },
            1 => f64::NAN,
            2 => 1e300,
            3 => f64::INFINITY,
            4 => 1e12,
            5 => {
                if i % 2 == 0 {
                    1.0
                } else {
                    -1.0
                }
            }
            _ => 0.0,
        })
        .collect();
    let mut r = l.clone();
    r.reverse();
    st.process(&mut [l.as_mut_slice(), r.as_mut_slice()]);
    let s = st.last_circuit().unwrap().solve_stats();
    println!("otl hostile input: {s:?}, bound {:.2}", bound);
    assert_eq!(s.resets, 0);
    assert!(s.failed < 200, "{s:?}");
    for y in l.iter().chain(&r) {
        assert!(
            y.is_finite() && y.abs() <= bound * (1.0 + 1e-9),
            "{y} over {bound}"
        );
    }
    // At this much overload, the driving triode can spend time in
    // cutoff. Its bypass capacitor then discharges through the full
    // cathode resistor instead of the smaller on-state impedance.
    let recovery = OTL_REFERENCE.cathode_ohm * OTL_REFERENCE.bypass_uf.unwrap() * 1e-6;
    let frames = (recovery * rate).ceil() as usize;
    let mut z = [0.0; 512];
    let mut z2 = [0.0; 512];
    for start in (0..frames).step_by(z.len()) {
        let n = z.len().min(frames - start);
        z.fill(0.0);
        z2.fill(0.0);
        st.process(&mut [&mut z[..n], &mut z2[..n]]);
    }
    let (x, from) = tone(rate, 1000.0, 0.01, 0.5);
    let mut a = x.clone();
    let mut b = x.clone();
    st.process(&mut [a.as_mut_slice(), b.as_mut_slice()]);
    let g = db(mag(&a, from, rate, 1000.0) / 0.01);
    println!("gain after: {g:+.3} dB");
    assert!(g.abs() < 0.2, "gain after {g}");
}

/// The readout runs the same solver as playback: its 1 kHz point matches
/// the path, and the OTL's settle and latency are reported at 44.1 kHz.
#[test]
fn the_readout_matches_the_audio_path() {
    assert_otl_readout_matches_playback(44_100.0);
}

#[cfg(feature = "qualification")]
#[test]
fn qualification_otl_readout_matches_playback_at_96_khz() {
    assert_otl_readout_matches_playback(96_000.0);
}

fn assert_otl_readout_matches_playback(rate: f64) {
    let c = config("tube_otl_headphone", OTL_REFERENCE, true, Some("300"));
    let r = wiring_readout(&c, rate, None).unwrap();
    let mut st = Harmonics::try_new(&c, rate, 1).unwrap();
    let t = measure_prepared(&mut st, rate, 1000.0, 0.0);
    let p = &r.points[0];
    println!(
        "{rate}: OTL readout H2 {:.2} H3 {:.2} THD {:.2} | path H2 {:.2} H3 {:.2}; latency {} frames, peak gain {:.2} dB",
        p.harmonics_db[0],
        p.harmonics_db[1],
        p.thd_db,
        t.dbc(2),
        t.dbc(3),
        st.latency_frames(),
        r.peak_gain_db
    );
    assert_eq!((p.freq_hz, p.input_dbfs), (1000.0, 0.0));
    assert!((p.harmonics_db[0] - t.dbc(2)).abs() < 0.3);
    assert!((p.harmonics_db[1] - t.dbc(3)).abs() < 0.5);
    assert!(st.latency_frames() > 0);
    assert!(r.output_stage.is_none());
}

/// The line stage's plate output and the OTL's follower: the same voltage
/// stage, so its H2 without a follower is the driver's own, and the
/// unbypassed cathode degenerates it (the example: -52.3 dBc bypassed off,
/// -46.9 bypassing it, at 2.0 Vrms).
#[test]
fn the_cathode_bypass_changes_the_stages_distortion() {
    let c = config("tube_output_stage", LINE_STAGE_REFERENCE, true, None);
    let mut bypassed = LINE_STAGE_REFERENCE;
    bypassed.bypass_uf = Some(2200.0);
    let c2 = config("tube_output_stage", bypassed, true, None);
    let rows = par(2, |i| {
        measure(if i == 0 { &c } else { &c2 }, RATE, 1000.0, 0.0)
    });
    println!(
        "line 0 dBFS: H2 unbypassed {:.1}, bypassed {:.1} (example -52.3, -46.9)",
        rows[0].dbc(2),
        rows[1].dbc(2)
    );
    close(rows[0].dbc(2), -52.3, 0.3, "unbypassed H2");
    close(rows[1].dbc(2), -46.9, 0.5, "bypassed H2");
}

/// A follower point that cuts its tube off is refused by name (the field
/// is named, no crash), and the reference points pass.
#[test]
fn impossible_points_are_refused_by_name() {
    let cut_off = LineStageCircuit {
        follower: Some(audivane_protocol::circuit::CathodeFollower {
            plate_v: 20.0,
            bias_v: -300.0,
            cathode_ohm: None,
        }),
        ..OTL_REFERENCE
    };
    let c = config("tube_otl_headphone", cut_off, true, None);
    let e = Harmonics::try_new(&c, RATE, 1).err().unwrap().to_string();
    println!("{e}");
    assert!(e.contains("follower"), "{e}");
    // The references pass.
    let c = config("tube_output_stage", LINE_STAGE_REFERENCE, true, None);
    Harmonics::try_new(&c, RATE, 1).unwrap();
    let c = config("tube_otl_headphone", OTL_REFERENCE, true, None);
    Harmonics::try_new(&c, RATE, 1).unwrap();
    assert!(matches!(
        LINE_STAGE_REFERENCE.load,
        LineLoad::Resistor { .. }
    ));
}
