//! Subscription lifecycle, topic negotiation and live topic changes.

use super::{CALL_TIMEOUT, PathFn, Reply, connect_error, outcome};
use audivane_platform::transport::Stream as UnixStream;
use audivane_protocol::ipc::{Call, Request, Topic};
use serde_json::Value;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

/// What the subscription reports.
#[derive(Clone, Debug, PartialEq)]
pub enum SubMsg {
    Connecting,
    Up,
    Down(String),
    /// A daemon event line: `{"event": …, "data": …}`.
    Event(Value),
}

/// Topics asked for first; [`BASE_TOPICS`] when the daemon refuses them.
pub const ALL_TOPICS: &[Topic] = &[
    Topic::Meters,
    Topic::Status,
    Topic::Streams,
    Topic::NowPlaying,
    Topic::Config,
    Topic::Presets,
    Topic::Devices,
];
pub const BASE_TOPICS: &[Topic] = &[
    Topic::Meters,
    Topic::Status,
    Topic::Streams,
    Topic::NowPlaying,
];

fn write_subscribe(writer: &mut UnixStream, id: u64, topics: Vec<Topic>) -> std::io::Result<()> {
    let request = Request {
        id,
        call: Call::Subscribe { topics },
    };
    let line = serde_json::to_string(&request).expect("subscribe request serializes");
    writeln!(writer, "{line}")
}

const BACKOFF_MIN: Duration = Duration::from_millis(250);
const BACKOFF_MAX: Duration = Duration::from_secs(3);

pub type Sink = Arc<dyn Fn(SubMsg) + Send + Sync>;

#[derive(Default)]
struct SubControl {
    spectrum: bool,
    /// `meters` left out of the topics (nothing shows them: the main
    /// window is closed to the tray).
    no_meters: bool,
    resubscribe: bool,
    writer: Option<UnixStream>,
    stream: Option<UnixStream>,
}

pub struct Subscription {
    stop: Arc<AtomicBool>,
    ctrl: Arc<Mutex<SubControl>>,
    thread: Option<JoinHandle<()>>,
}

impl Subscription {
    pub fn spawn(path: PathFn, sink: Sink) -> Self {
        Self::spawn_with(path, sink, true)
    }

    /// `meters`: whether the first connection asks for the `meters` topic
    /// (see [`Self::set_meters`]).
    pub fn spawn_with(path: PathFn, sink: Sink, meters: bool) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let ctrl: Arc<Mutex<SubControl>> = Arc::new(Mutex::new(SubControl {
            no_meters: !meters,
            ..SubControl::default()
        }));
        let (s, c) = (stop.clone(), ctrl.clone());
        let thread = std::thread::Builder::new()
            .name("avdsp-ui-events".into())
            .spawn(move || run(path, sink, s, c))
            .expect("spawn the event thread");
        Self {
            stop,
            ctrl,
            thread: Some(thread),
        }
    }

    /// Enable or disable the `spectrum` topic on the daemon subscription.
    /// Enabling subscribes on the live socket; disabling reconnects cleanly
    /// without `spectrum` because the protocol has no `unsubscribe` call.
    pub fn set_spectrum(&self, enabled: bool) {
        let mut c = self.ctrl.lock().unwrap_or_else(|e| e.into_inner());
        if c.spectrum == enabled {
            return;
        }
        c.spectrum = enabled;
        if enabled {
            if let Some(w) = c.writer.as_mut() {
                let _ = write_subscribe(w, 3, vec![Topic::Spectrum]);
                let _ = w.flush();
            }
        } else {
            c.resubscribe = true;
            c.writer = None;
            if let Some(s) = c.stream.take() {
                let _ = s.shutdown(std::net::Shutdown::Both);
            }
        }
    }

    /// Enable or disable the `meters` topic (on from the start). Like
    /// [`Self::set_spectrum`]: enabling subscribes on the live socket,
    /// disabling reconnects without it (no `Down` is reported, and the
    /// daemon sends its snapshot again).
    pub fn set_meters(&self, enabled: bool) {
        let mut c = self.ctrl.lock().unwrap_or_else(|e| e.into_inner());
        if c.no_meters != enabled {
            return;
        }
        c.no_meters = !enabled;
        if enabled {
            if let Some(w) = c.writer.as_mut() {
                let _ = write_subscribe(w, 4, vec![Topic::Meters]);
                let _ = w.flush();
            }
        } else {
            c.resubscribe = true;
            c.writer = None;
            if let Some(s) = c.stream.take() {
                let _ = s.shutdown(std::net::Shutdown::Both);
            }
        }
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        {
            let mut c = self.ctrl.lock().unwrap_or_else(|e| e.into_inner());
            c.writer = None;
            if let Some(s) = c.stream.take() {
                let _ = s.shutdown(std::net::Shutdown::Both);
            }
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        self.stop();
    }
}

