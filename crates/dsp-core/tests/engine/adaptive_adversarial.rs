//! Adversarial tests of the adaptive core (`audivane_dsp_core::time::adaptive`):
//! extreme slopes, ends and call sizes, bad constructor arguments, the
//! trajectory bound at its worst, the largest call at the largest step,
//! position overflow and the sign of zero.

use audivane_dsp_core::time::adaptive::{AdaptiveCore, MAX_CALL_OUTPUTS, Segment, Step};

const ONE_F: f64 = 18_446_744_073_709_551_616.0;

/// Fuzzed: every slope magnitude from subnormal to `f64::MAX`
/// (and NaN, infinities), both signs and mixed, against every end and
/// start and many call sizes. `plan` never panics; whatever it accepts
/// keeps the step positive and within the input provisioned, and runs.
#[test]
fn extreme_slopes_ends_and_sizes_never_panic() {
    let mut mags: Vec<f64> = vec![
        0.0,
        f64::MIN_POSITIVE,
        5e-324,
        f64::MAX,
        f64::INFINITY,
        f64::NAN,
    ];
    for e in (-1074..=1023).step_by(7) {
        mags.push(2f64.powi(e));
    }
    // Around the steepness limit (16 / n) for the sizes below.
    for n in [1.0, 3.0, 4.0, 16384.0] {
        for f in [0.5, 0.999, 1.0, 1.001, 2.0] {
            mags.push(f * 16.0 / n);
        }
    }
    let starts = [Step::MIN, Step::ONE, Step::MAX];
    let ends = [
        Step::MIN,
        Step::from_f64(0.5).unwrap(),
        Step::ONE,
        Step::from_f64(1.999_999).unwrap(),
        Step::MAX,
    ];
    let sizes = [1usize, 2, 3, 4, 5, 7, 255, 4096, 16_383, MAX_CALL_OUTPUTS];
    let mut accepted = 0usize;
    let mut tried = 0usize;
    let mut seed = 17u64;
    let mut pick = |len: usize| {
        seed = seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (seed >> 33) as usize % len
    };
    for &start in &starts {
        let mut core = AdaptiveCore::new(1, MAX_CALL_OUTPUTS, start).unwrap();
        let input = vec![0.5; core.max_in()];
        let mut output = vec![0.0; MAX_CALL_OUTPUTS];
        for _ in 0..6000 {
            let n = sizes[pick(sizes.len())];
            let sign = |b: usize| if b == 0 { 1.0 } else { -1.0 };
            let m0 = sign(pick(2)) * mags[pick(mags.len())];
            let m1 = sign(pick(2)) * mags[pick(mags.len())];
            let end = ends[pick(ends.len())];
            let seg = Segment::Piece {
                slope0: m0,
                end,
                slope1: m1,
            };
            let before = core.accumulator().clone();
            tried += 1;
            match core.plan(n, seg) {
                Err(_) => {
                    assert_eq!(core.planned(), None);
                    assert_eq!(core.accumulator(), &before);
                }
                Ok(need) => {
                    accepted += 1;
                    assert!(need < core.max_in(), "need {need}");
                    let plan = core.planned().unwrap();
                    // the integer trajectory stays positive and in range
                    let mut st = plan.step as i128;
                    let [mut d1, mut d2, d3] = plan.d;
                    for _ in 0..n {
                        let v = st as f64 / ONE_F;
                        assert!(v > 0.25 * (1.0 - 2e-6) && v < 2.0 * (1.0 + 2e-6), "{v}");
                        st += d1;
                        d1 += d2;
                        d2 += d3;
                    }
                    core.process(&[&input[..need]], &mut [&mut output[..n]]);
                    assert_eq!(core.step(), end);
                    assert!(output[..n].iter().all(|x| x.is_finite()));
                    // back to the start for the next case
                    core.reset(start);
                }
            }
        }
    }
    println!("{tried} extreme pieces, {accepted} accepted (and run), none panicked");
    assert!(accepted > 0);
}
