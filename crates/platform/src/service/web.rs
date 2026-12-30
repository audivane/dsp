//! The web gateway on Windows: a per-user scheduled task at logon that runs
//! `audivane-dsp-supervisor.exe --web` from the install's `bin` folder,
//! like the engine's task (see the parent module). The supervisor runs
//! `audivane-web.exe` beside it with the same restart policy, its own
//! single-instance mutex ([`supervisor_mutex`]) and its own log lines in
//! [`log_path`], so a crashed gateway starts again and ending the task ends
//! the whole gateway. The gateway itself has no console window of its own
//! (it writes its log to [`log_path`]) and keeps running while the engine
//! stops and starts.
//!
//! The installed UI it serves sits in `bin\web` ([`UI_DIR`]), beside the
//! program, which is where the gateway looks when it gets no `--ui`.
//!
//! The pure parts (names, the task definition) are built and tested on
//! every OS; the Task Scheduler calls exist on Windows only.

use super::{SUPERVISOR_EXE, TaskInfo};
use std::path::{Path, PathBuf};

pub const WEB_EXE: &str = if cfg!(windows) {
    "audivane-web.exe"
} else {
    "audivane-web"
};

/// The argument that starts the supervisor in gateway mode, so the task
/// runs `audivane-dsp-supervisor.exe --web`.
pub const SUPERVISOR_ARG: &str = "--web";

/// The gateway supervisor's named mutex: one per user across sessions,
/// separate from the engine supervisor's ([`super::supervisor_mutex`]).
pub fn supervisor_mutex(user_sid: &str) -> String {
    format!(r"Global\AudivaneWebSupervisor-{user_sid}")
}

/// The supervisor next to the installed gateway `program`.
pub fn supervisor_for(program: &Path) -> PathBuf {
    super::sibling(program, SUPERVISOR_EXE).unwrap_or_else(|| PathBuf::from(SUPERVISOR_EXE))
}

/// Whether the registered task runs `supervisor` in gateway mode.
pub fn is_gateway_task(info: &TaskInfo, supervisor: &str) -> bool {
    info.command
        .as_deref()
        .is_some_and(|c| c.eq_ignore_ascii_case(supervisor))
        && info.arguments.as_deref().map(str::trim) == Some(SUPERVISOR_ARG)
}

/// The built web UI's folder next to [`WEB_EXE`] in an install.
pub const UI_DIR: &str = "web";

/// The gateway's log in the state folder (Windows: it has no console).
pub const LOG_NAME: &str = "web.log";

/// `%LOCALAPPDATA%\Audivane\DSP\web.log` on Windows.
pub fn log_path() -> Option<PathBuf> {
    crate::paths::state_dir().map(|d| d.join(LOG_NAME))
}

/// The gateway's task name, one per user (task names are machine-wide).
pub fn task_name(user: &str) -> String {
    format!("Audivane DSP web gateway ({})", super::plain_user(user))
}

/// The task definition for `user` (a SID or `DOMAIN\name`) running the
/// gateway `supervisor` with `--web`, with the engine task's settings.
pub fn task_xml(name: &str, user: &str, supervisor: &Path, at_logon: bool) -> String {
    super::logon_task_xml(
        "Runs the Audivane DSP web gateway for this user, so paired phones and computers can control the engine.",
        name,
        user,
        supervisor,
        Some(SUPERVISOR_ARG),
        at_logon,
    )
}

#[cfg(windows)]
pub use imp::*;

#[cfg(windows)]
mod imp {
    use super::super::task::{create, exists, os, schtasks, user_id, wait_until};
    use super::super::{TaskInfo, parse_task_xml};
    use super::{WEB_EXE, is_gateway_task, supervisor_for, supervisor_mutex, task_name, task_xml};
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    /// This user's gateway task name.
    pub fn name() -> Result<String, String> {
        let user = std::env::var("USERNAME").map_err(|_| "USERNAME is not set".to_string())?;
        Ok(task_name(&user))
    }

    /// The gateway next to the running program (`avdsp` in the install's
    /// `bin` folder).
    pub fn default_program() -> Result<PathBuf, String> {
        let exe = std::env::current_exe().map_err(|e| format!("cannot find this program: {e}"))?;
        let exe = exe.canonicalize().unwrap_or(exe);
        let path = super::super::sibling(&exe, WEB_EXE).ok_or("this program has no folder")?;
        let path = plain(&path);
        if path.is_file() {
            Ok(path)
        } else {
            Err(format!(
                "The web gateway is not installed next to this program ({} is missing).",
                path.display()
            ))
        }
    }

    /// Without the `\\?\` prefix `canonicalize` adds, which Task Scheduler
    /// and firewall rules do not use.
    fn plain(p: &Path) -> PathBuf {
        let s = p.to_string_lossy();
        match s.strip_prefix(r"\\?\") {
            Some(rest) if !rest.starts_with("UNC\\") => PathBuf::from(rest),
            _ => p.to_path_buf(),
        }
    }

