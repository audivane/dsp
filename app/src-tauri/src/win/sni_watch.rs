//! Whether a tray can show the app's icon. Windows always has the
//! notification area (the icon comes back by itself when Explorer
//! restarts), so this reports a tray once.

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TrayHost {
    pub available: bool,
    pub watcher_process: Option<String>,
}

/// Report the tray once, on its own thread like the Linux watch.
pub fn watch(on_change: impl Fn(TrayHost) + Send + 'static) {
    std::thread::Builder::new()
        .name("tray-host".into())
        .spawn(move || {
            on_change(TrayHost {
                available: true,
                watcher_process: Some("explorer.exe".into()),
            })
        })
        .expect("spawn the tray-host thread");
}
