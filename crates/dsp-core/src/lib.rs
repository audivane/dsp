//! Pure DSP for Audivane DSP.
//!
//! Conventions (every module follows these):
//! - Samples are `f64`, nominal full scale is [-1.0, 1.0).
//! - Buffers are **planar**: `&mut [&mut [f64]]` is one slice per channel, all
//!   the same length.
//! - Constructors may allocate. `process`/`reset` must **never** allocate,
//!   lock, or do I/O: they run on the real-time audio thread.
//! - Any `process` call may pass fewer frames than `max_block` given at
//!   construction (including 0). Passing more is a caller bug and may panic.
//! - Latency is always reported in frames at the stage's *output* rate.

pub mod chain;
pub mod convolution;
pub mod eq;
pub mod harmonics;
#[cfg(test)]
extern crate self as audivane_dsp_core;

pub mod level;
pub mod math;
pub mod output;
pub mod stereo;
#[doc(hidden)]
pub mod test_support;
pub mod time;
pub mod upsampling;

// The integration tests' worker gates, shared with the unit tests.
#[cfg(test)]
#[path = "../../../test-support/worker_gate.rs"]
mod worker_gate;

pub use rustfft::num_complex::Complex64;

/// A same-rate, in-place processing stage.
pub trait Stage: Send {
    /// Process every channel in place. All slices have the same length,
    /// which is <= the `max_block` the stage was built with.
    fn process(&mut self, chans: &mut [&mut [f64]]);

    /// Added delay in frames.
    fn latency_frames(&self) -> usize {
        0
    }

    /// Clear all internal state (filter memories, overlap buffers).
    fn reset(&mut self);
}
