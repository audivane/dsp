//! `avdsp web setup` and `avdsp web off`: the parts every platform shares
//! (arguments, the step report, running commands, the engine's ceiling and
//! the gateway's pairing reply). The steps themselves are per platform:
//! Linux in `setup_linux` (systemd user units, lingering, the `audio` group,
//! rtkit), Windows in `setup_windows` (scheduled tasks and a firewall rule).

use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::io::Write;
use std::time::{Duration, Instant};

#[derive(clap::Args, Debug)]
pub struct SetupArgs {
    /// Set the engine's volume ceiling, in dB (-120 to 0), or `none` to
    /// remove it. No device, the phone included, can set the volume above it.
    #[arg(long, value_name = "DB|none", allow_hyphen_values = true, value_parser = parse_ceiling)]
    pub ceiling: Option<Ceiling>,
    /// Draw the pairing QR code for a light terminal background.
    #[arg(long)]
    pub invert: bool,
    /// Whether setup may open the gateway's port in the firewall: `ask`
    /// first, `open` without asking, or `skip` to leave the firewall alone.
    /// On Linux `ask` asks only in a terminal and without one changes
    /// nothing. On Windows `ask` and `open` are the same: the administrator
    /// prompt is the question, with or without a terminal.
    #[arg(long, value_enum, default_value_t = Firewall::Ask)]
    pub firewall: Firewall,
}

#[derive(clap::Args, Debug)]
pub struct OffArgs {
    /// Whether to close the gateway's port in the firewall again: `ask`
    /// first, `open` to close it without asking, or `skip` to leave the
    /// firewall alone. On Linux `ask` asks only in a terminal and without
    /// one changes nothing. On Windows `ask` and `open` are the same: the
    /// administrator prompt is the question, with or without a terminal.
    /// The default is `ask`, and `skip` with `--json`.
    #[arg(long, value_enum)]
    pub firewall: Option<Firewall>,
    /// Print one JSON object and nothing else, and ask nothing.
    #[arg(long)]
    pub json: bool,
}

impl OffArgs {
    /// `--firewall` as given, else `ask` (`skip` with `--json`).
    pub(super) fn firewall(&self) -> Firewall {
        self.firewall.unwrap_or(if self.json {
            Firewall::Skip
        } else {
            Firewall::Ask
        })
    }
}

#[derive(clap::Args, Debug)]
pub struct FixArgs {
    /// The step to run, as `avdsp web setup` runs it after a yes. Linux:
    /// `units`, `firewall`, `linger`, `ceiling`; Windows: `autostart`,
    /// `engine`, `firewall`, `ceiling`; both: `restart` (restart the gateway) and `on`
    /// (what a desktop needs to turn phone control on).
    #[arg(value_parser = parse_fix_step)]
    pub step: FixStep,
    /// The volume ceiling for `ceiling` (required) and `on`, in dB (-120 to
    /// 0), or `none` to remove it.
    #[arg(long, value_name = "DB|none", allow_hyphen_values = true, value_parser = parse_ceiling)]
    pub ceiling: Option<Ceiling>,
    /// Print one JSON object and nothing else, and ask nothing.
    #[arg(long)]
    pub json: bool,
}

/// What `avdsp web fix` runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FixStep {
    /// Linux: enable and start both user units.
    Units,
    /// Open the gateway's port in the firewall.
    Firewall,
    /// Linux: turn lingering on.
    Linger,
    /// Set or remove the volume ceiling.
    Ceiling,
    /// Windows: the engine's task starts it at sign-in, and it runs.
    Autostart,
    /// Windows: start the engine through its task.
    Engine,
    /// Restart the gateway (after an upgrade).
    Restart,
    /// Turn phone control on for a desktop: Linux the units, then the
    /// firewall; Windows the firewall rule, then the gateway's task.
    On,
}

impl FixStep {
    const ALL: [FixStep; 8] = [
        FixStep::Units,
        FixStep::Firewall,
        FixStep::Linger,
        FixStep::Ceiling,
        FixStep::Autostart,
        FixStep::Engine,
        FixStep::Restart,
        FixStep::On,
    ];

