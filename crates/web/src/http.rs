//! HTTP: request checks, the page and its files, session, pairing,
//! uploads and the WebSocket upgrade.

use crate::devices::{self, Device};
use crate::files::{self, Sniff};
use crate::gateway::Gateway;
use crate::net;
use crate::pairing::{Attempt, random_bytes};
use crate::sets;
use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::ws::rejection::WebSocketUpgradeRejection;
use axum::extract::{ConnectInfo, DefaultBodyLimit, Path, Request, State, WebSocketUpgrade};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, delete, get, post};
use futures_util::StreamExt;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::io::AsyncWriteExt;

pub const COOKIE: &str = "avdsp_device";
pub const MAX_JSON: usize = 64 << 10;
const COOKIE_AGE_S: u64 = 315_360_000;

pub fn router(gw: Arc<Gateway>) -> Router {
    Router::new()
        .route("/api/session", get(session))
        .route("/api/pair", post(pair))
        .route("/api/upload/{kind}/{name}", post(upload))
        .route("/api/upload-set", post(upload_set_start))
        .route("/api/upload-set/{id}/finish", post(upload_set_finish))
        .route("/api/upload-set/{id}/{*path}", post(upload_set_file))
        .route("/api/upload-set/{id}", delete(upload_set_abandon))
        .route("/api/{*rest}", any(api_not_found))
        .route("/api", any(api_not_found))
        .route("/ws", get(ws))
        .fallback(page)
        .layer(DefaultBodyLimit::max(MAX_JSON))
        .layer(middleware::from_fn_with_state(gw.clone(), guard))
        .with_state(gw)
}

fn json_error(status: StatusCode, error: &str) -> Response {
    (status, axum::Json(json!({"error": error}))).into_response()
}

fn plain(status: StatusCode, text: &'static str) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        text,
    )
        .into_response()
}

/// The one Host header, when there is exactly one.
fn single(headers: &HeaderMap, name: header::HeaderName) -> Option<&str> {
    let mut it = headers.get_all(name).iter();
    let first = it.next()?;
    if it.next().is_some() {
        return None;
    }
    first.to_str().ok()
}

fn is_upgrade(req: &Request) -> bool {
    req.headers()
        .get(header::UPGRADE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case("websocket"))
}

fn misdirected(gw: &Gateway) -> Response {
    let addr = net::display_addresses(&gw.interfaces())
        .into_iter()
        .next()
        .unwrap_or_else(|| "localhost".into());
    let url = format!("http://{}/", net::host_port(&addr, gw.port));
    let body = format!(
        "<!doctype html><meta charset=\"utf-8\"><title>Audivane DSP</title>\
         <p>This address does not reach Audivane DSP. Open <a href=\"{url}\">{url}</a> instead.</p>"
    );
    (
        StatusCode::MISDIRECTED_REQUEST,
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        body,
    )
        .into_response()
}

/// Checks 1 to 3 on every request, and the response headers.
async fn guard(
    State(gw): State<Arc<Gateway>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    req: Request,
    next: Next,
) -> Response {
    let mut resp = check(&gw, peer, req, next).await;
    let h = resp.headers_mut();
    h.insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
    h.insert("referrer-policy", HeaderValue::from_static("no-referrer"));
    h.insert("x-frame-options", HeaderValue::from_static("DENY"));
    if let Ok(v) = HeaderValue::from_str(&gw.ui.csp) {
        h.insert("content-security-policy", v);
    }
    resp
}

async fn check(gw: &Arc<Gateway>, peer: SocketAddr, req: Request, next: Next) -> Response {
    let ifaces = gw.interfaces();
    if !net::peer_allowed(peer.ip(), &ifaces) {
        return plain(StatusCode::FORBIDDEN, "Forbidden.");
    }
    let Some(host) = single(req.headers(), header::HOST) else {
        return misdirected(gw);
    };
    if !net::host_allowed(host, gw.port, &gw.names, &ifaces) {
        return misdirected(gw);
    }
    if req.method() != Method::GET || is_upgrade(&req) {
        let ok =
            single(req.headers(), header::ORIGIN).is_some_and(|o| net::origin_allowed(o, host));
        if !ok {
            return plain(StatusCode::FORBIDDEN, "Forbidden.");
        }
    }
    next.run(req).await
}

/// The device cookie's value.
fn cookie_token(headers: &HeaderMap) -> Option<String> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|kv| kv.trim().split_once('='))
        .find(|(k, _)| *k == COOKIE)
        .map(|(_, v)| v.trim().to_string())
}

