//! The separation worker: a coordinator thread (plus a split model's
//! helper threads) between two pairs of lock-free rings and the audio
//! thread.
//!
//! **In:** the audio thread copies source frames into a sample ring and
//! posts [`InMsg::Frames`] (with the epoch) after them, or
//! [`InMsg::Reset`] for a new epoch (rate, stream start, gap, overflow),
//! then unparks the coordinator. **Out:** the coordinator runs the
//! [`Pipeline`] and writes stem frames to a sample ring, each run headed by
//! an [`OutChunk`] (epoch, index of its first frame in the epoch, frames).
//! Frames of an older epoch are skipped on both sides.
//!
//! The coordinator uses normal scheduling, raised where the system allows
//! it (never real-time). A panic or an error in the model stops the
//! worker: [`Shared::failed`] is set with the reason and the audio thread
//! plays the delayed source unchanged.

use crate::pipeline::Pipeline;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Stack each stems thread gets on WASI, bytes: the wasi-threads default is
/// 2 MiB per thread in linear memory; 1 MiB matches the engine's helpers.
#[cfg(target_os = "wasi")]
const WASI_STACK_BYTES: usize = 1 << 20;

/// A named builder for the stems threads; on WASI it sets the 1 MiB stack
/// (native keeps the platform default).
pub(crate) fn thread_builder(name: String) -> std::thread::Builder {
    let b = std::thread::Builder::new().name(name);
    #[cfg(target_os = "wasi")]
    let b = b.stack_size(WASI_STACK_BYTES);
    b
}

/// Audio thread → worker control.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InMsg {
    /// `frames` interleaved stereo frames follow in the sample ring.
    Frames { frames: u32, epoch: u32 },
    /// A new stream from source index 0 of `epoch` at `rate`.
    Reset { epoch: u32, rate: u32 },
}

/// A run of stem frames in the output ring.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OutChunk {
    pub epoch: u32,
    /// Source index (within the epoch) of its first frame.
    pub start: u64,
    pub frames: u32,
}

/// State both sides read for status.
#[derive(Default)]
pub struct Shared {
    /// The newest epoch the audio thread posted.
    pub epoch: AtomicU32,
    pub failed: AtomicBool,
    pub error: Mutex<Option<String>>,
    pub stop: AtomicBool,
    /// Worker hop time, µs: p99 and max over the latest hops.
    pub hop_us_p99: AtomicU32,
    pub hop_us_max: AtomicU32,
    /// Coordinator busy time per audio second, ‰.
    pub busy_permille: AtomicU32,
    /// Output frames dropped because the ring was full.
    pub dropped: AtomicU64,
    /// The epoch and end index of the frames in the output ring
    /// ([`pack_produced`]). Output dropped on a full ring leaves a hole
    /// before it, so the audio thread checks coverage on the chunks
    /// themselves; this is for progress (tests, waits).
    pub produced: AtomicU64,
}

const END_BITS: u32 = 40;

/// `epoch` (low 24 bits) and `end` (40 bits) in one word.
pub fn pack_produced(epoch: u32, end: u64) -> u64 {
    (u64::from(epoch & 0xff_ffff) << END_BITS) | (end & ((1 << END_BITS) - 1))
}

/// The end index if `word` is for `epoch`.
pub fn produced_end(word: u64, epoch: u32) -> Option<u64> {
    ((word >> END_BITS) as u32 == epoch & 0xff_ffff).then_some(word & ((1 << END_BITS) - 1))
}

impl Shared {
    pub fn fail(&self, why: String) {
        log::error!("stems: {why}");
        if let Ok(mut e) = self.error.lock() {
            e.get_or_insert(why);
        }
        self.failed.store(true, Ordering::Release);
    }

    pub fn error(&self) -> Option<String> {
        self.error.lock().ok().and_then(|e| e.clone())
    }
}

/// Ring capacities for a worker: source frames and output records
/// (`slots` stereo pairs each).
#[derive(Clone, Copy, Debug)]
pub struct RingSizes {
    pub in_frames: usize,
    pub out_frames: usize,
    /// Stereo slots per output record: the stems in model order (later
    /// stages may append slots of their own).
    pub slots: usize,
}

