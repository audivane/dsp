//! The gateway's port in a Linux firewall: firewalld or ufw.
//!
//! `setup` reads whether the port is open and, when it is not known to be,
//! opens it after asking (`--firewall ask`, the default), without asking
//! (`open`) or never (`skip`). `off` offers to close it again. `check` only
//! reads. firewalld's runtime and permanent rules are two facts, read and
//! changed one by one, so a half done change is finished or reported.
//!
//! The rule is the port in firewalld's default zone (or a ufw rule), so it
//! applies on every network that uses that zone: firewalld has no setting
//! that follows the local subnet. An interface assigned to another zone
//! stays blocked. The gateway itself refuses peers outside private address
//! ranges and requires pairing.
//!
//! Reading never asks for a password, so it reads only files. firewalld
//! checks every call to its own methods with polkit and lets polkit show a
//! password dialog whatever the caller asks for, so without root setup
//! never calls them: firewalld is found by a bus ping (which the bus
//! library answers), and the runtime rule stays unknown. The permanent rule
//! comes from the default zone's file: `DefaultZone` in
//! `/etc/firewalld/firewalld.conf`, then that zone in
//! `/etc/firewalld/zones`, else in `/usr/lib/firewalld/zones`, all
//! world-readable. A rule this login cannot read is asked for as root only
//! after the user says yes (or with `--firewall open`).
//!
//! Changing the firewall needs root, and goes through one program: the
//! packages' root helper (`/usr/lib/audivane-dsp/audivane-web-firewall`,
//! crate `audivane-web-firewall`), run once per change. With a terminal it
//! runs as `sudo <helper> open <port>`, so sudo asks for the password
//! there; without one (the desktop app, `--json`) as `pkexec <helper> open
//! <port>`, which shows the desktop's password dialog with the polkit
//! action `org.audivane.dsp.web-firewall`. As root the helper reads
//! firewalld's running and saved rule, changes only what is missing (or,
//! to close, what is there) and says what it found and changed. sudo and
//! pkexec go by their absolute path in the system's own folders, and no
//! shell is involved. Without a terminal pkexec runs with
//! `--disable-internal-agent`, so it never reads a controlling terminal.
//! Without the helper (the AppImage, a development build), sudo or pkexec,
//! or a password dialog, the step fails with the commands to type. A port
//! outside 1024 to 65535 is refused before anything is elevated.
//!
//! ufw's rules need root to read. After the helper opened the port in ufw,
//! a small record in this user's state folder (`web-firewall.json`:
//! firewall and port) stands in for them, as firewalld's saved rule does:
//! with a record for the current port nothing is asked again. A close
//! that worked removes it; a missing, unreadable or stale record means
//! unknown.

use super::setup::{Firewall, Mode, Out, Report, State};
use super::setup_linux::Host;
pub(super) use audivane_web_firewall::{Action, HELPER, Kind, MIN_PORT, Part};
use serde_json::Value;
use std::io::Write;
use std::path::Path;

/// What the firewall step may do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Act {
    /// Change nothing (`check`, `--firewall skip`).
    Skip,
    /// Ask first, in a terminal only (`--firewall ask`).
    Ask,
    /// As after a yes (`avdsp web fix`): a saved rule that opens the port
    /// is enough, and asks nothing.
    Yes,
    /// Act, and also check the running rule behind a saved one
    /// (`--firewall open`).
    Always,
}

impl From<Firewall> for Act {
    fn from(f: Firewall) -> Self {
        match f {
            Firewall::Skip => Act::Skip,
            Firewall::Ask => Act::Ask,
            Firewall::Open => Act::Always,
        }
    }
}

/// The commands for a user to type.
fn by_hand(kind: Kind, commands: &[Vec<String>]) -> Vec<String> {
    commands
        .iter()
        .map(|a| format!("sudo {} {}", kind.program(), a.join(" ")))
        .collect()
}

/// firewalld's name on the system bus.
const BUS_NAME: &str = "org.fedoraproject.FirewallD1";

