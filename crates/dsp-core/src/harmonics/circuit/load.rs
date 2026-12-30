//! The amp's load as a one-port inside the circuit.
//!
//! The stage's load is an impedance curve (a built-in archetype or an
//! imported measurement, [`crate::harmonics::output_stage::Load`]), not a network of
//! elements, so the circuit takes it as a rational admittance
//! `Y(s) = d + Σ r_n / (s - a_n)` fitted to `1 / Z` by vector fitting
//! ([`crate::math::vector_fit::vector_fit`]) from 2 Hz to 0.45 of the run rate.
//! Each pole term is discretised by the bilinear transform at the
//! circuit's step (the trapezoidal rule the rest of the circuit uses, so
//! the whole is the bilinear image of one analog circuit), and the sum runs
//! as parallel first-order sections (a complex pole pair as one complex
//! section, its real part doubled). Per sample the load is a conductance
//! `g0` (the sections' instantaneous gain) in parallel with a current
//! `J` (their states): stamped into the netlist as a resistor and a current
//! source, `i = g0 v + J`, the sections updated with the solved `v`.
//!
//! A fit that is not passive somewhere in band (`Re Y < 0`) gets the
//! missing conductance added in parallel, so the load never feeds energy
//! into the amp. The fit takes the fewest poles (up to 20) that hold the
//! magnitude within 0.02 dB from 20 Hz to 20 kHz, else the best it finds.

use crate::Complex64;
use crate::harmonics::output_stage::Load;
use crate::math::vector_fit::{OMEGA_REF, vector_fit};

/// A discrete first-order section `y = b0 x + s`, `s' = b1 x - d1 y`.
#[derive(Clone, Copy, Debug)]
struct Section {
    b0: Complex64,
    b1: Complex64,
    d1: Complex64,
    /// 1 for a real pole, 2 for a pair (its conjugate's share).
    weight: f64,
}

/// A load fitted at one step, scaled by `k` (impedance times `k`, as a
/// load referred to a transformer's primary).
#[derive(Clone, Debug)]
pub struct LoadFit {
    /// The analog terms `(r, a, weight)` (real s) and the direct
    /// conductance, unscaled: [`Self::at_step`] discretises them again.
    terms: Vec<(Complex64, Complex64, f64)>,
    d: f64,
    k: f64,
    sections: Vec<Section>,
    /// Worst magnitude error of the fit, 20 Hz to 20 kHz, dB.
    #[cfg(test)]
    pub error_db: f64,
    /// Instantaneous conductance, siemens (referred).
    pub g0: f64,
    #[cfg(feature = "offline-coupled-load")]
    pub(super) external_j: Option<f64>,
}

/// A load's running state, physical: the last sample's voltage and each
/// section's branch current. A section's TDF state is
/// `b1 v[n-1] - d1 i[n-1]`, so the same state serves a fit at any step
/// (the circuit's substeps, [`LoadFit::at_step`]).
#[derive(Debug, PartialEq)]
pub struct LoadState {
    v: f64,
    i: Vec<Complex64>,
}

impl Clone for LoadState {
    fn clone(&self) -> Self {
        Self {
            v: self.v,
            i: self.i.clone(),
        }
    }

    /// In place (no allocation when the lengths match: a restore on the
    /// audio thread).
    fn clone_from(&mut self, other: &Self) {
        self.v = other.v;
        if self.i.len() == other.i.len() {
            self.i.copy_from_slice(&other.i);
        } else {
            self.i = other.i.clone();
        }
    }
}

impl LoadState {
    /// Real state components: the voltage, then each section's current as
    /// real and imaginary parts.
    pub(in crate::harmonics::circuit) fn flat_len(&self) -> usize {
        1 + 2 * self.i.len()
    }

    pub(in crate::harmonics::circuit) fn flat(&self, j: usize) -> f64 {
        match j {
            0 => self.v,
            j if j % 2 == 1 => self.i[(j - 1) / 2].re,
            j => self.i[(j - 1) / 2].im,
        }
    }

    pub(in crate::harmonics::circuit) fn set_flat(&mut self, j: usize, x: f64) {
        match j {
            0 => self.v = x,
            j if j % 2 == 1 => self.i[(j - 1) / 2].re = x,
            j => self.i[(j - 1) / 2].im = x,
        }
    }
}