fn device(gw: &Gateway, headers: &HeaderMap) -> Option<Device> {
    gw.authenticate(&cookie_token(headers)?)
}

fn unpaired() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        axum::Json(json!({"paired": false, "error": "unpaired"})),
    )
        .into_response()
}

async fn session(State(gw): State<Arc<Gateway>>, headers: HeaderMap) -> Response {
    let base = json!({
        "api": crate::ws::API,
        "version": env!("CARGO_PKG_VERSION"),
        "build": gw.ui.build,
    });
    let Value::Object(mut obj) = base else {
        unreachable!()
    };
    match device(&gw, &headers) {
        Some(d) => {
            obj.insert("paired".into(), json!(true));
            obj.insert("device".into(), json!({"id": d.id, "name": d.name}));
            obj.insert("platform".into(), json!(Gateway::platform()));
            axum::Json(Value::Object(obj)).into_response()
        }
        None => {
            obj.insert("paired".into(), json!(false));
            (StatusCode::UNAUTHORIZED, axum::Json(Value::Object(obj))).into_response()
        }
    }
}

fn is_json(headers: &HeaderMap) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("application/json"))
}

async fn pair(State(gw): State<Arc<Gateway>>, headers: HeaderMap, body: Bytes) -> Response {
    if !is_json(&headers) {
        return json_error(StatusCode::UNSUPPORTED_MEDIA_TYPE, "json");
    }
    let Ok(v) = serde_json::from_slice::<Value>(&body) else {
        return json_error(StatusCode::BAD_REQUEST, "json");
    };
    let code = v.get("code").and_then(Value::as_str).unwrap_or("");
    let outcome = gw
        .pairing
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .attempt(code, std::time::Instant::now());
    match outcome {
        Attempt::Paired => {}
        Attempt::Invalid => return json_error(StatusCode::FORBIDDEN, "invalid"),
        Attempt::Locked => {
            log::warn!("pairing locked after too many wrong codes; mint a new one");
            return json_error(StatusCode::FORBIDDEN, "locked");
        }
    }
    let ua = headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let name = v
        .get("name")
        .and_then(Value::as_str)
        .and_then(devices::clean_name)
        .unwrap_or_else(|| devices::guess_name(ua).to_string());
    let store = gw.clone();
    let added = tokio::task::spawn_blocking(move || {
        store
            .devices
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .add(&name, devices::now_s())
    })
    .await;
    let (d, token) = match added {
        Ok(Ok(x)) => x,
        Ok(Err(e)) => {
            log::error!("cannot save the paired devices: {e}");
            return json_error(StatusCode::INTERNAL_SERVER_ERROR, "storage");
        }
        Err(_) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, "storage"),
    };
    log::info!("paired a new device ({})", d.name);
    gw.hub.devices_changed();
    let cookie =
        format!("{COOKIE}={token}; HttpOnly; SameSite=Strict; Path=/; Max-Age={COOKIE_AGE_S}");
    let mut resp = axum::Json(json!({"device": {"id": d.id, "name": d.name}})).into_response();
    if let Ok(v) = HeaderValue::from_str(&cookie) {
        resp.headers_mut().insert(header::SET_COOKIE, v);
    }
    resp
}

/// An upload whose body sends nothing for this long is stopped.
pub const STALL: std::time::Duration = std::time::Duration::from_secs(30);

/// Removes a partial upload, gives back its promised space and frees the
/// device's upload slot.
struct UploadGuard {
    gw: Arc<Gateway>,
    device: String,
    ticket: Option<files::Ticket>,
    part: Option<std::path::PathBuf>,
}

