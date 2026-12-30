use super::super::firewall_linux::{self, Act};
use super::super::setup::{Ceiling, Firewall, Mode, Out, Report, SetupArgs};
use super::firewall::firewall_step;
use super::gateway::{pairing, port_of};
use super::host::{Host, Node};
use super::service::systemctl;
use super::{ENGINE_UNIT, START_WAIT, WEB_UNIT};
use std::io::Write;
use std::path::Path;
use std::time::Duration;

pub(super) fn run_setup(host: &dyn Host, args: &SetupArgs, out: impl Write) -> i32 {
    run(host, args, Report::new(out, Mode::Setup, "linux"))
}

pub(super) fn run_check(host: &dyn Host, json: bool, out: impl Write) -> i32 {
    let args = SetupArgs {
        ceiling: None,
        invert: false,
        firewall: Firewall::Skip,
    };
    run(
        host,
        &args,
        Report::new(out, Mode::Check, "linux").json(json),
    )
}

fn verb(mode: Mode) -> &'static str {
    match mode {
        Mode::Setup => "setup",
        Mode::Check => "check",
    }
}

fn run<W: Write>(host: &dyn Host, args: &SetupArgs, mut r: Report<W>) -> i32 {
    let mode = r.mode();
    // Until the user is known, the port in `web.json` (or the default) and
    // a gateway that cannot be told.
    r.set_port(host.configured_port());
    r.set_gateway("unknown");
    let Some(user) = user_step(host, &mut r) else {
        return r.finish();
    };
    let manager = check_user_manager(host, &mut r, &user);
    check_pipewire(host, &mut r, manager);
    check_sound_devices(host, &mut r, &user);
    check_rtkit(host, &mut r);
    check_linger(host, &mut r, &user);
    let units = units_step(host, &mut r, manager);
    if mode == Mode::Check {
        check_rest(host, &mut r, &units);
        return r.finish();
    }
    let wait = if units.started {
        START_WAIT
    } else {
        Duration::ZERO
    };
    let ceiling = host.ceiling(args.ceiling, wait);
    volume_ceiling(&mut r, args.ceiling, ceiling);
    // When the gateway did not answer here, that is the failure to report:
    // no pairing code without it.
    if firewall_step(host, &mut r, args.firewall.into(), wait) {
        pairing(host, &mut r, args.invert, wait);
    } else {
        r.skip("pairing", "Pairing: needs the web gateway.");
    }
    r.finish()
}

/// Who runs this. None, after the failure, when it is no one or root.
pub(super) fn user_step(host: &dyn Host, r: &mut Report<impl Write>) -> Option<String> {
    let id = host.run("id", &["-un"]);
    let user = id.stdout.trim().to_string();
    if !id.ok() || user.is_empty() {
        r.fail(
            "user",
            &format!("Cannot tell which user this is ({}).", id.why()),
            &[],
        )
        .todo("Find out why `id -un` fails for this login");
        return None;
    }
    if host.run("id", &["-u"]).stdout.trim() == "0" {
        r.fail(
            "user",
            "This runs as root. The engine and the gateway are services of the user who plays \
             the music.",
            &[&format!(
                "Run `avdsp web {}` as that user, without sudo.",
                verb(r.mode())
            )],
        )
        .todo("Run it as the user who plays the music");
        return None;
    }
    Some(user)
}

/// `check` after the units: the ceiling, the firewall and whether the
/// gateway answers, without waiting for anything.
fn check_rest(host: &dyn Host, r: &mut Report<impl Write>, units: &Units) {
    match host.ceiling(None, Duration::ZERO) {
        Err(_) if !units.engine_up => r.skip(
            "ceiling",
            "Volume ceiling: not checked while the engine is stopped.",
        ),
        c => volume_ceiling(r, None, c),
    }
    let (port, answered) = port_of(host, Duration::ZERO);
    r.set_port(port);
    if let Some(kind) = firewall_linux::detect(host) {
        firewall_linux::step(host, r, kind, port, Act::Skip);
    }
    match answered {
        Ok(()) => {
            r.set_gateway("running");
            r.ok(
                "gateway",
                &format!("The web gateway answers on port {port}."),
            );
        }
        Err(e) => {
            r.set_gateway(if units.web_missing {
                "missing"
            } else {
                "stopped"
            });
            if units.web_up {
                r.fail(
                    "gateway",
                    &format!("The web gateway runs but does not answer ({e})."),
                    &["See why: `journalctl --user -u audivane-web -e`"],
                )
                .todo("Find out why the web gateway does not answer");
            } else {
                r.skip(
                    "gateway",
                    "The web gateway: not checked while it is stopped.",
                );
            }
        }
    }
}