fn run(path: PathFn, sink: Sink, stop: Arc<AtomicBool>, ctrl: Arc<Mutex<SubControl>>) {
    let mut backoff = BACKOFF_MIN;
    let mut last_down: Option<String> = None;
    let mut silent_reconnect = false;
    sink(SubMsg::Connecting);
    while !stop.load(Ordering::SeqCst) {
        let p = path();
        let result = session(&p, &sink, &stop, &ctrl, silent_reconnect);
        silent_reconnect = false;
        if stop.load(Ordering::SeqCst) {
            break;
        }
        {
            let mut c = ctrl.lock().unwrap_or_else(|e| e.into_inner());
            c.writer = None;
            c.stream = None;
            if c.resubscribe {
                c.resubscribe = false;
                silent_reconnect = true;
                backoff = BACKOFF_MIN;
                continue;
            }
        }
        match result {
            Ok(()) => {
                backoff = BACKOFF_MIN;
                let msg = "The engine stopped.".to_string();
                sink(SubMsg::Down(msg.clone()));
                last_down = Some(msg);
            }
            Err(msg) => {
                if last_down.as_deref() != Some(msg.as_str()) {
                    sink(SubMsg::Down(msg.clone()));
                    last_down = Some(msg);
                }
            }
        }
        // Sleep in small steps so `stop` is prompt.
        let mut slept = Duration::ZERO;
        while slept < backoff && !stop.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(50));
            slept += Duration::from_millis(50);
        }
        backoff = (backoff * 2).min(BACKOFF_MAX);
    }
}

/// One connection. `Ok` = it was up and then ended; `Err` = never came up.
fn session(
    path: &Path,
    sink: &Sink,
    stop: &AtomicBool,
    ctrl: &Mutex<SubControl>,
    silent_reconnect: bool,
) -> Result<(), String> {
    let stream = UnixStream::connect(path).map_err(|e| connect_error(path, &e))?;
    let mut writer = stream.try_clone().map_err(|e| e.to_string())?;
    ctrl.lock().unwrap_or_else(|e| e.into_inner()).stream =
        Some(stream.try_clone().map_err(|e| e.to_string())?);
    if stop.load(Ordering::SeqCst) {
        return Err("stopped".into());
    }
    let mut reader = BufReader::new(stream);
    let mut subscribed = false;
    let no_meters = ctrl.lock().unwrap_or_else(|e| e.into_inner()).no_meters;
    for (id, topics) in [(1, ALL_TOPICS), (2, BASE_TOPICS)] {
        let topics = topics
            .iter()
            .copied()
            .filter(|t| !(no_meters && *t == Topic::Meters))
            .collect();
        write_subscribe(&mut writer, id, topics).map_err(|e| format!("Lost the engine: {e}."))?;
        match wait_reply(&mut reader, id)? {
            Ok(_) => {
                subscribed = true;
                break;
            }
            Err(e) if id == 1 => {
                log::info!("subscribe with all topics refused ({e}); using the base topics");
            }
            Err(e) => {
                return Err(format!(
                    "The engine refused the subscription: {}",
                    e.message
                ));
            }
        }
    }
    if !subscribed {
        return Err("The engine refused the subscription.".into());
    }
    {
        let mut c = ctrl.lock().unwrap_or_else(|e| e.into_inner());
        if stop.load(Ordering::SeqCst) {
            return Err("stopped".into());
        }
        if c.spectrum {
            write_subscribe(&mut writer, 3, vec![Topic::Spectrum])
                .map_err(|e| format!("Lost the engine: {e}."))?;
            let _ = writer.flush();
        }
        // Turned on while this connection was being made.
        if no_meters && !c.no_meters {
            write_subscribe(&mut writer, 4, vec![Topic::Meters])
                .map_err(|e| format!("Lost the engine: {e}."))?;
            let _ = writer.flush();
        }
        c.writer = Some(writer);
    }
    if !silent_reconnect {
        sink(SubMsg::Up);
    }
    let mut buf = String::new();
    loop {
        buf.clear();
        match reader.read_line(&mut buf) {
            Ok(0) | Err(_) => return Ok(()),
            Ok(_) => {}
        }
        let Ok(v) = serde_json::from_str::<Value>(buf.trim_end()) else {
            continue;
        };
        if v.get("event").is_some() {
            sink(SubMsg::Event(v));
        }
    }
}

/// Read lines until the reply with `id`. Event lines before it are dropped
/// (the daemon sends its snapshot only after the reply).
fn wait_reply(reader: &mut BufReader<UnixStream>, id: u64) -> Result<Reply, String> {
    let _ = reader.get_ref().set_read_timeout(Some(CALL_TIMEOUT));
    let mut buf = String::new();
    let result = loop {
        buf.clear();
        match reader.read_line(&mut buf) {
            Ok(0) => break Err("The engine closed the connection.".to_string()),
            Err(e) => break Err(format!("The engine did not answer: {e}.")),
            Ok(_) => {}
        }
        let Ok(v) = serde_json::from_str::<Value>(buf.trim_end()) else {
            continue;
        };
        if v.get("id").and_then(Value::as_u64) == Some(id) {
            break Ok(outcome(&v));
        }
    };
    let _ = reader.get_ref().set_read_timeout(None);
    result
}
