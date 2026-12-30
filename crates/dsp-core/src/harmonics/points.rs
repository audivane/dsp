//! Readout points from a tone's complex amplitudes, and the stage's closed form.

use super::{
    Harmonics, LEN, READOUT_FLOOR_DB, READOUT_LEN, ToneSpectrum, chebyshev_power_forms,
    chebyshev_power_forms_to, poly_harmonics,
};
use crate::math::db::lin_to_db;
use audivane_protocol::ipc::{HarmonicsAlias, HarmonicsReadoutPoint};
use std::f64::consts::PI;

/// Where harmonic `k` of a tone at `freq` lands at `rate`, Hz: `k × freq`
/// folded into `0..=rate / 2`.
pub(crate) fn folded_hz(k: usize, freq: f64, rate: f64) -> f64 {
    let f = (k as f64 * freq).rem_euclid(rate);
    f.min(rate - f)
}

/// The lowest order whose bin order `k` of a tone at `freq` shares when
/// sampled at `rate`, and whether `k` lands there mirrored against it (its
/// phase conjugated; never at DC or Nyquist).
fn sampled_bin(k: usize, freq: f64, rate: f64) -> (usize, bool) {
    let tol = 1e-9 * rate;
    let side = |j: usize| {
        let f = (j as f64 * freq).rem_euclid(rate);
        if f <= 0.5 * rate {
            (f, false)
        } else {
            (rate - f, true)
        }
    };
    let (fk, mk) = side(k);
    let edge = fk < tol || (0.5 * rate - fk).abs() < tol;
    (0..k)
        .find_map(|j| {
            let (fj, mj) = side(j);
            ((fj - fk).abs() < tol).then_some((j, mj != mk && !edge))
        })
        .unwrap_or((k, false))
}

/// A sampled tone's spectrum (a coherent DFT at `rate`, which reads the same
/// bin at every order landing on it) with each bin held once, at the lowest
/// order landing there.
pub(crate) fn keep_sampled_bins(h: &mut ToneSpectrum, freq: f64, rate: f64) {
    for (k, y) in h.iter_mut().enumerate().skip(1) {
        if sampled_bin(k, freq, rate).0 != k {
            *y = crate::Complex64::new(0.0, 0.0);
        }
    }
}

/// Each order's amplitude added onto the lowest order sharing its bin at
/// `rate`, as sampling adds them (with its phase).
fn fold_orders(h: &mut ToneSpectrum, freq: f64, rate: f64) {
    for k in 1..READOUT_LEN {
        let (j, mirrored) = sampled_bin(k, freq, rate);
        if j != k {
            let v = if mirrored { h[k].conj() } else { h[k] };
            h[j] += v;
            h[k] = crate::Complex64::new(0.0, 0.0);
        }
    }
}

