//! One WebSocket per tab: calls with ids, notices, events and frames.

use crate::devices::Device;
use crate::gateway::{Gateway, SocketSlot};
use crate::hub::{self, Out, SockChannels, SockHandle};
use crate::{engine, files, qr};
use audivane_dsp_ui::client::{CallError, DaemonClient};
use audivane_dsp_ui::{irinfo, overlays};
use audivane_protocol::ipc::{RpcError, UploadsList};
use axum::extract::ws::{CloseFrame, Message, Utf8Bytes, WebSocket};
use futures_util::{Sink, SinkExt, StreamExt};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::watch;
use tokio::time::Instant;

pub const API: u32 = 1;
pub const MAX_INBOUND: usize = 1 << 20;
pub const MAX_CALLS: usize = 16;
/// Small enough that the message carrying it fits [`MAX_INBOUND`].
pub const MAX_IMPEDANCE_TEXT: usize = 512 << 10;
const PING_EVERY: Duration = Duration::from_secs(20);
/// A socket that has sent no frame for this long is closed.
const PONG_WITHIN: Duration = Duration::from_secs(45);
/// The close frame and the end of the connection, at most.
const CLOSE_WITHIN: Duration = Duration::from_secs(2);

struct Ctx {
    gw: Arc<Gateway>,
    sock: Arc<SockHandle>,
    client: Arc<DaemonClient>,
    device: Device,
    /// `addr:port` the page used, for pairing links.
    host: String,
    closed: AtomicBool,
    outstanding: Mutex<HashSet<u64>>,
}

fn err(code: i32, message: impl Into<String>) -> CallError {
    CallError {
        code,
        message: message.into(),
    }
}

fn bad_args(message: &str) -> CallError {
    err(RpcError::INVALID_PARAMS, message)
}

fn text(v: &Value) -> Utf8Bytes {
    Utf8Bytes::from(serde_json::to_string(v).expect("JSON values serialize"))
}

pub fn hello(gw: &Gateway, device: &Device) -> Value {
    json!({
        "kind": "hello",
        "api": API,
        "version": env!("CARGO_PKG_VERSION"),
        "build": gw.ui.build,
        "platform": Gateway::platform(),
        "device": {"id": device.id, "name": device.name},
    })
}

/// Run blocking work off the async threads.
async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, CallError> + Send + 'static,
) -> Result<T, CallError> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| err(RpcError::INTERNAL, e.to_string()))?
}

pub async fn session(
    gw: Arc<Gateway>,
    socket: WebSocket,
    device: Device,
    host: String,
    slot: SocketSlot,
) {
    let id = gw.next_socket_id();
    let (sock, chans) = SockHandle::new(id, device.id.clone());
    // Both loops watch from here, so no close can come before they look.
    let write_close = sock.close_watch();
    let read_close = sock.close_watch();
    if !gw.register_socket(&sock, text(&hello(&gw, &device))) {
        // Unpaired while the socket was set up.
        sock.close(hub::CLOSE_UNPAIRED);
    }
    let client = Arc::new(DaemonClient::new(gw.engine_path.clone()));
    let ctx = Arc::new(Ctx {
        gw: gw.clone(),
        sock: sock.clone(),
        client,
        device,
        host,
        closed: AtomicBool::new(false),
        outstanding: Mutex::default(),
    });
    let base = Instant::now();
    let alive = Arc::new(AtomicU64::new(0));
    let (tx, rx) = socket.split();
    let writer = tokio::spawn(write_loop(
        tx,
        chans,
        sock.clone(),
        write_close,
        alive.clone(),
        base,
    ));
    read_loop(&ctx, rx, read_close, &alive, base).await;
    sock.close(1000);
    ctx.closed.store(true, Ordering::SeqCst);
    gw.hub.unregister(id);
    let _ = writer.await;
    // Free the engine connections; a call still running resets again when
    // it ends (see `call`).
    let c = ctx.client.clone();
    let _ = tokio::task::spawn_blocking(move || c.reset()).await;
    drop(slot);
}

/// The close code once one is set; the current value counts, so a close
/// set before the loop started is seen.
async fn closed(w: &mut watch::Receiver<Option<u16>>) -> u16 {
    match w.wait_for(Option::is_some).await {
        Ok(c) => c.unwrap_or(1000),
        Err(_) => 1000,
    }
}

/// When a socket that has sent nothing since `last` (time after `base`)
/// is too quiet.
fn quiet_deadline(base: Instant, alive: &AtomicU64) -> Instant {
    let last = Duration::from_millis(alive.load(Ordering::Relaxed));
    base + last + PONG_WITHIN
}

