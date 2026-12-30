//! Elliptic and inverse Chebyshev low-passes in second-order sections, in
//! f64: the analog prototype's poles and zeros, the band edge prewarped,
//! the bilinear transform, conjugate pairs grouped into transposed
//! direct-form-II sections (a real first-order section for an odd order),
//! low Q first, each section at unit DC gain.
//!
//! The elliptic prototype follows Orfanidis, "Lecture notes on elliptic
//! filter design" (2006): the degree equation solved through the nome,
//! the Jacobi functions `cd` and `sn` and their inverses by descending
//! Landen transformations (each modulus carried with its complement, so a
//! modulus near 1 keeps its precision), the complete integrals by the
//! arithmetic-geometric mean. The inverse Chebyshev prototype is the
//! textbook one (as scipy's `cheb2ap`).
//!
//! Frequencies are in radians per sample at the stage's output rate; the
//! analog frequency of `w` is `tan(w / 2)`.

use rustfft::num_complex::Complex64 as C;
use std::f64::consts::{FRAC_PI_2, PI};

/// Which response.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Family {
    /// Equiripple in both bands: `ripple_db` peak to peak in the passband.
    Elliptic,
    /// Monotone passband, `ripple_db` of loss at its end; equiripple
    /// stopband.
    InverseChebyshev,
}

/// One second-order section, `a0 = 1`, run in transposed direct form II
/// ([`Section::step`]). A first-order section has `b[2] = a[1] = 0`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Section {
    pub b: [f64; 3],
    /// `a1`, `a2`.
    pub a: [f64; 2],
}

impl Section {
    /// One sample: `y = b0 x + s1`, `s1 = b1 x - a1 y + s2`,
    /// `s2 = b2 x - a2 y`, each a fused multiply-add in this order.
    #[inline(always)]
    pub fn step(&self, s: &mut [f64; 2], x: f64) -> f64 {
        let y = self.b[0].mul_add(x, s[0]);
        s[0] = self.b[1].mul_add(x, (-self.a[0]).mul_add(y, s[1]));
        s[1] = self.b[2].mul_add(x, -self.a[1] * y);
        y
    }

    /// The response at `z^-1 = e^{-jw}`.
    pub fn response(&self, zi: C) -> C {
        let num = (C::from(self.b[2]) * zi + self.b[1]) * zi + self.b[0];
        let den = (C::from(self.a[1]) * zi + self.a[0]) * zi + 1.0;
        num / den
    }

    /// The largest pole radius of the rounded coefficients.
    pub fn pole_radius(&self) -> f64 {
        let [a1, a2] = self.a;
        let disc = a1 * a1 - 4.0 * a2;
        if disc < 0.0 {
            a2.sqrt()
        } else {
            let r = disc.sqrt();
            ((-a1 + r) / 2.0).abs().max(((-a1 - r) / 2.0).abs())
        }
    }

    /// Whether the rounded denominator is strictly stable (the stability
    /// triangle: `|a2| < 1`, `|a1| < 1 + a2`).
    pub fn stable(&self) -> bool {
        let [a1, a2] = self.a;
        a2.abs() < 1.0 && a1.abs() < 1.0 + a2
    }
}

/// Why a filter cannot be designed.
#[derive(Clone, Debug, PartialEq)]
pub enum IirError {
    /// The order, ripple and depth put the stopband edge at `edge` (radians
    /// per sample), past the stage's input Nyquist (`pi / 2`).
    StopEdge { edge: f64 },
    /// A coefficient or a pole is not finite, or an iteration did not
    /// converge.
    NonFinite,
    /// A rounded section is not strictly stable: its pole radius.
    Unstable { radius: f64 },
}

/// A designed low-pass.
#[derive(Clone, Debug, PartialEq)]
pub struct Iir {
    pub sections: Vec<Section>,
    /// Where the stopband starts, radians per sample (the band edge the
    /// order, ripple and depth give).
    pub stop_edge: f64,
    /// The largest pole radius over the rounded sections.
    pub max_pole_radius: f64,
}