impl Drop for UploadGuard {
    fn drop(&mut self) {
        // Rechecks the folders first: one replaced during the upload is
        // left alone.
        if let Some(p) = self.part.take() {
            self.gw.files.remove_part(&p);
        }
        // After the file is removed, so the space is always counted, as a
        // file or as a promise. A part that could not be removed stops
        // counting as this upload's once the ticket goes.
        drop(self.ticket.take());
        self.gw
            .uploads
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.device);
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Flush, then sync. The last buffered write's error comes from the flush:
/// `sync_all` waits for that write but keeps its error for the next one.
pub(crate) async fn settle(file: &mut tokio::fs::File) -> std::io::Result<()> {
    file.flush().await?;
    file.sync_all().await
}

async fn upload(
    State(gw): State<Arc<Gateway>>,
    Path((kind, name)): Path<(String, String)>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let Some(dev) = device(&gw, &headers) else {
        return unpaired();
    };
    if !matches!(kind.as_str(), "ir" | "binaural") {
        return json_error(StatusCode::NOT_FOUND, "kind");
    }
    if !files::name_ok(&name) {
        return json_error(StatusCode::BAD_REQUEST, "name");
    }
    let octets = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case("application/octet-stream"));
    if !octets {
        return json_error(StatusCode::UNSUPPORTED_MEDIA_TYPE, "content");
    }
    let limits = gw.files.limits;
    let cap = limits.cap(&kind);
    let expected = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());
    if expected.is_some_and(|n| n > cap) {
        return json_error(StatusCode::PAYLOAD_TOO_LARGE, "too_large");
    }
    if !gw
        .uploads
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(dev.id.clone())
    {
        return json_error(StatusCode::CONFLICT, "busy");
    }
    let mut guard = UploadGuard {
        gw: gw.clone(),
        device: dev.id.clone(),
        ticket: None,
        part: None,
    };

    // Space: the folder cap and the free-space reserve, shared with the
    // uploads of other devices.
    let dir = gw.files.kind_dir(&kind);
    let want = expected.unwrap_or(cap);
    // The worker's result owns the ticket: when this request is dropped
    // before it is read, the ticket is dropped with it and the space
    // goes back.
    let reserved = {
        let gw = gw.clone();
        tokio::task::spawn_blocking(move || gw.files.reserve(want)).await
    };
    match reserved {
        Ok(Ok(t)) => guard.ticket = Some(t),
        Ok(Err(files::NoRoom::Full)) => {
            return json_error(StatusCode::INSUFFICIENT_STORAGE, "no_space");
        }
        Ok(Err(files::NoRoom::Io(e))) => {
            log::error!("uploads folder: {e}");
            return json_error(StatusCode::INTERNAL_SERVER_ERROR, "storage");
        }
        Err(_) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, "storage"),
    }

    let stem: String = name
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(16)
        .collect();
    // In the gateway's own partial folder, on the same file system, so the
    // final move into `dir` is atomic and never replaces a file.
    let part = gw
        .files
        .part_dir()
        .join(format!("{kind}-{stem}.{}.part", hex(&random_bytes::<4>())));
    let file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&part)
        .await;
    let mut file = match file {
        Ok(f) => f,
        Err(e) => {
            log::error!("cannot create {}: {e}", part.display());
            return json_error(StatusCode::INTERNAL_SERVER_ERROR, "storage");
        }
    };
    guard.part = Some(part.clone());
    if let Some(t) = &guard.ticket {
        t.set_part(part.clone());
    }

    let mut stream = body.into_data_stream();
    let mut sha = Sha256::new();
    let mut head: Vec<u8> = Vec::with_capacity(files::SNIFF_LEN);
    let mut sniffed: Option<Sniff> = None;
    let mut written: u64 = 0;
    loop {
        // A body that sends nothing for a while is given up, so its part,
        // promise and device slot go back (the guard).
        let chunk = match tokio::time::timeout(STALL, stream.next()).await {
            Ok(Some(chunk)) => chunk,
            Ok(None) => break,
            Err(_) => {
                log::info!("an upload sent nothing for {} s; stopped", STALL.as_secs());
                return json_error(StatusCode::REQUEST_TIMEOUT, "stalled");
            }
        };
        let Ok(chunk) = chunk else {
            return json_error(StatusCode::BAD_REQUEST, "aborted");
        };
        written += chunk.len() as u64;
        if written > cap {
            return json_error(StatusCode::PAYLOAD_TOO_LARGE, "too_large");
        }
        // More than was promised (a body longer than its length).
        if written > want {
            return json_error(StatusCode::INSUFFICIENT_STORAGE, "no_space");
        }
        if sniffed.is_none() {
            let need = files::SNIFF_LEN - head.len();
            head.extend_from_slice(&chunk[..need.min(chunk.len())]);
            if head.len() == files::SNIFF_LEN {
                let s = files::sniff(&head);
                if !files::content_ok(&kind, s) {
                    return json_error(StatusCode::UNSUPPORTED_MEDIA_TYPE, "content");
                }
                sniffed = Some(s);
            }
        }
        sha.update(&chunk);
        if let Err(e) = file.write_all(&chunk).await {
            log::error!("upload write: {e}");
            return json_error(StatusCode::INSUFFICIENT_STORAGE, "no_space");
        }
    }
    let Some(sniffed) = sniffed else {
        return json_error(StatusCode::UNSUPPORTED_MEDIA_TYPE, "content");
    };
    if let Err(e) = settle(&mut file).await {
        log::error!("upload write: {e}");
        return json_error(StatusCode::INSUFFICIENT_STORAGE, "no_space");
    }
    drop(file);
    let final_name = files::sanitize(&name, sniffed);
    let digest: [u8; 32] = sha.finalize().into();
    let store = gw.clone();
    // The ticket goes to the worker: publication gives the promise back in
    // the same step that makes the file finished, and if this request is
    // dropped meanwhile the worker still drops it.
    let ticket = guard.ticket.take();
    let done = tokio::task::spawn_blocking(move || {
        let path =
            store
                .files
                .publish(&dir, &part, &final_name, written, digest, ticket.as_ref())?;
        drop(ticket);
        let info = (sniffed == Sniff::Wave)
            .then(|| audivane_dsp_ui::irinfo::read(&path))
            .flatten();
        Ok::<_, std::io::Error>((path, info))
    })
    .await;
    match done {
        Ok(Ok((path, info))) => {
            guard.part = None;
            log::info!("stored an upload ({kind}, {written} bytes)");
            axum::Json(json!({"path": path.to_string_lossy(), "info": info})).into_response()
        }
        Ok(Err(e)) if e.kind() == std::io::ErrorKind::WouldBlock => {
            json_error(StatusCode::CONFLICT, "busy")
        }
        Ok(Err(e)) => {
            log::error!("upload: {e}");
            json_error(StatusCode::INTERNAL_SERVER_ERROR, "storage")
        }
        Err(_) => json_error(StatusCode::INTERNAL_SERVER_ERROR, "storage"),
    }
}

