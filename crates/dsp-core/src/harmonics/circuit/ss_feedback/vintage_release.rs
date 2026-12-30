use super::step::{Frame, Point, Step};
use super::*;

#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RailRelease {
    BufferCutoff,
    Discharge,
    Slew,
    Positive,
}

// A resistive collector load has no mirror or buffer charge to clear.
// The ordinary damped predictor handles both rail transitions.
impl FeedbackAmp {
    pub(super) fn near_release_region(&self) -> bool {
        false
    }
    pub(super) fn rail_release(&self, _: f64, _: [f64; 2]) -> Option<RailRelease> {
        None
    }
    pub(super) fn release_at(
        _: &Point,
        _: f64,
        _: [f64; 2],
        _: &Step,
        _: f64,
    ) -> Option<RailRelease> {
        None
    }
    pub(super) fn predict_rail_release(
        &self,
        _: RailRelease,
        input: f64,
        rails: [f64; 2],
        frame: Frame,
        step: &Step,
        point: &Point,
    ) -> Voltages {
        self.predict_with::<true, false>(input, rails, frame, step, point, 0.0)
    }
}
