use super::super::firewall::Rule;
use super::super::setup::{Firewall, InstallerStep, Mode, Report, State};
use super::firewall::remove_rule;
use super::host::Host;
use std::io::Write;

/// One thing `off` says: as a report step, and as the plain text it
/// prints (empty for nothing).
struct Said {
    id: &'static str,
    state: State,
    text: String,
    fix: Vec<String>,
    todo: Option<String>,
    plain: String,
}

impl Said {
    fn new(id: &'static str, state: State, text: impl Into<String>) -> Self {
        let text = text.into();
        Self {
            id,
            state,
            plain: text.clone(),
            text,
            fix: Vec::new(),
            todo: None,
        }
    }
}

/// Stop the gateway, remove its task and, unless `firewall` is `skip`, its
/// firewall rule. Returns the exit code and what to say.
fn remove_all(host: &dyn Host, firewall: Firewall) -> (i32, Vec<Said>) {
    let mut code = 0;
    let mut said = Vec::new();
    let program = host.web_program().unwrap_or_default();
    said.push(match host.web_remove(&program) {
        Ok(true) => Said::new(
            "gateway",
            State::Ok,
            "Stopped the web gateway and removed its task.",
        ),
        Ok(false) => Said::new(
            "gateway",
            State::Ok,
            "The web gateway's task was not set up.",
        ),
        Err(e) => {
            code = 1;
            let mut s = Said::new(
                "gateway",
                State::Fail,
                format!("Could not remove the web gateway's task: {e}"),
            );
            s.todo = Some("Remove the web gateway's task".into());
            s
        }
    });
    if firewall == Firewall::Skip {
        said.push(Said::new(
            "firewall",
            State::Note,
            "Left the Windows Firewall rule as it is.",
        ));
        return (code, said);
    }
    match host.user() {
        Ok((user, sid)) => {
            let rule = Rule::new(&sid, &user, &program, host.port());
            match remove_rule(host, &rule) {
                Ok(Some(())) => said.push(Said::new(
                    "firewall",
                    State::Ok,
                    "Removed the Windows Firewall rule.",
                )),
                Ok(None) => {
                    let mut s = Said::new(
                        "firewall",
                        State::Ok,
                        "There was no Windows Firewall rule to remove.",
                    );
                    s.plain = String::new();
                    said.push(s);
                }
                Err(e) => {
                    code = 1;
                    let mut s = Said::new(
                        "firewall",
                        State::Fail,
                        format!("Could not remove the Windows Firewall rule ({e})."),
                    );
                    s.fix = vec![rule.remove_by_hand()];
                    s.todo = Some("Remove the Windows Firewall rule".into());
                    s.plain = format!(
                        "{} Remove it in PowerShell as administrator:\n  {}",
                        s.text,
                        rule.remove_by_hand()
                    );
                    said.push(s);
                }
            }
        }
        Err(e) => {
            code = 1;
            let mut s = Said::new(
                "firewall",
                State::Fail,
                format!(
                    "Cannot tell which user this is ({e}), so the firewall rule was not checked."
                ),
            );
            s.todo = Some("Find out why Windows does not name this user".into());
            said.push(s);
        }
    }
    (code, said)
}

/// What [`remove_all`] said, as plain lines.
fn print_said(said: &[Said], out: &mut impl Write) {
    for s in said.iter().filter(|s| !s.plain.is_empty()) {
        let _ = writeln!(out, "{}", s.plain);
    }
}

/// `off`: stop the gateway, remove its task and (unless `firewall` is
/// `skip`) its firewall rule. With `json` the report is one JSON object.
pub(super) fn run_off(host: &dyn Host, firewall: Firewall, json: bool, mut out: impl Write) -> i32 {
    let (code, said) = remove_all(host, firewall);
    if json {
        let mut r = Report::new(out, Mode::Setup, "windows").json(true);
        r.set_port(host.port());
        if code == 0 {
            r.set_gateway("stopped");
        }
        for s in &said {
            let fix: Vec<&str> = s.fix.iter().map(String::as_str).collect();
            let step = match s.state {
                State::Fail => r.fail(s.id, &s.text, &fix),
                State::Note => {
                    r.note(s.id, &s.text);
                    continue;
                }
                _ => {
                    r.ok(s.id, &s.text);
                    continue;
                }
            };
            if let Some(t) = &s.todo {
                step.todo(t.clone());
            }
        }
        return r.finish();
    }
    print_said(&said, &mut out);
    let _ = writeln!(
        out,
        "The engine, paired devices and uploaded files are unchanged.\n\
         `avdsp web setup` turns the gateway on again."
    );
    code
}

pub(super) fn run_installer(host: &dyn Host, step: InstallerStep, mut out: impl Write) -> i32 {
    let task = match host.web_task() {
        Ok(t) => t,
        Err(e) => {
            let _ = writeln!(out, "web gateway: {e}");
            return 1;
        }
    };
    match step {
        InstallerStep::Remove => {
            let (code, said) = remove_all(host, Firewall::Open);
            print_said(&said, &mut out);
            code
        }
        _ if task.is_none() => {
            let _ = writeln!(out, "the web gateway is off");
            0
        }
        InstallerStep::Stop => {
            let program = host.web_program().unwrap_or_default();
            match host.web_end(&program) {
                Ok(()) => {
                    let _ = writeln!(out, "stopped the web gateway");
                    0
                }
                Err(e) => {
                    let _ = writeln!(out, "web gateway: {e}");
                    1
                }
            }
        }
        InstallerStep::Start => {
            let r = host
                .web_program()
                .and_then(|p| host.web_install(&p))
                .and_then(|()| host.web_run());
            match r {
                Ok(()) => {
                    let _ = writeln!(out, "started the web gateway");
                    0
                }
                Err(e) => {
                    let _ = writeln!(out, "web gateway: {e}");
                    1
                }
            }
        }
    }
}
