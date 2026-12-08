//! PipeWire driver `Audio/Sink` node paced by an ALSA hardware DAC clock.
//!
//! Linux only; the crate is empty elsewhere.

#![cfg(target_os = "linux")]

pub mod clock;
pub mod engine_driver;
pub mod error;
pub mod metadata;
pub mod reconnect;
pub mod rt_context;
mod rt_overload;
pub mod sink_volume;

// The hardware-free half lives in `audivane-io-core`; re-exported under the
// old paths.
pub use audivane_io_core::{
    lifecycle, rate_arbiter, rate_caps, varispeed_loop, varispeed_rt, varispeed_sched,
};

pub use engine_driver::{
    BypassNotifier, DriverGapCounters, DriverWaker, DspLanding, EngineAudioProcessor,
    EngineDriverConfig, EngineDriverHandle, EngineDriverSnapshot, MEASURE_CARRIER_NODE,
    NegotiatedChain, RatioNegotiator, ReleaseHook, ReleaseKind, SinkVolumePort, device_present,
    predicted_dsp_landing, predicted_dsp_landings, scaled_quantum, waiting_text,
};
pub use error::{PwError, Result};
pub use lifecycle::{
    BypassHeld, BypassLeg, BypassMiss, BypassNote, DesiredDspConfig, RatePairMask,
};
pub use sink_volume::{SinkVolumeRequest, SinkVolumeView};

// Research harness only (`classab-research`). At the end of the file so the
// production code's line numbers, and so the default build, do not change.
#[cfg(feature = "classab-research")]
#[doc(hidden)]
pub use rt_overload::research::ResearchAudioThreadGuard;
