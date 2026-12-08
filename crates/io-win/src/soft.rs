//! Software endpoints: the [`EndpointBackend`] the driver runs on before
//! the kernel driver exists, and in tests.
//!
//! Each endpoint is a single-producer, single-consumer ring of
//! interleaved `f32` frames (preallocated, one second at 384 kHz stereo),
//! plus its format, its "a client runs" flag and its counters.
//! [`SoftCore`] holds them; the audio thread takes the consumer halves
//! ([`SoftEndpoints`]) and a client takes an endpoint's producer half
//! ([`SoftWriter`]). Both halves go back to the core when dropped, so an
//! engine restart or a new client finds them again.
//!
//! Pacing: a writer keeps at most [`SoftWriter::target_frames`] queued and
//! waits for the audio thread to consume the rest, so the client runs at
//! the DAC's real rate (as audiodg will on the driver's packet
//! notifications).
//!
//! Streams follow the driver's rule: a new stream (at any rate) waits
//! until the ring is empty (the previous stream played out), then moves
//! the endpoint's `seq`, and an exchange made with an older `seq` takes
//! nothing from it.

use crate::endpoint::{EndpointBackend, EpFormat, EpState, Exchange};
use rtrb::{Consumer, Producer, RingBuffer};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Samples per ring: one second of stereo at 384 kHz.
pub const RING_SAMPLES: usize = 2 * 384_000;

/// The rate an endpoint starts at before anything sets it.
pub const DEFAULT_RATE: u32 = 48_000;

/// An endpoint's format as one word, so a reader never sees a rate with
/// another format's `seq`: the sequence in the high 32 bits, the rate in
/// the low 32.
fn pack(seq: u64, rate: u32) -> u64 {
    (seq << 32) | u64::from(rate)
}

fn unpack(f: u64) -> (u64, u32) {
    (f >> 32, f as u32)
}

/// `f` moved to `rate` with the next sequence (wrapping in 32 bits).
fn with_rate(f: u64, rate: u32) -> u64 {
    let (seq, _) = unpack(f);
    pack((seq + 1) & 0xffff_ffff, rate)
}

struct SoftEp {
    /// Sequence and rate ([`pack`]).
    format: AtomicU64,
    running: AtomicBool,
    /// Frames consumed by the audio thread (the driver's position).
    consumed: AtomicU64,
    /// Frames written by clients.
    written: AtomicU64,
    /// QPC ns and in-flight frames of the last exchange.
    last_qpc_ns: AtomicU64,
    in_flight: AtomicI64,
    /// Exchanges made, and those that took fewer frames than wanted while
    /// a client ran.
    exchanges: AtomicU64,
    short: AtomicU64,
    prod: Mutex<Option<Producer<f32>>>,
    cons: Mutex<Option<Consumer<f32>>>,
}

impl SoftEp {
    fn new() -> Self {
        let (p, c) = RingBuffer::new(RING_SAMPLES);
        Self {
            format: AtomicU64::new(pack(1, DEFAULT_RATE)),
            running: AtomicBool::new(false),
            consumed: AtomicU64::new(0),
            written: AtomicU64::new(0),
            last_qpc_ns: AtomicU64::new(0),
            in_flight: AtomicI64::new(0),
            exchanges: AtomicU64::new(0),
            short: AtomicU64::new(0),
            prod: Mutex::new(Some(p)),
            cons: Mutex::new(Some(c)),
        }
    }
}

/// The two software endpoints (DSP, Direct).
pub struct SoftCore {
    eps: [SoftEp; 2],
    channels: u32,
}

/// Counters of one endpoint ([`SoftCore::stats`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SoftStats {
    pub rate: u32,
    pub seq: u64,
    pub running: bool,
    pub consumed: u64,
    pub written: u64,
    pub last_qpc_ns: u64,
    pub in_flight: i64,
    pub exchanges: u64,
    pub short: u64,
}

impl SoftCore {
    /// Two endpoints of `channels` channels.
    pub fn new(channels: u32) -> Arc<Self> {
        Arc::new(Self {
            eps: [SoftEp::new(), SoftEp::new()],
            channels: channels.max(1),
        })
    }

    /// The process's endpoints (stereo), shared by the engine and the
    /// test feed.
    pub fn global() -> Arc<Self> {
        static CORE: OnceLock<Arc<SoftCore>> = OnceLock::new();
        Arc::clone(CORE.get_or_init(|| SoftCore::new(2)))
    }

    pub fn channels(&self) -> u32 {
        self.channels
    }

    /// The audio thread's half: `None` while another driver holds it.
    pub fn endpoints(self: &Arc<Self>) -> Option<SoftEndpoints> {
        let mut cons: [Option<Consumer<f32>>; 2] = [None, None];
        for (i, ep) in self.eps.iter().enumerate() {
            cons[i] = ep.cons.lock().ok().and_then(|mut g| g.take());
        }
        if cons.iter().any(Option::is_none) {
            self.put_back(&mut cons);
            return None;
        }
        Some(SoftEndpoints {
            core: Arc::clone(self),
            cons,
            kept: [0; 2],
        })
    }