fn set_problem(p: sets::SetProblem) -> Response {
    let mut body = json!({"error": p.message});
    if let Some(name) = p.name {
        body["name"] = json!(name);
    }
    (p.status, axum::Json(body)).into_response()
}

fn set_error(status: StatusCode, message: impl Into<String>) -> Response {
    set_problem(sets::SetProblem {
        status,
        message: message.into(),
        name: None,
    })
}

fn release_upload_slot(gw: &Gateway, device: &str) {
    gw.uploads
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(device);
}

#[cfg(feature = "stems")]
/// Refuse a declared model set when the same import plus loaded-model
/// estimate the engine checks does not fit the available memory, before any
/// byte moves or the upload slot is taken.
pub(crate) fn model_set_memory_check(
    plan: &sets::ModelPlan,
    available: Option<u64>,
) -> Result<(), String> {
    let native = plan.files.contains_key("weights.bin");
    let sizes: Vec<u64> = plan
        .files
        .iter()
        .filter(|(path, _)| native || path.to_ascii_lowercase().ends_with(".onnx"))
        .map(|(_, &bytes)| bytes)
        .collect();
    let Some(est) = audivane_platform::memory::estimate(&sizes) else {
        return Ok(());
    };
    audivane_platform::memory::check_estimate(&est, available)
}

