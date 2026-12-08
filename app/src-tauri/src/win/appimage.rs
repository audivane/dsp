//! There is no AppImage on Windows: the setup offer never shows.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SetupState {
    pub system_package: bool,
    pub installed: Option<String>,
}

pub const APPIMAGE_ENV: [&str; 0] = [];

pub fn appdir(_appimage: Option<OsString>, _appdir: Option<OsString>) -> Option<PathBuf> {
    None
}

pub fn current_state(_home: &Path) -> SetupState {
    SetupState::default()
}

pub fn installed_app(_home: &Path) -> PathBuf {
    PathBuf::new()
}

pub fn install(_appdir: &Path, _login_start: bool) -> Result<String, String> {
    Err("There is no AppImage on Windows.".into())
}
