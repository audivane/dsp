//! The root path: zeros by Aberth-Ehrlich from Newton-polygon starts,
//! polished in double-double, the exact reflection of the outside zeros, and
//! the checks on the zeros of the result.

use std::f64::consts::PI;

use rustfft::num_complex::Complex64;

use super::check::{check_magnitude, unit_magnitudes};
use super::work::Work;
use super::{Contract, Method, MinimumPhase, MinimumPhaseError};

/// FFT length per tap of the root path's reflection and checks.
pub(super) const ROOT_FFT_LEN_PER_TAP: usize = 16;
/// Zero tolerance, as a relative coefficient perturbation in units of
/// `u N` (`u = 2^-53`); see [`zero_tolerance`].
pub const ZERO_TOLERANCE_ULPS: f64 = 64.0;
/// Largest accepted root-path residue past `N` taps (rms, relative).
const ROOT_MAX_TAIL: f64 = 1.0e-9;

/// Aberth sweeps before giving up.
const ROOT_MAX_SWEEPS: usize = 400;
/// `p(z) = sum c[k] z^(n-k)` at `z`, `n = c.len() - 1`: the Newton ratio
/// `p / p'`, the backward residual `|p| / sum |c_k| |z|^(n-k)` and the radial
/// condition number `sum |c_k| |z|^(n-k) / (|z| |p'|)`. Outside the unit
/// circle it works on the reversed polynomial in `1/z`, so nothing
/// overflows.
pub(super) struct Eval {
    ratio: Complex64,
    residual: f64,
    pub(super) cond: f64,
}

pub(super) fn eval_poly(c: &[f64], z: Complex64) -> Eval {
    let n = c.len() - 1;
    let r = z.norm();
    let zero = Complex64::new(0.0, 0.0);
    if r <= 1.0 {
        let mut p = Complex64::new(c[0], 0.0);
        let mut dp = zero;
        let mut s = c[0].abs();
        for &ck in &c[1..] {
            dp = dp * z + p;
            p = p * z + ck;
            s = s * r + ck.abs();
        }
        let dn = dp.norm();
        Eval {
            ratio: if dn > 0.0 { p / dp } else { zero },
            residual: if s > 0.0 { p.norm() / s } else { 0.0 },
            cond: if dn > 0.0 && r > 0.0 {
                s / (dn * r)
            } else {
                f64::INFINITY
            },
        }
    } else {
        // p(z) = z^n q(w), q(w) = sum c[k] w^k, w = 1/z:
        // p / p' = q / (w (n q - w q')).
        let w = z.inv();
        let rw = 1.0 / r;
        let mut q = Complex64::new(c[n], 0.0);
        let mut dq = zero;
        let mut s = c[n].abs();
        for &ck in c[..n].iter().rev() {
            dq = dq * w + q;
            q = q * w + ck;
            s = s * rw + ck.abs();
        }
        let d = q * n as f64 - w * dq;
        let dn = d.norm();
        Eval {
            ratio: if dn > 0.0 { q / (w * d) } else { zero },
            residual: if s > 0.0 { q.norm() / s } else { 0.0 },
            cond: if dn > 0.0 { s / dn } else { f64::INFINITY },
        }
    }
}

/// Starting points from the Newton polygon of the coefficients (Bini):
/// for each edge of the upper convex hull of `(m, ln|a_m|)` (`a_m` the
/// coefficient of `z^m`), as many points as its width, on the circle of the
/// edge's radius.
fn initial_guesses(c: &[f64]) -> Vec<Complex64> {
    let n = c.len() - 1;
    let pts: Vec<(f64, f64)> = (0..=n)
        .filter_map(|m| {
            let a = c[n - m].abs();
            (a > 0.0).then(|| (m as f64, a.ln()))
        })
        .collect();
    let mut hull: Vec<(f64, f64)> = Vec::new();
    for p in pts {
        while hull.len() >= 2 {
            let (o, a) = (hull[hull.len() - 2], hull[hull.len() - 1]);
            let cross = (a.0 - o.0) * (p.1 - o.1) - (a.1 - o.1) * (p.0 - o.0);
            if cross >= 0.0 {
                hull.pop();
            } else {
                break;
            }
        }
        hull.push(p);
    }
    let mut z = Vec::with_capacity(n);
    for (i, pair) in hull.windows(2).enumerate() {
        let k = (pair[1].0 - pair[0].0).round() as usize;
        let radius = ((pair[0].1 - pair[1].1) / k as f64).exp();
        for j in 0..k {
            let theta = 2.0 * PI * j as f64 / k as f64 + 2.0 * PI * i as f64 / n as f64 + 0.7;
            z.push(Complex64::from_polar(radius, theta));
        }
    }
    z
}
/// `sum_{j != i} 1 / (zi - z[j])`.
fn aberth_sum(z: &[Complex64], i: usize, zi: Complex64) -> Complex64 {
    let mut s = Complex64::new(0.0, 0.0);
    for (j, &zj) in z.iter().enumerate() {
        if j != i {
            let d = zi - zj;
            s += d.conj() / d.norm_sqr();
        }
    }
    s
}
/// Below this degree the root sweeps run on the calling thread.
const ROOT_PARALLEL_MIN: usize = 192;

