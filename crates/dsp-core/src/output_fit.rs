//! Fitting for the harmonics output stage ([`crate::output_stage`]): a
//! rational model of a complex frequency response by vector fitting, and
//! the small dense linear algebra it needs (least squares by Householder
//! QR, eigenvalues by the shifted QR algorithm). Off the audio thread; f64
//! throughout.
//!
//! # Vector fitting
//!
//! The response `T(s)` (sampled at `s_k = j ω_k`, with `ω` scaled to
//! `2π · 1 kHz`) is fitted as `d + Σ_n r_n / (s − a_n)` (Gustavsen and
//! Semlyen 1999, with the relaxed pole identification of Gustavsen 2006).
//! From starting poles spread over the band, each iteration solves the
//! linear least squares
//!
//! ```text
//! Σ c_n φ_n(s_k) + d − T_k (Σ c̃_n φ_n(s_k) + d̃) ≈ 0,   Re Σ_k σ(s_k) = K,
//! ```
//!
//! and moves the poles to the zeros of `σ = d̃ + Σ c̃ φ`, the eigenvalues of
//! `A − b c̃ᵀ / d̃` (a pole pair in real form: `A = [[α, β], [−β, α]]`,
//! `b = [2, 0]`). Poles that land in the right half plane are reflected
//! into the left one, and each pole decays at least at
//! [`MIN_DECAY_HZ`]. With the poles settled, the residues come from one
//! more least squares on the response itself. A real pole is one basis
//! function `1/(s − a)`; a pair `a, a*` two, `1/(s − a) + 1/(s − a*)` and
//! `j/(s − a) − j/(s − a*)`, so every unknown is real.

use crate::Complex64;

/// Slowest decay a fitted pole may have, Hz (its time constant at most
/// `1 / (2π · 0.5 Hz)`, about 0.32 s), so the realised filter's impulse
/// response settles and its L1 norm is quick to certify.
pub(crate) const MIN_DECAY_HZ: f64 = 0.5;
/// Frequency scale of the fit's `s`, rad/s.
pub(crate) const OMEGA_REF: f64 = std::f64::consts::TAU * 1_000.0;

/// Least-squares solution of `m x ≈ b` (`m` row-major, `rows × cols`,
/// `rows >= cols`), by Householder QR on unit-norm columns. Columns that
/// carry no new direction (rank deficient) get 0. `m` and `b` are used as
/// scratch.
pub(crate) fn lstsq(m: &mut [f64], rows: usize, cols: usize, b: &mut [f64]) -> Vec<f64> {
    debug_assert_eq!(m.len(), rows * cols);
    debug_assert_eq!(b.len(), rows);
    let mut scale = vec![1.0; cols];
    for (j, sc) in scale.iter_mut().enumerate() {
        let norm = (0..rows)
            .map(|i| m[i * cols + j].powi(2))
            .sum::<f64>()
            .sqrt();
        if norm > 0.0 && norm.is_finite() {
            *sc = norm;
            for i in 0..rows {
                m[i * cols + j] /= norm;
            }
        }
    }
    let mut diag = vec![0.0; cols];
    for j in 0..cols.min(rows) {
        let norm = (j..rows)
            .map(|i| m[i * cols + j].powi(2))
            .sum::<f64>()
            .sqrt();
        if norm == 0.0 {
            diag[j] = 0.0;
            continue;
        }
        let alpha = if m[j * cols + j] > 0.0 { -norm } else { norm };
        // v = x − α e1, stored in place of the column.
        m[j * cols + j] -= alpha;
        let vnorm2: f64 = (j..rows).map(|i| m[i * cols + j].powi(2)).sum();
        diag[j] = alpha;
        if vnorm2 == 0.0 {
            continue;
        }
        for k in j + 1..cols {
            let dot: f64 = (j..rows).map(|i| m[i * cols + j] * m[i * cols + k]).sum();
            let f = 2.0 * dot / vnorm2;
            for i in j..rows {
                m[i * cols + k] -= f * m[i * cols + j];
            }
        }
        let dot: f64 = (j..rows).map(|i| m[i * cols + j] * b[i]).sum();
        let f = 2.0 * dot / vnorm2;
        for i in j..rows {
            b[i] -= f * m[i * cols + j];
        }
    }
    // Back substitution on R (diagonal in `diag`, above it in `m`).
    let tol = diag.iter().fold(0.0f64, |a, d| a.max(d.abs())) * 1e-13;
    let mut x = vec![0.0; cols];
    for j in (0..cols.min(rows)).rev() {
        if diag[j].abs() <= tol {
            continue;
        }
        let s: f64 = (j + 1..cols).map(|k| m[j * cols + k] * x[k]).sum();
        x[j] = (b[j] - s) / diag[j];
    }
    for (xj, sc) in x.iter_mut().zip(&scale) {
        *xj /= sc;
    }
    x
}

