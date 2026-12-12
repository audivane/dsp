//! The intermediate-phase twin: a fractional power of the outside-zero
//! all-pass, cut where the response meets the contract.

use std::f64::consts::PI;

use rustfft::num_complex::Complex64;

use super::cepstrum::{reflect_nyquist_real_zeros, scaled_log_cepstrum};
use super::check::{check_magnitude, unit_magnitudes};
use super::roots::{ROOT_FFT_LEN_PER_TAP, eval_poly, polish_roots, polynomial_roots, trim_zeros};
use super::work::Work;
use super::{
    Check, Contract, INTERMEDIATE_MAX_GROWTH, Method, MinimumPhase, MinimumPhaseError,
    ROOT_MAX_TAPS, UPPER_LEVEL_DB, UPPER_TOLERANCE_DB, contour_radii, fft_len_for, minimum_phase,
};

/// Each intermediate-phase cut attempt discards this much less energy than
/// the one before (the first is at the contract's stopband error bound).
const INTERMEDIATE_CUT_STEP_DB: f64 = 10.0;

/// Cut attempts per intermediate-phase design before giving up (down to
/// 110 dB under the first cut level).
const INTERMEDIATE_CUT_TRIES: usize = 12;
// ---------------------------------------------------------------------------
// Intermediate phase

/// Intermediate-phase twin of the linear-phase `h`: the same magnitude, and
/// a phase `mix * phase_linear + (1 - mix) * phase_minimum` (pure delay
/// aside), so `mix = 0` is [`minimum_phase`] and `mix = 1` returns `h`.
///
/// # Method
///
/// The linear twin is the minimum-phase one times an all-pass `F` (one
/// factor per zero outside the unit circle). The blend multiplies the
/// minimum-phase twin by `F^mix`, or equivalently the linear one by
/// `F^-(1 - mix)`, a fractional power that only changes the phase:
///
/// * Up to [`ROOT_MAX_TAPS`] taps the outside zeros come from the root path
///   and each factor's phase is evaluated in closed form, continuous in
///   frequency: `arg(1 - e^{-jw} / conj z) - arg(1 - e^{jw} / z)` (both
///   arguments stay in the right half plane). Its constant and linear terms
///   (a phase offset and a pure delay) are dropped.
/// * Longer kernels use the radially scaled complex cepstrum of
///   [`minimum_phase`]: the anticausal part `ĝ[-m]` (the outside zeros) is
///   folded onto the causal side by the fraction `1 - mix` and kept by the
///   fraction `mix`, which leaves `ĝ[m] + ĝ[-m]`, and so the magnitude, as
///   it was. The odd-length real zeros next to `z = -1` are still reflected
///   whole first (a small phase deviation, no magnitude change).
///
/// The result is not finite: fractional powers of the zero factors ring on
/// both sides of the linear support. The response is evaluated over `[-2N,
/// 3N)` and cut where its samples fall under the contract's stopband error
/// bound (relative to the impulse peak), then checked against the contract
/// exactly like the minimum-phase twin. A failed check tightens the
/// cut by `INTERMEDIATE_CUT_STEP_DB` at a time; the kernel may grow to
/// [`INTERMEDIATE_MAX_GROWTH`] times the linear length, so the returned
/// kernel is always longer than `h`.
pub fn intermediate_phase(
    h: &[f64],
    contract: &Contract,
    mix: f64,
) -> Result<MinimumPhase, MinimumPhaseError> {
    let n = h.len();
    if h.iter().any(|x| !x.is_finite()) || h.iter().all(|&x| x == 0.0) || !mix.is_finite() {
        return Err(MinimumPhaseError::BadInput);
    }
    let mix = mix.clamp(0.0, 1.0);
    if mix == 0.0 {
        return minimum_phase(h, contract);
    }
    if mix == 1.0 || n <= 1 {
        return Ok(MinimumPhase {
            kernel: h.to_vec(),
            method: if n <= ROOT_MAX_TAPS {
                Method::Roots
            } else {
                Method::Cepstrum
            },
            fft_len: 0,
            radius_taps: 0.0,
            max_phase_step: 0.0,
            reflected_zeros: 0,
            tail: 0.0,
            floored_bins: 0,
            exact: true,
            check: None,
        });
    }
    if n <= ROOT_MAX_TAPS {
        intermediate_by_roots(h, contract, mix)
    } else {
        intermediate_by_cepstrum(h, contract, mix)
    }
}