/// The firewall that runs, if it is one setup knows. Without systemd's
/// word, firewalld's name on the bus answering a ping, which the bus
/// library answers itself, not firewalld's code, so it never asks polkit.
/// It never starts firewalld and never allows a password prompt. This is
/// the only bus call to firewalld made without root: firewalld checks its
/// own methods with polkit and allows a password dialog whatever the
/// caller asks for (`firewall-cmd --state` goes through those too).
pub(super) fn detect(host: &dyn Host) -> Option<Kind> {
    let active = |unit: &str| host.run("systemctl", &["is-active", unit]).stdout.trim() == "active";
    let ping = || {
        host.run(
            "busctl",
            &[
                "--system",
                "--auto-start=no",
                "--allow-interactive-authorization=no",
                "call",
                BUS_NAME,
                "/",
                "org.freedesktop.DBus.Peer",
                "Ping",
            ],
        )
        .ok()
    };
    if active("firewalld") || ping() {
        return Some(Kind::Firewalld);
    }
    (active("ufw") && ufw_enabled(host)).then_some(Kind::Ufw)
}

/// ufw's unit stays active while ufw is turned off (Ubuntu's default); its
/// settings file says whether it is on. Unreadable: assume it is.
fn ufw_enabled(host: &dyn Host) -> bool {
    let Some(text) = host.read(Path::new("/etc/ufw/ufw.conf")) else {
        return true;
    };
    text.lines().any(|l| {
        l.trim().strip_prefix("ENABLED=").is_some_and(|v| {
            v.trim()
                .trim_matches(['"', '\''])
                .eq_ignore_ascii_case("yes")
        })
    })
}

/// Whether a part opens the port, as far as this login can tell.
#[derive(Clone, Debug, PartialEq)]
enum Known {
    Open,
    Blocked,
    /// The rules cannot be read (why, or empty for ufw).
    Unknown(String),
}

/// Each part of the rules and what is known of it.
type Parts = Vec<(Part, Known)>;

/// Why firewalld's runtime rule is unknown before the user says yes.
const NOW_UNREAD: &str = "its running rules are read only as root";

/// What the default zone says, now and after a restart, read without
/// asking for a password: files only. firewalld's runtime rule is never
/// read without root, since any call to firewalld's own methods may show
/// a password dialog. A port opened in another zone bound to the network
/// interface reads as blocked; setup accepts that rather than walking the
/// zones. ufw's rules need root to read.
fn read(host: &dyn Host, kind: Kind, port: u16) -> Parts {
    kind.parts()
        .iter()
        .map(|&part| {
            let known = match part {
                Part::Now => Known::Unknown(NOW_UNREAD.into()),
                Part::Kept => read_kept(host, port),
                Part::Rule => Known::Unknown(String::new()),
            };
            (part, known)
        })
        .collect()
}

/// firewalld's saved settings.
const CONF: &str = "/etc/firewalld/firewalld.conf";
/// Zones saved by the administrator; a file here replaces the zone of the
/// same name in `VENDOR_ZONES`.
const ZONES: &str = "/etc/firewalld/zones";
/// Zones shipped with firewalld or other packages.
const VENDOR_ZONES: &str = "/usr/lib/firewalld/zones";

/// firewalld's permanent rule, from the default zone's file as firewalld
/// picks it: the one in `/etc/firewalld/zones` when there is one, else the
/// one in `/usr/lib/firewalld/zones`. With neither, firewalld falls back to
/// another zone, so the rule is not known.
fn read_kept(host: &dyn Host, port: u16) -> Known {
    let zone = match default_zone(host) {
        Ok(z) => z,
        Err(why) => return Known::Unknown(why),
    };
    let file = format!("{zone}.xml");
    let saved = Path::new(ZONES).join(&file);
    let path = if host.missing(&saved) {
        let vendor = Path::new(VENDOR_ZONES).join(&file);
        if host.missing(&vendor) {
            return Known::Unknown(format!("the default zone {zone} has no file"));
        }
        vendor
    } else {
        saved
    };
    match host.read(&path).map(|xml| zone_opens(&xml, port)) {
        Some(Some(true)) => Known::Open,
        Some(Some(false)) => Known::Blocked,
        Some(None) => Known::Unknown(format!(
            "{} holds XML this check does not read",
            path.display()
        )),
        None => Known::Unknown(format!("{} cannot be read", path.display())),
    }
}

