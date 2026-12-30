use super::super::firewall_linux::{self, Act};
use super::super::setup::Report;
use super::gateway::port_of;
use super::host::Host;
use std::io::Write;
use std::time::Duration;

/// Step 8. Returns false when a firewall runs and the gateway did not
/// answer with its port. Then the firewall is left alone, whatever
/// `--firewall` says: something else may hold the port in `web.json`, and
/// the gateway's failure to start is what is left to do.
pub(super) fn firewall_step(
    host: &dyn Host,
    r: &mut Report<impl Write>,
    choice: Act,
    wait: Duration,
) -> bool {
    let Some(kind) = firewall_linux::detect(host) else {
        // nftables or iptables rules set by hand are not checked.
        return true;
    };
    let (port, answered) = port_of(host, wait);
    r.set_port(port);
    let Err(e) = answered else {
        firewall_linux::step(host, r, kind, port, choice);
        return true;
    };
    r.skip(
        "firewall",
        &format!(
            "The firewall ({}): left as it is, since the web gateway does not answer and setup \
             opens a port (here {port}) only for the gateway itself.",
            kind.name()
        ),
    );
    r.fail(
        "gateway",
        &format!("The web gateway did not start or does not answer ({e})."),
        &[
            "See why: `journalctl --user -u audivane-web -n 30`",
            "then run `avdsp web setup` again.",
        ],
    )
    .todo("Find out why the web gateway does not start");
    false
}