/// `f(i, &mut out[i], &mut flag[i])` for every `i`, split over a few
/// threads for large `out`.
fn par_rows<F>(out: &mut [Complex64], flag: &mut [bool], f: F)
where
    F: Fn(usize, &mut Complex64, &mut bool) + Sync,
{
    let n = out.len();
    let threads = if n < ROOT_PARALLEL_MIN {
        1
    } else {
        std::thread::available_parallelism()
            .map_or(1, |t| t.get())
            .clamp(1, 8)
    };
    if threads == 1 {
        for (i, (o, d)) in out.iter_mut().zip(flag.iter_mut()).enumerate() {
            f(i, o, d);
        }
        return;
    }
    let per = n.div_ceil(threads);
    std::thread::scope(|scope| {
        for (chunk, (os, ds)) in out.chunks_mut(per).zip(flag.chunks_mut(per)).enumerate() {
            let f = &f;
            scope.spawn(move || {
                for (k, (o, d)) in os.iter_mut().zip(ds.iter_mut()).enumerate() {
                    f(chunk * per + k, o, d);
                }
            });
        }
    });
}

/// All roots of `p(z) = sum c[k] z^(n-k)` (`c[0]` and `c[n]` non-zero) by
/// the Aberth-Ehrlich iteration, or `None` if it does not converge.
pub(super) fn polynomial_roots(c: &[f64]) -> Option<Vec<Complex64>> {
    let n = c.len() - 1;
    if n == 0 {
        return Some(Vec::new());
    }
    if n == 1 {
        return Some(vec![Complex64::new(-c[1] / c[0], 0.0)]);
    }
    let eps = f64::EPSILON / 2.0;
    // Converged when the residual reaches the rounding level of the
    // evaluation, or the correction stops moving the root. The accepted
    // residual is a backward error: the roots are exact for a polynomial
    // whose coefficients differ by at most that much, relatively.
    let stop = 4.0 * eps * ((n + 1) as f64).sqrt();
    // Gross failures only: a multiple or clustered root stalls at a larger
    // residual, and the reflection is checked downstream anyway.
    let accept = 1024.0 * eps * (n + 1) as f64;
    let mut z = initial_guesses(c);
    if z.len() != n {
        return None;
    }
    // Total-step (Jacobi) sweeps: every correction from the same iterate, so
    // the roots can be updated in parallel.
    let mut done = vec![false; n];
    let mut next = z.clone();
    for _ in 0..ROOT_MAX_SWEEPS {
        par_rows(&mut next, &mut done, |i, zi_next, done_i| {
            if *done_i {
                return;
            }
            let zi = z[i];
            let e = eval_poly(c, zi);
            let s = aberth_sum(&z, i, zi);
            let corr = e.ratio / (Complex64::new(1.0, 0.0) - e.ratio * s);
            if corr.re.is_finite() && corr.im.is_finite() {
                *zi_next = zi - corr;
            }
            if e.residual <= stop || corr.norm() <= 4.0 * eps * zi.norm() {
                *done_i = true;
            }
        });
        z.copy_from_slice(&next);
        if done.iter().all(|&d| d) {
            break;
        }
    }
    let ok = z.iter().all(|&zi| zi.re.is_finite() && zi.im.is_finite())
        && z.iter().all(|&zi| eval_poly(c, zi).residual <= accept);

    ok.then_some(z)
}

/// Double-double value `hi + lo`.
#[derive(Clone, Copy)]
struct Dd {
    hi: f64,
    lo: f64,
}

impl Dd {
    fn from(x: f64) -> Self {
        Self { hi: x, lo: 0.0 }
    }

    fn quick(hi: f64, lo: f64) -> Self {
        let s = hi + lo;
        Self {
            hi: s,
            lo: lo - (s - hi),
        }
    }

    fn add(self, b: Self) -> Self {
        let s = self.hi + b.hi;
        let bb = s - self.hi;
        let e = (self.hi - (s - bb)) + (b.hi - bb);
        Self::quick(s, e + self.lo + b.lo)
    }