/// `POST /api/upload-set`: validate a room bundle or stem model set's
/// declared files before any byte moves, take the device's upload slot and
/// promise the sum of bytes.
async fn upload_set_start(
    State(gw): State<Arc<Gateway>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let Some(dev) = device(&gw, &headers) else {
        return unpaired();
    };
    if !is_json(&headers) {
        return json_error(StatusCode::UNSUPPORTED_MEDIA_TYPE, "json");
    }
    let Ok(req) = serde_json::from_slice::<sets::StartBody>(&body) else {
        return json_error(StatusCode::BAD_REQUEST, "json");
    };
    let plan = match req.kind.as_str() {
        "room" => match sets::plan_room(&req.files) {
            Ok(p) => sets::SetPlan::Room(p),
            Err(e) => return set_problem(e),
        },
        #[cfg(feature = "stems")]
        "model" => match sets::plan_model(&req.files) {
            Ok(p) => sets::SetPlan::Model(p),
            Err(e) => return set_problem(e),
        },
        _ => {
            let message = if cfg!(feature = "stems") {
                "Only room bundle and stem model uploads are available on this box."
            } else {
                "Only room bundle uploads are available on this box."
            };
            return set_error(StatusCode::BAD_REQUEST, message);
        }
    };
    #[cfg(feature = "stems")]
    if let sets::SetPlan::Model(model) = &plan
        && let Err(message) =
            model_set_memory_check(model, audivane_platform::memory::available_memory())
    {
        return set_error(StatusCode::BAD_REQUEST, message);
    }
    if !gw
        .uploads
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(dev.id.clone())
    {
        return json_error(StatusCode::CONFLICT, "busy");
    }
    // A model set promises twice its declared bytes: the engine copies the
    // graphs to `<data>/stems/.import-*` on the same disk before the
    // staging folder is removed.
    let total = match &plan {
        #[cfg(feature = "stems")]
        sets::SetPlan::Model(_) => plan.total().saturating_mul(2),
        sets::SetPlan::Room(_) => plan.total(),
    };
    let reserved = {
        let gw = gw.clone();
        tokio::task::spawn_blocking(move || gw.files.reserve(total)).await
    };
    let ticket = match reserved {
        Ok(Ok(t)) => t,
        Ok(Err(files::NoRoom::Full)) => {
            release_upload_slot(&gw, &dev.id);
            return json_error(StatusCode::INSUFFICIENT_STORAGE, "no_space");
        }
        Ok(Err(files::NoRoom::Io(e))) => {
            log::error!("uploads folder: {e}");
            release_upload_slot(&gw, &dev.id);
            return json_error(StatusCode::INTERNAL_SERVER_ERROR, "storage");
        }
        Err(_) => {
            release_upload_slot(&gw, &dev.id);
            return json_error(StatusCode::INTERNAL_SERVER_ERROR, "storage");
        }
    };
    let (id, staging) = loop {
        let id = sets::new_id();
        let made = {
            let gw = gw.clone();
            let id2 = id.clone();
            tokio::task::spawn_blocking(move || gw.files.create_set_dir(&id2)).await
        };
        match made {
            Ok(Ok(Some(dir))) => break (id, dir),
            Ok(Ok(None)) => continue,
            Ok(Err(e)) => {
                log::error!("cannot create a staging folder: {e}");
                drop(ticket);
                release_upload_slot(&gw, &dev.id);
                return json_error(StatusCode::INTERNAL_SERVER_ERROR, "storage");
            }
            Err(_) => {
                drop(ticket);
                release_upload_slot(&gw, &dev.id);
                return json_error(StatusCode::INTERNAL_SERVER_ERROR, "storage");
            }
        }
    };
    ticket.set_part(staging.clone());
    gw.sets.insert(
        id.clone(),
        sets::SetSession {
            id: id.clone(),
            device: dev.id.clone(),
            kind: req.kind,
            plan,
            uploaded: Default::default(),
            uploading: Default::default(),
            staging,
            ticket: Some(ticket),
            last: tokio::time::Instant::now(),
            alive: true,
            finishing: false,
            import: None,
            seen_running: false,
            engine_instance: None,
        },
    );
    sets::spawn_expiry(gw.clone(), id.clone());
    log::info!("started an upload set ({id})");
    axum::Json(json!({"set": id})).into_response()
}

/// Clears a file's in-progress marker and removes a partial staging file on
/// every return path except a successful upload.
struct SetFileGuard {
    gw: Arc<Gateway>,
    session: std::sync::Arc<std::sync::Mutex<sets::SetSession>>,
    path: String,
    staging_file: std::path::PathBuf,
    keep: bool,
}

impl Drop for SetFileGuard {
    fn drop(&mut self) {
        let abandoned = {
            let mut s = sets::lock(&self.session);
            s.uploading.remove(&self.path);
            if s.alive {
                s.last = tokio::time::Instant::now();
            }
            !s.alive
        };
        if !self.keep
            && std::fs::symlink_metadata(&self.staging_file)
                .is_ok_and(|m| m.is_file() && !m.file_type().is_symlink())
        {
            let _ = std::fs::remove_file(&self.staging_file);
        }
        if abandoned {
            sets::cleanup_abandoned(&self.gw, &self.session);
        }
    }
}

