use super::crossover::Crossover;
use super::oversampler::Oversampler;
use super::{
    ClipCore, ClipTilt, Family, Front, GIBBS, MAX_SETTLE_S, SMOOTH_HOLD, UP_REACH, layer_curve,
    poly, tilt_terms,
};
use crate::harmonics::layer::tilt::TiltFilter;
use crate::harmonics::{
    DC_BLOCK_HZ, HarmonicsError, LEN, MIN_DRIVEN_FUNDAMENTAL, harmonic_amplitudes,
};
use crate::math::db::db_to_lin;
use audivane_protocol::output_stage::OutputStage;
use audivane_protocol::{ChebyshevLayer, ClipSide, HARMONICS_ORDERS};
use std::f64::consts::PI;

impl ClipCore {
    /// Build it for layer `l` at `rate` (off the audio thread).
    pub(crate) fn build(
        l: &ChebyshevLayer,
        rate: f64,
        dc_block: bool,
    ) -> Result<Self, HarmonicsError> {
        Self::build_with(l, rate, dc_block, false)
    }

    /// [`Self::build`] for a layer driven past its edge with its load law
    /// into `output`, its sag and its bias (module docs, "Load, sag and
    /// bias").
    pub(crate) fn build_driven(
        l: &ChebyshevLayer,
        rate: f64,
        dc_block: bool,
        output: Option<&OutputStage>,
    ) -> Result<Self, HarmonicsError> {
        Self::build_with_front(l, rate, dc_block, output, false)
    }

    /// A wired fit gets its drive from the input voltage, which can exceed
    /// the curve edge even when the jack's reference voltage is below it.
    pub(crate) fn build_wired(
        l: &ChebyshevLayer,
        rate: f64,
        dc_block: bool,
        output: Option<&OutputStage>,
    ) -> Result<Self, HarmonicsError> {
        Self::build_with_front(l, rate, dc_block, output, true)
    }

    fn build_with_front(
        l: &ChebyshevLayer,
        rate: f64,
        dc_block: bool,
        output: Option<&OutputStage>,
        wired: bool,
    ) -> Result<Self, HarmonicsError> {
        let mut core = Self::build_with(l, rate, dc_block, wired)?;
        if core.crossover_only {
            return Ok(core);
        }
        let curve_rate = rate * core.factor() as f64;
        if let Some(front) = Front::new(l, rate, curve_rate, dc_block, output)? {
            core.front = Some(Box::new(front));
            let hold = if core.os.is_some() { GIBBS } else { 1.0 };
            core.peak = core.certify(core.reach) * hold;
        }
        Ok(core)
    }

