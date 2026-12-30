//! The browser output ring: a fixed-layout single-producer, single-consumer
//! ring of interleaved `f32` frames in shared wasm memory.
//!
//! The Rust audio thread is the producer; the JavaScript AudioWorklet (see
//! `app/src/api/engine/worklet.js`) is the consumer. The worklet receives the
//! shared `WebAssembly.Memory` buffer and the header byte offset once
//! (`audio_open`), reads the capacity, channels, payload offset and state
//! words from this header, and never calls wasm, blocks, locks or allocates.
//!
//! # Header: 32 u32 words (128 bytes) at `header_ptr`
//!
//! All header access from JS and Rust uses atomics (`Atomics.load`/`store`/`add`
//! and `AtomicU32`). `header_ptr` and the payload offset are byte offsets in
//! the shared memory buffer.
//!
//! | Word | Name | Writer | Meaning |
//! |---|---|---|---|
//! | 0 | `MAGIC` | init | `0x41554456` (`"AUDV"`), set last when the ring is created; cleared by `shutdown()` before dealloc |
//! | 1 | `CAP` | init | Capacity in frames, a power of two, `>= 2` (production `>= 4096`) |
//! | 2 | `CHANNELS` | init | Channels per frame: 1 (mono, duplicated to stereo by the worklet) or 2 |
//! | 3 | `RATE` | init | Sample rate in Hz: the context rate the ring is open at |
//! | 4 | `WRITE` | producer | Free-running u32 count of frames written (wraps at 2^32) |
//! | 5 | `READ` | worklet | Free-running u32 count of frames consumed (wraps at 2^32) |
//! | 6 | `STATE` | both | Park/notify word. The worklet adds 1 and notifies after every `process()` (including idle, priming, stopped and short-read calls) and the producer adds 1 and notifies on start, stop-reset and abort. `memory.atomic.wait32` parks on it |
//! | 7 | `DATA_OFFSET` | init | Byte offset from `header_ptr` to the interleaved f32 payload (`128`, 16-byte aligned) |
//! | 8 | `UNDERRUNS_LO` | worklet | Low 32 bits of the worklet underrun count for this stream (short reads after the first copied quantum) |
//! | 9 | `UNDERRUNS_HI` | worklet | High 32 bits of word 8; incremented on carry, reset with word 8 by the producer on stop-reset and open |
//! | 10 | `PLAYED_LO` | worklet | Low 32 bits of frames consumed (played) by the worklet for this stream |
//! | 11 | `PLAYED_HI` | worklet | High 32 bits of word 10; incremented on carry, reset with word 10 by the producer on stop-reset and open |
//! | 12 | `STOP` | producer | 1 once the stream is closed (`audio_close`) or an open attempt failed; the worklet does one final state bump, writes `STOP_ACK`, latches `ok = false`, drops its views, outputs silence and returns false. Never cleared |
//! | 13 | `LEAD` | init | Lead in frames this ring was opened with (informational for the worklet; the producer enforces it) |
//! | 14 | `PERIOD` | init | Write period in frames (informational; the producer writes exactly one period per `write`) |
//! | 15 | `ACTIVE` | producer | 0 idle (worklet outputs silence, does not consume or count underruns) or 1 playing (`start()` sets 1, `stop_reset()` sets 0) |
//! | 16 | `QUANTUM` | init | Worklet quantum in frames (`128`, the browser render quantum) |
//! | 17 | `STARTED` | worklet | Set to 1 on the first `process()` after the ring magic and generation are valid (the worklet is attached and running) |
//! | 18 | `UNDERRUNS_TOTAL` | worklet | u32 lifetime total underruns of this open (accumulates across streams, never reset by stop-reset) |
//! | 19 | `STOP_ACK` | worklet | Set to 1 once, after the final `STATE` add/notify, when the worklet sees `STOP`. `shutdown()` waits (bounded) for this word, not for a `STATE` change, then clears `MAGIC` before dealloc |
//! | 20 | `GEN` | init | Nonzero open generation, unique for every ring allocation; the worklet captures it at construction and rejects any other generation every quantum |
//! | 21 | `EPOCH` | producer | Stream epoch; incremented by `stop_reset()`. The worklet captures it at quantum start and re-checks it (with `ACTIVE`, `MAGIC` and `GEN`) before committing `READ`, `PLAYED`, underruns or `PRIMED` |
//! | 22 | `PRIMED` | both | Producer clears it on open and stop-reset; the worklet sets it to 1 after the first copied quantum of a stream. Short reads before that are priming silence, not underruns |
//! | 23 | `WAITERS` | producer | 1 while the producer is parked in `memory_atomic_wait32` on `STATE` (cleared on exit); the worklet only calls `Atomics.notify` on `STATE` when nonzero, and stop paths always notify |
//! | 24..31 | reserved | nobody | Zero; available for later words without moving the payload (which stays at byte 128) |
//!
//! # Payload
//!
//! `CAP * CHANNELS` interleaved `f32` samples starting at
//! `header_ptr + DATA_OFFSET`. Frame `n` (a free-running count from 0) lives
//! at slot `(n & (CAP - 1)) * CHANNELS`. The producer converts left-justified
//! i32 samples with [`audivane_dsp_core::output::bypass::i32_to_f32`]; the
//! device is declared S24, which f32 carries exactly. The worklet copies one
//! quantum (128 frames) per `process()` when `fill >= 128`, advancing
//! `READ` and `PLAYED` and setting `PRIMED`; otherwise it outputs zeros for
//! the quantum, counts one underrun (only while `ACTIVE` and `PRIMED`), and
//! leaves `READ`/`PLAYED` alone.
//!
//! The ring is a flat allocation of `128 + CAP * CHANNELS * 4` bytes. The
//! payload offset is relative to the header so the same layout works in wasm
//! linear memory and in native tests.

