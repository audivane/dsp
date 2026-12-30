//! Dual-sink PipeWire driver (`Audivane DSP` + `Audivane Direct`) paced by a
//! single ALSA `hw:` DAC clock, with PipeWire `settings` metadata rate
//! following and off-RT device lifecycle / chain negotiation.

const PW_STREAM_DRIVER_PRIORITY: &str = "300000";
const PW_DSP_SESSION_PRIORITY: &str = "2000";
const PW_DIRECT_SESSION_PRIORITY: &str = "1900";
const PW_DAC_GROUP: &str = "audivane-dac";
const FADE_MS: usize = 25;
/// The fade that ends the stream-end flush: over its last frames, or
/// sooner when a new stream or a device release arrives during it.
const DRAIN_CUT_MS: usize = 5;

mod config;
mod control;
mod device;
mod handle;
mod messages;
mod pcm;
mod pw {
    pub(super) mod r#loop;
    pub(super) mod registry;
    pub(super) mod session;
}
mod rt;
mod state;
#[cfg(feature = "pipewire-test-faults")]
mod test_faults;

#[cfg(test)]
mod tests;

pub use audivane_io_alsa::device_present;
pub use audivane_io_core::driver::*;
pub use audivane_protocol::scaled_quantum;
pub use config::*;
pub use control::*;
pub(crate) use device::*;
pub use handle::*;
pub(crate) use messages::*;
pub(crate) use pcm::*;
pub use pw::registry::MEASURE_CARRIER_NODE;
pub(crate) use rt::*;
pub use state::*;
