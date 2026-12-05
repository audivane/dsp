//! Relaunching the app into a package upgrade's new binary, and the
//! AppImage's per-user setup.

use super::MAIN;
use super::shared::AppState;
use super::tray::refresh_tray;
use crate::client::CallError;
use crate::{appimage, autostart, relaunch};
use std::sync::atomic::Ordering;
use std::time::Duration;
use tauri::{AppHandle, Emitter, Manager, State};
use tauri_plugin_window_state::{AppHandleExt, StateFlags};

/// Relaunch the app, e.g. after a package upgrade replaced its binary, so the
/// new process runs the installed code (the window's Restart, or the tray's
/// "Restart to finish the update").
#[tauri::command]
pub(crate) fn restart_app(app: AppHandle) -> Result<(), CallError> {
    let Err(message) = relaunch_now(&app);
    Err(CallError { code: 2, message })
}

/// Where an upgrade of the app stands, for the window's notice: "ready"
/// (it relaunches once the user leaves the window), "failed" (relaunching
/// failed: restart by hand), or nothing.
#[tauri::command]
pub(crate) fn app_update_pending(state: State<'_, AppState>) -> Option<&'static str> {
    if state.update_pending.load(Ordering::Relaxed) {
        Some("failed")
    } else if state.upgrade_waiting.load(Ordering::Relaxed) {
        Some("ready")
    } else {
        None
    }
}

/// Running from the AppImage: what its setup offer needs (null otherwise).
#[tauri::command]
pub(crate) fn appimage_setup() -> Option<appimage::SetupState> {
    appimage::appdir(std::env::var_os("APPIMAGE"), std::env::var_os("APPDIR"))?;
    let home = std::env::var_os("HOME")?;
    Some(appimage::current_state(std::path::Path::new(&home)))
}

/// The AppImage's per-user setup (it starts the engine), then a relaunch
/// into the installed app. Returns only when either failed.
#[tauri::command]
pub(crate) async fn appimage_install(app: AppHandle, login_start: bool) -> Result<(), CallError> {
    let fail = |message: String| CallError { code: 2, message };
    let appdir = appimage::appdir(std::env::var_os("APPIMAGE"), std::env::var_os("APPDIR"))
        .ok_or_else(|| fail("This app is not running from an AppImage.".into()))?;
    let home = std::env::var_os("HOME").ok_or_else(|| fail("HOME is not set.".into()))?;
    tauri::async_runtime::spawn_blocking(move || appimage::install(&appdir, login_start))
        .await
        .map_err(|e| fail(e.to_string()))?
        .map_err(fail)?;
    let exe = appimage::installed_app(std::path::Path::new(&home));
    let (tx, rx) = std::sync::mpsc::channel();
    let a = app.clone();
    app.run_on_main_thread(move || {
        let env: Vec<_> = appimage::APPIMAGE_ENV.iter().map(|k| (*k, None)).collect();
        let Err(e) = relaunch_into(&a, &exe, &env);
        let _ = tx.send(e);
    })
    .map_err(|e| fail(e.to_string()))?;
    let message = tauri::async_runtime::spawn_blocking(move || rx.recv())
        .await
        .map_err(|e| fail(e.to_string()))?
        .unwrap_or_else(|_| "the relaunch did not report back".into());
    Err(fail(format!(
        "Set up, but the app could not restart into the installed copy ({message}). Close it and open Audivane DSP from the app menu."
    )))
}

/// How long the user must have been away from the window (it lost the
/// focus or was closed to the tray) before a waiting relaunch runs: a
/// moment's focus change (to the tray popup, a dialog) is not leaving.
const AWAY_WAIT: Duration = Duration::from_millis(1500);

/// Wait between looks at a replaced binary: a package manager writing it
/// in place changes its size or time meanwhile; relaunch only once it
/// holds still.
const UPGRADE_SETTLE: Duration = Duration::from_secs(3);
/// The fallback look, for an upgrade that did not restart the engine.
pub(crate) const UPGRADE_POLL: Duration = Duration::from_secs(600);

/// Relaunching by itself after an upgrade: release builds from a package (not
/// an AppImage, whose binary sits in its own mount and never changes).
/// `AUDIVANE_SELF_RELAUNCH=1` turns it on in a debug build.
fn self_relaunch_enabled() -> bool {
    std::env::var_os("APPIMAGE").is_none_or(|a| a.is_empty())
        && (!cfg!(debug_assertions) || std::env::var_os("AUDIVANE_SELF_RELAUNCH").is_some())
}

/// Look whether a package upgrade replaced this binary (on the engine coming
/// back, which the post-upgrade scriptlet restarts, and now and then); if so,
/// relaunch into the new one once it holds still. Never blocks the caller.
pub(crate) fn check_for_upgrade(app: &AppHandle) {
    let state = app.state::<AppState>().inner().clone();
    if !self_relaunch_enabled()
        || state.update_pending.load(Ordering::Relaxed)
        || state.upgrade_waiting.load(Ordering::Relaxed)
        || state.upgrade_checking.swap(true, Ordering::SeqCst)
    {
        return;
    }
    let app = app.clone();
    std::thread::spawn(move || {
        let ready = upgraded_binary_ready();
        state.upgrade_checking.store(false, Ordering::SeqCst);
        if ready {
            let a = app.clone();
            let _ = app.run_on_main_thread(move || relaunch_after_upgrade(&a));
        }
    });
}

/// The installed binary is a new, runnable file that kept the same
/// identity for `UPGRADE_SETTLE` (a few tries while it is still changing).
fn upgraded_binary_ready() -> bool {
    let link = std::path::Path::new("/proc/self/exe");
    let Ok(path) = relaunch::installed_path(link) else {
        return false;
    };
    let Some(mut seen) = relaunch::replacement(link, &path) else {
        return false;
    };
    for _ in 0..5 {
        std::thread::sleep(UPGRADE_SETTLE);
        match relaunch::replacement(link, &path) {
            Some(now) if now == seen => return true,
            Some(now) => seen = now,
            None => return false,
        }
    }
    false
}

/// The main window is shown and has the focus, or the tray popup has it:
/// the user is working in the app.
fn user_in_app(app: &AppHandle) -> bool {
    let state = app.state::<AppState>();
    let main = state.main_focused.load(Ordering::Relaxed)
        && app
            .get_webview_window(MAIN)
            .is_some_and(|w| w.is_visible().unwrap_or(false));
    main || state.popup_focused.load(Ordering::Relaxed)
}

/// Relaunch into the replaced binary, unless the user is working in the
/// window: then the window offers "Restart now" and the relaunch waits
/// until they leave it (`relaunch_when_away`). Main thread only.
fn relaunch_after_upgrade(app: &AppHandle) {
    let state = app.state::<AppState>();
    if user_in_app(app) {
        if !state.upgrade_waiting.swap(true, Ordering::SeqCst) {
            log::info!(
                "the app's binary was replaced (a package upgrade); relaunching once the window loses the focus"
            );
            let _ = app.emit_to(MAIN, "update-ready", ());
        }
        return;
    }
    state.upgrade_waiting.store(false, Ordering::SeqCst);
    log::info!("the app's binary was replaced (a package upgrade); relaunching into it");
    let Err(e) = relaunch_now(app);
    log::warn!("{e}; the app keeps running the old code until it is restarted");
    let state = app.state::<AppState>();
    state.update_pending.store(true, Ordering::Relaxed);
    state
        .tray
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .update_pending = true;
    refresh_tray(app);
    let _ = app.emit_to(MAIN, "update-pending", ());
}

/// The user may have left the window (it lost the focus, or was closed to
/// the tray): a waiting relaunch runs if they are still away after
/// `AWAY_WAIT`. Never blocks the caller.
pub(crate) fn relaunch_when_away(app: &AppHandle) {
    if !app
        .state::<AppState>()
        .upgrade_waiting
        .load(Ordering::Relaxed)
    {
        return;
    }
    let app = app.clone();
    std::thread::spawn(move || {
        std::thread::sleep(AWAY_WAIT);
        let a = app.clone();
        let _ = app.run_on_main_thread(move || {
            let st = a.state::<AppState>();
            if st.upgrade_waiting.load(Ordering::Relaxed) && !user_in_app(&a) {
                relaunch_after_upgrade(&a);
            }
        });
    });
}

/// Replace this process with the installed binary (`exec`: same PID, so the
/// same session or autostart unit). The old image's tray item and
/// single-instance name go with its D-Bus connections, which `exec` closes
/// before the new image starts; the new one waits for the name to be free
/// (`relaunch::wait_name_free`). Same arguments, with `--hidden` only when no
/// main window is open; the main view's place goes along. Returns only when
/// `exec` failed, and then nothing has been torn down. Main thread only.
pub(crate) fn relaunch_now(app: &AppHandle) -> Result<std::convert::Infallible, String> {
    let installed = relaunch::installed_path(std::path::Path::new("/proc/self/exe"))
        .map_err(|e| format!("cannot find the app binary to relaunch: {e}"))?;
    // From an AppImage: run the AppImage file again, not the binary in its
    // mount.
    let exe = autostart::launcher(std::env::var_os("APPIMAGE"), installed);
    relaunch_into(app, &exe, &[])
}

/// `relaunch_now` into `exe`, with `env` changed besides (a `None` value
/// removes the variable).
fn relaunch_into(
    app: &AppHandle,
    exe: &std::path::Path,
    extra_env: &[(&str, Option<std::ffi::OsString>)],
) -> Result<std::convert::Infallible, String> {
    let shown = app
        .get_webview_window(MAIN)
        .is_some_and(|w| w.is_visible().unwrap_or(false));
    let _ = app.save_window_state(StateFlags::SIZE | StateFlags::POSITION | StateFlags::MAXIMIZED);
    let state = app.state::<AppState>();
    let view = state
        .main_view
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let old: Vec<std::ffi::OsString> = std::env::args_os().collect();
    let args = relaunch::relaunch_args(&old, !shown);
    let reap = relaunch::format_pids(&relaunch::child_pids(std::process::id()));
    let mut env = vec![
        (relaunch::ENV_RELAUNCHED, Some("1".into())),
        (relaunch::ENV_REAP, Some(reap.into())),
        (relaunch::ENV_MAIN_VIEW, view.map(|v| v.to_string().into())),
    ];
    env.extend(extra_env.iter().cloned());
    log::info!("relaunching {} {args:?}", exe.display());
    let err = relaunch::exec(exe, &args, &env);
    Err(format!("cannot relaunch {}: {err}", exe.display()))
}
