//! "Start the app in the tray at login" on Windows: a value in the user's
//! own Run key (`HKCU\Software\Microsoft\Windows\CurrentVersion\Run`,
//! "Audivane DSP") that runs the app with `--hidden`. Settings → Apps →
//! Startup can switch it off (`...\Explorer\StartupApproved\Run`), which
//! counts as off here too; turning it on again clears that. The app's
//! setting and the installer both use this. The engine has its own
//! scheduled task.

use crate::registry;
use std::path::Path;
use windows_sys::Win32::System::Registry::{REG_SZ, RRF_RT_REG_BINARY, RRF_RT_REG_SZ};

pub const RUN: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const APPROVED: &str = r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run";
/// The value's name (the installer removes the same name).
pub const VALUE: &str = "Audivane DSP";

/// The Run value exists and Settings has not switched it off (the first
/// byte of the StartupApproved value is odd when it is off).
pub fn is_enabled() -> bool {
    registry::read(RUN, VALUE, RRF_RT_REG_SZ).is_some()
        && !registry::read(APPROVED, VALUE, RRF_RT_REG_BINARY)
            .and_then(|(b, _)| b.first().copied())
            .is_some_and(|b| b & 1 == 1)
}

/// `exe` without the `\\?\` prefix a canonical path carries, which the
/// Run key's launcher does not need (and older tools mishandle).
fn plain_path(exe: &Path) -> String {
    let s = exe.to_string_lossy();
    if let Some(unc) = s.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else if let Some(local) = s.strip_prefix(r"\\?\") {
        local.to_string()
    } else {
        s.into_owned()
    }
}

/// Start `exe` (the app) in the tray at login.
pub fn enable(exe: &Path) -> Result<(), String> {
    let command = format!("\"{}\" --hidden", plain_path(exe));
    registry::write_string(RUN, VALUE, REG_SZ, &command)?;
    // Switched off in Settings earlier: on again.
    registry::delete(APPROVED, VALUE)
}

/// Remove the entry (and Settings' switch for it).
pub fn disable() -> Result<(), String> {
    registry::delete(RUN, VALUE)?;
    registry::delete(APPROVED, VALUE)
}