/// How one send ended.
#[derive(Debug, PartialEq)]
enum Sent {
    Done,
    /// The connection failed.
    Lost,
    /// Close with this code instead.
    Close(u16),
}

/// Send one message, giving up when the socket closes, when the send takes
/// [`PONG_WITHIN`], or when the page has been quiet for [`PONG_WITHIN`]
/// meanwhile. The quiet deadline is checked again whenever it passes, so a
/// frame that came in during the send moves it on; the send itself is
/// never started again.
async fn send_within<S>(
    tx: &mut S,
    msg: Message,
    close: &mut watch::Receiver<Option<u16>>,
    alive: &AtomicU64,
    base: Instant,
) -> Sent
where
    S: Sink<Message> + Unpin,
{
    let give_up = Instant::now() + PONG_WITHIN;
    let send = tx.send(msg);
    tokio::pin!(send);
    loop {
        let wake = quiet_deadline(base, alive).min(give_up);
        tokio::select! {
            biased;
            code = closed(close) => return Sent::Close(code),
            r = &mut send => return if r.is_ok() { Sent::Done } else { Sent::Lost },
            _ = tokio::time::sleep_until(wake) => {
                let now = Instant::now();
                if now >= give_up || quiet_deadline(base, alive) <= now {
                    return Sent::Close(hub::CLOSE_TOO_SLOW);
                }
            }
        }
    }
}

async fn write_loop(
    mut tx: futures_util::stream::SplitSink<WebSocket, Message>,
    mut chans: SockChannels,
    sock: Arc<SockHandle>,
    mut close: watch::Receiver<Option<u16>>,
    alive: Arc<AtomicU64>,
    base: Instant,
) {
    let mut ping = tokio::time::interval_at(tokio::time::Instant::now() + PING_EVERY, PING_EVERY);
    ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let code = loop {
        // Any frame from the page counts as a sign of life, a pong or
        // not: a page that sends but never reads is caught by the queue
        // limits and the send timeout instead.
        let deadline = quiet_deadline(base, &alive);
        let (msg, bytes) = tokio::select! {
            biased;
            code = closed(&mut close) => break code,
            _ = tokio::time::sleep_until(deadline) => {
                if quiet_deadline(base, &alive) <= Instant::now() {
                    break hub::CLOSE_TOO_SLOW;
                }
                continue;
            }
            Some(t) = chans.events.recv() => {
                let n = t.len();
                (Message::Text(t), n)
            }
            Some(out) = chans.direct.recv() => match out {
                Out::Text(t) => {
                    let n = t.len();
                    (Message::Text(t), n)
                }
                Out::Close(code) => break code,
            },
            _ = ping.tick() => (Message::Ping(Default::default()), 0),
        };
        match send_within(&mut tx, msg, &mut close, &alive, base).await {
            Sent::Done => sock.sent(bytes),
            Sent::Lost => {
                sock.close(1000);
                return;
            }
            Sent::Close(code) => break code,
        }
    };
    sock.close(code);
    let frame = CloseFrame {
        code,
        reason: Utf8Bytes::from_static(""),
    };
    let _ = tokio::time::timeout(CLOSE_WITHIN, async {
        let _ = tx.send(Message::Close(Some(frame))).await;
        let _ = tx.close().await;
    })
    .await;
}

async fn read_loop(
    ctx: &Arc<Ctx>,
    mut rx: futures_util::stream::SplitStream<WebSocket>,
    mut close: watch::Receiver<Option<u16>>,
    alive: &AtomicU64,
    base: Instant,
) {
    loop {
        let next = tokio::select! {
            biased;
            _ = closed(&mut close) => return,
            m = rx.next() => m,
        };
        let Some(Ok(msg)) = next else {
            return;
        };
        alive.store(base.elapsed().as_millis() as u64, Ordering::Relaxed);
        match msg {
            Message::Text(t) => on_text(ctx, t.as_str()),
            Message::Binary(_) => {
                ctx.sock.close(1003);
                return;
            }
            Message::Close(_) => return,
            Message::Ping(_) | Message::Pong(_) => {}
        }
    }
}

