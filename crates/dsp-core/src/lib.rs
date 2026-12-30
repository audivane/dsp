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
//!
//! The browser build (`wasm32-unknown-unknown`, a target cfg, never a
//! feature) compiles only the isolated Harmonics stage and what it shares:
//! no threads, clock, pitch bridge, convolution or upsampling. Helpers
//! only the native chain calls are dead there.
#![cfg_attr(
    all(target_arch = "wasm32", target_os = "unknown"),
    allow(
        dead_code,
        reason = "the browser build compiles only the isolated Harmonics stage; native helpers are dead there"
    )
)]
// The WASI worker futex arm (`chain/workers.rs`) uses the still-unstable
// `memory_atomic_wait32` / `memory_atomic_notify` intrinsics; the full engine
// builds for `wasm32-wasip1-threads` on pinned nightly. `wasm32-unknown-unknown`
// (the I1 Harmonics artifact) does not take this arm and stays on stable.
#![cfg_attr(
    all(target_family = "wasm", target_os = "wasi", target_feature = "atomics"),
    feature(stdarch_wasm_atomic_wait)
)]

#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
pub mod chain;
// The browser build (`wasm32-unknown-unknown`) compiles the isolated
// Harmonics stage only: see `chain/browser.rs`.
#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
#[path = "chain/browser.rs"]
pub mod chain;
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
pub mod convolution;
#[cfg(all(
    feature = "coupled-fit",
    any(not(target_family = "wasm"), target_os = "wasi")
))]
pub mod coupled_fit;
pub mod eq;
pub mod harmonics;
#[cfg(test)]
extern crate self as audivane_dsp_core;

pub mod level;
pub mod math;
pub mod output;
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
pub mod stems;
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
pub mod stereo;
#[doc(hidden)]
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
pub mod test_support;
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
pub mod time;
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
pub mod upsampling;

// The integration tests' worker gates, shared with the unit tests.
#[cfg(test)]
#[path = "../../../test-support/worker_gate.rs"]
mod worker_gate;

pub use rustfft::num_complex::Complex64;

/// Shared denormal flush threshold: `2^-100` (about -602 dBFS).
///
/// Recursive filter states below this magnitude snap to exact zero
/// instead of decaying into IEEE 754 subnormals. Modules keep a local
/// alias under their existing name (`FLUSH_BELOW`, `FLUSH`,
/// `DC_FLUSH_BELOW`) so use sites and encapsulation are unchanged;
/// this is the single literal definition. Crate-private: the audio
/// runtime and downstream crates see no new item.
pub(crate) const FLUSH_BELOW_2_POW_MINUS_100: f64 = 7.888_609_052_210_118e-31;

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
