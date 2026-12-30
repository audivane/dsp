//! The tuning scan: how far the source's tuning sits from A = 440 Hz equal
//! temperament, on the analysis thread.
//!
//! The RT side copies the source frames the DSP path consumes (ahead of
//! Stems and speed) into its own ring, only while a scan listens. Here they
//! are decimated to 44.1/48 kHz and analysed in 32768-point Hann frames
//! (channel-mean power, so opposite stereo phase does not cancel) every
//! 8192 frames. Quiet, transient and noisy frames are rejected. In the
//! rest, isolated tonal peaks between 100 Hz and 2 kHz are interpolated on
//! log power and folded into ±50 cents around the 440 Hz grid; likely
//! upper partials (a peak with another at a whole fraction of its
//! frequency) weigh less, since equal temperament puts the 5th and 7th
//! harmonics 14 and 31 cents off. Weights are capped and normalised per
//! frame, so every tonal frame counts the same.
//!
//! The dominant cluster of a circular 1-cent histogram is refined by a
//! circular mean. Confidence combines concentration around it, the margin
//! over a runner-up cluster and agreement across four time slices. A
//! result needs 8 tonal seconds within 20 source seconds; a weak one, or
//! one near ±50 cents (between two semitones), is withheld.

use super::bands::is_coherent_tone;
use super::decimate::{CascadedDecimator, HalfBandStage};
use super::grid::{READ_FRAMES, decimation_stages};
use super::tap::TapSample;
use super::worker::{drain, read_available};
use audivane_dsp_core::math::fft::RealFftPair;
use audivane_protocol::ipc::{TuningState, TuningStatus};
use rustfft::num_complex::Complex64;
use std::f64::consts::PI;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Analysis frame, frames at 44.1/48 kHz (about 0.7 s).
const SCAN_FFT: usize = 32_768;
/// Analysis hop (about 0.17 s).
const SCAN_HOP: usize = 8_192;
const F_LO_HZ: f64 = 100.0;
const F_HI_HZ: f64 = 2_000.0;
pub(crate) const NEED_TONAL_S: f64 = audivane_protocol::ipc::TUNING_TONAL_SECONDS;
pub(crate) const WINDOW_S: f64 = audivane_protocol::ipc::TUNING_WINDOW_SECONDS;
/// Source silence that ends a run of evidence (a track change).
const SILENCE_S: f64 = 2.0;
/// Mean square below which a hop counts as silence (-70 dBFS).
const SILENCE_MS: f64 = 1.0e-7;
/// Mean square below which a frame is too quiet to read (-60 dBFS).
const QUIET_MS: f64 = 1.0e-6;
/// A frame whose loudest of 16 blocks exceeds the median block by this
/// power ratio (10 dB) holds a transient.
const TRANSIENT_RATIO: f64 = 10.0;
/// Share of the 100 Hz..2 kHz power the tonal peaks' main lobes must hold.
const MIN_TONALITY: f64 = 0.3;
/// Peaks this far (power) below the frame's strongest are ignored.
const PEAK_FLOOR: f64 = 1.0e-5;
/// No peak carries more than this share of a frame's weight.
const WEIGHT_CAP: f64 = 0.25;
/// Confidence a result needs.
pub(crate) const MIN_CONFIDENCE: f64 = 0.5;
/// Estimates at or beyond this many cents from the grid are withheld.
pub(crate) const WRAP_GUARD_CENTS: f64 = 44.0;
/// A finished result expires (and a listening scan that gains nothing
/// gives up) after this long.
const EXPIRE: Duration = Duration::from_secs(30);

/// Control words and the published status, shared by the RT tap, the
/// analysis thread and the control plane.
pub(crate) struct TuningShared {
    /// The source tap copies while set (a scan listens).
    pub(super) tap_enabled: Arc<AtomicBool>,
    /// The source tap's epoch, stored by the RT side every block.
    pub(super) rt_epoch: Arc<AtomicU32>,
    /// The scan the control plane asked for last (0: none).
    requested: AtomicU64,
    status: Mutex<Option<TuningStatus>>,
}

impl TuningShared {
    pub(super) fn new() -> Self {
        Self {
            tap_enabled: Arc::new(AtomicBool::new(false)),
            rt_epoch: Arc::new(AtomicU32::new(0)),
            requested: AtomicU64::new(0),
            status: Mutex::new(None),
        }
    }