/// Cut a two-sided response `x` to the span from its first to its last
/// sample above `level` (absolute), returning `(start, end)` indices. A
/// per-sample level, unlike an energy budget, ignores the f64 rounding noise
/// spread over millions of samples of a long kernel's far tails.
fn cut_level(x: &[f64], level: f64) -> (usize, usize) {
    let start = x.iter().position(|v| v.abs() > level).unwrap_or(0);
    let end = x
        .iter()
        .rposition(|v| v.abs() > level)
        .map_or(x.len(), |i| i + 1);
    (start, end.max(start + 1))
}

/// First cut level of an intermediate-phase design (dB re the impulse
/// peak): the stopband error bound, or, where stopband sidelobes reach above
/// -100 dB (beta under ~14), the absolute error that keeps them within 0.01
/// dB there: `-100 - 59` dB.
fn intermediate_first_cut_db(contract: &Contract) -> f64 {
    let upper = UPPER_LEVEL_DB
        - 20.0
            * (10.0_f64.powf(UPPER_TOLERANCE_DB / 20.0) - 1.0)
                .recip()
                .log10();
    contract.stopband_error_bound_db().min(upper)
}

/// End index (exclusive) of the block with the smallest peak after the
/// impulse peak, blocks of `x.len() / 512` samples: where a decaying tail
/// meets noise that grows with time.
fn envelope_minimum_after_peak(x: &[f64]) -> usize {
    let block = (x.len() / 512).max(1);
    let peak_at = x
        .iter()
        .enumerate()
        .fold((0, 0.0_f64), |(bi, bv), (i, v)| {
            if v.abs() > bv { (i, v.abs()) } else { (bi, bv) }
        })
        .0;
    let mut best = (x.len(), f64::INFINITY);
    let mut start = (peak_at / block + 1) * block;
    while start < x.len() {
        let end = (start + block).min(x.len());
        let m = x[start..end].iter().fold(0.0_f64, |a, v| a.max(v.abs()));
        if m < best.1 {
            best = (end, m);
        }
        start = end;
    }
    best.0
}

/// Shared tail of both intermediate paths: cut `x` (a two-sided response,
/// sign already fixed) where its samples fall under a level, and check it.
/// The level starts at [`intermediate_first_cut_db`] and drops by
/// [`INTERMEDIATE_CUT_STEP_DB`] until the check passes.
fn cut_and_check(
    x: &[f64],
    n: usize,
    lin_mag: &[f64],
    contract: &Contract,
    w: &mut Work,
) -> Result<(Vec<f64>, Check, f64), MinimumPhaseError> {
    let peak = x.iter().fold(0.0_f64, |m, v| m.max(v.abs()));
    let total: f64 = x.iter().map(|v| v * v).sum();
    // On the cepstral path the far right of `x` is f64 rounding noise
    // amplified by the contour scaling `e^{alpha t}` (about -200 dB re the
    // peak at 1M taps, 3N); the decaying tail meets it at the envelope's
    // minimum. Never cut past that.
    let right_limit = envelope_minimum_after_peak(x);
    let x = &x[..right_limit];
    let max_len = (INTERMEDIATE_MAX_GROWTH * n as f64) as usize;
    let mut last_error = MinimumPhaseError::BadInput;
    let mut last_cut = (usize::MAX, usize::MAX);
    for attempt in 0..INTERMEDIATE_CUT_TRIES {
        let level_db =
            intermediate_first_cut_db(contract) - INTERMEDIATE_CUT_STEP_DB * attempt as f64;
        let (start, end) = cut_level(x, peak * 10.0_f64.powf(level_db / 20.0));
        if end - start > max_len {
            return Err(MinimumPhaseError::TooLong {
                taps: n,
                needed: end - start,
            });
        }
        if (start, end) == last_cut {
            continue;
        }
        last_cut = (start, end);
        let kernel = x[start..end].to_vec();
        let res = check_magnitude(lin_mag, &kernel, contract, w);
        match res {
            Ok(check) => {
                let kept: f64 = kernel.iter().map(|v| v * v).sum();
                let tail = ((total - kept).max(0.0) / kept.max(f64::MIN_POSITIVE)).sqrt();
                return Ok((kernel, check, tail));
            }
            Err(e) => last_error = e,
        }
    }
    Err(last_error)
}

