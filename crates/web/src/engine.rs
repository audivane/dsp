//! Starting the engine and its start at login, through the app library's
//! service helpers (the systemd user unit on Linux, the scheduled task on
//! Windows).

#[cfg(any(target_os = "linux", windows))]
pub use audivane_dsp_ui::systemd::{
    engine_at_login, last_engine_error, restart_engine, set_engine_at_login, start_engine,
};

#[cfg(not(any(target_os = "linux", windows)))]
mod none {
    const NO: &str = "Starting the engine is not supported on this system.";
    pub fn start_engine() -> Result<String, String> {
        Err(NO.into())
    }
    pub fn restart_engine() -> Result<String, String> {
        Err(NO.into())
    }
    pub fn engine_at_login() -> Result<bool, String> {
        Err(NO.into())
    }
    pub fn set_engine_at_login(_on: bool) -> Result<(), String> {
        Err(NO.into())
    }
    pub fn last_engine_error() -> Option<String> {
        None
    }
}
#[cfg(not(any(target_os = "linux", windows)))]
pub use none::*;
