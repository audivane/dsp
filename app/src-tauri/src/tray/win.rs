//! The tray icon on Windows: Tauri's (`tray-icon`, a notification-area
//! icon). It reports left, right, middle and double clicks with the icon's
//! rectangle, so the popup opens next to it. No wheel events reach a
//! notification-area icon, so the tray wheel is Linux only.
//!
//! Left click opens the volume popup, or the menu when the user picked that
//! (switched in place, `set_menu_on_left`); right click opens the menu;
//! middle click and double click show the main window.

use super::TrayModel;
use crate::app;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tauri::menu::{CheckMenuItem, IsMenuItem, Menu, MenuItem, PredefinedMenuItem, Submenu};
use tauri::tray::{MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Wry};

const ID: &str = "audivane-dsp";

pub(crate) struct TrayHandle {
    icon: TrayIcon,
    /// Shared with the click handler: with the menu on left click the
    /// icon opens the menu itself and the click does nothing else.
    menu_on_left: Arc<AtomicBool>,
}

/// `&` starts a mnemonic in Windows menu labels; a literal one is doubled.
fn label(s: &str) -> String {
    s.replace('&', "&&")
}

/// Where the popup is anchored, in physical pixels: the middle of the
/// icon's edge that faces the screen's centre (its top for a bottom
/// taskbar), so the popup clears the icon and the overflow flyout.
fn anchor(app: &AppHandle, rect: &tauri::Rect) -> (i32, i32) {
    let p = rect.position.to_physical::<f64>(1.0);
    let s = rect.size.to_physical::<f64>(1.0);
    let (cx, cy) = (p.x + s.width / 2.0, p.y + s.height / 2.0);
    let lower = app
        .monitor_from_point(cx, cy)
        .ok()
        .flatten()
        .map(|m| {
            let (y, h) = (m.position().y as f64, m.size().height as f64);
            cy > y + h / 2.0
        })
        .unwrap_or(true);
    let y = if lower { p.y } else { p.y + s.height };
    (cx as i32, y as i32)
}

fn tooltip(m: &TrayModel) -> String {
    let line = if m.update_pending {
        "Updated: restart to finish".to_string()
    } else if m.up {
        m.line.clone()
    } else {
        "Engine not running".to_string()
    };
    // The notification area cuts tooltips at 127 characters.
    let text = if line.is_empty() {
        "Audivane DSP".to_string()
    } else {
        format!("Audivane DSP\n{line}")
    };
    text.chars().take(127).collect()
}

fn menu(app: &AppHandle, m: &TrayModel) -> tauri::Result<Menu<Wry>> {
    let item = |id: &str, text: &str, enabled: bool| {
        MenuItem::with_id(app, id, text, enabled, None::<&str>)
    };
    let check = |id: &str, text: &str, enabled: bool, checked: bool| {
        CheckMenuItem::with_id(app, id, text, enabled, checked, None::<&str>)
    };
    let sep = || PredefinedMenuItem::separator(app);
    let line = if m.up {
        if m.line.is_empty() {
            "Engine running".to_string()
        } else {
            m.line.clone()
        }
    } else {
        "Engine not running".to_string()
    };
    let ab_on = m.up && m.ab.is_some();
    let side = m.ab.as_deref().unwrap_or("a");

    let mut items: Vec<Box<dyn IsMenuItem<Wry>>> = Vec::new();
    if m.update_pending {
        items.push(Box::new(item(
            "restart",
            "Restart to finish the update",
            true,
        )?));
        items.push(Box::new(sep()?));
    }
    items.push(Box::new(item("show", "Show Audivane DSP", true)?));
    items.push(Box::new(item("popup", "Volume…", m.up)?));
    if m.pair_phone {
        items.push(Box::new(item("pair", "Pair a phone…", true)?));
    }
    items.push(Box::new(sep()?));
    items.push(Box::new(item("line", &label(&line), false)?));
    items.push(Box::new(check(
        "bypass",
        "Bypass (bit-perfect)",
        m.up,
        m.up && !m.dsp_enabled,
    )?));
    if side == "blind" {
        items.push(Box::new(item("blind", "A/B: blind", false)?));
    } else {
        items.push(Box::new(check(
            "ab-a",
            "Listen to A",
            ab_on,
            ab_on && side == "a",
        )?));
        items.push(Box::new(check(
            "ab-b",
            "Listen to B",
            ab_on,
            ab_on && side == "b",
        )?));
    }
    let presets: Vec<CheckMenuItem<Wry>> = m
        .presets
        .iter()
        .map(|name| {
            check(
                &format!("preset:{name}"),
                &label(name),
                m.up,
                m.active_preset.as_deref() == Some(name.as_str()),
            )
        })
        .collect::<tauri::Result<_>>()?;
    let preset_refs: Vec<&dyn IsMenuItem<Wry>> =
        presets.iter().map(|p| p as &dyn IsMenuItem<Wry>).collect();
    items.push(Box::new(Submenu::with_id_and_items(
        app,
        "presets",
        "Preset",
        m.up && !m.presets.is_empty(),
        &preset_refs,
    )?));
    let system = check(
        "routing-system",
        "System-wide",
        m.up,
        m.up && !m.routing_apps,
    )?;
    let apps = check(
        "routing-apps",
        "Selected apps",
        m.up,
        m.up && m.routing_apps,
    )?;
    items.push(Box::new(Submenu::with_id_and_items(
        app,
        "routing",
        "Routing",
        m.up,
        &[&system, &apps],
    )?));
    items.push(Box::new(sep()?));
    items.push(Box::new(item(
        "quit",
        "Quit Audivane DSP window (engine keeps running)",
        true,
    )?));
    let refs: Vec<&dyn IsMenuItem<Wry>> = items.iter().map(|b| b.as_ref()).collect();
    Menu::with_items(app, &refs)
}

