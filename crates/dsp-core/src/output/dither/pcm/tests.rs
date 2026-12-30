use super::*;
use crate::output::dither::Quantizer;
use audivane_protocol::OutputConfig;

const KINDS: [DitherKind; 9] = [
    DitherKind::HeadroomTpdf,
    DitherKind::Rectangular,
    DitherKind::Gaussian,
    DitherKind::HighpassTpdf,
    DitherKind::Feedback1,
    DitherKind::Feedback5,
    DitherKind::Resonant5,
    DitherKind::Resonant9,
    DitherKind::Integrator15,
];

#[test]
fn kiss_matches_independent_integer_vectors() {
    // Computed separately with arbitrary-precision integer arithmetic,
    // explicitly masking each 32-bit operation.
    for (seed, expected) in [
        (
            0,
            [
                1835769068, 440524962, 3112462261, 3185440595, 3524634109, 1078739667,
            ],
        ),
        (
            1,
            [
                773280066, 117534705, 59361158, 1814423701, 3602451877, 1254053667,
            ],
        ),
        (
            42,
            [
                1885671514, 946138085, 436012277, 1554101179, 924557978, 3051785347,
            ],
        ),
    ] {
        let mut rng = Kiss::new(seed, 0);
        assert_eq!(std::array::from_fn::<_, 6, _>(|_| rng.next()), expected);
    }
    let mut a = Kiss::new(41, 1);
    let mut b = Kiss::new(42, 0);
    for _ in 0..100 {
        assert_eq!(a.next(), b.next());
    }
}

#[test]
fn packing_saturates_without_changing_raw_feedback() {
    let n = 1 << 17;
    for bits in [16, 24, 32] {
        for seed in [42, crate::chain::DEFAULT_SEED] {
            let max = (1i64 << (bits - 1)) - 1;
            let min = -(1i64 << (bits - 1));
            let v = max as f64 - headroom(DitherKind::Feedback5);
            let mut raw = Channel::new(seed, 0);
            let mut packed = Quantizer::new(
                &OutputConfig {
                    bits,
                    dither: DitherKind::Feedback5,
                },
                1,
                seed,
            );
            let mut overflows = 0;
            for _ in 0..n {
                let q = raw.sample(DitherKind::Feedback5, v);
                let mut out = [0];
                let stats = packed.process(&[&[1.0]], &mut out);
                let expected = (q as i64).clamp(min, max);
                assert_eq!(i64::from(out[0]) >> (32 - bits), expected);
                assert_eq!(packed.pcm[0].feedback.w, raw.feedback.w);
                if q > max as f64 {
                    overflows += 1;
                    assert_eq!(stats.clipped, 1);
                    assert_eq!(out[0], (max << (32 - bits)) as i32);
                    // A packed rail cannot replace q in the loop state.
                    assert_ne!(packed.pcm[0].feedback.w[0], v - max as f64);
                } else {
                    assert_eq!(stats.clipped, 0);
                }
            }
            assert!(
                overflows > 0,
                "bits {bits}, seed {seed}: must exercise saturation"
            );
        }
    }
}

#[test]
fn production_quantizer_rails_noise_and_sines_never_wrap() {
    assert_packed_output_never_wraps(1 << 13);
}

