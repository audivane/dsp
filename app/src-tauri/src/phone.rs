//! Phone control: the desktop side of the web gateway (`audivane-web`).
//!
//! - [`call`]: one request on the gateway's local control socket
//!   (`audivane-web.sock` in the runtime folder, see docs/web-gateway.md):
//!   one JSON object per line, `{"id","method","params"?}` answered by
//!   `{"id","ok"}` or `{"id","error":{"code","message"}}`.
//! - [`Watch`]: a connection that sends `watch` and reports each
//!   `{"event":"devices"}` line. It reconnects with backoff after the
//!   gateway stops or restarts, and [`Watch::nudge`] retries at once.
//! - [`resolve_avdsp`] and [`run_cli`]: the `avdsp` installed beside the app
//!   (never from `PATH`), run as `avdsp web check | fix <step> | off --json`
//!   with stdin closed and, on Windows, no console window.
//!
//! Pairing codes are never logged and never passed as process arguments.

use crate::client::{CallError, PathFn};
use audivane_platform::transport::Stream;
use audivane_protocol::ipc::RpcError;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::Shutdown;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

/// The gateway's control socket, in the runtime folder.
pub const ADMIN_SOCKET: &str = "audivane-web.sock";
/// Reply timeout for one request.
pub const CALL_TIMEOUT: Duration = Duration::from_secs(10);
/// The first and the longest wait before the watch connects again.
pub const RETRY_FIRST: Duration = Duration::from_millis(500);
pub const RETRY_MAX: Duration = Duration::from_secs(30);
/// The longest reply line read from the gateway.
const MAX_LINE: u64 = 1 << 20;

/// `<runtime folder>/audivane-web.sock`; None when there is no runtime folder.
pub fn admin_socket() -> Option<PathBuf> {
    audivane_platform::paths::runtime_dir().map(|d| d.join(ADMIN_SOCKET))
}

fn not_running() -> CallError {
    CallError {
        code: CallError::DISCONNECTED,
        message: "Phone control is off (the web gateway is not running).".into(),
    }
}

fn io_error(e: &std::io::Error) -> CallError {
    if matches!(
        e.kind(),
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
    ) {
        CallError {
            code: CallError::TIMEOUT,
            message: "The web gateway did not answer in time.".into(),
        }
    } else {
        CallError {
            code: CallError::DISCONNECTED,
            message: format!("The connection to the web gateway failed: {e}."),
        }
    }
}

/// The `ok` of a reply line, or its error.
fn outcome(line: &str) -> Result<Value, CallError> {
    let v: Value = serde_json::from_str(line.trim()).map_err(|_| CallError {
        code: RpcError::INTERNAL,
        message: "The web gateway sent a reply the app cannot read.".into(),
    })?;
    if let Some(err) = v.get("error") {
        return Err(CallError {
            code: err
                .get("code")
                .and_then(Value::as_i64)
                .and_then(|c| i32::try_from(c).ok())
                .unwrap_or(RpcError::INTERNAL),
            message: err
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("error")
                .to_string(),
        });
    }
    Ok(v.get("ok").cloned().unwrap_or(Value::Null))
}

/// The gateway does not know the method: it is older than the app.
pub fn is_unknown_method(e: &CallError) -> bool {
    e.code == RpcError::INVALID_REQUEST && e.message.contains("unknown method")
}

/// Send one request line.
fn send(stream: &Stream, method: &str, params: Option<Value>) -> Result<(), CallError> {
    let mut req = json!({"id": 1, "method": method});
    if let Some(p) = params {
        req["params"] = p;
    }
    let mut w = stream;
    writeln!(w, "{req}")
        .and_then(|()| w.flush())
        .map_err(|e| io_error(&e))
}

/// Read one line (a reply or an event); None at the end of the connection.
fn read_line(reader: &mut BufReader<Stream>) -> Result<Option<String>, CallError> {
    let mut line = String::new();
    let n = (&mut *reader)
        .take(MAX_LINE)
        .read_line(&mut line)
        .map_err(|e| io_error(&e))?;
    Ok((n > 0).then_some(line))
}

fn closed() -> CallError {
    CallError {
        code: CallError::DISCONNECTED,
        message: "The web gateway closed the connection.".into(),
    }
}

/// One request on the gateway's control socket at `path`.
pub fn call(path: &Path, method: &str, params: Option<Value>) -> Result<Value, CallError> {
    let stream = Stream::connect(path).map_err(|_| not_running())?;
    let _ = stream.set_read_timeout(Some(CALL_TIMEOUT));
    let _ = stream.set_write_timeout(Some(CALL_TIMEOUT));
    send(&stream, method, params)?;
    let mut reader = BufReader::new(stream.try_clone().map_err(|e| io_error(&e))?);
    let line = read_line(&mut reader)?.ok_or_else(closed)?;
    let _ = stream.shutdown(Shutdown::Both);
    outcome(&line)
}