    /// The registered task, or None when there is none.
    pub fn query() -> Result<Option<TaskInfo>, String> {
        let name = name()?;
        match schtasks(&[os("/Query"), os("/TN"), os(&name), os("/XML")]) {
            Ok(xml) => Ok(Some(parse_task_xml(&xml))),
            Err(_) => Ok(None),
        }
    }

    /// Register the task for the supervisor beside `program` in gateway
    /// mode with its logon start on, unless it already is. True when it was
    /// (re)registered, including an old task that ran `audivane-web.exe`
    /// directly.
    pub fn install(program: &Path) -> Result<bool, String> {
        let supervisor = supervisor_for(program);
        let want = supervisor.to_string_lossy().to_string();
        if let Some(info) = query()?
            && info.at_logon
            && is_gateway_task(&info, &want)
        {
            return Ok(false);
        }
        let name = name()?;
        let xml = task_xml(&name, &user_id()?, &supervisor, true);
        create(&name, &xml).map_err(|e| {
            let hint = if exists(&name) {
                " If it was registered from an administrator prompt, remove it there with `avdsp web off` and try again."
            } else {
                ""
            };
            format!(
                "Cannot register the gateway's task: {}.{hint}",
                e.trim_end_matches('.')
            )
        })?;
        Ok(true)
    }

    /// Start the task now (it does nothing when the gateway runs already).
    pub fn run() -> Result<(), String> {
        let name = name()?;
        schtasks(&[os("/Run"), os("/TN"), os(&name)])
            .map(|_| ())
            .map_err(|e| format!("Cannot start the gateway's task: {e}"))
    }

    /// End the running supervisor and gateway (the task's job object ends
    /// the gateway with the supervisor), if its task runs them, and wait
    /// until both are gone. The gateway keeps nothing that a hard stop
    /// could lose: pairing state is written as it changes.
    pub fn end(program: &Path) -> Result<(), String> {
        let name = name()?;
        let _ = schtasks(&[os("/End"), os("/TN"), os(&name)]);
        if wait_until(Duration::from_secs(10), || {
            !supervisor_running() && !in_use(program)
        }) {
            Ok(())
        } else if in_use(program) {
            Err(format!(
                "{} still runs, but not from its task (started by hand?). End it in Task Manager.",
                program.display()
            ))
        } else {
            Err(
                "The gateway's supervisor still runs, but not from its task (started by hand?). \
                 End it in Task Manager."
                    .into(),
            )
        }
    }

    /// The gateway supervisor runs in this session (it holds its mutex).
    pub fn supervisor_running() -> bool {
        use std::ffi::OsStr;
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Threading::{OpenMutexW, SYNCHRONIZATION_SYNCHRONIZE};
        let Ok(sid) = user_id() else {
            return false;
        };
        let name: Vec<u16> = OsStr::new(&supervisor_mutex(&sid))
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        // SAFETY: a NUL-terminated name; the handle is closed at once.
        unsafe {
            let h = OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE, 0, name.as_ptr());
            if h.is_null() {
                return false;
            }
            CloseHandle(h);
            true
        }
    }

    /// End the gateway and remove its task. False when there was none.
    pub fn remove(program: &Path) -> Result<bool, String> {
        if query()?.is_none() {
            return Ok(false);
        }
        end(program)?;
        let name = name()?;
        schtasks(&[os("/Delete"), os("/TN"), os(&name), os("/F")])
            .map(|_| true)
            .map_err(|e| format!("Cannot remove the gateway's task: {e}"))
    }

    /// A running program's file refuses write access.
    pub fn in_use(program: &Path) -> bool {
        match std::fs::OpenOptions::new().write(true).open(program) {
            Ok(_) => false,
            // ERROR_SHARING_VIOLATION
            Err(e) => e.raw_os_error() == Some(32),
        }
    }

    /// Whether this console can draw the QR code's half blocks: not when
    /// its code page is an East Asian one, where they are drawn two cells
    /// wide. Windows Terminal draws them in any code page. No console (a
    /// pipe or a file) counts as yes.
    pub fn console_draws_half_blocks() -> bool {
        if std::env::var_os("WT_SESSION").is_some() {
            return true;
        }
        // SAFETY: no arguments; returns 0 without a console.
        let cp = unsafe { windows_sys::Win32::System::Console::GetConsoleOutputCP() };
        !super::wide_block_code_page(cp)
    }
}

/// East Asian code pages, whose console fonts draw block elements two
/// cells wide.
pub fn wide_block_code_page(cp: u32) -> bool {
    matches!(cp, 932 | 936 | 949 | 950 | 54936)
}
