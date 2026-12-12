use super::ORDERS;
use super::presets::presets;
use super::projection::{MIN_DB, chebyshev_sum, dct, normalized_orders, signed_db};
use std::f64::consts::PI;

// ---------------------------------------------------------------------- tests

/// Largest Taylor term used by the independent `tanh` check.
#[cfg(test)]
const TANH_SERIES_TERMS: usize = 81;

/// Coefficients of `tanh x`: `tanh x = sum c_n x^n`, n odd. From
/// `c_n = 2^(n+1) (2^(n+1) - 1) B_(n+1) / (n+1)!`.
#[cfg(test)]
fn tanh_taylor_coeff(n: usize) -> f64 {
    debug_assert!(!n.is_multiple_of(2));
    let two_pow = 2f64.powi((n + 1) as i32);
    two_pow * (two_pow - 1.0) * bernoulli_even(n + 1) / factorial(n + 1)
}

/// `B_m` for even `m >= 2`, via `B_(2k) = (-1)^(k+1) 2 (2k)! zeta(2k) / (2 pi)^(2k)`.
/// The first four are exact literals; for the rest the zeta sum to 32 terms is
/// accurate to well below 1e-15 (zeta(2k) is 1 + 2^-2k + ...).
#[cfg(test)]
fn bernoulli_even(m: usize) -> f64 {
    debug_assert!(m.is_multiple_of(2) && m >= 2);
    match m {
        2 => 1.0 / 6.0,
        4 => -1.0 / 30.0,
        6 => 1.0 / 42.0,
        8 => -1.0 / 30.0,
        _ => {
            let k = m / 2;
            let zeta: f64 = (1..=32).map(|i| (i as f64).powi(-(m as i32))).sum();
            let sign = if !k.is_multiple_of(2) { 1.0 } else { -1.0 };
            sign * 2.0 * factorial(m) * zeta / (2.0 * PI).powi(m as i32)
        }
    }
}

#[cfg(test)]
fn factorial(n: usize) -> f64 {
    (1..=n).map(|i| i as f64).product()
}

#[cfg(test)]
fn binomial(n: usize, k: usize) -> f64 {
    let k = k.min(n - k);
    (0..k).fold(1.0, |acc, i| acc * (n - i) as f64 / (i + 1) as f64)
}

/// Closed-form odd harmonics of `tanh(g cos theta)`, normalised to H1.
/// `cos^n theta = 2^(1-n) sum_j C(n,j) cos((n-2j) theta)` for odd n, so the
/// amplitude of harmonic k is `sum_n c_n g^n 2^(1-n) C(n,(n-k)/2)`. The series
/// radius is pi/2; at g = 1.0, 81 terms leave truncation far below 1e-15.
#[cfg(test)]
fn tanh_harmonics(gain: f64) -> [f64; ORDERS + 1] {
    let coeff: Vec<f64> = (0..=TANH_SERIES_TERMS)
        .map(|n| {
            if !n.is_multiple_of(2) {
                tanh_taylor_coeff(n)
            } else {
                0.0
            }
        })
        .collect();
    let mut h = [0.0; ORDERS + 1];
    for k in (1..=ORDERS).step_by(2) {
        let mut sum = 0.0;
        for n in (k..=TANH_SERIES_TERMS).step_by(2) {
            let j = (n - k) / 2;
            sum += coeff[n] * gain.powi(n as i32) * 2f64.powi(1 - n as i32) * binomial(n, j);
        }
        h[k] = sum;
    }
    let h1 = h[1];
    for value in &mut h {
        *value /= h1;
    }
    h
}

#[test]
fn dct_matches_closed_form_tanh_and_round_trips() {
    let got = normalized_orders(dct(|x| x.tanh()));
    let want = tanh_harmonics(1.0);
    for k in 2..=ORDERS {
        assert!(
            (got[k] - want[k]).abs() < 1e-14,
            "H{k}: got {} vs want {}",
            got[k],
            want[k]
        );
    }
    let poly = dct(|x| chebyshev_sum(&want, x));
    for k in 1..=ORDERS {
        assert!((poly[k] - want[k]).abs() < 1e-14, "round-trip H{k}");
    }
}

/// The computed presets shipped in the protocol crate's
/// `crates/protocol/catalog/harmonics_presets.json` are this generator's output, converted to
/// the engine's convention (level `-|x|`, sign `+` for a negative `x`,
/// floored orders off).
#[test]
fn shipped_presets_match_the_generator() {
    use audivane_protocol::{HarmonicSign, HarmonicsLayer, harmonics_preset};
    let ids = [
        ("single-ended triode, high-mu", "se_triode_high_mu"),
        ("single-ended triode, low-mu", "se_triode_low_mu"),
        ("single-ended triode, driver", "se_triode_driver"),
        ("single-ended triode, line stage", "se_triode_line"),
        ("single-ended pentode", "se_pentode"),
        ("push-pull triode, balanced", "pp_triode"),
        ("push-pull triode, 1 dB imbalance", "pp_triode_imbalanced"),
        ("differential pair, odd-order", "diff_pair"),
        ("single-ended MOSFET, class A", "se_mosfet_class_a"),
        ("push-pull MOSFET, class A", "pp_mosfet_class_a"),
        ("single-ended JFET, driver", "se_jfet_driver"),
        ("OTL triode cathode follower", "otl_cathode_follower"),
    ];
    let generated = presets();
    assert_eq!(generated.len(), ids.len());
    for p in &generated {
        let id = ids.iter().find(|(n, _)| *n == p.name).unwrap().1;
        let shipped = harmonics_preset(id).unwrap_or_else(|| panic!("{id} missing"));
        assert!(shipped.source.contains(&p.source), "{id}: source");
        let HarmonicsLayer::Chebyshev(l) = &shipped.layer else {
            panic!("{id} is not a Chebyshev layer")
        };
        // Data integrity: every shipped level within the generator's
        // range. The orders that shape the sound (above -80 dBc) are on,
        // with the device's sign, within 0.5 dB of the generated device
        // (a retune moves a level by a fraction of a dB, a wrong curve by
        // far more); quieter orders may be cut or kept.
        for k in 2..=ORDERS {
            let x = signed_db(p.h[k]);
            let (level, sign) = (l.levels_db[k - 2], l.signs[k - 2]);
            if let Some(level) = level {
                assert!((MIN_DB..=0.0).contains(&level), "{id} H{k}: {level}");
            }
            if x.abs() < 80.0 {
                let level = level.unwrap_or_else(|| panic!("{id} H{k} off"));
                assert!((level + x.abs()).abs() <= 0.5, "{id} H{k}: {level} vs {x}");
                let want = if x < 0.0 {
                    HarmonicSign::Positive
                } else {
                    HarmonicSign::Negative
                };
                assert_eq!(sign, want, "{id} H{k}");
            }
        }
    }
}
