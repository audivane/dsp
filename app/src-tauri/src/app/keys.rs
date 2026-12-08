//! The volume keys and the tray wheel: the desktop's GlobalShortcuts portal
//! or X11 grabs (Windows: global hotkeys), the steps they make and the
//! state the settings view shows.

use super::osd::osd_show_payload;
use super::shared::{AppState, Shared};
use crate::shortcuts::{self, KeyAction, KeyEvent, KeysState, PortalKeys};
use crate::volume_step;
#[cfg(target_os = "linux")]
use crate::wheel;
use serde_json::Value;
#[cfg(target_os = "linux")]
use std::sync::Mutex;
#[cfg(target_os = "linux")]
use std::time::Instant;
use tauri::{AppHandle, Emitter, Manager};

/// A volume step from a key or the tray wheel. Every step, with or without
/// a window open, goes to one thread here that makes them one after the
/// other (`volume_step`: the store's step rules and the same guarded
/// write), then asks for the OSD. One serial writer means no handover:
/// a window that opens or closes meanwhile only shows the result through
/// the status events, and no step can start from a level another writer
/// is about to replace.
pub(crate) fn volume_step(app: &AppHandle, action: KeyAction, source: &str) {
    let state = app.state::<AppState>().inner().clone();
    let step = state
        .settings
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .volume_step_db;
    let mut tx = state.native_steps.lock().unwrap_or_else(|e| e.into_inner());
    let mut item = (action, step, source.to_string());
    if let Some(t) = tx.as_ref() {
        match t.send(item) {
            Ok(()) => return,
            // The thread ended (it cannot, short of a panic): start another.
            Err(e) => item = e.0,
        }
    }
    let (t, rx) = std::sync::mpsc::channel::<(KeyAction, f64, String)>();
    let _ = t.send(item);
    *tx = Some(t);
    let app = app.clone();
    std::thread::Builder::new()
        .name("volume-keys".into())
        .spawn(move || {
            let state = app.state::<AppState>().inner().clone();
            let call = |m: &str, p: Option<Value>| state.client.call(m, p);
            for (action, step_db, source) in rx {
                let shown = {
                    let mut levels = state.levels.lock().unwrap_or_else(|e| e.into_inner());
                    volume_step::step(&mut levels, &call, action, step_db)
                };
                if let Some(payload) = shown {
                    osd_show_payload(&app, payload, &source);
                }
            }
        })
        .expect("spawn the volume-key thread");
}

/// The tray icon's wheel: deltas add up, one step per full notch (120),
/// wheel-up louder on every host (the sign is the host's, see `wheel.rs`),
/// unless the user reversed it.
#[cfg(target_os = "linux")]
pub(crate) fn on_tray_scroll(app: &AppHandle, delta: i32) {
    let state = app.state::<AppState>();
    if !state.tray.lock().unwrap_or_else(|e| e.into_inner()).up {
        return;
    }
    let sign = wheel::host_sign(
        state
            .tray_host
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .watcher_process
            .as_deref(),
        std::env::var("XDG_CURRENT_DESKTOP").ok().as_deref(),
    );
    let reverse = state
        .settings
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .reverse_wheel;
    let steps = state.wheel.lock().unwrap_or_else(|e| e.into_inner()).push(
        delta,
        sign,
        reverse,
        Instant::now(),
    );
    let action = if steps > 0 {
        KeyAction::Up
    } else {
        KeyAction::Down
    };
    for _ in 0..steps.unsigned_abs() {
        volume_step(app, action, "scroll");
    }
}

#[derive(Default)]
pub(crate) struct Keys {
    pub(crate) portal: Option<PortalKeys>,
    /// The keys are grabbed through Tauri's global-shortcut plugin (X11
    /// grabs, Windows hotkeys).
    grabbed: bool,
    #[cfg(windows)]
    system_endpoint: bool,
    plugin: bool,
    state: Option<KeysState>,
}

fn set_keys_state(app: &AppHandle, s: KeysState) {
    let state = app.state::<AppState>();
    state.keys.lock().unwrap_or_else(|e| e.into_inner()).state = Some(s.clone());
    let _ = app.emit("keys-state", s);
}

pub(crate) fn keys_state(state: &Shared) -> KeysState {
    state
        .keys
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .state
        .clone()
        .unwrap_or(KeysState::Off)
}

/// X11 without a portal: grab the keys directly. A desktop that already
/// grabbed them (its own volume keys) makes this fail.
#[cfg(target_os = "linux")]
fn x11_session() -> bool {
    let var = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    match var("XDG_SESSION_TYPE").as_deref() {
        Some("x11") => true,
        Some("wayland") => false,
        _ => var("WAYLAND_DISPLAY").is_none() && var("DISPLAY").is_some(),
    }
}

fn key_name(via: shortcuts::Backend, action: KeyAction) -> &'static str {
    if via == shortcuts::Backend::Windows {
        action.windows_key()
    } else {
        action.preferred_trigger()
    }
}