fn on_text(ctx: &Arc<Ctx>, t: &str) {
    let Ok(Value::Object(mut m)) = serde_json::from_str::<Value>(t) else {
        log::debug!(
            "socket {}: a message that is not a JSON object",
            ctx.sock.id
        );
        return;
    };
    let cmd = match m.remove("cmd") {
        Some(Value::String(c)) => c,
        _ => String::new(),
    };
    let args = m.remove("args").unwrap_or(Value::Null);
    match m.get("id") {
        None => notice(ctx, &cmd, &args),
        Some(id) => {
            let Some(id) = id.as_u64().filter(|i| *i > 0) else {
                log::debug!("socket {}: a call without a usable id", ctx.sock.id);
                return;
            };
            start_call(ctx, id, cmd, args);
        }
    }
}

fn notice(ctx: &Arc<Ctx>, cmd: &str, args: &Value) {
    let hub = &ctx.gw.hub;
    let flag = |k: &str| args.get(k).and_then(Value::as_bool);
    match cmd {
        "meters_ack" => hub.ack(&ctx.sock, false),
        "spectrum_ack" => hub.ack(&ctx.sock, true),
        "spectrum_enable" => {
            if let Some(on) = flag("enabled") {
                hub.set_spectrum(&ctx.sock, on);
            }
        }
        "visible" => {
            if let Some(on) = flag("visible") {
                hub.set_visible(&ctx.sock, on);
            }
        }
        _ => log::debug!("socket {}: unknown notice", ctx.sock.id),
    }
}

fn reply(ctx: &Ctx, id: u64, r: Result<Value, CallError>) {
    let v = match r {
        Ok(ok) => json!({"id": id, "ok": ok}),
        Err(e) => json!({"id": id, "err": {"code": e.code, "message": e.message}}),
    };
    ctx.sock.send(Out::Text(text(&v)));
}

fn start_call(ctx: &Arc<Ctx>, id: u64, cmd: String, args: Value) {
    {
        let mut o = ctx.outstanding.lock().unwrap_or_else(|e| e.into_inner());
        if o.len() >= MAX_CALLS {
            drop(o);
            return reply(
                ctx,
                id,
                Err(err(RpcError::BAD_STATE, "Too many calls at once.")),
            );
        }
        if !o.insert(id) {
            drop(o);
            return reply(
                ctx,
                id,
                Err(err(
                    RpcError::INVALID_REQUEST,
                    "That call id is already in use.",
                )),
            );
        }
    }
    let ctx = ctx.clone();
    tokio::spawn(async move {
        let (r, then_close) = dispatch(&ctx, &cmd, args).await;
        ctx.outstanding
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&id);
        reply(&ctx, id, r);
        if let Some(code) = then_close {
            ctx.sock.send(Out::Close(code));
        }
        if ctx.closed.load(Ordering::SeqCst) {
            let c = ctx.client.clone();
            let _ = tokio::task::spawn_blocking(move || c.reset()).await;
        }
    });
}

fn str_arg<'a>(args: &'a Value, k: &str) -> Result<&'a str, CallError> {
    args.get(k)
        .and_then(Value::as_str)
        .ok_or_else(|| bad_args(&format!("`{k}` must be a string")))
}

fn engine_err(message: String) -> CallError {
    err(RpcError::IO, message)
}

/// Run one call. The second value closes this socket after the reply (a
/// device that unpaired itself).
async fn dispatch(
    ctx: &Arc<Ctx>,
    cmd: &str,
    args: Value,
) -> (Result<Value, CallError>, Option<u16>) {
    if cmd == "device_revoke" {
        let id = match str_arg(&args, "id") {
            Ok(id) => id.to_string(),
            Err(e) => return (Err(e), None),
        };
        let own = id == ctx.device.id;
        let (gw, keep) = (ctx.gw.clone(), ctx.sock.id);
        let r = blocking(move || {
            gw.revoke(Some(&id), Some(keep))
                .map(|()| Value::Null)
                .map_err(|m| bad_args(&m))
        })
        .await;
        let close = (r.is_ok() && own).then_some(hub::CLOSE_UNPAIRED);
        return (r, close);
    }
    (run(ctx, cmd, args).await, None)
}