    /// Start a new scan (superseding any) and return its id. Its status
    /// reads `listening` at once.
    pub(crate) fn request(&self) -> u64 {
        let scan = self.requested.fetch_add(1, Ordering::AcqRel) + 1;
        if let Ok(mut slot) = self.status.lock() {
            *slot = Some(listening(scan));
        }
        scan
    }

    pub(crate) fn status(&self) -> Option<TuningStatus> {
        self.status.lock().ok().and_then(|slot| slot.clone())
    }

    /// Publish `status` unless a newer scan was requested meanwhile.
    fn publish(&self, status: TuningStatus) {
        if let Ok(mut slot) = self.status.lock()
            && slot.as_ref().is_none_or(|s| s.scan <= status.scan)
        {
            *slot = Some(status);
        }
    }
}

fn listening(scan: u64) -> TuningStatus {
    TuningStatus {
        scan,
        state: TuningState::Listening,
        seconds: 0.0,
        source_seconds: 0.0,
        confidence: 0.0,
        cents: None,
    }
}

/// One tonal peak of a frame: folded cents and weight.
#[derive(Clone, Copy, Debug)]
struct Entry {
    cents: f64,
    weight: f64,
    hop: u32,
}

/// What the evidence says so far.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Estimate {
    pub(crate) cents: f64,
    pub(crate) confidence: f64,
}

/// The scan's analysis: decimation, frames, peaks and the evidence since
/// the last break.
pub(crate) struct TuningScan {
    channels: usize,
    epoch: u32,
    rate: u32,
    analysis_rate: u32,
    decimator: CascadedDecimator,
    in_frame: Vec<f32>,
    decim_frame: Vec<f32>,
    /// Interleaved rolling buffer of `SCAN_FFT` frames.
    buf: Vec<f32>,
    fill: usize,
    window: Vec<f64>,
    inv_norm: f64,
    windowed: Vec<f64>,
    fft: RealFftPair,
    spec: Vec<Complex64>,
    power: Vec<f64>,
    peaks: Vec<(f64, f64)>,
    entries: Vec<Entry>,
    hops: u32,
    tonal_hops: u32,
    /// Analysis frames since the evidence last restarted.
    source_frames: u64,
    /// Analysis frames of the current run of silence.
    quiet_frames: u64,
    /// Bumped whenever an analysed hop changes the evidence.
    revision: u64,
}

impl TuningScan {
    pub(crate) fn new(channels: usize) -> Self {
        let channels = channels.max(1);
        let window: Vec<f64> = (0..SCAN_FFT)
            .map(|n| 0.5 - 0.5 * (2.0 * PI * n as f64 / SCAN_FFT as f64).cos())
            .collect();
        let window_sum: f64 = window.iter().sum();
        let fft = RealFftPair::new(SCAN_FFT);
        let spec = vec![Complex64::new(0.0, 0.0); fft.spec_len()];
        Self {
            channels,
            epoch: 0,
            rate: 0,
            analysis_rate: 0,
            decimator: CascadedDecimator::new(),
            in_frame: vec![0.0; channels],
            decim_frame: vec![0.0; channels],
            buf: vec![0.0; SCAN_FFT * channels],
            fill: 0,
            window,
            inv_norm: 1.0 / (window_sum / 2.0).powi(2),
            windowed: vec![0.0; SCAN_FFT],
            fft,
            spec,
            power: vec![0.0; SCAN_FFT / 2 + 1],
            peaks: Vec::new(),
            entries: Vec::new(),
            hops: 0,
            tonal_hops: 0,
            source_frames: 0,
            quiet_frames: 0,
            revision: 0,
        }
    }

    /// Forget everything, the epoch too (a new scan).
    pub(crate) fn reset(&mut self) {
        self.epoch = 0;
        self.rate = 0;
        self.restart();
    }

    /// Drop the evidence and the buffered audio (a break in the source).
    fn restart(&mut self) {
        self.decimator.reset();
        self.fill = 0;
        self.entries.clear();
        self.hops = 0;
        self.tonal_hops = 0;
        self.source_frames = 0;
        self.quiet_frames = 0;
        self.revision += 1;
    }

    fn set_rate(&mut self, rate: u32) {
        self.rate = rate.max(1);
        let stages = decimation_stages(self.rate);
        self.analysis_rate = (self.rate >> stages).max(1);
        self.decimator.configure(
            (0..stages)
                .map(|s| HalfBandStage::new(self.channels, stages - 1 - s))
                .collect(),
        );
    }

