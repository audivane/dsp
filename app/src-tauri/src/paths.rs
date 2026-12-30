//! Where the desktop app finds the daemon socket and its own config files.
//! The config directory is `$XDG_CONFIG_HOME/audivane-dsp` on Linux and
//! `%APPDATA%\Audivane\DSP` on Windows.

use audivane_platform::paths;
use std::path::{Path, PathBuf};

pub fn socket_path() -> PathBuf {
    paths::socket_path(None)
}

/// `<the app's config directory>/<what>`; None when the environment names
/// no home.
#[cfg(unix)]
pub fn app_config_path(what: &str) -> Option<PathBuf> {
    config_home().map(|h| config_dir_under(&h, what))
}

#[cfg(not(unix))]
pub fn app_config_path(what: &str) -> Option<PathBuf> {
    audivane_platform::paths::config_dir().map(|d| d.join(what))
}

/// `$XDG_CONFIG_HOME/audivane-dsp/<what>`, else `$HOME/.config/audivane-dsp/<what>`.
#[cfg_attr(
    not(unix),
    allow(
        dead_code,
        reason = "Unix config paths; Windows uses audivane_platform::paths"
    )
)]
pub fn config_dir_under(config_home: &Path, what: &str) -> PathBuf {
    config_home.join("audivane-dsp").join(what)
}

/// `$XDG_CONFIG_HOME`, else `$HOME/.config`; None when neither is set.
#[cfg_attr(
    not(unix),
    allow(
        dead_code,
        reason = "Unix config paths; Windows uses audivane_platform::paths"
    )
)]
pub fn config_home() -> Option<PathBuf> {
    config_home_from(
        std::env::var_os("XDG_CONFIG_HOME"),
        std::env::var_os("HOME"),
    )
}

fn config_home_from(
    xdg: Option<std::ffi::OsString>,
    home: Option<std::ffi::OsString>,
) -> Option<PathBuf> {
    if let Some(x) = xdg.filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(x));
    }
    home.filter(|v| !v.is_empty())
        .map(|h| Path::new(&h).join(".config"))
}

/// Where the app keeps overlay files (targets, bounds, measurements).
pub fn overlays_dir() -> Result<PathBuf, String> {
    app_config_path("overlays").ok_or_else(|| {
        "neither XDG_CONFIG_HOME nor HOME is set, so there is nowhere to keep overlays".into()
    })
}