use std::alloc::{Layout, alloc_zeroed, dealloc};
use std::ptr::NonNull;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};

/// Header word count (and header size: 32 u32 = 128 bytes).
pub const HEADER_WORDS: usize = 32;
/// Header size in bytes; the payload starts here.
pub const HEADER_BYTES: usize = HEADER_WORDS * 4;
/// The ring magic, word 0.
pub const MAGIC: u32 = 0x4155_4456;
/// Worklet render quantum in frames, word 16 and the unit of `worklet_process`.
pub const QUANTUM_FRAMES: usize = 128;

pub const H_MAGIC: usize = 0;
pub const H_CAP: usize = 1;
pub const H_CHANNELS: usize = 2;
pub const H_RATE: usize = 3;
pub const H_WRITE: usize = 4;
pub const H_READ: usize = 5;
pub const H_STATE: usize = 6;
pub const H_DATA_OFFSET: usize = 7;
pub const H_UNDERRUNS_LO: usize = 8;
pub const H_UNDERRUNS_HI: usize = 9;
pub const H_PLAYED_LO: usize = 10;
pub const H_PLAYED_HI: usize = 11;
pub const H_STOP: usize = 12;
pub const H_LEAD: usize = 13;
pub const H_PERIOD: usize = 14;
pub const H_ACTIVE: usize = 15;
pub const H_QUANTUM: usize = 16;
pub const H_STARTED: usize = 17;
pub const H_UNDERRUNS_TOTAL: usize = 18;
pub const H_STOP_ACK: usize = 19;
pub const H_GEN: usize = 20;
pub const H_EPOCH: usize = 21;
pub const H_PRIMED: usize = 22;
pub const H_WAITERS: usize = 23;

/// How long `shutdown()` waits for the worklet's `STOP_ACK`.
pub const STOP_ACK_TIMEOUT: Duration = Duration::from_millis(20);

static NEXT_GEN: AtomicU32 = AtomicU32::new(1);

fn next_generation() -> u32 {
    loop {
        let generation = NEXT_GEN.fetch_add(1, Ordering::Relaxed);
        if generation != 0 {
            return generation;
        }
    }
}

/// How many timed-out ring allocations may wait for a later confirmed STOP ack
/// before further timed-out allocations are left to process exit. A timed-out
/// quantum may still be preempted past `alive()` and write STATE/STOP_ACK/READ/
/// PLAYED, so these blocks must never be deallocated on the timeout path.
const QUARANTINE_CAP: usize = 8;

struct Quarantine {
    entries: [Option<(NonNull<u8>, Layout)>; QUARANTINE_CAP],
}

// SAFETY: quarantined blocks are plain heap allocations with no thread
// affinity; access to the list is serialized by the Mutex.
unsafe impl Send for Quarantine {}

static QUARANTINE: Mutex<Quarantine> = Mutex::new(Quarantine {
    entries: [None; QUARANTINE_CAP],
});

fn quarantine_ring(base: NonNull<u8>, layout: Layout) {
    let mut guard = match QUARANTINE.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    if let Some(slot) = guard.entries.iter_mut().find(|entry| entry.is_none()) {
        *slot = Some((base, layout));
    }
    // If the list is full the block is intentionally left until process exit:
    // freeing it while a stale quantum might still write is not safe.
}

/// Free quarantined blocks after a later STOP ack confirmed no worklet is
/// still running against a timed-out ring. With no later ack they live until
/// process exit.
fn flush_quarantine() {
    let entries = {
        let mut guard = match QUARANTINE.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        std::mem::replace(&mut guard.entries, [None; QUARANTINE_CAP])
    };
    for (base, layout) in entries.into_iter().flatten() {
        // SAFETY: `base` was allocated with `layout` by `Ring::new` and was
        // just removed from the quarantine list.
        unsafe { dealloc(base.as_ptr(), layout) };
    }
}

#[cfg(test)]
fn quarantined_count() -> usize {
    let guard = match QUARANTINE.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    guard.entries.iter().filter(|entry| entry.is_some()).count()
}

/// What one simulated worklet quantum did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Quantum {
    /// The ring was closed (`STOP` set).
    Stopped,
    /// The producer was not playing (`ACTIVE == 0`); zeros, nothing consumed.
    Inactive,
    /// Fewer than a quantum was available before the stream's first copied
    /// quantum: zeros, no underrun counted, nothing consumed.
    Priming,
    /// One full quantum was copied out and consumed.
    Copied,
    /// Fewer than a quantum was available while playing after a first copied
    /// quantum: zeros and one underrun were written; nothing was consumed.
    Underrun,
}

/// Why `Ring::wait_for_space` returned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaitOutcome {
    /// `fill <= lead - period`: the producer may write one period.
    Buffer,
    /// The command predicate became true.
    Command,
    /// Neither happened within the timeout.
    Timeout,
}

/// Park on `word` while it equals `expected`, for at most `timeout_ns`
/// (negative: forever). Wakes when the worklet or producer notifies it.
#[cfg(all(target_family = "wasm", target_os = "wasi", target_feature = "atomics"))]
pub(crate) fn wait_word(word: &AtomicU32, expected: u32, timeout_ns: i64) {
    // SAFETY: `word` is a live, 4-byte aligned u32 in the shared memory.
    unsafe {
        core::arch::wasm32::memory_atomic_wait32(
            word.as_ptr().cast::<i32>(),
            expected as i32,
            timeout_ns,
        );
    }
}

