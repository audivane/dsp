//! Audivane DSP desktop app, Rust side.
//!
//! The modules below the line are plain Rust (no GTK) and are built and
//! tested with the rest of the workspace. The Tauri shell (`app`) needs the
//! `gui` feature (and WebKitGTK on Linux, WebView2 on Windows). The Linux
//! desktop integration (D-Bus, XDG, systemd, AppImage) has Windows stand-ins
//! in `win/` with the same functions.

pub mod client;
pub mod eq;
pub mod irinfo;
pub mod overlays;
pub mod paths;
pub mod placement;
pub mod plasma_osd;
pub mod relaunch;
pub mod shortcuts;
pub mod tray_text;
pub mod ui_settings;
pub mod volume_step;
pub mod wheel;
pub mod window_life;

// Linux desktop integration (D-Bus, XDG, systemd, packages).
#[cfg(target_os = "linux")]
pub mod appimage;
#[cfg(target_os = "linux")]
pub mod autostart;
#[cfg(target_os = "linux")]
pub mod dbus_util;
#[cfg(target_os = "linux")]
pub mod sni_watch;
#[cfg(target_os = "linux")]
pub mod systemd;

#[cfg(windows)]
mod win;
#[cfg(windows)]
pub use win::{appimage, autostart, sni_watch, systemd};

#[cfg(feature = "gui")]
pub mod app;
#[cfg(feature = "gui")]
mod tray;
