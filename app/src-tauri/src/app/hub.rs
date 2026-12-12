//! The event channel to the webviews: one channel per window, the latest
//! event kept for a page that reloads, and the meter and spectrum frames
//! (at most one delivery outstanding each).

use super::MAIN;
use super::shared::AppState;
use crate::client::SubMsg;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use tauri::State;
use tauri::ipc::Channel;

/// Meter frames for the webview: at most one delivery outstanding.
///
/// `Channel::send` is not acknowledged, so a webview that stops processing
/// messages (suspended while minimized, say) would let 30 Hz frames pile up.
/// Instead one frame goes out and the next only once the webview says it has
/// drawn it (`meters_ack`); frames arriving meanwhile replace each other.
#[derive(Default)]
struct MeterMailbox {
    /// The newest frame not yet sent.
    latest: Option<Value>,
    /// A frame was sent and not yet acknowledged.
    outstanding: bool,
}

impl MeterMailbox {
    /// A new frame: returns it when it may go out now, else keeps it.
    fn offer(&mut self, frame: Value) -> Option<Value> {
        if self.outstanding {
            self.latest = Some(frame);
            None
        } else {
            self.outstanding = true;
            Some(frame)
        }
    }

    /// The webview took the last frame: returns the next one to send, if any.
    fn ack(&mut self) -> Option<Value> {
        self.outstanding = false;
        let next = self.latest.take()?;
        self.outstanding = true;
        Some(next)
    }
}

/// Forwards daemon events to the webview and remembers the latest of each
/// (except meters and spectrum) so a reloaded webview gets a snapshot at once.
#[derive(Default)]
pub(crate) struct Hub {
    /// One channel per webview (by window label).
    channels: Mutex<BTreeMap<String, Channel<Value>>>,
    connection: Mutex<Option<Value>>,
    last: Mutex<BTreeMap<String, Value>>,
    meters: Mutex<MeterMailbox>,
    spectrum: Mutex<MeterMailbox>,
    /// The window is shown (not hidden to the tray).
    visible: AtomicBool,
    /// The window is minimized.
    minimized: AtomicBool,
    /// The tray could not be created, so closing the window quits.
    pub(crate) no_tray: AtomicBool,
}

impl Hub {
    /// To every webview.
    pub(crate) fn send(&self, msg: Value) {
        let mut chans = self.channels.lock().unwrap_or_else(|e| e.into_inner());
        chans.retain(|_, ch| ch.send(msg.clone()).is_ok());
    }

