use super::{ClipCore, GIBBS, SMOOTH_HOLD, Side, UP_REACH, poly};

/// Grid points for the bound's maxima (per side).
const BOUND_GRID: usize = 1 << 15;

impl ClipCore {
    /// Certify `Z` for inputs reaching `|u| <= reach` (module docs).
    pub(super) fn certify(&self, reach: f64) -> f64 {
        self.certify_at(reach, self.gin, true)
    }

    /// Bound the tangent-subtracted polynomial for arguments in `[−1, 1]`.
    fn load_residual_bound(&self, bias_reach: f64) -> f64 {
        let (mut sup, mut slope): (f64, f64) = (0.0, 0.0);
        for i in 0..=BOUND_GRID {
            let v = 2.0 * i as f64 / BOUND_GRID as f64 - 1.0;
            let (fv, dv) = poly(&self.coef, v);
            sup = sup.max((fv - self.slope0 * v).abs());
            slope = slope.max((dv - self.slope0).abs());
        }
        if bias_reach == 0.0 {
            // Between grid points: at most about its slope times the
            // step, twice over for the slope's own change.
            return sup + 2.0 * slope * 2.0 / BOUND_GRID as f64;
        }

        // Relative to the residual at zero bias, subtract the difference
        // between the tangents at b and 0. This difference is affine in
        // the curve argument, so its absolute maximum is at either edge.
        let bias = bias_reach.min(1.0);
        let steps = 256;
        let mut tangent: f64 = 0.0;
        for i in 0..=steps {
            let b = bias * (2.0 * i as f64 / steps as f64 - 1.0);
            let (fb, db) = poly(&self.coef, b);
            tangent = tangent.max((fb - db * b).abs() + (db - self.slope0).abs());
        }
        // Each Chebyshev term's maximum second derivative in magnitude
        // is Tₖ''(1) = k²(k² − 1)/3. Pad the zero-bias residual by the
        // linear interpolation error, and the tangent difference by
        // its maximum bias derivative, |F''(b)(v - b)|, times half a
        // bias grid step.
        let curvature: f64 = self
            .coef
            .iter()
            .enumerate()
            .skip(2)
            .map(|(k, a)| (k * k * (k * k - 1)) as f64 / 3.0 * a.abs())
            .sum();
        sup + tangent
            + curvature * (0.5 / (BOUND_GRID as f64).powi(2) + (1.0 + bias) * bias / steps as f64)
    }

