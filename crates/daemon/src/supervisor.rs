//! `audivane-dsp-supervisor`: what the engine's scheduled task runs on
//! Windows (see `audivane_platform::service`). It has no console window,
//! runs `audivane-dsp.exe` from its own folder with the output going to
//! `%LOCALAPPDATA%\Audivane\DSP\engine.log`, starts it again when it fails
//! (after 2 s; it gives up after 5 failures in a minute) or asks for a
//! restart, and ends when the engine stops cleanly. Ending the task ends
//! the engine too (a job object). On Linux the systemd user unit does all
//! of this, so this binary only says so.

#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(not(windows))]
fn main() {
    eprintln!(
        "audivane-dsp-supervisor runs the engine for its Windows scheduled task; \
         on Linux the systemd user unit (audivane-dsp.service) does that."
    );
    std::process::exit(2);
}

#[cfg(windows)]
fn main() {
    std::process::exit(win::run());
}

#[cfg(windows)]
mod win {
    use audivane_platform::service::{
        AfterExit, ENGINE_EXE, LOG_ROTATE_BYTES, RestartPolicy, SUPERVISED_ENV, log_path, sibling,
        supervisor_mutex, task,
    };
    use std::ffi::OsStr;
    use std::fs::{File, OpenOptions};
    use std::io::Write;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::process::CommandExt;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};
    use std::time::{Instant, SystemTime, UNIX_EPOCH};
    use windows_sys::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject,
    };
    use windows_sys::Win32::System::Threading::{CreateMutexW, GetCurrentProcess};

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    /// `2026-12-06T10:11:12Z` (UTC), like the daemon's own log lines.
    fn timestamp() -> String {
        let secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs()) as i64;
        let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
        // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
        let z = days + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z.rem_euclid(146_097);
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let d = doy - (153 * mp + 2) / 5 + 1;
        let m = if mp < 10 { mp + 3 } else { mp - 9 };
        let y = yoe + era * 400 + i64::from(m <= 2);
        format!(
            "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
            rem / 3600,
            rem % 3600 / 60,
            rem % 60
        )
    }

    struct Log {
        path: Option<PathBuf>,
    }

    impl Log {
        /// Start a new file when the current one is large (keeps one old).
        fn rotate(&self) {
            let Some(p) = &self.path else { return };
            if std::fs::metadata(p).is_ok_and(|m| m.len() > LOG_ROTATE_BYTES) {
                let old = p.with_extension("log.1");
                let _ = std::fs::remove_file(&old);
                let _ = std::fs::rename(p, &old);
            }
        }

        fn open(&self) -> Option<File> {
            let p = self.path.as_ref()?;
            if let Some(dir) = p.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            OpenOptions::new().create(true).append(true).open(p).ok()
        }

        fn line(&self, text: &str) {
            if let Some(mut f) = self.open() {
                let _ = writeln!(f, "[{} supervisor] {text}", timestamp());
            }
        }
    }

    fn wide(s: &str) -> Vec<u16> {
        OsStr::new(s)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    /// Put this process (and so the engine it starts) in a job that ends
    /// with it: ending the task never leaves the engine behind.
    fn join_kill_on_close_job() -> std::io::Result<()> {
        // SAFETY: plain Win32 calls with valid arguments; the job handle is
        // deliberately kept open for the life of the process.
        unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if job.is_null() {
                return Err(std::io::Error::last_os_error());
            }
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            if SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                (&raw const info).cast(),
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            ) == 0
            {
                return Err(std::io::Error::last_os_error());
            }
            if AssignProcessToJobObject(job, GetCurrentProcess()) == 0 {
                return Err(std::io::Error::last_os_error());
            }
        }
        Ok(())
    }

    fn engine_path() -> Option<PathBuf> {
        let exe = std::env::current_exe().ok()?;
        sibling(&exe, ENGINE_EXE)
    }

    fn spawn(engine: &Path, log: &Log) -> std::io::Result<std::process::Child> {
        let (out, err) = match log.open() {
            Some(f) => (Stdio::from(f.try_clone()?), Stdio::from(f)),
            None => (Stdio::null(), Stdio::null()),
        };
        Command::new(engine)
            .env(SUPERVISED_ENV, "1")
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .stdout(out)
            .stderr(err)
            .spawn()
    }

    pub fn run() -> i32 {
        let log = Log { path: log_path() };
        log.rotate();
        // One supervisor per session. The mutex is held until the process ends.
        let sid = task::user_id().unwrap_or_default();
        let name = wide(&supervisor_mutex(&sid));
        // SAFETY: a NUL-terminated name; the handle stays open on purpose.
        let mutex = unsafe { CreateMutexW(std::ptr::null(), 1, name.as_ptr()) };
        // SAFETY: reads this thread's last error, set by CreateMutexW.
        if mutex.is_null() || unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
            log.line("another supervisor is running; this one ends");
            return 0;
        }
        let Some(engine) = engine_path().filter(|p| p.is_file()) else {
            log.line(&format!(
                "{ENGINE_EXE} is not next to the supervisor; nothing to run"
            ));
            return 1;
        };
        if task::engine_answers() {
            log.line("an engine already answers on the control socket; not starting another");
            return 0;
        }
        if let Err(e) = join_kill_on_close_job() {
            log.line(&format!("cannot set up the job object: {e}"));
        }
        let mut policy = RestartPolicy::default();
        loop {
            log.rotate();
            log.line(&format!("starting {}", engine.display()));
            let status = match spawn(&engine, &log).and_then(|mut c| c.wait()) {
                Ok(s) => s,
                Err(e) => {
                    log.line(&format!("cannot run {}: {e}", engine.display()));
                    return 1;
                }
            };
            let code = status.code();
            match policy.after_exit(code, Instant::now()) {
                AfterExit::Stop => {
                    log.line("the engine stopped");
                    return 0;
                }
                AfterExit::Restart(delay) => {
                    if delay.is_zero() {
                        log.line("the engine asked for a restart");
                    } else {
                        log.line(&format!(
                            "the engine exited ({status}); starting it again in {} s",
                            delay.as_secs()
                        ));
                        std::thread::sleep(delay);
                    }
                }
                AfterExit::GiveUp => {
                    log.line(&format!(
                        "the engine failed {} times within {} s; giving up. Start it again from the app or with `avdsp service start`.",
                        RestartPolicy::BURST,
                        RestartPolicy::WINDOW.as_secs()
                    ));
                    return 1;
                }
            }
        }
    }
}