    pub(super) fn id(self) -> &'static str {
        match self {
            FixStep::Units => "units",
            FixStep::Firewall => "firewall",
            FixStep::Linger => "linger",
            FixStep::Ceiling => "ceiling",
            FixStep::Autostart => "autostart",
            FixStep::Engine => "engine",
            FixStep::Restart => "restart",
            FixStep::On => "on",
        }
    }

    /// The step with this id, when `fix` runs it on `platform`.
    pub(super) fn parse(platform: &str, id: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|s| s.id() == id && fix_steps(platform).contains(&id))
    }
}

/// The step ids `fix` accepts on `platform` (`linux` or `windows`). `check`
/// sets `can_fix` only on steps with one of these ids.
pub(super) fn fix_steps(platform: &str) -> &'static [&'static str] {
    match platform {
        "linux" => &["units", "firewall", "linger", "ceiling", "restart", "on"],
        "windows" => &[
            "autostart",
            "engine",
            "firewall",
            "ceiling",
            "restart",
            "on",
        ],
        _ => &[],
    }
}

/// This system's name in the report.
const PLATFORM: &str = if cfg!(windows) { "windows" } else { "linux" };

fn parse_fix_step(id: &str) -> Result<FixStep, String> {
    FixStep::parse(PLATFORM, id).ok_or_else(|| {
        format!(
            "`{id}` is not a step `avdsp web fix` runs here; it runs {}",
            fix_steps(PLATFORM).join(", ")
        )
    })
}

/// Bad usage `clap` cannot see: `--ceiling` belongs to `ceiling` (which
/// needs it) and `on`.
fn fix_usage(args: &FixArgs) -> Option<&'static str> {
    match (args.step, args.ceiling) {
        (FixStep::Ceiling, None) => Some("`avdsp web fix ceiling` needs `--ceiling <dB|none>`"),
        (FixStep::Ceiling | FixStep::On, _) | (_, None) => None,
        _ => Some("`--ceiling` goes only with `ceiling` and `on`"),
    }
}

#[derive(clap::Args, Debug)]
pub struct CheckArgs {
    /// Print one JSON object and nothing else.
    #[arg(long)]
    pub json: bool,
}

/// What `setup` and `off` may do to the firewall.
#[derive(clap::ValueEnum, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Firewall {
    /// Ask first. On Linux only in a terminal (without one, change
    /// nothing); on Windows the administrator prompt is the question.
    #[default]
    Ask,
    /// Change it without asking.
    Open,
    /// Leave it alone.
    Skip,
}

/// `setup` acts; `check` runs the same steps, changes nothing and says
/// what `setup` would do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Mode {
    Setup,
    Check,
}

/// A volume ceiling from the command line: `None` removes it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Ceiling(pub Option<f64>);

pub(crate) fn parse_ceiling(s: &str) -> Result<Ceiling, String> {
    use audivane_protocol::ipc::{VOLUME_MAX_DB, VOLUME_MIN_DB};
    let crate::ctl::OptDb(db) = crate::ctl::parse_opt_db(s)?;
    match db {
        Some(v) if !(VOLUME_MIN_DB..=VOLUME_MAX_DB).contains(&v) => Err(format!(
            "the ceiling must be between {VOLUME_MIN_DB} and {VOLUME_MAX_DB} dB, got {s}"
        )),
        _ => Ok(Ceiling(db)),
    }
}

pub fn setup(args: SetupArgs) -> Result<i32> {
    #[cfg(target_os = "linux")]
    {
        super::setup_linux::setup(args)
    }
    #[cfg(windows)]
    {
        super::setup_windows::setup(args)
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        let _ = args;
        anyhow::bail!("{}", not_available("setup"))
    }
}

pub fn check(args: CheckArgs) -> Result<i32> {
    #[cfg(target_os = "linux")]
    {
        super::setup_linux::check(args)
    }
    #[cfg(windows)]
    {
        super::setup_windows::check(args)
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        let _ = args;
        anyhow::bail!("{}", not_available("check"))
    }
}

pub fn fix(args: FixArgs) -> Result<i32> {
    if let Some(e) = fix_usage(&args) {
        eprintln!("avdsp: {e}");
        return Ok(2);
    }
    #[cfg(target_os = "linux")]
    {
        super::setup_linux::fix(args)
    }
    #[cfg(windows)]
    {
        super::setup_windows::fix(args)
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        anyhow::bail!("{}", not_available("fix"))
    }
}