/// Wake every thread parked on `word`.
#[cfg(all(target_family = "wasm", target_os = "wasi", target_feature = "atomics"))]
pub(crate) fn notify_word(word: &AtomicU32) {
    // SAFETY: `word` is a live, 4-byte aligned u32 in the shared memory.
    unsafe {
        core::arch::wasm32::memory_atomic_notify(word.as_ptr().cast::<i32>(), i32::MAX as u32);
    }
}

/// Native stand-in for `memory.atomic.wait32`: a bounded nap, polled by the
/// caller. Real browsers use the wasm arm above.
#[cfg(not(all(target_family = "wasm", target_os = "wasi", target_feature = "atomics")))]
pub(crate) fn wait_word(word: &AtomicU32, expected: u32, timeout_ns: i64) {
    if word.load(Ordering::Acquire) == expected {
        let nap = timeout_ns.clamp(1, 500_000) as u64;
        std::thread::sleep(Duration::from_nanos(nap));
    }
}

/// Native stand-in for `memory.atomic.notify`; waiters poll.
#[cfg(not(all(target_family = "wasm", target_os = "wasi", target_feature = "atomics")))]
pub(crate) fn notify_word(_word: &AtomicU32) {}

/// The producer's ring handle. It owns the flat shared-memory allocation;
/// dropping it frees the memory (after [`Ring::shutdown`] has closed the
/// stream and the host detached the worklet).
pub struct Ring {
    base: NonNull<u8>,
    layout: Layout,
    cap: u32,
    channels: u32,
    rate: u32,
    /// Effective lead in frames; grows by jitter within `max_lead`.
    lead: AtomicU32,
    /// Largest lead jitter growth may reach.
    max_lead: AtomicU32,
    period: u32,
    attached: AtomicBool,
    quarantine: AtomicBool,
}

// The ring is an SPSC shared-memory object: producer and worklet access it
// through atomics and the release/acquire write/read handshake.
unsafe impl Send for Ring {}
unsafe impl Sync for Ring {}

impl Ring {
    /// Create and initialize a ring. `cap_frames` must be a power of two;
    /// `channels` is 1 or 2; `lead_frames` should be at least `period_frames`
    /// and at most `cap_frames`.
    pub fn new(
        cap_frames: u32,
        channels: u32,
        rate: u32,
        lead_frames: u32,
        period_frames: u32,
    ) -> Result<Self, String> {
        Self::new_with_max_lead(
            cap_frames,
            channels,
            rate,
            lead_frames,
            lead_frames,
            period_frames,
        )
    }

    /// Create a ring whose lead may grow by jitter from `lead_frames` up to
    /// `max_lead_frames` (still bounded by the ring capacity).
    pub fn new_with_max_lead(
        cap_frames: u32,
        channels: u32,
        rate: u32,
        lead_frames: u32,
        max_lead_frames: u32,
        period_frames: u32,
    ) -> Result<Self, String> {
        if cap_frames < 2 || !cap_frames.is_power_of_two() {
            return Err(format!(
                "ring capacity {cap_frames} frames is not a power of two >= 2"
            ));
        }
        if !(1..=2).contains(&channels) {
            return Err(format!(
                "ring channels {channels}: the browser output is mono or stereo"
            ));
        }
        if rate == 0 {
            return Err("ring rate is 0".into());
        }
        if period_frames == 0 {
            return Err("ring period is 0 frames".into());
        }
        if lead_frames == 0 {
            return Err("ring lead is 0 frames".into());
        }
        let samples = (cap_frames as usize)
            .checked_mul(channels as usize)
            .ok_or_else(|| "ring size overflow".to_string())?;
        let payload_bytes = samples
            .checked_mul(std::mem::size_of::<f32>())
            .ok_or_else(|| "ring size overflow".to_string())?;
        let total = HEADER_BYTES
            .checked_add(payload_bytes)
            .ok_or_else(|| "ring size overflow".to_string())?;
        let layout = Layout::from_size_align(total, 16).map_err(|e| e.to_string())?;
        // SAFETY: layout has non-zero size.
        let raw = unsafe { alloc_zeroed(layout) };
        let base = NonNull::new(raw)
            .ok_or_else(|| format!("cannot allocate {total} bytes for the audio ring"))?;
        let ring = Self {
            base,
            layout,
            cap: cap_frames,
            channels,
            rate,
            lead: AtomicU32::new(lead_frames),
            max_lead: AtomicU32::new(max_lead_frames.max(lead_frames).min(cap_frames)),
            period: period_frames,
            attached: AtomicBool::new(false),
            quarantine: AtomicBool::new(false),
        };
        let generation = next_generation();
        ring.word(H_CAP).store(cap_frames, Ordering::Relaxed);
        ring.word(H_CHANNELS).store(channels, Ordering::Relaxed);
        ring.word(H_RATE).store(rate, Ordering::Relaxed);
        ring.word(H_WRITE).store(0, Ordering::Relaxed);
        ring.word(H_READ).store(0, Ordering::Relaxed);
        ring.word(H_STATE).store(0, Ordering::Relaxed);
        ring.word(H_DATA_OFFSET)
            .store(HEADER_BYTES as u32, Ordering::Relaxed);
        ring.word(H_UNDERRUNS_LO).store(0, Ordering::Relaxed);
        ring.word(H_UNDERRUNS_HI).store(0, Ordering::Relaxed);
        ring.word(H_PLAYED_LO).store(0, Ordering::Relaxed);
        ring.word(H_PLAYED_HI).store(0, Ordering::Relaxed);
        ring.word(H_STOP).store(0, Ordering::Relaxed);
        ring.word(H_LEAD).store(lead_frames, Ordering::Relaxed);
        ring.word(H_PERIOD).store(period_frames, Ordering::Relaxed);
        ring.word(H_ACTIVE).store(0, Ordering::Relaxed);
        ring.word(H_QUANTUM)
            .store(QUANTUM_FRAMES as u32, Ordering::Relaxed);
        ring.word(H_STARTED).store(0, Ordering::Relaxed);
        ring.word(H_UNDERRUNS_TOTAL).store(0, Ordering::Relaxed);
        ring.word(H_STOP_ACK).store(0, Ordering::Relaxed);
        ring.word(H_GEN).store(generation, Ordering::Relaxed);
        ring.word(H_EPOCH).store(0, Ordering::Relaxed);
        ring.word(H_PRIMED).store(0, Ordering::Relaxed);
        ring.word(H_WAITERS).store(0, Ordering::Relaxed);
        // Publish the fully initialized header to any thread that attaches.
        ring.word(H_MAGIC).store(MAGIC, Ordering::Release);
        Ok(ring)
    }

