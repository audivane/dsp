//! Where Audivane DSP keeps its files, per OS.
//!
//! | What | Linux | Windows |
//! |---|---|---|
//! | Config and presets | `$XDG_CONFIG_HOME/audivane-dsp` (else `~/.config/audivane-dsp`) | `%APPDATA%\Audivane\DSP` |
//! | State (follower clocks) | `$XDG_STATE_HOME/audivane-dsp` (else `~/.local/state/audivane-dsp`) | `%LOCALAPPDATA%\Audivane\DSP` |
//! | Runtime files (restore journals) | `$XDG_RUNTIME_DIR/audivane-dsp` | `%LOCALAPPDATA%\Audivane\DSP` |
//! | Daemon socket | `$XDG_RUNTIME_DIR/audivane-dsp.sock` (else `/tmp/audivane-dsp-<uid>.sock`) | `%LOCALAPPDATA%\Audivane\DSP\audivane-dsp.sock` |
//!
//! `$AUDIVANE_DSP_SOCKET` and `--socket` override the socket path on both;
//! the callers handle those.

use std::path::PathBuf;

/// File name of the daemon socket.
pub const SOCKET_NAME: &str = "audivane-dsp.sock";

/// The per-user config directory (holds `config.json` and `presets/`).
/// None when the environment names no home.
pub fn config_dir() -> Option<PathBuf> {
    imp::config_dir()
}

/// The per-user state directory (follower clocks).
pub fn state_dir() -> Option<PathBuf> {
    imp::state_dir()
}

/// The per-user runtime directory for files that must not outlive the
/// session on Linux (restore journals). None when there is none.
pub fn runtime_dir() -> Option<PathBuf> {
    imp::runtime_dir()
}

/// The daemon socket's default path (without the `--socket` and
/// `$AUDIVANE_DSP_SOCKET` overrides).
pub fn default_socket_path() -> PathBuf {
    imp::default_socket_path()
}

#[cfg(unix)]
mod imp {
    use super::SOCKET_NAME;
    use std::path::PathBuf;

    fn xdg_or_home(var: &str, home_rel: &str) -> Option<PathBuf> {
        std::env::var_os(var)
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(home_rel)))
    }

    pub fn config_dir() -> Option<PathBuf> {
        xdg_or_home("XDG_CONFIG_HOME", ".config").map(|b| b.join("audivane-dsp"))
    }

    pub fn state_dir() -> Option<PathBuf> {
        xdg_or_home("XDG_STATE_HOME", ".local/state").map(|b| b.join("audivane-dsp"))
    }

    pub fn runtime_dir() -> Option<PathBuf> {
        std::env::var_os("XDG_RUNTIME_DIR").map(|d| PathBuf::from(d).join("audivane-dsp"))
    }

    pub fn default_socket_path() -> PathBuf {
        if let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR") {
            return PathBuf::from(runtime).join(SOCKET_NAME);
        }
        // SAFETY: getuid has no preconditions.
        let uid = unsafe { libc::getuid() };
        PathBuf::from(format!("/tmp/audivane-dsp-{uid}.sock"))
    }
}

#[cfg(windows)]
mod imp {
    use super::SOCKET_NAME;
    use std::path::PathBuf;

    fn known(var: &str, profile_rel: &str) -> Option<PathBuf> {
        std::env::var_os(var)
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| std::env::var_os("USERPROFILE").map(|h| PathBuf::from(h).join(profile_rel)))
            .map(|b| b.join("Audivane").join("DSP"))
    }

    pub fn config_dir() -> Option<PathBuf> {
        known("APPDATA", r"AppData\Roaming")
    }

    fn local_dir() -> Option<PathBuf> {
        known("LOCALAPPDATA", r"AppData\Local")
    }

    pub fn state_dir() -> Option<PathBuf> {
        local_dir()
    }

    pub fn runtime_dir() -> Option<PathBuf> {
        local_dir()
    }

    pub fn default_socket_path() -> PathBuf {
        local_dir()
            .unwrap_or_else(|| std::env::temp_dir().join("Audivane").join("DSP"))
            .join(SOCKET_NAME)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_socket_has_its_name_and_the_dirs_are_absolute() {
        let socket = default_socket_path();
        assert!(socket.is_absolute(), "{}", socket.display());
        if std::env::var_os("AUDIVANE_DSP_SOCKET").is_none() {
            assert!(
                socket.to_string_lossy().contains("audivane-dsp"),
                "{}",
                socket.display()
            );
        }
        for dir in [config_dir(), state_dir()].into_iter().flatten() {
            assert!(dir.is_absolute(), "{}", dir.display());
        }
        // The socket path fits sun_path (108 bytes with the NUL).
        assert!(socket.as_os_str().len() <= 107);
    }
}
