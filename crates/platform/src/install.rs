//! What the Windows installer sets up for the user, besides the files:
//! the engine's scheduled task, the app's start at login, and the `bin`
//! folder (engine, supervisor, `avdsp`) on the user's PATH. `avdsp setup`
//! runs these steps for the installer's hooks; everything is per user and
//! needs no elevation.
//!
//! An upgrade runs the old uninstaller before the new files go in, which
//! removes the task and the Run value. The uninstall step first saves the
//! user's choices ([`Choices`]) in the state folder, and the next install
//! puts them back, so an upgrade keeps "start at login" off when the user
//! turned it off and starts the engine again only if it was running.
//!
//! The pure parts (the choices file, PATH list edits) are built and tested
//! on every OS; the registry parts exist on Windows only.

use std::path::PathBuf;

/// The folder under the install folder that holds the engine binaries and
/// `avdsp`, and goes on the user's PATH. The app sits one level up.
pub const BIN_DIR: &str = "bin";

/// The app's binary in the install folder.
pub const APP_EXE: &str = "audivane-dsp-ui.exe";

/// The saved choices, in the state folder.
pub const CHOICES_NAME: &str = "install-choices.txt";

/// `%LOCALAPPDATA%\Audivane\DSP\install-choices.txt` on Windows.
pub fn choices_path() -> Option<PathBuf> {
    crate::paths::state_dir().map(|d| d.join(CHOICES_NAME))
}

/// What the user had set up when the last uninstall ran.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Choices {
    /// The engine's task starts it at logon.
    pub engine_at_logon: bool,
    /// The engine was running (start it again after the install).
    pub engine_running: bool,
    /// The app starts in the tray at login.
    pub app_at_logon: bool,
}

impl Default for Choices {
    /// A first install: everything on, and the engine starts now.
    fn default() -> Self {
        Self {
            engine_at_logon: true,
            engine_running: true,
            app_at_logon: true,
        }
    }
}

impl Choices {
    const KEYS: [&str; 3] = ["engine_at_logon", "engine_running", "app_at_logon"];

    fn fields(&self) -> [bool; 3] {
        [self.engine_at_logon, self.engine_running, self.app_at_logon]
    }

    /// `key=yes|no` lines.
    pub fn render(&self) -> String {
        Self::KEYS
            .iter()
            .zip(self.fields())
            .map(|(k, v)| format!("{k}={}\n", if v { "yes" } else { "no" }))
            .collect()
    }

    /// Read `key=yes|no` lines; anything missing or unreadable keeps its
    /// default.
    pub fn parse(text: &str) -> Self {
        let mut c = Self::default();
        for line in text.lines() {
            let Some((k, v)) = line.split_once('=') else {
                continue;
            };
            let v = match v.trim() {
                "yes" => true,
                "no" => false,
                _ => continue,
            };
            match k.trim() {
                "engine_at_logon" => c.engine_at_logon = v,
                "engine_running" => c.engine_running = v,
                "app_at_logon" => c.app_at_logon = v,
                _ => {}
            }
        }
        c
    }
}

/// One PATH entry as Windows compares them: no quotes, no trailing
/// separator, any case.
fn path_key(entry: &str) -> String {
    entry
        .trim()
        .trim_matches('"')
        .trim_end_matches(['\\', '/'])
        .to_lowercase()
}

/// `path` with `dir` appended, or None when it is already there.
pub fn path_with(path: &str, dir: &str) -> Option<String> {
    let key = path_key(dir);
    if path.split(';').any(|e| path_key(e) == key) {
        return None;
    }
    Some(if path.is_empty() || path.ends_with(';') {
        format!("{path}{dir}")
    } else {
        format!("{path};{dir}")
    })
}

/// `path` without any entry for `dir`, or None when it has none. Other
/// entries stay exactly as they were.
pub fn path_without(path: &str, dir: &str) -> Option<String> {
    let key = path_key(dir);
    let kept: Vec<&str> = path.split(';').filter(|e| path_key(e) != key).collect();
    (kept.len() != path.split(';').count()).then(|| kept.join(";"))
}

#[cfg(windows)]
pub use win::{add_to_user_path, remove_from_user_path};