    /// Header address as a wasm linear-memory offset (or a native pointer in
    /// tests).
    pub fn header_ptr(&self) -> usize {
        self.base.as_ptr() as usize
    }

    /// Mark the host as attached to this ring (`audio_open` succeeded).
    pub fn mark_attached(&self) {
        self.attached.store(true, Ordering::Release);
    }

    fn word(&self, idx: usize) -> &AtomicU32 {
        debug_assert!(idx < HEADER_WORDS);
        // SAFETY: the header is 16-byte aligned, 128 bytes long, and lives
        // as long as `self`; AtomicU32 has u32 layout.
        unsafe { &*(self.base.as_ptr().add(idx * 4) as *const AtomicU32) }
    }

    fn payload(&self) -> *mut f32 {
        // SAFETY: HEADER_BYTES < layout size and base is 16-byte aligned.
        unsafe { self.base.as_ptr().add(HEADER_BYTES) as *mut f32 }
    }

    pub fn cap(&self) -> u32 {
        self.cap
    }

    /// This ring's unique nonzero open generation.
    pub fn generation(&self) -> u32 {
        self.word(H_GEN).load(Ordering::Acquire)
    }

    pub fn channels(&self) -> u32 {
        self.channels
    }

    pub fn rate(&self) -> u32 {
        self.rate
    }

    /// The effective lead in frames (grown by jitter on repeated underruns
    /// within the mode's bound).
    pub fn lead(&self) -> u32 {
        self.lead.load(Ordering::Acquire)
    }

    /// Raise the effective lead by up to `step` frames, bounded by the
    /// ring's configured maximum and capacity. Returns the effective lead.
    pub fn grow_lead(&self, step: u32) -> u32 {
        let ceil = self
            .max_lead
            .load(Ordering::Acquire)
            .min(self.cap)
            .max(self.lead.load(Ordering::Acquire));
        loop {
            let current = self.lead.load(Ordering::Acquire);
            let next = current.saturating_add(step).min(ceil);
            if next == current {
                return current;
            }
            if self
                .lead
                .compare_exchange(current, next, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                self.word(H_LEAD).store(next, Ordering::Relaxed);
                return next;
            }
        }
    }

    pub fn period(&self) -> u32 {
        self.period
    }

    /// Frames written and not consumed yet.
    pub fn fill(&self) -> u32 {
        let write = self.word(H_WRITE).load(Ordering::Acquire);
        let read = self.word(H_READ).load(Ordering::Acquire);
        write.wrapping_sub(read)
    }

    pub fn write_frames(&self) -> u32 {
        self.word(H_WRITE).load(Ordering::Acquire)
    }

    pub fn played_frames(&self) -> u64 {
        let lo = self.word(H_PLAYED_LO).load(Ordering::Acquire);
        let hi = self.word(H_PLAYED_HI).load(Ordering::Acquire);
        (u64::from(hi) << 32) | u64::from(lo)
    }

    /// Frames written minus frames played (the DAC reading's delay).
    pub fn delay_frames(&self) -> i64 {
        let written = self.write_frames();
        let played_lo = self.played_frames() as u32;
        // Queue depth is always far below 2^31; the wrapping difference is
        // correct even after the u32 write counter wraps.
        i64::from(written.wrapping_sub(played_lo) as i32)
    }

    /// Underruns counted by the worklet on this stream (words 8/9).
    pub fn underruns(&self) -> u64 {
        let lo = self.word(H_UNDERRUNS_LO).load(Ordering::Acquire);
        let hi = self.word(H_UNDERRUNS_HI).load(Ordering::Acquire);
        (u64::from(hi) << 32) | u64::from(lo)
    }

    /// Lifetime underruns of this open (word 18).
    pub fn total_underruns(&self) -> u32 {
        self.word(H_UNDERRUNS_TOTAL).load(Ordering::Acquire)
    }

    pub fn active(&self) -> bool {
        self.word(H_ACTIVE).load(Ordering::Acquire) != 0
    }

    pub fn stopped(&self) -> bool {
        self.word(H_STOP).load(Ordering::Acquire) != 0
    }

    pub fn state(&self) -> u32 {
        self.word(H_STATE).load(Ordering::Acquire)
    }

    fn bump_state(&self) {
        let state = self.word(H_STATE);
        state.fetch_add(1, Ordering::Release);
        notify_word(state);
    }

