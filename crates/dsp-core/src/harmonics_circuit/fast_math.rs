//! Device arithmetic for the circuit solvers.

use std::ops::{Add, AddAssign, Div, Mul, Neg, Sub, SubAssign};

pub(super) trait Number:
    Copy
    + Add<Output = Self>
    + AddAssign
    + Sub<Output = Self>
    + SubAssign
    + Mul<Output = Self>
    + Div<Output = Self>
    + Neg<Output = Self>
{
    const ZERO: Self;
    fn splat(value: f64) -> Self;
    fn recip(self) -> Self;
    fn div_constant(self, divisor: f64) -> Self;
    fn min(self, other: Self) -> Self;
    fn max(self, other: Self) -> Self;
    fn all_below(self, threshold: f64) -> bool;
    fn below(self, threshold: f64, yes: Self, no: Self) -> Self;
    fn valid_pivot(self) -> bool;
    fn exp(self) -> Self;
    fn ln_1p(self) -> Self;
    /// Natural log of a positive, finite, normal value.
    fn ln(self) -> Self;
    fn sqrt(self) -> Self;

    /// Raise the depletion ratio to the fixed exponent used to build the table.
    /// The fast path covers [0.5, 4096) with relative error below 1e-13.
    /// If any lane is outside that interval, use the junction's log/exp path.
    fn depletion_power(self, table: &PowerTable, exponent: f64) -> Self;
    fn junction(is: f64, nvt: f64, v: Self) -> (Self, Self);
}

#[inline]
fn exp(x: f64) -> f64 {
    x.exp()
}

const MANTISSA_BITS: usize = 7;
const BINS: usize = 1 << MANTISSA_BITS;
const EXP_FIRST: i32 = -100;
const EXP_LAST: i32 = 32;

// Compile-time ln(1 + x) for 0 <= x < 1. The atanh series uses 0 <= z < 1/3.
const fn table_ln_1p(x: f64) -> f64 {
    let z = x / (2.0 + x);
    let z2 = z * z;
    let mut p = 0.0;
    let mut n = 41;
    while n > 0 {
        p = 1.0 / n as f64 + z2 * p;
        n -= 2;
    }
    2.0 * z * p
}

// Compile-time Taylor series for |x| <= ln(2).
const fn table_exp(x: f64) -> f64 {
    let mut p = 1.0;
    let mut n = 20;
    while n > 0 {
        p = 1.0 + x / n as f64 * p;
        n -= 1;
    }
    p
}

const LOG: [[f64; 2]; BINS] = {
    let mut table = [[0.0; 2]; BINS];
    let mut i = 0;
    while i < BINS {
        let base = i as f64 / BINS as f64;
        table[i] = [table_ln_1p(base), 1.0 / (1.0 + base)];
        i += 1;
    }
    table
};

/// log1p(x) = log1p(base) + log1p((x - base)/(1 + base)).
/// The alternating series has relative error below 5e-16 even at the
/// origin. Junction limiting can request values outside the small table.
#[inline]
pub(super) fn ln_1p(x: f64) -> f64 {
    if !(0.0..1.0).contains(&x) {
        return x.ln_1p();
    }
    // SAFETY: x is finite and in [0, 1).
    let bin = unsafe { (x * BINS as f64).to_int_unchecked::<i32>() as usize };
    let [log, inv] = LOG[bin & (BINS - 1)];
    let r = (x - bin as f64 / BINS as f64) * inv;
    let correction = r
        * (1.0 - r * (0.5 - r * (1.0 / 3.0 - r * (0.25 - r * (0.2 - r * (1.0 / 6.0 - r / 7.0))))));
    log + correction
}

/// Softplus and its voltage derivative share a single exponential.
#[inline]
pub(super) fn softplus_slope<T: Number>(x: T) -> (T, T) {
    let one = T::splat(1.0);
    if (-x).all_below(-37.0) {
        return (x, one);
    }
    let e = x.min(-x).exp();
    if x.all_below(-37.0) {
        return (e, e);
    }
    let den = one + e;
    (
        x.max(T::ZERO) + e.ln_1p(),
        x.below(0.0, e / den, den.recip()),
    )
}

/// Compile-time table for a fixed exponent `e`. For `x = 2^k * mantissa`,
/// store `2^(k*e)`, `base^e` and `1/base` for the left edge of each of
/// 128 mantissa bins. Build the bin powers with the atanh log and Taylor exp
/// series above, and obtain the binary scales by multiplying by `2^e` or
/// `2^-e`. At runtime a degree-six binomial correction supplies `(1+r)^e`,
/// where `r = (mantissa - base) / base`.
///
/// For the junction exponents (-1 < e < 0), each binomial coefficient has
/// magnitude at most one. With 0 <= r < 1/128, the tail is at most
/// `r^7 / (1-r)`, below 2e-15 relative to `(1+r)^e`. For k from -1
/// through 11 the junction table nodes agree with an 80-digit evaluation
/// within 9e-16 relative. The 1e-13 bound leaves margin for rounding in
/// range reduction, the polynomial and the final product.
#[derive(Debug)]
pub(super) struct PowerTable {
    mantissa: [[f64; 2]; BINS],
    scale: [f64; (EXP_LAST - EXP_FIRST + 1) as usize],
    coeff: [f64; 6],
}