impl LoadFit {
    /// A plain resistor of `r` ohms, no dynamics: a line stage's
    /// next-stage input, stamped as its conductance alone.
    pub fn resistor(r: f64) -> Self {
        Self {
            terms: Vec::new(),
            d: 1.0 / r,
            k: 1.0,
            sections: Vec::new(),
            #[cfg(test)]
            error_db: 0.0,
            g0: 1.0 / r,
            #[cfg(feature = "offline-coupled-load")]
            external_j: None,
        }
    }

    /// Fit `load` (scaled by `k`) for a circuit stepping at `h` seconds.
    /// Off the audio thread.
    pub fn new(load: &Load, k: f64, h: f64) -> Result<Self, String> {
        let rate = 1.0 / h;
        let top = 0.45 * rate;
        let n_pts = 240;
        let (lo, hi) = (2.0f64, top);
        let freqs: Vec<f64> = (0..n_pts)
            .map(|i| lo * (hi / lo).powf(i as f64 / (n_pts - 1) as f64))
            .collect();
        let s: Vec<Complex64> = freqs
            .iter()
            .map(|&f| Complex64::new(0.0, std::f64::consts::TAU * f / OMEGA_REF))
            .collect();
        let y: Vec<Complex64> = freqs.iter().map(|&f| 1.0 / load.z(f)).collect();
        let w: Vec<f64> = y.iter().map(|y| 1.0 / y.norm()).collect();
        let band = (
            std::f64::consts::TAU * lo / OMEGA_REF,
            std::f64::consts::TAU * hi / OMEGA_REF,
        );
        let check: Vec<f64> = (0..200)
            .map(|i| 20.0 * 1000f64.powf(i as f64 / 199.0))
            .collect();
        let err = |m: &crate::math::vector_fit::Rational| -> f64 {
            check
                .iter()
                .map(|&f| {
                    let sc = Complex64::new(0.0, std::f64::consts::TAU * f / OMEGA_REF);
                    let fit = m.eval(sc);
                    let want = 1.0 / load.z(f);
                    (20.0 * (fit.norm() / want.norm()).log10()).abs()
                        + if fit.re.is_finite() {
                            0.0
                        } else {
                            f64::INFINITY
                        }
                })
                .fold(0.0, f64::max)
        };
        let mut best: Option<(f64, crate::math::vector_fit::Rational)> = None;
        for n in [0usize, 2, 4, 6, 8, 10, 12, 14, 16, 20] {
            let Some(m) = vector_fit(&s, &y, &w, n, band, 20) else {
                continue;
            };
            let e = err(&m);
            if best.as_ref().is_none_or(|(b, _)| e < *b) {
                best = Some((e, m));
            }
            if best.as_ref().is_some_and(|(b, _)| *b < 0.02) {
                break;
            }
        }
        let (error_db, m) = best.ok_or("load: the impedance could not be fitted")?;
        if !error_db.is_finite() {
            return Err("load: the impedance could not be fitted".into());
        }
        // Passivity: the most negative Re Y over a dense grid up to the
        // run Nyquist, made up by a parallel conductance.
        let mut min_re = 0.0f64;
        for i in 0..2000 {
            let f = 0.1 * (0.5 * rate / 0.1).powf(i as f64 / 1999.0);
            let sc = Complex64::new(0.0, std::f64::consts::TAU * f / OMEGA_REF);
            min_re = min_re.min(m.eval(sc).re);
        }
        let d = m.d - 1.05 * min_re;
        // Pole terms in real s: r / (s_sc - a) = r W / (s - a W).
        let sections = Vec::new();
        let mut terms: Vec<(Complex64, Complex64, f64)> = Vec::new();
        let mut j = 0;
        for &a in &m.poles.real {
            terms.push((
                Complex64::new(m.coef[j] * OMEGA_REF, 0.0),
                Complex64::new(a * OMEGA_REF, 0.0),
                1.0,
            ));
            j += 1;
        }
        for &a in &m.poles.pairs {
            // Basis u + v (coef c0) and j u - j v (coef c1): residue on a
            // is c0 + j c1.
            let r = Complex64::new(m.coef[j], m.coef[j + 1]);
            terms.push((r * OMEGA_REF, a * OMEGA_REF, 2.0));
            j += 2;
        }
        let mut fit = Self {
            terms,
            d,
            k,
            sections,
            g0: 0.0,
            #[cfg(feature = "offline-coupled-load")]
            external_j: None,
            #[cfg(test)]
            error_db,
        };
        fit.discretise(h)?;
        Ok(fit)
    }

