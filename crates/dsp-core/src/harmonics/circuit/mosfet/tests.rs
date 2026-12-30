use super::*;
use audivane_protocol::circuit::MOSFET_FOLLOWER_REFERENCE;

fn load8() -> Load {
    Load::new(&ImpedanceCurve {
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
}

/// A +12 dBFS 1 kHz sine into 8 ohm clips the way the study's does:
/// the positive half at the rail (+19.8 V), the negative where the JFET
/// leaves saturation (-14.7 V, before the sink's -I_q R at -16 V).
#[test]
fn clipping_reaches_the_rails_and_the_jfet_leaves_saturation_first() {
    let rate = 192_000.0;
    let mut a = Amp::new(&MOSFET_FOLLOWER_REFERENCE, &load8(), rate).unwrap();
    let w = TAU * 1000.0 / rate;
    let (mut hi, mut lo) = (f64::MIN, f64::MAX);
    for i in 0..(0.4 * rate) as usize {
        let _ = a.tick(4.0 * (w * i as f64).cos(), 1, ITER, 3 * ITER);
        // The physical load voltage (the outputs are in volts; the
        // sample out is normalised).
        let v = a.out[O_OUT];
        hi = hi.max(v);
        lo = lo.min(v);
    }
    println!("+12 dBFS 1 kHz 8 ohm: load peaks {hi:+.2} / {lo:+.2} V (study +19.78 / -14.71)");
    assert!((19.4..=20.0).contains(&hi), "{hi}");
    assert!((-15.2..=-14.3).contains(&lo), "{lo}");
}

#[test]
fn sink_matches_tanh_and_body_diode_through_saturation() {
    let iq = 1.975;
    for v in (-800..=800)
        .map(|i| f64::from(i) / 10.0)
        .chain([20.0_f64.next_down(), 20.0_f64.next_up()])
    {
        let t = v.tanh();
        let (b, db) = diode(-v, 0.6, 0.02);
        assert_eq!(
            current_sink(v, iq),
            (iq * t - b, iq * (1.0 - t * t) + db),
            "{v}"
        );
    }
}

#[test]
fn gate_drain_charge_and_slope_match_powf() {
    for k in 0..12 {
        for i in 0..=2048 {
            let b = 2.0_f64.powi(k) * (1.0 + f64::from(i) / 2048.0);
            for b in [b.next_down(), b, b.next_up()] {
                let w = b - 1.0;
                let (q, c) = CGD.q(w);
                let p = b.powf(-CGD.m);
                let scale = CGD.c0 / (1.0 - CGD.m);
                let expected = scale * (b * p - 1.0);
                assert!((c - CGD.c0 * p).abs() <= 1e-13 * CGD.c0 * p, "b={b}");
                // Charge vanishes at b=1. Bound absolute error before cancellation.
                assert!((q - expected).abs() <= 1e-13 * scale * b * p, "b={b}");
            }
        }
    }
    for (cap, w) in [
        (CGD, 4095.0),
        (CGD, 1e8),
        (
            DepletionCap {
                m: CGD.m.next_up(),
                ..CGD
            },
            25.0,
        ),
    ] {
        let b: f64 = 1.0 + w;
        let p = b.powf(-cap.m);
        assert_eq!(
            cap.q(w),
            (cap.c0 / (1.0 - cap.m) * (b * p - 1.0), cap.c0 * p)
        );
    }
}

// Keep the original power law available to this test thread only, including
// during calibration, deck compilation and operating point settlement.
thread_local! {
    pub(super) static POWF_REFERENCE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[test]
fn stock_and_custom_followers_track_powf_output_and_convergence() {
    use crate::harmonics::circuit::custom::{self, Lane, TerminalLoad};
    let rate = 192_000.0;
    let render = |reference| {
        POWF_REFERENCE.set(reference);
        let mut amp = Amp::new(&MOSFET_FOLLOWER_REFERENCE, &load8(), rate).unwrap();
        let deck = custom::mosfet::fixtures::push_pull().unwrap();
        let compiled = custom::compile(&deck, &TerminalLoad::Resistor(8.0), rate).unwrap();
        let mut lane = Lane::new(&compiled);
        let mut samples = Vec::new();
        for i in 0..6144 {
            let phase = TAU * f64::from(i) / rate;
            let signal = 0.8 * (1_000.0 * phase).sin() + 0.2 * (13_000.0 * phase).sin();
            let drive = [0.2, 1.0, 2.0, 0.1][i as usize / 1536];
            let (stock, iterations) = amp.tick(drive * signal, 1, ITER, 3 * ITER);
            let tick = lane.tick(14.0 * drive.min(1.0) * signal);
            samples.push((
                [stock.unwrap(), tick.out.unwrap()],
                (
                    iterations,
                    (tick.kind, tick.evals, tick.invalid, tick.reason),
                ),
            ));
        }
        POWF_REFERENCE.set(false);
        samples
    };
    let mut peak = [0.0_f64; 2];
    let mut changed = 0;
    let mut totals = [0usize; 2];
    let mut max_delta = 0;
    for (i, ((a, work), (b, original))) in render(false).into_iter().zip(render(true)).enumerate() {
        assert_eq!(work.1, original.1, "custom sample {i}");
        changed += usize::from(work.0 != original.0);
        totals[0] += work.0;
        totals[1] += original.0;
        max_delta = max_delta.max(work.0.abs_diff(original.0));
        for path in 0..2 {
            peak[path] = peak[path].max((a[path] - b[path]).abs());
        }
    }
    println!(
        "peak difference [stock normalized, custom V] {peak:?}, stock iterations [table, powf] {totals:?}, changed {changed}, max delta {max_delta}"
    );
    // At clipping, roundoff can move a residual across Newton's stopping
    // threshold. Require convergence on every tick and bound the extra work.
    assert!(max_delta <= 1 && changed <= 6 && totals[0] <= totals[1] + 6);
    assert!(peak[0] < 1e-9 && peak[1] < 1e-9, "{peak:?}");
}