impl PowerTable {
    pub(super) const fn new(ex: f64) -> Self {
        let mut coeff = [0.0; 6];
        let mut mantissa = [[0.0; 2]; BINS];
        let mut scale = [1.0; (EXP_LAST - EXP_FIRST + 1) as usize];
        let mut i = 0;
        let mut term = 1.0;
        while i < coeff.len() {
            term *= (ex - i as f64) / (i + 1) as f64;
            coeff[i] = term;
            i += 1;
        }
        i = 0;
        while i < BINS {
            let offset = i as f64 / BINS as f64;
            mantissa[i] = [1.0 / (1.0 + offset), table_exp(ex * table_ln_1p(offset))];
            i += 1;
        }
        let step = table_exp(ex * std::f64::consts::LN_2);
        let back = table_exp(-ex * std::f64::consts::LN_2);
        i = (-EXP_FIRST) as usize;
        while i > 0 {
            scale[i - 1] = scale[i] * back;
            i -= 1;
        }
        i = (-EXP_FIRST) as usize + 1;
        while i < scale.len() {
            scale[i] = scale[i - 1] * step;
            i += 1;
        }
        Self {
            mantissa,
            scale,
            coeff,
        }
    }

    #[inline]
    fn split(&self, x: f64) -> Option<(f64, f64)> {
        let bits = x.to_bits();
        let exponent = ((bits >> 52) as i32) - 1023 - EXP_FIRST;
        let &scale = self.scale.get(exponent as usize)?;
        let fraction = bits & ((1 << 52) - 1);
        let bin = (fraction >> (52 - MANTISSA_BITS)) as usize;
        let [inv, p] = self.mantissa[bin];
        let delta =
            f64::from_bits((1023 << 52) | (fraction & ((1 << (52 - MANTISSA_BITS)) - 1))) - 1.0;
        Some((scale * p, delta * inv))
    }

    #[inline]
    fn remainder<T: Number>(&self, r: T) -> T {
        let [a, b, c, d, e, f] = self.coeff.map(T::splat);
        T::splat(1.0) + r * (a + r * (b + r * (c + r * (d + r * (e + r * f)))))
    }

    #[inline]
    fn eval(&self, x: f64, ex: f64) -> f64 {
        if let Some((base, r)) = self.split(x) {
            base * self.remainder(r)
        } else {
            x.powf(ex)
        }
    }
}

pub(super) const HIGH_MU_POWER_EXP: f64 = 1.4 - 1.0;
pub(super) const MEDIUM_MU_POWER_EXP: f64 = 1.3 - 1.0;
pub(super) const PENTODE_POWER_EXP: f64 = 0.35;
static HIGH_MU_POWER: PowerTable = PowerTable::new(HIGH_MU_POWER_EXP);
static MEDIUM_MU_POWER: PowerTable = PowerTable::new(MEDIUM_MU_POWER_EXP);
static PENTODE_POWER: PowerTable = PowerTable::new(PENTODE_POWER_EXP);

#[inline]
pub(super) fn plate_power(x: f64, ex: f64) -> f64 {
    match ex {
        HIGH_MU_POWER_EXP => HIGH_MU_POWER.eval(x, ex),
        MEDIUM_MU_POWER_EXP => MEDIUM_MU_POWER.eval(x, ex),
        PENTODE_POWER_EXP => PENTODE_POWER.eval(x, ex),
        0.5 => x.sqrt(),
        _ => x.powf(ex),
    }
}

impl Number for f64 {
    const ZERO: Self = 0.0;

    #[inline]
    fn splat(value: f64) -> Self {
        value
    }

    #[inline]
    fn recip(self) -> Self {
        self.recip()
    }

    #[inline]
    fn div_constant(self, divisor: f64) -> Self {
        self / divisor
    }

    #[inline]
    fn min(self, other: Self) -> Self {
        self.min(other)
    }

    #[inline]
    fn max(self, other: Self) -> Self {
        self.max(other)
    }

    #[inline]
    fn all_below(self, threshold: f64) -> bool {
        self < threshold
    }

    #[inline]
    fn below(self, threshold: f64, yes: Self, no: Self) -> Self {
        if self < threshold { yes } else { no }
    }

