//! A test tap on the bytes handed to the DAC: with `AUDIVANE_WIN_TAP` set
//! to a file path, the audio thread copies every period it writes (the
//! exact wire bytes) into a ring, and a writer thread appends them to the
//! file. Used to check that Direct is bit-perfect at the DAC. Periods of
//! silence written with the silent flag are not tapped.
//!
//! The audio thread never blocks on it: a full ring drops the period and
//! counts it ([`WireTap::dropped`]).

use rtrb::{Producer, RingBuffer};
use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

/// The environment variable naming the tap file.
pub const TAP_ENV: &str = "AUDIVANE_WIN_TAP";

const RING_BYTES: usize = 32 << 20;

/// The audio thread's end of the tap.
pub struct WireTap {
    prod: Producer<u8>,
    counters: Arc<TapCounters>,
}

#[derive(Default)]
struct TapCounters {
    dropped: AtomicU64,
    bytes: AtomicU64,
    stop: AtomicBool,
}

/// The writer thread; stops (after writing what is queued) on drop.
pub struct TapWriter {
    counters: Arc<TapCounters>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for TapWriter {
    fn drop(&mut self) {
        self.counters.stop.store(true, Ordering::Release);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        let dropped = self.counters.dropped.load(Ordering::Relaxed);
        log::info!(
            "wire tap: {} bytes written, {dropped} periods dropped",
            self.counters.bytes.load(Ordering::Relaxed)
        );
    }
}

impl WireTap {
    /// A tap to the file `AUDIVANE_WIN_TAP` names, when it is set.
    pub fn from_env() -> Option<(Self, TapWriter)> {
        let path = std::env::var_os(TAP_ENV)?;
        let mut file = match std::fs::File::create(&path) {
            Ok(f) => std::io::BufWriter::new(f),
            Err(e) => {
                log::warn!("wire tap: cannot create {}: {e}", path.to_string_lossy());
                return None;
            }
        };
        let (prod, mut cons) = RingBuffer::<u8>::new(RING_BYTES);
        let counters = Arc::new(TapCounters::default());
        let c = Arc::clone(&counters);
        let thread = std::thread::Builder::new()
            .name("audivane-wire-tap".into())
            .spawn(move || {
                loop {
                    let stop = c.stop.load(Ordering::Acquire);
                    let n = cons.slots();
                    if n > 0
                        && let Ok(chunk) = cons.read_chunk(n)
                    {
                        let (a, b) = chunk.as_slices();
                        let ok = file.write_all(a).and_then(|()| file.write_all(b));
                        chunk.commit_all();
                        if let Err(e) = ok {
                            log::warn!("wire tap: write failed: {e}");
                            return;
                        }
                        c.bytes.fetch_add(n as u64, Ordering::Relaxed);
                    } else if stop {
                        let _ = file.flush();
                        return;
                    } else {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                }
            })
            .ok()?;
        log::info!(
            "wire tap: writing the DAC's bytes to {}",
            path.to_string_lossy()
        );
        Some((
            Self {
                prod,
                counters: Arc::clone(&counters),
            },
            TapWriter {
                counters,
                thread: Some(thread),
            },
        ))
    }

    /// Copy one period's bytes (audio thread: no allocation, no blocking).
    #[inline]
    pub fn push(&mut self, bytes: &[u8]) {
        match self.prod.write_chunk_uninit(bytes.len()) {
            Ok(mut chunk) => {
                let (a, b) = chunk.as_mut_slices();
                let (sa, sb) = bytes.split_at(a.len());
                for (d, s) in a.iter_mut().zip(sa) {
                    d.write(*s);
                }
                for (d, s) in b.iter_mut().zip(sb) {
                    d.write(*s);
                }
                // SAFETY: every slot was written above.
                unsafe { chunk.commit_all() };
            }
            Err(_) => {
                self.counters.dropped.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    /// Periods the ring had no room for.
    pub fn dropped(&self) -> u64 {
        self.counters.dropped.load(Ordering::Relaxed)
    }
}