    fn put_back(&self, cons: &mut [Option<Consumer<f32>>; 2]) {
        for (i, c) in cons.iter_mut().enumerate() {
            if let Some(c) = c.take()
                && let Ok(mut g) = self.eps[i].cons.lock()
            {
                *g = Some(c);
            }
        }
    }

    /// A client's half of endpoint `ep`: `None` while another client
    /// holds it.
    pub fn writer(self: &Arc<Self>, ep: usize) -> Option<SoftWriter> {
        let prod = self.eps.get(ep)?.prod.lock().ok()?.take()?;
        Some(SoftWriter {
            core: Arc::clone(self),
            ep,
            prod: Some(prod),
        })
    }

    /// Set the rate of every endpoint that has no client and nothing
    /// queued (the shared format the daemon chooses).
    pub fn set_idle_rate(&self, rate: u32) {
        for ep in &self.eps {
            let idle = !ep.running.load(Ordering::Acquire)
                && ep
                    .prod
                    .lock()
                    .ok()
                    .and_then(|g| g.as_ref().map(|p| p.slots() == RING_SAMPLES))
                    .unwrap_or(false);
            if idle {
                let _ = ep
                    .format
                    .try_update(Ordering::AcqRel, Ordering::Acquire, |f| {
                        (unpack(f).1 != rate).then(|| with_rate(f, rate))
                    });
            }
        }
    }

    pub fn stats(&self, ep: usize) -> SoftStats {
        let e = &self.eps[ep];
        let (seq, rate) = unpack(e.format.load(Ordering::Acquire));
        SoftStats {
            rate,
            seq,
            running: e.running.load(Ordering::Acquire),
            consumed: e.consumed.load(Ordering::Relaxed),
            written: e.written.load(Ordering::Relaxed),
            last_qpc_ns: e.last_qpc_ns.load(Ordering::Relaxed),
            in_flight: e.in_flight.load(Ordering::Relaxed),
            exchanges: e.exchanges.load(Ordering::Relaxed),
            short: e.short.load(Ordering::Relaxed),
        }
    }
}

/// The audio thread's half of [`SoftCore`]: the ring consumers. Returned
/// to the core on drop.
pub struct SoftEndpoints {
    core: Arc<SoftCore>,
    cons: [Option<Consumer<f32>>; 2],
    /// Frames the last exchange kept per endpoint, not taken yet.
    kept: [usize; 2],
}

impl Drop for SoftEndpoints {
    fn drop(&mut self) {
        self.core.put_back(&mut self.cons);
    }
}

impl SoftEndpoints {
    fn readable(&self, ep: usize) -> usize {
        let ch = self.core.channels as usize;
        self.cons[ep]
            .as_ref()
            .map_or(0, |c| c.slots() / ch)
            .saturating_sub(self.kept[ep])
    }
}

impl EndpointBackend for SoftEndpoints {
    fn state(&self) -> [EpState; 2] {
        std::array::from_fn(|i| {
            let e = &self.core.eps[i];
            let (seq, rate) = unpack(e.format.load(Ordering::Acquire));
            EpState {
                format: EpFormat {
                    rate,
                    channels: self.core.channels,
                    seq,
                },
                running: e.running.load(Ordering::Acquire),
                readable: self.readable(i),
            }
        })
    }

    fn exchange(&mut self, x: &Exchange) -> [usize; 2] {
        let ch = self.core.channels as usize;
        let mut got = [0usize; 2];
        for (i, slot) in got.iter_mut().enumerate() {
            let e = &self.core.eps[i];
            e.last_qpc_ns.store(x.qpc_ns, Ordering::Relaxed);
            e.exchanges.fetch_add(1, Ordering::Relaxed);
            // Frames kept last time and never taken are dropped now.
            if let Some(c) = self.cons[i].as_mut()
                && self.kept[i] > 0
            {
                let n = (self.kept[i] * ch).min(c.slots());
                if let Ok(chunk) = c.read_chunk(n) {
                    chunk.commit_all();
                }
            }
            self.kept[i] = 0;
            if x.want[i] == 0 || x.seq[i] != unpack(e.format.load(Ordering::Acquire)).0 {
                e.in_flight.store(x.in_flight[i], Ordering::Relaxed);
                continue;
            }
            let n = x.want[i].min(self.readable(i));
            if n < x.want[i] && e.running.load(Ordering::Acquire) {
                e.short.fetch_add(1, Ordering::Relaxed);
            }
            if x.keep[i] {
                self.kept[i] = n;
            } else if let Some(c) = self.cons[i].as_mut()
                && let Ok(chunk) = c.read_chunk(n * ch)
            {
                chunk.commit_all();
            }
            // Kept frames are consumed and not heard yet either.
            let kept = if x.keep[i] { n as i64 } else { 0 };
            e.in_flight.store(x.in_flight[i] + kept, Ordering::Relaxed);
            e.consumed.fetch_add(n as u64, Ordering::Relaxed);
            *slot = n;
        }
        got
    }

