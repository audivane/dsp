use super::step::{Frame, Step};
use super::*;
use std::f64::consts::TAU;

const RATE: usize = 192_000;
const REFERENCE_RATE: usize = 768_000;
const CAP: usize = 32;

fn resistor(parts: Parts, rate: usize, ohm: f64) -> FeedbackAmp {
    FeedbackAmp::new(parts, LoadFit::resistor(ohm), rate as f64, 1).unwrap()
}

fn tone(f: f64, i: usize, rate: usize) -> f64 {
    (TAU * f * i as f64 / rate as f64).sin()
}

fn measure<const DENSE: bool>(
    amp: &mut FeedbackAmp,
    frequency: f64,
    amplitude: f64,
    rail: Option<[f64; 2]>,
) -> (Vec<f64>, usize) {
    let rate = amp.h.recip().round() as usize;
    let mut output = Vec::with_capacity(rate / 50);
    let fails_at_start = amp.stats.held;
    let mut last = 0.0;
    for i in 0..rate / 10 + rate / 50 {
        let input = amplitude * tone(frequency, i, rate);
        let next = if DENSE {
            let rails = rail.unwrap_or_else(|| amp.rail());
            let (v, _) = amp.tick_at::<true>(input, rails, 0.0, CAP);
            if rail.is_none() {
                amp.advance_supply(amp.draw().0);
            }
            v
        } else {
            amp.tick(input, rail, CAP).0
        };
        if let Some(value) = next {
            last = value;
        }
        if i >= rate / 10 {
            output.push(last);
        }
    }
    (output, (amp.stats.held - fails_at_start) as usize)
}

fn bin(samples: &[f64], f: f64, rate: usize) -> f64 {
    let phase = TAU * f / rate as f64;
    let (sine, cosine) = samples
        .iter()
        .enumerate()
        .fold((0.0, 0.0), |(s, c), (i, &v)| {
            let (a, b) = (phase * i as f64).sin_cos();
            (s + v * a, c + v * b)
        });
    2.0 * sine.hypot(cosine) / samples.len() as f64
}

fn thd(samples: &[f64], f: f64, rate: usize, band: f64) -> f64 {
    let max_order = (band / f) as usize;
    let energy = (2..=max_order)
        .map(|k| bin(samples, k as f64 * f, rate).powi(2))
        .sum::<f64>();
    energy.sqrt() / bin(samples, f, rate)
}

#[test]
fn input_network_preserves_the_source_voltage() {
    let parts = Parts {
        input_cap_uf: 0.1,
        input_bias_ohm: 1_000.0,
        ..REFERENCE
    };
    let rate = 48_000;
    let rails = [36.0, 34.0];
    let frequency = 400.0;
    let mut amp = resistor(parts, rate, 8.0);
    let mut waveform = Vec::new();
    for i in 0..rate / 10 {
        let envelope = (i as f64 / 1680.0).min(1.0);
        let requested = DRIVE_V * 10_f64.powf(3.0 / 20.0) * envelope * tone(frequency, i, rate);
        let output = amp.tick(requested, Some(rails), ITER).0.unwrap();
        assert_eq!(amp.point.volts[SOURCE], requested);
        if i >= rate / 10 - rate / 50 {
            waveform.push(output);
        }
    }
    assert_eq!(amp.stats.held, 0);
    assert!(thd(&waveform, frequency, rate, 6_000.0) < 0.0001);
}

#[test]
fn failed_overload_renders_both_polarities_without_committing_an_unchecked_point() {
    // Every tier, so a miss at Standard and above stays audible too.
    for rate in [96_000, 192_000, 768_000] {
        let mut amp = resistor(REFERENCE, rate, 8.0);
        let point = amp.point;
        let load = amp.load_state.clone();
        let rail = amp.rail();
        let (positive, used) = amp.tick_at::<false>(6.0, rail, 0.0, 1);
        assert_eq!(used, 1);
        assert_eq!(amp.stats.held, 1);
        let positive = positive.unwrap();
        assert!(
            (0.8 * rail[0]..=rail[0]).contains(&positive),
            "{rate} Hz: {positive} V"
        );
        assert_eq!(amp.point, point);
        assert_eq!(amp.load_state, load);

        let mut supply = amp.supply;
        supply.advance(point.draw, amp.h);
        let negative = amp.skipped(-4.0, None) * SPEAKER_V;
        assert!(
            (-rail[1]..=-0.8 * rail[1]).contains(&negative),
            "{rate} Hz: {negative} V"
        );
        assert_eq!(amp.point, point);
        assert_eq!(amp.load_state, load);
        assert_eq!(amp.rail(), supply.rail());
        assert_eq!(amp.supply.phase(), supply.phase());
    }
}

#[test]
fn credit_skips_do_not_arm_feedback_overload() {
    let mut amp = resistor(REFERENCE, 96_000, 8.0);
    let rail = amp.rail();
    amp.remember_request(-0.4);
    amp.skipped(0.4, Some(rail));
    assert!(!amp.overload_rendering());

    amp.skipped(4.0, Some(rail));
    assert!(amp.overload_output.is_some());
    assert!(!amp.overload_active());

    amp.tick_at::<false>(6.0, rail, 0.0, 1);
    assert!(amp.overload_active());
}

#[test]
fn half_steps_keep_the_full_steps_miller_integration_rule() {
    for damped in [false, true] {
        let mut amp = resistor(REFERENCE, 96_000, 8.0);
        let rails = amp.rail();
        let load = &amp.loads[1];
        let step = Step::new(REFERENCE, amp.h / 2.0, load.g0, false, damped);
        let mut expected_point = amp.point;
        let mut expected_load = amp.load_state.clone();
        let mut expected_budget = Budget::new(ITER);
        let input = 0.04;
        for source in [input / 2.0, input] {
            let mut guess = expected_point.volts;
            guess[INPUT] += source - guess[SOURCE];
            guess[SOURCE] = source;
            let frame = Frame {
                load_current: load.history(&expected_load),
                injection: 0.0,
            };
            expected_point = step
                .solve::<false>(guess, &expected_point, frame, ITER, &mut expected_budget)
                .unwrap();
            load.commit(&mut expected_load, expected_point.volts[SPEAKER]);
        }

        let mut budget = Budget::new(ITER);
        assert_eq!(
            amp.retry_frame::<false>(input, rails, 0.0, damped, &mut budget),
            Some(expected_point.volts[SPEAKER])
        );
        assert_eq!(amp.point, expected_point);
        assert_eq!(amp.load_state, expected_load);
        assert_eq!(amp.damped, damped);
        assert_eq!(amp.stats.halves, 1);
        assert_eq!(budget.used(), expected_budget.used());
    }
}