    #[inline]
    fn valid_pivot(self) -> bool {
        self.is_finite() && self.abs() >= 1e-16
    }

    #[inline]
    fn exp(self) -> Self {
        exp(self)
    }

    #[inline]
    fn ln_1p(self) -> Self {
        ln_1p(self)
    }

    #[inline]
    fn ln(self) -> Self {
        // libm measures faster here than the table split.
        f64::ln(self)
    }

    #[inline]
    fn sqrt(self) -> Self {
        self.sqrt()
    }

    #[inline(always)]
    fn depletion_power(self, table: &PowerTable, exponent: f64) -> Self {
        if (0.5..4096.0).contains(&self) {
            table.eval(self, exponent)
        } else {
            (exponent * Number::ln(self)).exp()
        }
    }

    #[inline]
    fn junction(is: f64, nvt: f64, v: Self) -> (Self, Self) {
        let x = v / nvt;
        if x < -36.0 {
            (-is, 0.0)
        } else if x < 40.0 {
            let e = is * exp(x);
            (e - is, e / nvt)
        } else {
            let e = is * 40.0_f64.exp();
            (e * (1.0 + x - 40.0) - is, e / nvt)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::harmonics_circuit::devices::{HIGH_MU, Koren, LOW_MU_POWER, MEDIUM_MU};

    fn close(actual: f64, expected: f64) {
        assert!(
            actual == expected
                || (actual - expected).abs() <= 1e-13 * expected.abs() + f64::from_bits(1),
            "actual {actual:e}, reference {expected:e}"
        );
    }

    fn reference(x: f64) -> (f64, f64) {
        let e = (-x.abs()).exp();
        let slope = if x < 0.0 {
            e / (1.0 + e)
        } else {
            1.0 / (1.0 + e)
        };
        (x.max(0.0) + e.ln_1p(), slope)
    }

    #[test]
    fn device_functions_agree_with_libm_across_their_domains() {
        for i in -75_000..=75_000 {
            let x = f64::from(i) / 100.0;
            let (sp, sig) = softplus_slope(x);
            let (want_sp, want_sig) = reference(x);
            close(sp, want_sp);
            close(sig, want_sig);
        }
        for i in -32_767..=65_536 {
            let x = f64::from(i) / 32_768.0;
            close(ln_1p(x), x.ln_1p());
        }
        for k in -120..=50 {
            for i in 0..512 {
                let x = 2.0_f64.powi(k) * (1.0 + f64::from(i) / 512.0);
                for ex in [
                    HIGH_MU_POWER_EXP,
                    MEDIUM_MU_POWER_EXP,
                    PENTODE_POWER_EXP,
                    0.5,
                ] {
                    close(plate_power(x, ex), x.powf(ex));
                }
            }
        }
    }

    #[test]
    fn table_joins_are_continuous_to_roundoff() {
        for i in 1..BINS {
            let edge = i as f64 / BINS as f64;
            let x = edge.next_down();
            let y = edge.next_up();
            assert!(((ln_1p(y) - ln_1p(x)) - (y.ln_1p() - x.ln_1p())).abs() < 2e-15 * edge);
        }
    }

    #[test]
    fn koren_plate_currents_and_slopes_agree_with_libm() {
        fn reference_current(k: Koren, grid: f64, plate: f64) -> (f64, f64, f64) {
            let (vp, dvp) = if plate > 30.0 {
                (plate, 1.0)
            } else {
                reference(plate)
            };
            let s = (k.kvb + vp * vp).sqrt();
            let (sp, sig) = reference(k.kp * (1.0 / k.mu + grid / s));
            let e = vp / k.kp * sp;
            if e <= 1e-30 {
                return (0.0, 0.0, 0.0);
            }
            let power = e.powf(k.ex - 1.0);
            let di = 2.0 * k.ex / k.kg1 * power;
            let dv = sp / k.kp - vp * sig * grid * vp / (s * s * s);
            (2.0 / k.kg1 * power * e, di * (vp * sig / s), di * dv * dvp)
        }
        for model in [HIGH_MU, MEDIUM_MU, LOW_MU_POWER] {
            for v in (-150..=1500).step_by(3) {
                for g in (-250..=250).step_by(5) {
                    let (v, g) = (f64::from(v), f64::from(g));
                    let (i, dg, dp) = model.ip(g, v);
                    let (want_i, want_dg, want_dp) = reference_current(model, g, v);
                    close(i, want_i);
                    close(dg, want_dg);
                    // Cancellation in the derivative is governed by the
                    // larger of the two terms, including at the zero crossing.
                    assert!((dp - want_dp).abs() <= 1e-13 * (want_dp.abs() + want_dg.abs()));
                }
            }
        }
    }
}
