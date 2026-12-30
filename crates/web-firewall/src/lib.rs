//! The web gateway's port in a Linux firewall, firewalld or ufw: the
//! argument lists, in one place, and what the root helper
//! `audivane-web-firewall` does with them.
//!
//! The helper (`src/main.rs`) is the only code that runs these commands as
//! root. `avdsp web` runs the helper once, through `sudo` or `pkexec`, and
//! uses the same lists to print the commands for a user to type.
//!
//! The helper's arguments are exactly `open <port>` or `close <port>`. It
//! finds the firewall that runs, reads firewalld's running and saved rule
//! as root, changes only what differs from what was asked, never reloads,
//! and prints one JSON line ([`Outcome::to_json`]).

/// Where the Linux packages install the helper.
pub const HELPER: &str = "/usr/lib/audivane-dsp/audivane-web-firewall";

/// The lowest port the helper takes: below it are the system's own.
pub const MIN_PORT: u16 = 1024;

/// A firewall the helper knows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Firewalld,
    Ufw,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::Firewalld => "firewalld",
            Kind::Ufw => "ufw",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        [Kind::Firewalld, Kind::Ufw]
            .into_iter()
            .find(|k| k.name() == name)
    }

    pub fn program(self) -> &'static str {
        match self {
            Kind::Firewalld => "firewall-cmd",
            Kind::Ufw => "ufw",
        }
    }

    /// The parts of its rules that open a port, in the order they change.
    pub fn parts(self) -> &'static [Part] {
        match self {
            Kind::Firewalld => &[Part::Now, Part::Kept],
            Kind::Ufw => &[Part::Rule],
        }
    }
}

/// One part of the rules that open the port. firewalld keeps two, read and
/// changed one by one: the running rules (in force now) and the saved ones
/// (loaded at the next restart). ufw keeps one rule for both.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Part {
    Now,
    Kept,
    Rule,
}

impl Part {
    /// Its name in the helper's JSON.
    pub fn name(self) -> &'static str {
        match self {
            Part::Now => "now",
            Part::Kept => "kept",
            Part::Rule => "rule",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        [Part::Now, Part::Kept, Part::Rule]
            .into_iter()
            .find(|p| p.name() == name)
    }

    /// The arguments that open the port. firewalld: never `--reload`, which
    /// drops the running rules other programs added. ufw reports an
    /// existing rule itself.
    pub fn open(self, port: u16) -> Vec<String> {
        let p = format!("{port}/tcp");
        match self {
            Part::Now => vec![format!("--add-port={p}")],
            Part::Kept => vec!["--permanent".into(), format!("--add-port={p}")],
            Part::Rule => vec!["allow".into(), p],
        }
    }

    /// The arguments that close the port again.
    pub fn close(self, port: u16) -> Vec<String> {
        let p = format!("{port}/tcp");
        match self {
            Part::Now => vec![format!("--remove-port={p}")],
            Part::Kept => vec!["--permanent".into(), format!("--remove-port={p}")],
            Part::Rule => vec!["delete".into(), "allow".into(), p],
        }
    }

    /// firewalld's question for this part, answered `yes` or `no` (ufw has
    /// none).
    pub fn query(self, port: u16) -> Vec<String> {
        let q = format!("--query-port={port}/tcp");
        match self {
            Part::Kept => vec!["--permanent".into(), q],
            _ => vec![q],
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Open,
    Close,
}

impl Action {
    pub fn name(self) -> &'static str {
        match self {
            Action::Open => "open",
            Action::Close => "close",
        }
    }

    fn args(self, part: Part, port: u16) -> Vec<String> {
        match self {
            Action::Open => part.open(port),
            Action::Close => part.close(port),
        }
    }
}

/// The helper's arguments: exactly `open <port>` or `close <port>`, the
/// port in plain decimal as it prints (no sign, space or leading zero),
/// from [`MIN_PORT`] to 65535. Anything else is None.
pub fn parse_args<S: AsRef<std::ffi::OsStr>>(args: &[S]) -> Option<(Action, u16)> {
    let [verb, port] = args else {
        return None;
    };
    let action = match verb.as_ref().to_str()? {
        "open" => Action::Open,
        "close" => Action::Close,
        _ => return None,
    };
    let text = port.as_ref().to_str()?;
    if text.is_empty() || text.len() > 5 || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let port: u16 = text.parse().ok()?;
    (port >= MIN_PORT && port.to_string() == text).then_some((action, port))
}

/// What a firewall command printed and how it ended. `code` is None when
/// it was killed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Ran {
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

impl Ran {
    fn ok(&self) -> bool {
        self.code == Some(0)
    }

    /// The first line of stderr (else stdout), for a failure message.
    fn why(&self) -> String {
        let pick = |s: &str| {
            s.lines()
                .map(str::trim)
                .find(|l| !l.is_empty())
                .map(str::to_string)
        };
        pick(&self.stderr)
            .or_else(|| pick(&self.stdout))
            .unwrap_or_else(|| match self.code {
                None => "it was stopped".into(),
                Some(c) => format!("exit code {c}"),
            })
    }
}

/// What the helper found and did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Outcome {
    /// The firewall that runs, if the helper knows it.
    pub firewall: Option<Kind>,
    /// After the run: whether the running rules open the port (None when
    /// unknown). For ufw, its one rule.
    pub now: Option<bool>,
    /// After the run: whether the saved rules open the port.
    pub kept: Option<bool>,
    /// The parts it changed, in order.
    pub changed: Vec<Part>,
    /// The command that failed and why; it stopped there.
    pub error: Option<String>,
}