/// The default zone's name from `DefaultZone` in firewalld's settings,
/// read as firewalld reads it: each line split at the first `=`, key and
/// value trimmed, the first one counting. No file or no such line: `public`,
/// firewalld's own default.
fn default_zone(host: &dyn Host) -> Result<String, String> {
    let Some(conf) = host.read(Path::new(CONF)) else {
        if host.missing(Path::new(CONF)) {
            return Ok("public".into());
        }
        return Err(format!("{CONF} cannot be read"));
    };
    let set = conf
        .lines()
        .map(str::trim)
        .filter(|l| !l.starts_with(['#', ';']))
        .filter_map(|l| l.split_once('='))
        .filter(|(k, _)| k.trim() == "DefaultZone")
        .map(|(_, v)| v.trim())
        .next();
    let Some(z) = set else {
        return Ok("public".into());
    };
    // firewalld takes the value as written, quotes included: a quoted name
    // is no zone's name, so it is not guessed at here.
    let fine = !z.is_empty()
        && z.chars()
            .all(|c| c.is_ascii_alphanumeric() || "_-+.".contains(c))
        && !z.starts_with('.');
    if fine {
        Ok(z.to_string())
    } else {
        Err(format!("{CONF} names no usable default zone"))
    }
}

/// Whether a zone file opens `port` over TCP: a `<port>` element that is a
/// direct child of `<zone>` (not of a rich rule, nor a `forward-port` or
/// `source-port`) with that number or a range holding it. None where this
/// small reader could get it wrong: a CDATA section, a document type (which
/// may define entities), a `<port>` whose attributes hold a character
/// reference such as `&#48;`, or the port nested somewhere other than
/// directly in `<zone>` or in a rich rule.
pub(super) fn zone_opens(xml: &str, port: u16) -> Option<bool> {
    let mut text = xml;
    // The open elements, outermost first.
    let mut open: Vec<&str> = Vec::new();
    let mut found = false;
    while let Some(at) = text.find('<') {
        text = &text[at + 1..];
        if let Some(rest) = text.strip_prefix("!--") {
            text = rest.find("-->").map_or("", |e| &rest[e + 3..]);
            continue;
        }
        if text.starts_with('!') {
            // CDATA or a document type.
            return None;
        }
        if let Some(rest) = text.strip_prefix('?') {
            text = rest.find("?>").map_or("", |e| &rest[e + 2..]);
            continue;
        }
        let end = tag_end(text);
        let tag = &text[..end];
        text = &text[end..];
        if let Some(name) = tag.strip_prefix('/') {
            let name = name.trim();
            if let Some(i) = open.iter().rposition(|n| *n == name) {
                open.truncate(i);
            }
            continue;
        }
        let name_end = tag
            .find(|c: char| c.is_whitespace() || c == '/')
            .unwrap_or(tag.len());
        let (name, attrs) = tag.split_at(name_end);
        let empty = attrs.trim_end().ends_with('/');
        if name == "port" {
            if attrs.contains('&') {
                return None;
            }
            let attrs = attributes(attrs);
            let get = |k: &str| attrs.iter().find(|(n, _)| *n == k).map(|(_, v)| *v);
            if get("protocol") == Some("tcp") && get("port").is_some_and(|p| holds(p, port)) {
                if open.as_slice() == ["zone"] {
                    found = true;
                } else if !open.contains(&"rule") {
                    // firewalld counts a port nested in anything but a
                    // rich rule; no tool writes one there, so it is left
                    // to the root query.
                    return None;
                }
            }
        }
        if !empty {
            open.push(name);
        }
    }
    Some(found)
}

/// Where a tag that starts at `s` ends: its `>`, outside quoted values.
fn tag_end(s: &str) -> usize {
    let mut quote = None;
    for (i, c) in s.char_indices() {
        match (quote, c) {
            (None, '"' | '\'') => quote = Some(c),
            (Some(q), _) if c == q => quote = None,
            (None, '>') => return i,
            _ => {}
        }
    }
    s.len()
}

/// A tag's `name="value"` pairs, with either quote.
fn attributes(mut s: &str) -> Vec<(&str, &str)> {
    let mut found = Vec::new();
    loop {
        s = s.trim_start();
        let Some(eq) = s.find('=') else {
            return found;
        };
        let name = s[..eq].trim();
        let rest = s[eq + 1..].trim_start();
        let Some(q) = rest.chars().next().filter(|c| *c == '"' || *c == '\'') else {
            return found;
        };
        let rest = &rest[1..];
        let Some(close) = rest.find(q) else {
            return found;
        };
        found.push((name, &rest[..close]));
        s = &rest[close + 1..];
    }
}