#[test]
fn sparse_newton_agrees_with_pivoted_dense_newton_on_the_same_grid() {
    let rail = [37.0; 2];
    let mut sparse = resistor(REFERENCE, RATE, 8.0);
    let mut dense = sparse.clone();
    for i in 0..RATE / 100 {
        let x = 0.75 * tone(1000.0, i, RATE) + 0.25 * tone(7_000.0, i, RATE);
        let a = sparse.tick_at::<false>(x, rail, 0.0, CAP).0.unwrap();
        let b = dense.tick_at::<true>(x, rail, 0.0, CAP).0.unwrap();
        assert!((a - b).abs() < 1e-7, "sample {i}: {a}, {b}");
    }
    // The fill-in storage factors and reuses the circuit Jacobian like a
    // pivoted dense solve.
    let step = &sparse.steps[0];
    let history = step.history(&sparse.point);
    let frame = Frame {
        load_current: 0.0,
        injection: 0.0,
    };
    let mut limits = solver::JunctionLimits::from(&sparse.point.volts);
    let ev = step.evaluate(&sparse.point.volts, &history, frame, &mut limits);
    let a = step.jacobian(&ev);
    let rhs: Vector = std::array::from_fn(|i| 1e-3 * (0.37 * i as f64).sin());
    let (mut lu, mut sparse_x) = (a, rhs);
    assert!(matrix::solve(&mut lu, &mut sparse_x));
    let mut reused = rhs;
    matrix::reuse(&lu, &mut reused);
    let mut dense_x = rhs;
    assert!(super::super::solver::dk::solve_k(
        &mut a.dense(),
        &mut dense_x
    ));
    let scale = dense_x.iter().fold(0.0_f64, |m, x| m.max(x.abs()));
    for ((x, y), z) in sparse_x.iter().zip(dense_x).zip(reused) {
        assert!((x - y).abs() <= 1e-9 * scale, "{x} vs {y}");
        assert_eq!(x.to_bits(), z.to_bits());
    }
}

#[test]
fn quiescent_current_controls_crossover_and_low_level_distortion_is_odd() {
    fn sweep<const DENSE: bool>(rate: usize) -> [(f64, f64, f64); 3] {
        [185.0, REFERENCE.bias_trim_ohm, 100.0].map(|bias_trim_ohm| {
            let parts = Parts {
                bias_trim_ohm,
                ..REFERENCE
            };
            let mut amp = resistor(parts, rate, 8.0);
            let iq = (amp.point.volts[EN] - amp.point.volts[OUT]) / parts.emitter_ohm;
            let (wave, misses) = measure::<DENSE>(&mut amp, 2_000.0, 0.5, Some([37.0; 2]));
            assert_eq!(misses, 0);
            let distortion = thd(&wave, 2_000.0, rate, 20_000.0);
            let h2_over_h3 = bin(&wave, 4_000.0, rate) / bin(&wave, 6_000.0, rate);
            (iq, distortion, h2_over_h3)
        })
    }
    let live = sweep::<false>(RATE);
    let reference = sweep::<true>(REFERENCE_RATE);
    let low = sweep::<false>(RATE / 2);
    for ((_, measured, _), (_, dense, _)) in low.into_iter().zip(reference) {
        assert!((measured / dense - 1.0).abs() < 0.06);
    }
    for [
        (iq_under, under, _),
        (iq, optimal, even_odd),
        (iq_over, over, _),
    ] in [live, reference]
    {
        eprintln!(
            "Bias comparison: Iq {iq_under:.4}, {iq:.4}, {iq_over:.4} A; THD {under:.7}, {optimal:.7}, {over:.7}; H2/H3 {even_odd:.4}"
        );
        assert!(iq_under < 0.01 && (0.08..0.12).contains(&iq) && iq_over > 0.15);
        assert!(optimal < 1e-5 && optimal < under && optimal < over);
        assert!(even_odd < 0.5);
    }
}

#[test]
fn reference_tracks_the_published_distortion_trend_at_50_watts() {
    // The 768 kHz run shares the same devices and topology. It checks
    // integration and Newton accuracy. The independent comparison is
    // Self, Electronics World + Wireless World, February 1994, Fig. 6.
    // Its 80 kHz bandwidth THD+N curve at 50 W/8 ohms reads about 0.001%
    // at 1 kHz and 0.006% at 10 kHz. Allow for the measurement noise floor
    // and generic transistor replacements. The second power point checks
    // the model's load line, not a second trace from that figure.
    const FEBRUARY_THD_N: [f64; 2] = [0.00001, 0.00006];
    let sweep = |amplitude| {
        [1_000.0, 10_000.0].map(|frequency| {
            let mut amp = resistor(REFERENCE, REFERENCE_RATE, 8.0);
            let (wave, misses) = measure::<true>(&mut amp, frequency, amplitude, Some([37.0; 2]));
            assert_eq!(misses, 0);
            let reference_thd = thd(&wave, frequency, REFERENCE_RATE, 80_000.0);
            let level = bin(&wave, frequency, REFERENCE_RATE);
            let mut live = resistor(REFERENCE, RATE, 8.0);
            let (wave_live, live_misses) = measure::<false>(&mut live, frequency, amplitude, Some([37.0; 2]));
            assert_eq!(live_misses, 0);
            let live_thd = thd(&wave_live, frequency, RATE, 80_000.0);
            eprintln!("{frequency:.0} Hz {:.2} W: {reference_thd:.7} reference, {live_thd:.7} standard THD", level.powi(2) / 16.0);
            assert!((bin(&wave_live, frequency, RATE) / level - 1.0).abs() < 0.005);
            assert!(live_thd / reference_thd < 2.0 && reference_thd / live_thd < 2.0);
            // The lower solver tier has a 48 kHz Nyquist frequency. Compare
            // both clocks below that limit.
            let low_rate = RATE / 2;
            let mut low = resistor(REFERENCE, low_rate, 8.0);
            let (wave, misses) = measure::<false>(&mut low, frequency, amplitude, Some([37.0; 2]));
            assert_eq!(misses, 0);
            assert!((bin(&wave, frequency, low_rate) / level - 1.0).abs() < 0.01);
            let low_thd = thd(&wave, frequency, low_rate, 40_000.0);
            eprintln!("{frequency:.0} Hz low-tier THD {low_thd:.7} (40 kHz bandwidth)");
            assert!(low_thd < 4.0 * live_thd);
            reference_thd
        })
    };
    let [low, high] = sweep(1.5);
    for (simulated, measured) in [low, high].into_iter().zip(FEBRUARY_THD_N) {
        assert!((0.25..2.5).contains(&(simulated / measured)));
    }
    assert!(high > 3.0 * low);
    let [lower_power_low, lower_power_high] = sweep(0.75);
    assert!(lower_power_low < 3.0 * low && lower_power_high < 3.0 * high);
}

