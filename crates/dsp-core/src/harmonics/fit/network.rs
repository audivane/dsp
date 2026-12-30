//! Small-signal identification of the existing loaded output network.

use super::measure::{Bench, MeasuredTone};
use super::{FIT_RATE_HZ, MID_HZ, db};
use crate::harmonics::output_stage::{self, Response};
use crate::harmonics::{Harmonics, wiring::FitWiring};
use crate::{Complex64, Stage, math::db::db_to_lin};
use audivane_protocol::HarmonicsOutputNetwork;
use audivane_protocol::output_stage::{
    OUTPUT_MAX_HIGH_HZ, OUTPUT_MAX_LOW_HZ, OUTPUT_MIN_HIGH_HZ, OUTPUT_MIN_LOW_HZ, OUTPUT_MIN_Q,
    OutputResonance,
};
use realfft::RealFftPlanner;
use std::f64::consts::{PI, TAU};

const BIN_HZ: u32 = 2;
const FRAMES: usize = FIT_RATE_HZ as usize / BIN_HZ as usize;
const ANCHOR: usize = (MID_HZ / BIN_HZ) as usize;
const POINTS: usize = 96;

struct Probe {
    bins: Vec<usize>,
    signal: Vec<f64>,
    input: Vec<Complex64>,
    fft: std::sync::Arc<dyn realfft::RealToComplex<f64>>,
}

impl Probe {
    fn new() -> Self {
        let mut bins: Vec<_> = (0..POINTS)
            .map(|i| {
                let hz = 4.0 * (36_000.0_f64 / 4.0).powf(i as f64 / (POINTS - 1) as f64);
                (hz / f64::from(BIN_HZ)).round() as usize
            })
            .collect();
        bins.dedup();
        bins.retain(|&bin| bin != ANCHOR);
        let mut spectrum = vec![Complex64::default(); FRAMES / 2 + 1];
        for (i, bin) in bins.iter().copied().chain([ANCHOR]).enumerate() {
            spectrum[bin] = Complex64::from_polar(1.0, -PI * (i * i) as f64 / POINTS as f64);
        }
        let mut planner = RealFftPlanner::new();
        let mut signal = vec![0.0; FRAMES];
        planner
            .plan_fft_inverse(FRAMES)
            .process(&mut spectrum, &mut signal)
            .expect("coherent probe has fixed FFT dimensions");
        let scale = db_to_lin(-45.0) / signal.iter().map(|x| x.abs()).fold(0.0, f64::max);
        signal.iter_mut().for_each(|sample| *sample *= scale);
        let fft = planner.plan_fft_forward(FRAMES);
        let mut input = fft.make_output_vec();
        fft.process(&mut signal.clone(), &mut input)
            .expect("coherent probe has fixed FFT dimensions");
        Self {
            bins,
            signal,
            input,
            fft,
        }
    }

    fn measure(
        &self,
        bench: &mut Bench<'_>,
        stage: &mut Harmonics,
    ) -> Result<Option<Vec<Complex64>>, String> {
        stage.reset();
        let stats = stage.circuit().map(|c| c.solve_stats());
        let mut output = vec![0.0; FRAMES];
        let mut spectrum = self.fft.make_output_vec();
        let mut scratch = self.fft.make_scratch_vec();
        let mut previous: Option<Vec<Complex64>> = None;
        // One warm-up period and up to four successive coherent windows.
        for period in 0..5 {
            bench.drive_probe(stage, &self.signal, &mut output, period * FRAMES)?;
            if stats.zip(stage.circuit()).is_some_and(|(before, circuit)| {
                let after = circuit.solve_stats();
                after.failed != before.failed
                    || after.skipped != before.skipped
                    || after.resets != before.resets
            }) {
                return Ok(None);
            }
            if period == 0 {
                continue;
            }
            self.fft
                .process_with_scratch(&mut output, &mut spectrum, &mut scratch)
                .expect("coherent probe has fixed FFT dimensions");
            let delay = TAU * stage.latency_frames() as f64 / FRAMES as f64;
            let bins: Vec<_> = self
                .bins
                .iter()
                .copied()
                .chain([ANCHOR])
                .map(|bin| {
                    spectrum[bin] / self.input[bin] * Complex64::from_polar(1.0, delay * bin as f64)
                })
                .collect();
            let mid = bins.last().unwrap().norm();
            if mid < 1e-12
                || bins
                    .iter()
                    .any(|value| !value.norm().is_finite() || value.norm() == 0.0)
            {
                return Ok(None);
            }
            if previous.as_ref().is_some_and(|previous| {
                bins.iter()
                    .zip(previous)
                    .all(|(a, b)| (a - b).norm() <= 0.005 * a.norm().max(0.01 * mid))
            }) {
                return Ok(Some(bins));
            }
            previous = Some(bins);
        }
        Ok(None)
    }
}