/// `POST /api/upload-set/<id>/<path>`: stream one declared file into the
/// set's staging folder. Body must be octet-stream, match the declared
/// bytes exactly, and a WAV must start with RIFF/WAVE.
async fn upload_set_file(
    State(gw): State<Arc<Gateway>>,
    Path((id, path)): Path<(String, String)>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let Some(dev) = device(&gw, &headers) else {
        return unpaired();
    };
    let octets = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case("application/octet-stream"));
    if !octets {
        return json_error(StatusCode::UNSUPPORTED_MEDIA_TYPE, "content");
    }
    let Some(session) = gw.sets.get(&id) else {
        return json_error(StatusCode::NOT_FOUND, "set");
    };
    let (staging, declared) = {
        let mut s = sets::lock(&session);
        if !s.alive || s.device != dev.id {
            return json_error(StatusCode::NOT_FOUND, "set");
        }
        if s.finishing {
            return json_error(StatusCode::CONFLICT, "busy");
        }
        let Some(&bytes) = s.plan.files().get(&path) else {
            return json_error(StatusCode::BAD_REQUEST, "name");
        };
        if !s.uploading.insert(path.clone()) {
            return json_error(StatusCode::CONFLICT, "busy");
        }
        s.uploaded.remove(&path);
        s.last = tokio::time::Instant::now();
        (s.staging.clone(), bytes)
    };
    let staging_file = staging.join(&path);
    let mut guard = SetFileGuard {
        gw: gw.clone(),
        session: session.clone(),
        path: path.clone(),
        staging_file: staging_file.clone(),
        keep: false,
    };
    if let Some(n) = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok())
    {
        if n > declared {
            return json_error(StatusCode::PAYLOAD_TOO_LARGE, "too_large");
        }
        if n != declared {
            return json_error(StatusCode::BAD_REQUEST, "size");
        }
    }
    if let Err(e) = gw.files.check_dirs() {
        log::error!("uploads folder: {e}");
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, "storage");
    }
    if let Some(parent) = staging_file.parent()
        && parent != staging
        && let Err(e) = tokio::fs::create_dir_all(parent).await
    {
        log::error!("cannot create {}: {e}", parent.display());
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, "storage");
    }
    let file = tokio::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&staging_file)
        .await;
    let mut file = match file {
        Ok(f) => f,
        Err(e) => {
            log::error!("cannot create {}: {e}", staging_file.display());
            return json_error(StatusCode::INTERNAL_SERVER_ERROR, "storage");
        }
    };
    let is_wav = path
        .rsplit_once('.')
        .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("wav"));
    let mut stream = body.into_data_stream();
    let mut sha = sets::Hasher::default();
    let mut head: Vec<u8> = Vec::with_capacity(files::SNIFF_LEN);
    let mut sniffed = false;
    let mut written: u64 = 0;
    loop {
        let chunk = match tokio::time::timeout(STALL, stream.next()).await {
            Ok(Some(chunk)) => chunk,
            Ok(None) => break,
            Err(_) => {
                log::info!(
                    "an upload set file sent nothing for {} s; stopped",
                    STALL.as_secs()
                );
                return json_error(StatusCode::REQUEST_TIMEOUT, "stalled");
            }
        };
        let Ok(chunk) = chunk else {
            return json_error(StatusCode::BAD_REQUEST, "aborted");
        };
        {
            let s = sets::lock(&session);
            if !s.alive {
                return json_error(StatusCode::NOT_FOUND, "set");
            }
        }
        written += chunk.len() as u64;
        if written > declared {
            return json_error(StatusCode::PAYLOAD_TOO_LARGE, "too_large");
        }
        if is_wav && !sniffed {
            let need = files::SNIFF_LEN - head.len();
            head.extend_from_slice(&chunk[..need.min(chunk.len())]);
            if head.len() == files::SNIFF_LEN {
                if files::sniff(&head) != Sniff::Wave {
                    return json_error(StatusCode::UNSUPPORTED_MEDIA_TYPE, "content");
                }
                sniffed = true;
            }
        }
        sha.update(&chunk);
        if let Err(e) = file.write_all(&chunk).await {
            log::error!("upload set write: {e}");
            return json_error(StatusCode::INSUFFICIENT_STORAGE, "no_space");
        }
    }
    if is_wav && !sniffed {
        return json_error(StatusCode::UNSUPPORTED_MEDIA_TYPE, "content");
    }
    if written != declared {
        return json_error(StatusCode::BAD_REQUEST, "size");
    }
    if let Err(e) = settle(&mut file).await {
        log::error!("upload set write: {e}");
        return json_error(StatusCode::INSUFFICIENT_STORAGE, "no_space");
    }
    drop(file);
    let digest = sha.finish();
    {
        let mut s = sets::lock(&session);
        if !s.alive || s.finishing || !s.uploading.contains(&path) {
            return json_error(StatusCode::NOT_FOUND, "set");
        }
        s.uploaded.insert(
            path.clone(),
            sets::UploadedFile {
                bytes: written,
                sha: digest,
            },
        );
        s.last = tokio::time::Instant::now();
    }
    guard.keep = true;
    log::info!("staged an upload set file ({id}, {path}, {written} bytes)");
    axum::Json(json!({"ok": true})).into_response()
}

