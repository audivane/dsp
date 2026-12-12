//! The cepstral path for long kernels: the radially scaled complex
//! cepstrum, its unwrapping, and the reflection of real zeros next to
//! `z = -1` before it runs.

use std::f64::consts::PI;

use rustfft::num_complex::Complex64;

use super::check::{check_magnitude, unit_magnitudes};
use super::work::Work;
use super::{Contract, Method, MinimumPhase, MinimumPhaseError, contour_radii, fft_len_for};

/// Largest phase change accepted between adjacent FFT bins while unwrapping.
const MAX_PHASE_STEP: f64 = PI / 2.0;

/// Largest accepted distance of the unwrapped Nyquist phase from a multiple of
/// pi (radians).
const MAX_RESIDUE: f64 = 0.25;

/// The same when the Nyquist bin itself is under [`NOISE_FLOOR`] and its
/// phase is extrapolated over the trailing floored run. That happens on long
/// kernels: even lengths have a zero at `z = -1` just inside the contour, so
/// the phase still turns by a fraction of a radian over the last bin, and a
/// long floored run near Nyquist carries no phase information at all. Any
/// residue then only picks the nearest multiple of pi; the residue is spread
/// over the floored bins, and the magnitude check covers the result.
const MAX_RESIDUE_FLOORED: f64 = PI / 2.0;
/// Below this fraction of the peak (-220 dB) the scaled spectrum of a long,
/// high-beta kernel is within ~50 dB of the rounding noise of its own f64
/// coefficients (about -275 dB at 4M taps). That noise has zeros scattered
/// within a few 1/N of the unit circle; where one sits near the contour the
/// unwrapping step is ambiguous, and either choice only reflects (or not) a
/// zero whose effect stays at the noise level. Steps between such bins are
/// therefore not subject to [`MAX_PHASE_STEP`].
const NOISE_LEVEL: f64 = 1.0e-11;

/// Bins below this fraction of the peak (-320 dB, FFT rounding) carry no
/// phase at all: they are floored and continue the local phase trend.
const NOISE_FLOOR: f64 = 1.0e-16;
pub(super) fn by_cepstrum(
    h: &[f64],
    contract: &Contract,
) -> Result<MinimumPhase, MinimumPhaseError> {
    let n = h.len();
    let mut work = Work::new(fft_len_for(n));
    let lin_mag = unit_magnitudes(h, &mut work);
    let mut last_error = MinimumPhaseError::BadInput;
    for &radius in contour_radii(n) {
        let alpha = radius / n as f64;
        // Zeros between the unit circle and the contour would not be
        // reflected. On these lengths the only ones are real zeros next to
        // z = -1 (see `reflect_nyquist_real_zeros`); reflect them exactly
        // first.
        let mut g = h.to_vec();
        let deflated = reflect_nyquist_real_zeros(&mut g, alpha.exp());
        let attempt = scaled_cepstrum(&g, alpha, &mut work);
        drop(g);
        let mut result = match attempt {
            Ok(result) => result,
            Err(e) => {
                last_error = e;
                continue;
            }
        };
        result.reflected_zeros += deflated;
        match check_magnitude(&lin_mag, &result.kernel, contract, &mut work) {
            Ok(check) => {
                result.check = Some(check);
                return Ok(result);
            }
            Err(e) => last_error = e,
        }
    }
    Err(last_error)
}
/// `sum h[n] z^-n` at the real point `z = -x` (Horner in `-1/x`, `x >= 1`).
fn eval_negative_real(h: &[f64], x: f64) -> f64 {
    let y = -1.0 / x;
    h.iter().rev().fold(0.0, |acc, &c| acc * y + c)
}

/// [`eval_negative_real`] at several points in one pass over `h`, each in
/// exactly its order (independent chains, so the pass is not bound by one
/// chain's latency).
fn eval_negative_real_many(h: &[f64], xs: [f64; SCAN_LANES]) -> [f64; SCAN_LANES] {
    let y: [f64; SCAN_LANES] = std::array::from_fn(|j| -1.0 / xs[j]);
    let mut acc = [0.0; SCAN_LANES];
    for &c in h.iter().rev() {
        for j in 0..SCAN_LANES {
            acc[j] = acc[j] * y[j] + c;
        }
    }
    acc
}