#[test]
fn heavier_load_sags_the_bridge_fed_rails_and_adds_sidebands() {
    fn sweep<const DENSE: bool>(rate: usize) -> [(f64, f64); 2] {
        [8.0, 4.0].map(|r| {
            let mut amp = resistor(REFERENCE, rate, r);
            let (wave, misses) = measure::<DENSE>(&mut amp, 1000.0, 1.4, None);
            assert_eq!(misses, 0);
            let rail = amp.rail()[0];
            let (fixed, _) = measure::<DENSE>(
                &mut resistor(REFERENCE, rate, r),
                1000.0,
                1.4,
                Some([37.0; 2]),
            );
            // Subtract the fixed-rail render before taking bins so the
            // input coupling capacitor's settling tail cancels.
            let ripple: Vec<_> = wave.iter().zip(fixed).map(|(a, b)| a - b).collect();
            let side =
                (bin(&ripple, 900.0, rate) + bin(&ripple, 1100.0, rate)) / bin(&wave, 1000.0, rate);
            (rail, side)
        })
    }
    let live = sweep::<false>(RATE);
    let reference = sweep::<true>(REFERENCE_RATE);
    for [(rail_8, side_8), (rail_4, side_4)] in [live, reference] {
        eprintln!("4/8 ohm rail {rail_4:.2}/{rail_8:.2}V, sidebands {side_4:.7}/{side_8:.7}");
        assert!(rail_8 - rail_4 > 0.5);
        assert!(side_4 > side_8 && side_8 > 3e-7);
    }
    for (a, b) in live.into_iter().zip(reference) {
        assert!((a.0 - b.0).abs() < 0.1);
    }
}

#[test]
fn output_impedance_rises_with_the_damped_coil() {
    fn impedance<const DENSE: bool>(rate: usize, f: f64, inductance: f64) -> f64 {
        let parts = Parts {
            output_coil_uh: inductance,
            ..REFERENCE
        };
        // Negligible shunt load so the current injection measures the
        // output driving-point impedance.
        let mut amp = resistor(parts, rate, 1e6);
        let rail = amp.rail();
        let mut wave = Vec::new();
        for i in 0..rate / 25 {
            let inject = 0.01 * tone(f, i, rate);
            let (v, _) = amp.tick_at::<DENSE>(0.0, rail, inject, CAP);
            if i >= rate / 50 {
                wave.push(v.unwrap());
            }
        }
        bin(&wave, f, rate) / 0.01
    }

    let live = [
        impedance::<false>(RATE, 100.0, REFERENCE.output_coil_uh),
        impedance::<false>(RATE, 10_000.0, REFERENCE.output_coil_uh),
    ];
    let reference = [
        impedance::<true>(REFERENCE_RATE, 100.0, REFERENCE.output_coil_uh),
        impedance::<true>(REFERENCE_RATE, 10_000.0, REFERENCE.output_coil_uh),
    ];
    eprintln!("Output impedance in ohms at 100 Hz and 10 kHz: {live:?} / {reference:?}");
    for [low, high] in [live, reference] {
        assert!((0.004..0.020).contains(&low) && high > 3.0 * low);
    }
    assert!((live[0] - reference[0]).abs() < 0.001);
    assert!((live[1] - reference[1]).abs() < 0.005);
    assert!(live[1] > 1.3 * impedance::<false>(RATE, 10_000.0, 0.1));
}

#[test]
fn rail_overload_sticks_and_recovers() {
    assert_rail_overload_recovery(false);
}

#[cfg(feature = "qualification")]
#[test]
fn qualification_rail_overload_recovers_over_the_full_second() {
    assert_rail_overload_recovery(true);
}

fn assert_rail_overload_recovery(full_second: bool) {
    fn burst<const DENSE: bool>(rate: usize, full_second: bool) -> (f64, f64, usize) {
        let mut amp = resistor(REFERENCE, rate, 8.0);
        let rail = amp.rail();
        let mut clip_peak: f64 = 0.0;
        let mut recover_peak: f64 = 0.0;
        let mut missed = 0;
        let mut settled_frames = 0;
        for i in 0..rate {
            let over = i < rate / 100;
            let t = i as f64 / rate as f64;
            let edge = (t.min(0.010 - t) / 0.0002).clamp(0.0, 1.0);
            let x = 2.0 * (1.0 - (std::f64::consts::PI * edge).cos());
            let (value, _) = amp.solve_frame::<DENSE>(x, rail, 0.0, 96);
            if let Some(v) = value {
                if over {
                    clip_peak = clip_peak.max(v);
                } else if i > rate / 100 + rate / 1_000 {
                    recover_peak = recover_peak.max(v.abs());
                    // A contiguous final window distinguishes full recovery
                    // from a momentary crossing of the quiet threshold.
                    if v.abs() < 0.15 {
                        settled_frames += 1;
                    } else {
                        settled_frames = 0;
                    }
                    if !full_second && settled_frames >= rate / 20 {
                        break;
                    }
                }
            } else {
                missed += 1;
                settled_frames = 0;
            }
        }
        eprintln!(
            "end of recovery: {} V, missed {missed}",
            amp.point.volts[SPEAKER]
        );
        assert!(amp.point.volts[SPEAKER].abs() < 0.15);
        assert!(full_second || settled_frames >= rate / 20);
        (clip_peak, recover_peak, missed)
    }
    let standard = burst::<false>(RATE, full_second);
    let reference = burst::<true>(REFERENCE_RATE, full_second);
    for (clip, recovery, missed) in [standard, reference] {
        eprintln!(
            "Overload peak {clip:.3} V, recovery excursion {recovery:.3} V, {missed} missed samples"
        );
        assert!((32.0..38.0).contains(&clip) && recovery < 10.0);
        assert_eq!(missed, 0);
    }
    assert!((standard.0 - reference.0).abs() < 0.5);
    assert!((standard.1 - reference.1).abs() < 0.5);
}