    /// The epoch of the audio read last (0: none yet).
    pub(crate) fn epoch(&self) -> u32 {
        self.epoch
    }

    pub(crate) fn revision(&self) -> u64 {
        self.revision
    }

    pub(crate) fn tonal_seconds(&self) -> f64 {
        if self.analysis_rate == 0 {
            return 0.0;
        }
        f64::from(self.tonal_hops) * SCAN_HOP as f64 / f64::from(self.analysis_rate)
    }

    pub(crate) fn source_seconds(&self) -> f64 {
        if self.analysis_rate == 0 {
            return 0.0;
        }
        self.source_frames as f64 / f64::from(self.analysis_rate)
    }

    /// Analyse whole interleaved frames. A new epoch (a reset, gap, rate
    /// change or measurement on the RT side) restarts the evidence, as
    /// does [`SILENCE_S`] of silence.
    pub(crate) fn feed(&mut self, samples: &[TapSample]) {
        let channels = self.channels;
        for frame in samples.chunks_exact(channels) {
            let first = frame[0];
            if first.epoch != self.epoch {
                self.epoch = first.epoch;
                if first.rate != self.rate {
                    self.set_rate(first.rate);
                }
                self.restart();
            }
            for (dst, sample) in self.in_frame.iter_mut().zip(frame) {
                *dst = sample.value;
            }
            let base = self.fill * channels;
            if self.decimator.is_identity() {
                self.buf[base..base + channels].copy_from_slice(&self.in_frame);
            } else if self
                .decimator
                .push_frame(&self.in_frame, &mut self.decim_frame)
            {
                self.buf[base..base + channels].copy_from_slice(&self.decim_frame);
            } else {
                continue;
            }
            self.fill += 1;
            self.source_frames += 1;
            if self.fill.is_multiple_of(SCAN_HOP) {
                self.end_hop();
            }
            if self.fill == SCAN_FFT {
                self.analyze();
                self.buf.copy_within(SCAN_HOP * channels.., 0);
                self.fill -= SCAN_HOP;
            }
        }
    }

    /// The newest hop is complete: track silence.
    fn end_hop(&mut self) {
        let channels = self.channels;
        let hop = &self.buf[(self.fill - SCAN_HOP) * channels..self.fill * channels];
        let ms = hop.iter().map(|&x| f64::from(x).powi(2)).sum::<f64>() / hop.len() as f64;
        if ms < SILENCE_MS {
            self.quiet_frames += SCAN_HOP as u64;
            if self.quiet_frames as f64 >= SILENCE_S * f64::from(self.analysis_rate) {
                // A run of silence: whatever plays next may be another
                // track. The buffered (silent) audio stays.
                self.entries.clear();
                self.hops = 0;
                self.tonal_hops = 0;
                self.source_frames = 0;
                self.quiet_frames = 0;
                self.revision += 1;
            }
        } else {
            self.quiet_frames = 0;
        }
    }

