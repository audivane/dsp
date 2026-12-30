//! Request connections, reply dispatch and lane routing.

use super::{CALL_TIMEOUT, CallError, PathFn, Reply, connect_error, outcome};
use audivane_platform::transport::Stream as UnixStream;
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

type Pending = Arc<Mutex<HashMap<u64, mpsc::Sender<Reply>>>>;

struct Conn {
    writer: Mutex<UnixStream>,
    pending: Pending,
    alive: Arc<AtomicBool>,
}

impl Conn {
    fn kill(&self) {
        self.alive.store(false, Ordering::SeqCst);
        if let Ok(w) = self.writer.lock() {
            let _ = w.shutdown(std::net::Shutdown::Both);
        }
    }
}

/// Request connection to the daemon, plus dedicated lazily-opened connections
/// so heavy calls never stall controls: the analysis one (`upsampler_response`)
/// and the filter build and design check connections ([`BuildLane`]).
pub struct DaemonClient {
    path: PathFn,
    conn: Mutex<Option<Arc<Conn>>>,
    analysis_conn: Mutex<Option<Arc<Conn>>>,
    build_conns: [Mutex<Option<Arc<Conn>>>; BuildLane::COUNT],
    analysis_seq: AtomicU64,
    next_id: AtomicU64,
}

pub const SLOW_CALL_TIMEOUT: Duration = Duration::from_secs(60);
/// The calls that may design a filter: the engine answers once the design is
/// built (tens of seconds for the longest kernels it accepts), so a timeout
/// here means a wedged engine, not a slow design.
pub const BUILD_CALL_TIMEOUT: Duration = Duration::from_secs(600);
/// `upsampler_response` designs the kernel it measures (when it is not
/// cached): as long as a build.
pub const ANALYSIS_CALL_TIMEOUT: Duration = BUILD_CALL_TIMEOUT;

pub fn is_analysis_method(method: &str) -> bool {
    method == "upsampler_response"
}

/// The design calls that run on their own connection: the daemon answers
/// one connection's requests in order, so a long build on the request
/// connection would hold `status`, `get_config` and every edit behind it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BuildLane {
    /// Chain edits and preset changes, sent in order by the store.
    Chain,
    /// `check_design`: the editor's live check, beside a build.
    Check,
}

impl BuildLane {
    const COUNT: usize = 2;

    pub fn of(method: &str) -> Option<Self> {
        match method {
            "set_config"
            | "set_ab"
            | "set_output_eq"
            | "set_upsampler"
            | "set_codec"
            | "set_crossfeed"
            | "set_eq"
            | "set_convolution"
            | "set_convolution_safety"
            | "set_speaker"
            | "set_pitch"
            | "set_harmonics"
            | "set_limiter"
            | "set_output"
            | "load_preset"
            | "blank_preset" => Some(Self::Chain),
            "check_design" => Some(Self::Check),
            _ => None,
        }
    }

    fn thread_name(self) -> &'static str {
        match self {
            Self::Chain => "avdsp-ui-build",
            Self::Check => "avdsp-ui-check",
        }
    }
}

pub fn timeout_for(method: &str) -> Duration {
    match method {
        "upsampler_response" => ANALYSIS_CALL_TIMEOUT,
        _ if BuildLane::of(method).is_some() => BUILD_CALL_TIMEOUT,
        "self_test"
        | "acquire_device"
        | "release_device"
        | "harmonics_readout"
        | "harmonics_spectrum"
        | "harmonics_fit_apply" => SLOW_CALL_TIMEOUT,
        _ => CALL_TIMEOUT,
    }
}

fn open_conn(path: &Path, thread_name: &str) -> Result<Arc<Conn>, CallError> {
    let stream =
        UnixStream::connect(path).map_err(|e| CallError::disconnected(connect_error(path, &e)))?;
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    let reader = stream
        .try_clone()
        .map_err(|e| CallError::disconnected(format!("Socket error: {e}")))?;
    let conn = Arc::new(Conn {
        writer: Mutex::new(stream),
        pending: Arc::default(),
        alive: Arc::new(AtomicBool::new(true)),
    });
    let (pending, alive) = (conn.pending.clone(), conn.alive.clone());
    std::thread::Builder::new()
        .name(thread_name.into())
        .spawn(move || read_replies(reader, pending, alive))
        .map_err(|e| CallError::disconnected(format!("Cannot start a thread: {e}")))?;
    Ok(conn)
}

impl DaemonClient {
    pub fn new(path: PathFn) -> Self {
        Self {
            path,
            conn: Mutex::new(None),
            analysis_conn: Mutex::new(None),
            build_conns: Default::default(),
            analysis_seq: AtomicU64::new(0),
            next_id: AtomicU64::new(1),
        }
    }

