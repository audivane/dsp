//! Newline-delimited JSON IPC over a local socket (AF_UNIX on Linux and
//! Windows, through `audivane_platform::transport`).
//!
//! One JSON object per line (`protocol::ipc`). Requests carry an `id`; replies
//! echo it. A connection that sends `subscribe` also receives `Event` lines.
//!
//! The server is deliberately std-only: a small non-blocking accept loop, one
//! reader thread and one writer thread per connection, and one event pump at
//! 30 Hz. A client that stops reading is dropped rather than allowed to block
//! the daemon.

mod connection;
mod events;
mod request;
mod slow_calls;

use self::connection::{Connections, spawn_connection};
use self::events::event_loop;
use crate::control::service::Service;
use audivane_platform::paths;
use audivane_platform::transport::{self, Listener as UnixListener, Stream as UnixStream};
use audivane_protocol::ipc::Response;
use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

/// Longest accepted request line (including the newline).
pub const MAX_LINE: usize = 1024 * 1024;
/// Event pump frequency.
pub const EVENT_HZ: u64 = 30;

/// Where the daemon listens, checked against the socket path length limit.
pub fn socket_path(explicit: Option<&Path>) -> Result<PathBuf, String> {
    check_path(paths::socket_path(explicit))
}

fn check_path(path: PathBuf) -> Result<PathBuf, String> {
    // sun_path is 108 bytes on Linux and Windows, including the trailing NUL.
    if path.as_os_str().len() > 107 {
        return Err(format!(
            "socket path is too long ({} bytes, max 107): {}",
            path.as_os_str().len(),
            path.display()
        ));
    }
    Ok(path)
}

/// Is a daemon answering on `path`?
pub fn probe(path: &Path) -> bool {
    let Ok(mut stream) = UnixStream::connect(path) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_millis(300)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(300)));
    if stream
        .write_all(br#"{"id":0,"method":"status"}"#)
        .and_then(|()| stream.write_all(b"\n"))
        .is_err()
    {
        return false;
    }
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    if reader.read_line(&mut line).is_err() {
        return false;
    }
    match serde_json::from_str::<Response>(line.trim()) {
        Ok(response) => response.id == 0,
        Err(_) => false,
    }
}

struct ServerInner {
    service: Arc<Service>,
    connections: Connections,
    running: AtomicBool,
}

impl ServerInner {
    fn new(service: Arc<Service>) -> Self {
        Self {
            service,
            connections: Connections::new(),
            running: AtomicBool::new(true),
        }
    }
}

/// A running IPC server.
pub struct IpcServer {
    inner: Arc<ServerInner>,
    path: PathBuf,
    threads: Mutex<Vec<JoinHandle<()>>>,
}

impl IpcServer {
    /// Bind `path` and start serving. Fails when another live daemon answers
    /// on the socket; a stale socket file is removed.
    pub fn serve(service: Arc<Service>, path: PathBuf) -> io::Result<Arc<Self>> {
        prepare_socket(&path)?;
        let listener = UnixListener::bind(&path)?;
        if let Err(err) = transport::restrict_socket(&path) {
            remove_socket(&path);
            return Err(err);
        }
        listener.set_nonblocking(true)?;

        let inner = Arc::new(ServerInner::new(service));

        let accept_inner = Arc::clone(&inner);
        let accept = thread::Builder::new()
            .name("avdsp-ipc-accept".into())
            .spawn(move || accept_loop(listener, accept_inner))?;

        let pump_inner = Arc::clone(&inner);
        let pump = thread::Builder::new()
            .name("avdsp-ipc-events".into())
            .spawn(move || event_loop(pump_inner))?;

        Ok(Arc::new(Self {
            inner,
            path,
            threads: Mutex::new(vec![accept, pump]),
        }))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Stop accepting, wait for active dispatches and queued replies to finish,
    /// close every connection, and remove the socket file.
    pub fn shutdown(&self) {
        if !self.inner.running.swap(false, Ordering::SeqCst) {
            return;
        }
        self.inner.service.begin_shutdown();

        // Wait for accept and event threads first so no new connections or
        // event broadcasts can start while we tear down existing ones.
        let threads = self
            .threads
            .lock()
            .map(|mut t| std::mem::take(&mut *t))
            .unwrap_or_default();
        for thread in threads {
            let _ = thread.join();
        }

        self.inner.connections.shutdown();

        remove_socket(&self.path);
    }
}

impl Drop for IpcServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn remove_socket(path: &Path) {
    if transport::is_socket(path)
        && let Err(err) = fs::remove_file(path)
    {
        log::warn!("cannot remove socket {}: {err}", path.display());
    }
}

fn prepare_socket(path: &Path) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
        // Windows: our own folder admits only this user (and SYSTEM), which
        // is what limits who may connect. A folder named by `--socket` is
        // left as it is.
        if audivane_platform::paths::default_socket_path().parent() == Some(parent)
            && let Err(err) = transport::restrict_dir_to_owner(parent)
        {
            log::warn!("cannot restrict {} to this user: {err}", parent.display());
        }
    }
    match fs::symlink_metadata(path) {
        Ok(_) => {
            if !transport::is_socket(path) {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!("{} exists and is not a socket", path.display()),
                ));
            }
            if probe(path) {
                return Err(io::Error::new(
                    io::ErrorKind::AddrInUse,
                    format!(
                        "another audivane-dsp daemon is already listening on {}",
                        path.display()
                    ),
                ));
            }
            fs::remove_file(path)?;
            log::debug!("removed stale socket {}", path.display());
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    Ok(())
}

fn accept_loop(listener: UnixListener, inner: Arc<ServerInner>) {
    while inner.running.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((stream, _addr)) => {
                if !inner.running.load(Ordering::SeqCst) {
                    let _ = stream.shutdown(std::net::Shutdown::Both);
                    break;
                }
                if let Err(err) = spawn_connection(&inner, stream) {
                    log::warn!("cannot serve IPC connection: {err}");
                }
            }
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(10));
            }
            Err(err) => {
                log::warn!("accept failed: {err}");
                thread::sleep(Duration::from_millis(50));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn socket_path_checks_the_selected_path_length() {
        let max = "x".repeat(107);
        assert_eq!(socket_path(Some(Path::new(&max))), Ok(PathBuf::from(&max)));

        let too_long = "x".repeat(108);
        assert_eq!(
            socket_path(Some(Path::new(&too_long))),
            Err(format!(
                "socket path is too long (108 bytes, max 107): {too_long}"
            ))
        );
    }
}
