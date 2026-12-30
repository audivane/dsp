//! Process lifecycle: turning the OS's stop requests into the daemon's
//! shutdown latch, and restarting the daemon in place.
//!
//! - Linux: SIGTERM/SIGINT through a self-pipe; restart with `exec`.
//! - Windows: a console control handler (Ctrl+C, Ctrl+Break, console close,
//!   logoff, shutdown) and a hidden window for `WM_ENDSESSION`, so a
//!   console-less daemon also stops cleanly at logoff; restart spawns the
//!   same program with the same arguments and exits.
//!
//! [`finished`] tells a waiting end-of-session handler that teardown is done,
//! so Windows does not end the process halfway through it.

use crate::control::ShutdownFlag;
use std::sync::Arc;

#[cfg(unix)]
#[path = "lifecycle/unix.rs"]
mod imp;
#[cfg(target_os = "wasi")]
#[path = "lifecycle/wasi.rs"]
mod imp;
#[cfg(windows)]
#[path = "lifecycle/windows.rs"]
mod imp;

/// Request `shutdown` when the OS asks the process to stop.
pub fn install_shutdown_handlers(shutdown: Arc<ShutdownFlag>) -> std::io::Result<()> {
    imp::install_shutdown_handlers(shutdown)
}

/// Run a fresh copy of the daemon with the same arguments. The socket and
/// the config have been released and flushed by `Daemon::shutdown`. On
/// Linux this replaces the process and returns only on failure; on Windows
/// it starts the copy and returns, and the caller exits.
pub fn restart_self() -> anyhow::Result<()> {
    imp::restart_self()
}

/// Teardown is done: an end-of-session handler that waits for it may let
/// the OS end the process now.
pub fn finished() {
    imp::finished();
}
