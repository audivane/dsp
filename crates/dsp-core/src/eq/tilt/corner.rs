use super::{DB_PER_LN, solve_linear};
use crate::eq::biquad::Coeffs;
use std::f64::consts::PI;

/// Second-order sections per corner.
const CORNER_SECTIONS: usize = 4;
/// Bounds of every corner section's Q (zeros and poles). The upper bound
/// limits ringing; the lower one keeps the parameterization well scaled.
const CORNER_Q_MIN: f64 = 0.05;
const CORNER_Q_MAX: f64 = 10.0;
/// Each corner section's centre stays within this many octaves of the corner.
const CORNER_CENTRE_RANGE_OCT: f64 = 3.0;
/// Starting points: minimax fits of `|s| * k(x)` in the analog domain, with
/// every section centred on the corner. Columns: `|s|` (dB/oct), the four
/// zero Qs, the four pole Qs.
const CORNER_TABLE: [[f64; 9]; 14] = [
    [
        0.25, 0.741227, 6.223450, 6.223461, 8.0, 0.733803, 5.674535, 7.373633, 7.373687,
    ],
    [
        0.50, 0.741701, 5.854265, 5.854382, 8.0, 0.727006, 5.202560, 7.228223, 7.228236,
    ],
    [
        0.75, 0.730709, 5.590467, 5.590492, 8.0, 0.709525, 4.862626, 7.122112, 7.122132,
    ],
    [
        1.0, 0.752736, 5.529239, 5.529244, 8.0, 0.723052, 4.781937, 7.090896, 7.090907,
    ],
    [
        1.5, 0.760513, 5.247899, 5.247920, 8.0, 0.716191, 4.427031, 6.963861, 6.963861,
    ],
    [
        2.0, 0.754759, 4.984410, 4.984425, 8.0, 0.697815, 4.097007, 6.839945, 6.839947,
    ],
    [
        2.5, 0.749709, 4.799396, 4.799465, 8.0, 0.680687, 3.860960, 6.748827, 6.748837,
    ],
    [
        3.0, 0.748397, 4.644692, 4.644704, 8.0, 0.667465, 3.663591, 6.668775, 6.668776,
    ],
    [
        3.5, 0.747396, 4.510897, 4.510900, 8.0, 0.655047, 3.492061, 6.596740, 6.596746,
    ],
    [
        4.0, 0.746140, 4.394745, 4.394747, 8.0, 0.642986, 3.339995, 6.533079, 6.533082,
    ],
    [
        4.5, 0.745094, 4.290088, 4.290103, 8.0, 0.631525, 3.203380, 6.472927, 6.472928,
    ],
    [
        5.0, 0.745998, 4.194003, 4.194018, 8.0, 0.622091, 3.078061, 6.415649, 6.415654,
    ],
    [
        5.5, 0.747323, 4.106600, 4.106602, 8.0, 0.613287, 2.964400, 6.360982, 6.360985,
    ],
    [
        6.0, 0.748468, 4.026817, 4.026833, 8.0, 0.604592, 2.860756, 6.308791, 6.308792,
    ],
];
const CORNER_PARAMS: usize = 3 * CORNER_SECTIONS;

/// One corner, as unconstrained fit parameters per section
/// `[phi, theta_z, theta_p]`: centre `CORNER_CENTRE_RANGE_OCT * tanh(phi)`
/// octaves from `fc`, `ln Q` a logistic of theta between the Q bounds.
pub(super) struct Corner {
    fc: f64,
    /// Realize the inverse (zeros and poles swapped).
    invert: bool,
    p: [f64; CORNER_PARAMS],
}

fn logistic(t: f64) -> f64 {
    1.0 / (1.0 + (-t).exp())
}

fn ln_q(theta: f64) -> f64 {
    let (lo, hi) = (CORNER_Q_MIN.ln(), CORNER_Q_MAX.ln());
    lo + (hi - lo) * logistic(theta)
}

fn theta_of(q: f64) -> f64 {
    let (lo, hi) = (CORNER_Q_MIN.ln(), CORNER_Q_MAX.ln());
    let u = ((q.ln() - lo) / (hi - lo)).clamp(1e-6, 1.0 - 1e-6);
    (u / (1.0 - u)).ln()
}

