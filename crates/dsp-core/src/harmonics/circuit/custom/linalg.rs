//! Small dense checks for the admission gate (off the audio thread).

use crate::Complex64;

/// The 1-norm condition number of the `n x n` row-major `a` after Ruiz
/// equilibration (rows and columns scaled toward unit max norm), or `None`
/// when it is singular.
pub(super) fn equilibrated_condition(a: &[f64], n: usize) -> Option<f64> {
    let mut a = a.to_vec();
    for _ in 0..20 {
        let mut row = vec![0.0f64; n];
        let mut col = vec![0.0f64; n];
        for r in 0..n {
            for c in 0..n {
                let x = a[r * n + c].abs();
                row[r] = row[r].max(x);
                col[c] = col[c].max(x);
            }
        }
        if row.iter().chain(&col).any(|&x| x == 0.0 || !x.is_finite()) {
            return None;
        }
        for r in 0..n {
            for c in 0..n {
                a[r * n + c] /= (row[r] * col[c]).sqrt();
            }
        }
    }
    let norm1 = |m: &[f64]| {
        (0..n)
            .map(|c| (0..n).map(|r| m[r * n + c].abs()).sum::<f64>())
            .fold(0.0, f64::max)
    };
    let before = norm1(&a);
    let inv = inverse(a, n)?;
    let cond = before * norm1(&inv);
    cond.is_finite().then_some(cond)
}

/// Gauss-Jordan inverse with partial pivoting.
fn inverse(mut a: Vec<f64>, n: usize) -> Option<Vec<f64>> {
    let mut inv = vec![0.0; n * n];
    for i in 0..n {
        inv[i * n + i] = 1.0;
    }
    for col in 0..n {
        let piv =
            (col..n).max_by(|&x, &y| a[x * n + col].abs().total_cmp(&a[y * n + col].abs()))?;
        let p = a[piv * n + col];
        if p.abs().is_nan() || p.abs() <= 1e-300 {
            return None;
        }
        if piv != col {
            for c in 0..n {
                a.swap(col * n + c, piv * n + c);
                inv.swap(col * n + c, piv * n + c);
            }
        }
        let p = a[col * n + col];
        for c in 0..n {
            a[col * n + c] /= p;
            inv[col * n + c] /= p;
        }
        for r in 0..n {
            if r == col {
                continue;
            }
            let m = a[r * n + col];
            if m == 0.0 {
                continue;
            }
            for c in 0..n {
                a[r * n + c] -= m * a[col * n + c];
                inv[r * n + c] -= m * inv[col * n + c];
            }
        }
    }
    Some(inv)
}

/// Spectral radius of the `n x n` row-major `a`: `||A^k||^(1/k)` for
/// `k = 2^40` by repeated squaring with renormalization. Off by a factor
/// of at most `C^(1/k)` for a modest constant `C` (1 + 1e-11 for
/// `C = 1e5`).
pub(super) fn spectral_radius(a: &[f64], n: usize) -> f64 {
    const SQUARINGS: i32 = 40;
    let mut m = a.to_vec();
    let mut log = 0.0f64;
    let mut next = vec![0.0; n * n];
    for s in 0..SQUARINGS {
        let big = m.iter().fold(0.0f64, |b, x| b.max(x.abs()));
        if big == 0.0 || !big.is_finite() {
            return if big == 0.0 { 0.0 } else { f64::INFINITY };
        }
        for x in &mut m {
            *x /= big;
        }
        // The normalization at squaring s scales A^(2^s), which contributes
        // 2^(40 - s) times to A^(2^40).
        log += big.ln() * 2f64.powi(SQUARINGS - s);
        for r in 0..n {
            for c in 0..n {
                next[r * n + c] = (0..n).map(|k| m[r * n + k] * m[k * n + c]).sum();
            }
        }
        std::mem::swap(&mut m, &mut next);
    }
    let big = m.iter().fold(0.0f64, |b, x| b.max(x.abs()));
    if big == 0.0 {
        return 0.0;
    }
    ((log + big.ln()) / 2f64.powi(SQUARINGS)).exp()
}