/// A readout point from the complex amplitudes `h` (`[DC, H1, …, H15]`) of
/// the response to a cosine at `freq` of peak `amp`, at the output rate
/// `rate`: each order's own amplitude, except that a sampled bin is held
/// once, at the lowest order landing on it ([`keep_sampled_bins`]). Orders
/// that land on the same bin are added there with their phase, as playback
/// samples them (an order above Nyquist that folds onto the fundamental or a
/// harmonic counts in its level, gain and THD). Orders above Nyquist that
/// land elsewhere are listed folded to where they land, one per bin, and
/// left out of the harmonics, THD and `Gm`.
pub(crate) fn spectrum_point(
    level_db: f64,
    freq: f64,
    amp: f64,
    h: &ToneSpectrum,
    extra: &[crate::harmonics::layer::load::ExtraAlias],
    rate: f64,
) -> HarmonicsReadoutPoint {
    let mut h = *h;
    fold_orders(&mut h, freq, rate);
    let h1 = h[1].norm();
    let failed = |reason: &str| HarmonicsReadoutPoint {
        failure: Some(reason.into()),
        input_dbfs: level_db,
        freq_hz: freq,
        thd_db: READOUT_FLOOR_DB,
        gedlee_gm: 0.0,
        harmonics_db: [READOUT_FLOOR_DB; audivane_protocol::HARMONICS_READOUT_ORDERS],
        gain_db: READOUT_FLOOR_DB,
        aliased: vec![],
    };
    if !h1.is_finite() || !amp.is_finite() || amp <= 0.0 || h.iter().any(|v| !v.norm().is_finite())
    {
        return failed("Non-finite measurement");
    }
    if h1 == 0.0 {
        return failed("No measurable fundamental");
    }
    let floor = |v: f64| {
        let db = lin_to_db(v / h1);
        if db.is_finite() {
            db.max(READOUT_FLOOR_DB)
        } else {
            READOUT_FLOOR_DB
        }
    };
    let below_nyquist: [bool; READOUT_LEN] = std::array::from_fn(|k| k as f64 * freq <= 0.5 * rate);
    let power: f64 = (2..READOUT_LEN)
        .filter(|&k| below_nyquist[k])
        .map(|k| h[k].norm_sqr())
        .sum();
    // Each harmonic's level, with the sign of its cosine-phase part
    // relative to the fundamental (exact for a static curve; flux
    // layers shift the phase a little).
    let u = h[1] / h1;
    let mut signed = [0.0; READOUT_LEN];
    signed[1] = 1.0;
    for k in (2..READOUT_LEN).filter(|&k| below_nyquist[k]) {
        let re = (h[k] * u.conj().powi(k as i32)).re;
        signed[k] = h[k].norm() / h1 * if re < 0.0 { -1.0 } else { 1.0 };
    }
    let mut aliased: Vec<HarmonicsAlias> = (2..READOUT_LEN)
        .filter(|&k| !below_nyquist[k])
        .map(|k| HarmonicsAlias {
            order: k as u32,
            freq_hz: folded_hz(k, freq, rate),
            level_db: floor(h[k].norm()),
        })
        .chain(extra.iter().map(|&(order, freq_hz, v)| HarmonicsAlias {
            order,
            freq_hz,
            level_db: floor(v.norm()),
        }))
        .filter(|a| a.level_db > READOUT_FLOOR_DB)
        .collect();
    aliased.sort_by_key(|a| a.order);
    let gedlee_gm = gedlee_gm(&signed);
    if !gedlee_gm.is_finite() || !power.is_finite() {
        return failed("Non-finite distortion measurement");
    }
    HarmonicsReadoutPoint {
        failure: None,
        input_dbfs: level_db,
        freq_hz: freq,
        thd_db: floor(power.sqrt()),
        gedlee_gm,
        harmonics_db: std::array::from_fn(|i| {
            if below_nyquist[i + 2] {
                floor(h[i + 2].norm())
            } else {
                READOUT_FLOOR_DB
            }
        }),
        aliased,
        gain_db: {
            let db = lin_to_db(h1 / amp);
            if db.is_finite() {
                db.max(READOUT_FLOOR_DB)
            } else {
                READOUT_FLOOR_DB
            }
        },
    }
}

impl Harmonics {
    /// Steady-state complex amplitudes `[DC, H1, …, H15]` (cosine phase, as
    /// `coherent_dft` measures them) of the response to `amp · cos(2π f
    /// n / rate)`, in closed form: each Chebyshev term's harmonics through
    /// its filter and (even orders) the DC blocker at their own frequency,
    /// the direct path, and each per-layer kind's closed form (layers
    /// without one, hysteresis, are left out). `rate` is the rate the stage
    /// was built at. Harmonics past Nyquist are those of the alias. A series
    /// stage has no closed form (readouts simulate it, `StageSim`): this
    /// is for the single-layer path. Off the audio thread.
    pub fn steady_tone(&self, rate: f64, freq: f64, amp: f64) -> ToneSpectrum {
        self.steady_tone_with_aliases(rate, freq, amp).0
    }

