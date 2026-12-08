//! The hardware-free half of the output driver: the engine's audio
//! processor trait, the device lifecycle and ratio decisions, graph rate
//! arbitration and caps, varispeed scheduling, the period planner and
//! prefill carry, the driver configuration and snapshot, and the output
//! open plan. No ALSA, PipeWire or D-Bus: the platform backends
//! (`audivane-io-alsa`, `audivane-io-pw`) build on it and re-export it.

pub mod driver;
pub mod identity;
pub mod lifecycle;
pub mod output_plan;
pub mod pack;
pub mod rate_arbiter;
pub mod rate_caps;
pub mod sink_volume;
pub mod varispeed_loop;
pub mod varispeed_rt;
pub mod varispeed_sched;