    fn connection(&self, lane: Option<BuildLane>) -> Result<Arc<Conn>, CallError> {
        let (slot, name) = match lane {
            None => (&self.conn, "avdsp-ui-replies"),
            Some(l) => (&self.build_conns[l as usize], l.thread_name()),
        };
        let mut slot = slot.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(c) = slot.as_ref()
            && c.alive.load(Ordering::SeqCst)
        {
            return Ok(c.clone());
        }
        let conn = open_conn(&(self.path)(), name)?;
        *slot = Some(conn.clone());
        Ok(conn)
    }

    /// Drop the current connections (the next call reconnects).
    pub fn reset(&self) {
        if let Some(c) = self.conn.lock().unwrap_or_else(|e| e.into_inner()).take() {
            c.kill();
        }
        if let Some(c) = self
            .analysis_conn
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            c.kill();
        }
        for slot in &self.build_conns {
            if let Some(c) = slot.lock().unwrap_or_else(|e| e.into_inner()).take() {
                c.kill();
            }
        }
    }

    /// Call `method`. `params: None` omits the field (unit calls such as
    /// `status`); `Some(Value::Null)` sends `"params":null` (e.g. clearing
    /// the EQ with `set_eq`).
    pub fn call(&self, method: &str, params: Option<Value>) -> Result<Value, CallError> {
        let mut obj = Map::new();
        obj.insert("method".into(), Value::String(method.into()));
        if let Some(p) = params {
            obj.insert("params".into(), p);
        }
        let timeout = timeout_for(method);
        if is_analysis_method(method) {
            self.send_analysis(obj, timeout)
        } else {
            self.send(obj, timeout, BuildLane::of(method))
        }
    }

    /// Forward a request object from the webview: `{"method": …, "params"?: …}`.
    /// Presence of `params` is preserved. `subscribe` is refused here: events
    /// come from the [`Subscription`](super::Subscription) connection.
    pub fn call_request(&self, request: Value) -> Result<Value, CallError> {
        let Value::Object(mut obj) = request else {
            return Err(CallError {
                code: CallError::INVALID_REQUEST,
                message: "request must be an object".into(),
            });
        };
        let method = match obj.get("method") {
            Some(Value::String(m)) if !m.is_empty() => m.clone(),
            _ => {
                return Err(CallError {
                    code: CallError::INVALID_REQUEST,
                    message: "missing `method`".into(),
                });
            }
        };
        if method == "subscribe" {
            return Err(CallError {
                code: CallError::INVALID_REQUEST,
                message: "use the event channel instead of `subscribe`".into(),
            });
        }
        // `"lane": "upsampler"` sends a read behind the upsampler's build (the
        // daemon answers a connection in order), so its reply comes once that
        // build is done: a client that stopped waiting learns its outcome
        // without sending the change again.
        let after_build = obj.get("lane").and_then(Value::as_str) == Some("upsampler");
        obj.retain(|k, _| k == "method" || k == "params");
        if after_build {
            return self.send(obj, BUILD_CALL_TIMEOUT, Some(BuildLane::Chain));
        }
        let timeout = timeout_for(&method);
        if is_analysis_method(&method) {
            self.send_analysis(obj, timeout)
        } else {
            self.send(obj, timeout, BuildLane::of(&method))
        }
    }

    fn send(
        &self,
        mut obj: Map<String, Value>,
        timeout: Duration,
        lane: Option<BuildLane>,
    ) -> Result<Value, CallError> {
        // One retry: a connection that died since the last call is replaced.
        for attempt in 0..2 {
            let conn = self.connection(lane)?;
            let id = self.next_id.fetch_add(1, Ordering::Relaxed);
            obj.insert("id".into(), json!(id));
            let mut line = serde_json::to_vec(&obj).expect("JSON values always serialize");
            line.push(b'\n');
            let (tx, rx) = mpsc::channel();
            conn.pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(id, tx);
            let (sent, written) = {
                let mut w = conn.writer.lock().unwrap_or_else(|e| e.into_inner());
                write_line(&mut w, &line)
            };
            if let Err(e) = written {
                conn.pending
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&id);
                conn.kill();
                if retry_after_write_error(attempt, sent) {
                    continue;
                }
                return Err(CallError::disconnected(format!(
                    "Lost the connection to the engine: {e}."
                )));
            }
            return match rx.recv_timeout(timeout) {
                Ok(reply) => reply,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    conn.pending
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&id);
                    Err(CallError {
                        code: CallError::TIMEOUT,
                        message: "The engine did not answer in time.".into(),
                    })
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    Err(CallError::disconnected("The engine closed the connection."))
                }
            };
        }
        unreachable!("the loop always returns")
    }

    /// Heavy analysis calls use a separate lazily-opened connection so control
    /// calls are never blocked. Only one analysis call may be in flight: a newer
    /// call kills any pending analysis connection so it starts immediately and
    /// the older call unblocks as superseded.
    fn send_analysis(
        &self,
        mut obj: Map<String, Value>,
        timeout: Duration,
    ) -> Result<Value, CallError> {
        let seq = self.analysis_seq.fetch_add(1, Ordering::SeqCst) + 1;
        for attempt in 0..2 {
            if self.analysis_seq.load(Ordering::SeqCst) != seq {
                return Err(CallError::superseded());
            }
            let id = self.next_id.fetch_add(1, Ordering::Relaxed);
            let (tx, rx) = mpsc::channel();
            let conn = {
                let mut slot = self.analysis_conn.lock().unwrap_or_else(|e| e.into_inner());
                if self.analysis_seq.load(Ordering::SeqCst) != seq {
                    return Err(CallError::superseded());
                }
                if let Some(existing) = slot.as_ref() {
                    let busy = !existing
                        .pending
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .is_empty();
                    if busy || !existing.alive.load(Ordering::SeqCst) {
                        existing.kill();
                        *slot = None;
                    }
                }
                let conn = match slot.as_ref() {
                    Some(c) => c.clone(),
                    None => {
                        let c = open_conn(&(self.path)(), "avdsp-ui-analysis")?;
                        *slot = Some(c.clone());
                        c
                    }
                };
                conn.pending
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(id, tx);
                conn
            };

            obj.insert("id".into(), json!(id));
            let mut line = serde_json::to_vec(&obj).expect("JSON values always serialize");
            line.push(b'\n');
            let (sent, written) = {
                let mut w = conn.writer.lock().unwrap_or_else(|e| e.into_inner());
                write_line(&mut w, &line)
            };
            if let Err(e) = written {
                conn.pending
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&id);
                conn.kill();
                let mut slot = self.analysis_conn.lock().unwrap_or_else(|e| e.into_inner());
                if slot.as_ref().is_some_and(|c| Arc::ptr_eq(c, &conn)) {
                    *slot = None;
                }
                drop(slot);
                if self.analysis_seq.load(Ordering::SeqCst) != seq {
                    return Err(CallError::superseded());
                }
                if retry_after_write_error(attempt, sent) {
                    continue;
                }
                return Err(CallError::disconnected(format!(
                    "Lost the connection to the engine: {e}."
                )));
            }
            let res = match rx.recv_timeout(timeout) {
                Ok(reply) => reply,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    conn.pending
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&id);
                    conn.kill();
                    let mut slot = self.analysis_conn.lock().unwrap_or_else(|e| e.into_inner());
                    if slot.as_ref().is_some_and(|c| Arc::ptr_eq(c, &conn)) {
                        *slot = None;
                    }
                    Err(CallError {
                        code: CallError::TIMEOUT,
                        message: "The engine did not answer in time.".into(),
                    })
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    Err(CallError::disconnected("The engine closed the connection."))
                }
            };
            if self.analysis_seq.load(Ordering::SeqCst) != seq {
                return Err(CallError::superseded());
            }
            return res;
        }
        unreachable!("the loop always returns")
    }
}

