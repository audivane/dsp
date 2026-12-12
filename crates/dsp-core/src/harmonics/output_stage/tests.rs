//! Tests of the output stage ([`super`]).

use super::*;
use audivane_protocol::output_stage::{ImpedancePoint, OutputResonance};

/// A parallel RLC peak: `R = peak`, `L = R / (ω0 Q)`, `C = 1 / (ω0² L)`.
fn par_rlc(s: Complex64, f0: f64, peak: f64, q: f64) -> Complex64 {
    let w0 = TAU * f0;
    let l = peak / (w0 * q);
    let c = 1.0 / (w0 * w0 * l);
    1.0 / (1.0 / peak + 1.0 / (s * l) + s * c)
}

/// `jωLe + (L2 ∥ R2)`.
fn lr2(s: Complex64, le: f64, l2: f64, r2: f64) -> Complex64 {
    s * le + 1.0 / (1.0 / (s * l2) + 1.0 / r2)
}

pub(crate) fn ported(f: f64) -> Complex64 {
    let s = Complex64::new(0.0, TAU * f);
    5.8 + lr2(s, 0.15e-3, 0.6e-3, 6.0)
        + par_rlc(s, 32.0, 14.0, 3.0)
        + par_rlc(s, 95.0, 26.0, 2.5)
        + par_rlc(s, 2_200.0, 6.0, 1.2)
}

pub(crate) fn headphone(f: f64) -> Complex64 {
    let s = Complex64::new(0.0, TAU * f);
    290.0 + par_rlc(s, 90.0, 330.0, 2.0)
}

/// An electrostatic panel through its step-up transformer: a capacitance
/// with a series resistance.
pub(crate) fn electrostatic(f: f64) -> Complex64 {
    let s = Complex64::new(0.0, TAU * f);
    1.0 / (1.0 / 30.0 + s * 5e-6) + 1.2
}

/// `z` sampled as a curve (with phase, or magnitude only), 10 Hz to
/// 100 kHz.
pub(crate) fn curve(z: impl Fn(f64) -> Complex64, phase: bool) -> LoadRef {
    const N: usize = 240;
    let points = (0..N)
        .map(|i| {
            let hz = 10.0 * 10f64.powf(4.0 * i as f64 / (N - 1) as f64);
            let v = z(hz);
            ImpedancePoint {
                hz,
                ohm: v.norm(),
                deg: phase.then(|| v.arg().to_degrees()),
            }
        })
        .collect();
    LoadRef::Curve(ImpedanceCurve {
        name: "test".into(),
        points,
    })
}

pub(crate) fn stage(
    rs: f64,
    r: f64,
    low: Option<f64>,
    high: Option<(f64, f64)>,
    load: LoadRef,
) -> OutputStage {
    OutputStage {
        feedback: None,
        enabled: true,
        preset: None,
        source_ohm: rs,
        nominal_ohm: r,
        low_hz: low,
        high: high.map(|(hz, q)| OutputResonance { hz, q }),
        load: Some(load),
    }
}

/// The reference network into the ported 2-way.
pub(crate) fn speaker_set() -> OutputStage {
    stage(
        3.0,
        8.0,
        Some(15.0),
        Some((40_000.0, 0.7)),
        curve(ported, true),
    )
}

pub(crate) fn headphone_set() -> OutputStage {
    stage(100.0, 300.0, None, None, curve(headphone, true))
}

fn db(c: Complex64) -> f64 {
    20.0 * c.norm().log10()
}

#[test]
fn the_response_matches_the_reference_numbers() {
    let r = Response::new(&speaker_set()).unwrap();
    for (f, want) in [(20.0, -2.5), (95.0, 1.3), (500.0, -0.9), (20_000.0, 2.3)] {
        let got = db(r.target(f));
        assert!(
            (got - want).abs() <= 0.1,
            "{f} Hz: {got:+.3} dB, want {want:+.1}"
        );
    }
    // The divider's midband cost, 20 log10 of the log mean.
    assert!((r.reference_db + 2.273).abs() < 0.01, "{}", r.reference_db);
    let r = Response::new(&headphone_set()).unwrap();
    let got = db(r.target(95.0));
    assert!((got - 1.2).abs() <= 0.1, "{got}");
    assert!((r.reference_db + 2.529).abs() < 0.01, "{}", r.reference_db);
}

