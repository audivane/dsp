//! The harmonics stage's line-stage and OTL runtime circuits against the
//! circuit example's own numbers (at 192 kHz) and, where they overlap,
//! the layer systems.
//!
//! ```text
//! cargo nextest run -p audivane-dsp-core --release --test harmonics --no-capture \
//!     -E 'test(/^harmonics_circuit_line::/)'
//! ```
//!
//! prints the comparison tables.

use crate::common::harmonics_measure::{Tone, db, mag, par, tone};
use crate::common::harmonics_wiring as wiring;

use audivane_dsp_core::Stage;
use audivane_dsp_core::harmonics::Harmonics;
use audivane_protocol::circuit::{LINE_STAGE_REFERENCE, LineStageCircuit, OTL_REFERENCE};
use audivane_protocol::{
    CircuitModel, HarmonicsConfig, HarmonicsDeviceKind, ImpedanceCurve, ImpedancePoint, LoadRef,
    harmonics_system,
};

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

/// 1.8 s of settle (the OTL's 2.2 mF bypass is the slowest network) and a
/// quarter second measured.
fn measure(cfg: &HarmonicsConfig, rate: f64, f: f64, dbfs: f64) -> Tone {
    crate::common::harmonics_measure::measure(cfg, rate, f, dbfs, 1.8, run)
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