    /// One full frame: accept or reject it, and collect its peaks.
    fn analyze(&mut self) {
        let channels = self.channels;
        let hop = self.hops;
        self.hops += 1;
        self.revision += 1;
        let frame = &self.buf[..SCAN_FFT * channels];

        let total_ms =
            frame.iter().map(|&x| f64::from(x).powi(2)).sum::<f64>() / frame.len() as f64;
        if total_ms < QUIET_MS {
            return;
        }
        let mut blocks = [0.0_f64; 16];
        let block = SCAN_FFT / blocks.len();
        for (i, energy) in blocks.iter_mut().enumerate() {
            let part = &frame[i * block * channels..(i + 1) * block * channels];
            *energy = part.iter().map(|&x| f64::from(x).powi(2)).sum::<f64>();
        }
        let loudest = blocks.iter().copied().fold(0.0, f64::max);
        blocks.sort_by(f64::total_cmp);
        let median = 0.5 * (blocks[7] + blocks[8]);
        if loudest > TRANSIENT_RATIO * median {
            return;
        }

        self.power.fill(0.0);
        for channel in 0..channels {
            for n in 0..SCAN_FFT {
                self.windowed[n] = f64::from(frame[n * channels + channel]) * self.window[n];
            }
            self.fft
                .forward_padded_complex(&self.windowed, &mut self.spec);
            for (dst, c) in self.power.iter_mut().zip(self.spec.iter()) {
                *dst += (c.re * c.re + c.im * c.im) * self.inv_norm;
            }
        }
        let bin_hz = f64::from(self.analysis_rate) / SCAN_FFT as f64;
        let lo = ((F_LO_HZ / bin_hz).floor() as usize).max(4);
        let hi = ((F_HI_HZ / bin_hz).ceil() as usize).min(self.power.len() - 4);
        if lo >= hi {
            return;
        }
        let range_power: f64 = self.power[lo..=hi].iter().sum();
        let strongest = self.power[lo..=hi].iter().copied().fold(0.0, f64::max);
        if range_power <= 0.0 || strongest <= 0.0 {
            return;
        }

        // Isolated peaks: the largest within ±3 bins, standing clear of
        // the wings outside the Hann main lobe.
        self.peaks.clear();
        let mut lobes = 0.0;
        for k in lo..=hi {
            let p = self.power[k];
            if p < strongest * PEAK_FLOOR {
                continue;
            }
            let near = &self.power[k - 3..=k + 3];
            if near
                .iter()
                .enumerate()
                .any(|(i, &q)| i != 3 && (q > p || (q == p && i < 3)))
            {
                continue;
            }
            if !is_coherent_tone(&self.power, k, p) {
                continue;
            }
            let (a, b, c) = (
                self.power[k - 1].max(1e-300).ln(),
                p.ln(),
                self.power[k + 1].max(1e-300).ln(),
            );
            let denom = a - 2.0 * b + c;
            let delta = if denom < 0.0 {
                (0.5 * (a - c) / denom).clamp(-0.5, 0.5)
            } else {
                0.0
            };
            let freq = (k as f64 + delta) * bin_hz;
            if !(F_LO_HZ..=F_HI_HZ).contains(&freq) {
                continue;
            }
            lobes += self.power[k - 2..=k + 2].iter().sum::<f64>();
            self.peaks.push((freq, p.sqrt()));
        }
        if self.peaks.is_empty() || lobes < MIN_TONALITY * range_power {
            return;
        }

        // Likely upper partials weigh less: another peak at f / n.
        let start = self.entries.len();
        for i in 0..self.peaks.len() {
            let (freq, amp) = self.peaks[i];
            let mut factor = 1.0_f64;
            for n in 2..=8u32 {
                let root = freq / f64::from(n);
                let found = self
                    .peaks
                    .iter()
                    .any(|&(f, a)| (f / root - 1.0).abs() < 0.005 && a >= 0.1 * amp);
                if found {
                    let f = match n {
                        2 | 4 | 8 => 0.5,
                        3 | 6 => 0.3,
                        _ => 0.05,
                    };
                    factor = factor.min(f);
                }
            }
            self.entries.push(Entry {
                cents: fold(1200.0 * (freq / 440.0).log2()),
                weight: amp * factor,
                hop,
            });
        }
        let frame_entries = &mut self.entries[start..];
        let sum: f64 = frame_entries.iter().map(|e| e.weight).sum();
        if sum <= 0.0 {
            self.entries.truncate(start);
            return;
        }
        let cap = WEIGHT_CAP * sum;
        for e in frame_entries.iter_mut() {
            e.weight = e.weight.min(cap);
        }
        let capped: f64 = frame_entries.iter().map(|e| e.weight).sum();
        for e in frame_entries.iter_mut() {
            e.weight /= capped;
        }
        self.tonal_hops += 1;
    }

    /// The estimate from the evidence so far (`None`: no tonal frame).
    pub(crate) fn estimate(&self) -> Option<Estimate> {
        if self.entries.is_empty() {
            return None;
        }
        let total: f64 = self.entries.iter().map(|e| e.weight).sum();
        let mut hist = [0.0_f64; 100];
        for e in &self.entries {
            hist[bin_of(e.cents)] += e.weight;
        }
        let smooth = smooth(&hist);
        let top = (0..100)
            .max_by(|&a, &b| smooth[a].total_cmp(&smooth[b]))
            .unwrap_or(0);
        let rough = top as f64 - 50.0 + 0.5;
        let cents = circular_mean(self.entries.iter(), rough, 12.0).unwrap_or(rough);

        let near: f64 = self
            .entries
            .iter()
            .filter(|e| distance(e.cents, cents) <= 10.0)
            .map(|e| e.weight)
            .sum();
        let concentration = near / total;
        let peak = smooth[top];
        let runner = (0..100)
            .filter(|&b| distance(b as f64 - 50.0 + 0.5, cents) > 20.0)
            .map(|b| smooth[b])
            .fold(0.0, f64::max);
        let margin = if peak > 0.0 {
            (1.0 - runner / peak).max(0.0)
        } else {
            0.0
        };

        // Four slices of the hops analysed: each slice's own estimate.
        let slices = 4u32;
        let span = self.hops.max(1).div_ceil(slices).max(1);
        let mut voting = 0;
        let mut agreeing = 0;
        for s in 0..slices {
            let range = s * span..(s + 1) * span;
            let slice = self.entries.iter().filter(|e| range.contains(&e.hop));
            if let Some(local) = circular_mean(slice, cents, 20.0) {
                voting += 1;
                if distance(local, cents) <= 4.0 {
                    agreeing += 1;
                }
            }
        }
        let agreement = if voting > 0 {
            f64::from(agreeing) / f64::from(voting)
        } else {
            0.0
        };
        Some(Estimate {
            cents,
            confidence: (concentration.sqrt() * margin * agreement).clamp(0.0, 1.0),
        })
    }