pub fn off(args: OffArgs) -> Result<i32> {
    #[cfg(target_os = "linux")]
    {
        super::setup_linux::off(args)
    }
    #[cfg(windows)]
    {
        super::setup_windows::off(args)
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        let _ = args;
        anyhow::bail!("{}", not_available("off"))
    }
}

/// The Windows installer's steps for the gateway (`avdsp web installer`,
/// hidden): see `packaging/windows/hooks.nsh`.
#[derive(clap::ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum InstallerStep {
    /// Before files are replaced: end the gateway if its task runs it.
    Stop,
    /// After an install: start the gateway again if its task exists.
    Start,
    /// Before an uninstall removes the files: remove the task and the
    /// firewall rule.
    Remove,
}

pub fn installer(step: InstallerStep) -> Result<i32> {
    #[cfg(windows)]
    {
        super::setup_windows::installer(step)
    }
    #[cfg(not(windows))]
    {
        let _ = step;
        anyhow::bail!("`avdsp web installer` is for the Windows installer")
    }
}

#[cfg_attr(any(target_os = "linux", windows), allow(dead_code))]
fn not_available(verb: &str) -> String {
    format!("`avdsp web {verb}` is only available on Linux and Windows.")
}

/// What a command printed and how it ended. `code` is None when it could not
/// run at all (not installed) or was killed.
#[derive(Clone, Debug, Default)]
pub(super) struct Out {
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

#[cfg_attr(not(any(target_os = "linux", windows)), allow(dead_code))]
impl Out {
    pub(super) fn ok(&self) -> bool {
        self.code == Some(0)
    }