/// Table start point for `|s|`, linear in Q between rows; below the first
/// row, the zero/pole log-Q split shrinks in proportion to `|s|`.
fn corner_start(abs_slope: f64, stretch: f64) -> [f64; CORNER_PARAMS] {
    let row = |i: usize| -> [f64; 8] {
        let mut r = [0.0; 8];
        r.copy_from_slice(&CORNER_TABLE[i][1..]);
        r
    };
    let mut q = [0.0; 8];
    let first = CORNER_TABLE[0][0];
    if abs_slope <= first {
        let r = row(0);
        let scale = abs_slope / first;
        for j in 0..CORNER_SECTIONS {
            let (lz, lp) = (r[j].ln(), r[CORNER_SECTIONS + j].ln());
            let (mid, half) = (0.5 * (lz + lp), 0.5 * (lz - lp) * scale);
            q[j] = (mid + half).exp();
            q[CORNER_SECTIONS + j] = (mid - half).exp();
        }
    } else {
        let last = CORNER_TABLE.len() - 1;
        let i = (0..last)
            .find(|&i| abs_slope <= CORNER_TABLE[i + 1][0])
            .unwrap_or(last - 1);
        let (s0, s1) = (CORNER_TABLE[i][0], CORNER_TABLE[i + 1][0]);
        let t = ((abs_slope - s0) / (s1 - s0)).clamp(0.0, 1.0);
        let (r0, r1) = (row(i), row(i + 1));
        for k in 0..8 {
            q[k] = (1.0 - t) * r0[k] + t * r1[k];
        }
    }
    let mut p = [0.0; CORNER_PARAMS];
    for j in 0..CORNER_SECTIONS {
        p[3 * j + 1] = theta_of(q[j] / stretch);
        p[3 * j + 2] = theta_of(q[CORNER_SECTIONS + j] / stretch);
    }
    p
}

/// Per-section constants of the corner model, hoisted out of the grid loop.
#[derive(Clone, Copy)]
struct SectionTerms {
    w2: f64,
    iqz2: f64,
    iqp2: f64,
    /// Chain-rule factors d(log2 w)/dphi, d(ln Qz)/dtheta_z, d(ln Qp)/dtheta_p.
    dc: f64,
    dz: f64,
    dp: f64,
}

fn section_terms(p: &[f64; CORNER_PARAMS]) -> [SectionTerms; CORNER_SECTIONS] {
    let (lo, hi) = (CORNER_Q_MIN.ln(), CORNER_Q_MAX.ln());
    std::array::from_fn(|j| {
        let (phi, tz, tp) = (p[3 * j], p[3 * j + 1], p[3 * j + 2]);
        let th = phi.tanh();
        let (sz, sp) = (logistic(tz), logistic(tp));
        SectionTerms {
            w2: (2.0 * CORNER_CENTRE_RANGE_OCT * th).exp2(),
            iqz2: (-2.0 * (lo + (hi - lo) * sz)).exp(),
            iqp2: (-2.0 * (lo + (hi - lo) * sp)).exp(),
            dc: CORNER_CENTRE_RANGE_OCT * (1.0 - th * th),
            dz: (hi - lo) * sz * (1.0 - sz),
            dp: (hi - lo) * sp * (1.0 - sp),
        }
    })
}

/// dB of the (non-inverted) corner model at normalized `o = Omega/Omega_c`,
/// with the gradient over the parameters when `grad` is given.
fn corner_model(
    terms: &[SectionTerms; CORNER_SECTIONS],
    o: f64,
    grad: Option<&mut [f64; CORNER_PARAMS]>,
) -> f64 {
    let o2 = o * o;
    let mut db = 0.0;
    match grad {
        None => {
            for t in terms {
                let d = t.w2 - o2;
                let n2 = d * d + o2 * t.w2 * t.iqz2;
                let m2 = d * d + o2 * t.w2 * t.iqp2;
                db += (n2 / m2).ln();
            }
        }
        Some(g) => {
            for (j, t) in terms.iter().enumerate() {
                let d = t.w2 - o2;
                let (ez, ep) = (o2 * t.w2 * t.iqz2, o2 * t.w2 * t.iqp2);
                let n2 = d * d + ez;
                let m2 = d * d + ep;
                db += (n2 / m2).ln();
                // d/d(log2 w) = ln2 * w d/dw.
                let dn = std::f64::consts::LN_2 * (4.0 * t.w2 * d + 2.0 * ez);
                let dm = std::f64::consts::LN_2 * (4.0 * t.w2 * d + 2.0 * ep);
                g[3 * j] = DB_PER_LN * (dn / n2 - dm / m2) * t.dc;
                g[3 * j + 1] = DB_PER_LN * (-2.0 * ez / n2) * t.dz;
                g[3 * j + 2] = DB_PER_LN * (2.0 * ep / m2) * t.dp;
            }
        }
    }
    DB_PER_LN * db
}

