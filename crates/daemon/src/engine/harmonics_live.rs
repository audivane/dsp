//! The harmonics stage's live view ([`audivane_protocol::ipc::Call::HarmonicsLive`]).
//!
//! **Audio thread** ([`HarmonicsLiveRt`]): while someone watches, the chain
//! copies its harmonics stage's input and output (the A/B side playing, or
//! the other side when only it has a harmonics stage; the mono sum of its channels, [`audivane_dsp_core::chain::HarmonicsTap`]) after
//! each call. [`HarmonicsLiveRt::push`] moves them into a wait-free SPSC ring
//! (`rtrb`), one bulk write, plus a per-call header (rate, frame count, stream
//! position, side, linear gain, sag and bias state) into a second ring. No
//! allocation, lock or syscall; a call that does not fit is dropped whole (the
//! next header starts a new epoch), so the analyser never joins audio across a
//! gap. Headers carry the count of frames queued before them: the analyser
//! resyncs on any mismatch instead of reading one block under another's
//! header. While nobody watches, the audio thread reads one atomic flag per
//! block and copies nothing. Both rings are written through once at creation,
//! so the first writes never page-fault.
//!
//! The tap follows the A/B side playing, or the side not heard when only it
//! runs a harmonics stage (both sides run every block), one side per block;
//! a side change restarts the window, so no frame mixes the two.
//!
//! **Analysis thread**: keeps the newest FFT window of pairs (overwrites
//! rather than queues) and analyses it every [`BASE_INTERVAL`]; an analysis
//! over a quarter of the interval doubles it (up to [`MAX_INTERVAL`]), halved
//! again when there is room, so a slow machine gets fewer frames and playback
//! never waits. With no `harmonics_live` call within
//! [`HARMONICS_LIVE_HOLD_MS`] it parks.
//!
//! The analyser fits a scalar gain `g` from the latency-aligned input `x`
//! to the stage output `y`. It measures the output difference `y - g x`
//! with DC removed, relative to the fitted reference `g x`. The live
//! spectrum shows the input and this difference. Both renders tap the
//! whole device path including its load. The legacy `added_*` fields carry
//! the difference level. A separate residual uses convolution with the
//! quiet impulse response of the applied path, including its phase, built
//! at the tapped volume and Source cut and scaled by the tapped load
//! calibration (the header carries them; any of them moving restarts the
//! stable run). The level change is the output's gain over that
//! prediction's, both fitted on the input over the same windows.
//! Order or parity breakdowns use the stage's static curve ([`LiveCurve`](audivane_dsp_core::harmonics::live::LiveCurve))
//! where available.
//!
//! **The headline** (the difference level, its peak, the level change and the
//! parts) covers the newest `AVERAGE_S`, not one window: while draining, the
//! analyser keeps sums per short segment (`SpanFit`) and fits `g` over the
//! whole span, following the slow level changes (the rail's sag from the
//! tap, the music's level for the curve's compression), so it moves calmly and
//! a window's few bass cycles do not read the difference level low. The parts are
//! each window's split, as shares, applied to the headline.
//!
//! **The low band**: the window's FFT (about 11 Hz per bin) is coarser than a
//! 1/24-octave bin below about 1.6 kHz. As in the PEQ analyser
//! ([`crate::engine::spectrum`]), it comes from a longer span: the analyser
//! decimates the mono sum's input and output by /2 stages to about 5 to 10 kHz
//! (`LowBand`) and keeps the newest `LOW_SPAN_S`; each frame runs a Hann
//! FFT of that span (about 1.5 Hz per bin) and fits the difference over it
//! (`a = y − g x` with its own `g`, one fit over the whole span, so there is
//! no join). Log bins narrower than `CROSSOVER_BINS` window FFT bins read
//! the long span. Every log bin reads the interpolated band power, or a sine's
//! peak level where the bin holds one, so the resolutions agree and narrow
//! bins never repeat one FFT bin.

use audivane_dsp_core::chain::{HARMONICS_TAP_LAYERS, HarmonicsTap};
use audivane_dsp_core::harmonics::LiveLayer;
use audivane_protocol::ChainConfig;
use audivane_protocol::ipc::{
    HARMONICS_LIVE_HOLD_MS, HarmonicsLive, HarmonicsLiveSplit, HarmonicsLiveState,
};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

