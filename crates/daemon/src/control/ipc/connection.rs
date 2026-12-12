//! Per-connection threads, bounded input, and outgoing queues.

use super::events::send_snapshots;
use super::request::{After, error_response, handle_call, parse_request};
use super::slow_calls::{SlowCalls, SlowKind};
use super::{MAX_LINE, ServerInner};
use audivane_platform::transport::Stream as UnixStream;
use audivane_protocol::ipc::{RpcError, Topic};
use std::collections::{HashMap, HashSet};
use std::io::{self, BufRead, BufReader, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

#[cfg(test)]
mod tests;

/// How many queued lines a connection may have before it is dropped.
const OUT_QUEUE: usize = 256;

struct Conn {
    tx: SyncSender<Vec<u8>>,
    stream: Arc<UnixStream>,
    topics: HashSet<Topic>,
}

struct ConnThreads {
    stream: Arc<UnixStream>,
    reader: Option<JoinHandle<()>>,
    writer: Option<JoinHandle<()>>,
    reader_done: Arc<AtomicBool>,
    writer_done: Arc<AtomicBool>,
}

pub(super) struct Connections {
    conns: Mutex<HashMap<u64, Conn>>,
    conn_threads: Mutex<HashMap<u64, ConnThreads>>,
    next_id: AtomicU64,
}

impl Connections {
    pub(super) fn new() -> Self {
        Self {
            conns: Mutex::new(HashMap::new()),
            conn_threads: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
        }
    }

    pub(super) fn send(&self, id: u64, bytes: Vec<u8>) {
        let mut conns = self.conns.lock().unwrap_or_else(|e| e.into_inner());
        let Some(conn) = conns.get(&id) else { return };
        if let Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) = conn.tx.try_send(bytes)
        {
            log::debug!("dropping slow IPC client {id}");
            conn.stream.shutdown(std::net::Shutdown::Both).ok();
            conns.remove(&id);
        }
    }

    pub(super) fn broadcast(&self, topic: Topic, bytes: Vec<u8>) {
        let mut dead = Vec::new();
        {
            let mut conns = self.conns.lock().unwrap_or_else(|e| e.into_inner());
            for (&id, conn) in conns.iter_mut() {
                if !conn.topics.contains(&topic) {
                    continue;
                }
                match conn.tx.try_send(bytes.clone()) {
                    Ok(()) => {}
                    Err(TrySendError::Full(_)) | Err(TrySendError::Disconnected(_)) => {
                        log::debug!("dropping slow IPC client {id}");
                        conn.stream.shutdown(std::net::Shutdown::Both).ok();
                        dead.push(id);
                    }
                }
            }
            for id in dead {
                conns.remove(&id);
            }
        }
    }

    pub(super) fn subscribe(&self, id: u64, topics: Vec<Topic>) {
        let mut conns = self.conns.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(conn) = conns.get_mut(&id) {
            conn.topics.extend(topics);
        }
    }

    pub(super) fn subscribers(&self) -> HashSet<Topic> {
        self.conns
            .lock()
            .map(|conns| {
                conns
                    .values()
                    .flat_map(|c| c.topics.iter().copied())
                    .collect()
            })
            .unwrap_or_default()
    }

    fn prune_finished_threads(&self) {
        let finished: Vec<ConnThreads> = {
            let mut map = self.conn_threads.lock().unwrap_or_else(|e| e.into_inner());
            let ids: Vec<u64> = map
                .iter()
                .filter(|(_, ct)| {
                    ct.reader_done.load(Ordering::Acquire) && ct.writer_done.load(Ordering::Acquire)
                })
                .map(|(&id, _)| id)
                .collect();
            ids.into_iter().filter_map(|id| map.remove(&id)).collect()
        };
        for mut ct in finished {
            if let Some(reader) = ct.reader.take() {
                let _ = reader.join();
            }
            if let Some(writer) = ct.writer.take() {
                let _ = writer.join();
            }
        }
    }

    /// Drain connections after the accept loop and event pump have stopped.
    pub(super) fn shutdown(&self) {
        let mut conn_threads: Vec<ConnThreads> = self
            .conn_threads
            .lock()
            .map(|mut t| t.drain().map(|(_, v)| v).collect())
            .unwrap_or_default();

        // Shut down the read half to wake idle reader threads while letting
        // replies (such as `shutdown` or an in-flight mutation's reply) drain
        // out on the write half.
        for ct in &conn_threads {
            ct.stream.shutdown(std::net::Shutdown::Read).ok();
        }

        // Wait for every reader thread (and every in-flight dispatch) to exit.
        for ct in &mut conn_threads {
            if let Some(reader) = ct.reader.take() {
                let _ = reader.join();
            }
        }

        // Drop remaining `Conn.tx` senders so writer threads drain and exit.
        if let Ok(mut conns) = self.conns.lock() {
            conns.clear();
        }

        // Give writer threads a brief window to flush queued replies, then
        // force-close any slow/blocked sockets before joining writers.
        let deadline = std::time::Instant::now() + Duration::from_millis(50);
        while conn_threads
            .iter()
            .any(|ct| !ct.writer_done.load(Ordering::Acquire))
            && std::time::Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(2));
        }
        for ct in &conn_threads {
            if !ct.writer_done.load(Ordering::Acquire) {
                ct.stream.shutdown(std::net::Shutdown::Both).ok();
            }
        }
        for ct in &mut conn_threads {
            if let Some(writer) = ct.writer.take() {
                let _ = writer.join();
            }
        }
    }
}