    /// Meters and spectrum: the main window only.
    pub(crate) fn send_main(&self, msg: Value) {
        let mut chans = self.channels.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ch) = chans.get(MAIN)
            && ch.send(msg).is_err()
        {
            chans.remove(MAIN);
        }
    }

    /// Meters and spectrum are only worth sending while someone can see them.
    pub(crate) fn meters_wanted(&self) -> bool {
        self.visible.load(Ordering::Relaxed) && !self.minimized.load(Ordering::Relaxed)
    }

    /// The window was shown, hidden, minimized or restored.
    pub(crate) fn set_shown(&self, visible: bool, minimized: bool) {
        self.visible.store(visible, Ordering::Relaxed);
        self.minimized.store(minimized, Ordering::Relaxed);
        if !self.meters_wanted() {
            // Nothing stale waits for the window to come back.
            self.meters.lock().unwrap_or_else(|e| e.into_inner()).latest = None;
            self.spectrum
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .latest = None;
        }
    }

    /// The webview has drawn the last meter frame: send the newest, if any.
    pub(crate) fn meters_ack(&self) {
        let mut mailbox = self.meters.lock().unwrap_or_else(|e| e.into_inner());
        if !self.meters_wanted() {
            mailbox.latest = None;
        }
        // Sent under the mailbox lock, so there is never more than one in flight.
        if let Some(frame) = mailbox.ack() {
            self.send_main(frame);
        }
    }

    /// The webview has drawn the last spectrum frame: send the newest, if any.
    pub(crate) fn spectrum_ack(&self) {
        let mut mailbox = self.spectrum.lock().unwrap_or_else(|e| e.into_inner());
        if !self.meters_wanted() {
            mailbox.latest = None;
        }
        if let Some(frame) = mailbox.ack() {
            self.send_main(frame);
        }
    }

    pub(crate) fn clear_spectrum(&self) {
        self.spectrum
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .latest = None;
    }

    /// Meter and spectrum frames (30 Hz and about 15 Hz): taken by value so
    /// a frame is never copied on its way out. Any other message is handed
    /// back for [`Hub::on_message`] and the tray.
    pub(crate) fn take_frame(&self, msg: SubMsg) -> Option<SubMsg> {
        let SubMsg::Event(v) = msg else {
            return Some(msg);
        };
        let mailbox = match v.get("event").and_then(Value::as_str) {
            Some("meters") => &self.meters,
            Some("spectrum") => &self.spectrum,
            _ => return Some(SubMsg::Event(v)),
        };
        if !self.meters_wanted() {
            return None;
        }
        let Value::Object(mut obj) = v else {
            return None;
        };
        obj.insert("kind".into(), json!("event"));
        let mut mailbox = mailbox.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(frame) = mailbox.offer(Value::Object(obj)) {
            self.send_main(frame);
        }
        None
    }

    pub(crate) fn on_message(&self, msg: &SubMsg) {
        match msg {
            SubMsg::Event(v) => {
                let name = v
                    .get("event")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let mut obj = v.as_object().cloned().unwrap_or_default();
                obj.insert("kind".into(), json!("event"));
                // Every other event goes out, in order, and is kept.
                self.last
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(name, v.clone());
                self.send(Value::Object(obj));
            }
            other => {
                let (state, detail) = match other {
                    SubMsg::Connecting => ("connecting", None),
                    SubMsg::Up => ("up", None),
                    SubMsg::Down(why) => ("down", Some(why.clone())),
                    SubMsg::Event(_) => unreachable!(),
                };
                if state != "up" {
                    self.last.lock().unwrap_or_else(|e| e.into_inner()).clear();
                }
                let m = json!({"kind": "connection", "state": state, "detail": detail});
                *self.connection.lock().unwrap_or_else(|e| e.into_inner()) = Some(m.clone());
                self.send(m);
            }
        }
    }

    /// A webview is gone: nothing more is sent to it.
    pub(crate) fn detach(&self, label: &str) {
        self.channels
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(label);
    }

    pub(crate) fn attach(&self, label: &str, channel: Channel<Value>) {
        let conn = self
            .connection
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let last: Vec<Value> = self
            .last
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect();
        if let Some(c) = conn {
            let _ = channel.send(c);
        }
        for v in last {
            let mut obj = v.as_object().cloned().unwrap_or_default();
            obj.insert("kind".into(), json!("event"));
            let _ = channel.send(Value::Object(obj));
        }
        if label == MAIN {
            // A new main page: nothing it was sent before will be acknowledged.
            *self.meters.lock().unwrap_or_else(|e| e.into_inner()) = MeterMailbox::default();
            *self.spectrum.lock().unwrap_or_else(|e| e.into_inner()) = MeterMailbox::default();
        }
        self.channels
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(label.to_string(), channel);
    }
}

#[tauri::command]
pub(crate) fn daemon_subscribe(
    webview: tauri::Webview,
    state: State<'_, AppState>,
    channel: Channel<Value>,
) {
    state.hub.attach(webview.label(), channel);
}

/// The webview has drawn the meter frame it was sent; it may get the next.
#[tauri::command]
pub(crate) fn meters_ack(state: State<'_, AppState>) {
    state.hub.meters_ack();
}

/// The webview has drawn the spectrum frame it was sent; it may get the next.
#[tauri::command]
pub(crate) fn spectrum_ack(state: State<'_, AppState>) {
    state.hub.spectrum_ack();
}

/// Subscribe to or unsubscribe from `spectrum` events on the daemon.
#[tauri::command]
pub(crate) fn spectrum_enable(state: State<'_, AppState>, enabled: bool) {
    state.spectrum_wanted.store(enabled, Ordering::Relaxed);
    if !enabled {
        state.hub.clear_spectrum();
    }
    if let Some(sub) = state
        .subscription
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
    {
        sub.set_spectrum(enabled);
    }
}