mod analyzer;
mod reference;
mod span;
mod spectral;

use analyzer::Analyzer;

/// Sample ring capacity, pairs: 341 ms at 768 kHz, 85 ms at 3.072 MHz
/// (the analyser drains it every [`TICK`]).
const SAMPLE_RING: usize = 1 << 18;
/// Header ring capacity: one header per chain call.
const HEADER_RING: usize = 4096;
/// Blocker states kept for the window's seed (one per block).
const DC_MARKS: usize = 1024;
/// How often the analyser drains the rings.
const TICK: Duration = Duration::from_millis(20);
/// The frame interval when analysis is cheap.
pub const BASE_INTERVAL: Duration = Duration::from_millis(200);
/// The longest interval the load guard stretches it to.
pub const MAX_INTERVAL: Duration = Duration::from_millis(1600);
/// Analysis share of the interval above which the interval doubles, and
/// below which it halves again.
const SLOW_SHARE: f64 = 0.25;
const FAST_SHARE: f64 = 0.05;
/// No header for this long: nothing plays through the chain.
const IDLE_AFTER: Duration = Duration::from_millis(400);
/// Music below this (RMS, dBFS) is silence.
const SILENT_DBFS: f64 = -90.0;
pub const BINS_PER_OCTAVE: u32 = 24;
/// The spectra's bottom edge (the low band's FFT bins, about 1.5 Hz, are
/// wider than a log bin below 20 Hz: those bins read the interpolated band
/// power, a sine its peak level).
pub const F_MIN_HZ: f64 = 10.0;
const DB_FLOOR: f64 = -160.0;
/// The headline numbers (the added level, its peak, the level change and
/// the parts) are a power average of the frames' windows that start within
/// this span of the newest window's end, s: they settle within it.
const AVERAGE_S: f64 = 1.0;

/// The FFT (and window) length at `rate`: the power of two at or below
/// 1/8 s, within 2048..=131072 (about 11 Hz per bin from 44.1 to 768 kHz).
pub fn fft_size(rate: u32) -> usize {
    let target = (rate / 8).max(2048) as usize;
    let mut n = 2048;
    while n * 2 <= target && n < 131_072 {
        n *= 2;
    }
    n
}

/// One queued frame: the mono sum's input and output, then the input of
/// channels 0 and 1.
type TapFrame = [f32; 4];

#[derive(Clone, Debug)]
struct Header {
    epoch: u32,
    rate: u32,
    frames: u32,
    /// Frames queued before this header's own (the producer's running
    /// count).
    start: u64,
    /// The A/B side (0: A or a single chain, 1: B).
    side: u8,
    /// The chain's channel count (the split needs at most two).
    channels: u8,
    /// The side tapped runs a harmonics stage.
    active: bool,
    /// The config owned by the chain that produced these frames.
    config: Option<Arc<ChainConfig>>,
    master_volume_db: f64,
    /// The master knob without an A/B side's offset, dB (NaN: none set).
    knob_db: f64,
    linear_gain: f64,
    /// The drive offset the block ended at ([`HarmonicsTap::drive_offset_db`]).
    drive_offset_db: Option<f64>,
    /// [`HarmonicsTap::load_gain`].
    load_gain: f64,
    /// [`HarmonicsTap::source_cut_db`].
    source_cut_db: f64,
    /// [`HarmonicsTap::ramping`].
    ramping: bool,
    layers: [LiveLayer; HARMONICS_TAP_LAYERS],
    n_layers: u8,
    /// The stage's DC blocker state on channels 0 and 1 after the block
    /// (a single stage with its blocker on).
    dc: Option<[f64; 2]>,
}

/// RT half ([`crate::engine::processor::DaemonProcessor`] owns it).
pub struct HarmonicsLiveRt {
    samples: rtrb::Producer<TapFrame>,
    headers: rtrb::Producer<Header>,
    enabled: Arc<AtomicBool>,
    epoch: u32,
    gap: bool,
    /// Frames queued so far.
    written: u64,
    master_volume_db: f64,
}