/// `POST /api/upload-set/<id>/finish`: check the room manifest safely and
/// place the folder under `room/`, or validate a stem model set and hand its
/// staging folder to the engine's `import_stems_model` (replying with the
/// import number the gateway watches). On a refusal the set stays staged
/// until cancelled or timed out.
async fn upload_set_finish(
    State(gw): State<Arc<Gateway>>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    let Some(dev) = device(&gw, &headers) else {
        return unpaired();
    };
    let Some(session) = gw.sets.get(&id) else {
        return json_error(StatusCode::NOT_FOUND, "set");
    };
    let (staging, plan, uploaded, ticket, device_id) = {
        let mut s = sets::lock(&session);
        if !s.alive || s.device != dev.id {
            return json_error(StatusCode::NOT_FOUND, "set");
        }
        if s.finishing || !s.uploading.is_empty() || s.import.is_some() {
            return json_error(StatusCode::CONFLICT, "busy");
        }
        if s.uploaded.len() != s.plan.files().len() {
            return set_error(
                StatusCode::BAD_REQUEST,
                "The upload set is not complete. Send every file before finishing or cancel the set.",
            );
        }
        s.finishing = true;
        s.last = tokio::time::Instant::now();
        (
            s.staging.clone(),
            s.plan.clone(),
            s.uploaded.clone(),
            s.ticket.take(),
            s.device.clone(),
        )
    };
    enum Done {
        Room(sets::FinishReply),
        #[cfg(feature = "stems")]
        Model {
            import: u64,
            instance: Option<String>,
            finished: bool,
        },
    }
    #[cfg(feature = "stems")]
    let protect_staging = staging.clone();
    let work = {
        let gw2 = gw.clone();
        tokio::task::spawn_blocking(move || {
            let result = match plan {
                sets::SetPlan::Room(room) => {
                    sets::finish_room(&gw2.files, &staging, &room, &uploaded, ticket.as_ref())
                        .map(Done::Room)
                }
                #[cfg(feature = "stems")]
                sets::SetPlan::Model(model) => (|| -> Result<Done, sets::SetProblem> {
                    sets::validate_model_set(&gw2.files, &staging, &model, &uploaded)?;
                    let params = json!({"path": staging.to_string_lossy()});
                    let reply = gw2
                        .engine
                        .call("import_stems_model", Some(params))
                        .map_err(|e| {
                            if matches!(
                                e.code,
                                audivane_dsp_ui::client::CallError::DISCONNECTED
                                    | audivane_dsp_ui::client::CallError::TIMEOUT
                            ) {
                                sets::SetProblem {
                                    status: StatusCode::SERVICE_UNAVAILABLE,
                                    message: format!(
                                        "The engine could not start the model import: {}",
                                        e.message
                                    ),
                                    name: None,
                                }
                            } else {
                                sets::SetProblem::unprocessable(e.message, None)
                            }
                        })?;
                    let import = reply.get("import").and_then(Value::as_u64).ok_or_else(|| {
                        sets::SetProblem::unprocessable(
                            "The engine did not accept the model import.",
                            None,
                        )
                    })?;
                    let status = gw2.engine.call("status", None).ok();
                    let instance = status
                        .as_ref()
                        .and_then(|v| v.pointer("/volume/instance").and_then(Value::as_str))
                        .map(str::to_owned)
                        .or_else(|| gw2.hub.engine_instance());
                    let finished = status.as_ref().is_some_and(|v| {
                        let imp = v.pointer("/stems/import");
                        let state = imp.and_then(|x| x.get("state")).and_then(Value::as_str);
                        let n = imp.and_then(|x| x.get("n")).and_then(Value::as_u64);
                        matches!(state, Some("done") | Some("failed")) && n == Some(import)
                    });
                    Ok(Done::Model {
                        import,
                        instance,
                        finished,
                    })
                })(),
            };
            (result, ticket)
        })
        .await
    };
    match work {
        Ok((Ok(Done::Room(reply)), ticket)) => {
            let mut s = sets::lock(&session);
            s.alive = false;
            drop(s);
            gw.sets.remove(&id);
            drop(ticket);
            release_upload_slot(&gw, &device_id);
            log::info!("placed a room bundle ({})", reply.path);
            axum::Json(json!({"path": reply.path, "label": reply.label})).into_response()
        }
        #[cfg(feature = "stems")]
        Ok((
            Ok(Done::Model {
                import,
                instance,
                finished,
            }),
            ticket,
        )) => {
            {
                let mut s = sets::lock(&session);
                s.import = Some(import);
                s.seen_running = false;
                s.engine_instance = instance;
                s.ticket = ticket;
                s.finishing = true;
                s.last = tokio::time::Instant::now();
            }
            gw.files.protect_set(&protect_staging);
            release_upload_slot(&gw, &device_id);
            log::info!("started a stem model import ({import}) from upload set ({id})");
            if finished {
                sets::cleanup_imported_model(&gw, &session);
            } else if let Some(last) = gw.hub.last_status() {
                let last_instance = last
                    .pointer("/volume/instance")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let session_instance = sets::lock(&session).engine_instance.clone();
                // An old engine's last status is not this import's status.
                if last_instance == session_instance || last_instance.is_none() {
                    gw.on_status_event(&last);
                }
            }
            axum::Json(json!({"import": import})).into_response()
        }
        Ok((Err(problem), ticket)) => {
            let mut s = sets::lock(&session);
            if s.alive {
                s.finishing = false;
                s.ticket = ticket;
                s.last = tokio::time::Instant::now();
            }
            drop(s);
            set_problem(problem)
        }
        Err(e) => {
            log::error!("upload set finish worker: {e}");
            let (staging, device_id) = {
                let mut s = sets::lock(&session);
                s.alive = false;
                s.finishing = false;
                let ticket = s.ticket.take();
                let staging = s.staging.clone();
                let device_id = s.device.clone();
                drop(s);
                drop(ticket);
                (staging, device_id)
            };
            gw.sets.remove(&id);
            gw.files.remove_set_dir(&staging);
            release_upload_slot(&gw, &device_id);
            json_error(StatusCode::INTERNAL_SERVER_ERROR, "storage")
        }
    }
}