impl Corner {
    /// Analog section parameters `(w, Qz, Qp)` in prewarped units
    /// (`Omega = tan(pi f / fs)`), after inversion.
    fn sections(&self, fs: f64) -> impl Iterator<Item = (f64, f64, f64)> + '_ {
        let oc = (PI * self.fc / fs).tan();
        (0..CORNER_SECTIONS).map(move |j| {
            let w = oc * (2f64).powf(CORNER_CENTRE_RANGE_OCT * self.p[3 * j].tanh());
            let (qz, qp) = (ln_q(self.p[3 * j + 1]).exp(), ln_q(self.p[3 * j + 2]).exp());
            if self.invert {
                (w, qp, qz)
            } else {
                (w, qz, qp)
            }
        })
    }

    pub(super) fn db(&self, f: f64, fs: f64) -> f64 {
        let o = (PI * f / fs).tan() / (PI * self.fc / fs).tan();
        let m = corner_model(&section_terms(&self.p), o, None);
        if self.invert { -m } else { m }
    }

    pub(super) fn coeffs(&self, fs: f64) -> Vec<Coeffs> {
        self.sections(fs)
            .map(|(w, qz, qp)| {
                let (w2, a0) = (w * w, 1.0 + w / qp + w * w);
                Coeffs {
                    b0: (1.0 + w / qz + w2) / a0,
                    b1: 2.0 * (w2 - 1.0) / a0,
                    b2: (1.0 - w / qz + w2) / a0,
                    a1: 2.0 * (w2 - 1.0) / a0,
                    a2: (1.0 - w / qp + w2) / a0,
                }
            })
            .collect()
    }

    pub(super) fn centres_hz(&self, fs: f64) -> Vec<f64> {
        self.sections(fs)
            .map(|(w, _, _)| fs / PI * w.atan())
            .collect()
    }
}

