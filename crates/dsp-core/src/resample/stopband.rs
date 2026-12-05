//! Certified stopband start and peak of a measured impulse: a Taylor bound
//! per FFT bin interval, refined with Chebyshev interpolation where the
//! bound comes close to the level found.

use rustfft::num_complex::Complex64;
use std::f64::consts::PI;

use super::dft::{dft_complex, frac};

/// The stopband part of the response summary: where it starts and an upper
/// bound on the continuous response from there to the output Nyquist.
#[derive(Clone, Copy, Debug)]
pub(super) struct StopbandSummary {
    /// First frequency after which the response is certified at or below the
    /// target (the start bound itself, when it never gets there).
    pub(super) start_hz: f64,
    /// Upper bound on `|H|` from `start_hz` to the output Nyquist, dB re the
    /// passband.
    pub(super) peak_db: f64,
}

/// Intervals whose bound could exceed the best level found by more than this
/// are refined, so the certified stopband peak is at most about this far
/// above the true one.
pub const STOPBAND_PEAK_TOLERANCE_DB: f64 = 0.01;

/// Truncation terms of the bounds (Taylor remainder, interpolation error)
/// stay this far under the level they certify: the target for the start,
/// the peak found for the peak (0.0017 dB).
const STOPBAND_BOUND_FLOOR_DB: f64 = 80.0;

/// Truncation terms of the start bound stay this far under the target.
const STOPBAND_START_FLOOR_DB: f64 = 60.0;

/// Cells per refined bin interval (the polynomial bound is taken per cell).
const STOPBAND_CELLS: usize = 64;

/// Upper limit on refined bin intervals; past it the remaining intervals keep
/// their (still valid, looser) Taylor bound.
const STOPBAND_MAX_REFINED: usize = 8192;

/// One refined bin interval: bounds on cells of `[lo, hi]` Hz and the values
/// actually evaluated in it.
struct Refined {
    lo: f64,
    hi: f64,
    /// Upper bound on `|H| / gain` over each of [`STOPBAND_CELLS`] equal cells.
    cells: Vec<f64>,
    /// Exact `(f, |H| / gain)` at the interpolation nodes.
    nodes: Vec<(f64, f64)>,
    /// Interpolation error bound included in `cells`.
    error: f64,
}

impl Refined {
    fn cell(&self, i: usize) -> (f64, f64) {
        let w = (self.hi - self.lo) / self.cells.len() as f64;
        (self.lo + w * i as f64, self.lo + w * (i + 1) as f64)
    }
}

