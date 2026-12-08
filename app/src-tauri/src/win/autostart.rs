//! "Start in the tray at login" on Windows: the "Audivane DSP" value in the
//! user's Run key that runs the app with `--hidden`
//! (`audivane_platform::autostart`, which the installer uses too).
//! Settings → Apps → Startup can switch it off, which counts as off here;
//! turning it on again clears that. The engine has its own scheduled task.

use audivane_platform::autostart;
use std::path::{Path, PathBuf};

/// Where the entry lives (for messages; the functions below ignore it).
pub fn entry_path() -> Result<PathBuf, String> {
    Ok(PathBuf::from(format!(
        r"HKCU\{}\{}",
        autostart::RUN,
        autostart::VALUE
    )))
}

/// The program the entry starts: the running binary.
pub fn launcher(_appimage: Option<std::ffi::OsString>, binary: PathBuf) -> PathBuf {
    binary
}

/// The entry exists and Settings has not switched it off.
pub fn is_enabled(_path: &Path) -> bool {
    autostart::is_enabled()
}

/// Write the entry (for `exe`) or remove it.
pub fn set_enabled(_path: &Path, enabled: bool, exe: &Path) -> Result<(), String> {
    if enabled {
        autostart::enable(exe)
    } else {
        autostart::disable()
    }
}