    /// Begin playing: the worklet starts consuming the ring.
    pub fn start(&self) {
        self.word(H_ACTIVE).store(1, Ordering::Release);
        self.bump_state();
    }

    /// Stop and drop queued frames: the next `start` begins a fresh stream.
    ///
    /// The producer quiesces the worklet first (clears `ACTIVE` and waits
    /// for one `process()` tick, at most 20 ms) so resetting the shared
    /// counters cannot race an in-flight quantum.
    pub fn stop_reset(&self) {
        self.word(H_ACTIVE).store(0, Ordering::Release);
        self.word(H_EPOCH).fetch_add(1, Ordering::AcqRel);
        self.bump_state();
        let state = self.word(H_STATE);
        let after = state.load(Ordering::Acquire);
        let deadline = Instant::now() + Duration::from_millis(20);
        loop {
            if self.word(H_STATE).load(Ordering::Acquire) != after {
                break;
            }
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let ns = deadline
                .saturating_duration_since(now)
                .as_nanos()
                .min(i64::MAX as u128) as i64;
            let waiters = self.word(H_WAITERS);
            waiters.store(1, Ordering::SeqCst);
            if state.load(Ordering::SeqCst) == after {
                wait_word(state, after, ns);
            }
            waiters.store(0, Ordering::Release);
        }
        // A preempted quantum from the old epoch is rejected by the worklet's
        // epoch/active re-check, so it cannot store stale counters here.
        self.word(H_WRITE).store(0, Ordering::Release);
        self.word(H_READ).store(0, Ordering::Release);
        self.word(H_PLAYED_LO).store(0, Ordering::Release);
        self.word(H_PLAYED_HI).store(0, Ordering::Release);
        self.word(H_UNDERRUNS_LO).store(0, Ordering::Release);
        self.word(H_UNDERRUNS_HI).store(0, Ordering::Release);
        self.word(H_PRIMED).store(0, Ordering::Release);
    }

    fn wait_stop_ack(&self, timeout: Duration) -> bool {
        let ack = self.word(H_STOP_ACK);
        if ack.load(Ordering::Acquire) != 0 {
            return true;
        }
        let deadline = Instant::now() + timeout;
        loop {
            if ack.load(Ordering::Acquire) != 0 {
                return true;
            }
            let now = Instant::now();
            if now >= deadline {
                return ack.load(Ordering::Acquire) != 0;
            }
            let ns = deadline
                .saturating_duration_since(now)
                .as_nanos()
                .min(i64::MAX as u128) as i64;
            wait_word(ack, 0, ns);
        }
    }

    /// Close the stream: set STOP, wait (bounded) for the worklet's STOP ack,
    /// hand the header to the host's `audio_close`, then clear MAGIC so a
    /// late or reused worklet can never touch a freed or reallocated ring.
    /// Idempotent.
    pub fn shutdown(&self) {
        let first_stop = self.word(H_STOP).swap(1, Ordering::AcqRel) == 0;
        self.word(H_ACTIVE).store(0, Ordering::Release);
        let attached = self.attached.swap(false, Ordering::AcqRel);
        if attached {
            if first_stop {
                self.bump_state();
            }
            let acked = self.wait_stop_ack(STOP_ACK_TIMEOUT);
            if acked {
                flush_quarantine();
            } else if self.word(H_STARTED).load(Ordering::Acquire) != 0 {
                // A started worklet may have passed alive() before MAGIC was
                // cleared. Keep the allocation mapped instead of freeing it
                // under that in-flight quantum; Drop moves it to quarantine.
                self.quarantine.store(true, Ordering::Release);
            }
            crate::host::close(self.header_ptr());
        }
        self.word(H_MAGIC).store(0, Ordering::Release);
    }

    /// Abort a failed open with a live header: set STOP, wake/await the
    /// worklet if it already started, ask the host to detach the node (it may
    /// have attached after a timeout), and clear MAGIC before the ring drops.
    pub fn abort_open(&self) {
        self.word(H_ACTIVE).store(0, Ordering::Release);
        if self.word(H_STOP).swap(1, Ordering::AcqRel) == 0 {
            self.bump_state();
        }
        if self.word(H_STARTED).load(Ordering::Acquire) != 0 {
            let acked = self.wait_stop_ack(STOP_ACK_TIMEOUT);
            if acked {
                flush_quarantine();
            } else if self.word(H_STARTED).load(Ordering::Acquire) != 0 {
                // Same quarantine rule as shutdown: a timed-out started
                // worklet could still commit writes into this allocation.
                self.quarantine.store(true, Ordering::Release);
            }
        }
        crate::host::close(self.header_ptr());
        self.word(H_MAGIC).store(0, Ordering::Release);
    }

    /// Write interleaved `f32` frames (one period in production). Takes at
    /// most `cap - fill` frames; returns an error if they do not fit.
    pub fn write_f32(&self, samples: &[f32]) -> Result<(), String> {
        let ch = self.channels as usize;
        if samples.is_empty() || !samples.len().is_multiple_of(ch) {
            return Err(format!(
                "ring write of {} samples is not whole {ch}-channel frames",
                samples.len()
            ));
        }
        let frames = samples.len() / ch;
        let write = self.word(H_WRITE).load(Ordering::Acquire);
        let read = self.word(H_READ).load(Ordering::Acquire);
        let fill = write.wrapping_sub(read);
        if fill > self.cap || frames > (self.cap - fill) as usize {
            return Err(format!(
                "ring overflow: fill {fill}, write {frames}, capacity {}",
                self.cap
            ));
        }
        let mask = (self.cap - 1) as usize;
        let payload = self.payload();
        for frame in 0..frames {
            let slot = (((write as usize).wrapping_add(frame)) & mask) * ch;
            let src = &samples[frame * ch..frame * ch + ch];
            for (c, &sample) in src.iter().enumerate() {
                // SAFETY: slot is within the payload allocation and the
                // producer owns these unpublished slots.
                unsafe { payload.add(slot + c).write(sample) };
            }
        }
        self.word(H_WRITE)
            .store(write.wrapping_add(frames as u32), Ordering::Release);
        Ok(())
    }