    fn take(&mut self, ep: usize, dst: &mut [f32]) -> usize {
        let ch = self.core.channels as usize;
        let frames = self.kept[ep].min(dst.len() / ch);
        let Some(c) = self.cons[ep].as_mut() else {
            return 0;
        };
        let Ok(chunk) = c.read_chunk(frames * ch) else {
            return 0;
        };
        let (a, b) = chunk.as_slices();
        dst[..a.len()].copy_from_slice(a);
        dst[a.len()..a.len() + b.len()].copy_from_slice(b);
        chunk.commit_all();
        self.kept[ep] -= frames;
        frames
    }
}

/// A client's half of one endpoint: its ring producer, back to the core
/// on drop (with the endpoint marked not running).
pub struct SoftWriter {
    core: Arc<SoftCore>,
    ep: usize,
    prod: Option<Producer<f32>>,
}

impl Drop for SoftWriter {
    fn drop(&mut self) {
        let e = &self.core.eps[self.ep];
        e.running.store(false, Ordering::Release);
        if let Some(p) = self.prod.take()
            && let Ok(mut g) = e.prod.lock()
        {
            *g = Some(p);
        }
    }
}

impl SoftWriter {
    fn prod(&mut self) -> &mut Producer<f32> {
        self.prod.as_mut().expect("writer holds its producer")
    }

    /// Frames queued and not consumed yet.
    pub fn queued(&mut self) -> usize {
        let ch = self.core.channels as usize;
        (RING_SAMPLES - self.prod().slots()) / ch
    }

    /// What a client keeps queued at `rate`: 100 ms, at least 4096 frames,
    /// at most half the ring.
    pub fn target_frames(&self, rate: u32) -> usize {
        let ch = self.core.channels as usize;
        ((rate / 10) as usize).max(4096).min(RING_SAMPLES / ch / 2)
    }

    /// Start a stream at `rate`: wait (at most `timeout`) for the previous
    /// stream to play out, then move the endpoint to the next `seq` (and
    /// the rate). Every stream has its own `seq`, so the audio thread can
    /// tell a stream that starts from one that goes on. Returns `false`
    /// when the ring did not empty in time.
    pub fn begin(&mut self, rate: u32, timeout: Duration) -> bool {
        let until = Instant::now() + timeout;
        while self.queued() > 0 {
            if Instant::now() >= until {
                return false;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        let e = &self.core.eps[self.ep];
        let _ = e
            .format
            .try_update(Ordering::AcqRel, Ordering::Acquire, |f| {
                Some(with_rate(f, rate))
            });
        self.core.eps[self.ep]
            .running
            .store(true, Ordering::Release);
        true
    }

    /// Queue what fits of `samples` (whole frames) without waiting.
    /// Returns the frames queued.
    pub fn write(&mut self, samples: &[f32]) -> usize {
        let ch = self.core.channels as usize;
        let room = self.prod().slots() / ch;
        let frames = (samples.len() / ch).min(room);
        let Ok(mut chunk) = self.prod().write_chunk_uninit(frames * ch) else {
            return 0;
        };
        let (a, b) = chunk.as_mut_slices();
        let (sa, sb) = samples[..frames * ch].split_at(a.len());
        for (d, s) in a.iter_mut().zip(sa) {
            d.write(*s);
        }
        for (d, s) in b.iter_mut().zip(sb) {
            d.write(*s);
        }
        // SAFETY: every slot of both slices was written above.
        unsafe { chunk.commit_all() };
        self.core.eps[self.ep]
            .written
            .fetch_add(frames as u64, Ordering::Relaxed);
        frames
    }

    /// Queue all of `samples`, keeping at most `target` frames queued and
    /// waiting for the audio thread to consume the rest (paced by the
    /// DAC). Stops early when `stop` says so. Returns the frames queued.
    pub fn write_paced(
        &mut self,
        samples: &[f32],
        target: usize,
        stop: &dyn Fn() -> bool,
    ) -> usize {
        let ch = self.core.channels as usize;
        let mut done = 0;
        while done * ch < samples.len() {
            if stop() {
                break;
            }
            let room = target.saturating_sub(self.queued());
            if room == 0 {
                std::thread::sleep(Duration::from_millis(2));
                continue;
            }
            let end = (done + room).min(samples.len() / ch);
            done += self.write(&samples[done * ch..end * ch]);
        }
        done
    }

    /// The stream ends: what is queued still plays out.
    pub fn end(&mut self) {
        self.core.eps[self.ep]
            .running
            .store(false, Ordering::Release);
    }

    /// Wait (at most `timeout`) until everything queued was consumed.
    pub fn drain(&mut self, timeout: Duration) -> bool {
        let until = Instant::now() + timeout;
        while self.queued() > 0 {
            if Instant::now() >= until {
                return false;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        true
    }
}