pub(super) fn spawn_connection(inner: &Arc<ServerInner>, stream: UnixStream) -> io::Result<()> {
    let connections = &inner.connections;
    connections.prune_finished_threads();
    let id = connections.next_id.fetch_add(1, Ordering::Relaxed);
    let read_stream = stream.try_clone()?;
    let shared_stream = Arc::new(stream);
    let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(OUT_QUEUE);
    connections
        .conns
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(
            id,
            Conn {
                tx: tx.clone(),
                stream: Arc::clone(&shared_stream),
                topics: HashSet::new(),
            },
        );

    let writer_done = Arc::new(AtomicBool::new(false));
    let writer_done_flag = Arc::clone(&writer_done);
    // Writer: owns the sending half, so a blocked client blocks only this
    // thread until the queue is full (then the connection is dropped).
    let writer = match thread::Builder::new()
        .name(format!("avdsp-ipc-w{id}"))
        .spawn(move || {
            let mut stream = read_stream;
            while let Ok(bytes) = rx.recv() {
                if stream.write_all(&bytes).is_err() {
                    break;
                }
                let _ = stream.flush();
            }
            let _ = stream.shutdown(std::net::Shutdown::Both);
            writer_done_flag.store(true, Ordering::Release);
        }) {
        Ok(handle) => handle,
        Err(err) => {
            connections
                .conns
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&id);
            return Err(err);
        }
    };

    let read_side = match shared_stream.try_clone() {
        Ok(s) => s,
        Err(err) => {
            connections
                .conns
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&id);
            drop(tx);
            let _ = shared_stream.shutdown(std::net::Shutdown::Both);
            let _ = writer.join();
            return Err(io::Error::new(err.kind(), err));
        }
    };
    let reader_done = Arc::new(AtomicBool::new(false));
    let reader_done_flag = Arc::clone(&reader_done);
    let reader_inner = Arc::clone(inner);
    let reader = match thread::Builder::new()
        .name(format!("avdsp-ipc-r{id}"))
        .spawn(move || {
            serve_connection(&reader_inner, id, read_side, tx);
            reader_inner
                .connections
                .conns
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&id);
            reader_done_flag.store(true, Ordering::Release);
        }) {
        Ok(handle) => handle,
        Err(err) => {
            connections
                .conns
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&id);
            let _ = shared_stream.shutdown(std::net::Shutdown::Both);
            let _ = writer.join();
            return Err(err);
        }
    };

    connections
        .conn_threads
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(
            id,
            ConnThreads {
                stream: shared_stream,
                reader: Some(reader),
                writer: Some(writer),
                reader_done,
                writer_done,
            },
        );
    Ok(())
}