impl HarmonicsLiveRt {
    /// Whether someone watches (copy the tap this block).
    #[inline]
    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    /// End the current analysis span after missing output frames.
    pub(super) fn mark_gap(&mut self) {
        self.gap = true;
    }

    pub(super) fn set_volume(&mut self, db: f64) {
        self.master_volume_db = db;
    }

    /// Queue one chain call's tap at the output `rate`: `tap` its frames
    /// (`None`: the call did not run the stage), `active` whether the side tapped
    /// has a stage at all. Wait-free and allocation-free; a call that does
    /// not fit is dropped whole.
    #[inline]
    pub fn push(
        &mut self,
        tap: Option<HarmonicsTap<'_>>,
        active: bool,
        rate: u32,
        config: Option<&Arc<ChainConfig>>,
    ) {
        if !self.is_enabled() {
            return;
        }
        let frames = tap.map_or(0, |t| t.input.len().min(t.output.len()));
        if self.headers.slots() == 0 || self.samples.slots() < frames {
            self.gap = true;
            return;
        }
        if self.gap {
            self.epoch = self.epoch.wrapping_add(1);
            self.gap = false;
        }
        let mut header = Header {
            epoch: self.epoch,
            rate,
            frames: frames as u32,
            start: self.written,
            side: tap.map_or(0, |t| t.side),
            channels: tap.map_or(0, |t| t.channels.min(255) as u8),
            active,
            config: config.filter(|_| frames > 0).cloned(),
            master_volume_db: self.master_volume_db,
            knob_db: self.master_volume_db,
            linear_gain: 1.0,
            drive_offset_db: None,
            load_gain: 1.0,
            source_cut_db: 0.0,
            ramping: false,
            layers: [LiveLayer::default(); HARMONICS_TAP_LAYERS],
            n_layers: 0,
            dc: None,
        };
        if let Some(t) = tap {
            if frames > 0
                && t.input0.len() >= frames
                && t.input1.len() >= frames
                && let Ok(chunk) = self.samples.write_chunk_uninit(frames)
            {
                let n = chunk.fill_from_iter(
                    (0..frames).map(|i| [t.input[i], t.output[i], t.input0[i], t.input1[i]]),
                );
                self.written += n as u64;
            }
            header.linear_gain = t.linear_gain;
            header.drive_offset_db = t.drive_offset_db;
            header.load_gain = t.load_gain;
            header.source_cut_db = t.source_cut_db;
            header.ramping = t.ramping;
            // The level the tapped stage played at (an A/B side's level
            // offset in it): the reference is built there.
            if t.volume_db.is_finite() {
                header.master_volume_db = t.volume_db;
            }
            let n = t.layers.len().min(HARMONICS_TAP_LAYERS);
            header.layers[..n].copy_from_slice(&t.layers[..n]);
            header.n_layers = n as u8;
            header.dc = t.dc;
        }
        // Only this producer writes headers. We checked the slot before
        // cloning the config, and the caller still owns its original Arc.
        let _ = self.headers.push(header);
    }
}

/// State shared between the control plane and the analyser.
struct Shared {
    latest: Mutex<HarmonicsLive>,
    /// Milliseconds since `start` of the last poll, plus 1 (0: never).
    last_poll: AtomicU64,
    start: Instant,
    thread: Mutex<Option<thread::Thread>>,
    /// Bumped by [`HarmonicsLiveWorker::suspend`]: the analysis drops
    /// everything it holds, and a frame from before is never published.
    generation: AtomicU64,
}

impl Shared {
    fn watched(&self, now: Instant) -> bool {
        let last = self.last_poll.load(Ordering::Acquire);
        if last == 0 {
            return false;
        }
        let now_ms = now.duration_since(self.start).as_millis() as u64 + 1;
        now_ms.saturating_sub(last) <= u64::from(HARMONICS_LIVE_HOLD_MS)
    }
}