/// The audio thread's ends.
pub struct RtEnds {
    pub in_samples: rtrb::Producer<f32>,
    pub in_ctl: rtrb::Producer<InMsg>,
    pub out_samples: rtrb::Consumer<f32>,
    pub out_ctl: rtrb::Consumer<OutChunk>,
    pub thread: std::thread::Thread,
    pub shared: Arc<Shared>,
    pub stems: usize,
    /// Stereo slots per output record (stem `k` in slot `k`).
    pub slots: usize,
}

/// The worker's handle on the control side: stops and joins it on drop.
pub struct Worker {
    shared: Arc<Shared>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Worker {
    /// Start a worker running `pipeline` (built off the audio thread).
    pub fn spawn(pipeline: Pipeline, sizes: RingSizes) -> Result<(Worker, RtEnds), String> {
        let (in_samples, in_rx) = rtrb::RingBuffer::<f32>::new(sizes.in_frames * 2);
        let (in_ctl, ctl_rx) = rtrb::RingBuffer::<InMsg>::new(1024);
        let (out_tx, out_samples) =
            rtrb::RingBuffer::<f32>::new(sizes.out_frames * sizes.slots * 2);
        let (chunk_tx, out_ctl) = rtrb::RingBuffer::<OutChunk>::new(4096);
        let shared = Arc::new(Shared::default());
        let s2 = shared.clone();
        let stems = pipeline.stems();
        let slots = sizes.slots;
        if stems != slots {
            return Err("ring slots and pipeline stems differ".into());
        }
        let thread = thread_builder("stems-worker".into())
            .spawn(move || {
                crate::model::ftz_daz();
                raise_priority();
                let mut w = Loop {
                    pipeline,
                    in_rx,
                    ctl_rx,
                    out_tx,
                    chunk_tx,
                    shared: s2,
                    epoch: 0,
                    out_index: 0,
                    buf: Vec::new(),
                    slots,
                    busy: Duration::ZERO,
                    audio: 0.0,
                    stats_at: Instant::now(),
                    hop_scratch: Vec::with_capacity(512),
                };
                w.run();
            })
            .map_err(|e| format!("cannot start the stems worker ({e})"))?;
        let rt = RtEnds {
            in_samples,
            in_ctl,
            out_samples,
            out_ctl,
            thread: thread.thread().clone(),
            shared: shared.clone(),
            stems,
            slots,
        };
        Ok((
            Worker {
                shared,
                thread: Some(thread),
            },
            rt,
        ))
    }

    pub fn shared(&self) -> &Arc<Shared> {
        &self.shared
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        if let Some(t) = self.thread.take() {
            t.thread().unpark();
            let _ = t.join();
        }
    }
}

struct Loop {
    pipeline: Pipeline,
    in_rx: rtrb::Consumer<f32>,
    ctl_rx: rtrb::Consumer<InMsg>,
    out_tx: rtrb::Producer<f32>,
    chunk_tx: rtrb::Producer<OutChunk>,
    shared: Arc<Shared>,
    epoch: u32,
    out_index: u64,
    buf: Vec<f32>,
    /// Stereo slots per output record.
    slots: usize,
    busy: Duration,
    audio: f64,
    stats_at: Instant,
    hop_scratch: Vec<f32>,
}

impl Loop {
    fn run(&mut self) {
        let mut src = Vec::new();
        while !self.shared.stop.load(Ordering::Acquire) {
            let Ok(msg) = self.ctl_rx.pop() else {
                std::thread::park_timeout(Duration::from_millis(20));
                continue;
            };
            match msg {
                InMsg::Reset { epoch, rate } => {
                    self.epoch = epoch;
                    self.out_index = 0;
                    self.shared
                        .produced
                        .store(pack_produced(epoch, 0), Ordering::Release);
                    if !self.shared.failed.load(Ordering::Acquire) {
                        self.pipeline.reset(rate);
                    }
                }
                InMsg::Frames { frames, epoch } => {
                    let n = frames as usize * 2;
                    src.clear();
                    if let Ok(chunk) = self.in_rx.read_chunk(n.min(self.in_rx.slots())) {
                        let (a, b) = chunk.as_slices();
                        src.extend_from_slice(a);
                        src.extend_from_slice(b);
                        chunk.commit_all();
                    }
                    let current =
                        epoch == self.epoch && epoch == self.shared.epoch.load(Ordering::Acquire);
                    if !current || self.shared.failed.load(Ordering::Acquire) {
                        // Stale (a newer epoch is queued) or stopped: drop.
                        continue;
                    }
                    self.process(&src);
                }
            }
        }
    }

