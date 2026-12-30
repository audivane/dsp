//! One engine subscription shared by every socket: change events go to all
//! sockets in order (the latest of each kept for new sockets), meters and
//! spectrum go one frame at a time per socket, on the page's acknowledgment,
//! as `MeterMailbox` in the desktop app's hub does.

use crate::watchers::Watchers;
use audivane_dsp_ui::client::{PathFn, SubMsg, Subscription};
use axum::extract::ws::Utf8Bytes;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use tokio::sync::{mpsc, watch};

/// Change events queued per socket before it is closed as too slow.
pub const EVENT_QUEUE: usize = 256;
/// Bytes queued for one socket (events, replies and frames) before it is
/// closed as too slow. A single message larger than this still goes out
/// when nothing else is waiting.
pub const MAX_QUEUED_BYTES: usize = 8 << 20;

pub const CLOSE_TOO_SLOW: u16 = 4000;
pub const CLOSE_UNPAIRED: u16 = 4001;
pub const CLOSE_STOPPING: u16 = 4002;

/// What goes to a socket outside the change-event queue.
#[derive(Debug)]
pub enum Out {
    Text(Utf8Bytes),
    /// Close once everything queued before it is sent.
    Close(u16),
}

/// At most one frame outstanding; newer frames replace the waiting one.
#[derive(Default)]
struct Mailbox {
    latest: Option<Utf8Bytes>,
    outstanding: bool,
}

impl Mailbox {
    fn offer(&mut self, frame: Utf8Bytes) -> Option<Utf8Bytes> {
        if self.outstanding {
            self.latest = Some(frame);
            None
        } else {
            self.outstanding = true;
            Some(frame)
        }
    }

    fn ack(&mut self) -> Option<Utf8Bytes> {
        self.outstanding = false;
        let next = self.latest.take()?;
        self.outstanding = true;
        Some(next)
    }
}

/// The hub's handle on one socket.
pub struct SockHandle {
    pub id: u64,
    pub device_id: String,
    visible: AtomicBool,
    spectrum: AtomicBool,
    meters_box: Mutex<Mailbox>,
    spectrum_box: Mutex<Mailbox>,
    direct: mpsc::UnboundedSender<Out>,
    events: mpsc::Sender<Utf8Bytes>,
    /// Bytes handed to the writer and not yet sent.
    queued: AtomicUsize,
    close: watch::Sender<Option<u16>>,
}

pub struct SockChannels {
    pub direct: mpsc::UnboundedReceiver<Out>,
    pub events: mpsc::Receiver<Utf8Bytes>,
}

impl SockHandle {
    pub fn new(id: u64, device_id: String) -> (Arc<Self>, SockChannels) {
        let (direct_tx, direct) = mpsc::unbounded_channel();
        let (events_tx, events) = mpsc::channel(EVENT_QUEUE);
        let (close, _) = watch::channel(None);
        let h = Arc::new(Self {
            id,
            device_id,
            visible: AtomicBool::new(true),
            spectrum: AtomicBool::new(false),
            meters_box: Mutex::default(),
            spectrum_box: Mutex::default(),
            direct: direct_tx,
            events: events_tx,
            queued: AtomicUsize::new(0),
            close,
        });
        (h, SockChannels { direct, events })
    }

    /// Close at once with `code` (the first code wins).
    pub fn close(&self, code: u16) {
        self.close.send_if_modified(|c| {
            if c.is_none() {
                *c = Some(code);
                true
            } else {
                false
            }
        });
    }

    pub fn close_watch(&self) -> watch::Receiver<Option<u16>> {
        self.close.subscribe()
    }

    pub fn closing(&self) -> Option<u16> {
        *self.close.borrow()
    }

    /// Count `n` more bytes for the writer. False, and the socket closes
    /// as too slow, when that would pass [`MAX_QUEUED_BYTES`].
    fn charge(&self, n: usize) -> bool {
        let before = self.queued.fetch_add(n, Ordering::SeqCst);
        if before > 0 && before.saturating_add(n) > MAX_QUEUED_BYTES {
            self.queued.fetch_sub(n, Ordering::SeqCst);
            self.close(CLOSE_TOO_SLOW);
            return false;
        }
        true
    }

    /// The writer sent `n` bytes it was handed.
    pub fn sent(&self, n: usize) {
        self.queued.fetch_sub(n, Ordering::SeqCst);
    }

    pub fn queued_bytes(&self) -> usize {
        self.queued.load(Ordering::SeqCst)
    }

    /// A reply or frame. Too many bytes waiting close the socket as too
    /// slow instead.
    pub fn send(&self, out: Out) {
        if let Out::Text(t) = &out
            && !self.charge(t.len())
        {
            return;
        }
        let _ = self.direct.send(out);
    }