#[test]
fn miller_capacitor_and_tail_current_set_the_slew_rate() {
    fn slew<const DENSE: bool>(rate: usize, miller_pf: f64, drive: f64) -> (f64, f64, f64) {
        let mut amp = resistor(
            Parts {
                miller_pf,
                tail_ma: 4.0,
                ..REFERENCE
            },
            rate,
            8.0,
        );
        let rails = amp.rail();
        let mut last = amp.point.volts[MILLER_IN] - amp.point.volts[VAS];
        let mut peak = 0.0_f64;
        let mut wave = Vec::new();
        for i in 0..rate / 200 {
            let x = drive * tone(20_000.0, i, rate);
            let (value, used) = amp.tick_at::<DENSE>(x, rails, 0.0, 96);
            assert!(
                value.is_some(),
                "rate {rate}, sample {i}, cap {miller_pf} pF, used {used}"
            );

            let next = amp.point.volts[MILLER_IN] - amp.point.volts[VAS];
            if i >= rate / 1000 {
                peak = peak.max((next - last) * rate as f64);
                wave.push(value.unwrap());
            }
            last = next;
        }
        let fundamental = bin(&wave, 20_000.0, rate);
        (peak, bin(&wave, 60_000.0, rate) / fundamental, fundamental)
    }
    // Self, Electronics World + Wireless World, September 1994,
    // p. 761, Fig. 1: the published 4 mA / 100 pF predicts 40 V/us.
    // The measured positive/negative limits are +21 and -48 V/us.
    // A rated 20 kHz sine needs about 3.6 V/us, below either limit.
    for (slope, h3, peak) in [
        slew::<false>(RATE, REFERENCE.miller_pf, 1.5),
        slew::<true>(REFERENCE_RATE, REFERENCE.miller_pf, 1.5),
    ] {
        assert!((3.3e6..4.1e6).contains(&slope));
        assert!(h3 < 0.0003 && (27.7..28.6).contains(&peak));
    }
    let standard = slew::<false>(RATE, 1000.0, 1.68);
    let reference = slew::<true>(REFERENCE_RATE, 1000.0, 1.68);
    let faster = slew::<true>(REFERENCE_RATE, 250.0, 1.68);
    eprintln!("Miller slew (V/s) and H3: {standard:?} / {reference:?}; 250 pF {faster:?}");
    assert!((2.0e6..4.0e6).contains(&reference.0));
    assert!((standard.0 / reference.0 - 1.0).abs() < 0.15);
    assert!(faster.0 > 1.05 * reference.0 && reference.1 > 2.0 * faster.1);
}

#[test]
fn a_rejected_sample_leaves_the_reactive_state_usable() {
    let mut amp = resistor(REFERENCE, RATE, 8.0);
    let before = amp.point.volts;
    let external = Some(amp.rail());
    assert_eq!(amp.tick(12.0, external, 0), (None, 0));
    assert_eq!(amp.point.volts, before);
    assert!(amp.tick(f64::NAN, external, CAP).0.unwrap().abs() < 0.05);
    amp.reset();
    assert_eq!(amp.point.volts, amp.idle.volts);
}

#[test]
fn current_source_delivers_the_set_current_and_rolls_off_at_compliance() {
    let (standing, _) = current_source(37.0, REFERENCE.tail_ma * 0.001, 150.0);
    assert_eq!(standing, REFERENCE.tail_ma * 0.001);
    let (saturated, _) = current_source(
        0.12 + 150.0 * (REFERENCE.tail_ma * 0.001),
        REFERENCE.tail_ma * 0.001,
        150.0,
    );
    assert!(saturated.abs() < 0.001 * standing);
}

#[test]
fn playback_recovers_from_treble_overload() {
    assert_treble_overload_recovery(176_400, (4.0, 10_000.0, 4.0, 100.0, 1.0), 40);
    assert_treble_overload_recovery(192_000, (1.5, 20_000.0, 8.0, 1000.0, 10.0), 40);
}

#[cfg(feature = "qualification")]
#[test]
fn qualification_treble_overload_recovery_across_capacitors_and_loads() {
    for (rate, variants) in [
        (
            176_400,
            [
                (4.0, 10_000.0, 4.0, 100.0, 1.0),
                (4.0, 10_000.0, 4.0, 1000.0, 10.0),
            ],
        ),
        (
            192_000,
            [
                (4.0, 10_000.0, 4.0, 100.0, 10.0),
                (1.5, 20_000.0, 8.0, 1000.0, 10.0),
            ],
        ),
    ] {
        for variant in variants {
            assert_treble_overload_recovery(rate, variant, 100);
        }
    }
}

