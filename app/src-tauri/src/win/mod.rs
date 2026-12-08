//! Windows counterparts of the Linux desktop integration, with the same
//! functions the shell calls: the engine's scheduled task (`systemd`), the
//! Run-key start at login (`autostart`), the notification area as the tray
//! host (`sni_watch`) and no AppImage (`appimage`).

pub mod appimage;
pub mod autostart;
pub mod sni_watch;
pub mod systemd;