/// `|c (z I - A)^-1 b + d|` for the `n x n` row-major `a`: the gain of
/// the discrete system `x' = A x + b u`, `y = c x + d u` at `z`. Infinite
/// when `z` is (numerically) a pole.
pub(super) fn transfer(a: &[f64], b: &[f64], c: &[f64], d: f64, n: usize, z: Complex64) -> f64 {
    let mut m: Vec<Complex64> = a.iter().map(|&x| Complex64::new(-x, 0.0)).collect();
    for i in 0..n {
        m[i * n + i] += z;
    }
    let mut w: Vec<Complex64> = b.iter().map(|&x| Complex64::new(x, 0.0)).collect();
    for col in 0..n {
        let piv = (col..n)
            .max_by(|&x, &y| m[x * n + col].norm().total_cmp(&m[y * n + col].norm()))
            .unwrap_or(col);
        let p = m[piv * n + col];
        if p.norm().is_nan() || p.norm() <= 1e-300 {
            return f64::INFINITY;
        }
        if piv != col {
            for k in 0..n {
                m.swap(col * n + k, piv * n + k);
            }
            w.swap(col, piv);
        }
        let inv = m[col * n + col].inv();
        for r in col + 1..n {
            let f = m[r * n + col] * inv;
            if f == Complex64::new(0.0, 0.0) {
                continue;
            }
            for k in col..n {
                let x = m[col * n + k];
                m[r * n + k] -= f * x;
            }
            let x = w[col];
            w[r] -= f * x;
        }
    }
    for col in (0..n).rev() {
        let mut s = w[col];
        for k in col + 1..n {
            s -= m[col * n + k] * w[k];
        }
        w[col] = s / m[col * n + col];
    }
    let y: Complex64 = c.iter().zip(&w).map(|(&c, w)| c * w).sum::<Complex64>() + d;
    let g = y.norm();
    if g.is_finite() { g } else { f64::INFINITY }
}

