//! Fixed-delay stereo playout for the packaged Linux codecs. Only the worker
//! thread touches the codec context. Construct and drop on a control thread.

mod native;
#[cfg(test)]
mod tests;

use rtrb::{Consumer, Producer, RingBuffer};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const DEFAULT_PERIOD: usize = 2048;
// Reserve a full preroll even at the longest delay (64 kbps MP3, 4096 frames).
const BACKLOG_BLOCKS: usize = 64;
const BLOCK: usize = 256;
const CAPACITY: usize = 16384;
const OFFLINE_TIMEOUT: Duration = Duration::from_secs(2);

fn latency_frames(kind: i32, kbps: u32, period: usize) -> Result<usize, String> {
    if !(1..=4096).contains(&period) {
        return Err("Worker period must be 1 through 4096 frames".into());
    }
    // Maximum input needed before the corresponding output becomes available.
    // The MP3 bit reservoir can hold more frames at lower rates.
    let pending = match (kind, kbps) {
        (1, _) => 3072,
        (2, 64) => 8145,
        (2, 96) => 6993,
        (2, 128 | 160) => 5841,
        (2, 192..) => 4689,
        (3, _) => 1761,
        (4, _) => 3776,
        _ => return Err("Invalid worker codec or bitrate".into()),
    };
    // Keep at least two callbacks for a delayed wake followed by a
    // catch-up period. Small buffers still get 512 frames for scheduling.
    Ok((pending - 1 + period.max(512) + period).next_multiple_of(BLOCK))
}

// Pin the same trusted library and entry points for the probe and all streams.
fn api() -> &'static Result<Arc<native::Api>, String> {
    static API: OnceLock<Result<Arc<native::Api>, String>> = OnceLock::new();
    API.get_or_init(|| native::Api::load().map(Arc::new))
}

/// Probe the installed library and its entry points once on the control side.
pub fn available() -> bool {
    api().is_ok()
}

#[derive(Clone, Copy)]
struct Input {
    generation: u64,
    pcm: [f32; BLOCK * 2],
}

struct Frame {
    generation: u64,
    stereo: [f32; 2],
}

struct Shared {
    // Zero requests shutdown. Faults from an obsolete generation are harmless.
    generation: AtomicU64,
    fault: AtomicU64,
    offline: AtomicBool,
    work_pending: AtomicBool,
}

trait Codec {
    fn push(&mut self, input: &[f32; BLOCK * 2], output: &mut [f32]) -> i32;
}

pub struct Worker {
    shared: Arc<Shared>,
    handle: Option<JoinHandle<()>>,
    input: Producer<Input>,
    output: Consumer<Frame>,
    progress: mpsc::Receiver<()>,
    offline: bool,
    latency: usize,
    backlog: VecDeque<Input>,
    pending: Box<Input>,
    filled: usize,
    silence: usize,
    failed: bool,
}

impl Worker {
    /// Kinds 1 through 4 select AAC, MP3, MP2 and Ogg Vorbis respectively.
    pub fn new(kind: i32, kbps: u32) -> Result<Self, String> {
        Self::with_period(kind, kbps, DEFAULT_PERIOD)
    }

    /// Budget one callback period (1 through 4096 stereo frames) for playout.
    pub fn with_period(kind: i32, kbps: u32, period: usize) -> Result<Self, String> {
        if kbps == 0 || kbps > i32::MAX as u32 {
            return Err("Invalid worker codec or bitrate".into());
        }
        let latency = latency_frames(kind, kbps, period)?;
        let api = api().clone()?;
        Self::start(latency, move || api.open(kind, kbps as i32))
    }