    /// The first line of stderr (else stdout), for a failure message.
    pub(super) fn why(&self) -> String {
        let pick = |s: &str| {
            s.lines()
                .map(str::trim)
                .find(|l| !l.is_empty())
                .map(str::to_string)
        };
        pick(&self.stderr)
            .or_else(|| pick(&self.stdout))
            .unwrap_or_else(|| match self.code {
                None => "the command could not run".into(),
                Some(c) => format!("exit code {c}"),
            })
    }
}

/// Run a program and wait for it.
#[cfg_attr(not(any(target_os = "linux", windows)), allow(dead_code))]
pub(super) fn run_program(program: &str, args: &[&str]) -> Out {
    match std::process::Command::new(program)
        .args(args)
        .stdin(std::process::Stdio::null())
        .output()
    {
        Ok(o) => Out {
            code: o.status.code(),
            stdout: String::from_utf8_lossy(&o.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&o.stderr).into_owned(),
        },
        Err(e) => Out {
            code: None,
            stdout: String::new(),
            stderr: format!("{program}: {e}"),
        },
    }
}

/// The gateway's port from `<config dir>/web.json`, as the gateway reads
/// it: a missing or broken file means the default.
#[cfg_attr(not(any(target_os = "linux", windows)), allow(dead_code))]
pub(super) fn port_from(text: Option<&str>) -> u16 {
    text.and_then(|t| serde_json::from_str::<Value>(t).ok())
        .and_then(|v| v.get("port").and_then(Value::as_u64))
        .and_then(|p| u16::try_from(p).ok())
        .filter(|p| *p != 0)
        .unwrap_or(7380)
}

/// The port in `web.json`, or the default.
#[cfg_attr(not(any(target_os = "linux", windows)), allow(dead_code))]
pub(super) fn configured_port() -> u16 {
    let text = audivane_platform::paths::config_dir()
        .and_then(|d| std::fs::read_to_string(d.join("web.json")).ok());
    port_from(text.as_deref())
}

/// Retry `f` every 250 ms until it works or `wait` has passed.
pub(super) fn wait_until<T>(
    wait: Duration,
    mut f: impl FnMut() -> Result<T, String>,
) -> Result<T, String> {
    let deadline = Instant::now() + wait;
    loop {
        match f() {
            Ok(v) => return Ok(v),
            Err(e) if Instant::now() >= deadline => return Err(e),
            Err(_) => std::thread::sleep(Duration::from_millis(250)),
        }
    }
}

fn ctl_err(e: crate::ctl::CtlError) -> String {
    match e {
        crate::ctl::CtlError::Rpc(e) => e.message,
        crate::ctl::CtlError::Other(e) => e.to_string(),
    }
}

/// Set the engine's volume ceiling when `set` is given, then return the
/// ceiling in force. Waits up to `wait` for the engine to answer.
#[cfg_attr(not(any(target_os = "linux", windows)), allow(dead_code))]
pub(super) fn engine_ceiling(set: Option<Ceiling>, wait: Duration) -> Result<Option<f64>, String> {
    use audivane_protocol::ipc::{Call, EngineConfig};
    let mut client = wait_until(wait, || {
        crate::ctl::Client::connect(None).map_err(|e| e.to_string())
    })?;
    let read = |client: &mut crate::ctl::Client| -> Result<EngineConfig, String> {
        let v = client.call(Call::GetConfig).map_err(ctl_err)?;
        serde_json::from_value(v).map_err(|e| e.to_string())
    };
    let mut cfg = read(&mut client)?;
    if let Some(Ceiling(db)) = set {
        cfg.volume.max_volume_db = db;
        client.call(Call::SetConfig(cfg)).map_err(ctl_err)?;
        cfg = read(&mut client)?;
    }
    Ok(cfg.volume.max_volume_db)
}

/// A call on the gateway's admin socket. Waits up to `wait` for the socket.
#[cfg_attr(not(any(target_os = "linux", windows)), allow(dead_code))]
fn gateway_call(
    method: &str,
    params: Option<Value>,
    what: &str,
    wait: Duration,
) -> Result<Value, String> {
    let path = super::admin_socket().map_err(|e| e.to_string())?;
    wait_until(wait, || {
        audivane_platform::transport::Stream::connect(&path)
            .map(drop)
            .map_err(|_| format!("nothing answers at {}", path.display()))
    })?;
    super::call(&path, method, params)
        .context(what.to_string())
        .map_err(|e| format!("{e:#}"))
}

/// The gateway's `pair` reply. Waits up to `wait` for its admin socket.
#[cfg_attr(not(any(target_os = "linux", windows)), allow(dead_code))]
pub(super) fn gateway_pair(invert: bool, wait: Duration) -> Result<Value, String> {
    gateway_call("pair", Some(json!({ "invert": invert })), "pairing", wait)
}

/// The port the gateway listens on, from its `status` reply (what
/// `avdsp web status` shows). Waits up to `wait` for its admin socket.
#[cfg_attr(not(any(target_os = "linux", windows)), allow(dead_code))]
pub(super) fn gateway_port(wait: Duration) -> Result<u16, String> {
    let v = gateway_call("status", None, "asking for the gateway's status", wait)?;
    v.get("port")
        .and_then(Value::as_u64)
        .and_then(|p| u16::try_from(p).ok())
        .filter(|p| *p != 0)
        .ok_or_else(|| "the gateway's status names no port".to_string())
}

/// How a step ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum State {
    Ok,
    Note,
    Skip,
    Fail,
}

impl State {
    fn tag(self) -> &'static str {
        match self {
            State::Ok => "ok",
            State::Note => "note",
            State::Skip => "skip",
            State::Fail => "FAIL",
        }
    }

    fn name(self) -> &'static str {
        match self {
            State::Ok => "ok",
            State::Note => "note",
            State::Skip => "skip",
            State::Fail => "fail",
        }
    }
}

/// One line of the report, kept for the closing list and `--json`.
#[derive(Clone, Debug)]
pub(super) struct Step {
    /// A stable short name (`firewall`, `linger`, ...).
    pub id: &'static str,
    pub state: State,
    pub text: String,
    /// The exact commands or steps that fix a failure.
    pub fix: Vec<String>,
    /// A failure (or a note that needs a look) as one item of the closing
    /// list: what to do, no full stop.
    pub todo: Option<String>,
    /// How `setup` does it itself, for the closing list
    /// ("run `avdsp web setup` and answer yes").
    pub offer: Option<String>,
    /// A failure `setup` fixes itself.
    pub can_fix: bool,
}

impl Step {
    /// In the closing list: a failure, or a note with a `todo`.
    fn listed(&self) -> bool {
        self.state == State::Fail || (self.state == State::Note && self.todo.is_some())
    }
}