fn assert_treble_overload_recovery(
    rate: usize,
    (drive, hz, load, miller, input_cap): (f64, f64, f64, f64, f64),
    silence_ms: usize,
) {
    use crate::{Stage, harmonics::Harmonics};
    use audivane_protocol::{
        CircuitModel, CircuitSolverRate, HarmonicsDeviceKind, LoadRef, harmonics_system,
    };

    // Standard is the circuit's floor (Low is refused).
    let tier = CircuitSolverRate::Standard;
    let mut config = harmonics_system("class_ab_ss_amp").unwrap().to_config();
    for device in &mut config.devices {
        match &mut device.kind {
            HarmonicsDeviceKind::Source => {
                device.outputs[0].impedance_ohm = 0.0;
                device.outputs[0].nominal_peak_v = drive;
            }
            HarmonicsDeviceKind::Load { .. } => {
                device.inputs[0].impedance = LoadRef::Resistor { ohm: load };
            }
            HarmonicsDeviceKind::Amplifier(amp) => {
                // The Source's voltage alone sets the drive.
                amp.input_gain_db = 0.0;
                let circuit = amp.circuit.as_mut().unwrap();
                circuit.solver_rate = tier;
                let CircuitModel::SsFeedback(parts) = &mut circuit.model else {
                    unreachable!("feedback amp preset");
                };
                parts.miller_pf = miller;
                parts.input_cap_uf = input_cap;
            }
            _ => {}
        }
    }
    let mut stage = Harmonics::try_new(&config, rate as f64, 2).unwrap();
    let latency = stage.latency_frames();
    let burst = rate * 40 / 1_000;
    let resume = burst + rate * silence_ms / 1_000;
    let frames = resume + rate / 50 + latency;
    let render_channel = |phase: f64| {
        (0..frames)
            .map(|i| {
                let (frequency, n, level) = if i < burst {
                    let edge = i.min(burst - i);
                    (
                        hz,
                        i,
                        (0.5 - 0.5
                            * (std::f64::consts::PI
                                * (edge as f64 / (rate as f64 * 0.001)).min(1.0))
                            .cos()),
                    )
                } else if i >= resume {
                    let n = i - resume;
                    let attack = (n as f64 / (rate as f64 * 0.001)).min(1.0);
                    (
                        1000.0,
                        n,
                        0.2 / drive * (0.5 - 0.5 * (std::f64::consts::PI * attack).cos()),
                    )
                } else {
                    return 0.0;
                };
                level * (std::f64::consts::TAU * frequency * n as f64 / rate as f64 + phase).sin()
            })
            .collect::<Vec<_>>()
    };
    let mut left = render_channel(0.0);
    let mut right = render_channel(std::f64::consts::FRAC_PI_2);
    for (a, b) in left.chunks_mut(128).zip(right.chunks_mut(128)) {
        stage.process(&mut [a, b]);
    }
    let label = format!("{rate} {tier:?}, {drive} V {hz} Hz, {input_cap} uF {miller} pF");
    let stats = stage.last_circuit().unwrap().solve_stats();
    assert!(stats.max_iter <= super::CLIP_ITER, "{label}: {stats:?}");
    for audio in [left, right] {
        assert!(
            audio.iter().all(|s| s.is_finite() && s.abs() < 1.55),
            "{label}"
        );
        let quiet = &audio[burst + latency + rate * 5 / 1000..resume];
        let peak = quiet.iter().map(|s| s.abs()).fold(0.0, f64::max);
        assert!(peak < 0.012, "{label}: {peak:.5} FS during silence");
        let opening = &audio[resume..resume + latency + rate / 100];
        let peak = opening.iter().map(|s| s.abs()).fold(0.0, f64::max);
        assert!(peak < 0.18, "{label}: {peak:.5} FS while fading back in");
        let resumed = &audio[resume + latency + rate / 100..];
        let peak = resumed.iter().map(|s| s.abs()).fold(0.0, f64::max);
        assert!(
            (0.10..0.18).contains(&peak),
            "{label}: {peak:.5} FS after recovery"
        );
    }
}

#[test]
fn tapered_overload_releases_into_silence_and_a_quiet_tone() {
    use crate::{Stage, harmonics::Harmonics};
    use audivane_protocol::harmonics_system;

    for (rate, taper_ms, tail_hz) in [(96_000, 5, 0.0), (176_400, 1, 100.0)] {
        let config = harmonics_system("class_ab_ss_amp").unwrap().to_config();
        let mut stage = Harmonics::try_new(&config, rate as f64, 1).unwrap();
        stage.set_master_volume_db(0.0);
        let release = rate / 8;
        let attack = rate * 35 / 1_000;
        let taper = rate * taper_ms / 1_000;
        let ramp = |position: usize, length: usize| {
            0.5 - 0.5 * (0.5 * TAU * position.min(length) as f64 / length as f64).cos()
        };
        let mut audio: Vec<_> = (0..rate / 4)
            .map(|i| {
                if i < release {
                    let carrier = (TAU * (i * 4_000 % rate) as f64 / rate as f64).cos();
                    10_f64.powf(12.0 / 20.0) * ramp(i, attack) * ramp(release - i, taper) * carrier
                } else {
                    0.01 * tone(tail_hz, i - release, rate)
                }
            })
            .collect();
        for block in audio.chunks_mut(128) {
            stage.process(&mut [block]);
        }
        let release = release + stage.latency_frames();
        if tail_hz == 0.0 {
            let peak = audio[release + rate / 200..release + rate / 25]
                .iter()
                .map(|x| x.abs())
                .fold(0.0, f64::max);
            assert!(peak < 0.001, "silence peak {peak:.6} FS");
        } else {
            let step = audio[release..release + rate / 200]
                .windows(2)
                .map(|pair| (pair[1] - pair[0]).abs())
                .fold(0.0, f64::max);
            // The release crossfade ramps out of the clipped estimate at
            // about 0.0048 FS per sample at 144 kHz; at the Standard floor
            // its end meets the tail at 0.0051 FS. A step is anything
            // steeper.
            assert!(step < 0.006, "quiet tail step {step:.6} FS");
        }
    }
}

#[test]
fn isolated_standard_cap_clears_overload_histories() {
    for rate in [RATE / 2, RATE] {
        let mut amp = resistor(REFERENCE, rate, 4.0);
        let tone_frames = rate * 85 / 1000;
        for i in 0..tone_frames + rate / 10 {
            let x = if i < tone_frames {
                4.0 * tone(10_000.0, i, rate)
            } else {
                0.0
            };
            let (output, _) = amp.tick(x, None, super::ITER);
            let voltage = output.unwrap();
            assert!(voltage.is_finite() && voltage.abs() < 42.0, "{voltage} V");
            if i >= tone_frames + rate / 200 {
                assert!(
                    voltage.abs() < 0.08,
                    "{rate} Hz: {voltage} V during silence at frame {i}"
                );
            }
        }
        assert!(amp.stats.held > 0);
    }
}

#[test]
fn rated_treble_stays_within_the_lane_credit_at_the_lower_tier() {
    // Rated 20 kHz treble at the lower tier: no held frames, the output
    // within the rails, and each 128-frame callback within the lane's
    // sustained credit plus its reserve (and the run within the credit).
    let rate = RATE / 2;
    let mut amp = resistor(REFERENCE, rate, 4.0);
    let per_callback =
        (super::super::BUDGET * (128.0 + super::super::RESERVE_S * rate as f64)).floor() as usize;
    let samples = rate / 10;
    let (mut total, mut callback) = (0, 0);
    for i in 0..samples {
        let (output, used) = amp.tick(1.5 * tone(20_000.0, i, rate), None, 16);
        assert!(output.unwrap().abs() < 42.0);
        callback += used;
        total += used;
        if (i + 1) % 128 == 0 {
            assert!(
                callback <= per_callback,
                "{callback} evaluations in a callback"
            );
            callback = 0;
        }
    }
    assert_eq!(amp.stats.held, 0);
    assert!(
        (total as f64) <= super::super::BUDGET * samples as f64,
        "{total} evaluations over {samples} samples"
    );
}

