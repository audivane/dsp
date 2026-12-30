use super::super::firewall_linux::{self, Act};
use super::super::setup::{Ceiling, Firewall, FixArgs, FixStep, Mode, Out, Report, State};
use super::check::{check_linger, check_user_manager, units_step, user_step, volume_ceiling};
use super::firewall::firewall_step;
use super::gateway::{gateway_answers, port_of};
use super::host::{Host, Quiet};
use super::{START_WAIT, WEB_UNIT};
use std::io::Write;
use std::time::Duration;

pub(super) fn systemctl(host: &dyn Host, args: &[&str]) -> Out {
    let mut all = vec!["--user"];
    all.extend_from_slice(args);
    host.run("systemctl", &all)
}

/// `off`: stop and disable the gateway, then offer to close the port. With
/// `json` the report is one JSON object and nothing is asked.
pub(super) fn run_off(host: &dyn Host, firewall: Firewall, json: bool, mut out: impl Write) -> i32 {
    let quiet = Quiet(host);
    let host: &dyn Host = if json { &quiet } else { host };
    // The port, while the gateway still answers.
    let kind = firewall_linux::detect(host);
    let port = if kind.is_some() || json {
        port_of(host, Duration::ZERO).0
    } else {
        host.configured_port()
    };
    let stop = systemctl(host, &["disable", "--now", WEB_UNIT]);
    let closing = match (stop.ok(), kind) {
        (true, Some(kind)) => firewall_linux::close(host, kind, port, firewall),
        _ => None,
    };
    if json {
        let mut r = Report::new(out, Mode::Setup, "linux").json(true);
        r.set_port(port);
        if !stop.ok() {
            r.fail(
                "gateway",
                &format!("Could not stop the web gateway: {}", stop.why()),
                &[&format!("systemctl --user disable --now {WEB_UNIT}")],
            )
            .todo("Stop the web gateway");
            return r.finish();
        }
        r.set_gateway("stopped");
        r.ok(
            "gateway",
            "The web gateway is stopped and no longer starts at boot. The engine, lingering, \
             paired devices and uploaded files are unchanged.",
        );
        if let Some(c) = closing {
            let lines: Vec<&str> = c.lines.iter().map(String::as_str).collect();
            match c.state {
                State::Fail => {
                    r.fail("firewall", &c.text, &lines)
                        .todo(format!("Close port {port} in the firewall"));
                }
                State::Note => {
                    r.note_with("firewall", &c.text, &lines);
                }
                _ => r.ok("firewall", &c.text),
            }
        }
        return r.finish();
    }
    if !stop.ok() {
        let _ = writeln!(
            out,
            "Could not stop the web gateway: {}\nTry `systemctl --user disable --now {WEB_UNIT}`.",
            stop.why()
        );
        return 1;
    }
    let _ = writeln!(
        out,
        "The web gateway is stopped and no longer starts at boot.\n\
         The engine, lingering, paired devices and uploaded files are unchanged.\n\
         `avdsp web setup` turns the gateway on again."
    );
    if let Some(c) = closing {
        let _ = write!(out, "{}", c.plain());
    }
    0
}

/// `fix <step>`: one step as setup runs it after a yes, and the report for
/// the steps it ran. With `--json` nothing is asked.
pub(super) fn run_fix(host: &dyn Host, args: &FixArgs, out: impl Write) -> i32 {
    let quiet = Quiet(host);
    let host: &dyn Host = if args.json { &quiet } else { host };
    let mut r = Report::new(out, Mode::Setup, "linux").json(args.json);
    r.set_port(host.configured_port());
    let Some(user) = user_step(host, &mut r) else {
        return r.finish();
    };
    match args.step {
        FixStep::Units => {
            let manager = check_user_manager(host, &mut r, &user);
            units_step(host, &mut r, manager);
        }
        FixStep::Linger => check_linger(host, &mut r, &user),
        FixStep::Ceiling => {
            let got = host.ceiling(args.ceiling, Duration::ZERO);
            volume_ceiling(&mut r, args.ceiling, got);
        }
        FixStep::Firewall => {
            firewall_step(host, &mut r, Act::Yes, Duration::ZERO);
        }
        FixStep::Restart => restart(host, &mut r),
        FixStep::On => turn_on(host, &mut r, &user, args.ceiling),
        FixStep::Autostart | FixStep::Engine => {
            r.fail(
                "user",
                &format!("`avdsp web fix {}` is for Windows.", args.step.id()),
                &["Run `avdsp web fix units`."],
            );
        }
    }
    r.finish()
}

/// `fix on`, the desktop app's Turn on: the units, then the volume ceiling
/// when one is given, then the firewall when one runs and the port is not
/// open, then whether the gateway answers. Never lingering, never a
/// pairing code.
fn turn_on(host: &dyn Host, r: &mut Report<impl Write>, user: &str, ceiling: Option<Ceiling>) {
    let manager = check_user_manager(host, r, user);
    let units = units_step(host, r, manager);
    if !units.started {
        return;
    }
    if let Some(c) = ceiling {
        let got = host.ceiling(Some(c), START_WAIT);
        volume_ceiling(r, Some(c), got);
    }
    if firewall_step(host, r, Act::Yes, START_WAIT) {
        gateway_answers(host, r, START_WAIT);
    }
}

/// `fix restart`: restart the gateway's unit (a gateway still running the
/// version before an upgrade) and wait for it to answer.
fn restart(host: &dyn Host, r: &mut Report<impl Write>) {
    systemctl(host, &["daemon-reload"]);
    let done = systemctl(host, &["restart", WEB_UNIT]);
    if !done.ok() {
        r.fail(
            "gateway",
            &format!("Could not restart the web gateway ({}).", done.why()),
            &["See why: `journalctl --user -u audivane-web -n 30`"],
        )
        .todo("Find out why the web gateway does not start");
        return;
    }
    gateway_answers(host, r, START_WAIT);
}
