//! The engine's scheduled task, through `schtasks.exe` (Windows only).
//!
//! Every call is quick and blocking; callers with a UI run them off its
//! thread. Errors are plain sentences. One operation at a time per process
//! (the app may start the engine and turn on "at login" together).

use super::{SUPERVISOR_EXE, TaskInfo, parse_task_xml, supervisor_mutex, task_name, task_xml};
use crate::paths;
use crate::transport::Stream;
use std::ffi::OsStr;
use std::io::{BufRead, BufReader, Write};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// No console window for `schtasks.exe` (the app has none to share).
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

/// How long a stop waits for the engine to finish on its own before the
/// task is ended (the daemon's own teardown takes well under this).
const STOP_WAIT: Duration = Duration::from_secs(8);

/// The current user's SID, which Task Scheduler takes as a principal.
/// (`USERDOMAIN` is not reliable: over ssh it says `WORKGROUP`.)
pub fn user_id() -> Result<String, String> {
    crate::transport::current_user_sid().map_err(|e| format!("cannot read your user id: {e}"))
}

/// This user's task name.
pub fn name() -> Result<String, String> {
    let user = std::env::var("USERNAME").map_err(|_| "USERNAME is not set".to_string())?;
    Ok(task_name(&user))
}

/// The supervisor next to the running program (`avdsp` and a development
/// build of the app), or in its `bin` folder (the installed app; see
/// `crate::install`).
pub fn default_supervisor() -> Result<PathBuf, String> {
    let exe = std::env::current_exe().map_err(|e| format!("cannot find this program: {e}"))?;
    let path = super::sibling(&exe, SUPERVISOR_EXE).ok_or("this program has no folder")?;
    if path.is_file() {
        return Ok(path);
    }
    let in_bin = super::sibling(&exe, crate::install::BIN_DIR)
        .map(|bin| bin.join(SUPERVISOR_EXE))
        .filter(|p| p.is_file());
    in_bin.ok_or_else(|| {
        format!(
            "The engine is not installed next to this program ({} is missing).",
            path.display()
        )
    })
}

pub(super) fn schtasks(args: &[&OsStr]) -> Result<String, String> {
    let out = Command::new("schtasks.exe")
        .args(args)
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("cannot run schtasks.exe: {e}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        let text = String::from_utf8_lossy(&out.stderr);
        let text = text.trim().trim_start_matches("ERROR:").trim();
        Err(if text.is_empty() {
            format!("schtasks.exe failed ({})", out.status)
        } else {
            text.to_string()
        })
    }
}

pub(super) fn os(s: &str) -> &OsStr {
    OsStr::new(s)
}

/// The registered task, or None when there is none.
pub fn query() -> Result<Option<TaskInfo>, String> {
    let name = name()?;
    match schtasks(&[os("/Query"), os("/TN"), os(&name), os("/XML")]) {
        Ok(xml) => Ok(Some(parse_task_xml(&xml))),
        // "The system cannot find the file specified" (localized): treat
        // any failure of a query as "no task"; creating one reports a
        // real problem.
        Err(_) => Ok(None),
    }
}

pub(super) fn exists(name: &str) -> bool {
    schtasks(&[os("/Query"), os("/TN"), os(name)]).is_ok()
}

/// Register (or replace) the task for `supervisor`.
fn register(supervisor: &Path, at_logon: bool) -> Result<(), String> {
    let name = name()?;
    let xml = task_xml(&name, &user_id()?, supervisor, at_logon);
    create(&name, &xml).map_err(|e| {
        // A task registered from an elevated prompt cannot be changed
        // from a normal one (the error text is in the system language).
        let hint = if exists(&name) {
            " If it was registered from an administrator prompt, remove it there with `avdsp service uninstall` and try again."
        } else {
            ""
        };
        format!(
            "Cannot register the engine's task: {}.{hint}",
            e.trim_end_matches('.')
        )
    })
}

