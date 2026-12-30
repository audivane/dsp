//! A wired clip on a fitted chassis supply, as the chassis renders it
//! without the general loop's lookups ([`crate::harmonics::chassis`]).
//!
//! Its plate draw reads only the clip's input and the load current's
//! filter history ([`ClipCore::front_step`]), never the rail, the curve or
//! the output. A private copy of that history gives the same draws, so
//! the chassis can find a block's whole envelope before rendering it.

use super::{ClipCore, ClipState};
use crate::harmonics::layer::LayerKind;
use crate::harmonics::layer::group::Group;
use crate::harmonics::layer::load::EMPHASIS_STATES;
use crate::harmonics::output_stage::OutputFilter;

/// One channel's load current history, for a draw prediction.
pub(in crate::harmonics) type CurrentHistory = [f64; EMPHASIS_STATES];

/// A full-input clip on time (no oversampling) at a fixed drive whose
/// plate detector reads its load current.
pub(in crate::harmonics) struct WiredClip<'a> {
    core: &'a ClipCore,
    current: &'a OutputFilter,
    flat_reference: bool,
}

impl ClipCore {
    /// The core as the chassis renders it this way (`None`: any other
    /// shape, which keeps the general loop).
    pub(in crate::harmonics) fn wired(&self) -> Option<WiredClip<'_>> {
        if self.crossover_only || self.followed || self.os.is_some() {
            return None;
        }
        let front = self.front.as_deref()?;
        front.dynamics.as_ref()?;
        Some(WiredClip {
            core: self,
            current: front.current.as_deref()?,
            flat_reference: front.flat_reference,
        })
    }
}

impl Group<ClipCore> {
    /// The lone core and both channels' states of a stereo group with no
    /// drive follow.
    pub(in crate::harmonics) fn wired_stereo(
        &mut self,
    ) -> Option<(WiredClip<'_>, [&mut ClipState; 2])> {
        if !self.gains.is_empty() || self.channels != 2 {
            return None;
        }
        let [core] = &self.cores[..] else {
            return None;
        };
        let [left, right] = &mut self.states[..] else {
            return None;
        };
        Some((core.wired()?, [left, right]))
    }

    /// Whether [`Self::wired_stereo`] finds its shape.
    pub(in crate::harmonics) fn is_wired_stereo(&self) -> bool {
        self.gains.is_empty()
            && self.channels == 2
            && self.states.len() == 2
            && matches!(&self.cores[..], [core] if core.wired().is_some())
    }
}

impl ClipState {
    /// The load current filter's history.
    #[inline]
    pub(in crate::harmonics) fn current_history(&self) -> CurrentHistory {
        self.cur
    }
}

impl WiredClip<'_> {
    /// A copy of the core, for a worker's replica of one channel (off the
    /// audio thread: it allocates).
    pub(in crate::harmonics) fn to_core(&self) -> ClipCore {
        self.core.clone()
    }

    /// The chassis demand of input `xc` from the private current history
    /// `cur`: the plate draw [`ClipCore::front_step`] takes at unity follow
    /// gain (`gin * 1`, exact), summed from zero over its one frame
    /// (`DynamicsState::chassis_demand`).
    #[inline(always)]
    pub(in crate::harmonics) fn predict_demand(&self, cur: &mut CurrentHistory, xc: f64) -> f64 {
        let c = self.current;
        let plate = (self.core.gin * c.tick(&mut cur[..c.stride()], xc).abs()).min(1.0);
        0.0 + plate
    }

    /// The flush [`LayerKind::end_block`] gives the current history.
    #[inline]
    pub(in crate::harmonics) fn flush_prediction(&self, cur: &mut CurrentHistory) {
        if self.flat_reference {
            self.current.flush(&mut cur[..self.current.stride()]);
        }
    }

    /// One frame of the clip on chassis envelope `envelope` for its input
    /// `xc`: the group's sum (`0 + tick`, as [`Group::run`] steps one
    /// sample) and the channel's chassis demand.
    #[inline(always)]
    pub(in crate::harmonics) fn tick(
        &self,
        st: &mut ClipState,
        envelope: f64,
        xc: f64,
    ) -> (f64, f64) {
        st.env.start_chassis_sample(envelope);
        let y = 0.0 + self.core.tick(st, xc);
        (y, st.env.chassis_demand())
    }

    /// End of a block on one channel ([`Group::end_block`]).
    #[inline]
    pub(in crate::harmonics) fn end_block(&self, st: &mut ClipState) {
        self.core.end_block(st);
    }
}