/// Whether `7380`, `7000-8000` (or firewalld's older `7000:8000`) holds
/// `port`.
fn holds(spec: &str, port: u16) -> bool {
    let num = |s: &str| s.trim().parse::<u16>().ok();
    match spec.split_once(['-', ':']) {
        Some((a, b)) => matches!((num(a), num(b)), (Some(a), Some(b)) if a <= port && port <= b),
        None => num(spec) == Some(port),
    }
}

/// The parts that are not known to be open.
fn missing(parts: &Parts) -> Vec<Part> {
    parts
        .iter()
        .filter(|(_, k)| *k != Known::Open)
        .map(|(p, _)| *p)
        .collect()
}

/// The commands that open `parts`, for a user to type.
fn open_lines(kind: Kind, port: u16, parts: &[Part]) -> Vec<String> {
    by_hand(
        kind,
        &parts.iter().map(|p| p.open(port)).collect::<Vec<_>>(),
    )
}

/// firewalld with one part open and the other blocked, in words; None
/// otherwise.
fn half_open(kind: Kind, port: u16, parts: &Parts) -> Option<String> {
    let name = kind.name();
    let get = |want: Part| parts.iter().find(|(p, _)| *p == want).map(|(_, k)| k);
    match (get(Part::Now)?, get(Part::Kept)?) {
        (Known::Open, Known::Blocked) => Some(format!(
            "The firewall ({name}) lets port {port} in now, but not after a restart: the \
             permanent rule is missing."
        )),
        (Known::Blocked, Known::Open) => Some(format!(
            "The firewall ({name}) blocks port {port} now, though it opens it after a restart: \
             the runtime rule is missing."
        )),
        _ => None,
    }
}

const OFFER: &str = "run `avdsp web setup` and answer yes";

/// The record's file name in this user's state folder.
pub(super) const RECORD: &str = "web-firewall.json";

/// Whether the record says Audivane opened `port` in `kind`. Only ufw is
/// recorded: firewalld's saved rule is read from its files.
fn recorded(host: &dyn Host, kind: Kind, port: u16) -> bool {
    kind == Kind::Ufw
        && host
            .record()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
            .is_some_and(|v| {
                v.get("firewall").and_then(Value::as_str) == Some(kind.name())
                    && v.get("port").and_then(Value::as_u64) == Some(u64::from(port))
            })
}

/// Write the record after the helper opened `port` in ufw, or remove it
/// after a close (`open` false). firewalld is not recorded.
fn remember(host: &dyn Host, kind: Kind, port: u16, open: bool) {
    if kind != Kind::Ufw {
        return;
    }
    if open {
        let text = serde_json::json!({ "firewall": kind.name(), "port": port }).to_string();
        host.set_record(Some(&text));
    } else {
        host.set_record(None);
    }
}