    fn discretise(&mut self, h: f64) -> Result<(), String> {
        let hh = 0.5 * h;
        let k = self.k;
        let mut g0 = self.d;
        self.sections.clear();
        for &(r, a, weight) in &self.terms {
            // Bilinear: r h/2 (1 + z^-1) / ((1 - a h/2) - (1 + a h/2) z^-1).
            let den = 1.0 - a * hh;
            let b0 = r * hh / den;
            let d1 = -(1.0 + a * hh) / den;
            self.sections.push(Section {
                b0: b0 / k,
                b1: b0 / k,
                d1,
                weight,
            });
            g0 += weight * b0.re;
        }
        // `d` enters only through g0 (no state).
        self.g0 = g0 / k;
        if !(self.g0.is_finite() && self.g0 > 0.0) {
            return Err(format!(
                "load: the fitted load is not passive (g0 {})",
                self.g0
            ));
        }
        Ok(())
    }

    /// The same load discretised at step `h` (its state carries over:
    /// [`LoadState`]). Off the audio thread.
    pub fn at_step(&self, h: f64) -> Result<Self, String> {
        let mut f = self.clone();
        f.discretise(h)?;
        Ok(f)
    }

    pub fn state(&self) -> LoadState {
        LoadState {
            v: 0.0,
            i: vec![Complex64::new(0.0, 0.0); self.sections.len()],
        }
    }

    pub(super) fn dc_conductance(&self) -> f64 {
        (self.d
            - self
                .terms
                .iter()
                .map(|&(r, a, weight)| weight * (r / a).re)
                .sum::<f64>())
            / self.k
    }

    pub(super) fn dc_state(&self, v: f64) -> LoadState {
        let mut st = self.state();
        self.reset_dc_state(&mut st, v);
        st
    }

    pub(super) fn reset_dc_state(&self, st: &mut LoadState, v: f64) {
        st.v = v;
        for (i, &(r, a, _)) in st.i.iter_mut().zip(&self.terms) {
            *i = -r / a * (v / self.k);
        }
    }

    /// The history current `J` this sample (`i = g0 v + J`).
    #[inline]
    pub fn history(&self, st: &LoadState) -> f64 {
        #[cfg(feature = "offline-coupled-load")]
        if let Some(j) = self.external_j {
            return j;
        }
        self.sections
            .iter()
            .zip(&st.i)
            .map(|(sec, i)| sec.weight * (sec.b1 * st.v - sec.d1 * *i).re)
            .sum()
    }

    /// Advance with the solved load voltage `v`.
    #[inline]
    pub fn commit(&self, st: &mut LoadState, v: f64) {
        for (sec, i) in self.sections.iter().zip(st.i.iter_mut()) {
            *i = sec.b0 * v + sec.b1 * st.v - sec.d1 * *i;
        }
        st.v = v;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use audivane_protocol::LoadRef;

    #[test]
    fn the_default_speaker_fits_within_a_tenth_of_a_db() {
        let load = Load::from_ref(&LoadRef::Archetype {
            id: "ported_2way_8".into(),
        })
        .unwrap();
        let fit = LoadFit::new(&load, 1.0, 1.0 / 176_400.0).unwrap();
        assert!(fit.error_db < 0.1, "{}", fit.error_db);
        // A 1 V sine at 1 kHz: the current is |Y| at 1 kHz.
        let mut st = fit.state();
        let h = 1.0 / 176_400.0;
        let w = std::f64::consts::TAU * 1000.0;
        let (mut re, mut im) = (0.0, 0.0);
        let n = 176_400;
        for i in 0..n {
            let v = (w * i as f64 * h).sin();
            let cur = fit.g0 * v + fit.history(&st);
            fit.commit(&mut st, v);
            if i >= n / 2 {
                re += cur * (w * i as f64 * h).sin();
                im += cur * (w * i as f64 * h).cos();
            }
        }
        let mag = 2.0 * (re * re + im * im).sqrt() / (n / 2) as f64;
        let want = 1.0 / load.z(1000.0).norm();
        assert!((mag / want - 1.0).abs() < 0.01, "{mag} {want}");
    }
}