/// Every eigenvalue of the `n x n` row-major `a`: balanced, reduced to
/// upper Hessenberg form by stabilised elimination and solved by the
/// shifted double-step QR algorithm (EISPACK `balanc`, `elmhes`, `hqr`).
/// `None` when an eigenvalue does not converge in 60 iterations or the
/// matrix is not finite.
pub(super) fn eigenvalues(a: &[f64], n: usize) -> Option<Vec<Complex64>> {
    if n == 0 {
        return Some(Vec::new());
    }
    if !a.iter().all(|x| x.is_finite()) {
        return None;
    }
    // 1-based storage, as the algorithm is usually written.
    let w = n + 1;
    let mut m = vec![0.0; w * w];
    for r in 0..n {
        for c in 0..n {
            m[(r + 1) * w + c + 1] = a[r * n + c];
        }
    }
    macro_rules! at {
        ($i:expr, $j:expr) => {
            m[($i) * w + ($j)]
        };
    }
    // Balance rows against columns by powers of two (exact).
    const RADIX: f64 = 2.0;
    for _ in 0..100 {
        let mut done = true;
        for i in 1..=n {
            let (mut c, mut r) = (0.0f64, 0.0f64);
            for j in 1..=n {
                if j != i {
                    c += at!(j, i).abs();
                    r += at!(i, j).abs();
                }
            }
            if c != 0.0 && r != 0.0 {
                let s = c + r;
                let mut f = 1.0;
                let mut g = r / RADIX;
                while c < g {
                    f *= RADIX;
                    c *= RADIX * RADIX;
                }
                g = r * RADIX;
                while c > g {
                    f /= RADIX;
                    c /= RADIX * RADIX;
                }
                if (c + r) / f < 0.95 * s {
                    done = false;
                    let g = 1.0 / f;
                    for j in 1..=n {
                        at!(i, j) *= g;
                    }
                    for j in 1..=n {
                        at!(j, i) *= f;
                    }
                }
            }
        }
        if done {
            break;
        }
    }
    // Reduce to upper Hessenberg form.
    for mm in 2..n {
        let mut x = 0.0f64;
        let mut i = mm;
        for j in mm..=n {
            if at!(j, mm - 1).abs() > x.abs() {
                x = at!(j, mm - 1);
                i = j;
            }
        }
        if i != mm {
            for j in mm - 1..=n {
                m.swap(i * w + j, mm * w + j);
            }
            for j in 1..=n {
                m.swap(j * w + i, j * w + mm);
            }
        }
        if x != 0.0 {
            for i in mm + 1..=n {
                let mut y = at!(i, mm - 1);
                if y != 0.0 {
                    y /= x;
                    at!(i, mm - 1) = y;
                    for j in mm..=n {
                        at!(i, j) -= y * at!(mm, j);
                    }
                    for j in 1..=n {
                        at!(j, mm) += y * at!(j, i);
                    }
                }
            }
        }
    }
    for i in 1..=n {
        for j in 1..i.saturating_sub(1) {
            at!(i, j) = 0.0;
        }
    }
    // Shifted QR on the Hessenberg matrix.
    let sign = |a: f64, b: f64| if b >= 0.0 { a.abs() } else { -a.abs() };
    let mut wr = vec![0.0; n + 1];
    let mut wi = vec![0.0; n + 1];
    let mut anorm = 0.0;
    for i in 1..=n {
        for j in i.saturating_sub(1).max(1)..=n {
            anorm += at!(i, j).abs();
        }
    }
    let mut nn = n;
    let mut t = 0.0;
    let (mut p, mut q, mut r): (f64, f64, f64);
    let (mut x, mut y, mut z);
    while nn >= 1 {
        let mut its = 0;
        loop {
            let mut l = nn;
            while l >= 2 {
                let mut s = at!(l - 1, l - 1).abs() + at!(l, l).abs();
                if s == 0.0 {
                    s = anorm;
                }
                if at!(l, l - 1).abs() + s == s {
                    at!(l, l - 1) = 0.0;
                    break;
                }
                l -= 1;
            }
            x = at!(nn, nn);
            if l == nn {
                wr[nn] = x + t;
                wi[nn] = 0.0;
                nn -= 1;
            } else {
                y = at!(nn - 1, nn - 1);
                let w2 = at!(nn, nn - 1) * at!(nn - 1, nn);
                if l == nn - 1 {
                    p = 0.5 * (y - x);
                    q = p * p + w2;
                    z = q.abs().sqrt();
                    x += t;
                    if q >= 0.0 {
                        z = p + sign(z, p);
                        wr[nn - 1] = x + z;
                        wr[nn] = x + z;
                        if z != 0.0 {
                            wr[nn] = x - w2 / z;
                        }
                        wi[nn - 1] = 0.0;
                        wi[nn] = 0.0;
                    } else {
                        wr[nn - 1] = x + p;
                        wr[nn] = x + p;
                        wi[nn - 1] = -z;
                        wi[nn] = z;
                    }
                    nn -= 2;
                } else {
                    if its == 60 {
                        return None;
                    }
                    let mut w2 = w2;
                    if its == 10 || its == 20 || its == 40 {
                        t += x;
                        for i in 1..=nn {
                            at!(i, i) -= x;
                        }
                        let s = at!(nn, nn - 1).abs() + at!(nn - 1, nn - 2).abs();
                        x = 0.75 * s;
                        y = x;
                        w2 = -0.4375 * s * s;
                    }
                    its += 1;
                    let mut mm = nn - 2;
                    loop {
                        z = at!(mm, mm);
                        let rr = x - z;
                        let ss = y - z;
                        p = (rr * ss - w2) / at!(mm + 1, mm) + at!(mm, mm + 1);
                        q = at!(mm + 1, mm + 1) - z - rr - ss;
                        r = at!(mm + 2, mm + 1);
                        let s = p.abs() + q.abs() + r.abs();
                        p /= s;
                        q /= s;
                        r /= s;
                        if mm == l {
                            break;
                        }
                        let u = at!(mm, mm - 1).abs() * (q.abs() + r.abs());
                        let v = p.abs()
                            * (at!(mm - 1, mm - 1).abs() + z.abs() + at!(mm + 1, mm + 1).abs());
                        if u + v == v {
                            break;
                        }
                        mm -= 1;
                    }
                    for i in mm + 2..=nn {
                        at!(i, i - 2) = 0.0;
                        if i != mm + 2 {
                            at!(i, i - 3) = 0.0;
                        }
                    }
                    let mut k = mm;
                    while k < nn {
                        if k != mm {
                            p = at!(k, k - 1);
                            q = at!(k + 1, k - 1);
                            r = 0.0;
                            if k != nn - 1 {
                                r = at!(k + 2, k - 1);
                            }
                            x = p.abs() + q.abs() + r.abs();
                            if x != 0.0 {
                                p /= x;
                                q /= x;
                                r /= x;
                            }
                        }
                        let s = sign((p * p + q * q + r * r).sqrt(), p);
                        if s != 0.0 {
                            if k == mm {
                                if l != mm {
                                    at!(k, k - 1) = -at!(k, k - 1);
                                }
                            } else {
                                at!(k, k - 1) = -s * x;
                            }
                            p += s;
                            x = p / s;
                            y = q / s;
                            z = r / s;
                            q /= p;
                            r /= p;
                            for j in k..=nn {
                                p = at!(k, j) + q * at!(k + 1, j);
                                if k != nn - 1 {
                                    p += r * at!(k + 2, j);
                                    at!(k + 2, j) -= p * z;
                                }
                                at!(k + 1, j) -= p * y;
                                at!(k, j) -= p * x;
                            }
                            let top = nn.min(k + 3);
                            for i in l..=top {
                                p = x * at!(i, k) + y * at!(i, k + 1);
                                if k != nn - 1 {
                                    p += z * at!(i, k + 2);
                                    at!(i, k + 2) -= p * r;
                                }
                                at!(i, k + 1) -= p * q;
                                at!(i, k) -= p;
                            }
                        }
                        k += 1;
                    }
                }
            }
            if nn < 2 || l >= nn.saturating_sub(1) {
                break;
            }
        }
    }
    let out: Vec<Complex64> = (1..=n).map(|i| Complex64::new(wr[i], wi[i])).collect();
    out.iter()
        .all(|z| z.re.is_finite() && z.im.is_finite())
        .then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spectral_radius_of_a_rotation_and_a_decay() {
        let (c, s) = (0.3f64.cos(), 0.3f64.sin());
        let r = 0.999_99;
        let a = [r * c, -r * s, r * s, r * c];
        assert!((spectral_radius(&a, 2) / r - 1.0).abs() < 1e-10);
        let b = [1.0 + 1e-6, 5.0, 0.0, 0.5];
        assert!((spectral_radius(&b, 2) - (1.0 + 1e-6)).abs() < 1e-10);
        assert_eq!(spectral_radius(&[0.0; 4], 2), 0.0);
    }

    /// Eigenvalues sorted by real then imaginary part.
    fn eig(a: &[f64], n: usize) -> Vec<Complex64> {
        let mut e = eigenvalues(a, n).unwrap();
        e.sort_by(|a, b| a.re.total_cmp(&b.re).then(a.im.total_cmp(&b.im)));
        e
    }

    fn close(a: &[Complex64], b: &[Complex64], tol: f64) {
        assert_eq!(a.len(), b.len());
        for (x, y) in a.iter().zip(b) {
            assert!((x - y).norm() < tol, "{a:?} vs {b:?}");
        }
    }

    #[test]
    fn eigenvalues_of_known_matrices() {
        let c = |re, im| Complex64::new(re, im);
        close(
            &eig(&[0.0, -1.0, 1.0, 0.0], 2),
            &[c(0.0, -1.0), c(0.0, 1.0)],
            1e-14,
        );
        // The companion matrix of (x - 1)(x - 2)(x - 3)(x - 4).
        let a = [
            10.0, -35.0, 50.0, -24.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0,
        ];
        close(
            &eig(&a, 4),
            &[c(1.0, 0.0), c(2.0, 0.0), c(3.0, 0.0), c(4.0, 0.0)],
            1e-9,
        );
        // Two damped rotations and a decay, mixed by a similarity
        // transform with badly scaled coordinates.
        let (r1, t1, r2, t2): (f64, f64, f64, f64) = (0.999_99, 0.003, 0.95, 2.5);
        let mut d = [0.0; 25];
        d[0] = r1 * t1.cos();
        d[1] = -r1 * t1.sin();
        d[5] = r1 * t1.sin();
        d[6] = r1 * t1.cos();
        d[12] = r2 * t2.cos();
        d[13] = -r2 * t2.sin();
        d[17] = r2 * t2.sin();
        d[18] = r2 * t2.cos();
        d[24] = 0.5;
        let s: Vec<f64> = (0..25)
            .map(|k| {
                let (i, j) = (k / 5, k % 5);
                let scale = [1.0, 1e3, 1e-3, 10.0, 1e5][i];
                scale
                    * (if i == j {
                        1.0
                    } else {
                        0.1 * ((i * 7 + j * 3) % 5) as f64 - 0.2
                    })
            })
            .collect();
        let inv = inverse(s.clone(), 5).unwrap();
        let mut a = vec![0.0; 25];
        for i in 0..5 {
            for j in 0..5 {
                a[i * 5 + j] = (0..5)
                    .flat_map(|k| (0..5).map(move |l| (k, l)))
                    .map(|(k, l)| s[i * 5 + k] * d[k * 5 + l] * inv[l * 5 + j])
                    .sum();
            }
        }
        let mut want = vec![
            Complex64::from_polar(r1, t1),
            Complex64::from_polar(r1, -t1),
            Complex64::from_polar(r2, t2),
            Complex64::from_polar(r2, -t2),
            c(0.5, 0.0),
        ];
        want.sort_by(|a, b| a.re.total_cmp(&b.re).then(a.im.total_cmp(&b.im)));
        close(&eig(&a, 5), &want, 1e-9);
        assert!(eigenvalues(&[f64::NAN], 1).is_none());
    }

    #[test]
    fn transfer_of_a_one_pole_lowpass() {
        // y[n] = x[n]; x' = p x + (1 - p) u: DC gain 1, Nyquist (1-p)/(1+p).
        let p = 0.9;
        let at = |w: f64| {
            transfer(
                &[p],
                &[1.0 - p],
                &[1.0],
                0.0,
                1,
                Complex64::from_polar(1.0, w),
            )
        };
        assert!((at(0.0) - 1.0).abs() < 1e-12);
        let want = (1.0 - p) / (1.0 + p);
        assert!((at(std::f64::consts::PI) - want).abs() < 1e-12);
        assert!(transfer(&[1.0], &[1.0], &[1.0], 0.0, 1, Complex64::new(1.0, 0.0)).is_infinite());
    }
}
