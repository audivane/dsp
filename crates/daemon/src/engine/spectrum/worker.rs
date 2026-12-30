//! The analysis thread: the published frame, the worker handle and the
//! per-tick reads of both taps.

use super::grid::{BINS_PER_OCTAVE, F_MIN_HZ, READ_FRAMES, TICK};
use super::tap::TapSample;
use super::tap_analyzer::TapAnalyzer;
use super::tuning::{TuningRunner, TuningShared};
use audivane_protocol::ipc::{Spectrum, TuningStatus};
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

    /// Subscribers receive a snapshot even between FFT reports. Keep the
    /// last curves while idle, but never seed a new scope with stale data.
    fn clear_stereo(&self) {
        if let Ok(mut slot) = self.latest.lock()
            && let Some(spectrum) = slot.as_mut()
        {
            spectrum.stereo = None;
        }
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
    pub(super) tuning: Arc<TuningShared>,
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

    /// Start a tuning scan of the source (superseding any); its id.
    pub fn detect_tuning(&self) -> u64 {
        self.tuning.request()
    }

    /// The latest tuning scan's status (`None`: none yet).
    pub fn tuning_status(&self) -> Option<TuningStatus> {
        self.tuning.status()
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

/// The analysis thread's ends of the taps' rings.
pub(super) struct AnalyzerRings {
    pub(super) pre: rtrb::Consumer<TapSample>,
    pub(super) post: rtrb::Consumer<TapSample>,
    /// The tuning scan's source tap.
    pub(super) source: rtrb::Consumer<TapSample>,
}

/// The analysis thread: the display taps while a client subscribes, and
/// the tuning scan independently of them.
pub(super) fn run_analyzer(
    channels: usize,
    mut rings: AnalyzerRings,
    enabled: Arc<AtomicBool>,
    shared: Arc<SpectrumShared>,
    tuning: Arc<TuningShared>,
    stop: Arc<AtomicBool>,
) {
    let mut analyzer = Analyzer::new(channels);
    let mut runner = TuningRunner::new(channels);
    let mut published_stereo = None;
    while !stop.load(Ordering::Acquire) {
        let now = Instant::now();
        runner.tick(&tuning, &mut rings.source, now);
        let report = if enabled.load(Ordering::Acquire) {
            analyzer.step(&mut rings.pre, &mut rings.post, now)
        } else {
            drain_frames(&mut rings.pre, channels);
            drain_frames(&mut rings.post, channels);
            analyzer.reset();
            None
        };
        if let Some(spectrum) = report {
            published_stereo = spectrum.stereo.as_ref().map(|s| (s.epoch, now));
            shared.publish(spectrum);
        } else if published_stereo.is_some_and(|(epoch, at)| {
            analyzer.stereo_epoch() != Some(epoch) || now.duration_since(at) >= POST_WAIT
        }) {
            shared.clear_stereo();
            published_stereo = None;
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
    /// Last arrival at the output tap, including partial FFT windows.
    post_at: Option<Instant>,
}

impl Analyzer {
    fn new(channels: usize) -> Self {
        Self {
            channels,
            pre: TapAnalyzer::new(channels),
            post: TapAnalyzer::new(channels),
            scratch: Vec::with_capacity(READ_FRAMES * channels),
            post_wait: None,
            post_at: None,
        }
    }

    fn reset(&mut self) {
        self.pre.reset();
        self.post.reset();
        self.post_wait = None;
        self.post_at = None;
    }

    fn stereo_epoch(&self) -> Option<u32> {
        self.post_at.map(|_| self.post.epoch())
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
        if self
            .post_at
            .is_some_and(|at| now.duration_since(at) >= POST_WAIT)
        {
            self.post_at = None;
            self.post.expire_stereo();
        }
        if !self.scratch.is_empty() {
            self.post_at = Some(now);
        }
        self.post.feed(&self.scratch);
        if self.pre.frames() == 0 {
            return None;
        }
        let stereo = self.post.stereo();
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
            stereo,
        })
    }
}

/// Empty a ring a chunk at a time (the analyser is off).
pub(super) fn drain(rx: &mut rtrb::Consumer<TapSample>) {
    drain_frames(rx, 1);
}

/// The display tap may still be writing a frame as the last subscriber
/// leaves. Keep its channels together even when draining the ring.
fn drain_frames(rx: &mut rtrb::Consumer<TapSample>, channels: usize) {
    loop {
        let n = rx.slots() / channels * channels;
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

#[cfg(test)]
mod tests {
    use super::super::grid::{FFT_SIZE, HOP};
    use super::*;

    fn push(tx: &mut rtrb::Producer<TapSample>, frames: usize, epoch: u32, polarity: f32) {
        for i in 0..frames {
            let x = if i % 2 == 0 { 0.5 } else { -0.5 };
            for value in [x, polarity * x] {
                tx.push(TapSample {
                    value,
                    rate: 48_000,
                    epoch,
                })
                .unwrap();
            }
        }
    }

    #[test]
    fn stereo_uses_latest_output_hop_and_never_crosses_a_gap() {
        let mut analyzer = Analyzer::new(2);
        let (mut pre, mut pre_rx) = rtrb::RingBuffer::new(FFT_SIZE * 2);
        let (mut post, mut post_rx) = rtrb::RingBuffer::new(FFT_SIZE * 2);
        let now = Instant::now();
        push(&mut pre, FFT_SIZE, 1, 1.0);
        push(&mut post, HOP, 1, 1.0);
        push(&mut post, HOP, 1, -1.0);
        let first = analyzer.step(&mut pre_rx, &mut post_rx, now).unwrap();
        let stereo = first.stereo.unwrap();
        assert_eq!(stereo.epoch, 1);
        assert_eq!(stereo.correlation, Some(-1.0));

        // A pending FFT is discarded when the next epoch starts.
        push(&mut pre, HOP, 1, 1.0);
        push(&mut post, HOP, 1, -1.0);
        push(&mut post, HOP, 2, 1.0);
        assert!(analyzer.step(&mut pre_rx, &mut post_rx, now).is_none());
        let timeout = analyzer
            .step(&mut pre_rx, &mut post_rx, now + POST_WAIT)
            .unwrap();
        assert!(!timeout.pre.is_empty());
        assert!(timeout.post.is_empty());
        assert!(timeout.stereo.is_none());

        push(&mut pre, HOP, 1, 1.0);
        push(&mut post, HOP, 2, 1.0);
        let resumed = analyzer
            .step(&mut pre_rx, &mut post_rx, now + POST_WAIT)
            .unwrap();
        let stereo = resumed.stereo.unwrap();
        assert_eq!(stereo.epoch, 2);
        assert_eq!(stereo.correlation, Some(1.0));
        assert!(analyzer.post.stereo().is_none());
        analyzer.reset();
        assert!(analyzer.stereo_epoch().is_none());
    }

    #[test]
    fn delayed_pre_cannot_republish_stale_stereo() {
        let mut analyzer = Analyzer::new(2);
        let (mut pre, mut pre_rx) = rtrb::RingBuffer::new(FFT_SIZE * 2);
        let (mut post, mut post_rx) = rtrb::RingBuffer::new(FFT_SIZE * 2);
        let now = Instant::now();
        push(&mut post, FFT_SIZE, 1, 1.0);
        assert!(analyzer.step(&mut pre_rx, &mut post_rx, now).is_none());
        push(&mut pre, FFT_SIZE, 1, 1.0);
        let report = analyzer
            .step(&mut pre_rx, &mut post_rx, now + POST_WAIT)
            .unwrap();
        assert!(!report.post.is_empty());
        assert!(report.stereo.is_none());
    }

    #[test]
    fn draining_during_a_push_keeps_left_and_right_together() {
        let (mut tx, mut rx) = rtrb::RingBuffer::new(4);
        push(&mut tx, 1, 1, 1.0);
        let left = TapSample {
            value: 0.1,
            epoch: 1,
            rate: 48_000,
        };
        tx.push(left).unwrap();
        drain_frames(&mut rx, 2);
        tx.push(TapSample {
            value: -0.2,
            ..left
        })
        .unwrap();
        let mut scratch = Vec::with_capacity(2);
        read_available(&mut rx, &mut scratch, 2);
        assert_eq!(scratch[0].value, 0.1);
        assert_eq!(scratch[1].value, -0.2);
    }
}