/// The analog prototype: zeros (finite ones), poles, at the given edges.
#[derive(Clone, Debug, PartialEq)]
pub struct Analog {
    pub zeros: Vec<C>,
    pub poles: Vec<C>,
    /// Analog stopband edge.
    pub stop: f64,
}

/// Design a `family` low-pass of `order` with its passband to `pass`
/// (radians per sample), `ripple_db` and `stop_db`, and its stopband
/// starting at most at `max_stop` (radians per sample).
pub fn design(
    family: Family,
    order: usize,
    pass: f64,
    ripple_db: f64,
    stop_db: f64,
    max_stop: f64,
) -> Result<Iir, IirError> {
    let wp = (pass / 2.0).tan();
    let analog = match family {
        Family::Elliptic => elliptic(order, wp, ripple_db, stop_db)?,
        Family::InverseChebyshev => inverse_chebyshev(order, wp, ripple_db, stop_db)?,
    };
    if !analog.stop.is_finite() {
        return Err(IirError::NonFinite);
    }
    let stop_edge = 2.0 * analog.stop.atan();
    if stop_edge > max_stop {
        return Err(IirError::StopEdge { edge: stop_edge });
    }
    let sections = bilinear_sections(&analog, order)?;
    let mut max_pole_radius = 0.0f64;
    for s in &sections {
        if !s.b.iter().chain(&s.a).all(|v| v.is_finite()) {
            return Err(IirError::NonFinite);
        }
        let r = s.pole_radius();
        if !s.stable() || r.is_nan() || r >= 1.0 {
            return Err(IirError::Unstable { radius: r });
        }
        max_pole_radius = max_pole_radius.max(r);
    }
    Ok(Iir {
        sections,
        stop_edge,
        max_pole_radius,
    })
}

/// `(10^(db/10) - 1)^(1/2)`, accurate for small `db`.
fn eps(db: f64) -> f64 {
    (db / 10.0 * std::f64::consts::LN_10).exp_m1().sqrt()
}

/// The arithmetic-geometric mean.
fn agm(mut a: f64, mut b: f64) -> f64 {
    for _ in 0..64 {
        if (a - b).abs() <= 1e-16 * a {
            break;
        }
        (a, b) = ((a + b) / 2.0, (a * b).sqrt());
    }
    a
}

/// `K'(k) / K(k)` for modulus `k` with complement `kp`.
fn period_ratio(k: f64, kp: f64) -> f64 {
    agm(1.0, kp) / agm(1.0, k)
}

/// The descending Landen moduli of `k` (complement `kp`), down to below
/// 1e-17. `None` when they do not converge.
fn landen(mut k: f64, mut kp: f64) -> Option<Vec<f64>> {
    let mut v = Vec::new();
    while k > 1e-17 {
        if v.len() >= 64 || !k.is_finite() || !kp.is_finite() {
            return None;
        }
        (k, kp) = ((k / (1.0 + kp)).powi(2), 2.0 * kp.sqrt() / (1.0 + kp));
        v.push(k);
    }
    Some(v)
}

/// `cd(u K, k)` (`u` normalized by the quarter period `K`).
fn cde(u: C, v: &[f64]) -> C {
    let mut w = (u * FRAC_PI_2).cos();
    for &vn in v.iter().rev() {
        w = (1.0 + vn) * w / (1.0 + vn * w * w);
    }
    w
}

/// `sn(u K, k)`.
fn sne(u: C, v: &[f64]) -> C {
    let mut w = (u * FRAC_PI_2).sin();
    for &vn in v.iter().rev() {
        w = (1.0 + vn) * w / (1.0 + vn * w * w);
    }
    w
}

/// Symmetric remainder: `x` reduced into `[-y/2, y/2]`.
fn srem(x: f64, y: f64) -> f64 {
    let z = x % y;
    if z.abs() > y / 2.0 {
        z - y * z.signum()
    } else {
        z
    }
}

/// The inverse of [`cde`]: `u` with `cd(u K, k) = w`, normalized.
fn acde(w: C, k: f64, kp: f64, v: &[f64]) -> C {
    let mut w = w;
    let mut prev = k;
    for &vn in v {
        w = w / (1.0 + (1.0 - w * w * prev * prev).sqrt()) * (2.0 / (1.0 + vn));
        prev = vn;
    }
    let u = w.acos() * (2.0 / PI);
    let r = period_ratio(k, kp);
    C::new(srem(u.re, 4.0), srem(u.im, 2.0 * r))
}