#[test]
fn published_input_capacitance_passes_twenty_hertz() {
    let rate = RATE / 2;
    let amplitude = 0.1;
    let gain = |f| {
        let mut amp = resistor(REFERENCE, rate, 8.0);
        let rails = amp.rail();
        let mut wave = Vec::new();
        for i in 0..rate {
            let output = amp
                .tick_at::<false>(amplitude * tone(f, i, rate), rails, 0.0, CAP)
                .0
                .unwrap();
            if i >= rate * 3 / 4 {
                wave.push(output);
            }
        }
        assert_eq!(amp.stats.held, 0);
        bin(&wave, f, rate)
    };
    let loss = 20.0 * (gain(20.0) / gain(1000.0)).log10();
    assert!((-0.16..0.0).contains(&loss), "20 Hz loss {loss} dB");
}

#[test]
fn underbiased_emitter_follower_distortion_increases_as_power_falls() {
    // Self, Audio Power Amplifier Design Handbook, Fig. 5.38. The power
    // sweep of an underbiased emitter follower shows roughly 1.6 times
    // the relative THD when voltage is halved. This is a different
    // implementation of the output topology, so compare only the ratio.
    // September 1994 publishes slew measurements for the February design.
    let evaluate = |amplitude| {
        let mut amp = resistor(
            Parts {
                bias_trim_ohm: 185.0,
                ..REFERENCE
            },
            RATE,
            8.0,
        );
        let (wave, missed) = measure::<false>(&mut amp, 1000.0, amplitude, Some([37.0; 2]));
        assert_eq!(missed, 0);
        thd(&wave, 1000.0, RATE, 22_000.0)
    };
    let ratio = evaluate(0.53) / evaluate(1.06);
    assert!(
        (1.15..2.2).contains(&ratio),
        "THD ratio when halving voltage: {ratio}"
    );
}

/// A miss renders the bounded estimate at every output/solver ratio: a
/// clipping tone never drops out, and the output stays within the stage's
/// peak bound, at each output/solver ratio from 1x to 16x over both rate
/// families.
#[test]
fn clipping_misses_stay_audible_at_native_and_high_dac_rates() {
    assert_audible_clipping_misses(&[44_100, 705_600]);
}

#[cfg(feature = "qualification")]
#[test]
fn qualification_clipping_misses_stay_audible_at_every_real_dac_rate() {
    assert_audible_clipping_misses(&[44_100, 96_000, 176_400, 384_000, 705_600]);
}

fn assert_audible_clipping_misses(rates: &[usize]) {
    use crate::{Stage, harmonics::Harmonics};
    use audivane_protocol::harmonics_system;

    let config = harmonics_system("class_ab_ss_amp").unwrap().to_config();
    for &rate in rates {
        let hz: usize = if rate.is_multiple_of(11_025) {
            4_410
        } else {
            4_000
        };
        let peak = 10_f64.powf(3.0 / 20.0);
        let mut stage = Harmonics::try_new(&config, rate as f64, 1).unwrap();
        stage.set_master_volume_db(0.0);
        let bound = crate::harmonics::peak_reach(&stage.peak_bounds(), peak) * stage.output_l1();
        let end = rate / 10;
        let attack = rate / 50;
        let mut audio: Vec<_> = (0..end)
            .map(|n| {
                let ramp = 0.5 - 0.5 * (0.5 * TAU * (n.min(attack) as f64 / attack as f64)).cos();
                ramp * peak * (TAU * (n * hz % rate) as f64 / rate as f64).cos()
            })
            .collect();
        for block in audio.chunks_mut(128) {
            stage.process(&mut [block]);
        }
        let mut cycles: Vec<f64> = (hz / 20..end * hz / rate)
            .map(|cycle| {
                let range = (cycle * rate).div_ceil(hz)..((cycle + 1) * rate).div_ceil(hz);
                let [min, max] = audio[range]
                    .iter()
                    .fold([f64::INFINITY, f64::NEG_INFINITY], |[lo, hi], &x| {
                        [lo.min(x), hi.max(x)]
                    });
                (max - min) / 2.0
            })
            .collect();
        cycles.sort_by(f64::total_cmp);
        let median = cycles[cycles.len() / 2];
        let stats = stage.last_circuit().unwrap().solve_stats();
        assert!(
            median > 0.5 && cycles[0] >= 0.5 * median,
            "{rate} Hz: quietest cycle {:.4}, median {median:.4} ({} misses)",
            cycles[0],
            stats.failed
        );
        let loudest = audio.iter().fold(0.0_f64, |m, x| m.max(x.abs()));
        assert!(
            loudest <= bound * 1.001,
            "{rate} Hz: peak {loudest} over {bound}"
        );
    }
}

/// The input of a 10 kHz ramp into clipping (2 ms attack), V.
fn clipping_ramp(i: usize) -> f64 {
    let t = i as f64 / RATE as f64;
    let attack = (t / 0.002).min(1.0);
    6.0 * attack * attack * (3.0 - 2.0 * attack) * (TAU * 10_000.0 * t).sin()
}

/// Play the clipping ramp at the clip budget until `found` picks a rail
/// release sample (judged before it is solved): that sample's state.
fn ramp_until(
    found: impl Fn(&FeedbackAmp, f64, Option<release::RailRelease>) -> bool,
) -> (FeedbackAmp, usize) {
    let mut amp = resistor(REFERENCE, RATE, 8.0);
    let rails = [37.0; 2];
    for i in 0..RATE / 100 {
        let input = clipping_ramp(i);
        let release = (amp.damped && amp.near_release_region())
            .then(|| amp.rail_release(input, rails))
            .flatten();
        if found(&amp, input, release) {
            return (amp, i);
        }
        let (speaker, evaluations) = amp.solve_frame::<false>(input, rails, 0.0, CLIP_ITER);
        assert!(speaker.is_some(), "sample {i}: {evaluations} evaluations");
    }
    panic!("the ramp never reached the release");
}

