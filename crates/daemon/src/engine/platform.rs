//! The output driver the engine runs on this OS ([`PlatformDriver`]), and
//! the waker, bypass notifier and sink volume port types that come with it.
//!
//! - Linux: `audivane-io-pw`'s driver (PipeWire sinks paced by the ALSA DAC).
//! - Windows: `audivane-io-win`'s driver (the Audivane endpoints paced by
//!   the WASAPI exclusive DAC).
//! - wasm (`target_os = "wasi"`): the same driver over the browser output
//!   ring (`audivane-io-web`'s `WebSystem`).
//! - Elsewhere: no driver. [`DriverHandle::spawn`] fails, so
//!   `RealEngine::start` fails and the daemon runs its waiting engine.

pub(crate) use audivane_io_core::driver::{
    DriverBypassNotify, DriverHandle, DriverSinkVolume, DriverWake,
};

#[cfg(target_os = "linux")]
pub(crate) type PlatformDriver = audivane_io_pw::EngineDriverHandle;
#[cfg(windows)]
pub(crate) type PlatformDriver = audivane_io_win::WinDriverHandle;
#[cfg(target_os = "wasi")]
pub(crate) type PlatformDriver = audivane_io_win::Driver<audivane_io_web::WebSystem>;
#[cfg(not(any(target_os = "linux", windows, target_os = "wasi")))]
pub(crate) type PlatformDriver = audivane_io_core::driver::UnsupportedDriver;

/// Whether this OS has an output driver: without one the daemon runs the
/// waiting engine ([`super::waiting::NO_ENGINE_TEXT`]).
pub const HAS_OUTPUT_DRIVER: bool = cfg!(any(target_os = "linux", windows, target_os = "wasi"));

pub(crate) type DriverWaker = <PlatformDriver as DriverHandle>::Waker;
pub(crate) type SinkVolumePort = <PlatformDriver as DriverHandle>::SinkVolumePort;
