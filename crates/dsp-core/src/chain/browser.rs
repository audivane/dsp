//! The browser build's `chain` (`wasm32-unknown-unknown`): only what the
//! isolated Harmonics stage shares with the native chain. The full chain
//! (convolution, upsampling, pitch, limiter, dither) is not compiled
//! there. The worker types type-check the stage's inline lanes; no pool is
//! ever spawned or attached in the browser.

#[path = "channels.rs"]
mod channels;
pub use channels::MAX_CHANNELS;

#[path = "workers.rs"]
pub mod workers;

#[path = "tap.rs"]
#[allow(
    dead_code,
    reason = "only touched_vec is used; the tap itself belongs to the native pipeline"
)]
mod tap;
pub use tap::touched_vec;