/// Where the ramp first reaches the buffer cutoff while the VAS still
/// holds the negative rail through its stored charge (found from the
/// stimulus, not a pinned sample), the overload budget solves a checked
/// full step and the clip budget two checked half steps through the same
/// source interval, and the output stays continuous.
#[test]
fn negative_rail_release_checks_both_full_and_split_steps_within_budget() {
    let rails = [37.0; 2];
    let (amp, i) =
        ramp_until(|_, _, release| matches!(release, Some(release::RailRelease::BufferCutoff)));
    let input = clipping_ramp(i);
    let before = amp.point.volts[SPEAKER];

    let mut split = amp.clone();
    let halves = split.stats.halves;
    let (speaker, used) = split.solve_frame::<false>(input, rails, 0.0, CLIP_ITER);
    let speaker = speaker.expect("the clip budget solves the release");
    assert!(used <= CLIP_ITER);
    assert_eq!(split.stats.halves, halves + 1, "sample {i}: no half steps");
    assert_eq!(split.point.volts[SOURCE], input);

    let mut full = amp.clone();
    let (checked, used) = full.solve_frame::<false>(input, rails, 0.0, OVERLOAD_ITER - 1);
    let checked = checked.unwrap_or_else(|| panic!("sample {i}: {used} evaluations"));
    assert_eq!(full.point.volts[SOURCE], input);
    // One 192 kHz sample of a 10 kHz swing at the rails moves at most
    // 2 pi 10 kHz 37 V / 192 kHz, about 12 V.
    for v in [speaker, checked] {
        assert!(
            v.abs() < rails[0] && (v - before).abs() < 12.5,
            "{before} -> {v} V"
        );
    }
}

/// Where the ramp's VAS first stalls leaving saturation (the discharge
/// seed alone does not converge within its share of the budget), the
/// alternate seed continues it to a checked point within the ordinary
/// sample budget.
#[test]
fn contracting_rail_release_continues_within_the_sample_budget() {
    let rails = [37.0; 2];
    let seed_share = ITER - SLEW_RETRY_ITER;
    let (amp, i) = ramp_until(|amp, input, release| {
        matches!(release, Some(release::RailRelease::Discharge))
            && amp
                .clone()
                .solve_frame::<false>(input, rails, 0.0, seed_share)
                .0
                .is_none()
    });
    let input = clipping_ramp(i);
    let mut amp = amp;
    let (speaker, used) = amp.solve_frame::<false>(input, rails, 0.0, ITER);
    assert!(speaker.is_some(), "sample {i}: {used} evaluations");
    assert!(
        (seed_share + 1..=ITER).contains(&used),
        "sample {i}: {used}"
    );
    assert_eq!(amp.point.volts[SOURCE], input);
}

#[test]
fn rail_steps_borrow_only_what_earlier_samples_left_unused() {
    // A +3 dBFS 10 kHz tone enters and leaves both rails every cycle at
    // the Standard rate. At the lane cap, every prefix of the render
    // spends no more than its samples times the cap.
    let mut amp = resistor(REFERENCE, RATE, 8.0);
    let amplitude = DRIVE_V * 10_f64.powf(3.0 / 20.0);
    let mut spent = 0;
    let mut borrowed = 0;
    for i in 0..RATE / 20 {
        let (_, used) = amp.tick(amplitude * tone(10_000.0, i, RATE), None, ITER);
        spent += used;
        borrowed += usize::from(used > ITER);
        assert!(used <= ITER + BORROW_MAX);
        assert!(amp.spare <= BORROW_MAX);
        assert!(spent <= (i + 1) * ITER, "sample {i} spent {spent}");
    }
    assert!(borrowed > 0, "no rail step needed more than the cap");
}

#[test]
fn borrowing_stays_within_each_callback() {
    // 128-frame callbacks of the same tone, four solver samples per
    // output frame. The ledger carried into a callback is discarded, so
    // each callback spends at most its own samples times the cap.
    const CALLBACK: usize = 4 * 128;
    let mut amp = resistor(REFERENCE, RATE, 8.0);
    let amplitude = DRIVE_V * 10_f64.powf(3.0 / 20.0);
    let mut carried = 0;
    let mut borrowed = 0;
    for callback in 0..RATE / 20 / CALLBACK {
        carried += usize::from(amp.spare > 0);
        amp.begin_callback();
        assert_eq!(amp.spare, 0);
        let mut spent = 0;
        for n in 0..CALLBACK {
            let i = callback * CALLBACK + n;
            let (_, used) = amp.tick(amplitude * tone(10_000.0, i, RATE), None, ITER);
            spent += used;
            borrowed += usize::from(used > ITER);
            assert!(
                spent <= (n + 1) * ITER,
                "callback {callback}, sample {n}: {spent}"
            );
        }
    }
    assert!(carried > 0, "no callback ended with a ledger to discard");
    assert!(borrowed > 0, "no rail step borrowed");
}

