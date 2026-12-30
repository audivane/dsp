use super::super::setup::{Mode, Report};
use super::host::Host;
use super::{ENGINE_LOG, START_WAIT};
use std::io::Write;
use std::time::Duration;

/// Step 1. Returns whether the engine answers.
pub(super) fn engine_steps(host: &dyn Host, r: &mut Report<impl Write>, user: &str) -> bool {
    let check = r.mode() == Mode::Check;
    let reinstall = "Install Audivane DSP again, then run `avdsp web setup` again.";
    let setup_does = Some("run `avdsp web setup`");
    match host.engine_task() {
        Ok(Some(t)) if t.at_logon => r.ok(
            "autostart",
            &format!("The engine's task starts it when {user} signs in."),
        ),
        Ok(_) if check => {
            r.fail(
                "autostart",
                &format!(
                    "The engine does not start when {user} signs in. `avdsp web setup` turns \
                     that on."
                ),
                &[],
            )
            .todo("Have the engine start at sign-in")
            .can_fix(setup_does);
        }
        Ok(found) => match host.engine_at_logon() {
            Ok(()) if found.is_some() => r.ok(
                "autostart",
                &format!("Turned on the engine's start when {user} signs in."),
            ),
            Ok(()) => r.ok(
                "autostart",
                &format!(
                    "Registered the engine's task: it starts the engine when {user} signs in."
                ),
            ),
            Err(e) => {
                r.fail(
                    "autostart",
                    &format!("Cannot set up the engine's task: {e}"),
                    &[reinstall],
                )
                .todo("Install Audivane DSP again");
            }
        },
        Err(e) => {
            r.fail(
                "autostart",
                &format!("Cannot read the engine's task: {e}"),
                &[reinstall],
            )
            .todo("Install Audivane DSP again");
        }
    }
    engine_up(host, r, check)
}

/// The engine runs, or (unless `check`) is started through its task.
/// Returns whether it answers.
pub(super) fn engine_up(host: &dyn Host, r: &mut Report<impl Write>, check: bool) -> bool {
    let reinstall = "Install Audivane DSP again, then run `avdsp web setup` again.";
    if host.engine_answers(Duration::ZERO) {
        r.ok("engine", "The engine is running.");
        return true;
    }
    if check {
        r.fail(
            "engine",
            "The engine is not running. `avdsp web setup` starts it.",
            &[],
        )
        .todo("Start the engine")
        .can_fix(Some("run `avdsp web setup`"));
        return false;
    }
    if let Err(e) = host.engine_start() {
        r.fail(
            "engine",
            &format!("Cannot start the engine: {e}"),
            &[reinstall],
        )
        .todo("Install Audivane DSP again");
        return false;
    }
    if host.engine_answers(START_WAIT) {
        r.ok("engine", "Started the engine.");
        true
    } else {
        r.fail(
            "engine",
            "The engine was started but does not answer.",
            &[&format!("See why at the end of {ENGINE_LOG}.")],
        )
        .todo("Find out why the engine does not answer");
        false
    }
}

/// Step 2.
pub(super) fn sign_in(host: &dyn Host, r: &mut Report<impl Write>, user: &str) {
    if host.autologon() {
        r.ok(
            "signin",
            "Windows signs in on its own after a restart, so the engine and the gateway start \
             without anyone at the screen.",
        );
    } else {
        r.note(
            "signin",
            &format!(
                "The engine and the gateway run while {user} is signed in, also with the \
                 screen locked. For a box without a screen, let Windows sign in to this \
                 account on its own after a restart, for example with Sysinternals Autologon."
            ),
        );
    }
}