#[derive(Clone, Copy)]
struct Point {
    hz: f64,
    target: Complex64,
    /// Transfer outside the network, measured from the stock approximation
    /// when reusing its already fitted layers.
    path: Complex64,
}

#[derive(Default)]
#[cfg_attr(
    not(feature = "qualification"),
    allow(
        dead_code,
        reason = "comparison metrics are read by the qualification report"
    )
)]
pub(super) struct Comparison {
    pub(super) baseline_rms: Option<f64>,
    pub(super) complex_rms: Option<f64>,
    pub(super) worst_octave_db: Option<f64>,
    pub(super) decision: &'static str,
}

impl Comparison {
    fn new(decision: &'static str) -> Self {
        Self {
            decision,
            ..Self::default()
        }
    }
}

struct NetworkFit<'a> {
    wiring: &'a FitWiring<'a>,
    source_ohm: f64,
    seed: &'a HarmonicsOutputNetwork,
    points: Vec<Point>,
}

impl NetworkFit<'_> {
    fn response(&self, network: &HarmonicsOutputNetwork) -> Result<Response, String> {
        Response::new(&network.terminated(self.source_ohm, self.wiring.load.clone()))
    }

    fn network(&self, parameters: [f64; 3]) -> HarmonicsOutputNetwork {
        let [low, high, q] = parameters.map(f64::exp);
        let max_q = self
            .seed
            .terminated(self.source_ohm, self.wiring.load.clone())
            .max_q();
        HarmonicsOutputNetwork {
            low_hz: self
                .seed
                .low_hz
                .map(|_| low.clamp(OUTPUT_MIN_LOW_HZ, OUTPUT_MAX_LOW_HZ)),
            high: self.seed.high.map(|_| OutputResonance {
                hz: high.clamp(OUTPUT_MIN_HIGH_HZ, OUTPUT_MAX_HIGH_HZ),
                q: q.clamp(OUTPUT_MIN_Q, max_q),
            }),
            ..self.seed.clone()
        }
    }

    fn search(&self) -> HarmonicsOutputNetwork {
        let high = self.seed.high.unwrap_or(OutputResonance {
            hz: 80_000.0,
            q: 0.707,
        });
        let mut minimum = [OUTPUT_MIN_LOW_HZ, OUTPUT_MIN_HIGH_HZ, OUTPUT_MIN_Q].map(f64::ln);
        let mut maximum = [
            OUTPUT_MAX_LOW_HZ,
            OUTPUT_MAX_HIGH_HZ,
            self.seed
                .terminated(self.source_ohm, self.wiring.load.clone())
                .max_q(),
        ]
        .map(f64::ln);
        // Feedback requires its physical corner to remain below low_hz.
        if self.seed.feedback.is_some()
            && let Some((knee, _)) = self
                .seed
                .terminated(self.source_ohm, self.wiring.load.clone())
                .core_corners_hz()
        {
            minimum[0] = minimum[0].max((knee * 1.000001).min(self.seed.low_hz.unwrap()).ln());
        }
        let mut best = [self.seed.low_hz.unwrap_or(1.0), high.hz, high.q].map(f64::ln);
        for i in 0..3 {
            if (i == 0 && self.seed.low_hz.is_none()) || (i > 0 && self.seed.high.is_none()) {
                minimum[i] = best[i];
                maximum[i] = best[i];
            }
        }
        let cost = |values| {
            let Ok(response) = self.response(&self.network(values)) else {
                return f64::INFINITY;
            };
            let anchor = response.raw(f64::from(MID_HZ)).norm();
            self.points
                .iter()
                .step_by(2)
                .map(|point| {
                    relative_error(response.raw(point.hz) * point.path / anchor, point.target)
                })
                .sum::<f64>()
        };
        let mut best_cost = cost(best);
        // A coarse log grid finds the basin. Then try local steps on each
        // bounded axis, halving the step when a sweep stops improving.
        let grid = |i| {
            [
                minimum[i],
                best[i],
                (minimum[i] + maximum[i]) * 0.5,
                maximum[i],
            ]
        };
        let [low_grid, high_grid, q_grid] = [grid(0), grid(1), grid(2)];
        for low in low_grid {
            for high in high_grid {
                for q in q_grid {
                    let trial = [low, high, q];
                    let score = cost(trial);
                    if score < best_cost {
                        (best, best_cost) = (trial, score);
                    }
                }
            }
        }
        let mut step = std::array::from_fn::<_, 3, _>(|i| (maximum[i] - minimum[i]) * 0.125);
        for _ in 0..32 {
            let before = best_cost;
            for i in 0..3 {
                let initial = best[i];
                if step[i] < 0.0001 {
                    continue;
                }
                for sign in [-1.0, 1.0] {
                    let mut trial = best;
                    trial[i] = (initial + sign * step[i]).clamp(minimum[i], maximum[i]);
                    let score = cost(trial);
                    if score < best_cost {
                        (best, best_cost) = (trial, score);
                    }
                }
            }
            if before == best_cost {
                step.iter_mut().for_each(|value| *value *= 0.5);
            }
        }
        self.network(best)
    }

    fn realisation(&self, candidate: &HarmonicsOutputNetwork) -> &'static str {
        let old = self
            .seed
            .terminated(self.source_ohm, self.wiring.load.clone());
        let new = candidate.terminated(self.source_ohm, self.wiring.load.clone());
        for rate in [
            44_100.0,
            48_000.0,
            88_200.0,
            96_000.0,
            176_400.0,
            FIT_RATE_HZ,
        ] {
            let (Ok(old), Ok(new)) = (
                output_stage::filter(&old, rate),
                output_stage::filter(&new, rate),
            ) else {
                return "invalid realisation";
            };
            if new.poles() > old.poles() {
                return "extra realised poles";
            }
        }
        "complex"
    }
}