    fn process(&mut self, src: &[f32]) {
        let t0 = Instant::now();
        self.buf.clear();
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.pipeline.push(src, &mut self.buf)
        }));
        match r {
            Ok(Ok(())) => {}
            Ok(Err(e)) => return self.shared.fail(format!("separation stopped: {e}")),
            Err(_) => {
                return self
                    .shared
                    .fail("separation stopped: the model panicked".into());
            }
        }
        let stride = self.slots * 2;
        let frames = self.buf.len() / stride;
        if frames > 0 {
            if self.out_tx.slots() >= frames * stride && self.chunk_tx.slots() > 0 {
                if let Ok(mut w) = self.out_tx.write_chunk_uninit(frames * stride) {
                    let (a, b) = w.as_mut_slices();
                    let (sa, sb) = self.buf.split_at(a.len());
                    for (d, s) in a.iter_mut().zip(sa) {
                        d.write(*s);
                    }
                    for (d, s) in b.iter_mut().zip(sb) {
                        d.write(*s);
                    }
                    // SAFETY: every slot of the chunk was written above.
                    unsafe { w.commit_all() };
                }
                let _ = self.chunk_tx.push(OutChunk {
                    epoch: self.epoch,
                    start: self.out_index,
                    frames: frames as u32,
                });
                self.out_index += frames as u64;
                self.shared
                    .produced
                    .store(pack_produced(self.epoch, self.out_index), Ordering::Release);
            } else {
                // The audio thread is not reading (a stall): drop, and
                // the index gap shows as missing frames.
                self.shared
                    .dropped
                    .fetch_add(frames as u64, Ordering::Relaxed);
                self.out_index += frames as u64;
            }
        }
        self.busy += t0.elapsed();
        self.audio += (src.len() / 2) as f64 / f64::from(self.pipeline.rate());
        if self.stats_at.elapsed() > Duration::from_millis(500) {
            self.publish_stats();
        }
    }

    fn publish_stats(&mut self) {
        self.stats_at = Instant::now();
        let t = &mut self.hop_scratch;
        t.clear();
        t.extend_from_slice(&self.pipeline.separator().hop_times);
        if !t.is_empty() {
            t.sort_unstable_by(f32::total_cmp);
            let p99 = t[(t.len() * 99) / 100];
            let max = t[t.len() - 1];
            self.shared
                .hop_us_p99
                .store((p99 * 1e6) as u32, Ordering::Relaxed);
            self.shared
                .hop_us_max
                .store((max * 1e6) as u32, Ordering::Relaxed);
        }
        if self.audio > 0.0 {
            let share = self.busy.as_secs_f64() / self.audio;
            self.shared
                .busy_permille
                .store((share * 1000.0) as u32, Ordering::Relaxed);
        }
        self.busy = Duration::ZERO;
        self.audio = 0.0;
    }
}

/// Raise the current (worker) thread's priority where the system allows
/// it without privileges: never real-time. WASI has no priority call, so
/// it does nothing there.
pub fn raise_priority() {
    #[cfg(target_os = "linux")]
    // SAFETY: plain syscalls on the calling thread.
    unsafe {
        let tid = libc::syscall(libc::SYS_gettid) as libc::id_t;
        // Best effort: allowed with RLIMIT_NICE or CAP_SYS_NICE only.
        let _ = libc::setpriority(libc::PRIO_PROCESS, tid, -11);
    }
    #[cfg(windows)]
    // SAFETY: plain call on the calling thread's pseudo-handle.
    unsafe {
        use windows_sys::Win32::System::Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL,
        };
        SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL);
    }
}
