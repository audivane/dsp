//! Audio sessions and routing on Windows: the platform-neutral half of the
//! Windows `control::graph` (the session watcher).
//!
//! On Linux the PipeWire graph watcher sees streams, our sinks and the
//! session default. On Windows the same facts come from the audio session
//! manager and the device enumerator, through a [`SessionBackend`]:
//!
//! - every render endpoint, with the two that are ours ("Audivane DSP" and
//!   "Audivane Direct", matched by [`EndpointMatch`]),
//! - every app session on those endpoints, grouped by process into one
//!   [`StreamFact`](crate::control::graph::StreamFact) each,
//! - the default endpoint for the console and multimedia roles.
//!
//! Routing:
//!
//! - System mode makes our DSP endpoint the default for both roles,
//!   snapshotting the previous defaults to a restore file first (as the
//!   Linux watcher does with `default-sink-restore.json`), and gives them
//!   back when system mode is left, our endpoint goes away, or the daemon
//!   stops. A file left by a crash is applied on the next start.
//! - Per-app routing sets the persisted default endpoint of an app
//!   (Windows keeps it per executable). Every executable we set is
//!   journaled with what it had before, and given back when no rule or
//!   explicit route wants it any more, when the mode changes, and at
//!   shutdown. Executables that are not running then are given back the
//!   next time one of their processes plays.
//! - Both mechanisms are undocumented Windows interfaces: the backend
//!   reports each as available or not, with the reason, and the service
//!   falls back to system mode when per-app routing is missing.
//!
//! Stream volumes and the volume guard work as on Linux, on the session's
//! simple volume (one level per session, no channel balance).
//!
//! Everything here is pure Rust over the backend trait, so the unit tests
//! drive it with a fake backend on Linux; the COM backend lives in
//! `control/graph/win`.

#![cfg_attr(not(windows), allow(dead_code))]

mod backend;
mod journal;
mod shared_format;
mod state;
mod watcher;

#[cfg(test)]
mod tests;

pub use backend::{
    Defaults, EndpointInfo, EndpointMatch, MixFormat, ROLES, Role, SessionBackend, SessionInfo,
    Wake,
};
pub use journal::{AppJournal, AppRoute, DefaultSnapshot};
pub use watcher::{SessionOptions, SessionWatcher};

/// The name the control plane's messages use for this watcher.
pub const WATCHER_NAME: &str = "Windows audio session watcher";
