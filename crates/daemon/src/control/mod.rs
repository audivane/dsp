//! Control plane: IPC server, config persistence, PipeWire routing, MPRIS and
//! the status/passthrough logic.
//!
//! The engine (ALSA + PipeWire driver + DSP) is reached only through
//! [`crate::api::Engine`], so everything here is testable with a mock.

pub mod ab_measure;
pub mod ab_side;
pub mod calibration;
pub mod config;
pub mod conv_response;
pub mod cpu_budget;
pub mod daemon;
pub mod device_identity;
pub mod follower_chain;
#[cfg(target_os = "linux")]
pub mod graph;
#[cfg(windows)]
#[path = "graph/windows.rs"]
pub mod graph;
#[cfg(not(any(target_os = "linux", windows)))]
#[path = "graph/unsupported.rs"]
pub mod graph;
pub mod hardware_volume;
mod id;
pub mod ipc;
pub mod measure;
pub mod media_session;
#[cfg(target_os = "linux")]
pub mod mpris;
#[cfg(windows)]
#[path = "mpris/windows.rs"]
pub mod mpris;
#[cfg(target_os = "wasi")]
#[path = "mpris/wasi.rs"]
pub mod mpris;
#[cfg(not(any(target_os = "linux", windows, target_os = "wasi")))]
#[path = "mpris/unsupported.rs"]
pub mod mpris;
pub mod overload;
pub mod passthrough;
pub mod persist;
pub mod player_source;
#[cfg_attr(target_os = "wasi", allow(dead_code))]
pub mod players;
pub mod presets;
pub mod service;
pub mod sessions;
pub mod stream_level;
pub mod uploads;
pub mod volume_guard;

pub use daemon::{Daemon, DaemonOptions};
pub use service::{Dispatch, Service, ShutdownFlag};