/// Eigenvalues of the real `n × n` matrix `a` (row-major): balanced,
/// reduced to Hessenberg form by elimination, then the Francis double-shift
/// QR algorithm (EISPACK `hqr`). `None` if it does not converge.
pub(crate) fn eigenvalues(a: &[f64], n: usize) -> Option<Vec<Complex64>> {
    if n == 0 {
        return Some(Vec::new());
    }
    // 1-based copy, as the classic algorithm is written.
    let w = n + 1;
    let mut m = vec![0.0; w * w];
    for i in 0..n {
        for j in 0..n {
            m[(i + 1) * w + (j + 1)] = a[i * n + j];
        }
    }
    let idx = |i: usize, j: usize| i * w + j;
    balance(&mut m, n, w);
    // Hessenberg reduction by stabilised elimination.
    for mm in 2..n {
        let mut x = 0.0f64;
        let mut i = mm;
        for j in mm..=n {
            if m[idx(j, mm - 1)].abs() > x.abs() {
                x = m[idx(j, mm - 1)];
                i = j;
            }
        }
        if i != mm {
            for j in (mm - 1)..=n {
                m.swap(idx(i, j), idx(mm, j));
            }
            for j in 1..=n {
                m.swap(idx(j, i), idx(j, mm));
            }
        }
        if x != 0.0 {
            for i in (mm + 1)..=n {
                let mut y = m[idx(i, mm - 1)];
                if y != 0.0 {
                    y /= x;
                    m[idx(i, mm - 1)] = y;
                    for j in mm..=n {
                        m[idx(i, j)] -= y * m[idx(mm, j)];
                    }
                    for j in 1..=n {
                        m[idx(j, mm)] += y * m[idx(j, i)];
                    }
                }
            }
        }
    }
    for i in 1..=n {
        for j in 1..i.saturating_sub(1) {
            m[idx(i, j)] = 0.0;
        }
    }
    hqr(&mut m, n, w)
}

/// Balance `m` (1-based, `n × n`, row stride `w`) by powers of 2.
fn balance(m: &mut [f64], n: usize, w: usize) {
    const RADIX: f64 = 2.0;
    let sqrdx = RADIX * RADIX;
    loop {
        let mut done = true;
        for i in 1..=n {
            let (mut r, mut c) = (0.0, 0.0);
            for j in 1..=n {
                if j != i {
                    c += m[j * w + i].abs();
                    r += m[i * w + j].abs();
                }
            }
            if c != 0.0 && r != 0.0 {
                let mut g = r / RADIX;
                let mut f = 1.0;
                let s = c + r;
                while c < g {
                    f *= RADIX;
                    c *= sqrdx;
                }
                g = r * RADIX;
                while c > g {
                    f /= RADIX;
                    c /= sqrdx;
                }
                if (c + r) / f < 0.95 * s {
                    done = false;
                    let g = 1.0 / f;
                    for j in 1..=n {
                        m[i * w + j] *= g;
                    }
                    for j in 1..=n {
                        m[j * w + i] *= f;
                    }
                }
            }
        }
        if done {
            break;
        }
    }
}

