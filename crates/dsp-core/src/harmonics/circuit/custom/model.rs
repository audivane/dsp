//! The device adapter interface.
//!
//! # Adapter contract
//!
//! A nonlinear part is a [`Model`]: a stateless law plus a fixed layout.
//! The deck binds the model's terminals to nodes. The compiler gives each
//! part a contiguous block of ports, Jacobian couplings and state slots at
//! fixed offsets, so a tick never searches or allocates:
//!
//! * **Ports** ([`Model::ports`]): pairs of terminal indices `(from, to)`.
//!   The port voltage is `v(from) - v(to)` and the port current flows from
//!   `from` through the device into `to`. One to [`MAX_PORTS`] per part.
//! * **Couplings** ([`Model::couplings`]): the nonzero off-diagonal entries
//!   `(row, column)` of the part's own port Jacobian, local port indices.
//!   The diagonal is always present. Parts never couple to each other's
//!   ports: interaction goes through the linear network.
//! * **State** ([`Model::states`]): slots the core stores for the part
//!   (charge, flux, previous voltages). The core owns every slot, so a
//!   snapshot, a trial and a rollback are plain copies. [`Model::eval`]
//!   reads the committed slots; [`Model::commit`] advances them after the
//!   core accepts a point. The step and integrator arrive in [`StepCtx`],
//!   so a charge model discretises at the tick's own step (a half step on
//!   retry, backward Euler during the DC continuation).
//! * **Limiting** ([`Model::limit`]): after each Newton correction the
//!   part may pull its ports' new voltages back toward the old ones (SPICE
//!   junction limiting), so an exponential law is never evaluated far past
//!   its trust region. Convergence is still judged by the residual at the
//!   limited point. The default leaves the step alone.
//! * **Validation** ([`Model::valid`]): a cheap finite and bounds check of
//!   a trial point, run before any state is committed. Failing it discards
//!   the trial.
//! * **Rating** ([`Model::rating`]): an off-thread check at the settled
//!   operating point (dissipation, reverse voltage), naming what failed.
//! * **Internal nodes** ([`Model::internal_nodes`]): nodes the part adds
//!   beside its terminals. Local node indices number the terminals first,
//!   then the internal nodes, so a part with three terminals and one
//!   internal node calls it `3`. Ports, elements and DC paths may use
//!   them. Each counts against the deck's node limit and appears in
//!   diagnostics as `<part id>.<name>`.
//! * **Elements** ([`Model::elements`]): linear resistors, capacitors and
//!   inductors between local nodes, folded into the linear network as if
//!   the deck had them (capacitors and inductors count against the
//!   reactive limit). A part whose terminals touch nothing but device
//!   ports elsewhere (a transformer's plate) needs one, or the network
//!   matrix is singular there. Built off the audio thread.
//! * **DC paths** ([`Model::dc_paths`]): local node pairs the part joins
//!   at DC through its ports (a winding), for the gate's DC return check.
//!   Elements count by kind already: resistors and inductors conduct,
//!   capacitors do not.
//!
//! Every adapter is a type in [`super::parts`] that implements [`Model`]
//! and has an entry in the [`super::registry`], which binds the deck's
//! model token to the factory, the terminal order and the wiring rules.
//! The core, the bank and the gate do not change.

use crate::harmonics::circuit::solver::dk::{Elem, StepCtx};
use std::fmt::Debug;

/// Most ports one part may have.
pub const MAX_PORTS: usize = 4;
/// Most Jacobian couplings one part may have.
pub const MAX_COUPLINGS: usize = 8;

/// A nonlinear part's law and layout (module docs, "Adapter contract").
pub trait Model: Debug + Send + Sync {
    /// The letter the part's element ID starts with.
    fn letter(&self) -> char;
    /// The model name as it appears in a deck.
    fn name(&self) -> &'static str;
    /// Terminal names, in deck order.
    fn terminals(&self) -> &'static [&'static str];
    /// Ports as `(from, to)` terminal indices.
    fn ports(&self) -> &'static [(usize, usize)];
    /// Off-diagonal Jacobian entries `(row, column)`, local port indices.
    fn couplings(&self) -> &'static [(usize, usize)] {
        &[]
    }
    /// Names of the nodes the part adds, numbered after the terminals.
    fn internal_nodes(&self) -> &'static [&'static str] {
        &[]
    }
    /// Linear elements between local nodes. Off the audio thread.
    fn elements(&self) -> Vec<Elem> {
        Vec::new()
    }
    /// Local node pairs the part's ports join at DC.
    fn dc_paths(&self) -> &'static [(usize, usize)] {
        &[]
    }
    /// State slots.
    fn states(&self) -> usize {
        0
    }
    /// The perturbation scale of state slot `slot` for the admission
    /// gate's linearization (its typical magnitude, in its own unit).
    fn state_scale(&self, _slot: usize) -> f64 {
        1.0
    }
    /// The state before the DC continuation starts (all sources at zero).
    fn initial_state(&self, _state: &mut [f64]) {}
    /// Port currents into `i`, `di_r/dv_r` into `jd` and the couplings'
    /// slopes into `jo` in [`Self::couplings`] order. Real-time safe.
    fn eval(
        &self,
        ctx: StepCtx,
        v: &[f64],
        state: &[f64],
        i: &mut [f64],
        jd: &mut [f64],
        jo: &mut [f64],
    );
    /// Currents only (the residual check). Real-time safe.
    fn eval_currents(&self, ctx: StepCtx, v: &[f64], state: &[f64], i: &mut [f64]) {
        self.eval(
            ctx,
            v,
            state,
            i,
            &mut [0.0; MAX_PORTS],
            &mut [0.0; MAX_COUPLINGS],
        );
    }
    /// Pull a Newton correction from `old` to `new` port voltages back
    /// into the law's trust region (junction limiting). Real-time safe.
    fn limit(&self, _old: &[f64], _new: &mut [f64]) {}
    /// [`Self::limit`] does anything: decks without such a part run the
    /// solver without the limiting hook.
    fn limits(&self) -> bool {
        false
    }
    /// Advance the state to the accepted point. Real-time safe.
    fn commit(&self, _ctx: StepCtx, _v: &[f64], _i: &[f64], _state: &mut [f64]) {}
    /// A trial point is physical: finite and inside the model's bounds.
    /// Real-time safe.
    fn valid(&self, v: &[f64], i: &[f64], state: &[f64]) -> bool {
        v.iter()
            .chain(i)
            .chain(state)
            .all(|x| x.is_finite() && x.abs() < 1e4)
    }
    /// The settled operating point is inside the part's ratings.
    fn rating(&self, _v: &[f64], _i: &[f64], _state: &[f64]) -> Result<(), String> {
        Ok(())
    }
}
