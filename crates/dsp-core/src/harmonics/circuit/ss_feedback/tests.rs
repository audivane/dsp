use super::step::{Frame, Step};
use super::*;
use std::f64::consts::TAU;

const RATE: usize = 192_000;
const REFERENCE_RATE: usize = 768_000;
const CAP: usize = 32;

impl FeedbackAmp {
    fn solve_frame<const DENSE: bool>(
        &mut self,
        input: f64,
        rails: [f64; 2],
        injection: f64,
        cap: usize,
    ) -> (Option<f64>, usize) {
        let (output, used, _) =
            self.solve_frame_from::<DENSE, false>(input, rails, injection, cap, None);
        (output, used)
    }
}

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
    assert!(crate::harmonics::circuit::solver::dk::solve_k(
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
fn rail_overload_sticks_and_recovers() {
    assert_rail_overload_recovery(false);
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

/// A miss renders the bounded estimate at every output/solver ratio: a
/// clipping tone never drops out, and the output stays within the stage's
/// peak bound, at each output/solver ratio from 1x to 16x over both rate
/// families.
#[test]
fn clipping_misses_stay_audible_at_native_and_high_dac_rates() {
    assert_audible_clipping_misses(&[44_100, 705_600]);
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

mod vintage {
    use super::{CAP, RATE, tone};
    use crate::harmonics::circuit::{load::LoadFit, ss_feedback::FeedbackAmp};
    use audivane_protocol::circuit::SS_FEEDBACK_VINTAGE;

    fn amp(lanes: usize) -> FeedbackAmp {
        FeedbackAmp::new(
            SS_FEEDBACK_VINTAGE,
            LoadFit::resistor(8.0),
            RATE as f64,
            lanes,
        )
        .unwrap()
    }

    #[test]
    fn quiescent_current_and_offset() {
        let FeedbackAmp::Vintage(amp) = amp(1) else {
            unreachable!()
        };
        let (current, offset) = amp.dc_bias();
        assert!((0.08..0.12).contains(&current), "{current} A");
        assert!(offset.abs() < 0.03, "{offset} V");
    }

    #[test]
    fn linear_and_clipped_sines_solve_without_recovery() {
        for amplitude in [0.5, 2.5] {
            let mut lane = amp(1);
            let mut peak = 0.0_f64;
            for i in 0..RATE / 50 {
                let sample = lane
                    .tick(amplitude * tone(1000.0, i, RATE), None, CAP)
                    .0
                    .unwrap();
                assert!(sample.is_finite());
                peak = peak.max(sample.abs());
                let FeedbackAmp::Vintage(amp) = &lane else {
                    unreachable!()
                };
                assert!(!amp.recovering(), "drive {amplitude}, frame {i}");
            }
            let stats = lane.stats();
            assert_eq!(stats.held, 0);
            assert_eq!(stats.clipped > 0, amplitude > 2.0);
            if amplitude < 1.0 {
                assert!((8.5..10.0).contains(&peak), "{peak} V");
            } else {
                assert!((30.0..38.0).contains(&peak), "{peak} V");
            }
        }
    }

    #[test]
    fn restore_replays_signal_and_supply() {
        let mut lane = amp(1);
        for i in 0..500 {
            lane.tick(tone(1000.0, i, RATE), None, CAP);
        }
        let state = lane.snapshot();
        let render = |lane: &mut FeedbackAmp| {
            (500..1000)
                .map(|i| (lane.tick(tone(1000.0, i, RATE), None, CAP), lane.rail()))
                .collect::<Vec<_>>()
        };
        let expected = render(&mut lane);
        let FeedbackAmp::Vintage(inner) = &mut lane else {
            unreachable!()
        };
        inner.reset();
        lane.restore(&state);
        assert_eq!(render(&mut lane), expected);
    }

    #[test]
    fn stereo_draw_changes_both_rails() {
        let mut left = amp(2);
        let mut right = left.clone();
        let mut solo = amp(1);
        for i in 0..RATE / 50 {
            let rails = left.rail();
            let input = 1.2 * tone(1000.0, i, RATE);
            solo.tick(input, None, CAP);
            left.tick(input, Some(rails), CAP);
            right.tick(-input, Some(rails), CAP);
            left.advance_supply(std::array::from_fn(|r| {
                left.draw().0[r] + right.draw().0[r]
            }));
        }
        for r in 0..2 {
            assert!(solo.rail()[r] > left.rail()[r] + 0.2);
        }
        assert_eq!(left.stats().held + right.stats().held, 0);
    }

    #[test]
    fn tail_current_extremes_bias_cleanly() {
        for tail_ma in [1.0, 4.0, 10.0] {
            let mut parts = SS_FEEDBACK_VINTAGE;
            parts.tail_ma = tail_ma;
            let FeedbackAmp::Vintage(inner) =
                FeedbackAmp::new(parts, LoadFit::resistor(8.0), RATE as f64, 1)
                    .expect("vintage DC bias")
            else {
                unreachable!()
            };
            let (iq, offset) = inner.dc_bias();
            assert!((0.05..0.18).contains(&iq), "tail {tail_ma} mA: iq={iq}");
            assert!(offset.abs() < 0.1, "tail {tail_ma} mA: offset={offset}");
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[test]
fn mirror_cutoff_preserves_every_junction_value() {
    use crate::harmonics::circuit::solver::fast_math::JUNCTION_CUTOFF;
    if !crate::math::simd::available() {
        return;
    }
    assert_eq!(BATCH[0], [2, 3, 4, 5]);
    assert_eq!(BATCH[2], [8, 9, 10, 10]);
    assert!(BJTS[3].diode());
    let batch = &BATCHES[0];
    let be = Simd4::from_array([0.61, 0.63, 0.72, 0.74]);
    for (lane, index) in BATCH[0].into_iter().enumerate() {
        let edge = JUNCTION_CUTOFF * BJTS[index].model.thermal_voltage();
        for voltage in [
            edge.next_down(),
            edge,
            edge.next_up(),
            -35.0,
            0.0,
            0.55,
            1.2,
        ] {
            let mut bc = [-0.48, 0.0, -35.0, -36.0];
            bc[lane] = voltage;
            let bc = Simd4::from_array(bc);
            for g in [0.0, 192_000.0, 3_072_000.0] {
                let obe = Simd4::from_array([0.65, 0.9, voltage, voltage]);
                let obc = Simd4::from_array([-7.0, -3.0, -10.0, -10.0]);
                let actual = batch.eval_mirror_pair(&BATCHES[2], [be, bc], [obe, obc], g);
                let expected = [batch.eval(be, bc, g), BATCHES[2].eval(obe, obc, g)];
                for (a, e) in actual.into_iter().zip(expected) {
                    assert_eq!(
                        a.map(|v| v.to_array().map(f64::to_bits)),
                        e.map(|v| v.to_array().map(f64::to_bits)),
                        "lane {lane}, voltage {voltage}, g {g}"
                    );
                }
            }
        }
    }
}
