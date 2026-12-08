//! A test-only feed for the software endpoints: a local socket next to the
//! daemon's control socket that plays a client's audio into either
//! endpoint, so playback can be checked end to end without the kernel
//! driver. Not part of the control protocol.
//!
//! Wire format (one stream per connection):
//!
//! 1. The client sends one line: `play <dsp|direct> <rate>\n`.
//! 2. The server answers `ok\n`, or `error <text>\n` and closes.
//! 3. The client sends interleaved little-endian `f32` frames at the
//!    endpoint's channel count (stereo), then shuts down its write side.
//! 4. The server waits for the queued frames to play out and answers
//!    `done <frames>\n`.
//!
//! The server keeps at most [`SoftWriter::target_frames`] queued, so a
//! client is paced by the DAC as a real one would be.

use crate::endpoint::{EP_DIRECT, EP_DSP};
use crate::soft::{SoftCore, SoftWriter};
use audivane_platform::transport::{self, Listener, Stream};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

/// The feed's socket next to the control socket `control`, named after it
/// (`<control stem>.feed.sock`), so daemons on different control sockets in
/// one folder get different feeds.
pub fn socket_path_for(control: &Path) -> PathBuf {
    let stem = control
        .file_stem()
        .map_or_else(|| "audivane-dsp".into(), |s| s.to_string_lossy());
    control.with_file_name(format!("{stem}.feed.sock"))
}

/// The feed's socket next to the default control socket.
pub fn socket_path() -> PathBuf {
    socket_path_for(&audivane_platform::paths::default_socket_path())
}

/// The running feed server; stops on drop.
pub struct FeedServer {
    stop: Arc<AtomicBool>,
    path: PathBuf,
    thread: Option<JoinHandle<()>>,
}

impl Drop for FeedServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        let _ = std::fs::remove_file(&self.path);
    }
}

impl FeedServer {
    /// Serve `core` on `path`. A stale socket file is replaced; one another
    /// feed still listens on is an error.
    pub fn start(core: Arc<SoftCore>, path: &Path) -> io::Result<Self> {
        if transport::is_socket(path) {
            if Stream::connect(path).is_ok() {
                return Err(io::Error::new(
                    io::ErrorKind::AddrInUse,
                    format!("another feed listens on {}", path.display()),
                ));
            }
            let _ = std::fs::remove_file(path);
        }
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let listener = Listener::bind(path)?;
        transport::restrict_socket(path)?;
        listener.set_nonblocking(true)?;
        let stop = Arc::new(AtomicBool::new(false));
        let s = Arc::clone(&stop);
        let thread = std::thread::Builder::new()
            .name("audivane-soft-feed".into())
            .spawn(move || accept_loop(listener, core, s))?;
        log::info!("soft endpoint feed on {}", path.display());
        Ok(Self {
            stop,
            path: path.to_path_buf(),
            thread: Some(thread),
        })
    }
}

