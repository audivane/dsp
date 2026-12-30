//! The gateway's shared state.

use crate::devices::{Device, DeviceStore, now_s};
use crate::files::{Files, Limits};
use crate::hub::{Hub, SockHandle};
use crate::net::{self, Iface, NetCache};
use crate::pairing::Pairing;
use crate::qr;
use crate::settings::Settings;
use crate::ui::Ui;
use audivane_dsp_ui::client::{DaemonClient, PathFn};
use axum::extract::ws::Utf8Bytes;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

/// At most this many sockets at once.
pub const MAX_SOCKETS: usize = 16;

/// Stale `set-*` staging folders left at start while the engine still
/// reported an import running; removed once that import ends or the engine
/// instance changes.
struct StartupSweep {
    instance: Option<String>,
    import: Option<u64>,
    dirs: Vec<PathBuf>,
}

pub struct Gateway {
    pub port: u16,
    pub hostname: String,
    pub names: Vec<String>,
    pub files: Files,
    pub ui: Ui,
    pub devices: Mutex<DeviceStore>,
    pub pairing: Mutex<Pairing>,
    pub hub: Arc<Hub>,
    pub net: NetCache,
    pub engine_path: PathFn,
    /// The gateway's own engine connection (model import calls and the
    /// status check beside them, never the browser's path rule).
    pub engine: DaemonClient,
    /// Devices with an upload or upload set running.
    pub uploads: Mutex<HashSet<String>>,
    /// Live upload sets, by id.
    pub sets: crate::sets::Sets,
    open_sockets: AtomicUsize,
    next_socket: AtomicU64,
    /// The start cleanup's deferred staging folders, if the engine was
    /// importing when the gateway started.
    startup_sweep: Mutex<Option<StartupSweep>>,
    /// Kept for cleanup work that must not run on an event path.
    runtime: Option<tokio::runtime::Handle>,
}

pub struct Parts {
    pub port: u16,
    pub settings: Settings,
    pub hostname: String,
    pub files_root: PathBuf,
    pub devices_file: PathBuf,
    pub ui: Ui,
    pub net: NetCache,
    pub engine_path: PathFn,
    pub limits: Limits,
}

/// One socket's place under [`MAX_SOCKETS`]; freed when dropped.
pub struct SocketSlot(Arc<Gateway>);