/// Step 1. Returns whether `systemctl --user` works.
pub(super) fn check_user_manager(host: &dyn Host, r: &mut Report<impl Write>, user: &str) -> bool {
    let login = format!(
        "Log in as {user} directly (over SSH or at the console, not with su or sudo), then run \
         `avdsp web {}` again.",
        verb(r.mode())
    );
    let todo = format!("Log in as {user} directly");
    let Some(rt) = host.runtime_dir() else {
        r.fail(
            "manager",
            "No user session: XDG_RUNTIME_DIR is not set, so there is no systemd user manager \
             to talk to.",
            &[&login],
        )
        .todo(todo);
        return false;
    };
    let state = systemctl(host, &["is-system-running"]);
    let state = state.stdout.trim();
    let manager = matches!(
        state,
        "running" | "degraded" | "starting" | "initializing" | "maintenance"
    );
    if !manager {
        r.fail(
            "manager",
            &format!("The systemd user manager does not answer for {user}."),
            &[&login],
        )
        .todo(todo);
        return false;
    }
    if host.exists(&rt.join("bus")) {
        r.ok(
            "manager",
            "The systemd user manager and the user bus are running.",
        );
    } else {
        r.fail(
            "manager",
            &format!(
                "The user bus is missing ({}). The engine needs it for media players and \
                 device reservation.",
                rt.join("bus").display()
            ),
            &[
                "Debian and Ubuntu: `sudo apt install dbus-user-session` (other distributions \
                 include it),",
                "then log out of every session and log in again.",
            ],
        )
        .todo("Install the user bus");
    }
    true
}

/// One unit's state from `systemctl --user show`.
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct UnitState {
    pub id: String,
    pub load: String,
    pub active: String,
    /// `enabled` when it starts at boot.
    pub file: String,
}