#[test]
fn the_interpolated_load_follows_the_model() {
    let load = match curve(ported, true) {
        LoadRef::Curve(c) => Load::new(&c),
        _ => unreachable!(),
    };
    for f in [20.0, 33.0, 95.0, 700.0, 2_200.0, 9_000.0, 19_000.0] {
        let r = load.z(f) / ported(f);
        assert!(
            r.norm().ln().abs() < 1e-3 && r.arg().abs() < 1e-3,
            "{f}: {r}"
        );
    }
}

#[test]
fn the_minimum_phase_of_a_magnitude_only_curve_is_the_phase() {
    // A minimum-phase impedance: its derived phase is close to its own
    // (the curve stops at 10 Hz and 100 kHz, so the edges differ a little).
    for z in [ported as fn(f64) -> Complex64, headphone, electrostatic] {
        let load = match curve(z, false) {
            LoadRef::Curve(c) => Load::new(&c),
            _ => unreachable!(),
        };
        for f in [50.0, 95.0, 1_000.0, 5_000.0, 15_000.0] {
            let got = load.z(f).arg().to_degrees();
            let want = z(f).arg().to_degrees();
            assert!((got - want).abs() < 2.0, "{f} Hz: {got:.2} vs {want:.2}");
        }
    }
}

#[test]
fn the_bode_kernel_integral_is_continuous_and_right() {
    // Its two forms meet at 0.5; the total is π²/4.
    let below = bode_kernel_integral(0.5 - 1e-12);
    let above = bode_kernel_integral(0.5 + 1e-12);
    assert!((below - above).abs() < 1e-10, "{below} {above}");
    assert!((bode_kernel_integral(60.0) - PI * PI / 4.0).abs() < 1e-12);
    // Against a midpoint sum of ln coth(v/2) on 0.5..2.
    let n = 200_000;
    let h = 1.5 / n as f64;
    let sum: f64 = (0..n)
        .map(|i| {
            let v = 0.5 + (i as f64 + 0.5) * h;
            (1.0 / (v / 2.0).tanh()).ln() * h
        })
        .sum();
    let got = bode_kernel_integral(2.0) - bode_kernel_integral(0.5);
    assert!((got - sum).abs() < 1e-9, "{got} {sum}");
}

#[test]
fn extrapolation_stays_passive() {
    let load = match curve(electrostatic, true) {
        LoadRef::Curve(c) => Load::new(&c),
        _ => unreachable!(),
    };
    for f in [0.5, 2.0, 150_000.0, 400_000.0, 1e6] {
        let z = load.z(f);
        assert!(z.re >= 0.0 && z.norm().is_finite(), "{f}: {z}");
    }
    // Above the top it grows (or falls) no faster than f.
    let (a, b) = (load.z(200_000.0).norm(), load.z(400_000.0).norm());
    assert!(b / a <= 2.0 + 1e-9 && a / b <= 2.0 + 1e-9, "{a} {b}");
}

#[test]
fn a_missing_archetype_is_an_error_naming_it() {
    let mut s = speaker_set();
    s.load = None;
    match (Response::new(&s), load_preset(DEFAULT_LOAD)) {
        (Ok(_), Some(_)) => {}
        (Err(e), None) => assert!(e.contains(DEFAULT_LOAD), "{e}"),
        (r, p) => panic!("{:?} with the archetype {}", r.err(), p.is_some()),
    }
    s.load = Some(LoadRef::Archetype { id: "nope".into() });
    assert!(Response::new(&s).unwrap_err().contains("nope"));
}