fn intermediate_by_roots(
    h: &[f64],
    contract: &Contract,
    mix: f64,
) -> Result<MinimumPhase, MinimumPhaseError> {
    let n = h.len();
    let (lead, trail) = trim_zeros(h);
    let core = &h[lead..n - trail];
    let m = core.len();
    // The cut response spans up to 3N; keep the circular grid well clear.
    let l = (n * ROOT_FFT_LEN_PER_TAP).next_power_of_two().max(512);
    let mut work = Work::new(l);
    let lin_mag = unit_magnitudes(h, &mut work);
    if m < 2 {
        return intermediate_phase(h, contract, 1.0);
    }
    let mut roots = polynomial_roots(core).ok_or(MinimumPhaseError::Roots { taps: n })?;
    polish_roots(core, &mut roots);
    let eps = f64::EPSILON / 2.0;
    let outside: Vec<Complex64> = roots
        .iter()
        .copied()
        .filter(|&z| {
            let cond = eval_poly(core, z).cond;
            let uncertain = 64.0 * (eps + (m + 1) as f64 * eps * eps * cond);
            z.norm() - 1.0 > uncertain
        })
        .collect();
    let p = 1.0 - mix;
    work.time.fill(0.0);
    work.time[..m].copy_from_slice(core);
    work.forward();
    let half = l / 2;
    let one = Complex64::new(1.0, 0.0);
    for (k, c) in work.spec.iter_mut().enumerate() {
        let e = Complex64::from_polar(1.0, -PI * k as f64 / half as f64);
        let mut phase = 0.0;
        for &z in &outside {
            phase += (one - e / z.conj()).arg() - (one - e.conj() / z).arg();
        }
        *c *= Complex64::from_polar(1.0, p * phase);
    }
    work.inverse();
    // Two-sided response over t in [-n, 2n): negative times wrap.
    let sign = if work.time.iter().sum::<f64>() * core.iter().sum::<f64>() < 0.0 {
        -1.0
    } else {
        1.0
    };
    let x: Vec<f64> = (-2 * n as i64..3 * n as i64)
        .map(|t| sign * work.time[t.rem_euclid(l as i64) as usize])
        .collect();
    let (kernel, check, tail) = cut_and_check(&x, n, &lin_mag, contract, &mut work)?;
    Ok(MinimumPhase {
        kernel,
        method: Method::Roots,
        fft_len: l,
        radius_taps: 0.0,
        max_phase_step: 0.0,
        reflected_zeros: outside.len(),
        tail,
        floored_bins: 0,
        exact: true,
        check: Some(check),
    })
}

fn intermediate_by_cepstrum(
    h: &[f64],
    contract: &Contract,
    mix: f64,
) -> Result<MinimumPhase, MinimumPhaseError> {
    let n = h.len();
    let l = fft_len_for(n);
    let half = l / 2;
    let mut work = Work::new(l);
    let lin_mag = unit_magnitudes(h, &mut work);
    let p = 1.0 - mix;
    let mut last_error = MinimumPhaseError::BadInput;
    for &radius in contour_radii(n) {
        let alpha = radius / n as f64;
        let mut g = h.to_vec();
        let deflated = reflect_nyquist_real_zeros(&mut g, alpha.exp());
        let info = match scaled_log_cepstrum(&g, alpha, &mut work) {
            Ok(info) => info,
            Err(e) => {
                last_error = e;
                continue;
            }
        };
        drop(g);
        // Fold the fraction p of the anticausal part (outside zeros) onto
        // the causal side, keep the fraction mix where it is.
        {
            let (causal, anti) = work.time.split_at_mut(half);
            for (m, c) in causal.iter_mut().enumerate().skip(1) {
                let a = &mut anti[half - m];
                *c += p * *a * (-2.0 * alpha * m as f64).exp();
                *a *= mix;
            }
        }
        work.time[0] += info.lag * alpha;
        work.exponentiate();
        // Unscale over t in [-2n, 3n) (negative times wrap to the end).
        let x: Vec<f64> = (-2 * n as i64..3 * n as i64)
            .map(|t| {
                let v = work.time[t.rem_euclid(l as i64) as usize];
                info.sign * v * (alpha * t as f64).exp()
            })
            .collect();
        if x.iter().any(|v| !v.is_finite()) {
            last_error = MinimumPhaseError::BadInput;
            continue;
        }
        match cut_and_check(&x, n, &lin_mag, contract, &mut work) {
            Ok((kernel, check, tail)) => {
                return Ok(MinimumPhase {
                    kernel,
                    method: Method::Cepstrum,
                    fft_len: l,
                    radius_taps: radius,
                    max_phase_step: info.max_step,
                    reflected_zeros: info.lag as usize + deflated,
                    tail,
                    floored_bins: info.floored,
                    exact: true,
                    check: Some(check),
                });
            }
            Err(e @ MinimumPhaseError::TooLong { .. }) => return Err(e),
            Err(e) => last_error = e,
        }
    }
    Err(last_error)
}
