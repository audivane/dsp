//! The admin socket for `avdsp web`: JSON lines in the engine's envelope,
//! `{"id", "method", "params"?}` answered by `{"id", "ok"}` or
//! `{"id", "error": {"code", "message"}}`. Owner-only.
//!
//! `watch` turns a connection into a watcher: after its null reply the
//! gateway writes `{"event":"devices"}` whenever the device list changes
//! (see [`crate::watchers`]) until the client closes or the gateway stops.

use crate::gateway::Gateway;
use crate::net;
use crate::qr;
use audivane_platform::transport::{self, Listener, Stream};
use audivane_protocol::ipc::RpcError;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::Shutdown;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const MAX_LINE: u64 = 64 << 10;

/// The control socket's version, in `status`. Clients find out about a
/// method an older gateway lacks from its "unknown method" error.
pub const API: u32 = 1;

pub struct Admin {
    path: PathBuf,
    shared: Arc<Shared>,
}

#[derive(Default)]
struct Shared {
    stop: AtomicBool,
    /// A handle to each watcher's connection, to end it at stop.
    watching: Mutex<HashMap<u64, Stream>>,
}

impl Shared {
    fn watching(&self) -> std::sync::MutexGuard<'_, HashMap<u64, Stream>> {
        self.watching.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl Admin {
    /// Bind the socket (replacing a stale one) and serve it on a thread.
    pub fn start(gw: Arc<Gateway>, path: &Path) -> anyhow::Result<Self> {
        if transport::is_socket(path) || path.exists() {
            if Stream::connect(path).is_ok() {
                anyhow::bail!(
                    "another gateway is running (its admin socket {} answers)",
                    path.display()
                );
            }
            let _ = std::fs::remove_file(path);
        }
        if let Some(dir) = path.parent() {
            crate::settings::private_dir(dir)?;
        }
        let listener = Listener::bind(path)?;
        transport::restrict_socket(path)?;
        let shared = Arc::new(Shared::default());
        let s = shared.clone();
        std::thread::Builder::new()
            .name("avweb-admin".into())
            .spawn(move || serve(listener, gw, s))?;
        Ok(Self {
            path: path.to_path_buf(),
            shared,
        })
    }

    /// Stop accepting and end every watcher.
    pub fn stop(&self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        // Wake the accept.
        let _ = Stream::connect(&self.path);
        let _ = std::fs::remove_file(&self.path);
        // A shutdown wakes the watcher's blocked read on both platforms
        // (see `transport`), and its thread then cleans up.
        for (_, s) in self.shared.watching().drain() {
            let _ = s.shutdown(Shutdown::Both);
        }
    }
}

fn serve(listener: Listener, gw: Arc<Gateway>, shared: Arc<Shared>) {
    loop {
        let conn = listener.accept();
        if shared.stop.load(Ordering::SeqCst) {
            return;
        }
        match conn {
            Ok((stream, _)) => {
                let gw = gw.clone();
                let shared = shared.clone();
                let _ = std::thread::Builder::new()
                    .name("avweb-admin-conn".into())
                    .spawn(move || connection(stream, &gw, &shared));
            }
            Err(e) => {
                log::warn!("admin socket: {e}");
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }
}

fn send(w: &mut Stream, v: &Value) -> std::io::Result<()> {
    let mut out = serde_json::to_vec(v).expect("JSON values serialize");
    out.push(b'\n');
    w.write_all(&out).and_then(|()| w.flush())
}

fn connection(stream: Stream, gw: &Gateway, shared: &Shared) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(60)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let Ok(reader) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(reader);
    let mut writer = stream;
    let mut line = String::new();
    loop {
        line.clear();
        match (&mut reader).take(MAX_LINE).read_line(&mut line) {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
        if !line.ends_with('\n') && line.len() as u64 >= MAX_LINE {
            return;
        }
        let reply = match serde_json::from_str::<Value>(line.trim()) {
            Ok(req) => {
                let id = req.get("id").cloned().unwrap_or(Value::Null);
                let method = req.get("method").and_then(Value::as_str).unwrap_or("");
                let r = if method == "watch" {
                    match gw.hub.watchers.add() {
                        Some((wid, rx)) => {
                            return watch(gw, shared, wid, rx, id, reader, writer);
                        }
                        None => Err((
                            RpcError::BAD_STATE,
                            format!(
                                "Too many watchers at once (at most {}).",
                                crate::watchers::MAX_WATCHERS
                            ),
                        )),
                    }
                } else {
                    handle(gw, method, req.get("params"))
                };
                match r {
                    Ok(ok) => json!({"id": id, "ok": ok}),
                    Err((code, message)) => {
                        json!({"id": id, "error": {"code": code, "message": message}})
                    }
                }
            }
            Err(e) => {
                json!({"id": 0, "error": {"code": RpcError::PARSE, "message": e.to_string()}})
            }
        };
        if send(&mut writer, &reply).is_err() {
            return;
        }
    }
}

/// Serve a watcher (`wid`, already counted) until the client closes, a
/// write fails or the gateway stops. A notice for a client that has one
/// pending is folded into it, and a client that leaves a line unread for
/// the write timeout is closed, so a slow watcher never holds anyone up.
fn watch(
    gw: &Gateway,
    shared: &Shared,
    wid: u64,
    rx: Receiver<()>,
    id: Value,
    mut reader: BufReader<Stream>,
    mut writer: Stream,
) {
    let registered = writer.try_clone().is_ok_and(|control| {
        let mut w = shared.watching();
        // Checked under the lock `stop` drains, so a watcher is either
        // drained there or never starts.
        if shared.stop.load(Ordering::SeqCst) {
            return false;
        }
        w.insert(wid, control);
        true
    });
    if !registered {
        gw.hub.watchers.remove(wid);
        return;
    }
    let _ = writer.set_read_timeout(None);
    let notifier = if send(&mut writer, &json!({"id": id, "ok": null})).is_ok() {
        std::thread::Builder::new()
            .name("avweb-admin-watch".into())
            .spawn(move || {
                // Ends when the watcher is removed (its sender dropped).
                while rx.recv().is_ok() {
                    if send(&mut writer, &json!({"event": "devices"})).is_err() {
                        let _ = writer.shutdown(Shutdown::Both);
                        return;
                    }
                }
            })
            .ok()
    } else {
        None
    };
    if notifier.is_some() {
        // Nothing more is expected from a watcher; read only to see it
        // close (or the shutdown from a failed write or from `stop`).
        let mut buf = [0u8; 512];
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
    }
    gw.hub.watchers.remove(wid);
    if let Some(s) = shared.watching().remove(&wid) {
        let _ = s.shutdown(Shutdown::Both);
    }
    if let Some(t) = notifier {
        let _ = t.join();
    }
}

pub fn status(gw: &Gateway) -> Value {
    let addresses = net::display_addresses(&gw.interfaces());
    let devices = gw
        .devices
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .list()
        .len();
    json!({
        "api": API,
        "version": env!("CARGO_PKG_VERSION"),
        "port": gw.port,
        "hostname": gw.hostname,
        "addresses": addresses,
        "devices": devices,
        "engine": if gw.hub.engine_up() { "up" } else { "down" },
    })
}

pub fn pair(gw: &Gateway, invert: bool) -> Value {
    let code = gw.new_code();
    let mut hosts = net::display_addresses(&gw.interfaces());
    if hosts.is_empty() {
        hosts.push("localhost".into());
    }
    let urls: Vec<String> = hosts
        .iter()
        .map(|h| Gateway::pair_link(&net::host_port(h, gw.port), &code).0)
        .collect();
    let qrs: Vec<_> = urls.iter().map(|u| qr::encode(&qr::link_text(u))).collect();
    let qr_text = qrs[0]
        .as_ref()
        .map(|q| qr::terminal(q, invert))
        .unwrap_or_default();
    let qr_svgs: Vec<Option<String>> = qrs.iter().map(|q| q.as_ref().map(qr::svg)).collect();
    json!({
        "code": code,
        "expires_in_s": crate::pairing::CODE_TTL.as_secs(),
        "urls": urls,
        "qr_text": qr_text,
        "qr_svgs": qr_svgs,
    })
}

fn str_param<'a>(params: Option<&'a Value>, k: &str) -> Result<&'a str, (i32, String)> {
    params
        .and_then(|p| p.get(k))
        .and_then(Value::as_str)
        .ok_or_else(|| (RpcError::INVALID_PARAMS, format!("`{k}` must be a string")))
}

fn handle(gw: &Gateway, method: &str, params: Option<&Value>) -> Result<Value, (i32, String)> {
    match method {
        "status" => Ok(status(gw)),
        "pair" => {
            let invert = params
                .and_then(|p| p.get("invert"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            Ok(pair(gw, invert))
        }
        "devices" => Ok(gw.devices_json(None)),
        "revoke" => {
            let id = params
                .and_then(|p| p.get("id"))
                .and_then(Value::as_str)
                .ok_or((
                    RpcError::INVALID_PARAMS,
                    "`id` must be a device id or \"all\"".to_string(),
                ))?;
            let id = (id != "all").then_some(id);
            gw.revoke(id, None)
                .map(|()| Value::Null)
                .map_err(|m| (RpcError::INVALID_PARAMS, m))
        }
        "rename" => {
            let id = str_param(params, "id")?;
            let name = str_param(params, "name")?;
            gw.rename_device(id, name)
                .map(|()| Value::Null)
                .map_err(|m| (RpcError::INVALID_PARAMS, m))
        }
        "pair_cancel" => {
            gw.cancel_code(str_param(params, "code")?);
            Ok(Value::Null)
        }
        _ => Err((
            RpcError::INVALID_REQUEST,
            format!("unknown method `{method}`"),
        )),
    }
}