/// A full-range driver: little inductance, a bass peak, nothing above.
pub(crate) fn fullrange(f: f64) -> Complex64 {
    let s = Complex64::new(0.0, TAU * f);
    6.5 + lr2(s, 0.4e-3, 2e-3, 30.0) + par_rlc(s, 60.0, 45.0, 5.0)
}

/// Every rate the engine runs at.
const RATES: [f64; 10] = [
    44_100.0, 48_000.0, 88_200.0, 96_000.0, 176_400.0, 192_000.0, 352_800.0, 384_000.0, 705_600.0,
    768_000.0,
];

#[test]
fn the_fit_holds_its_tolerance_and_its_ceiling_at_every_rate() {
    let transformer = Some(15.0);
    let leakage = Some((40_000.0, 0.7));
    let stages = [
        ("ported", speaker_set()),
        ("headphone", headphone_set()),
        (
            "electrostatic",
            stage(
                0.8,
                8.0,
                Some(8.0),
                Some((60_000.0, 0.7)),
                curve(electrostatic, true),
            ),
        ),
        (
            "fullrange",
            stage(3.0, 8.0, transformer, leakage, curve(fullrange, true)),
        ),
        (
            "ported, magnitude only",
            stage(3.0, 8.0, transformer, leakage, curve(ported, false)),
        ),
    ];
    // Each (stage, rate) on its own thread: the fits are independent.
    let jobs: Vec<_> = stages
        .iter()
        .flat_map(|(name, s)| RATES.iter().map(move |&rate| (*name, s, rate)))
        .collect();
    let failures: Vec<String> = std::thread::scope(|scope| {
        let handles: Vec<_> = jobs
            .iter()
            .map(|&(name, s, rate)| scope.spawn(move || check_fit(name, s, rate)))
            .collect();
        handles
            .into_iter()
            .filter_map(|h| h.join().unwrap().err())
            .collect()
    });
    assert!(failures.is_empty(), "{failures:#?}");
}

/// The fit of `s` at `rate` against the circuit's magnitude through 20 kHz,
/// its phase reference (the circuit's at 88.2 kHz and up when it meets),
/// and the ceiling from 20 kHz to Nyquist, checked on a grid of its own.
fn check_fit(name: &str, s: &OutputStage, rate: f64) -> Result<(), String> {
    let f = filter(s, rate).unwrap();
    let resp = Response::new(s).unwrap();
    let (err_db, deg) = f.error();
    let phase = f.phase_reference();
    eprintln!(
        "{name} at {rate}: {err_db:.4} dB {deg:.3} deg ({phase:?}), above band {:+.2} dB, {} poles",
        f.above_band_db(),
        f.poles()
    );
    let mut e_db = 0.0f64;
    let mut inband_max = f64::NEG_INFINITY;
    for i in 0..2000 {
        let hz = 20.0 * 1000f64.powf(i as f64 / 1999.0);
        let t = db(resp.target(hz));
        inband_max = inband_max.max(t);
        e_db = e_db.max((db(f.response(hz)) - t).abs());
    }
    let nyq = 0.5 * rate;
    let mut over = f64::NEG_INFINITY;
    for i in 0..4000 {
        let hz = 20_000.0 + (nyq - 20_000.0) * i as f64 / 3999.0;
        let ceiling = db(resp.target(hz)).min(inband_max) + 1.0;
        over = over.max(db(f.response(hz)) - ceiling);
    }
    let mut why = Vec::new();
    if e_db > FIT_TOL_DB || err_db > FIT_TOL_DB {
        why.push(format!("magnitude {e_db:.4} dB"));
    }
    if deg > FIT_TOL_DEG {
        why.push(format!("phase {deg:.3} deg"));
    }
    if over > 0.0 {
        why.push(format!("{over:+.3} dB over the ceiling"));
    }
    if rate < 88_000.0 && phase != OutputPhaseReference::MinimumPhase {
        why.push("the circuit phase below 88.2 kHz".into());
    }
    if why.is_empty() {
        Ok(())
    } else {
        Err(format!("{name} at {rate}: {}", why.join(", ")))
    }
}