fn serve_connection(
    inner: &Arc<ServerInner>,
    id: u64,
    stream: UnixStream,
    tx: SyncSender<Vec<u8>>,
) {
    let replier = Replier {
        tx: tx.clone(),
        stream: stream.try_clone().ok().map(Arc::new),
    };
    // Dropped (and its workers joined) on every way out of this function.
    let mut slow = SlowCalls::new(Arc::clone(inner), id, replier);
    let mut reader = LineReader::new(BufReader::new(stream));
    loop {
        let bytes = match reader.read_line() {
            Ok(ReadLine::Line(bytes)) => bytes,
            Ok(ReadLine::Eof) => break,
            Ok(ReadLine::TooLong) => {
                let error = error_response(0, RpcError::PARSE, "request line exceeds 1 MiB");
                let _ = tx.try_send(error);
                break;
            }
            Err(err) => {
                log::debug!("IPC read error on connection {id}: {err}");
                break;
            }
        };
        let (request_id, call) = match parse_request(&bytes) {
            Ok(request) => request,
            Err(error) => {
                if tx.try_send(error).is_err() {
                    break;
                }
                continue;
            }
        };
        if let Some(kind) = SlowKind::of(&call) {
            slow.submit(kind, request_id, call);
            continue;
        }
        let (response, after) = handle_call(inner, id, request_id, call);
        if tx.try_send(response).is_err() {
            break;
        }
        match after {
            After::None => {}
            After::Subscribe(topics) => send_snapshots(inner, id, &topics),
            After::Shutdown => {
                // Let the reply drain before the daemon tears the socket down.
                thread::sleep(Duration::from_millis(20));
                inner.service.shutdown_flag().request();
                break;
            }
        }
    }
}

/// Sends a worker's reply on its connection. A full or closed queue closes
/// the connection, as on the reader thread.
#[derive(Clone)]
pub(super) struct Replier {
    tx: SyncSender<Vec<u8>>,
    stream: Option<Arc<UnixStream>>,
}

impl Replier {
    /// False when the reply could not be queued (the connection is gone).
    pub(super) fn send(&self, bytes: Vec<u8>) -> bool {
        if self.tx.try_send(bytes).is_ok() {
            return true;
        }
        if let Some(stream) = &self.stream {
            stream.shutdown(std::net::Shutdown::Both).ok();
        }
        false
    }
}

enum ReadLine {
    Line(Vec<u8>),
    Eof,
    TooLong,
}

struct LineReader {
    reader: BufReader<UnixStream>,
    buffer: Vec<u8>,
}

impl LineReader {
    fn new(reader: BufReader<UnixStream>) -> Self {
        Self {
            reader,
            buffer: Vec::with_capacity(4096),
        }
    }

    fn read_line(&mut self) -> io::Result<ReadLine> {
        self.buffer.clear();
        loop {
            let available = self.reader.fill_buf()?;
            if available.is_empty() {
                return Ok(if self.buffer.is_empty() {
                    ReadLine::Eof
                } else {
                    ReadLine::Line(std::mem::take(&mut self.buffer))
                });
            }
            if let Some(position) = available.iter().position(|byte| *byte == b'\n') {
                if self.buffer.len() + position > MAX_LINE {
                    self.reader.consume(position + 1);
                    return Ok(ReadLine::TooLong);
                }
                self.buffer.extend_from_slice(&available[..position]);
                self.reader.consume(position + 1);
                let mut line = std::mem::take(&mut self.buffer);
                if line.last() == Some(&b'\r') {
                    line.pop();
                }
                return Ok(ReadLine::Line(line));
            }
            let len = available.len();
            if self.buffer.len() + len > MAX_LINE {
                self.reader.consume(len);
                return Ok(ReadLine::TooLong);
            }
            self.buffer.extend_from_slice(available);
            self.reader.consume(len);
        }
    }
}
