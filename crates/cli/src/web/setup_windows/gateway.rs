use super::super::setup::{Ceiling, Firewall, Report};
use super::engine::engine_steps;
use super::firewall::firewall_step;
use super::host::Host;
use super::run::{port_now, program_step, volume_ceiling};
use super::{START_WAIT, WEB_LOG};
use audivane_platform::service::web::{SUPERVISOR_ARG, is_gateway_task};
use std::io::Write;
use std::time::Duration;

/// `fix on`, the desktop app's Turn on: the engine's task and the engine
/// (started when it is not running), the firewall rule (so the gateway
/// never listens unprotected and Windows never asks on the screen), then
/// the gateway's task, the volume ceiling when one is given, and whether
/// the gateway answers. Without the engine, or without the rule (a
/// declined or failed administrator prompt), the gateway is not started.
/// Never auto sign-in, never a pairing code.
pub(super) fn turn_on(
    host: &dyn Host,
    r: &mut Report<impl Write>,
    user: &str,
    sid: &str,
    ceiling: Option<Ceiling>,
) {
    let Some(program) = program_step(host, r) else {
        return;
    };
    if !engine_steps(host, r, user) {
        return;
    }
    let port = port_now(host);
    r.set_port(port);
    if !firewall_step(host, r, user, sid, &program, port, Firewall::Open) {
        r.skip(
            "gateway",
            "The web gateway was not started, since Windows Firewall has no rule for it yet. \
             Turn on again and accept the administrator prompt.",
        );
        return;
    }
    if !start_gateway(host, r, user, &program) {
        return;
    }
    if let Some(c) = ceiling {
        let got = host.ceiling(Some(c), Duration::ZERO);
        volume_ceiling(r, Some(c), got);
    }
    gateway_answers(host, r, None);
}

/// `fix restart`: end the gateway its task runs (a gateway still running
/// the version before an upgrade), register the task for this
/// installation's gateway again, start it and wait for it to answer.
pub(super) fn restart(host: &dyn Host, r: &mut Report<impl Write>) {
    let Some(program) = program_step(host, r) else {
        return;
    };
    let done = host
        .web_end(&program)
        .and_then(|()| host.web_install(&program))
        .and_then(|()| host.web_run());
    match done {
        Ok(()) => gateway_answers(host, r, Some("Restarted the web gateway.")),
        Err(e) => {
            r.fail(
                "gateway",
                &format!("Could not restart the web gateway: {e}"),
                &[&format!("See why at the end of {WEB_LOG}.")],
            )
            .todo("Find out why the web gateway does not start");
        }
    }
}

/// Wait for the gateway to answer after a start. On success only `done`
/// is said (start_gateway said the rest).
fn gateway_answers(host: &dyn Host, r: &mut Report<impl Write>, done: Option<&str>) {
    match host.gateway_port(START_WAIT) {
        Ok(port) => {
            r.set_port(port);
            r.set_gateway("running");
            if let Some(done) = done {
                r.ok("gateway", &format!("{done} It answers on port {port}."));
            }
        }
        Err(e) => {
            r.set_gateway("stopped");
            r.fail(
                "gateway",
                &format!("The web gateway was started but does not answer ({e})."),
                &[&format!("See why at the end of {WEB_LOG}.")],
            )
            .todo("Find out why the web gateway does not answer");
        }
    }
}

/// Step 4. Returns whether the gateway's task was started.
pub(super) fn start_gateway(
    host: &dyn Host,
    r: &mut Report<impl Write>,
    user: &str,
    program: &str,
) -> bool {
    match host.web_install(program).and_then(|()| host.web_run()) {
        Ok(()) => {
            r.ok(
                "gateway",
                &format!("The web gateway runs and starts when {user} signs in."),
            );
            true
        }
        Err(e) => {
            r.fail(
                "gateway",
                &format!("Could not start the web gateway: {e}"),
                &[&format!("See why at the end of {WEB_LOG}.")],
            )
            .todo("Find out why the web gateway does not start");
            false
        }
    }
}

/// Step 4 for `check`: the gateway's task runs this installation's
/// supervisor (`--web`) at sign-in, as setup registers it, and the gateway
/// answers (`running` holds its port). An old task that ran
/// `audivane-web.exe` directly is a failure setup fixes.
pub(super) fn check_gateway(
    host: &dyn Host,
    r: &mut Report<impl Write>,
    user: &str,
    program: &str,
    running: Option<u16>,
) {
    let supervisor = host.web_supervisor(program);
    let task = host.web_task();
    let task = task.as_ref().ok().and_then(Option::as_ref);
    let at_logon = task.is_some_and(|t| t.at_logon);
    enum Runs<'a> {
        Supervisor,
        Direct,
        NoFlag,
        Other(&'a str),
    }
    let runs = task.map(|t| {
        if is_gateway_task(t, &supervisor) {
            Runs::Supervisor
        } else if t
            .command
            .as_deref()
            .is_some_and(|c| c.eq_ignore_ascii_case(program))
        {
            Runs::Direct
        } else if t
            .command
            .as_deref()
            .is_some_and(|c| c.eq_ignore_ascii_case(&supervisor))
        {
            Runs::NoFlag
        } else {
            Runs::Other(t.command.as_deref().unwrap_or("something else"))
        }
    });
    let on = "Turn the web gateway on";
    let (what, todo) = match (at_logon, runs, running) {
        (true, Some(Runs::Supervisor), Some(port)) => {
            r.ok(
                "gateway",
                &format!("The web gateway answers on port {port} and starts when {user} signs in."),
            );
            return;
        }
        (true, Some(Runs::Direct), _) => (
            format!(
                "The web gateway's task runs {program} directly at sign-in, not through its \
                 supervisor ({supervisor}), so it does not start again after a crash."
            ),
            "Point the web gateway's task at its supervisor",
        ),
        (true, Some(Runs::NoFlag), _) => (
            format!(
                "The web gateway's task runs {supervisor} without `{SUPERVISOR_ARG}`, so it \
                 would start the engine instead of the gateway."
            ),
            "Point the web gateway's task at its supervisor",
        ),
        (true, Some(Runs::Other(other)), _) => (
            format!(
                "The web gateway's task starts {other} at sign-in, not this installation's \
                 {supervisor}."
            ),
            "Point the web gateway's task at this installation",
        ),
        (false, _, Some(_)) => (
            "The web gateway runs, but its task does not start it at sign-in.".to_string(),
            on,
        ),
        (true, Some(Runs::Supervisor), None) | (true, None, None) => (
            "The web gateway's task is set up, but the gateway does not answer.".to_string(),
            on,
        ),
        _ => ("The web gateway is off.".to_string(), on),
    };
    r.fail(
        "gateway",
        &format!("{what} `avdsp web setup` registers its task and starts it."),
        &[],
    )
    .todo(todo)
    .can_fix(Some("run `avdsp web setup`"));
}