/// Scan points evaluated per pass over the kernel.
const SCAN_LANES: usize = 8;

/// Grid points per contour radius scanned for real zeros near `z = -1`.
const NYQUIST_SCAN_POINTS: usize = 64;

/// Reflect every real zero `z = -x` of `h` with `1 < x < rho` to `-1/x`, in
/// place, and return how many there were.
///
/// A linear-phase kernel of odd length has a stationary point of its
/// zero-phase amplitude at the output Nyquist. When the last half sidelobe
/// stops just short of zero there, the kernel has a reciprocal pair of real
/// zeros `-x`, `-1/x` arbitrarily close to the unit circle (0.88/N for 63
/// taps, x2, beta 8), which no contour radius can separate. The zero is
/// found by bisection on sign changes over `NYQUIST_SCAN_POINTS` points of
/// `(1, rho]` and reflected exactly: `H(z) = (1 + x z^-1) Q(z)` (division
/// from the top end, stable for `x > 1`), then `H'(z) = (x + z^-1) Q(z)`,
/// which has the same magnitude on the unit circle.
pub(super) fn reflect_nyquist_real_zeros(h: &mut [f64], rho: f64) -> usize {
    let n = h.len();
    if n < 2 {
        return 0;
    }
    let mut found = 0;
    let ln_rho = rho.ln();
    let at = |i: usize| (ln_rho * i as f64 / NYQUIST_SCAN_POINTS as f64).exp();
    let mut i = 1;
    let mut prev_x = at(1);
    let mut prev = eval_negative_real(h, prev_x);
    // The scan points' values, [`SCAN_LANES`] per pass over `h`, from
    // index `ahead_from` (none until made, or after `h` changes).
    let mut ahead = [0.0; SCAN_LANES];
    let mut ahead_from: Option<usize> = None;
    while i < NYQUIST_SCAN_POINTS {
        i += 1;
        let x = at(i);
        let from = match ahead_from {
            Some(from) if (from..from + SCAN_LANES).contains(&i) => from,
            _ => {
                let xs = std::array::from_fn(|j| at((i + j).min(NYQUIST_SCAN_POINTS)));
                ahead = eval_negative_real_many(h, xs);
                ahead_from = Some(i);
                i
            }
        };
        let f = ahead[i - from];
        if prev != 0.0 && f != 0.0 && (prev < 0.0) != (f < 0.0) {
            let (mut lo, mut hi, mut f_lo) = (prev_x, x, prev);
            for _ in 0..80 {
                let mid = 0.5 * (lo + hi);
                let f_mid = eval_negative_real(h, mid);
                if (f_mid < 0.0) == (f_lo < 0.0) {
                    lo = mid;
                    f_lo = f_mid;
                } else {
                    hi = mid;
                }
            }
            let root = 0.5 * (lo + hi);
            // h[k] = q[k] + root q[k-1], solved from the top: q[n-2] =
            // h[n-1] / root, q[k-1] = (h[k] - q[k]) / root.
            let mut q = vec![0.0; n - 1];
            q[n - 2] = h[n - 1] / root;
            for k in (1..n - 1).rev() {
                q[k - 1] = (h[k] - q[k]) / root;
            }
            // h'[k] = root q[k] + q[k-1].
            for k in 0..n {
                let a = if k < n - 1 { root * q[k] } else { 0.0 };
                let b = if k > 0 { q[k - 1] } else { 0.0 };
                h[k] = a + b;
            }
            found += 1;
            // The reflected zero is inside now; rescan from here.
            prev = eval_negative_real(h, x);
            ahead_from = None;
        } else {
            prev = f;
        }
        prev_x = x;
    }
    found
}
/// What [`scaled_log_cepstrum`] found besides the cepstrum itself.
pub(super) struct LogCepstrum {
    /// Sign that makes the DC gain positive.
    pub(super) sign: f64,
    /// Zeros outside the contour (the pure delay removed).
    pub(super) lag: f64,
    pub(super) max_step: f64,
    pub(super) floored: usize,
}