impl Step {
    /// The closing list's sentence for this failure.
    pub(super) fn todo(&mut self, todo: impl Into<String>) -> &mut Self {
        self.todo = Some(todo.into());
        self
    }

    /// `setup` fixes this itself, the way `offer` says.
    pub(super) fn can_fix(&mut self, offer: Option<&str>) -> &mut Self {
        self.can_fix = true;
        self.offer = offer.map(str::to_string);
        self
    }

    /// `avdsp web fix` fixes this, though the closing list offers no way
    /// (setup's own try already failed, as for lingering).
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(super) fn fixable(&mut self) -> &mut Self {
        self.can_fix = true;
        self
    }
}

/// `headless` for a step only a computer without a desktop login needs,
/// else `needed`.
fn scope(platform: &str, id: &str) -> &'static str {
    match (platform, id) {
        ("linux", "linger" | "sound") | ("windows", "signin") => "headless",
        _ => "needed",
    }
}

/// The step-by-step output of `setup` and `check`: one line per step, the
/// fix under a failed one, then a numbered list of what is left. With
/// `--json` the same steps print as one object at the end instead.
#[cfg_attr(not(any(target_os = "linux", windows)), allow(dead_code))]
pub(super) struct Report<W: Write> {
    out: W,
    mode: Mode,
    json: bool,
    platform: &'static str,
    steps: Vec<Step>,
    /// The gateway's port: the default until a step sets it.
    port: u16,
    /// `unknown` until a step can tell.
    gateway: &'static str,
}

#[cfg_attr(not(any(target_os = "linux", windows)), allow(dead_code))]
impl<W: Write> Report<W> {
    pub(super) fn new(out: W, mode: Mode, platform: &'static str) -> Self {
        Self {
            out,
            mode,
            json: false,
            platform,
            steps: Vec::new(),
            port: 7380,
            gateway: "unknown",
        }
    }

    /// Print nothing until [`Report::finish`], which prints the JSON object.
    pub(super) fn json(mut self, on: bool) -> Self {
        self.json = on;
        self
    }

    pub(super) fn mode(&self) -> Mode {
        self.mode
    }

    /// The gateway's port, for `--json`.
    pub(super) fn set_port(&mut self, port: u16) {
        self.port = port;
    }

    /// `running`, `stopped`, `missing` or `unknown`, for `--json` and the
    /// closing line.
    pub(super) fn set_gateway(&mut self, state: &'static str) {
        self.gateway = state;
    }

    fn push(&mut self, id: &'static str, state: State, text: &str, fix: &[&str]) -> &mut Step {
        if !self.json {
            let mut lines = text.lines();
            let first = lines.next().unwrap_or("");
            let _ = writeln!(self.out, "{:<6}{first}", state.tag());
            for l in lines {
                let _ = writeln!(self.out, "      {l}");
            }
            for (i, f) in fix.iter().enumerate() {
                let tag = if i == 0 { "      fix:" } else { "          " };
                let _ = writeln!(self.out, "{tag} {f}");
            }
            let _ = self.out.flush();
        }
        self.steps.push(Step {
            id,
            state,
            text: text.to_string(),
            fix: fix.iter().map(|f| f.to_string()).collect(),
            todo: None,
            offer: None,
            can_fix: false,
        });
        self.steps.last_mut().expect("just pushed")
    }

    /// A check that passed, or a step that worked.
    pub(super) fn ok(&mut self, id: &'static str, text: &str) {
        self.push(id, State::Ok, text, &[]);
    }

    /// Worth knowing, not a failure.
    pub(super) fn note(&mut self, id: &'static str, text: &str) {
        self.push(id, State::Note, text, &[]);
    }

    /// A note that needs a look: with a `todo` it goes in the closing list,
    /// without failing anything. (Only Linux has such a note.)
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(super) fn note_with(&mut self, id: &'static str, text: &str, fix: &[&str]) -> &mut Step {
        self.push(id, State::Note, text, fix)
    }

    /// A step that could not run because an earlier one failed.
    pub(super) fn skip(&mut self, id: &'static str, text: &str) {
        self.push(id, State::Skip, text, &[]);
    }