/// The inverse of [`sne`].
fn asne(w: C, k: f64, kp: f64, v: &[f64]) -> C {
    1.0 - acde(w, k, kp, v)
}

/// The elliptic prototype of `order` with its passband edge at `wp`:
/// peak-to-peak ripple `ap` dB, stopband `as_` dB down. The degree
/// equation gives the selectivity `k`, so the stopband starts at `wp / k`.
pub fn elliptic(order: usize, wp: f64, ap: f64, as_: f64) -> Result<Analog, IirError> {
    let n = order as f64;
    let (ep, es) = (eps(ap), eps(as_));
    let k1 = ep / es;
    let k1p = ((1.0 - k1) * (1.0 + k1)).sqrt();
    // The nome of the selectivity: q = q1^(1/N), q1 = exp(-pi K'(k1)/K(k1)).
    let q = (-PI * period_ratio(k1, k1p) / n).exp();
    let (mut t2, mut t3, mut t4) = (0.0f64, 1.0f64, 1.0f64);
    for m in 0..200 {
        let m = m as f64;
        let a = q.powf(m * (m + 1.0));
        let b = q.powf((m + 1.0) * (m + 1.0));
        t2 += a;
        t3 += 2.0 * b;
        t4 += if (m as u64).is_multiple_of(2) {
            -2.0 * b
        } else {
            2.0 * b
        };
        if a < 1e-18 && b < 1e-18 {
            break;
        }
    }
    let t2 = 2.0 * q.powf(0.25) * t2;
    let (k, kp) = ((t2 / t3).powi(2), (t4 / t3).powi(2));
    if !(k > 0.0 && k < 1.0 && kp > 0.0) {
        return Err(IirError::NonFinite);
    }
    let v = landen(k, kp).ok_or(IirError::NonFinite)?;
    let v1 = landen(k1, k1p).ok_or(IirError::NonFinite)?;
    let half = order / 2;
    let mut zeros = Vec::with_capacity(2 * half);
    let mut poles = Vec::with_capacity(order);
    // v0 = -j asne(j / ep, k1) / N: real.
    let v0 = (C::new(0.0, -1.0) * asne(C::new(0.0, 1.0 / ep), k1, k1p, &v1) / n).re;
    let j = C::new(0.0, 1.0);
    for i in 1..=half {
        let u = (2 * i - 1) as f64 / n;
        let zeta = cde(C::from(u), &v).re;
        let z = j * wp / (k * zeta);
        let p = j * cde(C::new(u, -v0), &v) * wp;
        zeros.extend([z, z.conj()]);
        poles.extend([p, p.conj()]);
    }
    if order % 2 == 1 {
        let p = j * sne(C::new(0.0, v0), &v) * wp;
        poles.push(C::from(p.re));
    }
    // Left half plane (the convention's sign).
    for p in &mut poles {
        p.re = -p.re.abs();
    }
    if !zeros
        .iter()
        .chain(&poles)
        .all(|c| c.re.is_finite() && c.im.is_finite())
    {
        return Err(IirError::NonFinite);
    }
    Ok(Analog {
        zeros,
        poles,
        stop: wp / k,
    })
}