    fn start<C: Codec>(
        latency: usize,
        open: impl Fn() -> Result<C, String> + Send + 'static,
    ) -> Result<Self, String> {
        let pending = Box::new(Input {
            generation: 1,
            pcm: [0.; BLOCK * 2],
        });
        // Leave room for a previous generation in flight and touch the input
        // pages here, before the first audio callback writes to them.
        let (mut input, mut rx) = RingBuffer::new(2 * BACKLOG_BLOCKS);
        for _ in 0..input.slots() {
            let _ = input.push(*pending);
        }
        let mut backlog = VecDeque::with_capacity(BACKLOG_BLOCKS);
        backlog.resize(BACKLOG_BLOCKS, *pending);
        backlog.clear();
        rx.read_chunk(rx.slots()).unwrap().commit_all();
        let (mut tx, output) = RingBuffer::new(2 * CAPACITY);
        let shared = Arc::new(Shared {
            generation: AtomicU64::new(1),
            fault: AtomicU64::new(0),
            offline: AtomicBool::new(false),
            work_pending: AtomicBool::new(false),
        });
        let state = shared.clone();
        let (ready, init) = mpsc::sync_channel(1);
        let (notify, progress) = mpsc::sync_channel(1);
        let handle = thread::Builder::new()
            .name("live-codec".into())
            .spawn(move || {
                let codec = match open() {
                    Ok(codec) => codec,
                    Err(error) => {
                        let _ = ready.send(Err(error));
                        return;
                    }
                };
                let mut output = vec![0.; CAPACITY * 2];
                if ready.send(Ok(())).is_err() {
                    return;
                }
                let mut codec = Some(codec);
                let mut generation = 1;
                loop {
                    // Sample the generation after popping so a packet published
                    // during reset cannot be discarded against an older snapshot.
                    let packet = rx.pop();
                    let requested = state.generation.load(Ordering::Acquire);
                    if requested == 0 {
                        break;
                    }
                    if generation != requested {
                        generation = requested;
                        drop(codec.take());
                        codec = open().ok();
                        if codec.is_none() {
                            state.fault.store(generation, Ordering::Release);
                            if state.offline.load(Ordering::Acquire) {
                                let _ = notify.try_send(());
                            }
                        }
                    }
                    let Ok(packet) = packet else {
                        // A publication racing this empty check either forces
                        // another pop or leaves an unpark token for us.
                        if !state.work_pending.swap(false, Ordering::Acquire) {
                            thread::park();
                        }
                        continue;
                    };
                    if packet.generation == generation
                        && generation == state.generation.load(Ordering::Acquire)
                        && let Some(stream) = codec.as_mut()
                        && !decode(stream, &packet, &mut output, &mut tx, &state)
                    {
                        codec = None;
                        state.fault.store(generation, Ordering::Release);
                    }
                    if state.offline.load(Ordering::Acquire) {
                        let _ = notify.try_send(());
                    }
                }
            })
            .map_err(|e| e.to_string())?;
        if let Err(error) = init
            .recv()
            .unwrap_or_else(|_| Err("Codec worker stopped during startup".into()))
        {
            let _ = handle.join();
            return Err(error);
        }
        Ok(Self {
            shared,
            handle: Some(handle),
            input,
            output,
            progress,
            offline: false,
            latency,
            backlog,
            pending,
            filled: 0,
            silence: latency,
            failed: false,
        })
    }

    pub fn latency_frames(&self) -> usize {
        self.latency
    }

    /// Opt in only on file renderers that can run ahead of wall time.
    pub fn set_offline(&mut self) {
        self.offline = true;
        self.shared.offline.store(true, Ordering::Release);
    }

    /// Drop the partial packet and queued output. A concurrent publication
    /// still carries its old generation. Wake the worker to reopen immediately.
    pub fn reset(&mut self) {
        self.pending.generation = self.pending.generation.wrapping_add(1).max(1);
        self.shared
            .generation
            .store(self.pending.generation, Ordering::Release);
        self.wake();
        self.filled = 0;
        self.backlog.clear();
        self.silence = self.latency;
        self.failed = false;
        let queued = self.output.slots();
        if let Ok(chunk) = self.output.read_chunk(queued) {
            chunk.commit_all();
        }
    }

    fn faulted(&self) -> bool {
        self.input.is_abandoned()
            || self.shared.fault.load(Ordering::Acquire) == self.pending.generation
    }

    fn try_io<T>(&mut self, mut attempt: impl FnMut(&mut Self) -> Option<T>) -> Option<T> {
        let result = attempt(self);
        if result.is_some() || !self.offline {
            return result;
        }
        let deadline = Instant::now() + OFFLINE_TIMEOUT;
        while !self.faulted() {
            let remaining = deadline.checked_duration_since(Instant::now())?;
            self.progress.recv_timeout(remaining).ok()?;
            if let Some(result) = attempt(self) {
                return Some(result);
            }
        }
        None
    }

    fn wake(&self) {
        // Publish every batch, waking immediately on the first one. The
        // worker rechecks the queue after acquiring a coalesced notification.
        if !self.shared.work_pending.swap(true, Ordering::Release) {
            self.handle.as_ref().unwrap().thread().unpark();
        }
    }

    // Rapid seeks can leave the physical input queue full of stale packets.
    // Keep up to one preroll locally while the worker discards them. Reset
    // can always clear this storage without touching the consumer's cursor.
    fn flush_backlog(&mut self) {
        let before = self.backlog.len();
        while let Some(packet) = self.backlog.front() {
            if self.input.push(*packet).is_err() {
                break;
            }
            self.backlog.pop_front();
        }
        if self.backlog.len() < before {
            self.wake();
        }
    }