/// The firewall step of `setup` and `check`.
pub(super) fn step(host: &dyn Host, r: &mut Report<impl Write>, kind: Kind, port: u16, act: Act) {
    let name = kind.name();
    let mut parts = read(host, kind, port);
    let check = r.mode() == Mode::Check;
    // The saved rule is enough unless the user asked for the port to be
    // opened: then the running rule is asked for as root, and added.
    let saved = matches!(parts.as_slice(), [_, (Part::Kept, Known::Open)]);
    if saved && (check || act != Act::Always) {
        r.ok(
            "firewall",
            &format!(
                "The firewall ({name}) keeps port {port} open in its saved rules. This login \
                 cannot read the running rules; if a phone cannot connect, run `sudo \
                 firewall-cmd --add-port={port}/tcp`."
            ),
        );
        return;
    }
    // ufw's rules need root to read: Audivane's own record of opening the
    // port stands in for them.
    if recorded(host, kind, port) && (check || act != Act::Always) {
        r.ok(
            "firewall",
            &format!(
                "Audivane opened port {port} in the firewall ({name}). This login cannot see \
                 ufw's rules without administrator rights; if a phone cannot connect, run \
                 `sudo ufw allow {port}/tcp`."
            ),
        );
        return;
    }
    let act = !check
        && match act {
            Act::Skip => false,
            Act::Yes | Act::Always => true,
            Act::Ask => host.is_terminal() && host.ask(&question(kind, port, &parts)),
        };
    let todo = format!("Open port {port} in the firewall");
    if act {
        match open(host, kind, port, &mut parts) {
            Ok(added) if added.is_empty() => r.ok(
                "firewall",
                &format!("The firewall ({name}) lets port {port} in."),
            ),
            Ok(added) => {
                let text = match added.as_slice() {
                    [Part::Now] => format!(
                        "Opened port {port} in the firewall ({name}) now. It already opened \
                         after a restart."
                    ),
                    [Part::Kept] => format!(
                        "Kept port {port} open in the firewall ({name}) after a restart. It was \
                         already open now."
                    ),
                    _ => format!(
                        "Opened port {port} in the firewall ({name}), now and after a restart."
                    ),
                };
                r.ok("firewall", &text);
            }
            Err(why) => {
                let mut text =
                    format!("Could not open port {port} in the firewall ({name}): {why}.");
                if let Some(half) = half_open(kind, port, &parts) {
                    text.push('\n');
                    text.push_str(&half);
                }
                let fix = open_lines(kind, port, &missing(&parts));
                let fix: Vec<&str> = fix.iter().map(String::as_str).collect();
                r.fail("firewall", &text, &fix)
                    .todo(todo)
                    .can_fix(Some(OFFER));
            }
        }
        return;
    }
    let then = if check {
        " `avdsp web setup` opens it after asking."
    } else {
        ""
    };
    let fix = open_lines(kind, port, &missing(&parts));
    let fix: Vec<&str> = fix.iter().map(String::as_str).collect();
    let unknown: Vec<&str> = parts
        .iter()
        .filter_map(|(_, k)| match k {
            Known::Unknown(why) if !why.is_empty() => Some(why.as_str()),
            _ => None,
        })
        .collect();
    let unknown = (!unknown.is_empty()).then(|| unknown.join("; "));
    match (kind, unknown) {
        (Kind::Firewalld, Some(why)) => {
            r.fail(
                "firewall",
                &format!(
                    "firewalld is running and setup cannot see its rules from this login \
                     ({why}). Its default zone blocks port {port} unless someone opened it, so \
                     phones and other computers may not reach this box.{then}"
                ),
                &fix,
            )
            .todo(todo)
            .can_fix(Some(OFFER));
        }
        // ufw's rules need root to read, so a blocked port is not known: a
        // note, not a failure, but one the closing list names.
        (Kind::Ufw, _) => {
            r.note_with(
                "firewall",
                &format!(
                    "ufw is running and its rules need root to read, so port {port} may be \
                     blocked."
                ),
                &fix,
            )
            .todo(format!("Check that ufw lets port {port} in"))
            .can_fix(Some(TERMINAL_OFFER));
        }
        (Kind::Firewalld, None) => {
            let text = match half_open(kind, port, &parts) {
                Some(half) => format!("{half}{then}"),
                None => format!(
                    "The firewall ({name}) blocks port {port}, so phones and other computers \
                     cannot reach this box.{then}"
                ),
            };
            r.fail("firewall", &text, &fix)
                .todo(todo)
                .can_fix(Some(OFFER));
        }
    }
}

/// How `setup` answers ufw's open question: only in a terminal.
const TERMINAL_OFFER: &str = "run `avdsp web setup` in a terminal and answer yes";

fn question(kind: Kind, port: u16, parts: &Parts) -> String {
    let name = kind.name();
    let ask = "so phones can connect? This asks for your password.";
    if let Some(half) = half_open(kind, port, parts) {
        return format!("{half} Add it {ask}");
    }
    let why = match kind {
        Kind::Firewalld if !parts.iter().any(|(_, k)| matches!(k, Known::Unknown(_))) => {
            return format!("The firewall ({name}) blocks port {port}. Open it {ask}");
        }
        Kind::Firewalld => "its rules cannot be read from this login",
        Kind::Ufw => "its rules need root to read",
    };
    format!(
        "The firewall ({name}) may block port {port}, and {why}. Check it and open the port if \
         needed, {ask}"
    )
}

/// Open the parts of the port that are not open, through the helper, and
/// return those it opened. `parts` ends as the helper found and left them.
fn open(host: &dyn Host, kind: Kind, port: u16, parts: &mut Parts) -> Result<Vec<Part>, String> {
    let added = helper(host, Action::Open, port)?.update(kind, parts)?;
    remember(host, kind, port, true);
    Ok(added)
}

/// The helper's answer: its one JSON line.
#[derive(Clone, Debug, PartialEq)]
struct Reply {
    firewall: Option<Kind>,
    now: Option<bool>,
    kept: Option<bool>,
    changed: Vec<Part>,
    error: Option<String>,
}

