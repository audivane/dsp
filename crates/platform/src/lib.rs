//! The small per-OS layer that the daemon, `avdsp` and the desktop app share:
//! where files live ([`paths`]), the local socket they talk over
//! ([`transport`]), how the engine runs in the background ([`service`]),
//! and on Windows the app's start at login (`autostart`) and what the
//! installer sets up for the user ([`install`]).
//!
//! Both platforms use AF_UNIX stream sockets (Windows has them since
//! Windows 10 1803), so the newline-delimited JSON protocol, its limits and
//! the socket semantics the code relies on (a cloned handle read on one
//! thread and written on another, `shutdown` to wake a blocked reader,
//! read and write timeouts, non-blocking accept) are the same everywhere.

#[cfg(windows)]
pub mod autostart;
pub mod install;
pub mod paths;
#[cfg(windows)]
mod registry;
pub mod service;
pub mod transport;
