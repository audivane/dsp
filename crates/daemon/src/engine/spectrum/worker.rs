//! The analysis thread: the published frame, the worker handle and the
//! per-tick reads of both taps.

use super::grid::{BINS_PER_OCTAVE, F_MIN_HZ, READ_FRAMES, TICK};
use super::tap::TapSample;
use super::tap_analyzer::TapAnalyzer;
use audivane_protocol::ipc::Spectrum;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Latest published frame plus a generation counter used by the IPC event
/// pump to avoid resending the same frame at 30 Hz.
pub struct SpectrumShared {
    latest: Mutex<Option<Spectrum>>,
    generation: AtomicU64,
}

impl Default for SpectrumShared {
    fn default() -> Self {
        Self::new()
    }
}

impl SpectrumShared {
    pub fn new() -> Self {
        Self {
            latest: Mutex::new(None),
            generation: AtomicU64::new(0),
        }
    }

    fn publish(&self, spectrum: Spectrum) {
        if let Ok(mut slot) = self.latest.lock() {
            *slot = Some(spectrum);
        }
        self.generation.fetch_add(1, Ordering::Release);
    }

    pub fn latest(&self) -> Option<Spectrum> {
        self.latest.lock().ok().and_then(|slot| slot.clone())
    }

    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }
}

/// Non-RT analysis worker. Owned by [`crate::engine::RealEngine`].
pub struct SpectrumWorker {
    pub(super) enabled: Arc<AtomicBool>,
    pub(super) shared: Arc<SpectrumShared>,
    pub(super) stop: Arc<AtomicBool>,
    pub(super) handle: Option<JoinHandle<()>>,
}

impl SpectrumWorker {
    pub fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::Release);
    }

    pub fn latest(&self) -> Option<Spectrum> {
        self.shared.latest()
    }

    pub fn generation(&self) -> u64 {
        self.shared.generation()
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for SpectrumWorker {
    fn drop(&mut self) {
        self.stop();
    }
}

pub(super) fn run_analyzer(
    channels: usize,
    mut pre_rx: rtrb::Consumer<TapSample>,
    mut post_rx: rtrb::Consumer<TapSample>,
    enabled: Arc<AtomicBool>,
    shared: Arc<SpectrumShared>,
    stop: Arc<AtomicBool>,
) {
    let mut analyzer = Analyzer::new(channels);
    while !stop.load(Ordering::Acquire) {
        if !enabled.load(Ordering::Acquire) {
            drain(&mut pre_rx);
            drain(&mut post_rx);
            analyzer.reset();
            thread::sleep(TICK);
            continue;
        }
        if let Some(spectrum) = analyzer.step(&mut pre_rx, &mut post_rx, Instant::now()) {
            shared.publish(spectrum);
        }
        thread::sleep(TICK);
    }
}

/// How long the pre tap's reports wait for a post one before going out
/// without it (`post` empty): a few report periods (about 90 ms each).
const POST_WAIT: Duration = Duration::from_millis(400);

/// The analysis thread's state for both taps, one [`Analyzer::step`] per
/// tick.
struct Analyzer {
    channels: usize,
    pre: TapAnalyzer,
    post: TapAnalyzer,
    scratch: Vec<TapSample>,
    /// Since when a pre report has been waiting for a post one.
    post_wait: Option<Instant>,
}

impl Analyzer {
    fn new(channels: usize) -> Self {
        Self {
            channels,
            pre: TapAnalyzer::new(channels),
            post: TapAnalyzer::new(channels),
            scratch: Vec::with_capacity(READ_FRAMES * channels),
            post_wait: None,
        }
    }

    fn reset(&mut self) {
        self.pre.reset();
        self.post.reset();
        self.post_wait = None;
    }

    /// Read both rings and return a report when the pre tap has one. It
    /// carries the post tap's report too; when the post tap has none for
    /// [`POST_WAIT`] (it cannot complete an FFT, e.g. its periods are cut
    /// by gaps), the pre report goes out with `post` empty rather than
    /// freezing the whole spectrum.
    fn step(
        &mut self,
        pre_rx: &mut rtrb::Consumer<TapSample>,
        post_rx: &mut rtrb::Consumer<TapSample>,
        now: Instant,
    ) -> Option<Spectrum> {
        read_available(pre_rx, &mut self.scratch, self.channels);
        self.pre.feed(&self.scratch);
        read_available(post_rx, &mut self.scratch, self.channels);
        self.post.feed(&self.scratch);
        if self.pre.frames() == 0 {
            return None;
        }
        let post = if self.post.frames() > 0 {
            self.post_wait = None;
            self.post.finish()
        } else {
            let since = *self.post_wait.get_or_insert(now);
            if now.duration_since(since) < POST_WAIT {
                return None;
            }
            Vec::new()
        };
        Some(Spectrum {
            f_min_hz: F_MIN_HZ,
            bins_per_octave: BINS_PER_OCTAVE,
            rate: self.pre.rate(),
            pre: self.pre.finish(),
            post,
        })
    }
}

/// Empty a ring a chunk at a time (the analyser is off).
fn drain(rx: &mut rtrb::Consumer<TapSample>) {
    loop {
        let n = rx.slots();
        if n == 0 {
            return;
        }
        if let Ok(chunk) = rx.read_chunk(n) {
            chunk.commit_all();
        }
    }
}

pub(super) fn read_available(
    rx: &mut rtrb::Consumer<TapSample>,
    scratch: &mut Vec<TapSample>,
    channels: usize,
) {
    // Whole frames only: the RT side commits one sample at a time, so the
    // rest of a frame it is still writing stays queued for the next read.
    let channels = channels.max(1);
    let n = (rx.slots().min(scratch.capacity()) / channels) * channels;
    scratch.clear();
    while scratch.len() < n {
        match rx.pop() {
            Ok(sample) => scratch.push(sample),
            Err(_) => break,
        }
    }
}