/// Eigenvalues of the upper Hessenberg `m` (1-based, row stride `w`).
#[allow(clippy::many_single_char_names)]
fn hqr(a: &mut [f64], n: usize, w: usize) -> Option<Vec<Complex64>> {
    let at = |i: i64, j: i64| (i as usize) * w + j as usize;
    let n = n as i64;
    let mut wr = vec![0.0; n as usize + 1];
    let mut wi = vec![0.0; n as usize + 1];
    let mut anorm = 0.0;
    for i in 1..=n {
        for j in (i - 1).max(1)..=n {
            anorm += a[at(i, j)].abs();
        }
    }
    let mut nn = n;
    let mut t = 0.0;
    let (mut p, mut q, mut r) = (0.0f64, 0.0f64, 0.0f64);
    let (mut x, mut y, mut z);
    while nn >= 1 {
        let mut its = 0;
        loop {
            let mut l = nn;
            while l >= 2 {
                let mut s = a[at(l - 1, l - 1)].abs() + a[at(l, l)].abs();
                if s == 0.0 {
                    s = anorm;
                }
                if a[at(l, l - 1)].abs() + s == s {
                    a[at(l, l - 1)] = 0.0;
                    break;
                }
                l -= 1;
            }
            x = a[at(nn, nn)];
            if l == nn {
                wr[nn as usize] = x + t;
                wi[nn as usize] = 0.0;
                nn -= 1;
            } else {
                y = a[at(nn - 1, nn - 1)];
                let mut ww = a[at(nn, nn - 1)] * a[at(nn - 1, nn)];
                if l == nn - 1 {
                    p = 0.5 * (y - x);
                    q = p * p + ww;
                    z = q.abs().sqrt();
                    x += t;
                    if q >= 0.0 {
                        z = p + z.copysign(p);
                        wr[(nn - 1) as usize] = x + z;
                        wr[nn as usize] = x + z;
                        if z != 0.0 {
                            wr[nn as usize] = x - ww / z;
                        }
                        wi[(nn - 1) as usize] = 0.0;
                        wi[nn as usize] = 0.0;
                    } else {
                        wr[(nn - 1) as usize] = x + p;
                        wr[nn as usize] = x + p;
                        wi[(nn - 1) as usize] = -z;
                        wi[nn as usize] = z;
                    }
                    nn -= 2;
                } else {
                    if its == 60 {
                        return None;
                    }
                    if its == 10 || its == 20 || its == 40 {
                        t += x;
                        for i in 1..=nn {
                            a[at(i, i)] -= x;
                        }
                        let s = a[at(nn, nn - 1)].abs() + a[at(nn - 1, nn - 2)].abs();
                        x = 0.75 * s;
                        y = x;
                        ww = -0.4375 * s * s;
                    }
                    its += 1;
                    let mut m = nn - 2;
                    while m >= l {
                        z = a[at(m, m)];
                        r = x - z;
                        let s = y - z;
                        p = (r * s - ww) / a[at(m + 1, m)] + a[at(m, m + 1)];
                        q = a[at(m + 1, m + 1)] - z - r - s;
                        r = a[at(m + 2, m + 1)];
                        let s = p.abs() + q.abs() + r.abs();
                        p /= s;
                        q /= s;
                        r /= s;
                        if m == l {
                            break;
                        }
                        let u = a[at(m, m - 1)].abs() * (q.abs() + r.abs());
                        let v = p.abs()
                            * (a[at(m - 1, m - 1)].abs() + z.abs() + a[at(m + 1, m + 1)].abs());
                        if u + v == v {
                            break;
                        }
                        m -= 1;
                    }
                    for i in (m + 2)..=nn {
                        a[at(i, i - 2)] = 0.0;
                        if i != m + 2 {
                            a[at(i, i - 3)] = 0.0;
                        }
                    }
                    let mut k = m;
                    while k < nn {
                        if k != m {
                            p = a[at(k, k - 1)];
                            q = a[at(k + 1, k - 1)];
                            r = 0.0;
                            if k != nn - 1 {
                                r = a[at(k + 2, k - 1)];
                            }
                            x = p.abs() + q.abs() + r.abs();
                            if x != 0.0 {
                                p /= x;
                                q /= x;
                                r /= x;
                            }
                        }
                        let s = (p * p + q * q + r * r).sqrt().copysign(p);
                        if s != 0.0 {
                            if k == m {
                                if l != m {
                                    a[at(k, k - 1)] = -a[at(k, k - 1)];
                                }
                            } else {
                                a[at(k, k - 1)] = -s * x;
                            }
                            p += s;
                            x = p / s;
                            y = q / s;
                            z = r / s;
                            q /= p;
                            r /= p;
                            for j in k..=nn {
                                p = a[at(k, j)] + q * a[at(k + 1, j)];
                                if k != nn - 1 {
                                    p += r * a[at(k + 2, j)];
                                    a[at(k + 2, j)] -= p * z;
                                }
                                a[at(k + 1, j)] -= p * y;
                                a[at(k, j)] -= p * x;
                            }
                            let mmin = if nn < k + 3 { nn } else { k + 3 };
                            for i in l..=mmin {
                                p = x * a[at(i, k)] + y * a[at(i, k + 1)];
                                if k != nn - 1 {
                                    p += z * a[at(i, k + 2)];
                                    a[at(i, k + 2)] -= p * r;
                                }
                                a[at(i, k + 1)] -= p * q;
                                a[at(i, k)] -= p;
                            }
                        }
                        k += 1;
                    }
                }
            }
            if l >= nn - 1 {
                break;
            }
        }
    }
    let out: Vec<Complex64> = (1..=n as usize)
        .map(|i| Complex64::new(wr[i], wi[i]))
        .collect();
    out.iter()
        .all(|c| c.re.is_finite() && c.im.is_finite())
        .then_some(out)
}