/// Non-RT half: the analysis thread and the latest frame.
pub struct HarmonicsLiveWorker {
    shared: Arc<Shared>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

/// Create the rings and start the (parked) analysis thread.
pub fn create() -> std::io::Result<(HarmonicsLiveRt, HarmonicsLiveWorker)> {
    let (mut sample_tx, mut sample_rx) = rtrb::RingBuffer::<TapFrame>::new(SAMPLE_RING);
    let (mut header_tx, mut header_rx) = rtrb::RingBuffer::<Header>::new(HEADER_RING);
    touch(&mut sample_tx, &mut sample_rx, [0.0; 4]);
    touch(&mut header_tx, &mut header_rx, EMPTY_HEADER);
    let enabled = Arc::new(AtomicBool::new(false));
    let stop = Arc::new(AtomicBool::new(false));
    let shared = Arc::new(Shared {
        latest: Mutex::new(empty_frame(HarmonicsLiveState::Waiting, 0, 0)),
        last_poll: AtomicU64::new(0),
        start: Instant::now(),
        thread: Mutex::new(None),
        generation: AtomicU64::new(0),
    });
    let handle = {
        let (shared, stop, enabled) =
            (Arc::clone(&shared), Arc::clone(&stop), Arc::clone(&enabled));
        thread::Builder::new()
            .name("audivane-harmonics-live".into())
            .spawn(move || {
                run(
                    shared,
                    stop,
                    enabled,
                    Rx {
                        samples: sample_rx,
                        headers: header_rx,
                        consumed: 0,
                    },
                )
            })?
    };
    if let Ok(mut t) = shared.thread.lock() {
        *t = Some(handle.thread().clone());
    }
    Ok((
        HarmonicsLiveRt {
            samples: sample_tx,
            headers: header_tx,
            enabled,
            epoch: 1,
            gap: false,
            written: 0,
            master_volume_db: f64::NAN,
        },
        HarmonicsLiveWorker {
            shared,
            stop,
            handle: Some(handle),
        },
    ))
}

impl HarmonicsLiveWorker {
    /// The latest frame; keeps the analysis on for
    /// [`HARMONICS_LIVE_HOLD_MS`] (wakes it when it was off).
    pub fn poll(&self) -> HarmonicsLive {
        let now = Instant::now();
        let was = self.shared.watched(now);
        let ms = now.duration_since(self.shared.start).as_millis() as u64 + 1;
        self.shared.last_poll.store(ms, Ordering::Release);
        if !was {
            if let Ok(mut l) = self.shared.latest.lock() {
                *l = empty_frame(HarmonicsLiveState::Waiting, 0, 0);
            }
            self.unpark();
        }
        self.shared
            .latest
            .lock()
            .map(|l| l.clone())
            .unwrap_or_else(|_| empty_frame(HarmonicsLiveState::Idle, 0, 0))
    }

    /// Stop the analysis and forget it (a blind test starts or ends):
    /// the queued samples, the window, the published frame and its
    /// count go, and the next poll starts afresh, as if never watched.
    pub fn suspend(&self) {
        self.shared.last_poll.store(0, Ordering::Release);
        self.shared.generation.fetch_add(1, Ordering::AcqRel);
        if let Ok(mut l) = self.shared.latest.lock() {
            *l = empty_frame(HarmonicsLiveState::Waiting, 0, 0);
        }
        self.unpark();
    }

