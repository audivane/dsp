//! A load-following layer with the drive following the volume
//! ([`crate::harmonics::follow`]).
//!
//! The layer runs its core (envelopes, bias, DC blockers, filter states)
//! and emphasis as built, and at each drive `d` the follow sets what
//! [`LoadCore::build`] would build there: the emphasis's range
//! `U = min(max(‖g‖₁, 1), 1/d)` (the input scale `1/U` and the curve's end
//! `1/(d U)`), the curve's terms `b_k = C_k(d U) / C₁(d)` (times the
//! amount, without `κ`: in the layer's units) and the bias depth in the
//! core's units, `β / U`. Each ramps per sample while the offset moves;
//! the terms run in the same two forms as a sag/bias layer's
//! ([`crate::harmonics::layer::tube_dynamics::Terms`]: ramping, each amplitude before the
//! state; held, the built form), so a volume drop never lifts a filter's
//! tail. The direct gain `L` stays the reference's, and so does the bias
//! reach in the layer's units (the bound's grid builds each drive with
//! both). Held where it was built it is the built layer (to rounding: the
//! built core holds `b_k / κ` and scales by `κ` after).
//!
//! A layer with sag or bias is built as configured (its reach is the
//! reference's); one without at the drive the stage starts at, so its
//! closed-form tone holds there.

use super::{LoadCore, LoadState};
use crate::harmonics::layer::group::FollowRamp;
use crate::harmonics::layer::terms_ramp::TermsRamp;
use crate::harmonics::layer::tube_dynamics::DynamicsState;
use crate::harmonics::{HarmonicsError, LEN, harmonic_amplitudes, layer_amplitudes};
use crate::math::db::db_to_lin;
use audivane_protocol::{ChebyshevLayer, HARMONICS_ORDERS};

/// A load-following layer's follow (module docs).
#[derive(Clone, Debug)]
pub(crate) struct LoadFollow {
    /// Its signed levels at drive 0 and amount 1.
    raw: [f64; HARMONICS_ORDERS],
    amount: f64,
    /// `max(‖g‖₁, 1)`.
    l1: f64,
    /// The bias depth times the amount, in the layer's units.
    beta: f64,
    /// The reference's certified bias reach, in the layer's units.
    reach: f64,
    pub(crate) terms: TermsRamp,
    /// `[1/U, 1/(d U), β/U]` ramping with the terms (`1/U` the core-unit
    /// emphasis scale, `1/(d U) = 1/d_raised` the curve end).
    scal: FollowRamp,
    /// The bias clamp in the core's units now.
    clamp: (f64, f64),
    /// The drive it is held at and the one it was built at, dB.
    drive_db: f64,
    start_db: f64,
}

/// The layer at one drive (module docs).
struct AtDrive {
    a: [f64; LEN],
    scal: [f64; 3],
    clamp: (f64, f64),
}

impl LoadFollow {
    /// The layer at drive `drive_db` (`None` where the levels cancel the
    /// fundamental: refused in reach).
    fn at(&self, drive_db: f64) -> Option<AtDrive> {
        let d = db_to_lin(drive_db);
        let u = self.l1.min(1.0 / d);
        let d_raised = (d * u).min(1.0);
        let u = d_raised / d;
        let c1 = harmonic_amplitudes(self.raw, d)[1];
        if !c1.is_finite() || c1 == 0.0 {
            return None;
        }
        let h = harmonic_amplitudes(self.raw, d_raised);
        let mut a = [0.0; LEN];
        for (k, ak) in a.iter_mut().enumerate().skip(2) {
            *ak = h[k] / c1 * self.amount;
        }
        let r = self.reach / u;
        Some(AtDrive {
            a,
            scal: [1.0 / u, 1.0 / d_raised, self.beta / u],
            clamp: (r.min(0.0), r.max(0.0)),
        })
    }

    /// The bias `(depth, lo, hi)` it plays now, in the core's units now
    /// (where a ramp ends).
    pub(crate) fn bias(&self) -> (f64, f64, f64) {
        let [_, _, depth] = self.scal.v;
        (depth, self.clamp.0, self.clamp.1)
    }

    pub(crate) fn live_at(&self, i: usize) -> (f64, (f64, f64, f64)) {
        let [inv_u, _, depth] = self.scal.get(i);
        (inv_u, (depth, self.clamp.0, self.clamp.1))
    }

    /// The drive it plays now, linear (where a ramp ends): `d = (1/U) / (1/(d U))`.
    pub(crate) fn drive(&self) -> f64 {
        let [inv_u, end, _] = self.scal.v;
        inv_u / end
    }

    /// Whether it is held where the layer was built (its closed form holds).
    pub(crate) fn at_build(&self) -> bool {
        !self.terms.moving && self.drive_db == self.start_db
    }
}

impl LoadState {
    /// The core's state.
    pub(crate) fn core_mut(&mut self) -> &mut DynamicsState {
        &mut self.core
    }
}

impl LoadCore {
    /// The emphasis's range `U` now (the follow's when on).
    pub(crate) fn units(&self) -> f64 {
        match &self.follow {
            Some(f) => 1.0 / f.scal.v[0],
            None => self.u,
        }
    }