/// A set of poles: real ones and pairs (each pair by its member with
/// positive imaginary part), in the fit's scaled `s`.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Poles {
    pub real: Vec<f64>,
    pub pairs: Vec<Complex64>,
}

impl Poles {
    /// Number of poles (a pair counts 2).
    pub fn count(&self) -> usize {
        self.real.len() + 2 * self.pairs.len()
    }

    /// The basis functions at `s`, in unknown order: one per real pole,
    /// then two per pair.
    fn basis(&self, s: Complex64, out: &mut Vec<Complex64>) {
        out.clear();
        for &a in &self.real {
            out.push(1.0 / (s - a));
        }
        let j = Complex64::new(0.0, 1.0);
        for &a in &self.pairs {
            let (u, v) = (1.0 / (s - a), 1.0 / (s - a.conj()));
            out.push(u + v);
            out.push(j * u - j * v);
        }
    }

    /// The starting poles for `n` poles over `[lo, hi]` (scaled rad/s):
    /// pairs `−β/100 ± jβ` log spaced, plus one real pole for odd `n`.
    fn start(n: usize, lo: f64, hi: f64) -> Self {
        let m = n / 2;
        let pairs = (0..m)
            .map(|i| {
                let t = if m > 1 {
                    i as f64 / (m - 1) as f64
                } else {
                    0.5
                };
                let b = lo * (hi / lo).powf(t);
                Complex64::new(-b / 100.0, b)
            })
            .collect();
        let real = if n % 2 == 1 {
            vec![-(lo * hi).sqrt()]
        } else {
            Vec::new()
        };
        Self { real, pairs }
    }

    /// The poles from the eigenvalues of the relocation, stabilised.
    fn from_eigen(ev: &[Complex64], min_decay: f64) -> Self {
        let mut p = Self::default();
        for e in ev {
            let re = (-e.re.abs()).min(-min_decay);
            if e.im.abs() <= 1e-12 * e.norm().max(1e-300) {
                p.real.push(re);
            } else if e.im > 0.0 {
                p.pairs.push(Complex64::new(re, e.im));
            }
        }
        p
    }

    /// The real state-space form `(A, b)` (row-major `A`).
    fn state_space(&self) -> (Vec<f64>, Vec<f64>) {
        let n = self.count();
        let mut a = vec![0.0; n * n];
        let mut b = vec![0.0; n];
        let mut i = 0;
        for &p in &self.real {
            a[i * n + i] = p;
            b[i] = 1.0;
            i += 1;
        }
        for &p in &self.pairs {
            a[i * n + i] = p.re;
            a[i * n + i + 1] = p.im;
            a[(i + 1) * n + i] = -p.im;
            a[(i + 1) * n + i + 1] = p.re;
            b[i] = 2.0;
            i += 2;
        }
        (a, b)
    }
}

