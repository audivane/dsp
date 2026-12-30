//! The hardware-free half of the output driver: the engine's audio
//! processor trait, the device lifecycle and ratio decisions, graph rate
//! arbitration and caps, varispeed scheduling, the period planner and
//! prefill carry, the driver configuration and snapshot, and the output
//! open plan. No ALSA, PipeWire or D-Bus: the platform backends
//! (`audivane-io-alsa`, `audivane-io-pw`) build on it and re-export it.

/// The platform-neutral parts of the engine driver: the audio processor
/// trait, the configuration and callback types, the period planner and
/// prefill carry, the snapshot telemetry, and the `DriverHandle` seam the
/// engine drives a platform driver through.
pub mod driver {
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
}
pub mod event_stash;
pub mod identity;
pub mod lifecycle;
pub mod output_plan;
pub mod pack;
pub mod rate_arbiter;
pub mod rate_caps;
pub mod sink_volume;
pub mod varispeed {
    pub mod r#loop;
    pub mod rt;
    pub mod sched;
}