    fn unpark(&self) {
        if let Ok(t) = self.shared.thread.lock()
            && let Some(t) = t.as_ref()
        {
            t.unpark();
        }
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.handle.take() {
            handle.thread().unpark();
            let _ = handle.join();
        }
    }
}

impl Drop for HarmonicsLiveWorker {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Write every slot of a fresh ring once and read it back (off the audio
/// thread), so its pages are mapped before the audio thread writes.
fn touch<T: Clone>(tx: &mut rtrb::Producer<T>, rx: &mut rtrb::Consumer<T>, v: T) {
    let n = tx.slots();
    if let Ok(chunk) = tx.write_chunk_uninit(n) {
        chunk.fill_from_iter(std::iter::repeat(v));
    }
    let n = rx.slots();
    if let Ok(chunk) = rx.read_chunk(n) {
        chunk.commit_all();
    }
}

const EMPTY_HEADER: Header = Header {
    epoch: 0,
    rate: 0,
    frames: 0,
    start: 0,
    side: 0,
    channels: 0,
    active: false,
    config: None,
    master_volume_db: f64::NAN,
    knob_db: f64::NAN,
    linear_gain: 1.0,
    drive_offset_db: None,
    load_gain: 1.0,
    source_cut_db: 0.0,
    ramping: false,
    layers: [LiveLayer {
        layer: 0,
        sag_db: 0.0,
        bias: 0.0,
    }; HARMONICS_TAP_LAYERS],
    n_layers: 0,
    dc: None,
};

/// A frame with no music in it (`state` says why).
pub(crate) fn empty_frame(state: HarmonicsLiveState, seq: u64, rate: u32) -> HarmonicsLive {
    HarmonicsLive {
        state,
        seq,
        rate,
        window_ms: 0.0,
        interval_ms: BASE_INTERVAL.as_secs_f64() * 1e3,
        f_min_hz: F_MIN_HZ,
        bins_per_octave: BINS_PER_OCTAVE,
        music: Vec::new(),
        added: Vec::new(),
        added_db: DB_FLOOR,
        added_pct: 0.0,
        nonlinear_db: None,
        nonlinear_spectrum: None,
        added_peak_db: DB_FLOOR,
        level_change_db: None,
        linear_gain_db: 0.0,
        drive_vs_sweep_db: 0.0,
        music_rms_dbfs: DB_FLOOR,
        music_level_dbfs: DB_FLOOR,
        music_peak_dbfs: DB_FLOOR,
        centroid_hz: 0.0,
        layers: Vec::new(),
        split: HarmonicsLiveSplit::Total,
        split_note: None,
        parts: Vec::new(),
        analysis_ms: 0.0,
    }
}

/// The analyser's ends of the rings and how many frames it has taken.
struct Rx {
    samples: rtrb::Consumer<TapFrame>,
    headers: rtrb::Consumer<Header>,
    /// Frames taken (read or discarded) so far: in step with the
    /// producer's count when the next header's `start` equals it.
    consumed: u64,
}

impl Rx {
    /// Discard every queued header; their frames are skipped by count when
    /// the next header arrives.
    fn discard_headers(&mut self) {
        let n = self.headers.slots();
        if let Ok(c) = self.headers.read_chunk(n) {
            c.commit_all();
        }
    }

    /// Discard up to `n` queued frames; returns how many.
    fn skip(&mut self, n: u64) -> u64 {
        let k = (n.min(self.samples.slots() as u64)) as usize;
        if let Ok(c) = self.samples.read_chunk(k) {
            c.commit_all();
        }
        self.consumed += k as u64;
        k as u64
    }

    /// Discard everything queued.
    fn discard_all(&mut self) {
        self.discard_headers();
        self.skip(u64::MAX);
    }
}

fn run(shared: Arc<Shared>, stop: Arc<AtomicBool>, enabled: Arc<AtomicBool>, mut rx: Rx) {
    let mut an: Option<Analyzer> = None;
    let mut generation = shared.generation.load(Ordering::Acquire);
    while !stop.load(Ordering::Acquire) {
        let now = Instant::now();
        let g = shared.generation.load(Ordering::Acquire);
        if g != generation {
            // Suspended (maybe watched again already): start over.
            generation = g;
            enabled.store(false, Ordering::Release);
            an = None;
        }
        if !shared.watched(now) {
            enabled.store(false, Ordering::Release);
            an = None;
            rx.discard_all();
            thread::park_timeout(Duration::from_secs(1));
            continue;
        }
        if !enabled.load(Ordering::Acquire) {
            // A new subscription: nothing from before it counts. Both
            // rings are emptied while the producer is still off, then it
            // starts; the window starts afresh.
            rx.discard_all();
            an = None;
            enabled.store(true, Ordering::Release);
        }
        let a = an.get_or_insert_with(|| Analyzer::new(now));
        a.drain(&mut rx, now);
        a.advance_reference();
        if let Some(frame) = a.step(now)
            && let Ok(mut l) = shared.latest.lock()
            && shared.generation.load(Ordering::Acquire) == generation
        {
            *l = frame;
        }
        thread::sleep(TICK);
    }
    enabled.store(false, Ordering::Release);
}

#[cfg(test)]
mod response_tests;

#[cfg(test)]
mod tests;
