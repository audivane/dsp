//! ε applied through the core's pieces: the cubic Hermite across each period.

use crate::time::adaptive::{Segment, Step};

/// The cubic Hermite from `from = (value, slope)` to `to` over `h`
/// seconds, at `t` (0 to `h`): its value and slope. The applied ε within a
/// period; a caller that cuts a period into several core calls takes each
/// call's end from here.
pub fn hermite(from: (f64, f64), to: (f64, f64), h: f64, t: f64) -> (f64, f64) {
    let u = (t / h).clamp(0.0, 1.0);
    let (u2, u3) = (u * u, u * u * u);
    let v = (2.0 * u3 - 3.0 * u2 + 1.0) * from.0
        + (u3 - 2.0 * u2 + u) * h * from.1
        + (-2.0 * u3 + 3.0 * u2) * to.0
        + (u3 - u2) * h * to.1;
    let d = ((6.0 * u2 - 6.0 * u) * from.0 + (-6.0 * u2 + 6.0 * u) * to.0) / h
        + (3.0 * u2 - 4.0 * u + 1.0) * from.1
        + (3.0 * u2 - 2.0 * u) * to.1;
    (v, d)
}

/// ε applied through the core's pieces: remembers ε and its slope at the
/// end of the last piece, so each period's piece starts where the last one
/// ended (C¹ across periods).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct EpsilonTrack {
    eps: f64,
    slope: f64,
    /// Core outputs per second (twice the follower's nominal rate).
    outputs_per_second: f64,
}

impl EpsilonTrack {
    pub fn new(outputs_per_second: f64) -> Self {
        Self {
            eps: 0.0,
            slope: 0.0,
            outputs_per_second,
        }
    }

    /// ε and dε/dt (per second) at the end of the last piece.
    pub fn state(&self) -> (f64, f64) {
        (self.eps, self.slope)
    }

    /// Restart at `eps` with zero slope (a reset; the step jumps under a
    /// fade).
    pub fn reset(&mut self, eps: f64) {
        self.eps = eps;
        self.slope = 0.0;
    }

    /// The piece for the coming call: the master's own segment `seg`
    /// (from the master envelope at step `start`, the step at the call's
    /// first output) with `1 + ε` applied, ε running from
    /// the last end to `to = (ε, dε/dt)`. The step is `v (1 + ε)` and its
    /// slope `v′ (1 + ε) + v ε′` at both ends. `None` (and nothing kept)
    /// when the step leaves the core's range; [`Segment::Jump`] is passed
    /// through with the end ε applied.
    pub fn piece(&mut self, seg: Segment, start: Step, to: (f64, f64)) -> Option<Segment> {
        let r = self.outputs_per_second;
        let (e0, e0d) = (self.eps, self.slope / r);
        let (e1, e1d) = (to.0, to.1 / r);
        let v0 = start.to_f64();
        let (v1, vs0, vs1) = match seg {
            Segment::Hold => (v0, 0.0, 0.0),
            Segment::Piece {
                slope0,
                end,
                slope1,
            } => (end.to_f64(), slope0, slope1),
            Segment::Jump(s) => {
                let end = Step::from_f64(s.to_f64() * (1.0 + e1))?;
                self.eps = e1;
                self.slope = 0.0;
                return Some(Segment::Jump(end));
            }
        };
        let end = Step::from_f64(v1 * (1.0 + e1))?;
        let slope0 = vs0 * (1.0 + e0) + v0 * e0d;
        let slope1 = vs1 * (1.0 + e1) + v1 * e1d;
        self.eps = e1;
        self.slope = to.1;
        Some(Segment::Piece {
            slope0,
            end,
            slope1,
        })
    }
}