impl Reply {
    /// The last line of `stdout` that is the helper's JSON.
    fn parse(stdout: &str) -> Option<Self> {
        let line = stdout
            .lines()
            .rev()
            .map(str::trim)
            .find(|l| l.starts_with('{'))?;
        let v: Value = serde_json::from_str(line).ok()?;
        let firewall = match v.get("firewall")? {
            Value::Null => None,
            k => Some(Kind::from_name(k.as_str()?)?),
        };
        let changed = v
            .get("changed")?
            .as_array()?
            .iter()
            .map(|p| p.as_str().and_then(Part::from_name))
            .collect::<Option<Vec<_>>>()?;
        Some(Self {
            firewall,
            now: v.get("now").and_then(Value::as_bool),
            kept: v.get("kept").and_then(Value::as_bool),
            changed,
            error: v.get("error").and_then(Value::as_str).map(str::to_string),
        })
    }

    /// Bring `parts` up to what the helper found and left, and return the
    /// parts it changed, or why it stopped.
    fn update(self, kind: Kind, parts: &mut Parts) -> Result<Vec<Part>, String> {
        if self.firewall != Some(kind) {
            let found = self.firewall.map_or("no firewall it knows", Kind::name);
            let changed = if self.changed.is_empty() {
                String::new()
            } else {
                format!(", and changed {found}'s rules")
            };
            return Err(format!(
                "the helper found {found} running, not {}{changed}",
                kind.name()
            ));
        }
        for (part, known) in parts.iter_mut() {
            let found = match part {
                Part::Kept => self.kept,
                Part::Now | Part::Rule => self.now,
            };
            match found {
                Some(true) => *known = Known::Open,
                Some(false) => *known = Known::Blocked,
                None => {}
            }
        }
        match self.error {
            Some(e) => Err(e),
            None => Ok(self.changed),
        }
    }
}

/// The helper's program name, as messages show it.
const HELPER_NAME: &str = "audivane-web-firewall";

/// Run the root helper once: `sudo` on a terminal, else `pkexec`.
fn helper(host: &dyn Host, action: Action, port: u16) -> Result<Reply, String> {
    if port < MIN_PORT {
        return Err(format!(
            "port {port} is outside {MIN_PORT} to 65535, the ports Audivane changes in the \
             firewall"
        ));
    }
    let tty = host.is_terminal();
    let elevator = if tty { "sudo" } else { "pkexec" };
    if !host.exists(Path::new(HELPER)) {
        return Err(format!(
            "the firewall helper {HELPER} is not installed (the Linux packages include it, the \
             AppImage and development builds do not)"
        ));
    }
    let via = host
        .which(elevator)
        .ok_or_else(|| format!("{elevator} is not installed"))?;
    let port_text = port.to_string();
    let out = if tty {
        host.run_attached(&via, &[HELPER, action.name(), &port_text])
    } else {
        // Without its own text agent pkexec never reads a controlling
        // terminal: with no password dialog it exits 127.
        host.run(
            &via,
            &[
                "--disable-internal-agent",
                HELPER,
                action.name(),
                &port_text,
            ],
        )
    };
    Reply::parse(&out.stdout).ok_or_else(|| {
        failed(
            &format!("{elevator} {HELPER_NAME} {} {port}", action.name()),
            &out,
        )
    })
}

/// Why the elevated helper gave no answer.
fn failed(shown: &str, out: &Out) -> String {
    let why = match (shown.starts_with("pkexec "), out.code) {
        (true, Some(126)) => "the password dialog was closed".to_string(),
        (true, Some(127)) => {
            "permission was refused, or no password dialog could be shown".to_string()
        }
        _ => out.why(),
    };
    format!("`{shown}` failed ({why})")
}

/// What may still be open: the whole port, or one of firewalld's parts,
/// said as a fact when the rule could be read and as a doubt when not.
fn still_open(kind: Kind, port: u16, parts: &Parts) -> String {
    let name = kind.name();
    let left: Vec<&(Part, Known)> = parts.iter().filter(|(_, k)| *k != Known::Blocked).collect();
    let unread = "that rule cannot be read from this login";
    match left.as_slice() {
        [(Part::Kept, Known::Open)] => {
            format!("The firewall ({name}) still opens port {port} after a restart.")
        }
        [(Part::Now, Known::Open)] => {
            format!("The firewall ({name}) still lets port {port} in until the next restart.")
        }
        [(Part::Kept, _)] => {
            format!("The firewall ({name}) may still open port {port} after a restart: {unread}.")
        }
        [(Part::Now, _)] => format!(
            "The firewall ({name}) may still let port {port} in until the next restart: {unread}."
        ),
        _ => format!("The firewall ({name}) may still let port {port} in."),
    }
}