    /// [`Self::steady_tone`] plus any sampled-bin aliases above order 15
    /// produced by load-following layers in smooth overdrive.
    pub(super) fn steady_tone_with_aliases(
        &self,
        rate: f64,
        freq: f64,
        amp: f64,
    ) -> (ToneSpectrum, Vec<crate::harmonics::layer::load::ExtraAlias>) {
        use crate::Complex64;
        let mut y = [Complex64::new(0.0, 0.0); READOUT_LEN];
        let mut extra = Vec::new();
        if !self.enabled {
            y[1] = Complex64::new(amp, 0.0);
            return (y, extra);
        }
        let bank = &self.bank;
        let w = 2.0 * PI * freq / rate;
        let hpf = |m: usize| -> Complex64 {
            let u = Complex64::from_polar(1.0, -w * m as f64);
            bank.hpf_b0 * (1.0 - u) / (1.0 + bank.hpf_a1 * u)
        };
        // The cosine-phase harmonics of D_k(A cos θ), per order.
        let t = chebyshev_power_forms();
        let terms: [[f64; LEN]; LEN] = std::array::from_fn(|k| {
            if k < 2 {
                return [0.0; LEN];
            }
            let mut d = t[k];
            d[0] = 0.0;
            d[1] = 0.0;
            poly_harmonics(&d, amp)
        });
        y[1] += bank.linear * amp;
        let mut add = |k: usize, gain: &dyn Fn(usize) -> Complex64| {
            for (m, ym) in y.iter_mut().enumerate().take(LEN) {
                let c = terms[k][m];
                if c != 0.0 {
                    let blocker = if bank.dc_block && k.is_multiple_of(2) {
                        hpf(m)
                    } else {
                        Complex64::new(1.0, 0.0)
                    };
                    *ym += c * gain(m) * blocker;
                }
            }
        };
        for (k, &c) in bank.coef.iter().enumerate().take(bank.top + 1).skip(2) {
            if c != 0.0 {
                add(k, &|_| Complex64::new(c, 0.0));
            }
        }
        for term in &bank.tilt {
            add(term.k, &|m| {
                term.weight * term.filter.response(w * m as f64)
            });
        }
        for group in &self.groups {
            group.add_steady_tone_with_aliases(&mut y, &mut extra, rate, freq, amp);
        }
        (y, extra)
    }
}

/// GedLee metric `Gm = (∫₋₁¹ (cos²(πx/2) c''(x))² dx)^½` (Geddes and Lee,
/// 2003) of the curve `c(x) = Σ h_k T_k(x)` (`h[1] = 1`): the static curve
/// whose full-scale harmonics are `h`. Exact for Chebyshev layers; for flux
/// layers it is the static curve with the same harmonic levels at the tone
/// (H2..=H15).
fn gedlee_gm(h: &[f64; READOUT_LEN]) -> f64 {
    let t = chebyshev_power_forms_to::<READOUT_LEN>();
    let mut p = [0.0; READOUT_LEN];
    for k in 2..READOUT_LEN {
        for m in 0..READOUT_LEN {
            p[m] += h[k] * t[k][m];
        }
    }
    // c''(x) in power form.
    let d2: [f64; READOUT_LEN] = std::array::from_fn(|m| {
        if m + 2 < READOUT_LEN {
            p[m + 2] * ((m + 2) * (m + 1)) as f64
        } else {
            0.0
        }
    });
    // Composite Simpson's rule (the integrand is a smooth polynomial times
    // cos⁸, so 2048 intervals are far beyond the readout's precision).
    const N: usize = 2048;
    let dx = 2.0 / N as f64;
    let f = |x: f64| {
        let c = (0.5 * PI * x).cos();
        let v = c * c * d2.iter().rev().fold(0.0, |acc, &cm| acc * x + cm);
        v * v
    };
    let mut sum = f(-1.0) + f(1.0);
    for i in 1..N {
        let x = -1.0 + i as f64 * dx;
        sum += if i % 2 == 1 { 4.0 } else { 2.0 } * f(x);
    }
    (sum * dx / 3.0).sqrt()
}

#[test]
fn a_missing_fundamental_is_not_zero_distortion() {
    let mut h = [crate::Complex64::default(); READOUT_LEN];
    for value in [0.0, f64::NAN, f64::INFINITY] {
        h[1].re = value;
        let p = spectrum_point(0., 1000., 1., &h, &[], 48_000.);
        assert!(p.failure.is_some());
        assert!(p.gedlee_gm.is_finite());
        assert!(p.gain_db.is_finite());
    }
    h[1].re = 1.;
    let p = spectrum_point(0., 1000., 1., &h, &[], 48_000.);
    assert_eq!(p.failure, None);
    assert_eq!(p.gedlee_gm, 0.);
}