    /// Write one period of silence.
    pub fn write_silence(&self) -> Result<(), String> {
        let frames = self.period as usize;
        let ch = self.channels as usize;
        let write = self.word(H_WRITE).load(Ordering::Acquire);
        let read = self.word(H_READ).load(Ordering::Acquire);
        let fill = write.wrapping_sub(read);
        if fill > self.cap || frames > (self.cap - fill) as usize {
            return Err(format!(
                "ring overflow: fill {fill}, write {frames}, capacity {}",
                self.cap
            ));
        }
        let mask = (self.cap - 1) as usize;
        let payload = self.payload();
        for frame in 0..frames {
            let slot = (((write as usize).wrapping_add(frame)) & mask) * ch;
            for c in 0..ch {
                // SAFETY: slot is within the payload allocation.
                unsafe { payload.add(slot + c).write(0.0) };
            }
        }
        self.word(H_WRITE)
            .store(write.wrapping_add(frames as u32), Ordering::Release);
        Ok(())
    }

    /// Park on the state word until `fill <= lead - period` or `cmd_set`
    /// returns true, or the timeout expires. This is the DAC wakeup; it is
    /// allocation-free and lock-free.
    ///
    /// The wait is sliced to 2 ms so a command event (which has its own
    /// word) is noticed promptly even if the audio context is suspended and
    /// the worklet is not ticking.
    pub fn wait_for_space<C: FnMut() -> bool>(
        &self,
        mut cmd_set: C,
        timeout_ms: u32,
    ) -> WaitOutcome {
        let threshold = self.lead().saturating_sub(self.period);
        let deadline = Instant::now() + Duration::from_millis(u64::from(timeout_ms));
        loop {
            if cmd_set() {
                return WaitOutcome::Command;
            }
            let write = self.word(H_WRITE).load(Ordering::Acquire);
            let read = self.word(H_READ).load(Ordering::Acquire);
            if write.wrapping_sub(read) <= threshold {
                return WaitOutcome::Buffer;
            }
            let now = Instant::now();
            if now >= deadline {
                return WaitOutcome::Timeout;
            }
            let remaining_ns = deadline
                .saturating_duration_since(now)
                .as_nanos()
                .min(i64::MAX as u128) as i64;
            let slice_ns = remaining_ns.min(2_000_000);
            let state = self.word(H_STATE);
            let waiters = self.word(H_WAITERS);
            // Arm WAITERS with SeqCst before sampling STATE (SeqCst) so a
            // StoreLoad reorder cannot hide a worklet quantum that bumps STATE
            // right before checking WAITERS.
            waiters.store(1, Ordering::SeqCst);
            let observed = state.load(Ordering::SeqCst);
            let write = self.word(H_WRITE).load(Ordering::Acquire);
            let read = self.word(H_READ).load(Ordering::Acquire);
            if write.wrapping_sub(read) <= threshold || cmd_set() {
                waiters.store(0, Ordering::Release);
                continue;
            }
            wait_word(state, observed, slice_ns);
            waiters.store(0, Ordering::Release);
        }
    }

    /// Simulate one worklet `process()` quantum on this ring: the native
    /// mirror of `app/src/api/engine/worklet.js`, used by the fake host and
    /// tests. The worklet quantum is always 128 frames.
    pub fn worklet_process(&self, out_l: &mut [f32], out_r: &mut [f32]) -> Quantum {
        // SAFETY: header_ptr points to this live ring's header.
        unsafe { worklet_process_at(self.header_ptr(), out_l, out_r) }
    }
}

impl Drop for Ring {
    fn drop(&mut self) {
        self.shutdown();
        if self.quarantine.load(Ordering::Acquire) {
            quarantine_ring(self.base, self.layout);
        } else {
            // SAFETY: `base` was allocated with `self.layout`.
            unsafe { dealloc(self.base.as_ptr(), self.layout) };
        }
    }
}

unsafe fn header_word(header_ptr: usize, idx: usize) -> &'static AtomicU32 {
    // SAFETY: caller passes a live ring header; idx < HEADER_WORDS.
    unsafe { &*((header_ptr as *const u8).add(idx * 4) as *const AtomicU32) }
}

/// Read whether the header's `STOP` word is set (for the native fake host).
pub(crate) unsafe fn header_stop_set(header_ptr: usize) -> bool {
    // SAFETY: caller passes a live ring header.
    unsafe { header_word(header_ptr, H_STOP) }.load(Ordering::Acquire) != 0
}

/// Read the header's `GEN` word (the native fake host mirror of the main
/// thread reading GEN from the SAB at `audio_open`).
pub(crate) unsafe fn header_generation(header_ptr: usize) -> u32 {
    // SAFETY: caller passes a live ring header.
    unsafe { header_word(header_ptr, H_GEN) }.load(Ordering::Acquire)
}

/// Native mirror of the AudioWorklet processor's persistent state: it captures
/// the open generation at construction and latches `ok = false` after STOP or
/// a magic/generation mismatch, after which it never touches the SAB again.
pub(crate) struct NativeWorklet {
    header_ptr: usize,
    generation: u32,
    ok: bool,
}