/// Register (or replace) the task `name` from its XML definition.
pub(super) fn create(name: &str, xml: &str) -> Result<(), String> {
    // schtasks reads the file as UTF-16 (it says so in the XML header).
    let mut bytes = vec![0xFF, 0xFE];
    for unit in xml.encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    let dir = paths::state_dir().ok_or("there is no local app data folder")?;
    std::fs::create_dir_all(&dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    let file = tempfile_in(&dir)?;
    std::fs::write(&file, &bytes).map_err(|e| format!("cannot write {}: {e}", file.display()))?;
    let r = schtasks(&[
        os("/Create"),
        os("/TN"),
        os(name),
        os("/XML"),
        file.as_os_str(),
        os("/F"),
    ]);
    let _ = std::fs::remove_file(&file);
    r.map(|_| ())
}

fn tempfile_in(dir: &Path) -> Result<PathBuf, String> {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    Ok(dir.join(format!("task-{}-{nanos}.xml", std::process::id())))
}

/// Make sure the task exists and runs `supervisor`, keeping its logon
/// setting (`default_at_logon` for a new task).
fn ensure(supervisor: &Path, default_at_logon: bool) -> Result<TaskInfo, String> {
    let want = supervisor.to_string_lossy().to_string();
    match query()? {
        Some(info)
            if info
                .command
                .as_deref()
                .is_some_and(|c| c.eq_ignore_ascii_case(&want)) =>
        {
            Ok(info)
        }
        Some(info) => {
            // Another install (or a moved one): point it here.
            register(supervisor, info.at_logon)?;
            Ok(TaskInfo {
                command: Some(want),
                ..info
            })
        }
        None => {
            register(supervisor, default_at_logon)?;
            Ok(TaskInfo {
                at_logon: default_at_logon,
                command: Some(want),
                arguments: None,
            })
        }
    }
}

/// Register the task (replacing one that runs another copy), with the
/// logon trigger on or off.
pub fn install(supervisor: &Path, at_logon: bool) -> Result<(), String> {
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    register(supervisor, at_logon)
}

/// Stop the engine and remove the task. False when there was none.
pub fn uninstall() -> Result<bool, String> {
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    if query()?.is_none() {
        return Ok(false);
    }
    stop_locked()?;
    let name = name()?;
    schtasks(&[os("/Delete"), os("/TN"), os(&name), os("/F")])
        .map(|_| true)
        .map_err(|e| format!("Cannot remove the engine's task: {e}"))
}

/// Whether the engine starts at logon; false without a task.
pub fn at_logon() -> Result<bool, String> {
    Ok(query()?.is_some_and(|t| t.at_logon))
}

/// Turn the logon start on or off (registering the task when there is none).
/// It does not start or stop the engine.
pub fn set_at_logon(supervisor: &Path, on: bool) -> Result<(), String> {
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let info = ensure(supervisor, on)?;
    if info.at_logon != on {
        register(supervisor, on)?;
    }
    Ok(())
}

/// The supervisor runs in this session (it holds its mutex).
pub fn supervisor_running() -> bool {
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

/// Something answers on the engine's default socket.
pub fn engine_answers() -> bool {
    request(r#"{"id":0,"method":"status"}"#, Duration::from_millis(500)).is_some()
}

/// Send one request line to the engine and read its reply line.
fn request(line: &str, timeout: Duration) -> Option<String> {
    let mut s = Stream::connect(paths::default_socket_path()).ok()?;
    let _ = s.set_read_timeout(Some(timeout));
    let _ = s.set_write_timeout(Some(timeout));
    s.write_all(line.as_bytes()).ok()?;
    s.write_all(b"\n").ok()?;
    let mut reply = String::new();
    BufReader::new(s).read_line(&mut reply).ok()?;
    (!reply.is_empty()).then_some(reply)
}

pub(super) fn wait_until(limit: Duration, done: impl Fn() -> bool) -> bool {
    let until = Instant::now() + limit;
    loop {
        if done() {
            return true;
        }
        if Instant::now() >= until {
            return false;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Start the engine through its task (registering it when needed, without
/// the logon start: like `systemctl start`, starting does not enable).
pub fn start(supervisor: &Path) -> Result<String, String> {
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    start_locked(supervisor)
}

fn start_locked(supervisor: &Path) -> Result<String, String> {
    ensure(supervisor, false)?;
    if supervisor_running() {
        return Ok("the engine's task is already running".into());
    }
    let name = name()?;
    schtasks(&[os("/Run"), os("/TN"), os(&name)])
        .map_err(|e| format!("Cannot start the engine's task: {e}"))?;
    Ok(format!("started the task \"{name}\""))
}

/// Stop the engine: ask it to shut down (it restores what it changed and
/// exits, and the supervisor with it), and end the task if it does not.
pub fn stop() -> Result<String, String> {
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    stop_locked()
}

fn stop_locked() -> Result<String, String> {
    let asked = request(r#"{"id":1,"method":"shutdown"}"#, Duration::from_secs(2)).is_some();
    let gone = wait_until(STOP_WAIT, || !supervisor_running() && !engine_answers());
    if gone {
        return Ok(if asked {
            "the engine stopped".into()
        } else {
            "the engine was not running".into()
        });
    }
    let name = name()?;
    // Ends the supervisor, and the engine with it (its job object).
    let _ = schtasks(&[os("/End"), os("/TN"), os(&name)]);
    if wait_until(Duration::from_secs(3), || {
        !supervisor_running() && !engine_answers()
    }) {
        Ok("the engine did not stop on its own; its task was ended".into())
    } else if engine_answers() {
        Err("The engine is still running, but not from its task (started by hand?). Stop it with `avdsp ctl shutdown`.".into())
    } else {
        Err("The engine's task did not end.".into())
    }
}

/// Stop the engine, then start it through its task.
pub fn restart(supervisor: &Path) -> Result<String, String> {
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    stop_locked()?;
    start_locked(supervisor)
}