async fn run(ctx: &Arc<Ctx>, cmd: &str, args: Value) -> Result<Value, CallError> {
    let gw = &ctx.gw;
    match cmd {
        "daemon_call" => {
            let mut request = args
                .get("request")
                .cloned()
                .filter(Value::is_object)
                .ok_or_else(|| err(RpcError::INVALID_REQUEST, "request must be an object"))?;
            let ctx = ctx.clone();
            blocking(move || {
                let method = request
                    .get("method")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                #[cfg(not(feature = "stems"))]
                if matches!(
                    method.as_str(),
                    "set_stems" | "list_stems_models" | "import_stems_model" | "remove_stems_model"
                ) {
                    return Err(err(
                        RpcError::INVALID_REQUEST,
                        "Stem separation is unavailable.",
                    ));
                }
                let known = ctx.gw.hub.known_paths();
                let resolve = |p: &str| ctx.gw.files.resolve(p, &known);
                // Files in the uploads folder go on in canonical form; the
                // request is otherwise forwarded as the page wrote it.
                if let Some(params) = request.get_mut("params") {
                    files::forward_paths(&method, params, resolve)?;
                }
                // The engine also reads a struct written as an array of its
                // fields, and merges raw patches onto chain A before it
                // reads them: the request as the engine reads it names no
                // path the rule has not passed.
                files::check_typed(&method, request.get("params"), resolve)?;
                // Work not yet started when the page went away is dropped.
                if ctx.closed.load(Ordering::SeqCst) {
                    return Err(err(CallError::DISCONNECTED, "The page closed."));
                }
                ctx.client.call_request(request)
            })
            .await
        }
        "start_engine" => {
            blocking(|| {
                engine::start_engine()
                    .map(|_| Value::Null)
                    .map_err(engine_err)
            })
            .await
        }
        "restart_engine" => {
            blocking(|| {
                engine::restart_engine()
                    .map(|_| Value::Null)
                    .map_err(engine_err)
            })
            .await
        }
        "engine_at_login" => blocking(|| Ok(json!(engine::engine_at_login().ok()))).await,
        "set_engine_at_login" => {
            let on = args
                .get("enabled")
                .and_then(Value::as_bool)
                .ok_or_else(|| bad_args("`enabled` must be true or false"))?;
            blocking(move || {
                engine::set_engine_at_login(on)
                    .map(|()| Value::Null)
                    .map_err(engine_err)
            })
            .await
        }
        "engine_last_error" => blocking(|| Ok(json!(engine::last_engine_error()))).await,
        "app_version" => Ok(json!(env!("CARGO_PKG_VERSION"))),
        "ir_info" => {
            let path = str_arg(&args, "path")?.to_string();
            let gw = gw.clone();
            blocking(move || {
                let known = gw.hub.known_paths();
                let path = files::check_path(&path, |p| gw.files.resolve(p, &known))?;
                Ok(json!(irinfo::read(std::path::Path::new(&path))))
            })
            .await
        }
        "impedance_parse" => {
            let text = str_arg(&args, "text")?;
            if text.len() > MAX_IMPEDANCE_TEXT {
                return Err(bad_args("The impedance file is larger than 512 KiB."));
            }
            let name = args.get("name").and_then(Value::as_str).unwrap_or("");
            let name = name.trim();
            let name = if name.is_empty() || name.starts_with('.') {
                "Imported curve"
            } else {
                name
            };
            let name: String = name
                .chars()
                .take(audivane_protocol::output_stage::IMPEDANCE_MAX_NAME)
                .collect();
            let text = text.to_string();
            blocking(move || {
                let p = audivane_protocol::parse_impedance_text(&text, name)
                    .map_err(|m| bad_args(&m))?;
                Ok(json!({
                    "curve": p.curve,
                    "raw_points": p.raw_points,
                    "clamped_phase_points": p.clamped_phase_points,
                    "thinned": p.thinned,
                }))
            })
            .await
        }
        "overlays_list" => {
            blocking(|| {
                overlays::dir()
                    .and_then(|d| overlays::list(&d))
                    .map(Value::from)
            })
            .await
        }
        "overlay_save" => {
            let name = str_arg(&args, "name")?.to_string();
            let data = args.get("data").cloned().unwrap_or(Value::Null);
            blocking(move || {
                overlays::dir()
                    .and_then(|d| overlays::save(&d, &name, &data))
                    .map(|()| Value::Null)
            })
            .await
        }
        "overlay_delete" => {
            let name = str_arg(&args, "name")?.to_string();
            blocking(move || {
                overlays::dir()
                    .and_then(|d| overlays::remove(&d, &name))
                    .map(|()| Value::Null)
            })
            .await
        }
        "devices_list" => Ok(gw.devices_json(Some(&ctx.device.id))),
        "device_rename" => {
            let id = str_arg(&args, "id")?.to_string();
            let name = str_arg(&args, "name")?.to_string();
            let gw = gw.clone();
            blocking(move || {
                gw.rename_device(&id, &name)
                    .map(|()| Value::Null)
                    .map_err(|m| bad_args(&m))
            })
            .await
        }
        "pair_new" => {
            let code = gw.new_code();
            let (url, qr_text) = Gateway::pair_link(&gw.link_host(&ctx.host), &code);
            let qr_svg = qr::encode(&qr_text).map(|q| qr::svg(&q));
            Ok(json!({
                "code": code,
                "expires_in_s": crate::pairing::CODE_TTL.as_secs(),
                "url": url,
                "qr_svg": qr_svg,
            }))
        }
        "pair_cancel" => {
            gw.cancel_code(str_arg(&args, "code")?);
            Ok(Value::Null)
        }
        "files_list" => {
            let gw = gw.clone();
            let client = ctx.client.clone();
            blocking(move || files_list(gw, client)).await
        }
        "files_remove" => {
            let path = str_arg(&args, "path")?.to_string();
            let ignore_presets = match args.get("ignore_presets") {
                None | Some(Value::Null) => false,
                Some(Value::Bool(on)) => *on,
                Some(_) => {
                    return Err(bad_args("`ignore_presets` must be true or false"));
                }
            };
            let client = ctx.client.clone();
            blocking(move || {
                let mut params = json!({"path": path});
                if ignore_presets {
                    params["ignore_presets"] = json!(true);
                }
                client.call("uploads_remove", Some(params))?;
                Ok(Value::Null)
            })
            .await
        }
        _ => Err(err(
            RpcError::INVALID_REQUEST,
            format!("Unknown command `{cmd}`."),
        )),
    }
}