fn compare(
    points: &[Point],
    baseline: impl Fn(usize, &Point) -> Complex64,
    candidate: impl Fn(usize, &Point) -> Complex64,
) -> Comparison {
    let mut before = 0.0;
    let mut after = 0.0;
    let mut count = 0;
    let mut octave_errors = [(0.0, 0.0, 0); 14];
    for (i, point) in points.iter().enumerate().skip(1).step_by(2) {
        let old = baseline(i, point);
        let new = candidate(i, point);
        before += relative_error(old, point.target);
        after += relative_error(new, point.target);
        count += 1;
        // Octaves extend across the measured LF and HF knees.
        let octave = (point.hz / 2.5).log2().floor() as usize;
        let errors = &mut octave_errors[octave];
        errors.0 += db(old.norm() / point.target.norm()).powi(2);
        errors.1 += db(new.norm() / point.target.norm()).powi(2);
        errors.2 += 1;
    }
    let worst = octave_errors
        .iter()
        .filter(|entry| entry.2 > 0)
        .map(|&(old, new, n)| (new / f64::from(n)).sqrt() - (old / f64::from(n)).sqrt())
        .fold(f64::NEG_INFINITY, f64::max);
    Comparison {
        baseline_rms: Some((before / f64::from(count)).sqrt()),
        complex_rms: Some((after / f64::from(count)).sqrt()),
        worst_octave_db: Some(worst),
        decision: if !(after.is_finite() && after + 1e-12 < before) {
            "held-out complex error"
        } else if worst > 1.0 {
            "held-out octave"
        } else {
            "complex"
        },
    }
}

fn relative_error(prediction: Complex64, target: Complex64) -> f64 {
    (prediction - target).norm_sqr() / target.norm_sqr().max(1e-8)
}

fn points(
    probe: &Probe,
    circuit: &[Complex64],
    path: impl Fn(usize, f64) -> Complex64,
) -> Vec<Point> {
    let mid = circuit.last().unwrap().norm();
    probe
        .bins
        .iter()
        .enumerate()
        .map(|(i, &bin)| {
            let hz = (bin * BIN_HZ as usize) as f64;
            Point {
                hz,
                target: circuit[i] / mid,
                path: path(i, hz),
            }
        })
        .collect()
}