impl Outcome {
    /// The helper's one line of output.
    pub fn to_json(&self, action: Action, port: u16) -> String {
        let opt = |b: Option<bool>| match b {
            Some(true) => "true",
            Some(false) => "false",
            None => "null",
        };
        let changed: Vec<String> = self
            .changed
            .iter()
            .map(|p| format!("\"{}\"", p.name()))
            .collect();
        format!(
            "{{\"firewall\":{},\"action\":\"{}\",\"port\":{port},\"now\":{},\"kept\":{},\
             \"changed\":[{}],\"error\":{}}}",
            self.firewall
                .map_or("null".to_string(), |k| format!("\"{}\"", k.name())),
            action.name(),
            opt(self.now),
            opt(self.kept),
            changed.join(","),
            self.error
                .as_deref()
                .map_or("null".to_string(), json_string),
        )
    }
}

fn json_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if u32::from(c) < 0x20 => out.push_str(&format!("\\u{:04x}", u32::from(c))),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Find the firewall and open or close `port` in it. `run` runs the
/// firewall's program as root with fixed arguments, or returns None when
/// the program is not installed.
///
/// firewalld (when `firewall-cmd --state` says it runs): both rules are
/// asked for first, then only the parts that differ are changed, the
/// running rule first. ufw (when `ufw status` says it is active): one
/// command, which reports a rule that is already there or missing itself.
/// The first failure ends the run; [`Outcome`] says what was changed by
/// then.
pub fn apply(
    action: Action,
    port: u16,
    run: &mut dyn FnMut(Kind, &[String]) -> Option<Ran>,
) -> Outcome {
    let firewalld = run(Kind::Firewalld, &["--state".to_string()]).is_some_and(|r| r.ok());
    if firewalld {
        return firewalld_apply(action, port, run);
    }
    let ufw = run(Kind::Ufw, &["status".to_string()]).is_some_and(|r| {
        r.ok() && r.stdout.lines().next().map(str::trim) == Some("Status: active")
    });
    if ufw {
        return ufw_apply(action, port, run);
    }
    Outcome::default()
}

fn shown(kind: Kind, args: &[String]) -> String {
    format!("{} {}", kind.program(), args.join(" "))
}

fn failed(kind: Kind, args: &[String], ran: Option<&Ran>) -> String {
    let why = ran.map_or_else(|| "it is not installed".to_string(), Ran::why);
    format!("`{}` failed ({why})", shown(kind, args))
}

fn firewalld_apply(
    action: Action,
    port: u16,
    run: &mut dyn FnMut(Kind, &[String]) -> Option<Ran>,
) -> Outcome {
    let kind = Kind::Firewalld;
    let mut out = Outcome {
        firewall: Some(kind),
        ..Outcome::default()
    };
    let want = action == Action::Open;
    let mut state = [(Part::Now, None), (Part::Kept, None)];
    for (part, known) in &mut state {
        let args = part.query(port);
        let ran = run(kind, &args);
        *known = match ran.as_ref().map(|r| (r.code, r.stdout.trim())) {
            Some((Some(0), "yes")) => Some(true),
            Some((Some(1), "no")) => Some(false),
            _ => {
                out.error = Some(failed(kind, &args, ran.as_ref()));
                break;
            }
        };
    }
    if out.error.is_none() {
        for (part, known) in &mut state {
            if *known == Some(want) {
                continue;
            }
            let args = action.args(*part, port);
            let ran = run(kind, &args);
            if ran.as_ref().is_some_and(Ran::ok) {
                *known = Some(want);
                out.changed.push(*part);
            } else {
                out.error = Some(failed(kind, &args, ran.as_ref()));
                break;
            }
        }
    }
    out.now = state[0].1;
    out.kept = state[1].1;
    out
}

fn ufw_apply(
    action: Action,
    port: u16,
    run: &mut dyn FnMut(Kind, &[String]) -> Option<Ran>,
) -> Outcome {
    let kind = Kind::Ufw;
    let mut out = Outcome {
        firewall: Some(kind),
        ..Outcome::default()
    };
    let args = action.args(Part::Rule, port);
    let ran = run(kind, &args);
    match ran.as_ref() {
        Some(r) if r.ok() => {
            // "Skipping adding existing rule", "Could not delete
            // non-existent rule" (the helper runs it with LC_ALL=C).
            let text = format!("{}\n{}", r.stdout, r.stderr);
            let missing = text.contains("non-existent");
            if !text.contains("Skipping") && !missing {
                out.changed.push(Part::Rule);
            }
            // A delete that found no rule says nothing of other rules,
            // such as `allow N` for both protocols: unknown, not closed.
            let open = (!missing).then_some(action == Action::Open);
            out.now = open;
            out.kept = open;
        }
        _ => out.error = Some(failed(kind, &args, ran.as_ref())),
    }
    out
}

#[cfg(test)]
mod tests;
