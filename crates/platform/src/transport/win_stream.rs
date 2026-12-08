//! AF_UNIX stream sockets on Windows with the Linux semantics the callers
//! rely on.
//!
//! Winsock does not wake a `recv` or `send` blocked on one handle when
//! another handle of the same socket calls `shutdown`; only the peer's
//! close or write shutdown does. The daemon wakes its idle reader threads
//! that way at shutdown, and the app stops its reader threads the same way.
//! So the socket runs non-blocking underneath: a blocking read or write
//! waits in `WSAPoll` for at most [`POLL`] at a time and checks the shared
//! shutdown flags between waits. Data still arrives at once (the poll
//! returns as soon as the socket is ready); [`POLL`] only bounds how long a
//! shutdown takes to be noticed. Read and write timeouts are kept here as
//! well and end a call with `WouldBlock`, as on Linux.

use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::windows::io::AsRawSocket;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use windows_sys::Win32::Networking::WinSock::{
    POLLRDNORM, POLLWRNORM, SOCKET, SOCKET_ERROR, WSAPOLLFD, WSAPoll,
};

/// Longest single wait before the shutdown flags are checked again.
const POLL: Duration = Duration::from_millis(50);

/// State shared by every clone of one connection, like the socket options
/// a Linux clone shares.
#[derive(Debug, Default)]
struct Shared {
    read_shut: AtomicBool,
    write_shut: AtomicBool,
    read_timeout: Mutex<Option<Duration>>,
    write_timeout: Mutex<Option<Duration>>,
}

#[derive(Debug)]
pub struct Stream {
    inner: uds_windows::UnixStream,
    shared: Arc<Shared>,
}

#[derive(Debug)]
pub struct Listener(uds_windows::UnixListener);

fn check_timeout(dur: Option<Duration>) -> io::Result<()> {
    if dur == Some(Duration::ZERO) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "cannot set a 0 duration timeout",
        ));
    }
    Ok(())
}

impl Stream {
    fn wrap(inner: uds_windows::UnixStream) -> io::Result<Self> {
        inner.set_nonblocking(true)?;
        Ok(Self {
            inner,
            shared: Arc::new(Shared::default()),
        })
    }

    pub fn connect<P: AsRef<Path>>(path: P) -> io::Result<Self> {
        Self::wrap(uds_windows::UnixStream::connect(path)?)
    }

    pub fn pair() -> io::Result<(Self, Self)> {
        let (a, b) = uds_windows::UnixStream::pair()?;
        Ok((Self::wrap(a)?, Self::wrap(b)?))
    }

    /// Another handle to the same connection, sharing its shutdown state and
    /// timeouts.
    pub fn try_clone(&self) -> io::Result<Self> {
        Ok(Self {
            inner: self.inner.try_clone()?,
            shared: Arc::clone(&self.shared),
        })
    }

    /// Shut down one or both halves; a read or write blocked on any clone
    /// returns (read: end of stream, write: `BrokenPipe`) within [`POLL`].
    pub fn shutdown(&self, how: Shutdown) -> io::Result<()> {
        if matches!(how, Shutdown::Read | Shutdown::Both) {
            self.shared.read_shut.store(true, Ordering::SeqCst);
        }
        if matches!(how, Shutdown::Write | Shutdown::Both) {
            self.shared.write_shut.store(true, Ordering::SeqCst);
        }
        self.inner.shutdown(how)
    }

    pub fn set_read_timeout(&self, dur: Option<Duration>) -> io::Result<()> {
        check_timeout(dur)?;
        *self
            .shared
            .read_timeout
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = dur;
        Ok(())
    }

    pub fn set_write_timeout(&self, dur: Option<Duration>) -> io::Result<()> {
        check_timeout(dur)?;
        *self
            .shared
            .write_timeout
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = dur;
        Ok(())
    }

    pub fn read_timeout(&self) -> io::Result<Option<Duration>> {
        Ok(*self
            .shared
            .read_timeout
            .lock()
            .unwrap_or_else(|e| e.into_inner()))
    }

    pub fn write_timeout(&self) -> io::Result<Option<Duration>> {
        Ok(*self
            .shared
            .write_timeout
            .lock()
            .unwrap_or_else(|e| e.into_inner()))
    }

    /// Wait until the socket may be ready for `events`, at most `wait`.
    fn wait(&self, events: i16, wait: Duration) {
        let mut fd = WSAPOLLFD {
            fd: self.inner.as_raw_socket() as SOCKET,
            events,
            revents: 0,
        };
        let ms = wait.as_millis().clamp(1, i32::MAX as u128) as i32;
        // SAFETY: one valid WSAPOLLFD for the call's duration.
        if unsafe { WSAPoll(&mut fd, 1, ms) } == SOCKET_ERROR {
            // Never spin: fall back to a short sleep.
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// Run `op` until it is done, the timeout passes, or `shut` is set.
    fn blocking<T>(
        &self,
        events: i16,
        timeout: Option<Duration>,
        shut: &AtomicBool,
        on_shut: impl Fn() -> io::Result<T>,
        mut op: impl FnMut() -> io::Result<T>,
    ) -> io::Result<T> {
        let deadline = timeout.map(|t| Instant::now() + t);
        loop {
            if shut.load(Ordering::SeqCst) {
                return on_shut();
            }
            match op() {
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                done => return done,
            }
            let wait = match deadline {
                Some(d) => {
                    let now = Instant::now();
                    if now >= d {
                        return Err(io::ErrorKind::WouldBlock.into());
                    }
                    (d - now).min(POLL)
                }
                None => POLL,
            };
            self.wait(events, wait);
        }
    }

    fn read_some(&self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let timeout = self.read_timeout()?;
        self.blocking(
            POLLRDNORM,
            timeout,
            &self.shared.read_shut,
            || Ok(0),
            || (&self.inner).read(buf),
        )
    }

    fn write_some(&self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let timeout = self.write_timeout()?;
        self.blocking(
            POLLWRNORM,
            timeout,
            &self.shared.write_shut,
            || Err(io::ErrorKind::BrokenPipe.into()),
            || (&self.inner).write(buf),
        )
    }
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.read_some(buf)
    }
}

impl Read for &Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.read_some(buf)
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.write_some(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Write for &Stream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.write_some(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Listener {
    pub fn bind<P: AsRef<Path>>(path: P) -> io::Result<Self> {
        uds_windows::UnixListener::bind(path).map(Self)
    }

    pub fn accept(&self) -> io::Result<(Stream, uds_windows::SocketAddr)> {
        let (stream, addr) = self.0.accept()?;
        Ok((Stream::wrap(stream)?, addr))
    }

    pub fn set_nonblocking(&self, nonblocking: bool) -> io::Result<()> {
        self.0.set_nonblocking(nonblocking)
    }
}