#[test]
fn the_bound_is_the_l1_norm() {
    for rate in [44_100.0, 96_000.0, 768_000.0] {
        let f = filter(&speaker_set(), rate).unwrap();
        // The impulse response, and the input sign(h[N − n]) that lines it
        // up at sample N.
        let n = 1 << 20;
        let mut h = vec![0.0; n];
        h[0] = 1.0;
        let mut st = vec![0.0; f.stride()];
        f.run(&mut st, &mut h);
        let mut x: Vec<f64> = (0..n).map(|i| h[n - 1 - i].signum()).collect();
        let mut st = vec![0.0; f.stride()];
        f.run(&mut st, &mut x);
        let peak = x[n - 1];
        assert!(peak <= f.l1(), "{rate}: {peak} > {}", f.l1());
        assert!(
            peak >= f.l1() * (1.0 - 1e-4),
            "{rate}: {peak} vs {}",
            f.l1()
        );
    }
}

/// A network that blocks DC (a transformer's primary, or a feedback
/// loop's bass roll-off) is realised with an exact zero at DC at every
/// rate: a held input settles to under -180 dB (rounding), where the free
/// least squares left a few percent, and the 192 kHz circuit fits' fast
/// poles leave no huge cancelling coefficients (rounding noise in the
/// sections). One that passes DC keeps passing it.
#[test]
fn a_dc_blocking_network_blocks_dc_when_realised() {
    let mut feedback = stage(3.0, 8.0, Some(3.0), None, curve(ported, true));
    feedback.feedback = Some(audivane_protocol::output_stage::OutputFeedback {
        db: 20.0,
        open_loop_low_hz: 1.0,
    });
    // set_amp's transformer into an electrostatic: at 192 kHz its circuit
    // fit has a pole far above Nyquist.
    let mut set_amp = crate::harmonics::fitted_system("set_amp")
        .output_stage
        .unwrap();
    set_amp.load = Some(audivane_protocol::output_stage::LoadRef::Archetype {
        id: "electrostatic".into(),
    });
    let stages = [
        set_amp,
        stage(
            3.0,
            8.0,
            Some(2.5),
            Some((33_000.0, 0.707)),
            curve(ported, true),
        ),
        stage(
            0.8,
            8.0,
            Some(6.0),
            Some((146_000.0, 0.75)),
            curve(fullrange, true),
        ),
        feedback,
    ];
    let jobs: Vec<_> = stages
        .iter()
        .flat_map(|s| RATES.iter().map(move |&rate| (s, rate)))
        .collect();
    let failures: Vec<String> = std::thread::scope(|scope| {
        let handles: Vec<_> = jobs
            .iter()
            .map(|&(s, rate)| {
                scope.spawn(move || {
                    assert!(Response::new(s).unwrap().blocks_dc());
                    let f = filter(s, rate).unwrap();
                    let dc = f.response(0.0).norm();
                    let mid = f.response(1_000.0).norm();
                    let largest = f.coefficients().fold(0.0, |m: f64, c| m.max(c.abs()));
                    (dc > 1e-9 * mid || largest > 1e3).then(|| {
                        format!("{rate}: DC at {dc:e} of {mid}, coefficients up to {largest:e}")
                    })
                })
            })
            .collect();
        handles
            .into_iter()
            .filter_map(|h| h.join().unwrap())
            .collect()
    });
    assert!(failures.is_empty(), "{failures:#?}");
    let open = stage(0.27, 8.0, None, None, curve(ported, true));
    assert!(!Response::new(&open).unwrap().blocks_dc());
    let f = filter(&open, 48_000.0).unwrap();
    assert!(f.response(0.0).norm() > 0.5 * f.response(1_000.0).norm());
}
