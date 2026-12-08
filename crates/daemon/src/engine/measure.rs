//! Measurement playback, the audio-thread half: a WAV file played straight
//! to chosen output channels, other streams muted, the DACs kept awake by
//! a little noise (`measure_play`, `docs/control-plane.md` "Measurement").
//!
//! ```text
//!  source ─► mute (others) ─► tee ─► align ─► [active: file] ─► chain ─► [bypass: file] ─► DAC
//!                              │                                                 (master)
//!                              └─► follower: queue ─► [file] ─► stage ─► chain ─► DAC
//!                                                                  └─ bypass: tap ──┘
//! ```
//!
//! - **One timeline.** The master picks the source frame the file starts
//!   at (`s0`, the tee's source index) when it arms, a lead-in ahead. Every
//!   device plays file frame `k` where its path carries source frame
//!   `s0 + k`: the alignment, each follower's trim, lag and drift loop apply,
//!   as they do to music.
//! - **Injection points.** `active`: the master's chain input (after the
//!   alignment delay) and each follower's stage input, so the file runs
//!   through every stage. `bypass`: after the master's chain, at its output
//!   rate, with its digital volume (limiter and quantizer skipped: at unity
//!   the file's samples are exact); on a follower at the stage input
//!   (drift-corrected), its stage output taken around the chain with the
//!   follower's volume (x1 only: the stage runs at the graph rate).
//! - A routed channel carries only the file (and the keepalive) between a
//!   10 ms crossfade in at the lead-in's start and one out after the file's
//!   end; the source stays on the others, muted by the master before the tee
//!   when `mute_others`. `active` plays the keepalive after the chain instead
//!   ([`PostKeepalive`]): a low-pass chain would take it down.
//! - **Continuity.** Each device's DAC readings (its position, written minus
//!   the queue, at the reading's `CLOCK_MONOTONIC_RAW` time) go into a buffer
//!   built with the job ([`Readings`]); the control side fits them after the
//!   run and reports a step in the timeline. A chain swap (or, `active`, a
//!   late channel worker) while the run plays on a device faults it.
//! - **Never loud.** What the measurement adds is clamped at [`CEILING`] (the
//!   file, the keepalive and the live resampler's overshoot), and so is a
//!   device's whole output while the measurement runs there (lead-in through
//!   drain), whatever the chain's limiter does.
//! - **The end.** A device is `done` once its DAC has played the last frame
//!   the measurement touched: the injection's end (`fed`), the processing
//!   after it (a resampler's tail, the chain's) and the device queue. The
//!   master lifts the mute only on `release`, which the control side sets once
//!   every device is done (or gave up).
//!
//! **Real time.** The job (its buffers, at each device's injection rate) is
//! built on the control side and handed over through a [`MeasureSlot`],
//! lock-free: the audio thread takes the posted box and hands its old one back
//! through an outbox, which the control side frees
//! ([`MeasureSlot::reclaim`]); nothing is freed or allocated on the audio
//! thread. Per block the work is a copy and a few multiplications per frame.

mod follower;
mod guard;
mod inject;
mod job;
mod master;
mod params;
mod slot;

/// Frames one block may carry for the master's scratch (the tee's).
pub const MAX_BLOCK: usize = super::tee::MAX_BLOCK_FRAMES;

pub use follower::FollowerMeasure;
pub(crate) use guard::{ArmGuard, Revision, RevisionChange};
pub use inject::{Injector, PostKeepalive};
pub use job::{MeasureDevice, MeasureFault, MeasureJob, READING_INTERVAL_NS, Readings};
pub use master::{BlockCtx, MasterMeasure};
pub use params::{CEILING, MUTE_RAMP_MS, STOP_FADE_MS, XFADE_MS};
pub use slot::{MeasureSlot, NO_DEVICE};

#[cfg(test)]
#[path = "measure_tests.rs"]
mod processor_tests;
