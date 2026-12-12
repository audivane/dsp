//! Where Audivane DSP keeps its files, per OS.
//!
//! | What | Linux | Windows |
//! |---|---|---|
//! | Config and presets | `$XDG_CONFIG_HOME/audivane-dsp` (else `~/.config/audivane-dsp`) | `%APPDATA%\Audivane\DSP` |
//! | State (follower clocks) | `$XDG_STATE_HOME/audivane-dsp` (else `~/.local/state/audivane-dsp`) | `%LOCALAPPDATA%\Audivane\DSP` |
//! | Runtime files (restore journals) | `$XDG_RUNTIME_DIR/audivane-dsp` | `%LOCALAPPDATA%\Audivane\DSP` |
//! | Daemon socket | `$XDG_RUNTIME_DIR/audivane-dsp.sock` (else `/tmp/audivane-dsp-<uid>.sock`) | `%LOCALAPPDATA%\Audivane\DSP\audivane-dsp.sock` |

use std::ffi::OsString;
use std::path::{Path, PathBuf};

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

/// Select the explicit path, then `$AUDIVANE_DSP_SOCKET`, then the platform
/// default. Empty environment values count as unset. An explicit path is
/// always used as supplied.
pub fn socket_path(explicit: Option<&Path>) -> PathBuf {
    socket_path_from(explicit, &read_env)
}

fn socket_path_from(explicit: Option<&Path>, env: &impl Fn(&str) -> Option<OsString>) -> PathBuf {
    if let Some(path) = explicit {
        return path.to_path_buf();
    }
    env("AUDIVANE_DSP_SOCKET")
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| imp::default_socket_path(env))
}

/// The daemon socket's default path (without the `--socket` and
/// `$AUDIVANE_DSP_SOCKET` overrides).
pub fn default_socket_path() -> PathBuf {
    imp::default_socket_path(&read_env)
}

fn read_env(name: &str) -> Option<OsString> {
    std::env::var_os(name)
}

#[cfg(unix)]
mod imp {
    use super::{OsString, PathBuf, SOCKET_NAME};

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
        runtime_root(&super::read_env).map(|d| d.join("audivane-dsp"))
    }

    fn runtime_root(env: &impl Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
        env("XDG_RUNTIME_DIR")
            .filter(|d| !d.is_empty())
            .map(PathBuf::from)
    }

    pub fn default_socket_path(env: &impl Fn(&str) -> Option<OsString>) -> PathBuf {
        if let Some(runtime) = runtime_root(env) {
            return runtime.join(SOCKET_NAME);
        }
        // SAFETY: getuid has no preconditions.
        let uid = unsafe { libc::getuid() };
        PathBuf::from(format!("/tmp/audivane-dsp-{uid}.sock"))
    }
}

#[cfg(windows)]
mod imp {
    use super::{OsString, PathBuf, SOCKET_NAME, read_env};

    fn known(
        var: &str,
        profile_rel: &str,
        env: &impl Fn(&str) -> Option<OsString>,
    ) -> Option<PathBuf> {
        env(var)
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| env("USERPROFILE").map(|h| PathBuf::from(h).join(profile_rel)))
            .map(|b| b.join("Audivane").join("DSP"))
    }

    pub fn config_dir() -> Option<PathBuf> {
        known("APPDATA", r"AppData\Roaming", &read_env)
    }

    fn local_dir(env: &impl Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
        known("LOCALAPPDATA", r"AppData\Local", env)
    }

    pub fn state_dir() -> Option<PathBuf> {
        local_dir(&read_env)
    }

    pub fn runtime_dir() -> Option<PathBuf> {
        local_dir(&read_env)
    }

    pub fn default_socket_path(env: &impl Fn(&str) -> Option<OsString>) -> PathBuf {
        local_dir(env)
            .unwrap_or_else(|| std::env::temp_dir().join("Audivane").join("DSP"))
            .join(SOCKET_NAME)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_socket_takes_precedence_over_the_environment() {
        let env = |name: &str| (name == "AUDIVANE_DSP_SOCKET").then(|| "env.sock".into());
        assert_eq!(
            socket_path_from(Some(Path::new("flag.sock")), &env),
            PathBuf::from("flag.sock")
        );
        assert_eq!(socket_path_from(Some(Path::new("")), &env), PathBuf::new());
        assert_eq!(socket_path_from(None, &env), PathBuf::from("env.sock"));
    }

    #[cfg(unix)]
    #[test]
    fn unix_socket_uses_runtime_or_uid_fallback() {
        // SAFETY: getuid has no preconditions.
        let uid = unsafe { libc::getuid() };
        let fallback = PathBuf::from(format!("/tmp/audivane-dsp-{uid}.sock"));

        let runtime = |name: &str| (name == "XDG_RUNTIME_DIR").then(|| "/run/user/7".into());
        assert_eq!(
            socket_path_from(None, &runtime),
            PathBuf::from("/run/user/7/audivane-dsp.sock")
        );
        assert_eq!(socket_path_from(None, &|_| None), fallback);

        let empty_socket = |name: &str| match name {
            "AUDIVANE_DSP_SOCKET" => Some("".into()),
            "XDG_RUNTIME_DIR" => Some("/run/user/7".into()),
            _ => None,
        };
        assert_eq!(
            socket_path_from(None, &empty_socket),
            PathBuf::from("/run/user/7/audivane-dsp.sock")
        );

        let empty_runtime = |name: &str| (name == "XDG_RUNTIME_DIR").then(OsString::new);
        assert_eq!(socket_path_from(None, &empty_runtime), fallback);
    }

    #[cfg(windows)]
    #[test]
    fn windows_socket_uses_local_app_data_profile_or_temp() {
        let local = |name: &str| match name {
            "AUDIVANE_DSP_SOCKET" => Some("".into()),
            "LOCALAPPDATA" => Some(r"C:\local".into()),
            "USERPROFILE" => Some(r"C:\profile".into()),
            _ => None,
        };
        assert_eq!(
            socket_path_from(None, &local),
            PathBuf::from(r"C:\local\Audivane\DSP\audivane-dsp.sock")
        );

        let profile = |name: &str| match name {
            "LOCALAPPDATA" => Some("relative".into()),
            "USERPROFILE" => Some(r"C:\profile".into()),
            _ => None,
        };
        assert_eq!(
            socket_path_from(None, &profile),
            PathBuf::from(r"C:\profile\AppData\Local\Audivane\DSP\audivane-dsp.sock")
        );
        assert_eq!(
            socket_path_from(None, &|_| None),
            std::env::temp_dir().join(r"Audivane\DSP\audivane-dsp.sock")
        );
    }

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