/// What `off` says about the firewall.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Closing {
    /// `Ok`: closed, or found closed. `Note`: left as it is. `Fail`: could
    /// not close it.
    pub state: State,
    pub text: String,
    /// The commands that close what may still be open.
    pub lines: Vec<String>,
}

impl Closing {
    /// As `off` prints it.
    pub(super) fn plain(&self) -> String {
        let mut out = self.text.clone();
        if !self.lines.is_empty() {
            out.push_str(if self.state == State::Fail {
                " To close it by hand:"
            } else {
                " To close it:"
            });
            for l in &self.lines {
                out.push_str(&format!("\n  {l}"));
            }
        }
        out.push('\n');
        out
    }
}

/// `off`: offer to close the port again. Only an opening that is there is
/// removed: the helper reads firewalld's rules as root, after the yes.
/// None when there is nothing to say: nothing is known to be open.
pub(super) fn close(host: &dyn Host, kind: Kind, port: u16, choice: Firewall) -> Option<Closing> {
    let name = kind.name();
    let mut parts = read(host, kind, port);
    let may = |parts: &Parts| -> Vec<Part> {
        parts
            .iter()
            .filter(|(_, k)| *k != Known::Blocked)
            .map(|(p, _)| *p)
            .collect()
    };
    if may(&parts).is_empty() {
        return None;
    }
    // firewalld with no saved rule for the port: setup never opened it (it
    // adds the saved rule too), and the running rules are read only as
    // root. Nobody is asked for a password to find nothing; an explicit
    // `--firewall open` still looks.
    let unsaved = parts
        .iter()
        .any(|(p, k)| *p == Part::Kept && *k == Known::Blocked);
    if unsaved && choice != Firewall::Open {
        return None;
    }
    let lines = |parts: &[Part]| {
        by_hand(
            kind,
            &parts.iter().map(|p| p.close(port)).collect::<Vec<_>>(),
        )
    };
    let act = match choice {
        Firewall::Skip => false,
        Firewall::Open => true,
        Firewall::Ask => {
            host.is_terminal()
                && host.ask(&format!(
                    "Close port {port} in the firewall ({name}) again? This asks for your \
                     password."
                ))
        }
    };
    if !act {
        return Some(Closing {
            state: State::Note,
            text: still_open(kind, port, &parts),
            lines: lines(&may(&parts)),
        });
    }
    let why = match helper(host, Action::Close, port) {
        Ok(reply) => match reply.update(kind, &mut parts) {
            Ok(closed) => {
                remember(host, kind, port, false);
                if kind == Kind::Ufw && closed.is_empty() {
                    // `ufw delete allow N/tcp` removes only that exact
                    // rule; another may still open the port.
                    return Some(Closing {
                        state: State::Note,
                        text: format!(
                            "No Audivane rule for port {port} was found in the firewall \
                             ({name}). Another ufw rule may still open the port."
                        ),
                        lines: Vec::new(),
                    });
                }
                let text = match closed.as_slice() {
                    [] => format!("Port {port} was already closed in the firewall ({name})."),
                    [Part::Kept] => format!(
                        "Closed port {port} in the firewall ({name}): it still opened it after a \
                         restart."
                    ),
                    [Part::Now] => format!(
                        "Closed port {port} in the firewall ({name}): it still let it in until \
                         the next restart."
                    ),
                    _ => format!("Closed port {port} in the firewall ({name})."),
                };
                return Some(Closing {
                    state: State::Ok,
                    text,
                    lines: Vec::new(),
                });
            }
            Err(why) => why,
        },
        Err(why) => why,
    };
    let left = may(&parts);
    let mut text = format!("Could not close port {port} in the firewall ({name}): {why}.");
    if left.len() < kind.parts().len() {
        text.push(' ');
        text.push_str(&still_open(kind, port, &parts));
    }
    Some(Closing {
        state: State::Fail,
        text,
        lines: lines(&left),
    })
}