    /// The scan's outcome once it has one: a usable estimate after enough
    /// tonal seconds, or whatever there is after [`WINDOW_S`] (`cents`
    /// `None` when it is weak, short or near ±50 cents).
    pub(crate) fn outcome(&self) -> Option<(TuningState, f64, Option<f64>)> {
        let estimate = self.estimate();
        let enough = self.tonal_seconds() >= NEED_TONAL_S;
        let usable = estimate.filter(|e| {
            enough && e.confidence >= MIN_CONFIDENCE && e.cents.abs() < WRAP_GUARD_CENTS
        });
        if let Some(e) = usable {
            return Some((TuningState::Found, e.confidence, Some(e.cents)));
        }
        if self.source_seconds() >= WINDOW_S {
            let confidence = estimate.map_or(0.0, |e| e.confidence);
            return Some((TuningState::Unclear, confidence, None));
        }
        None
    }
}

/// Cents folded to `-50..50`.
fn fold(cents: f64) -> f64 {
    (cents + 50.0).rem_euclid(100.0) - 50.0
}

/// Circular distance in cents (period 100).
fn distance(a: f64, b: f64) -> f64 {
    fold(a - b).abs()
}

fn bin_of(cents: f64) -> usize {
    ((fold(cents) + 50.0).floor() as usize).min(99)
}

/// A circular ±2-cent triangular smoothing.
fn smooth(hist: &[f64; 100]) -> [f64; 100] {
    let kernel = [1.0, 2.0, 3.0, 2.0, 1.0];
    let mut out = [0.0; 100];
    for (i, o) in out.iter_mut().enumerate() {
        for (j, w) in kernel.iter().enumerate() {
            *o += w * hist[(i + 100 + j - 2) % 100];
        }
        *o /= 9.0;
    }
    out
}

/// The weighted circular mean of the entries within `radius` cents of
/// `around` (`None`: none there).
fn circular_mean<'a>(
    entries: impl Iterator<Item = &'a Entry>,
    around: f64,
    radius: f64,
) -> Option<f64> {
    let (mut re, mut im, mut w) = (0.0, 0.0, 0.0);
    for e in entries.filter(|e| distance(e.cents, around) <= radius) {
        let theta = 2.0 * PI * e.cents / 100.0;
        re += e.weight * theta.cos();
        im += e.weight * theta.sin();
        w += e.weight;
    }
    (w > 0.0).then(|| fold(im.atan2(re) * 100.0 / (2.0 * PI)))
}

/// The analysis thread's side of a scan: requests, the tap switch,
/// expiry and the published status.
pub(super) struct TuningRunner {
    scan: TuningScan,
    scratch: Vec<TapSample>,
    channels: usize,
    id: u64,
    state: TuningState,
    confidence: f64,
    cents: Option<f64>,
    seen_revision: u64,
    /// Since when a listening scan last gained tonal time (or started).
    progress_at: Instant,
    tonal_hops: u32,
    done_at: Instant,
    done_epoch: u32,
    /// After a result: source frames in the current quiet run, and the
    /// running window (sum of squares, frames) that decides each step.
    after_quiet: u64,
    after_sum: f64,
    after_frames: u32,
}

/// Frames per silence decision after a result.
const AFTER_WINDOW: u32 = 1024;