/// Complex cepstrum `ĝ` of `g[k] = h[k] e^{-alpha k}` with the pure delay
/// removed, left in `w.time` (index `L - m` holds `ĝ[-m]`).
pub(super) fn scaled_log_cepstrum(
    h: &[f64],
    alpha: f64,
    w: &mut Work,
) -> Result<LogCepstrum, MinimumPhaseError> {
    let n = h.len();
    let l = w.fft_len;
    let half = l / 2;
    let unwrap_error = |max_phase_step, residue| MinimumPhaseError::Unwrap {
        taps: n,
        max_phase_step,
        residue,
    };

    // g[k] = h[k] e^{-alpha k}, zero padded.
    w.time.fill(0.0);
    super::work::par_chunks(&mut w.time[..n], |start, part| {
        for (i, (dst, &x)) in part.iter_mut().zip(&h[start..]).enumerate() {
            *dst = x * (-alpha * (start + i) as f64).exp();
        }
    });
    w.forward();

    // A low-pass has positive gain at DC on any circle close to the unit
    // circle; flip the sign otherwise so the log starts on the real axis.
    let sign = if w.spec[0].re < 0.0 { -1.0 } else { 1.0 };
    if w.spec[0].re == 0.0 {
        return Err(unwrap_error(f64::NAN, f64::NAN));
    }

    // ln|G| + j * unwrapped arg G, in place. Bins below the f64 rounding
    // floor of the transform (deep stopband of long, high-beta kernels) carry
    // no phase information: they get the floor as magnitude and continue the
    // local phase trend; the next reliable bin is put on the 2*pi branch
    // nearest to that prediction.
    //
    // The time buffer is free until the inverse transform: the bins'
    // magnitudes go to `time[..=half]` and the steps `arg(z_k conj z_{k-1})`
    // for `k` in `1..half` to `time[half + k]`, computed bin by bin on the
    // build threads exactly as the serial pass below would.
    let (mags, steps) = w.time.split_at_mut(half + 1);
    let spec = &w.spec;
    super::work::par_chunks(mags, |start, part| {
        for (m, c) in part.iter_mut().zip(&spec[start..]) {
            *m = (*c * sign).norm();
        }
    });
    super::work::par_chunks(steps, |start, part| {
        for (i, v) in part.iter_mut().enumerate() {
            let k = start + i + 1;
            *v = ((spec[k] * sign) * (spec[k - 1] * sign).conj()).arg();
        }
    });
    let peak = mags.iter().copied().fold(0.0_f64, f64::max);
    let floor = peak * NOISE_FLOOR;
    let noise_level = peak * NOISE_LEVEL;
    let mut prev = w.spec[0] * sign;
    let mut prev_reliable = true;
    let mut phase = 0.0_f64;
    let mut trend = 0.0_f64;
    let mut max_step = 0.0_f64;
    let mut floored = 0usize;
    let mut last_reliable = 0usize;
    for (k, c) in w.spec.iter_mut().enumerate() {
        let z = *c * sign;
        let mag = mags[k];
        if !mag.is_finite() {
            return Err(MinimumPhaseError::BadInput);
        }
        let reliable = mag >= floor;
        if k > 0 {
            if reliable && prev_reliable {
                let step = if k < half {
                    steps[k - 1]
                } else {
                    (z * prev.conj()).arg()
                };
                // A large step next to a deep bin is a rounding-noise zero of
                // the f64 kernel crossing near the contour (see NOISE_LEVEL);
                // either branch only moves that zero across the contour.
                if mag.max(mags[k - 1]) >= noise_level {
                    max_step = max_step.max(step.abs());
                }
                phase += step;
                trend = step;
            } else if reliable {
                let predicted = phase + trend;
                let measured = z.arg();
                phase = measured + 2.0 * PI * ((predicted - measured) / (2.0 * PI)).round();
            } else {
                phase += trend;
                floored += 1;
            }
        }
        if reliable {
            last_reliable = k;
        }
        prev = z;
        prev_reliable = reliable;
        *c = Complex64::new(mag.max(floor), phase);
    }
    super::work::par_chunks(&mut w.spec, |_, part| {
        for c in part {
            c.re = c.re.ln();
        }
    });
    // arg G(pi) = -pi * (zeros outside the circle); remove that pure delay.
    // G(pi) is real, so the exact end phase is a multiple of pi; the residue
    // is accumulated rounding (and trend error if Nyquist itself is floored).
    let lag = (-phase / PI).round();
    let residue = phase + lag * PI;

    let max_residue = if last_reliable < half {
        MAX_RESIDUE_FLOORED
    } else {
        MAX_RESIDUE
    };
    if max_step > MAX_PHASE_STEP || residue.abs() > max_residue || lag < 0.0 {
        return Err(unwrap_error(max_step, residue));
    }
    // Spread the residue linearly over the trailing floored run (or the last
    // bin) so the log spectrum ends exactly on the real axis.
    let from = last_reliable.min(half - 1);
    let start = w.spec[from].im;
    let end = -lag * PI;
    let span = (half - from) as f64;
    for (i, c) in w.spec[from + 1..=half].iter_mut().enumerate() {
        c.im = start + (end - start) * ((i + 1) as f64 / span);
    }
    let dw = PI / half as f64;
    for (k, c) in w.spec.iter_mut().enumerate() {
        c.im += lag * dw * k as f64;
    }
    w.inverse();
    Ok(LogCepstrum {
        sign,
        lag,
        max_step,
        floored,
    })
}

