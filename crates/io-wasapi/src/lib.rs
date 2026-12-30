//! WASAPI exclusive-mode output for Audivane DSP on Windows: what
//! `audivane-io-alsa` is on Linux.
//!
//! - `endpoint`: active render endpoints with a stable identity (the
//!   endpoint id, which survives reboots, plus the friendly name as a
//!   fallback and for display).
//! - `probe`: [`audivane_protocol::ipc::DeviceCapabilities`] from
//!   `IsFormatSupported` in exclusive mode.
//! - `output`: an event-driven exclusive stream (`WasapiOutput`,
//!   opened, played and dropped on the render thread) with the
//!   ratio-ladder open, the period alignment retry, allocation-free
//!   writes, DAC readings (delay and QPC time from `IAudioClock`) and
//!   device loss detection.
//! - `thread`: MMCSS "Pro Audio" for the render thread and the 1 ms
//!   system timer for the process.
//! - `render`: a small reference render loop over `WasapiOutput`,
//!   used by the examples and as the model for the engine's loop.
//! - `time`: QPC in nanoseconds, the clock DAC readings use.
//!
//! The wire formats, period arithmetic, ladder walk, DAC tracking, the
//! clock's coherent fit and error classes ([`wire`], [`tracker`],
//! [`clock_fit`], [`error`]) are pure and build on every platform; the
//! rest is Windows only.

pub mod clock_fit;
pub mod error;
pub mod tracker;
pub mod wire;

#[cfg(windows)]
mod com;
#[cfg(windows)]
pub mod endpoint;
#[cfg(windows)]
pub mod output;
#[cfg(windows)]
pub mod probe;
#[cfg(windows)]
pub mod render;
#[cfg(windows)]
pub mod thread;
#[cfg(windows)]
pub mod time;

pub use clock_fit::ClockFit;
pub use error::{Result, WasapiError};
pub use tracker::DacTracker;
pub use wire::{FORMAT_PREFERENCE, RatioOpen, WaveFormat, WireFormat, ratio_ladder, wire_format};

#[cfg(windows)]
pub use com::ComApartment;
#[cfg(windows)]
pub use endpoint::{
    Endpoint, EndpointIdentity, audivane_endpoint, audivane_sink, default_endpoint,
    endpoint_volume, list_endpoints, physical_output, resolve, resolve_identity, resolve_output,
};
#[cfg(windows)]
pub use output::{
    DacReading, EVENT_DROUGHT_MS, Event, NegotiatedParams, Wake, WasapiConfig, WasapiOutput,
};
#[cfg(windows)]
pub use probe::{probe, probe_free};
#[cfg(windows)]
pub use thread::{Mmcss, TimerResolution};
#[cfg(windows)]
pub use time::{qpc_now_ns, qpc_to_ns};
