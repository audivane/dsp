use super::super::setup::Report;
use super::host::Host;
use std::io::Write;
use std::time::Duration;

/// The gateway's port: the running gateway's, else the one in `web.json`,
/// else 7380. Also whether the gateway answered, waiting up to `wait`.
pub(super) fn port_of(host: &dyn Host, wait: Duration) -> (u16, Result<(), String>) {
    match host.gateway_port(wait) {
        Ok(p) => (p, Ok(())),
        Err(e) => (host.configured_port(), Err(e)),
    }
}

/// The gateway answers within `wait`: its port, or the failure.
pub(super) fn gateway_answers(host: &dyn Host, r: &mut Report<impl Write>, wait: Duration) {
    match host.gateway_port(wait) {
        Ok(port) => {
            r.set_port(port);
            r.set_gateway("running");
            r.ok(
                "gateway",
                &format!("The web gateway answers on port {port}."),
            );
        }
        Err(e) => {
            r.set_gateway("stopped");
            r.fail(
                "gateway",
                &format!("The web gateway did not start or does not answer ({e})."),
                &["See why: `journalctl --user -u audivane-web -n 30`"],
            )
            .todo("Find out why the web gateway does not start");
        }
    }
}

/// Step 9.
pub(super) fn pairing(host: &dyn Host, r: &mut Report<impl Write>, invert: bool, wait: Duration) {
    match host.pair(invert, wait) {
        Ok(v) => {
            r.raw("\nPair a phone or computer: scan the code or open the link on it.\n\n");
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
                    "See why: `journalctl --user -u audivane-web -e`",
                    "then pair with `avdsp web pair`.",
                ],
            )
            .todo("Find out why the web gateway does not answer");
        }
    }
}