pub(super) fn scaled_cepstrum(
    h: &[f64],
    alpha: f64,
    w: &mut Work,
) -> Result<MinimumPhase, MinimumPhaseError> {
    let n = h.len();
    let l = w.fft_len;
    let half = l / 2;
    let LogCepstrum {
        sign,
        lag,
        max_step,
        floored,
    } = scaled_log_cepstrum(h, alpha, w)?;

    // Reflect: c[m] = g^[m] + g^[-m] rho^{-2m}; the delay removal scaled the
    // gain by rho^{-lag}, restore it in c[0].
    let (causal, anti) = w.time.split_at_mut(half);
    let anti_in = &*anti;
    super::work::par_chunks(&mut causal[1..], |start, part| {
        for (i, c) in part.iter_mut().enumerate() {
            let m = start + i + 1;
            *c += anti_in[half - m] * (-2.0 * alpha * m as f64).exp();
        }
    });
    anti[1..].fill(0.0);
    w.time[0] += lag * alpha;
    w.exponentiate();

    let mut kernel = vec![0.0; n];
    let time = &w.time;
    super::work::par_chunks(&mut kernel, |start, part| {
        for (i, x) in part.iter_mut().enumerate() {
            let k = start + i;
            *x = sign * time[k] * (alpha * k as f64).exp();
        }
    });
    let mut kept = 0.0;
    for x in &kernel {
        kept += x * x;
    }
    // Discarded samples past N (causal side only: the wrapped end of the
    // buffer holds negative times, which would blow up when unscaled),
    // squared in place, then summed in order.
    let end = half.max(n);
    super::work::par_chunks(&mut w.time[n..end], |start, part| {
        for (i, v) in part.iter_mut().enumerate() {
            let x = *v * (alpha * (n + start + i) as f64).exp();
            *v = x * x;
        }
    });
    let tail: f64 = w.time[n..end].iter().copied().sum();
    if kernel.iter().any(|x| !x.is_finite()) {
        return Err(MinimumPhaseError::BadInput);
    }
    Ok(MinimumPhase {
        kernel,
        method: Method::Cepstrum,
        fft_len: l,
        radius_taps: alpha * n as f64,
        max_phase_step: max_step,
        reflected_zeros: lag as usize,
        tail: (tail / kept.max(f64::MIN_POSITIVE)).sqrt(),
        floored_bins: floored,
        exact: true,
        check: None,
    })
}