/// A 10 kHz burst through both rails (2 ms attack, released at 6 ms) into
/// 8 ohms at fixed 37 V rails: the shipped solver at 192 kHz and the clip
/// budget, against the same circuit on a 16 times finer grid with a wide
/// budget, which converges there (a dense pivoted Newton on 16 and 32
/// times the grid gives the same releases within 0.5 us). The shipped run
/// takes its split-step release (the VAS holding the negative rail on
/// stored charge) and solves every sample; each release from the negative
/// rail comes within 1.5 of its samples of the fine grid's, the clip peaks
/// within 3 V, and the recovery after the burst within 0.2 V. (Measured:
/// 1.2 samples, 2.2 V, 0.14 V.)
#[test]
fn negative_rail_release_follows_a_fine_grid_reference() {
    fn burst(rate: usize, cap: usize) -> (Vec<f64>, u64) {
        let mut amp = resistor(REFERENCE, rate, 8.0);
        let rails = [37.0; 2];
        let halves = amp.stats.halves;
        let output = (0..rate / 100)
            .map(|i| {
                let t = i as f64 / rate as f64;
                let smooth = |x: f64| x * x * (3.0 - 2.0 * x);
                let envelope =
                    smooth((t / 0.002).min(1.0)) * smooth(((0.006 - t) / 0.0002).clamp(0.0, 1.0));
                let input = 6.0 * envelope * (TAU * 10_000.0 * t).sin();
                let (speaker, used) = amp.solve_frame::<false>(input, rails, 0.0, cap);
                speaker.unwrap_or_else(|| panic!("{rate} Hz sample {i}: {used} evaluations"))
            })
            .collect();
        (output, amp.stats.halves - halves)
    }
    /// Upward zero crossings (leaving the negative rail), in seconds.
    fn releases(v: &[f64], rate: usize) -> Vec<f64> {
        (1..v.len())
            .filter(|&i| v[i - 1] < 0.0 && v[i] >= 0.0)
            .map(|i| ((i - 1) as f64 + v[i - 1] / (v[i - 1] - v[i])) / rate as f64)
            .collect()
    }
    let fine = 16;
    let (shipped, halves) = burst(RATE, CLIP_ITER);
    let (reference, _) = burst(fine * RATE, 200);
    assert!(halves > 0, "the split-step release was never taken");

    let (got, want) = (releases(&shipped, RATE), releases(&reference, fine * RATE));
    assert_eq!(got.len(), want.len());
    for (k, (g, w)) in got.iter().zip(&want).enumerate() {
        assert!(
            (g - w).abs() * RATE as f64 <= 1.5,
            "release {k}: {:.2} us from the fine grid's",
            (g - w) * 1e6
        );
    }
    let peaks = |v: &[f64]| {
        v.iter()
            .fold((0.0f64, 0.0f64), |(lo, hi), &x| (lo.min(x), hi.max(x)))
    };
    let (got, want) = (peaks(&shipped), peaks(&reference));
    assert!(
        (got.0 - want.0).abs() < 3.0 && (got.1 - want.1).abs() < 3.0,
        "clip peaks {got:?} against {want:?}"
    );
    let after = 6 * RATE / 1_000 + RATE / 2_000;
    for i in after..shipped.len() {
        let (g, w) = (shipped[i], reference[i * fine]);
        assert!(
            (g - w).abs() < 0.2,
            "recovery at sample {i}: {g} V against {w} V"
        );
    }
}

#[test]
fn a_failed_rail_attempt_is_charged_for_the_damped_steps() {
    let mut amp = resistor(REFERENCE, RATE, 8.0);
    let rails = [37.0; 2];
    assert!(amp.solve_frame::<false>(0.0, rails, 0.0, ITER).0.is_some());
    let (output, used, damped) = amp.solve_frame_from::<false, false>(6.0, rails, 0.0, 1, None);
    assert!(output.is_none());
    assert!(
        !amp.damped,
        "the failed step must leave the ordinary state intact"
    );
    assert_eq!(used, 1);
    assert_eq!(super::super::channel::work_units(used, damped), 3);
}

#[test]
fn four_wide_transistors_match_the_scalar_path() {
    if !crate::math::simd::available() {
        return;
    }
    #[cfg(target_arch = "x86_64")]
    {
        use crate::math::simd::Simd4;
        // exp and ln stay within one ulp of libm.
        let ulp = |a: f64, b: f64| (a.to_bits() as i64 - b.to_bits() as i64).abs();
        for i in 0..20_000 {
            let x = -40.0 + 80.0 * (f64::from(i) + 0.37) / 20_000.0;
            assert!(
                ulp(Simd4::splat(x).exp().to_array()[0], x.exp()) <= 1,
                "exp {x}"
            );
            let y = (x * 17.0).exp();
            assert!(
                ulp(Simd4::splat(y).ln().to_array()[0], y.ln()) <= 1,
                "ln {y}"
            );
        }
        // Each lane agrees with its device's scalar evaluation.
        let close = |a: f64, b: f64| (a - b).abs() <= 1e-14 * b.abs() + 1e-300;
        for (k, (be, bc)) in [
            (0.6, -10.0),
            (0.75, 0.6),
            (0.3, -0.4),
            (-6.0, -40.0),
            (1.8, 1.7),
        ]
        .into_iter()
        .enumerate()
        {
            for (b, batch) in BATCH.iter().enumerate() {
                let shift = |l: usize| 0.01 * (k + l) as f64;
                let v = |base: f64| Simd4::from_array(std::array::from_fn(|l| base + shift(l)));
                let four = BATCHES[b].eval(v(be), v(bc), 2e5);
                let t = four.map(Simd4::to_array);
                let q = BATCHES[b].quadratic_current(
                    [v(be), v(bc)],
                    four.bend,
                    [Simd4::splat(1e-4), Simd4::splat(-2e-4)],
                    2e5,
                );
                for (l, &index) in batch.iter().enumerate() {
                    let [be, bc] = [be + shift(l), bc + shift(l)];
                    let s = DEVICES[index].eval(be, bc, 2e5);
                    let lane = t.map(|x| x[l]);
                    for (x, y) in [
                        (lane.transport, s.transport),
                        (lane.d_transport[0], s.d_transport[0]),
                        (lane.d_transport[1], s.d_transport[1]),
                        (lane.base[0], s.base[0]),
                        (lane.base[1], s.base[1]),
                        (lane.d_base[0], s.d_base[0]),
                        (lane.d_base[1], s.d_base[1]),
                        (lane.charge[0], s.charge[0]),
                        (lane.charge[1], s.charge[1]),
                    ] {
                        assert!(close(x, y), "device {index} at {be}, {bc}: {x} vs {y}");
                    }
                    let r = DEVICES[index].quadratic_current([be, bc], s.bend, [1e-4, -2e-4], 2e5);
                    for (x, y) in q.iter().map(|x| x.to_array()[l]).zip(r) {
                        assert!(close(x, y), "device {index} curvature: {x} vs {y}");
                    }
                }
            }
        }
    }
    // A short loud passage renders the same on both paths to rounding.
    let rail = [37.0; 2];
    let mut simd = resistor(REFERENCE, RATE, 8.0);
    let mut scalar = simd.clone();
    for step in scalar.steps.iter_mut().chain(&mut scalar.damped_steps) {
        step.simd = false;
    }
    for i in 0..RATE / 200 {
        let x = 1.2 * tone(1000.0, i, RATE) + 0.3 * tone(9_000.0, i, RATE);
        let a = simd.tick_at::<false>(x, rail, 0.0, CAP).0.unwrap();
        let b = scalar.tick_at::<false>(x, rail, 0.0, CAP).0.unwrap();
        assert!((a - b).abs() < 1e-9, "sample {i}: {a}, {b}");
    }
}