    fn build_with(
        l: &ChebyshevLayer,
        rate: f64,
        dc_block: bool,
        wired: bool,
    ) -> Result<Self, HarmonicsError> {
        let (a, top, pos, neg) = layer_curve(l);
        let clip = l.clip_curve();
        let (pp, np) = if l.invert_even {
            (clip.negative, clip.positive)
        } else {
            (clip.positive, clip.negative)
        };
        let d = db_to_lin(l.drive_db);
        let n = if d <= 1.0 {
            let mut raw = [0.0; HARMONICS_ORDERS];
            raw.copy_from_slice(&a[2..]);
            let h1 = harmonic_amplitudes(raw, d)[1];
            if h1.is_nan() || h1.abs() < MIN_DRIVEN_FUNDAMENTAL * d {
                return Err(HarmonicsError::InvalidLevel(format!(
                    "drive_db {}: these levels cancel the fundamental at this drive",
                    l.drive_db
                )));
            }
            h1
        } else {
            d
        };
        let os = Oversampler::new(rate);
        let m = os.as_ref().map_or(1, |o| o.m);
        let os_rate = rate * m as f64;
        let dt = 1.0 / os_rate;
        // Oversampled, the interpolated input reaches past its samples (a
        // band-limited signal's peaks between them): into the clip curve
        // when the stage is driven past its edge, else held at full scale
        // (as the stage clamps its input).
        let reach = match (&os, d > 1.0 || wired) {
            (None, _) => d,
            (Some(_), true) => d * UP_REACH,
            (Some(_), false) => 1.0,
        };
        // The fixed input path can cross the edge regardless of the jack's
        // reference. Give the grid and recovery states room to charge under
        // overdrive, using the fitter's +12 dB input span.
        let state_reach = if wired {
            reach * crate::math::db::db_to_lin(12.0)
        } else {
            reach
        };
        let excess = (state_reach - 1.0).max(0.0);
        let conducting = if pos.conduct < 1.0 {
            Some(1.0)
        } else if neg.conduct < 1.0 {
            Some(-1.0)
        } else {
            None
        };
        let blocking = match (&clip.blocking, conducting) {
            (Some(b), Some(side)) if excess > 0.0 => Some((
                dt / (1e-3 * b.charge_ms),
                (-dt / (1e-3 * b.recover_ms)).exp(),
                side,
            )),
            _ => None,
        };
        let recovery = match clip.recovery_ms {
            Some(ms) if excess > 0.0 => {
                let r = dt / (1e-3 * ms);
                Some((r.min(1.0), (-r).exp()))
            }
            _ => None,
        };
        let state_cap = excess;
        let crossover = l.crossover.and_then(|c| Crossover::new(&c, os_rate));
        // The even part is 0 for an odd curve with the same device on both
        // halves and no blocking (one-sided).
        let same = |p: &ClipSide, q: &ClipSide| {
            p.headroom == q.headroom
                && p.knee == q.knee
                && p.conduct == q.conduct
                && p.onset == q.onset
                && p.conduct_from == q.conduct_from
        };
        // A pair's halves block alike: only a one-sided stage's blocking
        // makes even orders.
        let pair = blocking.is_some() && pos.conduct < 1.0 && neg.conduct < 1.0;
        let even = a.iter().skip(2).step_by(2).any(|&v| v != 0.0)
            || !same(&pp, &np)
            || (blocking.is_some() && !pair);
        let hpf = (dc_block && even).then(|| {
            let fc = DC_BLOCK_HZ.min(0.1 * os_rate);
            let k = (PI * fc / os_rate).tan();
            (1.0 / (1.0 + k), (k - 1.0) / (1.0 + k))
        });
        let mut core = Self {
            coef: a,
            top,
            pos,
            neg,
            gin: d,
            gout: 1.0 / n,
            amount: l.amount,
            blocking,
            recovery,
            state_cap,
            reach,
            crossover,
            hpf,
            os,
            peak: 0.0,
            followed: false,
            bound_g: 1.0,
            slope0: poly(&a, 0.0).1,
            settle_s: clip
                .blocking
                .as_ref()
                .map_or(0.0, |b| (5e-3 * b.recover_ms).min(MAX_SETTLE_S)),
            family: None,
            front: None,
            tilt: Vec::new(),
            #[cfg(target_arch = "x86_64")]
            tilt_lanes: None,
            crossover_only: d <= 1.0 && !wired,
            pair: false,
        };
        core.pair = core.blocking.is_some() && pos.conduct < 1.0 && neg.conduct < 1.0;
        if !core.crossover_only {
            core.tilt = core.tilt_filters(l, os_rate);
            #[cfg(target_arch = "x86_64")]
            {
                core.tilt_lanes = super::lanes::TiltLanes::select(&core.tilt);
            }
        }
        if !core.pair && core.blocking.is_some() {
            core.family = clip
                .blocking
                .as_ref()
                .and_then(|b| b.curves.as_ref())
                .and_then(|c| Family::new(c, dt))
                .map(Box::new);
        }
        if core.crossover_only {
            // `|E{X}| <= ‖e‖₁ max|X|`, through the down filter's L1 norm:
            // small, certified without a hold.
            let x = core.crossover.as_ref().map_or(0.0, |x| x.peak * x.l1);
            core.peak = x * core.os.as_ref().map_or(1.0, |o| o.down_l1) * (1.0 + 1e-9);
            return Ok(core);
        }
        // The hold (module docs, "Bound"): a clipped wave rings by Gibbs; a
        // curve inside its edge is smooth, and band-limiting it changes its
        // peak by at most what its distortion holds above the band.
        let hold = if d > 1.0 || wired {
            GIBBS
        } else {
            let x = core.crossover.as_ref().map_or(0.0, |x| x.peak * x.l1);
            1.0 + SMOOTH_HOLD + 2.0 * (a.iter().skip(2).map(|v| v.abs()).sum::<f64>() + x)
        };
        core.peak = core.certify(reach) * if core.os.is_some() { hold } else { 1.0 };
        Ok(core)
    }

    /// The layer's tilt on its distortion (module docs, "Tilt"): each
    /// tilted order's term through its own order's shelves at its
    /// harmonic's frequency, the orders whose filters are equal through one,
    /// and each set's `sup |D_g|` over the edge.
    fn tilt_filters(&self, l: &ChebyshevLayer, rate: f64) -> Vec<ClipTilt> {
        let Some(t) = l.tilt.as_ref() else {
            return Vec::new();
        };
        let mut sets: Vec<ClipTilt> = Vec::new();
        for k in (2..=self.top).filter(|&k| self.coef[k] != 0.0) {
            let Some(f) = TiltFilter::new(&t.order_shelves(k), k, rate) else {
                continue;
            };
            let even = self.hpf.is_some() && k.is_multiple_of(2);
            match sets.iter_mut().find(|g| g.even == even && g.filter == f) {
                Some(g) => g.coef[k] = self.coef[k],
                None => {
                    let mut coef = [0.0; LEN];
                    coef[k] = self.coef[k];
                    sets.push(ClipTilt {
                        filter: f,
                        even,
                        coef,
                        slope0: 0.0,
                        sup: 0.0,
                    });
                }
            }
        }
        for g in &mut sets {
            g.slope0 = poly(&g.coef, 0.0).1;
            g.sup = (0..=4096)
                .map(|i| {
                    let a = 2.0 * i as f64 / 4096.0 - 1.0;
                    g.distortion(a, &tilt_terms(a)).abs()
                })
                .fold(0.0f64, f64::max)
                * (1.0 + 1e-3);
        }
        sets
    }
}