/// Chebyshev interpolation of `Hc(f) = e^{j 2 pi f c / rate} H(f)`
/// (`c` = centre of `h`) on each `[lo, hi]` from `m` first-kind nodes,
/// evaluated directly, and a rigorous bound per cell:
///
/// * `|Hc^(m)| <= (M/2)^m sum |h|` for an `M`-tap `h`, so interpolation from
///   `m` Chebyshev nodes on a half-width of `rad` radians is within
///   `E = 2 sqrt(2) sum |h| (s/2)^m / m!`, `s = rad M / 2`, of `Hc`
///   (real and imaginary parts separately); `m` is the smallest with
///   `E <= floor`;
/// * on a cell of half-width `eta` (in the interval's `[-1, 1]` variable)
///   around `t`, `|P(t + x)|^2 <= sum_q |e_q| eta^q` with `e_q` the Taylor
///   coefficients of `|P|^2` at `t` (exact: `P` is a polynomial).
///
/// The bound is exact arithmetic; f64 rounding of the direct sums (below
/// -280 dB re the passband) is not in it.
fn refine_intervals(
    h: &[f64],
    rate: f64,
    gain: f64,
    spans: &[(f64, f64)],
    floor: f64,
) -> Vec<Refined> {
    let len = h.len().max(1);
    let center = (len - 1) as f64 / 2.0;
    let half_len = center.max(0.5);
    let abs_sum: f64 = h.iter().map(|x| x.abs()).sum::<f64>() / gain;
    let interp_error = |s: f64, m: usize| {
        let mut t = 2.0 * std::f64::consts::SQRT_2 * abs_sum;
        for k in 1..=m {
            t *= s / 2.0 / k as f64;
        }
        t
    };
    // Node count from the widest span.
    let widest = spans
        .iter()
        .map(|&(lo, hi)| hi - lo)
        .fold(0.0_f64, f64::max);
    let s_widest = half_len * PI * widest / rate;
    let mut m = 4;
    while m < 40 && interp_error(s_widest, m) > floor {
        m += 1;
    }
    let nodes: Vec<f64> = (0..m)
        .map(|i| ((2 * i + 1) as f64 * PI / (2 * m) as f64).cos())
        .collect();
    let freqs: Vec<f64> = spans
        .iter()
        .flat_map(|&(lo, hi)| {
            let (mid, hw) = (0.5 * (lo + hi), 0.5 * (hi - lo));
            nodes.iter().map(move |t| mid + hw * t)
        })
        .collect();
    let values = dft_complex(h, rate, &freqs);
    let zero = Complex64::new(0.0, 0.0);
    spans
        .iter()
        .enumerate()
        .map(|(idx, &(lo, hi))| {
            let error = interp_error(half_len * PI * (hi - lo) / rate, m);
            // Centred, normalised node values.
            let v: Vec<Complex64> = (0..m)
                .map(|i| {
                    let cyc = freqs[idx * m + i] / rate;
                    let p_hi = cyc * center;
                    let p_lo = cyc.mul_add(center, -p_hi);
                    let rot = Complex64::from_polar(1.0, 2.0 * PI * (frac(p_hi) + p_lo));
                    values[idx * m + i] * rot / gain
                })
                .collect();
            let nodes = (0..m).map(|i| (freqs[idx * m + i], v[i].norm())).collect();
            // Chebyshev coefficients a_k, P(t) = sum a_k T_k(t).
            let mut a: Vec<Complex64> = (0..m)
                .map(|k| {
                    let mut acc = zero;
                    for (i, vi) in v.iter().enumerate() {
                        acc += vi * ((k * (2 * i + 1)) as f64 * PI / (2 * m) as f64).cos();
                    }
                    acc * (2.0 / m as f64)
                })
                .collect();
            a[0] *= 0.5;
            // ders[j]: Chebyshev coefficients of P^(j) / j!.
            let mut ders = vec![a];
            for j in 1..m {
                let prev = &ders[j - 1];
                let deg = prev.len() - 1;
                if deg == 0 {
                    break;
                }
                let mut b = vec![zero; deg + 1];
                for k in (1..=deg).rev() {
                    b[k - 1] = b.get(k + 1).copied().unwrap_or(zero) + prev[k] * (2.0 * k as f64);
                }
                b[0] *= 0.5;
                b.truncate(deg);
                for c in &mut b {
                    *c /= j as f64;
                }
                ders.push(b);
            }
            let clenshaw = |c: &[Complex64], t: f64| -> Complex64 {
                let (mut b1, mut b2) = (zero, zero);
                for &ck in c.iter().skip(1).rev() {
                    let b0 = ck + b1 * (2.0 * t) - b2;
                    b2 = b1;
                    b1 = b0;
                }
                c[0] + b1 * t - b2
            };
            let eta = 1.0 / STOPBAND_CELLS as f64;
            let cells = (0..STOPBAND_CELLS)
                .map(|g| {
                    let t = -1.0 + (2 * g + 1) as f64 * eta;
                    let d: Vec<Complex64> = ders.iter().map(|c| clenshaw(c, t)).collect();
                    let mut bound = 0.0;
                    let mut power = 1.0;
                    for q in 0..(2 * d.len() - 1) {
                        let mut eq = 0.0;
                        for i in q.saturating_sub(d.len() - 1)..=q.min(d.len() - 1) {
                            eq += (d[i] * d[q - i].conj()).re;
                        }
                        bound += if q == 0 { eq } else { eq.abs() * power };
                        power *= eta;
                    }
                    bound.max(0.0).sqrt() + error
                })
                .collect();
            Refined {
                lo,
                hi,
                cells,
                nodes,
                error,
            }
        })
        .collect()
}