/// Fit one corner at `fc` so that its dB response follows `target` (the
/// remainder the corner has to supply, about `sign * |s| * k(x)`), on
/// physical frequencies from 8 octaves below `fc` (or 10 Hz, if lower) to 8
/// octaves above, capped at `0.45 fs`.
/// Deterministic damped Gauss-Newton (Levenberg-Marquardt) from the table
/// start, inside a few Lawson reweighting rounds that move the least-squares
/// fit toward minimax. Fails rather than returning a nonfinite corner.
pub(super) fn fit_corner(
    fc: f64,
    fs: f64,
    abs_slope: f64,
    sign: f64,
    target: impl Fn(f64) -> f64,
) -> Result<Corner, String> {
    let oc = (PI * fc / fs).tan();
    // 12 points/octave from 8 octaves below the corner (or 10 Hz, whichever
    // is lower: broad sections must not drift inside the measured band) to
    // 8 octaves above, plus a dense patch at the corner.
    let x_low = (-8.0_f64).min((10.0 / fc).log2()).floor();
    let n_coarse = ((8.0 - x_low) * 12.0) as usize;
    let mut pts: Vec<(f64, f64)> = Vec::with_capacity(n_coarse + 75);
    let xs = (0..=n_coarse)
        .map(|i| x_low + (8.0 - x_low) * i as f64 / n_coarse as f64)
        .chain((0..=40).map(|i| -0.2 + 0.4 * i as f64 / 40.0))
        // A linear patch up to 0.45 fs: the top of the measured band is short
        // in octaves but long in Hz.
        .chain((0..=32).map(|i| (fs * (0.3 + 0.15 * i as f64 / 32.0) / fc).log2()));
    for x in xs {
        let f = fc * x.exp2();
        if x.abs() <= 8.0 + 1e-9 && x >= x_low && f <= 0.45 * fs * (1.0 + 1e-12) {
            // The model approximates the non-inverted cusp; fold the sign.
            pts.push(((PI * f / fs).tan() / oc, sign * target(f)));
        }
    }
    if pts.len() < CORNER_PARAMS * 2 || pts.iter().any(|(o, t)| !o.is_finite() || !t.is_finite()) {
        return Err(format!("tilt: corner fit grid at {fc:.3} Hz is degenerate"));
    }
    // Near Nyquist the bilinear map stretches log frequency around the
    // corner by `2 theta / sin(2 theta)`: widen the start sections to match.
    let theta = PI * fc / fs;
    let stretch = 2.0 * theta / (2.0 * theta).sin();
    let mut p = corner_start(abs_slope, stretch);
    // The corner frequency itself carries extra weight so the band edges,
    // and with them the delivered total, land on the target.
    let mut weights: Vec<f64> = pts
        .iter()
        .map(|&(o, _)| if (o - 1.0).abs() < 1e-12 { 50.0 } else { 1.0 })
        .collect();
    let mut residuals = vec![0.0; pts.len()];
    let cost = |p: &[f64; CORNER_PARAMS], w: &[f64]| -> f64 {
        let terms = section_terms(p);
        pts.iter()
            .zip(w)
            .map(|(&(o, t), &w)| w * (t - corner_model(&terms, o, None)).powi(2))
            .sum()
    };
    const ROUNDS: usize = 6;
    const STEPS: usize = 80;
    let goal = 0.005 * abs_slope + 0.004;
    for round in 0..ROUNDS {
        let mut damping = 1e-3_f64;
        let mut current = cost(&p, &weights);
        for _ in 0..STEPS {
            let mut ata = vec![0.0; CORNER_PARAMS * CORNER_PARAMS];
            let mut atr = vec![0.0; CORNER_PARAMS];
            let mut jac = [0.0; CORNER_PARAMS];
            let terms = section_terms(&p);
            for (&(o, t), &w) in pts.iter().zip(&weights) {
                let r = t - corner_model(&terms, o, Some(&mut jac));
                for a in 0..CORNER_PARAMS {
                    atr[a] += w * jac[a] * r;
                    for b in a..CORNER_PARAMS {
                        ata[a * CORNER_PARAMS + b] += w * jac[a] * jac[b];
                    }
                }
            }
            let mut accepted = false;
            let mut stalled = false;
            while damping < 1e9 {
                let mut m = ata.clone();
                let mut rhs = atr.clone();
                for a in 0..CORNER_PARAMS {
                    for b in 0..a {
                        m[a * CORNER_PARAMS + b] = m[b * CORNER_PARAMS + a];
                    }
                    m[a * CORNER_PARAMS + a] += damping * (m[a * CORNER_PARAMS + a] + 1e-9);
                }
                if let Some(delta) = solve_linear(&mut m, &mut rhs, CORNER_PARAMS) {
                    let mut cand = p;
                    for (c, d) in cand.iter_mut().zip(&delta) {
                        *c += d;
                    }
                    let c = cost(&cand, &weights);
                    if c.is_finite() && c < current {
                        p = cand;
                        stalled = c > current * (1.0 - 1e-3);
                        current = c;
                        damping = (damping / 3.0).max(1e-9);
                        accepted = true;
                        break;
                    }
                }
                damping *= 10.0;
            }
            if !accepted || stalled || current < 1e-14 {
                break;
            }
        }
        let mut max_err = 0.0_f64;
        let terms = section_terms(&p);
        for (r, &(o, t)) in residuals.iter_mut().zip(&pts) {
            *r = (t - corner_model(&terms, o, None)).abs();
            max_err = max_err.max(*r);
        }
        // Good enough (the analog minimax is far below the 0.1 dB contract):
        // stop. Otherwise a Lawson step weights up where the error is large.
        if round + 1 == ROUNDS || max_err <= goal || !max_err.is_finite() {
            break;
        }
        let mut sum = 0.0;
        for (w, r) in weights.iter_mut().zip(&residuals) {
            *w *= 1.0 + 1.5 * (r / max_err).powi(2);
            sum += *w;
        }
        let mean = sum / weights.len() as f64;
        for w in &mut weights {
            *w /= mean;
        }
    }
    if p.iter().any(|v| !v.is_finite()) {
        return Err(format!("tilt: corner fit at {fc:.3} Hz diverged"));
    }
    Ok(Corner {
        fc,
        invert: sign < 0.0,
        p,
    })
}
