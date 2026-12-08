//! The Windows engine driver: what `audivane-io-pw` is on Linux.
//!
//! An audio thread wakes on the DAC (WASAPI exclusive, event driven),
//! consumes the two virtual endpoints ("Audivane DSP" and "Audivane
//! Direct") through [`endpoint::EndpointBackend`], runs the engine's
//! processor and writes exactly one period to the device. A control thread
//! makes the open decisions and runs the engine's chain negotiation. See
//! `rt` and `control` for the details.
//!
//! - [`endpoint`]: the endpoint seam, shaped on the kernel driver's
//!   one-exchange-per-period contract.
//! - [`soft`]: software endpoints (rings) for tests and development;
//!   [`feed`] plays a client's audio into them over a
//!   local socket (a test tool, not the control protocol).
//! - [`hold`]: keeps the DSP endpoint playing for a measurement.
//! - [`tap`]: copies the DAC's bytes to a file (bit-perfect checks).
//! - [`Driver`]: the engine's [`audivane_io_core::driver::DriverHandle`],
//!   generic over the platform ([`system::DacSystem`]);
//!   [`WinDriverHandle`] is the WASAPI one.
//! - `vs`: varispeed on the audio thread (a carry topped up by the
//!   period's exchange, the stage pulling from it).
//!
//! Production uses the kernel driver on Windows.

pub mod endpoint;
pub mod feed;
pub mod hold;
pub mod soft;
pub mod system;
pub mod tap;

mod control;
mod driver;
mod rt;
mod shared;
mod stats;
mod vs;

#[cfg(windows)]
mod endpoint_volume;
#[cfg(windows)]
mod kernel;
#[cfg(windows)]
mod wasapi;

#[cfg(test)]
mod tests;

pub use driver::{BypassNotifier, Driver, SinkVolumePort, Waker};
pub use hold::DspHold;

#[cfg(windows)]
pub use wasapi::{WasapiDac, WasapiSystem, WinEvent};

/// The Windows driver handle the daemon runs.
#[cfg(windows)]
pub type WinDriverHandle = Driver<WasapiSystem>;

#[cfg(windows)]
pub fn soft_endpoints_enabled() -> bool {
    std::env::var_os("AUDIVANE_SOFT_ENDPOINTS").is_some_and(|v| v == "1")
}

#[cfg(windows)]
pub fn set_endpoint_idle_rate(rate: u32) {
    kernel::IDLE_RATE.store(rate, std::sync::atomic::Ordering::Relaxed);
    if soft_endpoints_enabled() {
        soft::SoftCore::global().set_idle_rate(rate);
    }
}
