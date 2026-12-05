//! The volume keys and the tray wheel: the desktop's GlobalShortcuts portal
//! or X11 grabs, the steps they make and the state the settings view shows.

use super::osd::osd_show_payload;
use super::shared::{AppState, Shared};
use crate::shortcuts::{self, KeyAction, KeyEvent, KeysState, PortalKeys};
use crate::volume_step;
use crate::wheel;
use serde_json::Value;
use std::sync::Mutex;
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
    /// X11 grabs are registered (Tauri's global-shortcut plugin).
    x11: bool,
    x11_plugin: bool,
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
fn x11_session() -> bool {
    let var = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    match var("XDG_SESSION_TYPE").as_deref() {
        Some("x11") => true,
        Some("wayland") => false,
        _ => var("WAYLAND_DISPLAY").is_none() && var("DISPLAY").is_some(),
    }
}

fn start_x11_keys(app: &AppHandle, why_no_portal: String) {
    use tauri_plugin_global_shortcut::{Code, GlobalShortcutExt, Shortcut, ShortcutState};
    let state = app.state::<AppState>().inner().clone();
    let mut keys = state.keys.lock().unwrap_or_else(|e| e.into_inner());
    if !keys.x11_plugin {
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
            set_keys_state(
                app,
                KeysState::Unavailable {
                    reason: format!("{why_no_portal}, and grabbing the keys failed ({e})."),
                },
            );
            return;
        }
        keys.x11_plugin = true;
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
                trigger: action.preferred_trigger().to_string(),
            }),
            Err(e) => failed.push(format!("{}: {e}", action.preferred_trigger())),
        }
    }
    keys.x11 = !bound.is_empty();
    drop(keys);
    if failed.is_empty() {
        set_keys_state(
            app,
            KeysState::Active {
                via: shortcuts::Backend::X11,
                bound,
            },
        );
    } else {
        let _ = gs.unregister_all();
        state.keys.lock().unwrap_or_else(|e| e.into_inner()).x11 = false;
        set_keys_state(
            app,
            KeysState::Unavailable {
                reason: format!(
                    "Another program already uses the volume keys ({}). Unbind them in the desktop's settings, then turn this on again.",
                    failed.join("; ")
                ),
            },
        );
    }
}

pub(crate) fn start_keys(app: &AppHandle) {
    let state = app.state::<AppState>().inner().clone();
    stop_keys(app);
    let a = app.clone();
    let tx = shortcuts::spawn_repeater(move |action| volume_step(&a, action, "keys"));
    *state.key_events.lock().unwrap_or_else(|e| e.into_inner()) = Some(tx.clone());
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
                let _ = a2.run_on_main_thread(move || start_x11_keys(&a3, why));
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

fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
        None => String::new(),
    }
}

pub(crate) fn stop_keys(app: &AppHandle) {
    let state = app.state::<AppState>().inner().clone();
    let (portal, x11) = {
        let mut k = state.keys.lock().unwrap_or_else(|e| e.into_inner());
        let x11 = std::mem::replace(&mut k.x11, false);
        (k.portal.take(), x11)
    };
    // Joining the portal thread may wait for D-Bus: not on the main thread.
    if let Some(mut p) = portal {
        std::thread::spawn(move || p.stop());
    }
    if x11 {
        use tauri_plugin_global_shortcut::GlobalShortcutExt;
        let _ = app.global_shortcut().unregister_all();
    }
    // Ends the repeater thread.
    *state.key_events.lock().unwrap_or_else(|e| e.into_inner()) = None;
    set_keys_state(app, KeysState::Off);
}