/// Parse `systemctl show -p Id,LoadState,ActiveState,UnitFileState` for
/// several units: blocks of `Key=value` lines separated by blank lines.
pub(super) fn parse_show(text: &str) -> Vec<UnitState> {
    let mut units = Vec::new();
    let mut cur = UnitState::default();
    let mut any = false;
    for line in text.lines().chain(std::iter::once("")) {
        let line = line.trim();
        if line.is_empty() {
            if any {
                units.push(std::mem::take(&mut cur));
                any = false;
            }
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        any = true;
        match k {
            "Id" => cur.id = v.to_string(),
            "LoadState" => cur.load = v.to_string(),
            "ActiveState" => cur.active = v.to_string(),
            "UnitFileState" => cur.file = v.to_string(),
            _ => {}
        }
    }
    units
}

fn show(host: &dyn Host, props: &str, units: &[&str]) -> Vec<UnitState> {
    let mut args = vec!["show", "-p", props];
    args.extend_from_slice(units);
    parse_show(&systemctl(host, &args).stdout)
}

/// Step 2.
fn check_pipewire(host: &dyn Host, r: &mut Report<impl Write>, manager: bool) {
    if !manager {
        r.skip(
            "pipewire",
            "PipeWire and WirePlumber: not checked without the user manager.",
        );
        return;
    }
    let states = show(
        host,
        "Id,LoadState,ActiveState",
        &["pipewire.service", "wireplumber.service"],
    );
    let find = |id: &str| {
        states
            .iter()
            .find(|s| s.id == id)
            .cloned()
            .unwrap_or_default()
    };
    let pw = find("pipewire.service");
    let wp = find("wireplumber.service");
    let masked: Vec<&str> = [&pw, &wp]
        .iter()
        .filter(|s| s.load == "masked")
        .map(|s| s.id.as_str())
        .collect();
    if !masked.is_empty() {
        let verb = if masked.len() == 1 { "is" } else { "are" };
        let mut unmask = masked.clone();
        if masked.contains(&"pipewire.service") {
            unmask.push("pipewire.socket");
        }
        r.fail(
            "pipewire",
            &format!(
                "{} {verb} masked for this user, so it cannot start.",
                masked.join(" and ")
            ),
            &[&format!("systemctl --user unmask {}", unmask.join(" "))],
        )
        .todo(format!("Unmask {}", masked.join(" and ")));
        return;
    }
    if pw.load != "loaded" || wp.load != "loaded" {
        r.fail(
            "pipewire",
            "PipeWire and WirePlumber are not both installed for this user. The engine plays \
             through them.",
            &["Install the `pipewire` and `wireplumber` packages of your distribution."],
        )
        .todo("Install PipeWire and WirePlumber");
        return;
    }
    if pw.active == "active" && wp.active == "active" {
        r.ok("pipewire", "PipeWire and WirePlumber are running.");
    } else {
        r.ok(
            "pipewire",
            "PipeWire and WirePlumber are installed. The engine starts them.",
        );
    }
}

fn words(out: &Out) -> Vec<String> {
    out.stdout.split_whitespace().map(str::to_string).collect()
}

/// Step 3.
fn check_sound_devices(host: &dyn Host, r: &mut Report<impl Write>, user: &str) {
    let nodes = host.sound_controls();
    if nodes.is_empty() {
        r.note(
            "sound",
            &format!(
                "No sound card is connected (no control device in /dev/snd). Connect the DAC; \
                 `avdsp web {}` checks its access when it is there.",
                verb(r.mode())
            ),
        );
        return;
    }
    // The groups in the user database (what the next login gets) and those
    // of this login (what services started from it have).
    let listed = words(&host.run("id", &["-nG", user]));
    let now = words(&host.run("id", &["-nG"]));
    let open = |n: &Node, groups: &[String]| {
        n.mode & 0o006 == 0o006 || (n.mode & 0o060 == 0o060 && groups.contains(&n.group))
    };
    let Some(locked) = nodes.iter().find(|n| !open(n, &listed)) else {
        let group = nodes[0].group.clone();
        if nodes.iter().all(|n| open(n, &now)) {
            r.ok(
                "sound",
                &format!(
                    "{user} is in the {group} group, so the engine can open the DAC without a \
                     desktop login."
                ),
            );
        } else {
            r.fail(
                "sound",
                &format!(
                    "{user} was added to the {group} group, but this login does not have it \
                     yet, and services started now would not either."
                ),
                &[&format!(
                    "Reboot once (`sudo reboot`), then run `avdsp web {}` again.",
                    verb(r.mode())
                )],
            )
            .todo(format!("Reboot so the services get the {group} group"));
        }
        return;
    };
    if locked.group == "root" || locked.mode & 0o060 != 0o060 {
        r.fail(
            "sound",
            &format!(
                "{} is open to no group (owner group {}, mode {:o}), so the engine cannot open \
                 the DAC without a desktop login.",
                locked.path.display(),
                locked.group,
                locked.mode & 0o777
            ),
            &[
                "Give the audio group read and write access to /dev/snd with a udev rule, as \
                 your distribution documents, then reboot.",
            ],
        )
        .todo("Let the audio group open the sound devices");
        return;
    }
    let group = &locked.group;
    let usermod = format!("sudo usermod -aG {group} {user}");
    // A local desktop session gets the devices through logind's ACL. Ask the
    // devices themselves rather than guessing from the session type.
    if nodes.iter().all(|n| host.can_open(&n.path)) {
        r.note(
            "sound",
            &format!(
                "{user} is not in the {group} group. The DAC opens now because of the desktop \
                 login. For a box that starts without one, run `{usermod}` and reboot."
            ),
        );
        return;
    }
    r.fail(
        "sound",
        &format!(
            "{user} is not in the {group} group. Without a desktop login only that group can \
             open the DAC."
        ),
        &[
            &usermod,
            "then reboot (`sudo reboot`) so the services get the new group.",
        ],
    )
    .todo(format!("Add {user} to the {group} group"));
}

/// rtkit's D-Bus activation file: D-Bus starts rtkit on the first call.
pub(super) const RTKIT_SERVICE: &str =
    "/usr/share/dbus-1/system-services/org.freedesktop.RealtimeKit1.service";

/// Step 4. `check` asks without starting rtkit; setup may start it.
fn check_rtkit(host: &dyn Host, r: &mut Report<impl Write>) {
    let check = r.mode() == Mode::Check;
    let mut args = vec!["--system"];
    if check {
        args.push("--auto-start=no");
    }
    args.extend([
        "call",
        "org.freedesktop.RealtimeKit1",
        "/org/freedesktop/RealtimeKit1",
        "org.freedesktop.DBus.Properties",
        "Get",
        "ss",
        "org.freedesktop.RealtimeKit1",
        "MaxRealtimePriority",
    ]);
    let reply = host.run("busctl", &args);
    if !reply.ok() && check && host.exists(Path::new(RTKIT_SERVICE)) {
        r.ok(
            "rtkit",
            "rtkit is installed and starts on demand when the engine asks it for real-time \
             priority.",
        );
        return;
    }
    if reply.ok() {
        // `v i 20`
        let prio = reply
            .stdout
            .split_whitespace()
            .last()
            .unwrap_or("?")
            .to_string();
        r.ok(
            "rtkit",
            &format!(
                "rtkit answers on the system bus (real-time priority up to {prio}). The \
                 engine's audio thread gets real-time priority from it."
            ),
        );
    } else {
        r.fail(
            "rtkit",
            &format!(
                "rtkit does not answer on the system bus ({}). The engine gets real-time \
                 priority only through rtkit; without it playback may drop out under load.",
                reply.why()
            ),
            &[
                "Install rtkit: `sudo apt install rtkit` (Debian, Ubuntu), `sudo dnf install \
                 rtkit` (Fedora) or `sudo pacman -S rtkit` (Arch).",
                "Then restart the engine: `systemctl --user restart audivane-dsp`.",
            ],
        )
        .todo("Install rtkit");
    }
}

/// Step 5. `check` only reads whether lingering is on.
pub(super) fn check_linger(host: &dyn Host, r: &mut Report<impl Write>, user: &str) {
    let what = "your services start at boot and keep running after you log out.";
    if host.exists(&Path::new("/var/lib/systemd/linger").join(user)) {
        r.ok("linger", &format!("Lingering is on: {what}"));
        return;
    }
    let fix = format!("sudo loginctl enable-linger {user}");
    if r.mode() == Mode::Check {
        r.fail(
            "linger",
            "Lingering is off, so your services stop when you log out and do not start at \
             boot. `avdsp web setup` tries to turn it on.",
            &[&fix],
        )
        .todo("Turn lingering on")
        .fixable();
        return;
    }
    let tried = host.run("loginctl", &["--no-ask-password", "enable-linger", user]);
    if tried.ok() {
        r.ok("linger", &format!("Turned lingering on: {what}"));
    } else {
        r.fail(
            "linger",
            &format!(
                "Could not turn lingering on ({}). Without it the engine stops when you log \
                 out and does not start at boot.",
                tried.why()
            ),
            &[&fix],
        )
        .todo("Turn lingering on");
    }
}

/// What the units step found.
#[derive(Debug, Default)]
pub(super) struct Units {
    /// `setup` started both units.
    pub(super) started: bool,
    /// The engine runs (or was just started).
    pub(super) engine_up: bool,
    /// The gateway's unit runs (or was just started).
    pub(super) web_up: bool,
    /// The gateway's unit is not installed.
    pub(super) web_missing: bool,
}

/// Step 6. `check` reads whether both units run and start at boot.
pub(super) fn units_step(host: &dyn Host, r: &mut Report<impl Write>, manager: bool) -> Units {
    let mut found = Units::default();
    if !manager {
        r.skip(
            "units",
            "Starting the engine and the gateway: needs the user manager.",
        );
        return found;
    }
    let check = r.mode() == Mode::Check;
    // A package installed or upgraded while this manager ran may not have
    // reloaded it.
    if !check {
        systemctl(host, &["daemon-reload"]);
    }
    let states = show(
        host,
        "Id,LoadState,ActiveState,UnitFileState",
        &[ENGINE_UNIT, WEB_UNIT],
    );
    let find = |id: &str| {
        states
            .iter()
            .find(|s| s.id == id)
            .cloned()
            .unwrap_or_default()
    };
    let (engine, web) = (find(ENGINE_UNIT), find(WEB_UNIT));
    found.web_missing = web.load != "loaded";
    let missing: Vec<&str> = [&engine, &web]
        .into_iter()
        .zip([ENGINE_UNIT, WEB_UNIT])
        .filter(|(s, _)| s.load != "loaded")
        .map(|(_, u)| u)
        .collect();
    if !missing.is_empty() {
        found.engine_up = engine.active == "active";
        r.fail(
            "units",
            &format!(
                "{} {} not installed.",
                missing.join(" and "),
                if missing.len() == 1 { "is" } else { "are" }
            ),
            &[
                "Install the Audivane DSP package (.deb, .rpm or Arch). The AppImage does not \
                 include the web gateway.",
            ],
        )
        .todo("Install the web gateway");
        return found;
    }
    let enable = format!("systemctl --user enable --now {ENGINE_UNIT} {WEB_UNIT}");
    if check {
        found.engine_up = engine.active == "active";
        found.web_up = web.active == "active";
        let mut wrong = Vec::new();
        for (s, name) in [(&engine, "The engine"), (&web, "The web gateway")] {
            let mut what = Vec::new();
            if s.active != "active" {
                what.push("is not running");
            }
            if s.file != "enabled" {
                what.push("does not start at boot");
            }
            if !what.is_empty() {
                wrong.push(format!("{name} {}.", what.join(" and ")));
            }
        }
        if wrong.is_empty() {
            r.ok(
                "units",
                "The engine and the web gateway are running and start at boot.",
            );
        } else {
            r.fail(
                "units",
                &format!(
                    "{} `avdsp web setup` starts both and has them start at boot.",
                    wrong.join(" ")
                ),
                &[&enable],
            )
            .todo("Start the engine and the web gateway")
            .can_fix(Some("run `avdsp web setup`"));
        }
        return found;
    }
    let done = systemctl(host, &["enable", "--now", ENGINE_UNIT, WEB_UNIT]);
    if done.ok() {
        r.ok(
            "units",
            "The engine and the web gateway are running and start at boot.",
        );
        found.started = true;
        found.engine_up = true;
        found.web_up = true;
    } else {
        r.fail(
            "units",
            &format!(
                "Could not start the engine and the gateway ({}).",
                done.why()
            ),
            &["See why: `journalctl --user -u audivane-dsp -u audivane-web -e`"],
        )
        .todo("Find out why the engine and the gateway do not start");
    }
    found
}

fn db(v: f64) -> String {
    format!("{v:.1} dB")
}

/// Step 7: the line for the ceiling `host.ceiling` returned.
pub(super) fn volume_ceiling(
    r: &mut Report<impl Write>,
    set: Option<Ceiling>,
    got: Result<Option<f64>, String>,
) {
    match (got, set) {
        (Ok(Some(c)), Some(_)) => r.ok(
            "ceiling",
            &format!(
                "Volume ceiling set to {}. No device can set the volume above it.",
                db(c)
            ),
        ),
        (Ok(None), Some(_)) => r.ok("ceiling", "Volume ceiling removed."),
        (Ok(Some(c)), None) => r.ok(
            "ceiling",
            &format!(
                "Volume ceiling: {}. Change it with `avdsp web setup --ceiling <dB>` \
                 (or `none`).",
                db(c)
            ),
        ),
        (Ok(None), None) => r.note(
            "ceiling",
            "No volume ceiling: a paired device can turn the volume up to full scale. Set one \
             with `avdsp web setup --ceiling -10` (dB).",
        ),
        (Err(e), _) => {
            r.fail(
                "ceiling",
                &format!("The engine did not answer, so the volume ceiling is unchecked ({e})."),
                &["See why: `journalctl --user -u audivane-dsp -e`"],
            )
            .todo("Find out why the engine does not answer");
        }
    }
}