/// A fitted rational model: `d + Σ` the poles' terms with real coefficients
/// `coef` in [`Poles::basis`] order.
#[derive(Clone, Debug)]
pub(crate) struct Rational {
    pub poles: Poles,
    pub coef: Vec<f64>,
    pub d: f64,
}

impl Rational {
    pub fn eval(&self, s: Complex64) -> Complex64 {
        let mut basis = Vec::with_capacity(self.coef.len());
        self.poles.basis(s, &mut basis);
        basis
            .iter()
            .zip(&self.coef)
            .fold(Complex64::new(self.d, 0.0), |acc, (b, c)| acc + b * c)
    }
}

/// Rows of the complex equations `Σ_j m[k][j] x_j ≈ rhs[k]`, weighted by
/// `w[k]`, as real least squares (real part rows, then imaginary part rows).
fn solve_complex(
    m: &[Complex64],
    cols: usize,
    rhs: &[Complex64],
    w: &[f64],
    extra: Option<(&[f64], f64)>,
) -> Vec<f64> {
    let k = rhs.len();
    let rows = 2 * k + usize::from(extra.is_some());
    let mut a = vec![0.0; rows * cols];
    let mut b = vec![0.0; rows];
    for i in 0..k {
        for j in 0..cols {
            let v = m[i * cols + j] * w[i];
            a[i * cols + j] = v.re;
            a[(k + i) * cols + j] = v.im;
        }
        b[i] = rhs[i].re * w[i];
        b[k + i] = rhs[i].im * w[i];
    }
    if let Some((row, value)) = extra {
        a[2 * k * cols..].copy_from_slice(row);
        b[2 * k] = value;
    }
    lstsq(&mut a, rows, cols, &mut b)
}

/// Vector fit of `t[k]` at `s[k]` (scaled), weights `w[k]`, with `n` poles
/// started over `[lo, hi]` (scaled rad/s): the poles after `iters`
/// relocations and the residues for them. `None` if a relocation fails.
pub(crate) fn vector_fit(
    s: &[Complex64],
    t: &[Complex64],
    w: &[f64],
    n: usize,
    (lo, hi): (f64, f64),
    iters: usize,
) -> Option<Rational> {
    let k = s.len();
    let min_decay = MIN_DECAY_HZ * std::f64::consts::TAU / OMEGA_REF;
    let mut poles = Poles::start(n, lo, hi);
    let mut basis = Vec::new();
    let iters = if n == 0 { 0 } else { iters };
    for _ in 0..iters {
        // Unknowns: c (np), d, c̃ (np), d̃.
        let np = poles.count();
        let cols = 2 * np + 2;
        let mut m = vec![Complex64::new(0.0, 0.0); k * cols];
        let mut sums = vec![0.0; cols];
        for i in 0..k {
            poles.basis(s[i], &mut basis);
            let row = &mut m[i * cols..(i + 1) * cols];
            for (j, b) in basis.iter().enumerate() {
                row[j] = *b;
                row[np + 1 + j] = -t[i] * b;
                sums[np + 1 + j] += b.re;
            }
            row[np] = Complex64::new(1.0, 0.0);
            row[2 * np + 1] = -t[i];
        }
        let scale = (0..k)
            .map(|i| (w[i] * t[i].norm()).powi(2))
            .sum::<f64>()
            .sqrt();
        let mut extra = vec![0.0; cols];
        for j in np + 1..cols - 1 {
            extra[j] = sums[j] * scale / k as f64;
        }
        extra[cols - 1] = scale;
        let zeros = vec![Complex64::new(0.0, 0.0); k];
        let x = solve_complex(&m, cols, &zeros, w, Some((&extra, scale)));
        let mut dt = x[cols - 1];
        if dt.abs() < 1e-8 {
            dt = 1e-8f64.copysign(if dt == 0.0 { 1.0 } else { dt });
        }
        let ct = &x[np + 1..2 * np + 1];
        let (mut a, b) = poles.state_space();
        for i in 0..np {
            for j in 0..np {
                a[i * np + j] -= b[i] * ct[j] / dt;
            }
        }
        let ev = eigenvalues(&a, np)?;
        poles = Poles::from_eigen(&ev, min_decay);
    }
    let coef = residues(&poles, s, t, w);
    let d = coef[poles.count()];
    let mut coef = coef;
    coef.truncate(poles.count());
    Some(Rational { poles, coef, d })
}

