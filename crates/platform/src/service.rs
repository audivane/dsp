//! How the engine runs in the background for the logged-on user.
//!
//! - Linux: the systemd user unit `audivane-dsp.service` (callers talk to
//!   systemd themselves).
//! - Windows: a per-user scheduled task that starts at logon and runs
//!   `audivane-dsp-supervisor.exe`. The supervisor (no console window) runs
//!   `audivane-dsp.exe`, sends its output to [`log_path`], restarts it when
//!   it fails (as `Restart=on-failure` does) and starts it again at once
//!   when the daemon asks for a restart ([`RESTART_EXIT_CODE`]). The task
//!   runs with the user's own rights and needs no elevation. With `--web`
//!   the same supervisor runs `audivane-web.exe` with the same restart
//!   policy, its own single-instance mutex ([`web::supervisor_mutex`]) and
//!   its own log lines in [`web::log_path`]; [`web`] defines that task
//!   (its firewall rule is `avdsp web setup`'s).
//!
//! The pure parts (the task definition, the restart policy, reading the
//! log) are built and tested on every OS; `task` drives Task Scheduler
//! and exists on Windows only. [`web`] does the same for the web gateway's
//! task.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub const ENGINE_EXE: &str = if cfg!(windows) {
    "audivane-dsp.exe"
} else {
    "audivane-dsp"
};

/// The supervisor the scheduled task runs (Windows).
pub const SUPERVISOR_EXE: &str = if cfg!(windows) {
    "audivane-dsp-supervisor.exe"
} else {
    "audivane-dsp-supervisor"
};

/// Set in the daemon's environment by the supervisor: a restart the daemon
/// asks for (its device came back) becomes this exit code, and the
/// supervisor starts it again, instead of the daemon spawning a copy of
/// itself outside the task.
pub const SUPERVISED_ENV: &str = "AUDIVANE_DSP_SUPERVISED";

/// The daemon's exit code for "run me again now".
pub const RESTART_EXIT_CODE: i32 = 75;

/// The supervisor's named mutex, held while it runs: one per user across
/// sessions (`Global\`, so `avdsp` over ssh sees it too), with the user's
/// SID in the name so users do not share it.
pub fn supervisor_mutex(user_sid: &str) -> String {
    format!(r"Global\AudivaneDspSupervisor-{user_sid}")
}

/// The engine's log file name in the state folder.
pub const LOG_NAME: &str = "engine.log";

/// Start a fresh log (the old one becomes `engine.log.1`) when it is
/// larger than this.
pub const LOG_ROTATE_BYTES: u64 = 1 << 20;

/// Where the supervised engine's output goes:
/// `%LOCALAPPDATA%\Audivane\DSP\engine.log` on Windows.
pub fn log_path() -> Option<PathBuf> {
    crate::paths::state_dir().map(|d| d.join(LOG_NAME))
}

/// The engine's own last error from its log (it prints
/// `audivane-dsp: <reason>` before exiting), looking at the last 40 lines
/// like the Linux app does with the journal.
pub fn last_error_line(log: &str) -> Option<String> {
    let lines: Vec<&str> = log.lines().collect();
    let from = lines.len().saturating_sub(40);
    lines[from..]
        .iter()
        .rev()
        .find_map(|line| line.trim_end().strip_prefix("audivane-dsp: "))
        .map(|reason| reason.trim().to_string())
        .filter(|reason| !reason.is_empty())
}

/// The last error in the engine's log file, if it has one.
pub fn last_logged_error() -> Option<String> {
    let path = log_path()?;
    let bytes = std::fs::read(path).ok()?;
    // Only the tail matters; the file may be up to a few MB.
    let tail = &bytes[bytes.len().saturating_sub(16 * 1024)..];
    last_error_line(&String::from_utf8_lossy(tail))
}

/// What the supervisor does after the daemon exited.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AfterExit {
    /// A clean stop (`avdsp ctl shutdown`, end of session): the task ends.
    Stop,
    /// Start it again after this long.
    Restart(Duration),
    /// It failed too often in a short time: give up, as systemd does after
    /// its start limit.
    GiveUp,
}

/// The restart policy: like the Linux unit (`Restart=on-failure`,
/// `RestartSec=2`), plus a start limit so a daemon that cannot start does
/// not run in a loop all session.
#[derive(Debug, Default)]
pub struct RestartPolicy {
    failures: VecDeque<Instant>,
}

impl RestartPolicy {
    /// Wait before starting again after a failure.
    pub const DELAY: Duration = Duration::from_secs(2);
    /// At most this many failures within [`Self::WINDOW`].
    pub const BURST: usize = 5;
    pub const WINDOW: Duration = Duration::from_secs(60);

    /// The daemon exited with `code` (None: killed without a code) at `now`.
    pub fn after_exit(&mut self, code: Option<i32>, now: Instant) -> AfterExit {
        match code {
            Some(0) => AfterExit::Stop,
            Some(RESTART_EXIT_CODE) => AfterExit::Restart(Duration::ZERO),
            _ => {
                while self
                    .failures
                    .front()
                    .is_some_and(|t| now.duration_since(*t) > Self::WINDOW)
                {
                    self.failures.pop_front();
                }
                self.failures.push_back(now);
                if self.failures.len() >= Self::BURST {
                    AfterExit::GiveUp
                } else {
                    AfterExit::Restart(Self::DELAY)
                }
            }
        }
    }
}

