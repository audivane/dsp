//! "Start engine" / "Restart engine" / "Start the engine when I log in" on
//! Windows: the engine's per-user scheduled task (see
//! `audivane_platform::service`). The task is registered on first use,
//! running the supervisor next to the app.

use audivane_platform::service::{self, task};

/// Start the engine's task; returns a short description. Errors are plain
/// sentences.
pub fn start_engine() -> Result<String, String> {
    task::start(&task::default_supervisor()?)
}

/// The engine's own last error from its log, when it did not come up.
pub fn last_engine_error() -> Option<String> {
    service::last_logged_error()
}

/// Whether the engine starts at login (the task's logon trigger).
pub fn engine_at_login() -> Result<bool, String> {
    task::at_logon()
}

/// Turn the start at login on or off; it does not start or stop the engine.
pub fn set_engine_at_login(on: bool) -> Result<(), String> {
    task::set_at_logon(&task::default_supervisor()?, on)
}

/// Stop the engine and start it again through its task.
pub fn restart_engine() -> Result<String, String> {
    task::restart(&task::default_supervisor()?)
}
