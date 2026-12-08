//! The call into Plasma's OSD service over the session bus (Linux).

use super::Display;
use crate::dbus_util::{CALL_TIMEOUT, timeout};
use std::sync::Mutex;
use zbus::Connection;

const SERVICE: &str = "org.kde.plasmashell";
const PATH: &str = "/org/kde/osdService";
const IFACE: &str = "org.kde.osdService";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Method {
    Bar,
    TextOnly,
}

struct SessionState {
    conn: Option<Connection>,
    method: Method,
}

struct Client {
    address: Option<String>,
    state: Mutex<SessionState>,
}

impl Client {
    const fn session() -> Self {
        Self {
            address: None,
            state: Mutex::new(SessionState {
                conn: None,
                method: Method::Bar,
            }),
        }
    }

    fn show(&self, display: &Display) -> bool {
        zbus::block_on(self.show_async(display))
    }

    async fn show_async(&self, display: &Display) -> bool {
        let (cached_conn, method) = {
            let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            (guard.conn.clone(), guard.method)
        };
        let conn = match cached_conn {
            Some(c) => c,
            None => {
                let connect = async {
                    match &self.address {
                        Some(a) => zbus::conn::Builder::address(a.as_str()).build().await,
                        None => Connection::session().await,
                    }
                };
                let Some(Ok(c)) = timeout(CALL_TIMEOUT, connect).await else {
                    return false;
                };
                self.state.lock().unwrap_or_else(|e| e.into_inner()).conn = Some(c.clone());
                c
            }
        };

        if let Some(percent) = display.percent
            && method == Method::Bar
        {
            match timeout(
                CALL_TIMEOUT,
                conn.call_method(
                    Some(SERVICE),
                    PATH,
                    Some(IFACE),
                    "mediaPlayerVolumeChanged",
                    &(percent, display.label.as_str(), display.icon),
                ),
            )
            .await
            {
                Some(Ok(_)) => return true,
                None => return false,
                Some(Err(err)) if service_absent(&err) => return false,
                Some(Err(_)) => {
                    let ok = matches!(
                        timeout(
                            CALL_TIMEOUT,
                            conn.call_method(
                                Some(SERVICE),
                                PATH,
                                Some(IFACE),
                                "showText",
                                &(display.icon, display.label.as_str()),
                            ),
                        )
                        .await,
                        Some(Ok(_))
                    );
                    if ok {
                        self.state.lock().unwrap_or_else(|e| e.into_inner()).method =
                            Method::TextOnly;
                    }
                    return ok;
                }
            }
        }

        matches!(
            timeout(
                CALL_TIMEOUT,
                conn.call_method(
                    Some(SERVICE),
                    PATH,
                    Some(IFACE),
                    "showText",
                    &(display.icon, display.label.as_str()),
                ),
            )
            .await,
            Some(Ok(_))
        )
    }
}

/// No `org.kde.plasmashell` or `/org/kde/osdService` on the bus at all:
/// `showText` would fail too, and we should not cache `TextOnly`.
fn service_absent(err: &zbus::Error) -> bool {
    matches!(
        err,
        zbus::Error::MethodError(name, _, _)
            if matches!(
                name.as_str(),
                "org.freedesktop.DBus.Error.ServiceUnknown"
                    | "org.freedesktop.DBus.Error.NameHasNoOwner"
                    | "org.freedesktop.DBus.Error.UnknownObject"
            )
    )
}

static SESSION: Client = Client::session();

/// Show `display` in Plasma's OSD. Blocks up to about 2 s: call it off the UI
/// thread. False when Plasma did not take it (then show our own window).
pub fn show(display: &Display) -> bool {
    SESSION.show(display)
}