impl TuningRunner {
    pub(super) fn new(channels: usize) -> Self {
        let channels = channels.max(1);
        let now = Instant::now();
        Self {
            scan: TuningScan::new(channels),
            scratch: Vec::with_capacity(READ_FRAMES * channels),
            channels,
            id: 0,
            state: TuningState::Stale,
            confidence: 0.0,
            cents: None,
            seen_revision: 0,
            progress_at: now,
            tonal_hops: 0,
            done_at: now,
            done_epoch: 0,
            after_quiet: 0,
            after_sum: 0.0,
            after_frames: 0,
        }
    }

    /// After a result: true once [`SILENCE_S`] of silence has passed in the
    /// source (a pause or a track change within one stream). Raw samples,
    /// no analysis.
    fn silence_after_result(&mut self) -> bool {
        let channels = self.channels;
        for frame in self.scratch.chunks_exact(channels) {
            self.after_sum += frame
                .iter()
                .map(|s| f64::from(s.value).powi(2))
                .sum::<f64>()
                / channels as f64;
            self.after_frames += 1;
            if self.after_frames == AFTER_WINDOW {
                if self.after_sum / f64::from(AFTER_WINDOW) < SILENCE_MS {
                    self.after_quiet += u64::from(AFTER_WINDOW);
                    if self.after_quiet as f64 >= SILENCE_S * f64::from(frame[0].rate.max(1)) {
                        return true;
                    }
                } else {
                    self.after_quiet = 0;
                }
                self.after_sum = 0.0;
                self.after_frames = 0;
            }
        }
        false
    }

    fn status(&self) -> TuningStatus {
        TuningStatus {
            scan: self.id,
            state: self.state,
            seconds: round2(self.scan.tonal_seconds()),
            source_seconds: round2(self.scan.source_seconds()),
            confidence: round2(self.confidence),
            cents: self.cents.map(round2),
        }
    }

    fn finish(&mut self, shared: &TuningShared, state: TuningState) {
        self.state = state;
        // A result keeps the tap on (raw samples only) to notice silence;
        // stale turns it off.
        if state == TuningState::Stale {
            shared.tap_enabled.store(false, Ordering::Release);
        } else {
            self.after_quiet = 0;
            self.after_sum = 0.0;
            self.after_frames = 0;
        }
        shared.publish(self.status());
    }

    /// One tick: take a new request, read the source ring while a scan
    /// listens, and settle, expire or invalidate the result.
    pub(super) fn tick(
        &mut self,
        shared: &TuningShared,
        rx: &mut rtrb::Consumer<TapSample>,
        now: Instant,
    ) {
        let requested = shared.requested.load(Ordering::Acquire);
        if requested != self.id {
            self.id = requested;
            // Whatever is queued predates the request.
            drain(rx);
            self.scan.reset();
            self.state = TuningState::Listening;
            self.confidence = 0.0;
            self.cents = None;
            self.seen_revision = self.scan.revision();
            self.progress_at = now;
            self.tonal_hops = 0;
            shared.tap_enabled.store(true, Ordering::Release);
            shared.publish(self.status());
        }
        match self.state {
            TuningState::Listening => {
                read_available(rx, &mut self.scratch, self.channels);
                self.scan.feed(&self.scratch);
                if self.scan.tonal_hops != self.tonal_hops {
                    if self.scan.tonal_hops > self.tonal_hops {
                        self.progress_at = now;
                    }
                    self.tonal_hops = self.scan.tonal_hops;
                }
                if self.scan.revision() != self.seen_revision {
                    self.seen_revision = self.scan.revision();
                    if let Some((state, confidence, cents)) = self.scan.outcome() {
                        self.confidence = confidence;
                        self.cents = cents;
                        self.done_at = now;
                        self.done_epoch = self.scan.epoch();
                        self.finish(shared, state);
                        return;
                    }
                    self.confidence = self.scan.estimate().map_or(0.0, |e| e.confidence);
                    shared.publish(self.status());
                }
                if now.duration_since(self.progress_at) >= EXPIRE {
                    self.finish(shared, TuningState::Stale);
                }
            }
            TuningState::Found | TuningState::Unclear => {
                let moved = shared.rt_epoch.load(Ordering::Relaxed) != self.done_epoch;
                read_available(rx, &mut self.scratch, self.channels);
                let quiet = self.silence_after_result();
                if moved || quiet || now.duration_since(self.done_at) >= EXPIRE {
                    self.finish(shared, TuningState::Stale);
                }
            }
            TuningState::Stale => {}
        }
    }
}

fn round2(x: f64) -> f64 {
    (x * 100.0).round() / 100.0
}