/// The task's name, one per user (task names are machine-wide).
pub fn task_name(user: &str) -> String {
    format!("Audivane DSP engine ({})", plain_user(user))
}

/// A user name as it goes into a task name: letters, digits, `-`, `_` and
/// `.`, everything else `_`.
pub(crate) fn plain_user(user: &str) -> String {
    user.chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' || c == '.' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c => out.push(c),
        }
    }
    out
}

/// The task definition (Task Scheduler XML, schema 1.2) for `user` (a
/// SID or `DOMAIN\name`), running `supervisor`. `at_logon` enables the logon
/// trigger; without it the task only runs when started.
///
/// Settings: one instance; not stopped on battery or idle; no time limit;
/// normal priority (a task's default, 7, is below normal); Task Scheduler
/// retries a start that fails to launch. The supervisor handles a daemon
/// that fails later.
pub fn task_xml(name: &str, user: &str, supervisor: &Path, at_logon: bool) -> String {
    logon_task_xml(
        "Runs the Audivane DSP engine in the background for this user and starts it again if it stops unexpectedly.",
        name,
        user,
        supervisor,
        None,
        at_logon,
    )
}

/// A per-user task at logon running `program` with the settings of
/// [`task_xml`], and `arguments` when it takes any (the web gateway's task
/// runs the supervisor with `--web`). Without arguments the XML is exactly
/// the engine task's. The web gateway's task ([`web::task_xml`]) shares it.
pub(crate) fn logon_task_xml(
    description: &str,
    name: &str,
    user: &str,
    program: &Path,
    arguments: Option<&str>,
    at_logon: bool,
) -> String {
    let user = xml_escape(user);
    let arguments = arguments
        .filter(|a| !a.is_empty())
        .map(|a| format!("\n      <Arguments>{}</Arguments>", xml_escape(a)))
        .unwrap_or_default();
    format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo>
    <Description>{description}</Description>
    <URI>\{name}</URI>
  </RegistrationInfo>
  <Triggers>
    <LogonTrigger>
      <Enabled>{at_logon}</Enabled>
      <UserId>{user}</UserId>
    </LogonTrigger>
  </Triggers>
  <Principals>
    <Principal id="Author">
      <UserId>{user}</UserId>
      <LogonType>InteractiveToken</LogonType>
      <RunLevel>LeastPrivilege</RunLevel>
    </Principal>
  </Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <AllowHardTerminate>true</AllowHardTerminate>
    <StartWhenAvailable>false</StartWhenAvailable>
    <RunOnlyIfNetworkAvailable>false</RunOnlyIfNetworkAvailable>
    <IdleSettings>
      <StopOnIdleEnd>false</StopOnIdleEnd>
      <RestartOnIdle>false</RestartOnIdle>
    </IdleSettings>
    <AllowStartOnDemand>true</AllowStartOnDemand>
    <Enabled>true</Enabled>
    <Hidden>false</Hidden>
    <RunOnlyIfIdle>false</RunOnlyIfIdle>
    <WakeToRun>false</WakeToRun>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <Priority>4</Priority>
    <RestartOnFailure>
      <Interval>PT1M</Interval>
      <Count>3</Count>
    </RestartOnFailure>
  </Settings>
  <Actions Context="Author">
    <Exec>
      <Command>{command}</Command>{arguments}
    </Exec>
  </Actions>
</Task>
"#,
        description = xml_escape(description),
        name = xml_escape(name),
        command = xml_escape(&program.to_string_lossy()),
    )
}

/// What a registered task says, from its XML (`schtasks /Query /XML`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TaskInfo {
    /// The logon trigger is there and enabled.
    pub at_logon: bool,
    /// The program it runs.
    pub command: Option<String>,
    /// The arguments it passes to the program, when it has an
    /// `<Arguments>` element.
    pub arguments: Option<String>,
}

/// Read a task's XML. Element names are never translated, so this works
/// whatever the system language.
pub fn parse_task_xml(xml: &str) -> TaskInfo {
    let between = |s: &str, open: &str, close: &str| -> Option<String> {
        let a = s.find(open)? + open.len();
        let b = s[a..].find(close)? + a;
        Some(s[a..b].to_string())
    };
    let unescape = |s: &str| {
        s.replace("&amp;", "&")
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&quot;", "\"")
            .replace("&apos;", "'")
    };
    let at_logon = between(xml, "<LogonTrigger>", "</LogonTrigger>")
        .is_some_and(|t| !t.contains("<Enabled>false</Enabled>"));
    let command =
        between(xml, "<Command>", "</Command>").map(|c| unescape(c.trim().trim_matches('"')));
    let arguments = between(xml, "<Arguments>", "</Arguments>")
        .map(|a| unescape(a.trim()))
        .filter(|a| !a.is_empty());
    TaskInfo {
        at_logon,
        command,
        arguments,
    }
}

/// The supervisor next to `exe` (the app or `avdsp`, which ship in one
/// folder with the engine).
pub fn sibling(exe: &Path, name: &str) -> Option<PathBuf> {
    exe.parent().map(|d| d.join(name))
}

#[cfg(windows)]
pub mod task;

pub mod web;