    /// A change event; a full queue, by count or by bytes, closes the
    /// socket as too slow.
    pub fn push_event(&self, text: Utf8Bytes) {
        let n = text.len();
        if !self.charge(n) {
            return;
        }
        if let Err(e) = self.events.try_send(text) {
            self.queued.fetch_sub(n, Ordering::SeqCst);
            if matches!(e, mpsc::error::TrySendError::Full(_)) {
                self.close(CLOSE_TOO_SLOW);
            }
        }
    }

    fn wants(&self, spectrum: bool) -> bool {
        self.visible.load(Ordering::Relaxed) && (!spectrum || self.spectrum.load(Ordering::Relaxed))
    }

    fn mailbox(&self, spectrum: bool) -> &Mutex<Mailbox> {
        if spectrum {
            &self.spectrum_box
        } else {
            &self.meters_box
        }
    }
}

#[derive(Default)]
struct State {
    connection: Option<Utf8Bytes>,
    up: bool,
    last: BTreeMap<String, Utf8Bytes>,
    known: Arc<HashSet<String>>,
    sockets: BTreeMap<u64, Arc<SockHandle>>,
    /// The data of the latest `status` event, and its engine instance
    /// (`status.volume.instance`).
    last_status: Option<Value>,
    engine_instance: Option<String>,
}

type StatusHook = Arc<dyn Fn(&Value) + Send + Sync>;

#[derive(Default)]
pub struct Hub {
    state: Mutex<State>,
    sub: Mutex<Option<Subscription>>,
    /// The topics last asked of the subscription: (meters, spectrum).
    applied: Mutex<(bool, bool)>,
    /// Admin socket clients told about device list changes.
    pub watchers: Watchers,
    /// Called with the data of every `status` event (model import cleanup).
    status_hook: Mutex<Option<StatusHook>>,
}

fn text(v: &Value) -> Utf8Bytes {
    Utf8Bytes::from(serde_json::to_string(v).expect("JSON values serialize"))
}

impl Hub {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Start the shared subscription (meters off until a page shows them).
    pub fn start(self: &Arc<Self>, path: PathFn) {
        let weak: Weak<Self> = Arc::downgrade(self);
        let sink = Arc::new(move |msg: SubMsg| {
            if let Some(hub) = weak.upgrade() {
                hub.on_sub(msg);
            }
        });
        let sub = Subscription::spawn_with(path, sink, false);
        *self.sub.lock().unwrap_or_else(|e| e.into_inner()) = Some(sub);
    }