impl TrayHandle {
    /// Add the icon. Off the main thread (Tauri builds it there and waits).
    pub fn spawn(
        app: &AppHandle,
        menu_on_left: bool,
        model: TrayModel,
        _wait_for_host: bool,
    ) -> Result<TrayHandle, String> {
        let menu = menu(app, &model).map_err(|e| e.to_string())?;
        let flag = Arc::new(AtomicBool::new(menu_on_left));
        let left_menu = Arc::clone(&flag);
        let icon = tauri::image::Image::from_bytes(include_bytes!("../../icons/32x32.png"))
            .map_err(|e| e.to_string())?;
        let icon = TrayIconBuilder::with_id(ID)
            .icon(icon)
            .tooltip(tooltip(&model))
            .menu(&menu)
            .show_menu_on_left_click(menu_on_left)
            .on_menu_event(|app, event| {
                app::tray_action(app, event.id().as_ref().to_string(), None);
            })
            .on_tray_icon_event(move |tray, event| {
                let app = tray.app_handle();
                match event {
                    TrayIconEvent::Click {
                        rect,
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } if !left_menu.load(Ordering::Relaxed) => {
                        app::on_tray_click(app, anchor(app, &rect), None)
                    }
                    TrayIconEvent::Click {
                        button: MouseButton::Middle,
                        button_state: MouseButtonState::Up,
                        ..
                    }
                    | TrayIconEvent::DoubleClick {
                        button: MouseButton::Left,
                        ..
                    } => app::present_main(app, None),
                    _ => {}
                }
            })
            .build(app)
            .map_err(|e| e.to_string())?;
        Ok(TrayHandle {
            icon,
            menu_on_left: flag,
        })
    }

    pub fn menu_on_left(&self) -> bool {
        self.menu_on_left.load(Ordering::Relaxed)
    }

    /// Switch what a left click does, keeping the icon.
    pub fn set_menu_on_left(&self, on: bool) {
        match self.icon.set_show_menu_on_left_click(on) {
            Ok(()) => self.menu_on_left.store(on, Ordering::Relaxed),
            Err(e) => log::warn!("tray icon: {e}"),
        }
    }

    /// Show a new model (menu, tooltip). Off the main thread.
    pub fn set_model(&self, model: TrayModel) {
        let app = self.icon.app_handle();
        match menu(app, &model) {
            Ok(m) => {
                if let Err(e) = self.icon.set_menu(Some(m)) {
                    log::warn!("tray menu: {e}");
                }
            }
            Err(e) => log::warn!("tray menu: {e}"),
        }
        let _ = self.icon.set_tooltip(Some(tooltip(&model)));
    }

    /// Remove the icon.
    pub fn shutdown(self) {
        let app = self.icon.app_handle().clone();
        drop(self.icon);
        let _ = app.remove_tray_by_id(ID);
    }

    pub fn shutdown_within(self, _limit: std::time::Duration) {
        self.shutdown();
    }
}