fn accept_loop(listener: Listener, core: Arc<SoftCore>, stop: Arc<AtomicBool>) {
    while !stop.load(Ordering::Acquire) {
        match listener.accept() {
            Ok((stream, _)) => {
                let core = Arc::clone(&core);
                let stop = Arc::clone(&stop);
                let _ = std::thread::Builder::new()
                    .name("audivane-soft-client".into())
                    .spawn(move || {
                        if let Err(e) = serve(stream, &core, &stop) {
                            log::warn!("soft endpoint feed: {e}");
                        }
                    });
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => {
                log::warn!("soft endpoint feed: accept failed: {e}");
                std::thread::sleep(Duration::from_millis(200));
            }
        }
    }
}

/// Parse a `play <dsp|direct> <rate>` line.
pub fn parse_play(line: &str) -> Result<(usize, u32), String> {
    let mut it = line.split_whitespace();
    if it.next() != Some("play") {
        return Err("expected `play <dsp|direct> <rate>`".into());
    }
    let ep = match it.next() {
        Some("dsp") => EP_DSP,
        Some("direct") => EP_DIRECT,
        other => return Err(format!("unknown endpoint {other:?}")),
    };
    let rate: u32 = it
        .next()
        .and_then(|r| r.parse().ok())
        .filter(|&r| (8_000..=768_000).contains(&r))
        .ok_or("rate must be 8000 to 768000 Hz")?;
    Ok((ep, rate))
}

fn serve(stream: Stream, core: &Arc<SoftCore>, stop: &AtomicBool) -> io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(30)))?;
    let mut out = stream.try_clone()?;
    let mut reader = BufReader::with_capacity(1 << 16, stream);
    let mut line = String::new();
    if reader.read_line(&mut line)? == 0 {
        // A probe (or a client that gave up): nothing to answer.
        return Ok(());
    }
    let (ep, rate) = match parse_play(&line) {
        Ok(v) => v,
        Err(e) => return writeln!(out, "error {e}"),
    };
    let Some(mut w) = core.writer(ep) else {
        return writeln!(out, "error the endpoint has another client");
    };
    if !w.begin(rate, Duration::from_secs(10)) {
        return writeln!(out, "error the previous stream did not play out");
    }
    writeln!(out, "ok")?;
    let frames = pump(&mut reader, &mut w, core.channels() as usize, rate, stop);
    w.end();
    w.drain(Duration::from_secs(30));
    drop(w);
    match frames {
        Ok(n) => writeln!(out, "done {n}"),
        Err(e) => writeln!(out, "error {e}"),
    }
}

fn pump(
    reader: &mut impl Read,
    w: &mut SoftWriter,
    channels: usize,
    rate: u32,
    stop: &AtomicBool,
) -> io::Result<u64> {
    let frame_bytes = 4 * channels;
    let mut bytes = vec![0u8; 8192 * frame_bytes];
    let mut have = 0usize;
    let mut samples: Vec<f32> = Vec::with_capacity(8192 * channels);
    let target = w.target_frames(rate);
    let mut total = 0u64;
    let stopped = || stop.load(Ordering::Acquire);
    loop {
        let n = reader.read(&mut bytes[have..])?;
        if n == 0 {
            return Ok(total);
        }
        have += n;
        let whole = have / frame_bytes * frame_bytes;
        samples.clear();
        samples.extend(
            bytes[..whole]
                .as_chunks::<4>()
                .0
                .iter()
                .map(|b| f32::from_le_bytes(*b)),
        );
        total += w.write_paced(&samples, target, &stopped) as u64;
        bytes.copy_within(whole..have, 0);
        have -= whole;
        if stopped() {
            return Ok(total);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_feed_is_named_after_its_control_socket() {
        let dir = Path::new("/run/x");
        assert_eq!(
            socket_path_for(&dir.join("a.sock")),
            dir.join("a.feed.sock")
        );
        assert_ne!(
            socket_path_for(&dir.join("a.sock")),
            socket_path_for(&dir.join("b.sock"))
        );
    }

    #[test]
    fn a_live_feed_is_not_replaced_and_a_stale_one_is() {
        let dir = std::env::temp_dir().join(format!("avfeed-{}", std::process::id()));
        let path = dir.join("t.feed.sock");
        let core = SoftCore::new(2);
        let first = FeedServer::start(Arc::clone(&core), &path).expect("first feed");
        let second = FeedServer::start(Arc::clone(&core), &path);
        assert_eq!(
            second.err().map(|e| e.kind()),
            Some(io::ErrorKind::AddrInUse)
        );
        // The first still answers.
        let mut s = Stream::connect(&path).expect("first feed still listens");
        s.write_all(b"bogus\n").unwrap();
        let mut line = String::new();
        BufReader::new(s).read_line(&mut line).unwrap();
        assert!(line.starts_with("error"), "{line}");
        // A socket nobody listens on is replaced.
        drop(first);
        let stale = Listener::bind(&path).expect("stale socket");
        drop(stale);
        let third = FeedServer::start(core, &path).expect("stale socket replaced");
        drop(third);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