fn assert_packed_output_never_wraps(n: usize) {
    let mut kinds = KINDS.to_vec();
    kinds.extend([DitherKind::None, DitherKind::Tpdf, DitherKind::Shaped]);
    // Odd blocks cross feedback and dither state boundaries for each
    // waveform, word size, mode and seed.
    let mut input = [0.0; 257];
    let mut out = [0; 257];
    for kind in kinds {
        for bits in [16, 24, 32] {
            for seed in [42, crate::chain::DEFAULT_SEED] {
                let mut worst = 0.0f64;
                let mut clips = 0;
                for waveform in 0..6 {
                    let mut q = Quantizer::new(&OutputConfig { bits, dither: kind }, 1, seed);
                    let mut signal = Kiss::new(123, 0);
                    let scale = 2f64.powi(bits as i32 - 1);
                    let v_scale = if kind.enables_processing() {
                        scale - 1.0 - headroom(kind)
                    } else {
                        scale
                    };
                    let bound = match kind {
                        DitherKind::None => 1.0,
                        DitherKind::Tpdf
                        | DitherKind::HeadroomTpdf
                        | DitherKind::Rectangular
                        | DitherKind::Gaussian => 1.5,
                        DitherKind::HighpassTpdf => 2.0,
                        DitherKind::Feedback1 | DitherKind::Resonant5 => 5.0,
                        DitherKind::Feedback5 => 4.0,
                        DitherKind::Resonant9 => 6.0,
                        DitherKind::Integrator15 => 12.0,
                        DitherKind::Shaped => {
                            1.5 * (1.0 + q.shaper().unwrap().iter().map(|h| h.abs()).sum::<f64>())
                        }
                    };
                    let mut start = 0;
                    while start < n {
                        let len = (n - start).min(input.len());
                        for (i, x) in input[..len].iter_mut().enumerate() {
                            let t = (start + i) as f64;
                            *x = match waveform {
                                0 => 1.0,
                                1 => -1.0,
                                2 => {
                                    if (start + i) % 2 == 0 {
                                        1.0
                                    } else {
                                        -1.0
                                    }
                                }
                                3 => signal.uniform() * 2.0 - 1.0,
                                4 => (t * 0.017).sin(),
                                _ => (t * 0.97 * std::f64::consts::PI).sin(),
                            };
                        }
                        clips += q.process(&[&input[..len]], &mut out[..len]).clipped;
                        for (i, (&x, &y)) in input[..len].iter().zip(&out[..len]).enumerate() {
                            let word = i64::from(y) >> (32 - bits);
                            assert_eq!(i64::from(y), word << (32 - bits), "left justification");
                            let error = (word as f64 - x * v_scale).abs();
                            assert!(
                                error <= bound,
                                "{kind:?}/{bits}, seed {seed}, waveform {waveform}, sample {}: input {x}, packed {word}, error {error}",
                                start + i
                            );
                            worst = worst.max(error);
                        }
                        start += len;
                    }
                }
                eprintln!(
                    "{kind:?}/{bits}, seed {seed}: packed worst error {worst:.9} LSB, clips {clips}"
                );
            }
        }
    }
}

#[test]
fn full_scale_signal_stability() {
    for kind in KINDS {
        for bits in [16, 24, 32] {
            let mut c = Channel::new(42, 0);
            let scale = 2f64.powi(bits - 1) - 1.0 - headroom(kind);
            let bound = match kind {
                DitherKind::HeadroomTpdf | DitherKind::Rectangular | DitherKind::Gaussian => 1.5,
                DitherKind::HighpassTpdf => 2.0,
                DitherKind::Feedback1 | DitherKind::Resonant5 => 5.0,
                DitherKind::Feedback5 => 4.0,
                DitherKind::Resonant9 => 6.0,
                DitherKind::Integrator15 => 12.0,
                _ => unreachable!(),
            };
            let mut signal = Kiss::new(123, 0);
            let mut worst = 0.0f64;
            for i in 0..(6 << 17) {
                let x = match i / (1 << 17) {
                    0 => signal.uniform() * 2.0 - 1.0,
                    1 => (i as f64 * 0.17).sin(),
                    2 => {
                        if i % 2 == 0 {
                            1.0
                        } else {
                            -1.0
                        }
                    }
                    3 => 1.0,
                    4 => -1.0,
                    _ => (i as f64 * 0.97 * std::f64::consts::PI).sin(),
                };
                let q = c.sample(kind, x * scale);
                assert!(
                    q.is_finite() && (q - x * scale).abs() <= bound,
                    "{kind:?}/{bits}: {q}"
                );
                for s in c
                    .feedback
                    .s
                    .iter()
                    .chain(&c.feedback.w)
                    .chain(&c.hp_x)
                    .chain(&c.hp_y)
                {
                    assert!(
                        s.is_finite() && s.abs() <= bound,
                        "{kind:?}/{bits}: state {s}"
                    );
                    worst = worst.max(s.abs());
                }
            }
            assert!(worst <= bound, "{kind:?}/{bits}: state {worst}");
            eprintln!("{kind:?}/{bits}: worst internal state {worst:.9} LSB");
        }
    }
}
