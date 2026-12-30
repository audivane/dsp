use super::super::firewall::{self, DECLINED, Rule};
use super::super::setup::{Firewall, Mode, Report};
use super::host::Host;
use std::io::Write;

fn manual_add(rule: &Rule) -> [String; 2] {
    [
        "Run `avdsp web setup` again and accept the administrator prompt, or run this in \
         PowerShell as administrator:"
            .to_string(),
        rule.add_by_hand(),
    ]
}

/// Step 3. `check` and `--firewall skip` only read the rule. Returns
/// whether the rule is in place afterwards.
pub(super) fn firewall_step(
    host: &dyn Host,
    r: &mut Report<impl Write>,
    user: &str,
    sid: &str,
    program: &str,
    port: u16,
    choice: Firewall,
) -> bool {
    let rule = Rule::new(sid, user, program, port);
    let manual = manual_add(&rule);
    let manual: Vec<&str> = manual.iter().map(String::as_str).collect();
    let todo = "Let phones through Windows Firewall";
    let q = host.powershell(&rule.query_script());
    let state = if q.ok() {
        firewall::parse_state(&q.stdout)
    } else {
        Err(q.why())
    };
    let state = match state {
        Ok(s) => s,
        Err(e) => {
            // Setup stops here too, so it cannot fix this itself.
            let add = rule.add_by_hand();
            r.fail(
                "firewall",
                &format!(
                    "Cannot read the Windows Firewall rules ({e}), so setup cannot check or add \
                     the rule."
                ),
                &[
                    "Make sure Windows PowerShell runs for this user (for example, that no \
                     policy blocks it) and run `avdsp web check` again, or add the rule in \
                     PowerShell as administrator:",
                    &add,
                ],
            )
            .todo(todo);
            return false;
        }
    };
    let what = format!(
        "phones and computers on this network reach the gateway on port {} (private networks, \
         local subnet only)",
        rule.port
    );
    let read_only = r.mode() == Mode::Check || choice == Firewall::Skip;
    let mut in_place = false;
    if state.rule.as_ref().is_some_and(|i| i.matches(&rule)) && state.blocks.is_empty() {
        r.ok("firewall", &format!("A Windows Firewall rule lets {what}."));
        in_place = true;
    } else if read_only {
        let then = if r.mode() == Mode::Check {
            "`avdsp web setup` adds it (one administrator prompt)."
        } else {
            "`--firewall skip` leaves the firewall as it is."
        };
        r.fail(
            "firewall",
            &format!("No Windows Firewall rule lets {what}, so Windows blocks them. {then}"),
            &manual,
        )
        .todo(todo)
        .can_fix(None);
    } else {
        let done = host.powershell(&firewall::elevate(&rule.add_script()));
        match done.code {
            Some(0) => {
                let mut text = format!("Added a Windows Firewall rule that lets {what}.");
                if !state.blocks.is_empty() {
                    text.push_str(
                        "\nRemoved the Windows Firewall rule that blocked the gateway (left by a \
                         declined \"allow access\" prompt).",
                    );
                }
                r.ok("firewall", &text);
                in_place = true;
            }
            Some(DECLINED) => {
                r.fail(
                    "firewall",
                    "The administrator prompt was declined, so Windows Firewall still blocks \
                     phones and other computers.",
                    &manual,
                )
                .todo(todo)
                .can_fix(None);
            }
            _ => {
                r.fail(
                    "firewall",
                    &format!("Could not add the Windows Firewall rule ({}).", done.why()),
                    &manual,
                )
                .todo(todo)
                .can_fix(None);
            }
        }
    }
    if !state.private_on {
        r.note(
            "firewall_profile",
            "Windows Firewall is off for private networks. The rule applies when it is on.",
        );
    }
    let private_fix = "Settings > Network & internet > Ethernet or Wi-Fi > this network > \
                       Network profile type: Private network.";
    let public: Vec<String> = state
        .networks
        .iter()
        .filter(|n| n.is_public())
        .map(|n| format!("\"{}\"", n.name))
        .collect();
    if state.networks.is_empty() {
        r.note(
            "network",
            "No network is connected. Phones reach the gateway once one is, set to Private.",
        );
    } else if public.len() == state.networks.len() {
        r.fail(
            "network",
            &format!(
                "The network {} is set to Public, so phones and other computers stay blocked \
                 until it is set to Private.",
                public.join(" and ")
            ),
            &[private_fix],
        )
        .todo(format!(
            "Set the network {} to Private",
            public.join(" and ")
        ));
    } else if !public.is_empty() {
        r.note(
            "network",
            &format!(
                "The network {} is set to Public: devices there cannot reach the gateway. {}",
                public.join(" and "),
                private_fix
            ),
        );
    }
    in_place
}

/// Remove the firewall rule if it is there. `Ok(None)`: there was none.
pub(super) fn remove_rule(host: &dyn Host, rule: &Rule) -> Result<Option<()>, String> {
    let q = host.powershell(&rule.query_script());
    let state = if q.ok() {
        firewall::parse_state(&q.stdout)?
    } else {
        return Err(q.why());
    };
    if state.rule.is_none() {
        return Ok(None);
    }
    let done = host.powershell(&firewall::elevate(&rule.remove_script()));
    match done.code {
        Some(0) => Ok(Some(())),
        Some(DECLINED) => Err("the administrator prompt was declined".into()),
        _ => Err(done.why()),
    }
}