/// Whether a call whose write failed may be sent again: only on the first
/// attempt, and only when none of its line was written. Once any byte went
/// out the engine may run the line (it runs a final line without a newline
/// when the stream closes), so a resend could apply an edit twice.
pub(super) fn retry_after_write_error(attempt: u32, sent: usize) -> bool {
    attempt == 0 && sent == 0
}

/// `write_all` and `flush`, also reporting how many bytes went out.
fn write_line(w: &mut UnixStream, line: &[u8]) -> (usize, io::Result<()>) {
    let mut sent = 0;
    while sent < line.len() {
        match w.write(&line[sent..]) {
            Ok(0) => return (sent, Err(io::ErrorKind::WriteZero.into())),
            Ok(n) => sent += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return (sent, Err(e)),
        }
    }
    (sent, w.flush())
}

fn read_replies(reader: UnixStream, pending: Pending, alive: Arc<AtomicBool>) {
    let mut lines = BufReader::new(reader);
    let mut buf = String::new();
    loop {
        buf.clear();
        match lines.read_line(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let Ok(v) = serde_json::from_str::<Value>(buf.trim_end()) else {
            continue;
        };
        let Some(id) = v.get("id").and_then(Value::as_u64) else {
            continue;
        };
        let Some(tx) = pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&id)
        else {
            continue;
        };
        let _ = tx.send(outcome(&v));
    }
    alive.store(false, Ordering::SeqCst);
    for (_, tx) in pending.lock().unwrap_or_else(|e| e.into_inner()).drain() {
        let _ = tx.send(Err(CallError::disconnected(
            "The engine closed the connection.",
        )));
    }
}