/// The residues (and `d`, last) of `t` on the fixed `poles`.
fn residues(poles: &Poles, s: &[Complex64], t: &[Complex64], w: &[f64]) -> Vec<f64> {
    let np = poles.count();
    let cols = np + 1;
    let mut m = vec![Complex64::new(0.0, 0.0); s.len() * cols];
    let mut basis = Vec::new();
    for (i, &si) in s.iter().enumerate() {
        poles.basis(si, &mut basis);
        m[i * cols..i * cols + np].copy_from_slice(&basis);
        m[i * cols + np] = Complex64::new(1.0, 0.0);
    }
    solve_complex(&m, cols, t, w, None)
}

/// Least squares of `t[k]` (weights `w[k]`) on `cols` complex basis
/// functions evaluated row by row by `row(k, out)`.
pub(crate) fn fit_basis(
    t: &[Complex64],
    w: &[f64],
    cols: usize,
    row: impl Fn(usize, &mut [Complex64]),
) -> Vec<f64> {
    let mut m = vec![Complex64::new(0.0, 0.0); t.len() * cols];
    for i in 0..t.len() {
        row(i, &mut m[i * cols..(i + 1) * cols]);
    }
    solve_complex(&m, cols, t, w, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn least_squares_solves_an_overdetermined_system() {
        // y = 2 + 3 x sampled exactly.
        let xs = [0.0, 1.0, 2.0, 3.0, 4.0];
        let mut m: Vec<f64> = xs.iter().flat_map(|&x| [1.0, x]).collect();
        let mut b: Vec<f64> = xs.iter().map(|&x| 2.0 + 3.0 * x).collect();
        let x = lstsq(&mut m, 5, 2, &mut b);
        assert!(
            (x[0] - 2.0).abs() < 1e-12 && (x[1] - 3.0).abs() < 1e-12,
            "{x:?}"
        );
    }

    #[test]
    fn eigenvalues_of_a_companion_matrix() {
        // Roots 1, 2, -3 ± 4j: x^4 + 3x^3 + 9x^2 - 63x + 50, built from
        // the polynomial (x-1)(x-2)(x^2+6x+25).
        let c = [50.0, -63.0, 9.0, 3.0];
        let n = 4;
        let mut a = vec![0.0; n * n];
        for i in 1..n {
            a[i * n + i - 1] = 1.0;
        }
        for (i, ci) in c.iter().enumerate() {
            a[i * n + n - 1] = -ci;
        }
        let mut ev = eigenvalues(&a, n).unwrap();
        ev.sort_by(|x, y| x.re.total_cmp(&y.re).then(x.im.total_cmp(&y.im)));
        let want = [
            Complex64::new(-3.0, -4.0),
            Complex64::new(-3.0, 4.0),
            Complex64::new(1.0, 0.0),
            Complex64::new(2.0, 0.0),
        ];
        for (e, w) in ev.iter().zip(want) {
            assert!((e - w).norm() < 1e-9, "{ev:?}");
        }
    }

    #[test]
    fn vector_fitting_recovers_a_rational_response() {
        // Two pairs and a real pole.
        let truth = Rational {
            poles: Poles {
                real: vec![-0.3],
                pairs: vec![Complex64::new(-0.05, 0.4), Complex64::new(-0.8, 6.0)],
            },
            coef: vec![0.2, 0.05, -0.02, 0.6, 0.3],
            d: 0.9,
        };
        let s: Vec<Complex64> = (0..200)
            .map(|i| Complex64::new(0.0, 0.01 * 10f64.powf(i as f64 * 4.0 / 199.0)))
            .collect();
        let t: Vec<Complex64> = s.iter().map(|&s| truth.eval(s)).collect();
        let w: Vec<f64> = t.iter().map(|t| 1.0 / t.norm()).collect();
        let fit = vector_fit(&s, &t, &w, 5, (0.01, 100.0), 20).unwrap();
        for (&si, &ti) in s.iter().zip(&t) {
            assert!((fit.eval(si) / ti - 1.0).norm() < 1e-8);
        }
    }
}