    /// Close every socket with `code` and end the subscription.
    pub fn stop(&self, code: u16) {
        for s in self.sockets() {
            s.close(code);
        }
        let sub = self.sub.lock().unwrap_or_else(|e| e.into_inner()).take();
        drop(sub);
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn sockets(&self) -> Vec<Arc<SockHandle>> {
        self.lock().sockets.values().cloned().collect()
    }

    pub fn on_sub(&self, msg: SubMsg) {
        match msg {
            SubMsg::Event(v) => {
                let name = v
                    .get("event")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                match name.as_str() {
                    "meters" => self.offer_frame(false, v),
                    "spectrum" => self.offer_frame(true, v),
                    _ => self.on_event(name, v),
                }
            }
            other => {
                let (state, detail) = match other {
                    SubMsg::Connecting => ("connecting", None),
                    SubMsg::Up => ("up", None),
                    SubMsg::Down(why) => ("down", Some(why)),
                    SubMsg::Event(_) => unreachable!(),
                };
                let m = text(&json!({"kind": "connection", "state": state, "detail": detail}));
                let mut s = self.lock();
                s.up = state == "up";
                if !s.up {
                    s.last.clear();
                }
                s.connection = Some(m.clone());
                for sock in s.sockets.values() {
                    sock.push_event(m.clone());
                }
            }
        }
    }

    fn on_event(&self, name: String, v: Value) {
        let data = (name == "config").then(|| v.get("data")).flatten();
        let known = data.map(crate::files::config_paths);
        let status_data = (name == "status").then(|| v.get("data").cloned()).flatten();
        let Value::Object(mut obj) = v else {
            return;
        };
        obj.insert("kind".into(), json!("event"));
        let m = text(&Value::Object(obj));
        {
            let mut s = self.lock();
            if let Some(k) = known {
                s.known = Arc::new(k);
            }
            if let Some(d) = &status_data {
                if let Some(inst) = d.pointer("/volume/instance").and_then(Value::as_str) {
                    s.engine_instance = Some(inst.to_string());
                }
                s.last_status = Some(d.clone());
            }
            s.last.insert(name, m.clone());
            for sock in s.sockets.values() {
                sock.push_event(m.clone());
            }
        }
        if let Some(d) = status_data {
            let hook = self
                .status_hook
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            if let Some(hook) = hook {
                hook(&d);
            }
        }
    }

    fn offer_frame(&self, spectrum: bool, v: Value) {
        let Value::Object(mut obj) = v else {
            return;
        };
        obj.insert("kind".into(), json!("event"));
        let m = text(&Value::Object(obj));
        let s = self.lock();
        for sock in s.sockets.values() {
            if !sock.wants(spectrum) {
                continue;
            }
            // Sent under the mailbox lock: never two in flight.
            let mut mb = sock
                .mailbox(spectrum)
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(f) = mb.offer(m.clone()) {
                sock.send(Out::Text(f));
            }
        }
    }

    /// The page drew the last frame: send the newest, if any.
    pub fn ack(&self, sock: &SockHandle, spectrum: bool) {
        let mut mb = sock
            .mailbox(spectrum)
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if !sock.wants(spectrum) {
            mb.latest = None;
        }
        if let Some(f) = mb.ack() {
            sock.send(Out::Text(f));
        }
    }

    pub fn set_visible(&self, sock: &SockHandle, visible: bool) {
        sock.visible.store(visible, Ordering::Relaxed);
        if !visible {
            for sp in [false, true] {
                sock.mailbox(sp)
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .latest = None;
            }
        }
        self.update_topics();
    }

    pub fn set_spectrum(&self, sock: &SockHandle, enabled: bool) {
        sock.spectrum.store(enabled, Ordering::Relaxed);
        if !enabled {
            sock.spectrum_box
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .latest = None;
        }
        self.update_topics();
    }

    /// Ask the engine for meters and spectrum only while a visible page
    /// wants them.
    fn update_topics(&self) {
        let mut applied = self.applied.lock().unwrap_or_else(|e| e.into_inner());
        let want = {
            let s = self.lock();
            let vis = s.sockets.values().filter(|k| k.wants(false));
            let mut meters = false;
            let mut spectrum = false;
            for k in vis {
                meters = true;
                spectrum |= k.wants(true);
            }
            (meters, spectrum)
        };
        if want == *applied {
            return;
        }
        if let Some(sub) = self.sub.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            sub.set_meters(want.0);
            sub.set_spectrum(want.1);
        }
        *applied = want;
    }

    /// Add a socket: it gets the connection state and the latest of every
    /// change-driven topic first, in the same order as later events.
    pub fn register(&self, sock: Arc<SockHandle>) {
        let online = {
            let mut s = self.lock();
            if let Some(c) = &s.connection {
                sock.push_event(c.clone());
            }
            for m in s.last.values() {
                sock.push_event(m.clone());
            }
            let first = !s.sockets.values().any(|o| o.device_id == sock.device_id);
            s.sockets.insert(sock.id, sock);
            first
        };
        self.update_topics();
        if online {
            self.watchers.notify();
        }
    }

    pub fn unregister(&self, id: u64) {
        let offline = {
            let mut s = self.lock();
            s.sockets
                .remove(&id)
                .is_some_and(|gone| !s.sockets.values().any(|o| o.device_id == gone.device_id))
        };
        self.update_topics();
        if offline {
            self.watchers.notify();
        }
    }

    /// The paths the last config named.
    pub fn known_paths(&self) -> Arc<HashSet<String>> {
        self.lock().known.clone()
    }

    /// The latest `status` event's data, if one has arrived.
    pub fn last_status(&self) -> Option<Value> {
        self.lock().last_status.clone()
    }

    /// The engine instance the latest `status` event named.
    pub fn engine_instance(&self) -> Option<String> {
        self.lock().engine_instance.clone()
    }

    /// Install the `status` event hook (once, when the gateway starts).
    pub fn set_status_hook(&self, hook: StatusHook) {
        *self.status_hook.lock().unwrap_or_else(|e| e.into_inner()) = Some(hook);
    }

    pub fn engine_up(&self) -> bool {
        self.lock().up
    }

    pub fn online_devices(&self) -> HashSet<String> {
        self.lock()
            .sockets
            .values()
            .map(|s| s.device_id.clone())
            .collect()
    }

    /// Close a device's sockets, except `keep` (closed by its caller once
    /// its reply is out).
    pub fn close_device(&self, device_id: &str, code: u16, keep: Option<u64>) {
        for s in self.sockets() {
            if s.device_id == device_id && Some(s.id) != keep {
                s.close(code);
            }
        }
    }

    /// The device list changed: pages and admin watchers fetch it again.
    pub fn devices_changed(&self) {
        let m = text(&json!({"kind": "devices"}));
        for s in self.sockets() {
            s.push_event(m.clone());
        }
        self.watchers.notify();
    }
}