    /// The certified bias reach in the layer's units (signed, 0 without
    /// bias).
    pub(crate) fn layer_reach(&self) -> f64 {
        self.core.bias_reach() * self.u
    }

    /// The scale of each order's blocker state in its form now (1 without
    /// the follow, [`TermsRamp::forms`]).
    pub(crate) fn follow_forms(&self) -> [f64; LEN] {
        self.follow.as_ref().map_or([1.0; LEN], |f| f.terms.forms())
    }

    /// Turn the follow on: `layer` the configured layer, `terms` its
    /// filters on every order a drive can reach and `start_db` the drive
    /// the layer is built at (module docs). Held there until set.
    pub(crate) fn attach_follow(
        &mut self,
        layer: &ChebyshevLayer,
        terms: TermsRamp,
        start_db: f64,
    ) -> Result<(), HarmonicsError> {
        let mut full = layer.clone();
        full.drive_db = 0.0;
        full.amount = 1.0;
        full.sag = None;
        full.bias = None;
        full.load_law = None;
        let raw = layer_amplitudes(&full)?;
        let (depth, lo, hi) = self.core.bias_parts();
        let mut f = LoadFollow {
            raw,
            amount: layer.amount,
            l1: self.emphasis_l1(),
            beta: depth * self.u,
            reach: self.layer_reach(),
            terms,
            scal: FollowRamp::at([1.0 / self.u, self.end, depth]),
            clamp: (lo, hi),
            drive_db: start_db,
            start_db,
        };
        if let Some(at) = f.at(start_db) {
            f.terms.hold(&at.a);
        }
        self.follow = Some(Box::new(f));
        Ok(())
    }

    /// Move the follow to drive `drive_db`: held there with `settle`, else
    /// ramping over the next `n` samples. Real-time safe.
    pub(crate) fn follow_target(&mut self, drive_db: f64, n: usize, settle: bool) {
        let Some(f) = self.follow.as_deref_mut() else {
            return;
        };
        // Kept where it last was if the levels cancel the fundamental
        // (refused in reach).
        let Some(at) = f.at(drive_db) else {
            return;
        };
        if settle {
            f.terms.hold(&at.a);
            f.scal = FollowRamp::at(at.scal);
        } else {
            f.terms.toward(&at.a, n);
            f.scal.toward(at.scal, n);
        }
        f.clamp = at.clamp;
        f.drive_db = drive_db;
    }

    /// The ramp is over: held where it ended.
    pub(crate) fn follow_settle(&mut self, n: usize) {
        if let Some(f) = self.follow.as_deref_mut() {
            f.terms.settle(n);
            f.scal.settle(n);
        }
    }

    /// One sample with the follow at position `i` of its sub-block: the
    /// layer minus the dry signal, its direct gain the reference's.
    #[inline(always)]
    pub(crate) fn follow_tick(&self, f: &LoadFollow, st: &mut LoadState, xc: f64, i: usize) -> f64 {
        let d = self.follow_parts(f, st, xc, i);
        self.with_supply_gain(st, xc, d) + (self.linear - 1.0) * xc
    }

    #[inline(always)]
    pub(crate) fn distortion(&self, st: &mut LoadState, xc: f64, i: usize) -> f64 {
        let d = match &self.follow {
            Some(f) => self.follow_parts(f, st, xc, i),
            None => self.parts(st, xc),
        };
        self.with_supply_gain(st, xc, d)
    }

    #[inline(always)]
    fn follow_parts(&self, f: &LoadFollow, st: &mut LoadState, xc: f64, i: usize) -> f64 {
        let e = self.emphasize(st, xc);
        if f.terms.moving {
            let [inv_u, end, depth] = f.scal.get(i);
            let bias = (depth, f.clamp.0, f.clamp.1);
            let drive = inv_u / end;
            let sw = self.swing(st, xc, drive);
            let mut scratch = [[0.0; LEN]; 3];
            let t = f.terms.at(i, &mut scratch);
            let (core, s) = (&self.core, &mut st.core);
            let d = if f.terms.tilted {
                core.tick_parts_driven_terms::<true, false>(s, sw, e * inv_u, end, bias, &t)
            } else {
                core.tick_parts_driven_terms::<false, false>(s, sw, e * inv_u, end, bias, &t)
            };
            d + self.bass_distortion(st, xc, drive)
        } else {
            // Held: the values as they are, nothing per sample.
            let [inv_u, end, depth] = f.scal.v;
            let bias = (depth, f.clamp.0, f.clamp.1);
            let drive = inv_u / end;
            let sw = self.swing(st, xc, drive);
            let t = f.terms.held_terms();
            let (core, s) = (&self.core, &mut st.core);
            let d = if f.terms.tilted {
                core.tick_parts_driven_terms::<true, true>(s, sw, e * inv_u, end, bias, &t)
            } else {
                core.tick_parts_driven_terms::<false, false>(s, sw, e * inv_u, end, bias, &t)
            };
            d + self.bass_distortion(st, xc, drive)
        }
    }
}