/// The inverse Chebyshev prototype of `order` with `ap` dB of loss at
/// `wp`: the stopband, `as_` dB down, starts at
/// `wp cosh(acosh(es / ep) / N)`.
pub fn inverse_chebyshev(order: usize, wp: f64, ap: f64, as_: f64) -> Result<Analog, IirError> {
    let n = order as f64;
    let (ep, es) = (eps(ap), eps(as_));
    let ws = wp * ((es / ep).acosh() / n).cosh();
    let mu = es.asinh() / n;
    let mut zeros = Vec::new();
    let mut poles = Vec::with_capacity(order);
    for i in 0..order {
        // Chebyshev type I poles of the reciprocal, inverted.
        let theta = PI * (2 * i + 1) as f64 / (2.0 * n);
        // The middle pole of an odd order is real.
        let im = if 2 * i + 1 == order {
            0.0
        } else {
            mu.cosh() * theta.cos()
        };
        poles.push(ws / C::new(-mu.sinh() * theta.sin(), im));
    }
    for i in 1..=order / 2 {
        let w = ws / (PI * (2 * i - 1) as f64 / (2.0 * n)).cos();
        zeros.extend([C::new(0.0, w), C::new(0.0, -w)]);
    }
    if !zeros
        .iter()
        .chain(&poles)
        .all(|c| c.re.is_finite() && c.im.is_finite())
    {
        return Err(IirError::NonFinite);
    }
    Ok(Analog {
        zeros,
        poles,
        stop: ws,
    })
}

/// The bilinear image of the analog point `s`: `(1 + s) / (1 - s)`.
fn bilinear(s: C) -> C {
    (1.0 + s) / (1.0 - s)
}

/// The digital poles and zeros of `a` (zeros at infinity to `z = -1`).
pub fn digital(a: &Analog, order: usize) -> (Vec<C>, Vec<C>) {
    let mut zeros: Vec<C> = a.zeros.iter().map(|&z| bilinear(z)).collect();
    zeros.resize(order, C::from(-1.0));
    (zeros, a.poles.iter().map(|&p| bilinear(p)).collect())
}

/// Group the digital poles and zeros of `a` into sections: each pole of
/// the upper half plane (highest Q first) takes the nearest unused zero
/// of the upper half plane, a real pole the zero at -1; then ordered low
/// Q first, each at unit DC gain.
fn bilinear_sections(a: &Analog, order: usize) -> Result<Vec<Section>, IirError> {
    let (zeros, poles) = digital(a, order);
    let mut upper: Vec<C> = poles.iter().copied().filter(|p| p.im > 0.0).collect();
    let mut real: Vec<C> = poles.iter().copied().filter(|p| p.im == 0.0).collect();
    let mut zu: Vec<C> = zeros.iter().copied().filter(|z| z.im > 0.0).collect();
    let zr: Vec<C> = zeros.iter().copied().filter(|z| z.im == 0.0).collect();
    if 2 * upper.len() + real.len() != order || 2 * zu.len() + zr.len() != order {
        return Err(IirError::NonFinite);
    }
    upper.sort_by(|x, y| y.norm().total_cmp(&x.norm()));
    let mut out: Vec<(f64, Section)> = Vec::with_capacity(order.div_ceil(2));
    for p in upper {
        let i = (0..zu.len())
            .min_by(|&i, &j| (zu[i] - p).norm().total_cmp(&(zu[j] - p).norm()))
            .ok_or(IirError::NonFinite)?;
        let z = zu.swap_remove(i);
        let s = Section {
            b: [1.0, -2.0 * z.re, z.norm_sqr()],
            a: [-2.0 * p.re, p.norm_sqr()],
        };
        out.push((p.norm(), s));
    }
    // An odd order: one real pole and one zero at -1 (or a pair of real
    // zeros left over: never, both families' zeros are on the circle).
    real.sort_by(|x, y| y.norm().total_cmp(&x.norm()));
    let mut zr = zr.into_iter();
    for p in real {
        let z = zr.next().ok_or(IirError::NonFinite)?;
        out.push((
            p.norm(),
            Section {
                b: [1.0, -z.re, 0.0],
                a: [-p.re, 0.0],
            },
        ));
    }
    out.sort_by(|x, y| x.0.total_cmp(&y.0));
    Ok(out
        .into_iter()
        .map(|(_, mut s)| {
            let g = (1.0 + s.a[0] + s.a[1]) / (s.b[0] + s.b[1] + s.b[2]);
            for b in &mut s.b {
                *b *= g;
            }
            s
        })
        .collect())
}

/// The response of `sections` at `w` radians per sample.
pub fn response(sections: &[Section], w: f64) -> C {
    let zi = C::from_polar(1.0, -w);
    sections
        .iter()
        .fold(C::from(1.0), |h, s| h * s.response(zi))
}