/// Per-bin Taylor bounds of [`stopband_summary`], extended term by term.
struct TaylorBound {
    /// Partial sums `sum_{j<p} |Hc^(j)(f_k)| r^j / j!` (normalised), bins
    /// `k_lo ..`.
    partial: Vec<f64>,
    /// `((n - c) / (M/2))^(p-1) h[n]`.
    buf: Vec<f64>,
    p: usize,
    /// `s^(p-1) / (p-1)!`.
    coef: f64,
    s: f64,
    center: f64,
    half_len: f64,
    abs_sum: f64,
    gain: f64,
    k_lo: usize,
    /// Forward plan, time buffer, spectrum and scratch, made on first use.
    fft: Option<TaylorFft>,
    n_fft: usize,
}

struct TaylorFft {
    plan: std::sync::Arc<dyn realfft::RealToComplex<f64>>,
    time: Vec<f64>,
    spec: Vec<Complex64>,
    scratch: Vec<Complex64>,
}

impl TaylorBound {
    /// Remainder `s^p / p! sum |h|` of the current partial sums.
    fn remainder(&self) -> f64 {
        self.coef * self.s / self.p as f64 * self.abs_sum
    }

    /// Add terms until the remainder is at most `floor` (at most 40 terms).
    fn extend(&mut self, floor: f64) {
        while self.p < 40 && self.remainder() > floor {
            let n_fft = self.n_fft;
            let fft = self.fft.get_or_insert_with(|| {
                let plan = realfft::RealFftPlanner::<f64>::new().plan_fft_forward(n_fft);
                let scratch = plan.make_scratch_vec();
                TaylorFft {
                    plan,
                    time: vec![0.0; n_fft],
                    spec: vec![Complex64::new(0.0, 0.0); n_fft / 2 + 1],
                    scratch,
                }
            });
            for (n, v) in self.buf.iter_mut().enumerate() {
                *v *= (n as f64 - self.center) / self.half_len;
            }
            fft.time.fill(0.0);
            fft.time[..self.buf.len()].copy_from_slice(&self.buf);
            fft.plan
                .process_with_scratch(&mut fft.time, &mut fft.spec, &mut fft.scratch)
                .expect("stopband bound FFT");
            let spec = &fft.spec;
            self.coef *= self.s / self.p as f64;
            let w = self.coef / self.gain;
            for (u, c) in self.partial.iter_mut().zip(&spec[self.k_lo..]) {
                *u += c.norm() * w;
            }
            self.p += 1;
        }
    }

    /// Bound on `|H| / gain` over bin `k`'s interval.
    fn at(&self, k: usize) -> f64 {
        self.partial[k - self.k_lo] + self.remainder()
    }
}

/// Where a stopband starts, and the target attenuation that bounds the
/// certified peak's truncation floor.
#[derive(Clone, Copy, Debug)]
pub(super) enum StopbandStart {
    /// The first frequency after which the response never rises above
    /// `target_db` (a kernel's own stopband edge).
    Target(f64),
    /// A start the design fixes (a block FFT's image band, above its
    /// passband's own edge at the source Nyquist).
    At { hz: f64, target_db: f64 },
}

impl StopbandStart {
    fn target_db(self) -> f64 {
        match self {
            Self::Target(db) | Self::At { target_db: db, .. } => db,
        }
    }
}