/// What the watch reports.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WatchMsg {
    /// Connected and watching (after a start or a gateway restart).
    Up,
    /// The paired devices changed (pairing, rename, unpair, online).
    Devices,
    /// The connection ended (the gateway stopped or restarted).
    Down,
    /// The gateway has no `watch`: it is older than the app.
    Older,
}

pub type WatchSink = Arc<dyn Fn(WatchMsg) + Send + Sync>;

#[derive(Default)]
struct Ctl {
    stopped: bool,
    nudged: bool,
    stream: Option<Stream>,
}

#[derive(Default)]
struct Shared {
    ctl: Mutex<Ctl>,
    wake: Condvar,
}

impl Shared {
    fn lock(&self) -> std::sync::MutexGuard<'_, Ctl> {
        self.ctl.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Wait up to `d`, or until a nudge or stop. True when stopped.
    fn wait(&self, d: Duration) -> bool {
        let mut c = self.lock();
        if !c.stopped && !c.nudged {
            c = self
                .wake
                .wait_timeout_while(c, d, |c| !c.stopped && !c.nudged)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        c.nudged = false;
        c.stopped
    }
}

/// The `watch` connection, on its own thread until [`Watch::stop`].
pub struct Watch {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl Watch {
    pub fn spawn(path: PathFn, sink: WatchSink) -> Watch {
        let shared = Arc::new(Shared::default());
        let s = shared.clone();
        let thread = std::thread::Builder::new()
            .name("phone-watch".into())
            .spawn(move || watch_loop(&path, &sink, &s))
            .ok();
        Watch { shared, thread }
    }

    /// Connect again now instead of after the backoff (the gateway was
    /// just turned on or restarted).
    pub fn nudge(&self) {
        self.shared.lock().nudged = true;
        self.shared.wake.notify_all();
    }

    /// End the connection and the thread.
    pub fn stop(mut self) {
        self.halt();
    }

    fn halt(&mut self) {
        {
            let mut c = self.shared.lock();
            c.stopped = true;
            if let Some(s) = c.stream.take() {
                let _ = s.shutdown(Shutdown::Both);
            }
        }
        self.shared.wake.notify_all();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.halt();
    }
}

/// How one watch connection ended.
enum Ended {
    /// It never got going: the gateway is not running, or refused.
    NotUp,
    /// The gateway has no `watch`.
    Older,
    /// It was up, then the connection ended.
    Lost,
    Stopped,
}

fn watch_once(path: &Path, sink: &WatchSink, shared: &Shared) -> Ended {
    let Ok(stream) = Stream::connect(path) else {
        return Ended::NotUp;
    };
    {
        let mut c = shared.lock();
        if c.stopped {
            return Ended::Stopped;
        }
        match stream.try_clone() {
            Ok(s) => c.stream = Some(s),
            Err(_) => return Ended::NotUp,
        }
    }
    let _ = stream.set_write_timeout(Some(CALL_TIMEOUT));
    let _ = stream.set_read_timeout(Some(CALL_TIMEOUT));
    let Ok(r) = stream.try_clone() else {
        return Ended::NotUp;
    };
    let mut reader = BufReader::new(r);
    let reply = send(&stream, "watch", None).and_then(|()| read_line(&mut reader));
    if shared.lock().stopped {
        return Ended::Stopped;
    }
    match reply {
        Ok(Some(line)) => match outcome(&line) {
            Ok(_) => {}
            Err(e) if is_unknown_method(&e) => return Ended::Older,
            Err(e) => {
                log::info!("phone control: watch refused: {}", e.message);
                return Ended::NotUp;
            }
        },
        Ok(None) | Err(_) => return Ended::NotUp,
    }
    // The gateway writes only when something changes.
    let _ = stream.set_read_timeout(None);
    sink(WatchMsg::Up);
    while let Ok(Some(line)) = read_line(&mut reader) {
        let event = serde_json::from_str::<Value>(line.trim())
            .ok()
            .and_then(|v| v.get("event").and_then(Value::as_str).map(str::to_string));
        if event.as_deref() == Some("devices") {
            sink(WatchMsg::Devices);
        }
    }
    shared.lock().stream = None;
    if shared.lock().stopped {
        Ended::Stopped
    } else {
        Ended::Lost
    }
}

fn watch_loop(path: &PathFn, sink: &WatchSink, shared: &Shared) {
    let mut wait = RETRY_FIRST;
    loop {
        if shared.lock().stopped {
            return;
        }
        let ended = watch_once(&path(), sink, shared);
        shared.lock().stream = None;
        match ended {
            Ended::Stopped => return,
            Ended::Lost => {
                sink(WatchMsg::Down);
                wait = RETRY_FIRST;
            }
            Ended::Older => {
                sink(WatchMsg::Older);
                // A restart of the gateway nudges; until then, rarely.
                wait = RETRY_MAX;
            }
            Ended::NotUp => {}
        }
        if shared.wait(wait) {
            return;
        }
        wait = (wait * 2).min(RETRY_MAX);
    }
}

/// Why phone control is not available from this app.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Unavailable {
    /// The app runs from the AppImage, which ships without the gateway.
    Appimage,
    /// No `avdsp` or no gateway beside the app (a development build).
    Missing,
}

fn exe_name(stem: &str) -> String {
    if cfg!(windows) {
        format!("{stem}.exe")
    } else {
        stem.to_string()
    }
}

/// The `avdsp` installed with the app at `app_exe`: in the app's folder (the
/// Linux packages put both in `/usr/bin`) or its `bin` folder (Windows), with
/// the gateway program (`audivane-web`) beside it. From an AppImage never:
/// it has no gateway.
pub fn resolve_avdsp(app_exe: &Path, in_appimage: bool) -> Result<PathBuf, Unavailable> {
    if in_appimage {
        return Err(Unavailable::Appimage);
    }
    let dir = app_exe.parent().ok_or(Unavailable::Missing)?;
    [dir.to_path_buf(), dir.join("bin")]
        .into_iter()
        .map(|d| (d.join(exe_name("avdsp")), d.join(exe_name("audivane-web"))))
        .find(|(cli, gw)| cli.is_file() && gw.is_file())
        .map(|(cli, _)| cli)
        .ok_or(Unavailable::Missing)
}

/// A step id `fix` takes: lowercase letters and `_`, so nothing else can
/// reach the command line.
pub fn valid_step(step: &str) -> bool {
    !step.is_empty()
        && step.len() <= 32
        && step.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
}

/// A volume ceiling for `--ceiling`: a dB value in -120..=0, or none.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Ceiling {
    Db(f64),
    Remove,
}