    fn mul_f(self, b: f64) -> Self {
        let p = self.hi * b;
        let e = self.hi.mul_add(b, -p);
        Self::quick(p, e + self.lo * b)
    }

    fn neg(self) -> Self {
        Self {
            hi: -self.hi,
            lo: -self.lo,
        }
    }

    fn value(self) -> f64 {
        self.hi + self.lo
    }
}

/// `sum c[k] x^(m-k)` (`m = c.len() - 1`, Horner from `c[0]` when
/// `forward`, else `sum c[k] x^k`) at complex `x`, the value in
/// double-double and the derivative in f64.
fn horner_dd(c: &[f64], x: Complex64, forward: bool) -> (Complex64, Complex64) {
    let (mut re, mut im) = (Dd::from(0.0), Dd::from(0.0));
    let mut d = Complex64::new(0.0, 0.0);
    let mut step = |ck: f64| {
        d = d * x + Complex64::new(re.value(), im.value());
        // (re + j im) (x.re + j x.im) + ck
        let nre = re.mul_f(x.re).add(im.mul_f(x.im).neg()).add(Dd::from(ck));
        let nim = re.mul_f(x.im).add(im.mul_f(x.re));
        re = nre;
        im = nim;
    };
    if forward {
        c.iter().for_each(|&ck| step(ck));
    } else {
        c.iter().rev().for_each(|&ck| step(ck));
    }
    (Complex64::new(re.value(), im.value()), d)
}

/// Newton-Aberth sweeps with the polynomial evaluated in double-double, so
/// each root ends within a few ulps of an exact root of the f64 polynomial
/// even where it is ill-conditioned (a reciprocal pair close to the circle).
/// Roots outside the unit circle are refined in `w = 1/z`.
pub(super) fn polish_roots(c: &[f64], z: &mut [Complex64]) {
    let one = Complex64::new(1.0, 0.0);
    let mut next = z.to_vec();
    let mut unused = vec![false; z.len()];
    for _ in 0..4 {
        let cur: &[Complex64] = z;
        par_rows(&mut next, &mut unused, |i, out, _| {
            let zi = cur[i];
            if zi.norm() <= 1.0 {
                let (p, dp) = horner_dd(c, zi, true);
                if dp.norm() == 0.0 {
                    return;
                }
                let ratio = p / dp;
                let corr = ratio / (one - ratio * aberth_sum(cur, i, zi));
                if corr.re.is_finite() && corr.im.is_finite() {
                    *out = zi - corr;
                }
            } else {
                let wi = zi.inv();
                let (q, dq) = horner_dd(c, wi, false);
                if dq.norm() == 0.0 {
                    return;
                }
                let ratio = q / dq;
                let mut s = Complex64::new(0.0, 0.0);
                for (j, &zj) in cur.iter().enumerate() {
                    if j != i {
                        s += (wi - zj.inv()).inv();
                    }
                }
                let w = wi - ratio / (one - ratio * s);
                if w.re.is_finite() && w.im.is_finite() && w.norm() > 0.0 {
                    *out = w.inv();
                }
            }
        });
        z.copy_from_slice(&next);
    }
}

/// Zeros of `sum b[k] z^-k` (the root path's finder, polished in
/// double-double), for tests and experiments. Exact zeros at the origin
/// (trailing zero taps) are left out; `None` if the iteration does not
/// converge or `b[0]` is zero.
pub fn zeros(b: &[f64]) -> Option<Vec<Complex64>> {
    let (lead, trail) = trim_zeros(b);
    if lead > 0 {
        return None;
    }
    let core = &b[..b.len() - trail];
    let mut z = polynomial_roots(core)?;
    polish_roots(core, &mut z);
    Some(z)
}

/// Relative coefficient perturbation of an `n`-tap kernel within which its
/// zeros are only defined: `ZERO_TOLERANCE_ULPS * u * n`.
pub fn zero_tolerance(n: usize) -> f64 {
    ZERO_TOLERANCE_ULPS * f64::EPSILON / 2.0 * n as f64
}

/// The smallest relative coefficient perturbation of `b` that has a zero at
/// every point of the radial segment from `z` to the unit circle (sampled at
/// five points): the pseudozero level `|B(zeta)| / sum |b_k| |zeta|^-k` there
/// (Mosier; Trefethen and Toh). 0 for a zero on or inside the circle.
fn outside_level(b: &[f64], z: Complex64) -> f64 {
    let r = z.norm();
    if r <= 1.0 {
        return 0.0;
    }
    (1..=4)
        .map(|t| eval_poly(b, z * r.powf(-(t as f64) / 4.0)).residual)
        .fold(0.0, f64::max)
}