#[cfg(windows)]
mod win {
    use super::{path_with, path_without};
    use crate::registry;
    use std::path::Path;
    use windows_sys::Win32::System::Registry::{
        REG_EXPAND_SZ, RRF_RT_REG_EXPAND_SZ, RRF_RT_REG_SZ,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        HWND_BROADCAST, SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_SETTINGCHANGE,
    };

    const ENV: &str = "Environment";
    const PATH: &str = "Path";

    /// The user's own PATH (not expanded) and its value type.
    fn read_path() -> (String, u32) {
        match registry::read(ENV, PATH, RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ) {
            Some((bytes, kind)) => (registry::utf16_text(&bytes), kind),
            None => (String::new(), REG_EXPAND_SZ),
        }
    }

    /// Tell running programs (Explorer, new terminals) that the
    /// environment changed. Programs that hang are skipped.
    fn announce() {
        let what = registry::wide(ENV);
        let mut result = 0usize;
        // SAFETY: a NUL-terminated string that outlives the call; the
        // timeout bounds the wait for each window.
        unsafe {
            SendMessageTimeoutW(
                HWND_BROADCAST,
                WM_SETTINGCHANGE,
                0,
                what.as_ptr() as isize,
                SMTO_ABORTIFHUNG,
                2000,
                &mut result,
            );
        }
    }

    fn write_path(path: &str, kind: u32) -> Result<(), String> {
        if path.trim_matches(';').trim().is_empty() {
            registry::delete(ENV, PATH)?;
        } else {
            registry::write_string(ENV, PATH, kind, path)?;
        }
        announce();
        Ok(())
    }

    /// Add `dir` to the user's PATH; false when it was there already.
    pub fn add_to_user_path(dir: &Path) -> Result<bool, String> {
        let (path, kind) = read_path();
        match path_with(&path, &dir.to_string_lossy()) {
            Some(new) => write_path(&new, kind).map(|()| true),
            None => Ok(false),
        }
    }

    /// Remove `dir` from the user's PATH; false when it was not there.
    pub fn remove_from_user_path(dir: &Path) -> Result<bool, String> {
        let (path, kind) = read_path();
        match path_without(&path, &dir.to_string_lossy()) {
            Some(new) => write_path(&new, kind).map(|()| true),
            None => Ok(false),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn choices_round_trip_and_default_to_on() {
        let c = Choices {
            engine_at_logon: false,
            engine_running: true,
            app_at_logon: false,
        };
        assert_eq!(Choices::parse(&c.render()), c);
        assert_eq!(Choices::parse(""), Choices::default());
        let partial = Choices::parse("app_at_logon=no\r\nengine_running = maybe\nnoise\n");
        assert_eq!(
            partial,
            Choices {
                app_at_logon: false,
                ..Choices::default()
            }
        );
    }

    #[test]
    fn path_entries_are_added_once() {
        let dir = r"C:\Users\me\AppData\Local\Audivane DSP\bin";
        assert_eq!(path_with("", dir).as_deref(), Some(dir));
        assert_eq!(
            path_with(r"%USERPROFILE%\x;C:\y", dir).unwrap(),
            format!(r"%USERPROFILE%\x;C:\y;{dir}")
        );
        assert_eq!(path_with(r"C:\y;", dir).unwrap(), format!(r"C:\y;{dir}"));
        // Already there, in another case, quoted or with a trailing slash.
        assert_eq!(path_with(&format!(r"C:\y;{dir}"), dir), None);
        assert_eq!(
            path_with(r#"C:\y;"c:\users\ME\appdata\local\audivane dsp\BIN\""#, dir),
            None
        );
    }

    #[test]
    fn path_entries_are_removed_and_the_rest_kept() {
        let dir = r"C:\A\bin";
        assert_eq!(path_without(r"C:\y;%X%\z", dir), None);
        assert_eq!(
            path_without(r"C:\y;c:\a\BIN\;%X%\z;", dir).as_deref(),
            Some(r"C:\y;%X%\z;")
        );
        assert_eq!(path_without(dir, dir).as_deref(), Some(""));
        assert_eq!(
            path_without(r"C:\A\bin;C:\y;C:\A\bin", dir).as_deref(),
            Some(r"C:\y")
        );
    }
}