/// Grab the keys with Tauri's global-shortcut plugin: X11 grabs on Linux
/// (`why_no_portal` says why the portal is not used), `RegisterHotKey` on
/// Windows. Main thread.
fn start_plugin_keys(app: &AppHandle, via: shortcuts::Backend, why_no_portal: String) {
    use tauri_plugin_global_shortcut::{Code, GlobalShortcutExt, Shortcut, ShortcutState};
    let state = app.state::<AppState>().inner().clone();
    let mut keys = state.keys.lock().unwrap_or_else(|e| e.into_inner());
    if !keys.plugin {
        let st = state.clone();
        let plugin = tauri_plugin_global_shortcut::Builder::new()
            .with_handler(move |_app, shortcut, event| {
                let action = match shortcut.key {
                    Code::AudioVolumeUp => KeyAction::Up,
                    Code::AudioVolumeDown => KeyAction::Down,
                    Code::AudioVolumeMute => KeyAction::Mute,
                    _ => return,
                };
                let e = match event.state {
                    ShortcutState::Pressed => KeyEvent::Pressed(action),
                    ShortcutState::Released => KeyEvent::Released(action),
                };
                if let Some(tx) = st
                    .key_events
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .as_ref()
                {
                    let _ = tx.send(e);
                }
            })
            .build();
        if let Err(e) = app.plugin(plugin) {
            drop(keys);
            let reason = if via == shortcuts::Backend::Windows {
                format!("Cannot register the volume keys ({e}).")
            } else {
                format!("{why_no_portal}, and grabbing the keys failed ({e}).")
            };
            set_keys_state(app, KeysState::Unavailable { reason });
            return;
        }
        keys.plugin = true;
    }
    let gs = app.global_shortcut();
    let mut bound = Vec::new();
    let mut failed = Vec::new();
    for (action, code) in [
        (KeyAction::Up, Code::AudioVolumeUp),
        (KeyAction::Down, Code::AudioVolumeDown),
        (KeyAction::Mute, Code::AudioVolumeMute),
    ] {
        match gs.register(Shortcut::new(None, code)) {
            Ok(()) => bound.push(shortcuts::Bound {
                action,
                trigger: key_name(via, action).to_string(),
            }),
            Err(e) => failed.push(format!("{}: {e}", key_name(via, action))),
        }
    }
    keys.grabbed = !bound.is_empty();
    drop(keys);
    if failed.is_empty() {
        set_keys_state(app, KeysState::Active { via, bound });
    } else {
        let _ = gs.unregister_all();
        state.keys.lock().unwrap_or_else(|e| e.into_inner()).grabbed = false;
        let fix = if via == shortcuts::Backend::Windows {
            "Close it or turn its volume keys off"
        } else {
            "Unbind them in the desktop's settings"
        };
        set_keys_state(
            app,
            KeysState::Unavailable {
                reason: format!(
                    "Another program already uses the volume keys ({}). {fix}, then turn this on again.",
                    failed.join("; ")
                ),
            },
        );
    }
}

pub(crate) fn start_keys(app: &AppHandle) {
    let state = app.state::<AppState>().inner().clone();
    stop_keys(app);
    #[cfg(windows)]
    if state
        .keys
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .system_endpoint
    {
        set_keys_state(app, KeysState::SystemEndpoint);
        return;
    }
    let a = app.clone();
    let tx = shortcuts::spawn_repeater(move |action| volume_step(&a, action, "keys"));
    *state.key_events.lock().unwrap_or_else(|e| e.into_inner()) = Some(tx.clone());
    // Windows: global hotkeys, nothing to ask first.
    #[cfg(windows)]
    {
        drop(tx);
        let a = app.clone();
        let _ = app.run_on_main_thread(move || {
            start_plugin_keys(&a, shortcuts::Backend::Windows, String::new())
        });
    }
    #[cfg(target_os = "linux")]
    start_portal_keys(app, tx);
}

/// Linux: the desktop's GlobalShortcuts portal, else X11 grabs.
#[cfg(target_os = "linux")]
fn start_portal_keys(app: &AppHandle, tx: std::sync::mpsc::Sender<KeyEvent>) {
    let state = app.state::<AppState>().inner().clone();
    let (a1, a2) = (app.clone(), app.clone());
    let tx = Mutex::new(tx);
    let portal = shortcuts::start_portal(
        move |s| set_keys_state(&a1, s),
        move |e| {
            let _ = tx.lock().unwrap_or_else(|e| e.into_inner()).send(e);
        },
        move |why| {
            if x11_session() {
                let a3 = a2.clone();
                let _ = a2.run_on_main_thread(move || {
                    start_plugin_keys(&a3, shortcuts::Backend::X11, why)
                });
            } else {
                set_keys_state(
                    &a2,
                    KeysState::Unavailable {
                        reason: format!(
                            "{}: on Wayland the volume keys need the desktop's global shortcuts portal (KDE Plasma has it).",
                            capitalize(&why)
                        ),
                    },
                );
            }
        },
    );
    state.keys.lock().unwrap_or_else(|e| e.into_inner()).portal = Some(portal);
}

#[cfg(target_os = "linux")]
fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
        None => String::new(),
    }
}

#[cfg(windows)]
pub(crate) fn endpoint_keys(app: &AppHandle, system: bool) {
    let app = app.clone();
    let handle = app.clone();
    let _ = handle.run_on_main_thread(move || {
        let state = app.state::<AppState>();
        let changed = {
            let mut keys = state.keys.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::replace(&mut keys.system_endpoint, system) != system
        };
        if changed
            && state
                .settings
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .volume_keys
        {
            start_keys(&app);
        }
    });
}

pub(crate) fn stop_keys(app: &AppHandle) {
    let state = app.state::<AppState>().inner().clone();
    let (portal, grabbed) = {
        let mut k = state.keys.lock().unwrap_or_else(|e| e.into_inner());
        let grabbed = std::mem::replace(&mut k.grabbed, false);
        (k.portal.take(), grabbed)
    };
    // Joining the portal thread may wait for D-Bus: not on the main thread.
    if let Some(mut p) = portal {
        std::thread::spawn(move || p.stop());
    }
    if grabbed {
        use tauri_plugin_global_shortcut::GlobalShortcutExt;
        let _ = app.global_shortcut().unregister_all();
    }
    // Ends the repeater thread.
    *state.key_events.lock().unwrap_or_else(|e| e.into_inner()) = None;
    set_keys_state(app, KeysState::Off);
}
