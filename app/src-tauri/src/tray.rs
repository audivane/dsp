//! The tray icon: our own StatusNotifierItem (the freedesktop/KDE tray
//! protocol over D-Bus, through `ksni`). Unlike an appindicator icon it gets
//! left clicks (`Activate`) with their position, the wheel (`Scroll`) and,
//! on Wayland, the click's activation token, so the popup can take focus.
//!
//! Left click opens the volume popup, or the menu when the user picked that
//! in Device: whether the host opens the menu itself on a left click is a
//! constant of the item (`MENU_ON_ACTIVATE`), so changing the setting replaces
//! the item (`TrayHandle`). Right click always opens the menu.
//!
//! The item is Linux only (`tray/sni.rs`). Windows uses Tauri's tray icon
//! (`tray/win.rs`) with the same model and menu; there the left-click
//! action is switched in place instead of replacing the icon.

use serde_json::Value;

#[cfg(target_os = "linux")]
mod sni;
#[cfg(target_os = "linux")]
pub(crate) use sni::TrayHandle;
#[cfg(windows)]
mod win;
#[cfg(windows)]
pub(crate) use win::TrayHandle;

/// What the tray menu shows.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct TrayModel {
    pub up: bool,
    pub line: String,
    pub dsp_enabled: bool,
    pub ab: Option<String>,
    pub presets: Vec<String>,
    pub active_preset: Option<String>,
    pub routing_apps: bool,
    pub rules: Value,
    /// Relaunching after an upgrade failed: offer a restart.
    pub update_pending: bool,
    /// Phone control is available (a package install with the gateway):
    /// offer "Pair a phone…".
    pub pair_phone: bool,
}

/// No tray item on other systems: `spawn` always fails, so no handle
/// exists.
#[cfg(not(any(target_os = "linux", windows)))]
pub(crate) enum TrayHandle {}

#[cfg(not(any(target_os = "linux", windows)))]
impl TrayHandle {
    pub fn spawn(
        _app: &tauri::AppHandle,
        _menu_on_left: bool,
        _model: TrayModel,
        _wait_for_host: bool,
    ) -> Result<TrayHandle, String> {
        Err("there is no tray icon on this platform yet".into())
    }

    pub fn menu_on_left(&self) -> bool {
        match *self {}
    }

    pub fn set_model(&self, _model: TrayModel) {
        match *self {}
    }

    pub fn shutdown(self) {
        match self {}
    }

    pub fn shutdown_within(self, _limit: std::time::Duration) {
        match self {}
    }
}