/// Exact leading and trailing zeros of `h` (a pure delay, and zeros at the
/// origin).
pub(super) fn trim_zeros(h: &[f64]) -> (usize, usize) {
    let lead = h.iter().position(|&x| x != 0.0).unwrap_or(h.len());
    let trail = h.iter().rev().position(|&x| x != 0.0).unwrap_or(0);
    (lead, trail)
}

pub(super) fn by_roots(h: &[f64], contract: &Contract) -> Result<MinimumPhase, MinimumPhaseError> {
    let n = h.len();
    let (lead, trail) = trim_zeros(h);
    let core = &h[lead..n - trail];
    let m = core.len();
    let l = (n * ROOT_FFT_LEN_PER_TAP).next_power_of_two().max(512);
    let mut work = Work::new(l);
    let lin_mag = unit_magnitudes(h, &mut work);

    // Zeros of `core`, and the ones to reflect.
    let mut kernel = vec![0.0; n];
    let mut reflected = 0;
    let mut tail = 0.0;
    if m >= 2 {
        let mut roots = polynomial_roots(core).ok_or(MinimumPhaseError::Roots { taps: n })?;
        polish_roots(core, &mut roots);
        // Reflect every zero further outside than its polished position is
        // uncertain: a few ulps, plus the double-double residual times the
        // condition number.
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
        reflected = outside.len();

        // B = H * prod (conj z - e^-jw) / (1 - z e^-jw) on the grid.
        work.time.fill(0.0);
        work.time[..m].copy_from_slice(core);
        work.forward();
        let half = l / 2;
        for (k, c) in work.spec.iter_mut().enumerate() {
            let e = Complex64::from_polar(1.0, -PI * k as f64 / half as f64);
            let mut num = Complex64::new(1.0, 0.0);
            let mut den = Complex64::new(1.0, 0.0);
            for &z in &outside {
                num *= z.conj() - e;
                den *= Complex64::new(1.0, 0.0) - z * e;
                // Keep the running products in range.
                let scale = den.norm();
                if !(1.0e-100..=1.0e100).contains(&scale) {
                    num /= scale;
                    den /= scale;
                }
            }
            *c *= num / den;
        }
        work.inverse();
        let sign = if work.time[..m].iter().sum::<f64>() * core.iter().sum::<f64>() < 0.0 {
            -1.0
        } else {
            1.0
        };
        for (dst, &v) in kernel.iter_mut().zip(&work.time[..m]) {
            *dst = sign * v;
        }
        let kept: f64 = kernel[..m].iter().map(|x| x * x).sum();
        let past: f64 = work.time[m..].iter().map(|x| x * x).sum();
        tail = (past / kept.max(f64::MIN_POSITIVE)).sqrt();
        if tail.is_nan() || tail > ROOT_MAX_TAIL {
            return Err(MinimumPhaseError::Residue { taps: n, tail });
        }
    } else {
        kernel[..m].copy_from_slice(core);
    }
    // A pure delay is a zero at infinity: reflected to the origin, it becomes
    // trailing zeros (already there: `kernel` is zero past `m`).
    reflected += lead;

    // Zeros of the result.
    let (b_lead, b_trail) = trim_zeros(&kernel);
    if b_lead > 0 {
        return Err(MinimumPhaseError::ZeroOutside {
            taps: n,
            radius: f64::INFINITY,
            tolerance: 0.0,
        });
    }
    let b = &kernel[..n - b_trail];
    let allowed = zero_tolerance(n);
    let (mut max_radius, mut max_excess) = (0.0_f64, 0.0_f64);
    if b.len() >= 2 {
        let zeros = polynomial_roots(b).ok_or(MinimumPhaseError::Roots { taps: n })?;
        for z in zeros {
            let radius = z.norm();
            max_radius = max_radius.max(radius);
            let excess = outside_level(b, z) / allowed;
            max_excess = max_excess.max(excess);
            if excess.is_nan() || excess > 1.0 {
                return Err(MinimumPhaseError::ZeroOutside {
                    taps: n,
                    radius,
                    tolerance: allowed,
                });
            }
        }
    }

    let mut check = check_magnitude(&lin_mag, &kernel, contract, &mut work)?;
    check.max_zero_radius = Some(max_radius);
    check.max_zero_excess = Some(max_excess);
    Ok(MinimumPhase {
        kernel,
        method: Method::Roots,
        fft_len: l,
        radius_taps: 0.0,
        max_phase_step: 0.0,
        reflected_zeros: reflected,
        tail,
        floored_bins: 0,
        exact: true,
        check: Some(check),
    })
}
