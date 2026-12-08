//! The platform-neutral parts of the engine driver: the audio processor
//! trait, the configuration and callback types, the period planner and
//! prefill carry, the snapshot telemetry, and the [`DriverHandle`] seam the
//! engine drives a platform driver through.

mod config;
mod handle;
mod pcm;
mod processor;
mod state;

pub use config::*;
pub use handle::*;
pub use pcm::*;
pub use processor::*;
pub use state::*;