pub(super) fn fit_loaded(
    wiring: &FitWiring<'_>,
    bench: &mut Bench<'_>,
    reference: &mut Harmonics,
    seed: Option<HarmonicsOutputNetwork>,
    anchor: MeasuredTone,
    source_ohm: f64,
) -> Result<(Option<HarmonicsOutputNetwork>, Comparison), String> {
    let Some(network) = seed
        .as_ref()
        .filter(|n| n.low_hz.is_some() || n.high.is_some())
    else {
        return Ok((seed, Comparison::new("no tunable network sections")));
    };
    let probe = Probe::new();
    let Some(circuit) = probe.measure(bench, reference)? else {
        return Ok((seed, Comparison::new("unqualified circuit probe")));
    };
    let polarity = anchor.fundamental.re.signum();
    let fit = NetworkFit {
        wiring,
        source_ohm,
        seed: network,
        points: points(&probe, &circuit, |_, _| Complex64::new(polarity, 0.0)),
    };
    let response = fit.response(network)?;
    let norm = response.raw(f64::from(MID_HZ)).norm();
    let candidate = fit.search();
    let Ok(candidate_response) = fit.response(&candidate) else {
        return Ok((seed, Comparison::new("invalid network")));
    };
    let candidate_norm = candidate_response.raw(f64::from(MID_HZ)).norm();
    let mut result = compare(
        &fit.points,
        |_, point| response.raw(point.hz) * polarity / norm,
        |_, point| candidate_response.raw(point.hz) * polarity / candidate_norm,
    );
    if result.decision == "complex" {
        result.decision = fit.realisation(&candidate);
    }
    bench.check_cancelled()?;
    Ok((
        if result.decision == "complex" {
            Some(candidate)
        } else {
            seed
        },
        result,
    ))
}

#[cfg(feature = "qualification")]
pub(super) fn refit_stock(
    wiring: &FitWiring<'_>,
    stock: &audivane_protocol::HarmonicsApproximation,
) -> Result<
    (
        Option<audivane_protocol::HarmonicsApproximation>,
        Comparison,
    ),
    String,
> {
    let Some(seed) = stock
        .output_network
        .as_ref()
        .filter(|n| n.low_hz.is_some() || n.high.is_some())
    else {
        return Ok((None, Comparison::new("no tunable network sections")));
    };
    let mut bench = Bench::new(wiring, &|| false);
    let probe = Probe::new();
    let mut reference = wiring
        .reference(None, FIT_RATE_HZ)
        .map_err(super::display_error)?;
    let Some(circuit) = probe.measure(&mut bench, &mut reference)? else {
        return Ok((None, Comparison::new("unqualified circuit probe")));
    };
    let mut baseline = wiring
        .approximation(stock, FIT_RATE_HZ)
        .map_err(super::display_error)?;
    let Some(baseline) = probe.measure(&mut bench, &mut baseline)? else {
        return Ok((None, Comparison::new("unqualified stock probe")));
    };
    let source_ohm = stock.source_ohm(&wiring.device.outputs[0]);
    let response = Response::new(&seed.terminated(source_ohm, wiring.load.clone()))?;
    let raw_anchor = response.raw(f64::from(MID_HZ)).norm();
    let mid = circuit.last().unwrap().norm();
    let fit = NetworkFit {
        wiring,
        source_ohm,
        seed,
        points: points(&probe, &circuit, |i, hz| {
            baseline[i] * raw_anchor / (response.raw(hz) * mid)
        }),
    };
    let network = fit.search();
    let mut candidate = stock.clone();
    candidate.output_network = Some(network.clone());
    let Ok(mut stage) = wiring.approximation(&candidate, FIT_RATE_HZ) else {
        return Ok((None, Comparison::new("invalid realisation")));
    };
    let Some(measured) = probe.measure(&mut bench, &mut stage)? else {
        return Ok((None, Comparison::new("unqualified candidate probe")));
    };
    let scale = baseline.last().unwrap().norm() / measured.last().unwrap().norm();
    let mut result = compare(
        &fit.points,
        |i, _| baseline[i] / mid,
        |i, _| measured[i] * scale / mid,
    );
    if result.decision == "complex" {
        result.decision = fit.realisation(&network);
    }
    if result.decision != "complex" {
        return Ok((None, result));
    }
    let calibration = candidate
        .circuit_fit
        .as_mut()
        .ok_or("stock device has no circuit calibration")?;
    calibration.gain *= scale;
    if wiring.check_playback(&candidate).is_err() {
        result.decision = "playback headroom";
        return Ok((None, result));
    }
    Ok((Some(candidate), result))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selection_checks_phase_and_each_held_out_octave() {
        let one = Complex64::new(1.0, 0.0);
        let points = [20.0, 21.0, 200.0, 201.0].map(|hz| Point {
            hz,
            target: one,
            path: one,
        });
        let baseline = |_, _: &Point| Complex64::new(0.0, 1.0);
        let improved = compare(&points, baseline, |i, _| {
            assert_eq!(i % 2, 1);
            one
        });
        assert_eq!(improved.decision, "complex");

        let poor_octave = compare(&points, baseline, |_, point| {
            if point.hz < 100.0 {
                one * db_to_lin(1.01)
            } else {
                one
            }
        });
        assert_eq!(poor_octave.decision, "held-out octave");
        assert_eq!(
            compare(&points, baseline, baseline).decision,
            "held-out complex error"
        );
    }
}
