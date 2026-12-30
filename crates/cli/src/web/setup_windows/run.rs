use super::super::setup::{Ceiling, Firewall, FixArgs, FixStep, Mode, Report, SetupArgs};
use super::engine::{engine_steps, engine_up, sign_in};
use super::firewall::firewall_step;
use super::gateway::{check_gateway, restart, start_gateway, turn_on};
use super::host::Host;
use super::{ENGINE_LOG, START_WAIT, WEB_LOG};
use serde_json::Value;
use std::io::Write;
use std::time::Duration;

pub(super) fn run_setup(host: &dyn Host, args: &SetupArgs, out: impl Write) -> i32 {
    run(host, args, Report::new(out, Mode::Setup, "windows"))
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
        Report::new(out, Mode::Check, "windows").json(json),
    )
}

fn run<W: Write>(host: &dyn Host, args: &SetupArgs, mut r: Report<W>) -> i32 {
    let check = r.mode() == Mode::Check;
    // Until the user is known, the port in `web.json` (or the default) and
    // a gateway that cannot be told.
    r.set_port(host.port());
    r.set_gateway("unknown");
    let Some((user, sid)) = user_step(host, &mut r) else {
        return r.finish();
    };
    let engine = engine_steps(host, &mut r, &user);
    sign_in(host, &mut r, &user);
    let program = program_step(host, &mut r);
    // `check` uses the running gateway's port when there is one.
    let running = if check {
        host.gateway_port(Duration::ZERO).ok()
    } else {
        None
    };
    let port = running.unwrap_or_else(|| host.port());
    r.set_port(port);
    if let Some(p) = &program {
        firewall_step(host, &mut r, &user, &sid, p, port, args.firewall);
    }
    if check {
        r.set_gateway(match (&program, running) {
            (None, _) => "missing",
            (_, Some(_)) => "running",
            _ => "stopped",
        });
        if let Some(p) = &program {
            check_gateway(host, &mut r, &user, p, running);
        }
        if engine {
            let c = host.ceiling(None, Duration::ZERO);
            volume_ceiling(&mut r, None, c);
        } else {
            r.skip(
                "ceiling",
                "Volume ceiling: not checked while the engine is stopped.",
            );
        }
        return r.finish();
    }
    let started = program
        .as_deref()
        .is_some_and(|p| start_gateway(host, &mut r, &user, p));
    let wait = if engine { START_WAIT } else { Duration::ZERO };
    let c = host.ceiling(args.ceiling, wait);
    volume_ceiling(&mut r, args.ceiling, c);
    let wait = if started { START_WAIT } else { Duration::ZERO };
    pairing(host, &mut r, args.invert, wait);
    r.finish()
}

/// Who runs this: the user's name and SID. None, after the failure, when it
/// cannot be told or is SYSTEM.
pub(super) fn user_step(host: &dyn Host, r: &mut Report<impl Write>) -> Option<(String, String)> {
    let (user, sid) = match host.user() {
        Ok(u) => u,
        Err(e) => {
            r.fail(
                "user",
                &format!("Cannot tell which user this is ({e})."),
                &[],
            )
            .todo("Find out why Windows does not name this user");
            return None;
        }
    };
    if sid == "S-1-5-18" {
        r.fail(
            "user",
            "This runs as SYSTEM. The engine and the gateway run for the user who plays the \
             music.",
            &[&format!(
                "Run `avdsp web {}` in that user's own terminal.",
                if r.mode() == Mode::Check {
                    "check"
                } else {
                    "setup"
                }
            )],
        )
        .todo("Run it as the user who plays the music");
        return None;
    }
    Some((user, sid))
}

/// The installed gateway program, or the failure.
pub(super) fn program_step(host: &dyn Host, r: &mut Report<impl Write>) -> Option<String> {
    match host.web_program() {
        Ok(p) => Some(p),
        Err(e) => {
            r.fail(
                "install",
                &e,
                &["Install Audivane DSP again; its installer includes the web gateway."],
            )
            .todo("Install Audivane DSP again");
            None
        }
    }
}

/// `fix <step>`: one step as setup runs it, and the report for the steps
/// it ran. The firewall's one administrator prompt is the question.
pub(super) fn run_fix(host: &dyn Host, args: &FixArgs, out: impl Write) -> i32 {
    let mut r = Report::new(out, Mode::Setup, "windows").json(args.json);
    r.set_port(host.port());
    let Some((user, sid)) = user_step(host, &mut r) else {
        return r.finish();
    };
    match args.step {
        FixStep::Autostart => {
            engine_steps(host, &mut r, &user);
        }
        FixStep::Engine => {
            engine_up(host, &mut r, false);
        }
        FixStep::Firewall => {
            if let Some(program) = program_step(host, &mut r) {
                let port = port_now(host);
                r.set_port(port);
                firewall_step(host, &mut r, &user, &sid, &program, port, Firewall::Open);
            }
        }
        FixStep::Ceiling => {
            let got = host.ceiling(args.ceiling, Duration::ZERO);
            volume_ceiling(&mut r, args.ceiling, got);
        }
        FixStep::Restart => restart(host, &mut r),
        FixStep::On => turn_on(host, &mut r, &user, &sid, args.ceiling),
        FixStep::Units | FixStep::Linger => {
            r.fail(
                "user",
                &format!("`avdsp web fix {}` is for Linux.", args.step.id()),
                &["Run `avdsp web fix autostart` or `avdsp web fix on`."],
            );
        }
    }
    r.finish()
}

/// The gateway's port as `check` reads it: the running gateway's, else
/// the one in `web.json`.
pub(super) fn port_now(host: &dyn Host) -> u16 {
    host.gateway_port(Duration::ZERO)
        .unwrap_or_else(|_| host.port())
}

fn db(v: f64) -> String {
    format!("{v:.1} dB")
}

/// Step 5: the line for the ceiling `host.ceiling` returned.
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
                &[&format!("See why at the end of {ENGINE_LOG}.")],
            )
            .todo("Find out why the engine does not answer");
        }
    }
}

/// Step 6.
pub(super) fn pairing(host: &dyn Host, r: &mut Report<impl Write>, invert: bool, wait: Duration) {
    match host.pair(invert, wait) {
        Ok(mut v) => {
            if host.draws_qr() {
                r.raw("\nPair a phone or computer: scan the code or open the link on it.\n\n");
            } else {
                v["qr_text"] = Value::String(String::new());
                r.raw(
                    "\nPair a phone or computer: open the link on it. (This console cannot draw \
                     the QR code; Windows Terminal can.)\n\n",
                );
            }
            r.raw(&super::super::format_pair(&v));
            r.raw(
                "Tip: reserve this address for the box in your router, so paired devices \
                 keep finding it.\n",
            );
        }
        Err(e) => {
            r.fail(
                "pairing",
                &format!("The web gateway did not answer, so there is no pairing code ({e})."),
                &[
                    &format!("See why at the end of {WEB_LOG},"),
                    "then pair with `avdsp web pair`.",
                ],
            )
            .todo("Find out why the web gateway does not answer");
        }
    }
}
