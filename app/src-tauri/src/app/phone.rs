//! Phone control: commands for the Device page's "Phone and other
//! computers" section, the `watch` connection behind its one app event, and
//! the tray's "Pair a phone…". The socket client and the `avdsp` runner are
//! in [`crate::phone`].
//!
//! The watch runs while the main window exists: the page starts it, and
//! closing the window to the tray stops it and cancels the invites the page
//! opened.

use super::{MAIN, env_appimage, present_main};
use crate::client::{CallError, PathFn};
use crate::phone::{self, Ceiling, Unavailable, Watch, WatchMsg};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use tauri::{AppHandle, Emitter, Manager, State};

/// The app event the watch feeds: `{"kind": "up" | "down" | "devices" | "older"}`.
const EVENT: &str = "phone-control";
/// The tray asked for the section.
const OPEN_EVENT: &str = "phone-open";

#[derive(Default)]
pub(crate) struct Phone {
    watch: Mutex<Option<Watch>>,
    /// Codes the main window asked for and has not cancelled.
    invites: Mutex<Vec<String>>,
    /// The tray asked for the section; the page takes it once it is up.
    open_requested: AtomicBool,
    /// Where `avdsp` is, worked out once.
    avdsp: OnceLock<Result<PathBuf, Unavailable>>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn internal(e: impl std::fmt::Display) -> CallError {
    CallError {
        code: -32603,
        message: e.to_string(),
    }
}

fn failed(message: String) -> CallError {
    CallError { code: 2, message }
}

/// Whether this install has phone control, for the tray item.
pub(crate) fn available(app: &AppHandle) -> bool {
    avdsp(app).is_ok()
}

fn avdsp(app: &AppHandle) -> Result<PathBuf, Unavailable> {
    let phone = app.state::<Phone>();
    phone
        .avdsp
        .get_or_init(|| {
            let env = app.env();
            let exe = tauri::process::current_binary(&env)
                .ok()
                .or_else(|| std::env::current_exe().ok())
                .ok_or(Unavailable::Missing)?;
            phone::resolve_avdsp(&exe, env_appimage(&env).is_some())
        })
        .clone()
}

fn socket() -> Result<PathBuf, CallError> {
    phone::admin_socket().ok_or_else(|| CallError {
        code: CallError::DISCONNECTED,
        message: "There is no runtime folder (XDG_RUNTIME_DIR is not set).".into(),
    })
}

/// One call on the gateway's socket, off the main thread.
async fn gateway(method: &'static str, params: Option<Value>) -> Result<Value, CallError> {
    tauri::async_runtime::spawn_blocking(move || phone::call(&socket()?, method, params))
        .await
        .map_err(internal)?
}

/// `avdsp <args>` off the main thread; the watch tries again afterwards
/// (the command may have started or restarted the gateway).
async fn cli(app: &AppHandle, args: Vec<String>) -> Result<Value, CallError> {
    let exe = avdsp(app).map_err(|_| failed("Phone control is not available here.".into()))?;
    let r = tauri::async_runtime::spawn_blocking(move || phone::run_cli(&exe, &args))
        .await
        .map_err(internal)?
        .map_err(failed);
    nudge(app);
    r
}

fn nudge(app: &AppHandle) {
    if let Some(w) = lock(&app.state::<Phone>().watch).as_ref() {
        w.nudge();
    }
}

/// `{"available": false, "why": "appimage" | "missing"}`, or
/// `{"available": true, "gateway": <status> | null, "older": bool,
/// "error": <text> | null}`. `older`: the gateway predates the app (its
/// status has no `api`).
#[tauri::command]
pub(crate) async fn phone_status(app: AppHandle) -> Value {
    if let Err(why) = avdsp(&app) {
        return json!({"available": false, "why": why});
    }
    nudge(&app);
    match gateway("status", None).await {
        Ok(st) => {
            let older = st.get("api").and_then(Value::as_u64).is_none();
            json!({"available": true, "gateway": st, "older": older, "error": null})
        }
        Err(e) if e.code == CallError::DISCONNECTED => {
            json!({"available": true, "gateway": null, "older": false, "error": null})
        }
        Err(e) => {
            json!({"available": true, "gateway": null, "older": false, "error": e.message})
        }
    }
}

/// `avdsp web check --json`.
#[tauri::command]
pub(crate) async fn phone_check(app: AppHandle) -> Result<Value, CallError> {
    cli(&app, phone::check_args()).await
}

/// `avdsp web fix <step> [--ceiling <dB>|none] --json`.
#[tauri::command]
pub(crate) async fn phone_fix(
    app: AppHandle,
    step: String,
    ceiling: Option<Value>,
) -> Result<Value, CallError> {
    let ceiling =
        Ceiling::from_value(&ceiling.unwrap_or(Value::Null)).map_err(|message| CallError {
            code: CallError::INVALID_REQUEST,
            message,
        })?;
    let args = phone::fix_args(&step, ceiling).map_err(|message| CallError {
        code: CallError::INVALID_REQUEST,
        message,
    })?;
    cli(&app, args).await
}

/// `avdsp web off --json --firewall open|skip`.
#[tauri::command]
pub(crate) async fn phone_off(app: AppHandle, close_firewall: bool) -> Result<Value, CallError> {
    cli(&app, phone::off_args(close_firewall)).await
}

/// A pairing code with its links and QR images. The page cancels it when it
/// is done; closing the window to the tray cancels what is left.
#[tauri::command]
pub(crate) async fn phone_pair(phone: State<'_, Phone>) -> Result<Value, CallError> {
    let v = gateway("pair", Some(json!({"invert": false}))).await?;
    if let Some(code) = v.get("code").and_then(Value::as_str) {
        lock(&phone.invites).push(code.to_string());
    }
    Ok(v)
}

#[tauri::command]
pub(crate) async fn phone_pair_cancel(
    phone: State<'_, Phone>,
    code: String,
) -> Result<(), CallError> {
    lock(&phone.invites).retain(|c| *c != code);
    gateway("pair_cancel", Some(json!({"code": code})))
        .await
        .map(|_| ())
}

#[tauri::command]
pub(crate) async fn phone_devices() -> Result<Value, CallError> {
    gateway("devices", None).await
}

#[tauri::command]
pub(crate) async fn phone_rename(id: String, name: String) -> Result<(), CallError> {
    gateway("rename", Some(json!({"id": id, "name": name})))
        .await
        .map(|_| ())
}

/// Unpair one device, or every one with `"all"`.
#[tauri::command]
pub(crate) async fn phone_unpair(id: String) -> Result<(), CallError> {
    gateway("revoke", Some(json!({"id": id}))).await.map(|_| ())
}

/// Start or stop the watch behind the `phone-control` event.
#[tauri::command]
pub(crate) fn phone_watch(app: AppHandle, on: bool) {
    if !on {
        stop_watch(&app);
        return;
    }
    if avdsp(&app).is_err() {
        return;
    }
    let phone = app.state::<Phone>();
    let mut w = lock(&phone.watch);
    if w.is_some() {
        return;
    }
    let path: PathFn = Arc::new(|| phone::admin_socket().unwrap_or_default());
    let h = app.clone();
    *w = Some(Watch::spawn(
        path,
        Arc::new(move |msg: WatchMsg| {
            let _ = h.emit_to(MAIN, EVENT, json!({"kind": msg}));
        }),
    ));
}

/// Whether the tray asked for the section since the page last looked.
#[tauri::command]
pub(crate) fn phone_take_open(phone: State<'_, Phone>) -> bool {
    phone.open_requested.swap(false, Ordering::SeqCst)
}

fn stop_watch(app: &AppHandle) {
    let w = lock(&app.state::<Phone>().watch).take();
    if let Some(w) = w {
        // Joins its thread: never on the main thread.
        std::thread::spawn(move || w.stop());
    }
}

/// The main window is gone (closed to the tray): stop the watch and cancel
/// the invites it left open.
pub(crate) fn main_gone(app: &AppHandle) {
    stop_watch(app);
    let codes = std::mem::take(&mut *lock(&app.state::<Phone>().invites));
    if codes.is_empty() {
        return;
    }
    std::thread::spawn(move || {
        let Ok(path) = socket() else { return };
        for code in codes {
            let _ = phone::call(&path, "pair_cancel", Some(json!({"code": code})));
        }
    });
}

/// The tray's "Pair a phone…": show the window on the section.
pub(crate) fn open_section(app: &AppHandle, token: Option<String>) {
    app.state::<Phone>()
        .open_requested
        .store(true, Ordering::SeqCst);
    present_main(app, token);
    let _ = app.emit_to(MAIN, OPEN_EVENT, ());
}