impl Ceiling {
    pub fn from_value(v: &Value) -> Result<Option<Ceiling>, String> {
        match v {
            Value::Null => Ok(None),
            Value::String(s) if s == "none" => Ok(Some(Ceiling::Remove)),
            Value::Number(n) => {
                let db = n.as_f64().unwrap_or(f64::NAN);
                if (-120.0..=0.0).contains(&db) {
                    Ok(Some(Ceiling::Db(db)))
                } else {
                    Err("The ceiling must be between -120 and 0 dB.".into())
                }
            }
            _ => Err("The ceiling must be a number of dB or \"none\".".into()),
        }
    }

    fn arg(self) -> String {
        match self {
            Ceiling::Remove => "--ceiling=none".into(),
            Ceiling::Db(db) => format!("--ceiling={db}"),
        }
    }
}

pub fn check_args() -> Vec<String> {
    ["web", "check", "--json"].map(String::from).to_vec()
}

pub fn fix_args(step: &str, ceiling: Option<Ceiling>) -> Result<Vec<String>, String> {
    if !valid_step(step) {
        return Err(format!("`{step}` is not a step the app can run."));
    }
    let mut a: Vec<String> = ["web", "fix", step].map(String::from).to_vec();
    if let Some(c) = ceiling {
        a.push(c.arg());
    }
    a.push("--json".into());
    Ok(a)
}

pub fn off_args(close_firewall: bool) -> Vec<String> {
    let fw = if close_firewall { "open" } else { "skip" };
    ["web", "off", "--json", "--firewall", fw]
        .map(String::from)
        .to_vec()
}

/// The report `avdsp web ... --json` printed: exit 0 (no step failed) or 1
/// (one did) with one JSON object on stdout. Anything else is an error in
/// the program's own words.
pub fn parse_report(code: Option<i32>, stdout: &str, stderr: &str) -> Result<Value, String> {
    if matches!(code, Some(0 | 1)) {
        let text = stdout.trim();
        let parsed = serde_json::from_str::<Value>(text).ok().or_else(|| {
            text.lines()
                .rev()
                .find_map(|l| serde_json::from_str::<Value>(l.trim()).ok())
        });
        if let Some(v) = parsed.filter(Value::is_object) {
            return Ok(v);
        }
    }
    let tail: Vec<&str> = stderr
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let tail = tail[tail.len().saturating_sub(4)..].join("\n");
    Err(if tail.is_empty() {
        match code {
            Some(c) => format!("avdsp ended with code {c} and no report."),
            None => "avdsp was stopped before it finished.".into(),
        }
    } else {
        tail
    })
}

/// Run `avdsp <args>` with no terminal and stdin closed, and read its report.
pub fn run_cli(avdsp: &Path, args: &[String]) -> Result<Value, String> {
    let mut cmd = std::process::Command::new(avdsp);
    cmd.args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let out = cmd
        .output()
        .map_err(|e| format!("Could not run {}: {e}", avdsp.display()))?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    for l in stderr.lines().filter(|l| !l.trim().is_empty()) {
        log::info!("avdsp {}: {l}", args.get(1).map_or("", String::as_str));
    }
    parse_report(out.status.code(), &stdout, &stderr)
}