impl Drop for SocketSlot {
    fn drop(&mut self) {
        self.0.open_sockets.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Gateway {
    pub fn new(p: Parts) -> Arc<Self> {
        let names = net::host_names(&p.hostname, &p.settings.extra_hosts);
        let hub = Hub::new();
        let engine = DaemonClient::new(p.engine_path.clone());
        let runtime = tokio::runtime::Handle::try_current().ok();
        Arc::new_cyclic(|weak: &std::sync::Weak<Self>| {
            let weak = weak.clone();
            hub.set_status_hook(Arc::new(move |data| {
                if let Some(gw) = weak.upgrade() {
                    gw.on_status_event(data);
                }
            }));
            Self {
                port: p.port,
                hostname: p.hostname,
                names,
                files: Files::new(p.files_root).with_limits(p.limits),
                ui: p.ui,
                devices: Mutex::new(DeviceStore::load(&p.devices_file)),
                pairing: Mutex::default(),
                hub,
                net: p.net,
                engine_path: p.engine_path,
                engine,
                uploads: Mutex::default(),
                sets: crate::sets::Sets::default(),
                open_sockets: AtomicUsize::new(0),
                next_socket: AtomicU64::new(1),
                startup_sweep: Mutex::default(),
                runtime,
            }
        })
    }

    /// Run cleanup work off the calling thread (the hub event path, HTTP
    /// handlers) on Tokio's blocking pool.
    pub fn spawn_blocking<F>(self: &Arc<Self>, f: F)
    where
        F: FnOnce() + Send + 'static,
    {
        if let Some(handle) = &self.runtime {
            drop(handle.spawn_blocking(f));
        } else {
            drop(
                std::thread::Builder::new()
                    .name("avweb-clean".into())
                    .spawn(f),
            );
        }
    }

    /// Start cleanup: remove partial uploads; while the engine's status shows
    /// an import running, keep the `set-*` staging folders it may be reading
    /// and remove those stale ones once the import ends or the engine
    /// instance changes.
    pub fn clean_partial_at_start(self: &Arc<Self>, status: Option<&Value>) {
        let running = status
            .and_then(|v| v.pointer("/stems/import/state"))
            .and_then(Value::as_str)
            == Some("running");
        if !running {
            self.files.clean_parts(None);
            return;
        }
        let dirs = self.files.set_dirs();
        self.files.clean_parts_keep_sets(None);
        if dirs.is_empty() {
            return;
        }
        let instance = status
            .and_then(|v| v.pointer("/volume/instance"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        let import = status
            .and_then(|v| v.pointer("/stems/import/n"))
            .and_then(Value::as_u64);
        *self.startup_sweep.lock().unwrap_or_else(|e| e.into_inner()) = Some(StartupSweep {
            instance,
            import,
            dirs,
        });
    }

    /// A hub `status` event: finish cleaning up model upload sets whose
    /// import has ended or whose engine changed, and clean the staging
    /// folders deferred at start once its import is done or the instance
    /// changed.
    pub fn on_status_event(self: &Arc<Self>, data: &Value) {
        let sweep = {
            let mut pending = self.startup_sweep.lock().unwrap_or_else(|e| e.into_inner());
            let done = pending.as_ref().is_some_and(|s| {
                let cur_instance = data.pointer("/volume/instance").and_then(Value::as_str);
                let instance_changed = match (s.instance.as_deref(), cur_instance) {
                    (Some(a), Some(b)) => a != b,
                    (None, Some(_)) => true,
                    _ => false,
                };
                let state = data.pointer("/stems/import/state").and_then(Value::as_str);
                let cur_n = data.pointer("/stems/import/n").and_then(Value::as_u64);
                let finished = state != Some("running")
                    || matches!((s.import, cur_n), (Some(a), Some(b)) if a != b);
                instance_changed || finished
            });
            if done {
                pending.take().map(|s| s.dirs)
            } else {
                None
            }
        };
        if let Some(dirs) = sweep {
            let gw = Arc::clone(self);
            self.spawn_blocking(move || {
                for dir in dirs {
                    gw.files.remove_set_dir(&dir);
                }
            });
        }
        crate::sets::on_status(self, data);
    }

    pub fn interfaces(&self) -> Vec<Iface> {
        self.net.interfaces()
    }

    pub fn socket_slot(self: &Arc<Self>) -> Option<SocketSlot> {
        let n = self.open_sockets.fetch_add(1, Ordering::SeqCst);
        if n >= MAX_SOCKETS {
            self.open_sockets.fetch_sub(1, Ordering::SeqCst);
            return None;
        }
        Some(SocketSlot(self.clone()))
    }

    pub fn open_sockets(&self) -> usize {
        self.open_sockets.load(Ordering::SeqCst)
    }

    pub fn next_socket_id(&self) -> u64 {
        self.next_socket.fetch_add(1, Ordering::Relaxed)
    }

    /// The device holding this token.
    pub fn authenticate(&self, token: &str) -> Option<Device> {
        self.devices
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .authenticate(token, now_s())
    }

    /// The device list for a page (`current` marks the asking device) or
    /// for the CLI (`current: None` leaves the field out).
    pub fn devices_json(&self, current: Option<&str>) -> Value {
        let online = self.hub.online_devices();
        let store = self.devices.lock().unwrap_or_else(|e| e.into_inner());
        let list: Vec<Value> = store
            .list()
            .iter()
            .map(|d| {
                let mut v = json!({
                    "id": d.id,
                    "name": d.name,
                    "created": d.created,
                    "last_seen": d.last_seen,
                    "online": online.contains(&d.id),
                });
                if let Some(c) = current {
                    v["current"] = json!(d.id == c);
                }
                v
            })
            .collect();
        Value::Array(list)
    }

    /// Register a socket with the hub, `hello` first, while its device is
    /// paired. Membership and registration change under the device lock,
    /// as in [`Gateway::revoke`], so a socket is either registered before
    /// its device goes (and closed by the revocation) or refused here.
    pub fn register_socket(&self, sock: &Arc<SockHandle>, hello: Utf8Bytes) -> bool {
        let store = self.devices.lock().unwrap_or_else(|e| e.into_inner());
        if !store.list().iter().any(|d| d.id == sock.device_id) {
            return false;
        }
        sock.push_event(hello);
        self.hub.register(sock.clone());
        true
    }

    /// Forget one device or all (`None`) and close their sockets, except
    /// `keep`.
    pub fn revoke(&self, id: Option<&str>, keep: Option<u64>) -> Result<(), String> {
        let removed = {
            let mut store = self.devices.lock().unwrap_or_else(|e| e.into_inner());
            let removed = store.revoke(id)?;
            // Still under the lock: see `register_socket`.
            for d in &removed {
                self.hub.close_device(d, crate::hub::CLOSE_UNPAIRED, keep);
            }
            removed
        };
        if !removed.is_empty() {
            log::info!("unpaired {} device(s)", removed.len());
            self.hub.devices_changed();
        }
        Ok(())
    }

    /// Rename a device (the browser's `device_rename` and the admin
    /// socket's `rename`).
    pub fn rename_device(&self, id: &str, name: &str) -> Result<(), String> {
        self.devices
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .rename(id, name)?;
        self.hub.devices_changed();
        Ok(())
    }

    /// Withdraw a live pairing code (the browser's and the admin socket's
    /// `pair_cancel`).
    pub fn cancel_code(&self, code: &str) {
        self.pairing
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .cancel(code);
    }

    /// `addr:port` for a pairing link made for a page at `host`. A loopback
    /// Host (the page opened on the box itself) gives the box's first
    /// network address instead, since a phone cannot use it.
    pub fn link_host(&self, host: &str) -> String {
        let loopback = match net::split_host(host) {
            Some((name, _)) => {
                name == "localhost"
                    || name
                        .parse::<std::net::IpAddr>()
                        .is_ok_and(|ip| net::canonical(ip).is_loopback())
            }
            None => true,
        };
        if loopback
            && let Some(a) = net::display_addresses(&self.interfaces())
                .into_iter()
                .next()
        {
            return net::host_port(&a, self.port);
        }
        host.to_string()
    }

    /// A new pairing code.
    pub fn new_code(&self) -> String {
        self.pairing
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .mint(Instant::now())
    }

    /// The link and QR code text for a code.
    pub fn pair_link(host_port: &str, code: &str) -> (String, String) {
        let url = format!("http://{host_port}/p/{code}");
        let qr_text = qr::link_text(&url);
        (url, qr_text)
    }

    pub fn platform() -> &'static str {
        if cfg!(windows) {
            "windows"
        } else {
            std::env::consts::OS
        }
    }
}