    fn enqueue(&mut self) -> Option<()> {
        if self.backlog.is_empty() && self.try_io(|s| s.input.push(*s.pending).ok()).is_some() {
            self.wake();
        } else {
            if self.offline || self.backlog.len() == self.backlog.capacity() {
                return None;
            }
            self.backlog.push_back(*self.pending);
            self.flush_backlog();
        }
        Some(())
    }

    fn read_output(&mut self, left: &mut [f64], right: &mut [f64]) -> Option<usize> {
        let stale = |f: &Frame| f.generation != self.pending.generation;
        if stale(self.output.peek().ok()?) {
            // Only a prefix can race the reset drain. Skip it across both
            // ring slices and recheck for a concurrent current publication.
            let chunk = self.output.read_chunk(self.output.slots()).ok()?;
            let (a, b) = chunk.as_slices();
            let skip = a.partition_point(stale) + b.partition_point(stale);
            chunk.commit(skip);
            self.output.peek().ok()?;
        }
        let n = left.len().min(self.output.cached_slots());
        let chunk = self.output.read_chunk(n).ok()?;
        let (a, b) = chunk.as_slices();
        for ((l, r), frame) in left.iter_mut().zip(right).zip(a.iter().chain(b)) {
            *l = frame.stereo[0].into();
            *r = frame.stereo[1].into();
        }
        chunk.commit_all();
        Some(n)
    }

    fn play(&mut self, left: &mut [f64], right: &mut [f64]) -> Option<()> {
        let mut pos = self.silence.min(left.len());
        self.silence -= pos;
        left[..pos].fill(0.);
        right[..pos].fill(0.);
        while pos < left.len() {
            pos += self.try_io(|s| s.read_output(&mut left[pos..], &mut right[pos..]))?;
        }
        Some(())
    }

    fn render(&mut self, left: &mut [f64], right: &mut [f64]) -> Option<()> {
        self.flush_backlog();
        let mut pos = 0;
        while pos < left.len() {
            let n = (BLOCK - self.filled).min(left.len() - pos);
            let end = pos + n;
            let pcm = &mut self.pending.pcm[self.filled * 2..];
            for ((&l, &r), pair) in left[pos..end]
                .iter()
                .zip(&right[pos..end])
                .zip(pcm.as_chunks_mut::<2>().0)
            {
                if !l.is_finite() || !r.is_finite() {
                    return None;
                }
                pair[0] = l.clamp(-1., 1.) as f32;
                pair[1] = r.clamp(-1., 1.) as f32;
            }
            self.filled += n;
            if self.filled == BLOCK {
                // The packet becomes available exactly at its final frame.
                // Earlier output must meet its deadline without that input.
                self.play(&mut left[pos..end - 1], &mut right[pos..end - 1])?;
                pos = end - 1;
                self.enqueue()?;
                self.filled = 0;
            }
            self.play(&mut left[pos..end], &mut right[pos..end])?;
            pos = end;
        }
        Some(())
    }

    /// Live calls never wait. A missed deadline, invalid sample or backend
    /// failure mutes the entire block and all following blocks until reset.
    pub fn process(&mut self, left: &mut [f64], right: &mut [f64]) -> bool {
        self.failed = self.failed
            || left.len() != right.len()
            || self.faulted()
            || self.render(left, right).is_none()
            || self.faulted();
        if self.failed {
            left.fill(0.);
            right.fill(0.);
        }
        !self.failed
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.shared.generation.store(0, Ordering::Release);
        // Codec teardown or reopen may consume the thread unpark token.
        // Leave a durable wake for the empty-queue check as well.
        self.shared.work_pending.store(true, Ordering::Release);
        if let Some(handle) = self.handle.take() {
            handle.thread().unpark();
            let _ = handle.join();
        }
    }
}

fn decode(
    codec: &mut impl Codec,
    input: &Input,
    scratch: &mut [f32],
    output: &mut Producer<Frame>,
    shared: &Shared,
) -> bool {
    let frames = codec.push(&input.pcm, scratch);
    if input.generation != shared.generation.load(Ordering::Acquire) {
        return true;
    }
    if !(0..=CAPACITY as i32).contains(&frames) {
        return false;
    }
    let pcm = &scratch[..frames as usize * 2];
    if !pcm.iter().all(|s| s.is_finite()) {
        return false;
    }
    let Ok(chunk) = output.write_chunk_uninit(frames as usize) else {
        return false;
    };
    chunk.fill_from_iter(pcm.as_chunks::<2>().0.iter().map(|&stereo| Frame {
        generation: input.generation,
        stereo,
    }));
    true
}