/// Certified stopband start and peak of the impulse `h` (rate `rate`,
/// passband gain `gain`), from its `n_fft`-point FFT magnitude `mag`
/// (normalised by `gain`), searched from `from_hz` (the source Nyquist) up
/// for the target attenuation, unless [`StopbandStart::At`] fixes the start
/// (a block FFT's image band, above its passband's own edge at the Nyquist).
///
/// Sampled maxima of an FFT miss lobes narrower than a bin (the first lobe
/// after a Kaiser transition can be), so every point of the band gets a
/// bound instead:
///
/// 1. Every bin's interval (one bin wide, centred on the bin) gets the
///    Taylor bound `sum_{j<p} |Hc^(j)(f_k)| r^j / j! + (M r / 2)^p / p!
///    sum |h|` (`r` half a bin in radians, `Hc` the transform about the
///    centre of `h`), from `p - 1` extra FFTs of `((n - c) / (M/2))^j h[n]`.
/// 2. Intervals whose bound could exceed the target, or the best level found
///    by more than [`STOPBAND_PEAK_TOLERANCE_DB`], get the cell bounds of
///    [`refine_intervals`], until none is left.
///
/// The truncation terms stay [`STOPBAND_START_FLOOR_DB`] under the target for
/// the start and [`STOPBAND_BOUND_FLOOR_DB`] under the peak found for the
/// peak, but not below 20 dB under the evaluation floor `u sqrt(M) |h|_2`
/// (the rms f64 rounding of one M-term sum). So the returned peak is an upper
/// bound on the continuous response from the start to the output Nyquist, and
/// above its true value by at most `STOPBAND_PEAK_TOLERANCE_DB` + 0.002 dB,
/// or by the evaluation floor (absolute), whichever is larger. That is exact
/// arithmetic; the f64 rounding of the evaluations comes on top. The start
/// is the end of the last cell whose bound exceeds the target (or of the
/// last sample above it), or the start the design fixes.
pub(super) fn stopband_summary(
    h: &[f64],
    rate: f64,
    gain: f64,
    n_fft: usize,
    mag: &[f64],
    from_hz: f64,
    start: StopbandStart,
) -> StopbandSummary {
    let nyquist = rate / 2.0;
    let max_bin = mag.len() - 1;
    let bin_hz = rate / n_fft as f64;
    let target = crate::db_to_lin(-start.target_db());
    let below = crate::db_to_lin(-STOPBAND_BOUND_FLOOR_DB);
    let tol = crate::db_to_lin(STOPBAND_PEAK_TOLERANCE_DB);
    let freq = |k: usize| k as f64 * bin_hz;
    let k_lo = (((from_hz / bin_hz) - 0.5).ceil().max(0.0) as usize).min(max_bin);
    let span = |k: usize| {
        let lo = (freq(k) - 0.5 * bin_hz).max(from_hz);
        let hi = (freq(k) + 0.5 * bin_hz).min(nyquist);
        (lo, hi.max(lo))
    };

    // 1. Taylor bound per bin interval, first to the target's floor.
    let len = h.len().max(1);
    let center = (len - 1) as f64 / 2.0;
    let half_len = center.max(0.5);
    let abs_sum: f64 = h.iter().map(|x| x.abs()).sum::<f64>() / gain;
    // The f64 evaluations themselves are only good to about the rms rounding
    // error of an M-term sum, `u sqrt(M) |h|_2` (-265 dB re the passband at
    // 4M taps, -300 dB at 1k): no interval is refined to resolve differences
    // below it, and truncation terms stop 20 dB under it.
    let l2: f64 = h.iter().map(|x| x * x).sum::<f64>().sqrt() / gain;
    let eval_floor = f64::EPSILON / 2.0 * (len as f64).sqrt() * l2;
    let rounding = eval_floor * 0.1;
    let mut taylor = TaylorBound {
        partial: mag[k_lo..].to_vec(),
        buf: h.to_vec(),
        p: 1,
        coef: 1.0,
        s: half_len * PI / n_fft as f64,
        center,
        half_len,
        abs_sum,
        gain,
        k_lo,
        fft: None,
        n_fft,
    };
    let mut floor = (target * crate::db_to_lin(-STOPBAND_START_FLOOR_DB)).max(rounding);
    taylor.extend(floor);

    let mut refined: Vec<Option<Refined>> = (k_lo..=max_bin).map(|_| None).collect();
    let refine = |todo: Vec<usize>, refined: &mut Vec<Option<Refined>>, floor: f64| {
        let done = refined.iter().filter(|r| r.is_some()).count();
        let todo: Vec<usize> = todo
            .into_iter()
            .take(STOPBAND_MAX_REFINED.saturating_sub(done))
            .collect();
        let spans: Vec<(f64, f64)> = todo.iter().map(|&k| span(k)).collect();
        let out = refine_intervals(h, rate, gain, &spans, floor);
        for (k, r) in todo.into_iter().zip(out) {
            refined[k - k_lo] = Some(r);
        }
    };

    // 2a. The start. A design that carries its own (a block FFT's image band,
    // above its passband edge at the Nyquist) takes it as given; otherwise a
    // sample above the target proves the response exceeds it there, and after
    // the last such sample every interval whose bound exceeds the target is
    // refined, so the start is the end of the last cell that still might.
    let start = match start {
        StopbandStart::At { hz, .. } => hz.clamp(from_hz, nyquist),
        StopbandStart::Target(_) => {
            let proven = (k_lo..=max_bin)
                .rev()
                .find(|&k| freq(k) >= from_hz && mag[k] > target);
            let resolve_from = proven.unwrap_or(k_lo);
            let todo: Vec<usize> = (resolve_from..=max_bin)
                .filter(|&k| Some(k) == proven || taylor.at(k) > target)
                .collect();
            refine(todo, &mut refined, floor);
            let mut start = proven.map_or(from_hz, freq);
            for k in resolve_from..=max_bin {
                match &refined[k - k_lo] {
                    Some(r) => {
                        for (c, &b) in r.cells.iter().enumerate() {
                            if b > target {
                                start = start.max(r.cell(c).1);
                            }
                        }
                    }
                    // Not refined (limit reached): its whole span stays suspect.
                    None if taylor.at(k) > target => start = start.max(span(k).1),
                    None => {}
                }
            }
            if start >= nyquist {
                // Never certified under the target: report the worst level
                // from the source Nyquist up.
                start = from_hz;
            }
            start
        }
    };

    // 2b. The peak from `start` up: tighten the truncation terms to the level
    // found there, then refine every interval that could beat the best level
    // found so far by more than the tolerance.
    let after = |k: usize| span(k).1 > start;
    let lower_bound = |refined: &[Option<Refined>]| {
        let mut lower = 0.0_f64;
        for k in k_lo..=max_bin {
            if freq(k) >= start {
                lower = lower.max(mag[k]);
            }
            if let Some(r) = &refined[k - k_lo] {
                for &(f, v) in &r.nodes {
                    if f >= start {
                        lower = lower.max(v);
                    }
                }
            }
        }
        lower
    };
    loop {
        let lower = lower_bound(&refined);
        let peak_floor = (lower.min(target) * below).max(rounding);
        if peak_floor < floor {
            floor = peak_floor;
            taylor.extend(floor);
            // Earlier refinements to a looser floor are redone.
            let redo: Vec<usize> = (k_lo..=max_bin)
                .filter(|&k| {
                    after(k) && refined[k - k_lo].as_ref().is_some_and(|r| r.error > floor)
                })
                .collect();
            for &k in &redo {
                refined[k - k_lo] = None;
            }
            refine(redo, &mut refined, floor);
            continue;
        }
        let todo: Vec<usize> = (k_lo..=max_bin)
            .filter(|&k| {
                after(k) && refined[k - k_lo].is_none() && taylor.at(k) > lower * tol + eval_floor
            })
            .collect();
        let done = refined.iter().filter(|r| r.is_some()).count();
        if todo.is_empty() || done >= STOPBAND_MAX_REFINED {
            break;
        }
        refine(todo, &mut refined, floor);
    }
    let mut peak = 0.0_f64;
    for k in (k_lo..=max_bin).filter(|&k| after(k)) {
        match &refined[k - k_lo] {
            Some(r) => {
                for (c, &b) in r.cells.iter().enumerate() {
                    if r.cell(c).1 > start {
                        peak = peak.max(b);
                    }
                }
            }
            None => peak = peak.max(taylor.at(k)),
        }
    }
    StopbandSummary {
        start_hz: start,
        peak_db: crate::lin_to_db(peak.max(1.0e-30)),
    }
}