    /// A failed check and the exact commands or steps that fix it.
    pub(super) fn fail(&mut self, id: &'static str, text: &str, fix: &[&str]) -> &mut Step {
        self.push(id, State::Fail, text, fix)
    }

    /// Text printed as it is (the pairing output). Not part of `--json`.
    pub(super) fn raw(&mut self, text: &str) {
        if !self.json {
            let _ = write!(self.out, "{text}");
            let _ = self.out.flush();
        }
    }

    /// The report as data: what `check --json` prints.
    pub(super) fn to_json(&self) -> Value {
        let steps: Vec<Value> = self
            .steps
            .iter()
            .map(|s| {
                // Only what `avdsp web fix` runs on this system.
                let can_fix = s.can_fix && s.listed() && fix_steps(self.platform).contains(&s.id);
                let mut v = json!({
                    "id": s.id,
                    "state": s.state.name(),
                    "scope": scope(self.platform, s.id),
                    "text": s.text,
                    "fix": s.fix,
                    "can_fix": can_fix,
                });
                if s.listed() {
                    v["todo"] = json!(todo_of(s));
                }
                v
            })
            .collect();
        json!({
            "api": 1,
            "platform": self.platform,
            "ready": !self.steps.iter().any(|s| s.state == State::Fail),
            "port": self.port,
            "gateway": self.gateway,
            "steps": steps,
        })
    }

    /// The closing text: a numbered list of what is left, or that nothing
    /// is. The exit code is 1 when a step failed.
    pub(super) fn finish(mut self) -> i32 {
        let failed = self.steps.iter().any(|s| s.state == State::Fail);
        // Failures first, then the notes to look at.
        let listed: Vec<&Step> = self
            .steps
            .iter()
            .filter(|s| s.state == State::Fail)
            .chain(
                self.steps
                    .iter()
                    .filter(|s| s.state == State::Note && s.listed()),
            )
            .collect();
        let code = i32::from(failed);
        let text = if self.json {
            format!("{}\n", self.to_json())
        } else {
            closing(self.mode, self.gateway, failed, &listed)
        };
        let _ = write!(self.out, "{text}");
        let _ = self.out.flush();
        code
    }
}

/// The closing list's sentence for a failure: its `todo`, else the first
/// line of its text.
fn todo_of(s: &Step) -> String {
    s.todo.clone().unwrap_or_else(|| {
        s.text
            .lines()
            .next()
            .unwrap_or("")
            .trim_end_matches('.')
            .to_string()
    })
}

/// The list of what is left (`failed`) or, without a failure, that nothing
/// is, with the notes to look at in `listed`.
fn closing(mode: Mode, gateway: &str, failed: bool, listed: &[&Step]) -> String {
    let n = listed.len();
    let things = if n == 1 { "thing" } else { "things" };
    let (head, tail) = match (failed, mode, gateway) {
        (true, ..) => (
            format!("{n} {things} left before a phone can connect"),
            "Then run `avdsp web check` to see that nothing is left.",
        ),
        (false, Mode::Setup, _) => (
            "Done".to_string(),
            "Run `avdsp web pair` to pair another device.",
        ),
        (false, Mode::Check, "running") => (
            "Nothing left to do".to_string(),
            "Pair a phone with `avdsp web pair`.",
        ),
        (false, Mode::Check, _) => (
            "Nothing left to do here".to_string(),
            "Run `avdsp web setup` to start the gateway and pair a phone.",
        ),
    };
    if n == 0 {
        return format!("\n{head}. {tail}\n");
    }
    let mut out = if failed {
        format!("\n{head}:\n")
    } else {
        format!("\n{head}, with {n} {things} to check:\n")
    };
    for (i, s) in listed.iter().enumerate() {
        let todo = todo_of(s);
        let end = match (&s.offer, s.fix.is_empty()) {
            (Some(o), false) => format!(": {o}, or"),
            (Some(o), true) => format!(": {o}."),
            (None, false) => ":".into(),
            (None, true) => ".".into(),
        };
        out.push_str(&format!("{:>2}. {todo}{end}\n", i + 1));
        for f in &s.fix {
            out.push_str(&format!("    {f}\n"));
        }
    }
    out.push_str(tail);
    out.push('\n');
    out
}