impl NativeWorklet {
    /// Attach to the ring header like the JS worklet constructor, which
    /// receives the expected generation from the main thread at `audio_open`
    /// and rejects a mismatch with sticky `ok = false` without SAB writes.
    pub(crate) fn attach(header_ptr: usize, expected_gen: u32) -> Self {
        // SAFETY: caller passes a header; if it is invalid the checks below
        // still read mapped memory owned by the caller's ring.
        let ok = unsafe {
            let magic = header_word(header_ptr, H_MAGIC).load(Ordering::Acquire);
            let generation = header_word(header_ptr, H_GEN).load(Ordering::Acquire);
            let cap = header_word(header_ptr, H_CAP).load(Ordering::Relaxed);
            let ch = header_word(header_ptr, H_CHANNELS).load(Ordering::Relaxed);
            let data_offset =
                header_word(header_ptr, H_DATA_OFFSET).load(Ordering::Relaxed) as usize;
            magic == MAGIC
                && expected_gen != 0
                && generation == expected_gen
                && cap >= 2
                && cap.is_power_of_two()
                && (1..=2).contains(&ch)
                && data_offset >= HEADER_BYTES
                && data_offset.is_multiple_of(4)
        };
        Self {
            header_ptr,
            generation: expected_gen,
            ok,
        }
    }

    /// One `process()` call. Returns `Stopped` and latches `ok = false` once
    /// STOP is acknowledged or the magic/generation no longer matches.
    pub(crate) fn process(&mut self, out_l: &mut [f32], out_r: &mut [f32]) -> Quantum {
        let n = out_l.len().min(out_r.len());
        if !self.ok {
            out_l[..n].fill(0.0);
            out_r[..n].fill(0.0);
            return Quantum::Stopped;
        }
        // SAFETY: header_ptr was live at attach and the ring outlives this
        // native worklet in tests/fake host; generation + magic are rechecked.
        let outcome =
            unsafe { worklet_process_captured(self.header_ptr, self.generation, out_l, out_r) };
        if outcome == Quantum::Stopped {
            self.ok = false;
            self.header_ptr = 0;
        }
        outcome
    }
}

/// The native mirror of the AudioWorklet `process()`. `out_l` and `out_r`
/// are one render quantum (128 frames in a browser). No allocation, no lock,
/// no waiting; all shared state is atomic.
///
/// # Safety
/// `header_ptr` must point to a live [`Ring`] header for the duration of the
/// call, and no producer may free it concurrently.
pub(crate) unsafe fn worklet_process_at(
    header_ptr: usize,
    out_l: &mut [f32],
    out_r: &mut [f32],
) -> Quantum {
    // SAFETY: pointer validity is the function's contract.
    let generation = unsafe { header_word(header_ptr, H_GEN) }.load(Ordering::Acquire);
    unsafe { worklet_process_captured(header_ptr, generation, out_l, out_r) }
}