    /// [`Self::certify`] at drive `gin`, past the reach too with `tail`
    /// (without it: inputs within full scale, the curve's argument within
    /// what they reach through the rail, the operating point and the load's
    /// midband gain).
    fn certify_at(&self, reach: f64, gin: f64, tail: bool) -> f64 {
        let cap = self.state_cap;
        let reach = match (&self.front, tail) {
            (Some(f), false) => (f.b_max + f.rho.max(1.0) * reach) / f.floor,
            _ => reach,
        };
        let span = reach
            + if self.blocking.is_some() { cap } else { 0.0 }
            + if self.recovery.is_some() { cap } else { 0.0 };
        let maxima = |hi: f64| {
            let mut odd: f64 = 0.0;
            let (mut emin, mut emax) = (f64::INFINITY, f64::NEG_INFINITY);
            let mut step: f64 = 0.0;
            let mut prev: Option<(f64, f64)> = None;
            for i in 0..=BOUND_GRID {
                let u = hi * i as f64 / BOUND_GRID as f64;
                let (f, g) = self.both(u);
                let (o, e) = (0.5 * (f - g), 0.5 * (f + g));
                odd = odd.max(o.abs());
                emin = emin.min(e);
                emax = emax.max(e);
                if let Some((po, pe)) = prev {
                    step = step.max((o - po).abs()).max((e - pe).abs());
                }
                prev = Some((o, e));
            }
            // Between grid points a value moves at most about one step.
            (odd + step, emin - step, emax + step)
        };
        let (mut odd, mut emin, mut emax) = maxima(span);
        if !self.crossover_only && tail {
            // It takes the stage's whole input (`full_input`), so past the
            // span too: there each side stays between its edge and its
            // limit, `edge ± slope h` (the knee's `S < 1`).
            let lim = |s: &Side, sign: f64| s.edge + sign * s.slope * s.headroom.max(0.0);
            let (p0, p1) = (self.pos.edge, lim(&self.pos, 1.0));
            let (m0, m1) = (self.neg.edge, lim(&self.neg, -1.0));
            let (plo, phi) = (p0.min(p1), p0.max(p1));
            let (mlo, mhi) = (m0.min(m1), m0.max(m1));
            odd = odd.max(0.5 * (phi - mlo).abs().max((plo - mhi).abs()));
            emin = emin.min(0.5 * (plo + mlo));
            emax = emax.max(0.5 * (phi + mhi));
        }
        let mut z = odd;
        if let Some(f) = &self.front {
            // A rail `s <= 1` scales the curve (`s F(u / s)`, within the
            // ranges above); an operating point `b` takes away the shifted
            // rest output and the slope it adds inside the edge; a load
            // divides the curve by `ρ` and adds its law's distortion, at
            // most `(σ + 1/ρ) sup |D|` (`σ` the smooth continuation's scale
            // at the emphasis's largest drive, `d ‖g‖₁`).
            if f.b_max > 0.0 {
                let bz = f.b_max / f.floor;
                let (mut rest, mut slope): (f64, f64) = (0.0, 0.0);
                for i in 0..=256 {
                    let b = bz * (2.0 * i as f64 / 256.0 - 1.0);
                    let (fb, gb) = self.both(b);
                    rest = rest.max(fb.abs()).max(gb.abs());
                    if b.abs() <= 1.0 {
                        slope = slope.max((poly(&self.coef, b).1 - self.slope0).abs());
                    }
                }
                z += rest + slope;
            }
            if f.emphasis.is_some() {
                let bias_reach = f.b_max / f.floor;
                let sup = self.load_residual_bound(bias_reach);
                let drive = gin * f.l1;
                let (drive, dc) = if f.flat_reference || bias_reach > 0.0 {
                    // Bound the continuation gain at the smallest rail
                    // and available swing, and include the DC blocker on
                    // the correction's even part.
                    let m = (1.0 - bias_reach)
                        .max(crate::harmonics::layer::tube_dynamics::OVERDRIVE_M_FLOOR);
                    (
                        drive / (f.floor * m),
                        self.hpf.map_or(1.0, |(b0, _)| 1.0 + 2.0 * b0),
                    )
                } else {
                    (drive, 1.0)
                };
                let scale = crate::harmonics::layer::load::overdrive(drive).1;
                if f.flat_reference {
                    z += dc * 2.0 * scale * sup;
                } else {
                    z = z.max(z / f.rho) + dc * (scale + 1.0 / f.rho) * sup;
                }
            }
            if let Some(cutoff) = &f.primary_cutoff {
                let side = if cutoff.polarity() > 0.0 {
                    &self.pos
                } else {
                    &self.neg
                };
                // Each half-wave evaluation is Lipschitz, and its absolute
                // loss is at most the edge swing. The DC blocker's L1 is
                // 2 b0. The rail is at most unity and cancels in the
                // Lipschitz bound. A followed core clamps its input and
                // bounds the interpolator by UP_REACH.
                let history = cutoff.path_l1();
                let input = if self.os.is_some() { UP_REACH } else { 1.0 };
                let lip = side.slope * cutoff.cutoff_lipschitz() * history * gin * input;
                // During a volume ramp the filter can still hold output
                // from a lower drive with greater makeup. The Lipschitz
                // term keeps that drive cancelled in the bound.
                let correction = if tail { side.edge.abs() } else { lip };
                let hp = self.hpf.map_or(1.0, |(b0, _)| 2.0 * b0);
                let down_l1 = self.os.as_ref().map_or(1.0, |os| os.down_l1);
                z += down_l1 * ((1.0 + hp) * correction + cutoff.bass_bound() * gin) / f.rho;
            }
        }
        for t in &self.tilt {
            // `(T − 1) s D_g`, `s <= 1`.
            let dc = if t.even {
                self.hpf.map_or(1.0, |(b0, _)| 2.0 * b0)
            } else {
                1.0
            };
            z += dc * (t.filter.l1_norm() + 1.0) * t.sup;
        }
        if self.blocking.is_some() {
            let (o, lo, hi) = maxima(cap);
            z += o;
            if self.pair {
                // `½ |F(a) − F(b)| <= max |F|`: the halves' even parts too,
                // on the span and at rest.
                z += emax.abs().max(emin.abs()) + hi.abs().max(lo.abs());
            }
            if let Some(f) = &self.family {
                // The change's odd part and its even part through the
                // blocker (at most twice its range).
                z += 3.0 * f.peak;
            }
        }
        if let Some(x) = &self.crossover {
            z += x.l1 * x.peak * (1.0 + 1e-3);
        }
        z += match self.hpf {
            Some((b0, _)) => b0 * (emax - emin),
            None => emax.abs().max(emin.abs()),
        };
        z
    }

    /// The certified bound of the core's output `G / N` (before the amount),
    /// at the gain its bound is taken at ([`Self::bound_at`]).
    pub(crate) fn peak_bound(&self) -> f64 {
        self.peak * self.gout / self.bound_g
    }

    /// Its bound where the follow plays it at any gain from `g` to `g_hi`
    /// (`<= 1`, its drive `d g`, its output over `g`): for inputs within
    /// full scale, the curve's peak up to the higher drive over the lower
    /// gain (`sup |Z|` grows with the drive, `1/g` falls). For the follow's
    /// grid of offsets; the core keeps its own hold.
    pub(crate) fn bound_at(&mut self, g: f64, g_hi: f64) {
        if !self.followed || g.is_nan() || g <= 0.0 {
            return;
        }
        let d = self.gin * g_hi.max(g);
        let hold = if self.os.is_none() {
            1.0
        } else if d > 1.0 {
            GIBBS
        } else {
            let x = self.crossover.as_ref().map_or(0.0, |x| x.peak * x.l1);
            1.0 + SMOOTH_HOLD + 2.0 * (self.coef.iter().skip(2).map(|v| v.abs()).sum::<f64>() + x)
        };
        let reach = if self.os.is_some() { d * UP_REACH } else { d };
        self.peak = self.certify_at(reach, d, false) * hold;
        self.bound_g = g;
    }
}