fn engine_unknown_method(e: &CallError) -> bool {
    e.code == RpcError::INVALID_REQUEST
        || e.message.contains("unknown method")
        || e.message.contains("unknown variant")
}

/// `files_list`: the engine's `uploads_list`, with the gateway's older shape
/// kept (`in_use` from the uses, plus `uses`, `files`, `label` and
/// `can_remove`). Against an older engine or an unreachable one, fall back
/// to the slice 1 calculation and `can_remove: false`.
fn files_list(gw: Arc<Gateway>, client: Arc<DaemonClient>) -> Result<Value, CallError> {
    let result = client.call("uploads_list", None);
    let value = match result {
        Ok(value) => value,
        Err(e) if engine_unknown_method(&e) || e.code == CallError::DISCONNECTED => {
            return old_files_list(gw, &client);
        }
        Err(e) => return Err(e),
    };
    let Ok(list) = serde_json::from_value::<UploadsList>(value) else {
        return old_files_list(gw, &client);
    };
    let same = audivane_platform::identity::lexical(&list.folder)
        == audivane_platform::identity::lexical(gw.files.root());
    // Warn once per change, not on every listing.
    static MISMATCH: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if MISMATCH.swap(!same, std::sync::atomic::Ordering::Relaxed) != !same && !same {
        log::warn!(
            "the engine's uploads folder {} is not the gateway's {}: removal is disabled",
            list.folder.display(),
            gw.files.root().display()
        );
    }
    let files: Vec<Value> = list
        .entries
        .into_iter()
        .map(|entry| {
            let in_use = !entry.uses.is_empty();
            let mut value = serde_json::to_value(&entry).unwrap_or(Value::Null);
            if let Some(obj) = value.as_object_mut() {
                obj.insert("in_use".into(), json!(in_use));
            }
            value
        })
        .collect();
    Ok(json!({
        "folder": list.folder.to_string_lossy(),
        "files": files,
        "can_remove": same,
    }))
}

fn old_files_list(gw: Arc<Gateway>, client: &DaemonClient) -> Result<Value, CallError> {
    // Ask the engine for the config as it is now, so a listing after an
    // edit's reply sees the new selection even while the subscription's
    // config event is still on its way. With the engine unreachable, keep
    // the last config the hub saw.
    let known = match client.call("get_config", None) {
        Ok(config) => Arc::new(files::config_paths(&config)),
        Err(_) => gw.hub.known_paths(),
    };
    let list = gw.files.list(&known).map_err(|e| {
        err(
            RpcError::IO,
            format!("The uploads folder cannot be read: {e}"),
        )
    })?;
    let files: Vec<Value> = list
        .into_iter()
        .map(|entry| {
            let mut value = serde_json::to_value(&entry).unwrap_or(Value::Null);
            if let Some(obj) = value.as_object_mut() {
                obj.insert("uses".into(), json!([]));
                obj.insert("files".into(), json!(1));
            }
            value
        })
        .collect();
    Ok(json!({
        "folder": gw.files.root().to_string_lossy(),
        "files": files,
        "can_remove": false,
    }))
}