/// One quantum with the generation captured at worklet construction.
///
/// # Safety
/// Same contract as [`worklet_process_at`].
unsafe fn worklet_process_captured(
    header_ptr: usize,
    expected_gen: u32,
    out_l: &mut [f32],
    out_r: &mut [f32],
) -> Quantum {
    let n = out_l.len().min(out_r.len());
    let zero = |l: &mut [f32], r: &mut [f32]| {
        l[..n].fill(0.0);
        r[..n].fill(0.0);
    };
    let still_open = || {
        // SAFETY: pointer validity is the function's contract.
        let magic = unsafe { header_word(header_ptr, H_MAGIC) }.load(Ordering::Acquire);
        // SAFETY: as above.
        let generation = unsafe { header_word(header_ptr, H_GEN) }.load(Ordering::Acquire);
        magic == MAGIC && expected_gen != 0 && generation == expected_gen
    };
    if !still_open() {
        zero(out_l, out_r);
        return Quantum::Stopped;
    }
    // SAFETY: as above.
    let state = unsafe { header_word(header_ptr, H_STATE) };
    let finish = || {
        state.fetch_add(1, Ordering::SeqCst);
        // SAFETY: as above.
        if unsafe { header_word(header_ptr, H_WAITERS) }.load(Ordering::SeqCst) != 0 {
            notify_word(state);
        }
    };
    let stop_final = || {
        state.fetch_add(1, Ordering::Release);
        notify_word(state);
        // SAFETY: as above.
        let ack = unsafe { header_word(header_ptr, H_STOP_ACK) };
        ack.store(1, Ordering::Release);
        notify_word(ack);
    };
    // SAFETY: as above.
    let stop = unsafe { header_word(header_ptr, H_STOP) }.load(Ordering::Acquire);
    if stop != 0 {
        stop_final();
        zero(out_l, out_r);
        return Quantum::Stopped;
    }
    // SAFETY: as above.
    let started = unsafe { header_word(header_ptr, H_STARTED) };
    if started.load(Ordering::Relaxed) == 0 {
        started.store(1, Ordering::Relaxed);
    }
    // SAFETY: as above.
    let epoch = unsafe { header_word(header_ptr, H_EPOCH) }.load(Ordering::Acquire);
    // SAFETY: as above.
    let active = unsafe { header_word(header_ptr, H_ACTIVE) }.load(Ordering::Acquire);
    if active == 0 {
        zero(out_l, out_r);
        finish();
        return Quantum::Inactive;
    }
    // SAFETY: as above.
    let write = unsafe { header_word(header_ptr, H_WRITE) }.load(Ordering::Acquire);
    // SAFETY: as above.
    let read_word = unsafe { header_word(header_ptr, H_READ) };
    let read = read_word.load(Ordering::Acquire);
    // SAFETY: as above.
    let cap = unsafe { header_word(header_ptr, H_CAP) }.load(Ordering::Relaxed);
    // SAFETY: as above.
    let ch = unsafe { header_word(header_ptr, H_CHANNELS) }.load(Ordering::Relaxed);
    let avail = write.wrapping_sub(read);
    if cap >= 2
        && cap.is_power_of_two()
        && (1..=2).contains(&ch)
        && avail >= n as u32
        && avail <= cap
    {
        if !still_open() {
            zero(out_l, out_r);
            return Quantum::Stopped;
        }
        // SAFETY: as above.
        if unsafe { header_word(header_ptr, H_STOP) }.load(Ordering::Acquire) != 0 {
            stop_final();
            zero(out_l, out_r);
            return Quantum::Stopped;
        }
        let epoch_now = unsafe { header_word(header_ptr, H_EPOCH) }.load(Ordering::Acquire);
        let active_now = unsafe { header_word(header_ptr, H_ACTIVE) }.load(Ordering::Acquire);
        if epoch_now != epoch || active_now == 0 {
            zero(out_l, out_r);
            finish();
            return Quantum::Inactive;
        }
        // SAFETY: as above; data_offset is within the allocation.
        let data_offset =
            unsafe { header_word(header_ptr, H_DATA_OFFSET) }.load(Ordering::Relaxed) as usize;
        // SAFETY: header_ptr is a live ring allocation and data_offset is
        // its initialized payload offset.
        let payload = unsafe { (header_ptr as *const u8).add(data_offset) as *const f32 };
        let mask = (cap - 1) as usize;
        let ch = ch as usize;
        for i in 0..n {
            let slot = (((read as usize).wrapping_add(i)) & mask) * ch;
            // SAFETY: `slot` is within cap * ch samples; payload is published
            // by the producer's release store to H_WRITE above.
            let s = unsafe { *payload.add(slot) };
            if ch == 1 {
                out_l[i] = s;
                out_r[i] = s;
            } else {
                out_l[i] = s;
                // SAFETY: ch == 2, slot + 1 is within the payload.
                out_r[i] = unsafe { *payload.add(slot + 1) };
            }
        }
        // Re-check the header (including generation and stream epoch) right
        // before committing READ so a preempted quantum cannot corrupt a
        // stop-reset or a newly opened ring at the same address.
        if !still_open() {
            zero(out_l, out_r);
            return Quantum::Stopped;
        }
        // SAFETY: as above.
        if unsafe { header_word(header_ptr, H_STOP) }.load(Ordering::Acquire) != 0 {
            stop_final();
            zero(out_l, out_r);
            return Quantum::Stopped;
        }
        let epoch_now = unsafe { header_word(header_ptr, H_EPOCH) }.load(Ordering::Acquire);
        let active_now = unsafe { header_word(header_ptr, H_ACTIVE) }.load(Ordering::Acquire);
        if epoch_now != epoch || active_now == 0 {
            zero(out_l, out_r);
            finish();
            return Quantum::Inactive;
        }
        let next_read = read.wrapping_add(n as u32);
        if read_word
            .compare_exchange(read, next_read, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            zero(out_l, out_r);
            finish();
            return Quantum::Inactive;
        }
        // SAFETY: as above.
        let played_lo_word = unsafe { header_word(header_ptr, H_PLAYED_LO) };
        let played = played_lo_word.load(Ordering::Relaxed);
        let new_played = played.wrapping_add(n as u32);
        played_lo_word.store(new_played, Ordering::Release);
        if new_played < played {
            // SAFETY: as above.
            unsafe { header_word(header_ptr, H_PLAYED_HI) }.fetch_add(1, Ordering::Relaxed);
        }
        // SAFETY: as above.
        let primed = unsafe { header_word(header_ptr, H_PRIMED) };
        if primed.load(Ordering::Relaxed) == 0 {
            primed.store(1, Ordering::Release);
        }
        finish();
        Quantum::Copied
    } else {
        zero(out_l, out_r);
        if !still_open() {
            return Quantum::Stopped;
        }
        // SAFETY: as above.
        if unsafe { header_word(header_ptr, H_STOP) }.load(Ordering::Acquire) != 0 {
            stop_final();
            return Quantum::Stopped;
        }
        let epoch_now = unsafe { header_word(header_ptr, H_EPOCH) }.load(Ordering::Acquire);
        let active_now = unsafe { header_word(header_ptr, H_ACTIVE) }.load(Ordering::Acquire);
        if epoch_now != epoch || active_now == 0 {
            finish();
            return Quantum::Inactive;
        }
        // SAFETY: as above.
        let primed = unsafe { header_word(header_ptr, H_PRIMED) }.load(Ordering::Acquire) != 0;
        if primed {
            // SAFETY: as above.
            let underruns_lo = unsafe { header_word(header_ptr, H_UNDERRUNS_LO) };
            let lo = underruns_lo.load(Ordering::Relaxed);
            let new_lo = lo.wrapping_add(1);
            underruns_lo.store(new_lo, Ordering::Release);
            if new_lo == 0 {
                // SAFETY: as above.
                unsafe { header_word(header_ptr, H_UNDERRUNS_HI) }.fetch_add(1, Ordering::Relaxed);
            }
            // SAFETY: as above.
            unsafe { header_word(header_ptr, H_UNDERRUNS_TOTAL) }.fetch_add(1, Ordering::Relaxed);
        }
        finish();
        if primed {
            Quantum::Underrun
        } else {
            Quantum::Priming
        }
    }
}

#[cfg(test)]
mod tests;
