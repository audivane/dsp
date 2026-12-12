//! Drift tracking for a follower DAC.
//!
//! A follower DAC runs on its own crystal. Its stage resamples the source
//! with the step `Δ = s · (1 + ε)`, where `s` is the master's speed and ε
//! the follower's clock error relative to the master. This module works ε
//! out from the two devices' positions, in four pieces:
//!
//! - [`PositionMap`]: which source position each device frame carries,
//!   recorded at each period start and interpolated in between.
//! - [`PhaseDetector`]: the master's and the follower's playback positions
//!   in source frames, from `(frames written, delay, timestamp)` readings
//!   ([`Reading`]), the master's moved to the follower's instant at the
//!   nominal rate. Their difference is the phase error.
//! - [`DriftLoop`]: a type-2 loop. The plant is an integrator
//!   (`de/dt = −g (δ + ε)`, `g` the source rate in frames per second, δ
//!   the follower's clock offset). The controller is a PI behind a cascade
//!   of identical one-pole low-passes, all scaled to one bandwidth `b`.
//!   `b` starts wide (acquisition) and narrows hyperbolically to the
//!   tracking bandwidth (`d ln b / dt = −2π k b`, the gear). The continuous
//!   system is propagated exactly over each update interval, so ε and its
//!   slope are known at the end of the coming period. Errors beyond a
//!   threshold are not slewed: the follower skips (or repeats) whole source
//!   frames while muted, and the loop keeps its rate state.
//! - **Placement.** A loop whose rate state is good (it locked before, or
//!   was seeded with a remembered rate) does not acquire again after a
//!   phase jump (the master's stream restarted, a skip from lock). It
//!   averages the readings robustly (their interquartile mean), skips by it
//!   as soon as the follower is then within the placement floor with
//!   confidence, and is heard at once, the loop correcting the residual
//!   while audible. It mutes again only when the error is outside the
//!   floor.
//! - [`EpsilonTrack`]: ε applied through the core's C¹ pieces
//!   ([`Segment::Piece`](crate::time::adaptive::Segment::Piece)): each period is one cubic Hermite of the step from
//!   the previous end (value and slope) to the loop's end values, combined
//!   with the master's own envelope segment.
//!
//! [`RateEstimator`] gives an open-loop rate estimate (a least-squares slope
//! of the raw phase, the error plus the integrated correction) for status
//! and as a check on the loop's own rate state.
//!
//! **Real time.** Everything here is fixed-size: `new` may run anywhere,
//! and every other call is allocation-free, lock-free and bounded. The
//! offline simulation is in [`sim`] (it allocates; not for the audio path).

mod bias;
mod config;
mod control;
mod detector;
mod epsilon;
mod position;
mod rate;

pub mod readings;
pub mod sim;

pub use bias::{BIAS_FIT_S, BiasTracker};
pub use config::{Correction, LoopConfig, LoopError};
pub use control::{DriftLoop, lower_gamma_p};
pub use detector::PhaseDetector;
pub use epsilon::{EpsilonTrack, hermite};
pub use position::{PositionMap, Reading};
pub use rate::RateEstimator;

/// ε is clamped to ±this (the master speed is capped at `2 / (1 +
/// EPS_MAX)` while followers play).
pub const EPS_MAX: f64 = 2e-3;
/// Entries a [`PositionMap`] keeps (two per period: enough for any device
/// buffer of up to half this many periods).
pub const MAP_LEN: usize = 64;
/// Most low-pass poles in a [`DriftLoop`].
pub const MAX_POLES: usize = 16;
/// Readings a [`RateEstimator`] keeps.
pub const RATE_LEN: usize = 512;
/// Readings a placement looks at, at most (the newest).
pub const PLACE_LEN: usize = 64;
/// How far ahead of the loop's delay a placed follower's error is
/// predicted, seconds (its fade and a margin): a drift mutes it before it
/// crosses the floor at the device.
const PLACE_AHEAD_S: f64 = 0.1;
/// A loop seeded at the nominal rate jumps to the readings' slope this
/// many times at most: once the slope is known within `NOMINAL_SE` (rate
/// units; or the readings held are full) and stands `NOMINAL_SIGMAS`
/// standard errors clear of zero. (When it is known, not when it first
/// looks clear: that is when noise has pushed it out, and it overshoots.)
const NOMINAL_JUMPS: u32 = 3;
/// What a first start (a pair never seen) is heard within until its rate
/// is taken and its error is within the placement floor (or its loop has
/// locked), seconds: ±100 ppm stays inside it until then.
const FIRST_FLOOR_S: f64 = 0.25e-3;
const NOMINAL_SE: f64 = 12.5e-6;
/// The least span of a full set of readings that tells the slope without
/// [`NOMINAL_SE`], seconds.
const NOMINAL_SPAN_S: f64 = 0.5;
const NOMINAL_SIGMAS: f64 = 3.0;
/// One source frame in the 64.64 fixed point of [`PositionMap`].
pub const FRAME: i128 = 1 << 64;
const FRAME_F: f64 = 18_446_744_073_709_551_616.0;