/// `DELETE /api/upload-set/<id>`: abandon a set, remove its staging folder,
/// give back its promise and free the device's upload slot.
async fn upload_set_abandon(
    State(gw): State<Arc<Gateway>>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    let Some(dev) = device(&gw, &headers) else {
        return unpaired();
    };
    let Some(session) = gw.sets.get(&id) else {
        return json_error(StatusCode::NOT_FOUND, "set");
    };
    {
        let s = sets::lock(&session);
        if s.device != dev.id {
            return json_error(StatusCode::NOT_FOUND, "set");
        }
        if s.finishing {
            return json_error(StatusCode::CONFLICT, "busy");
        }
    }
    let gw2 = gw.clone();
    let id2 = id.clone();
    let done = tokio::task::spawn_blocking(move || sets::abandon(&gw2, &id2)).await;
    if matches!(done, Ok(true)) {
        log::info!("abandoned an upload set ({id})");
        axum::Json(json!({"ok": true})).into_response()
    } else {
        json_error(StatusCode::NOT_FOUND, "set")
    }
}

async fn api_not_found(State(gw): State<Arc<Gateway>>, headers: HeaderMap) -> Response {
    if device(&gw, &headers).is_none() {
        return unpaired();
    }
    json_error(StatusCode::NOT_FOUND, "not_found")
}

async fn ws(
    State(gw): State<Arc<Gateway>>,
    headers: HeaderMap,
    upgrade: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
) -> Response {
    let Some(dev) = device(&gw, &headers) else {
        return unpaired();
    };
    let upgrade = match upgrade {
        Ok(u) => u,
        Err(e) => return e.into_response(),
    };
    let Some(slot) = gw.socket_slot() else {
        return plain(StatusCode::SERVICE_UNAVAILABLE, "Too many open pages.");
    };
    let host = single(&headers, header::HOST)
        .unwrap_or_default()
        .to_string();
    upgrade
        .max_message_size(crate::ws::MAX_INBOUND)
        .max_frame_size(crate::ws::MAX_INBOUND)
        .on_upgrade(move |socket| crate::ws::session(gw, socket, dev, host, slot))
}

/// The page for `/`, `/p/<code>` and paths without a file extension; the
/// built files otherwise.
async fn page(State(gw): State<Arc<Gateway>>, method: Method, uri: axum::http::Uri) -> Response {
    if method != Method::GET && method != Method::HEAD {
        return plain(StatusCode::METHOD_NOT_ALLOWED, "Method not allowed.");
    }
    let path = uri.path();
    let last = path.rsplit('/').next().unwrap_or("");
    if path == "/" || !last.contains('.') {
        return gw.ui.index_response();
    }
    // `file` also catches the other names that reach the built page.
    if last.eq_ignore_ascii_case("index.html") {
        return crate::ui::Ui::to_root();
    }
    gw.ui.file(path).await
}
