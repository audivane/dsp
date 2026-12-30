//! The RT half of the taps: the two rings, the rate/epoch tags and the post
//! tap's fold.

use super::grid::{POST_RING_FRAMES, RING_FRAMES, SOURCE_RING_FRAMES};
use super::tuning::TuningShared;
use super::worker::{AnalyzerRings, SpectrumShared, SpectrumWorker, run_analyzer};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::thread;

/// One queued sample plus the rate/epoch it was produced at. Tagging each
/// sample keeps a rate change atomic with respect to the queued data.
#[derive(Clone, Copy, Debug)]
pub(crate) struct TapSample {
    pub(super) value: f32,
    pub(super) rate: u32,
    pub(super) epoch: u32,
}

/// RT-owned epoch/rate for one tap. Starts at epoch 0 so the first pushed
/// sample always bumps it.
#[derive(Clone, Copy, Debug, Default)]
struct TapEpoch {
    rate: u32,
    epoch: u32,
    /// The last push dropped samples: the next one starts a new epoch.
    gap: bool,
}

impl TapEpoch {
    #[inline]
    fn tag(&mut self, rate: u32) -> Self {
        let rate = rate.max(8_000);
        if self.rate != rate || self.epoch == 0 || self.gap {
            self.rate = rate;
            self.gap = false;
            self.epoch = self.epoch.wrapping_add(1);
            // Zero is the analyser's "no epoch seen yet" sentinel.
            if self.epoch == 0 {
                self.epoch = 1;
            }
        }
        *self
    }
}

/// Push the whole frames of `samples` that fit, tagged with `epoch`'s tag
/// for `rate`. When some do not fit (the ring is full, or the analyser is
/// behind), the rest is dropped and the next push starts a new epoch.
/// Wait-free: one `slots()` read, then pushes that cannot fail.
#[inline]
fn push_frames<T: Copy>(
    ring: &mut rtrb::Producer<TapSample>,
    epoch: &mut TapEpoch,
    rate: u32,
    channels: usize,
    samples: &[T],
    value: impl Fn(T) -> f32,
) {
    let tag = epoch.tag(rate);
    let room = ring.slots() / channels * channels;
    let whole = samples.len() / channels * channels;
    let n = whole.min(room);
    if n < samples.len() {
        epoch.gap = true;
    }
    for &sample in &samples[..n] {
        let _ = ring.push(TapSample {
            value: value(sample),
            rate: tag.rate,
            epoch: tag.epoch,
        });
    }
}

/// Largest post-tap fold: the mean of 16 frames.
pub(super) const MAX_FOLD_SHIFT: u32 = 4;

/// The post tap's pre-decimation for periods larger than half its ring
/// (x64 at a 2048, 4096 or 8192 quantum): each queued frame is the mean of
/// 2^`shift` output frames, tagged at the output rate / 2^`shift`, so a
/// period still fits whole and the analyser sees contiguous audio. The mean
/// is a mild low-pass (-0.002 dB at 20 kHz from 3.072 MHz); what it lets
/// alias into the audio band lies near the folded Nyquist, where an
/// upsampler's output holds only its stopband.
struct PostFold {
    shift: u32,
    /// Epoch the partial sums belong to.
    epoch: u32,
    /// Per-channel sums of the frames since the last queued one.
    acc: Vec<f32>,
    frames: usize,
}

impl PostFold {
    fn new(channels: usize) -> Self {
        Self {
            shift: 0,
            epoch: 0,
            acc: vec![0.0; channels],
            frames: 0,
        }
    }

    #[inline]
    fn clear(&mut self) {
        self.acc.fill(0.0);
        self.frames = 0;
    }

    /// The smallest fold under which `frames` take at most `room` frames.
    #[inline]
    fn shift_for(frames: usize, room: usize) -> u32 {
        let mut shift = 0;
        while shift < MAX_FOLD_SHIFT && frames.div_ceil(1 << shift) > room {
            shift += 1;
        }
        shift
    }
}

/// Push `samples` to the post tap through `fold` (see [`PostFold`]). Frames
/// that do not fit are dropped, with the partial sum, and the next push
/// starts a new epoch. Wait-free and allocation-free.
#[inline]
fn push_folded<T: Copy>(
    ring: &mut rtrb::Producer<TapSample>,
    epoch: &mut TapEpoch,
    fold: &mut PostFold,
    ring_frames: usize,
    rate: u32,
    samples: &[T],
    value: impl Fn(T) -> f32,
) {
    let channels = fold.acc.len();
    let frames = samples.len() / channels;
    let shift = PostFold::shift_for(frames, ring_frames / 2);
    let tag = epoch.tag((rate.max(8_000) >> shift).max(8_000));
    if shift != fold.shift || tag.epoch != fold.epoch {
        fold.shift = shift;
        fold.epoch = tag.epoch;
        fold.clear();
    }
    if !samples.len().is_multiple_of(channels) {
        epoch.gap = true;
    }
    let per = 1usize << shift;
    let scale = 1.0 / per as f32;
    let mut room = ring.slots() / channels;
    for frame in samples.chunks_exact(channels) {
        for (a, &x) in fold.acc.iter_mut().zip(frame) {
            *a += value(x);
        }
        fold.frames += 1;
        if fold.frames < per {
            continue;
        }
        if room == 0 {
            epoch.gap = true;
            fold.clear();
            return;
        }
        room -= 1;
        for a in fold.acc.iter_mut() {
            let _ = ring.push(TapSample {
                value: *a * scale,
                rate: tag.rate,
                epoch: tag.epoch,
            });
            *a = 0.0;
        }
        fold.frames = 0;
    }
}

/// RT half: producers for the two display taps and the tuning scan's
/// source tap, and the shared control words.
pub struct SpectrumRt {
    pre: rtrb::Producer<TapSample>,
    post: rtrb::Producer<TapSample>,
    enabled: Arc<AtomicBool>,
    channels: usize,
    pre_epoch: TapEpoch,
    post_epoch: TapEpoch,
    post_fold: PostFold,
    post_ring_frames: usize,
    source: SourceTap,
}

/// The tuning scan's tap: the source frames the DSP path consumes, ahead
/// of Stems and speed, gated by its own flag (on only while a scan
/// listens). Its epoch is published even while off, so a finished result
/// can tell a reset, rate change, gap or measurement happened since.
pub(super) struct SourceTap {
    ring: rtrb::Producer<TapSample>,
    pub(super) enabled: Arc<AtomicBool>,
    epoch: TapEpoch,
    pub(super) published: Arc<AtomicU32>,
}

impl SourceTap {
    pub(super) fn new(
        ring: rtrb::Producer<TapSample>,
        enabled: Arc<AtomicBool>,
        published: Arc<AtomicU32>,
    ) -> Self {
        Self {
            ring,
            enabled,
            epoch: TapEpoch::default(),
            published,
        }
    }

    #[inline]
    fn push(&mut self, samples: &[f32], rate: u32, channels: usize) {
        let tag = self.epoch.tag(rate);
        self.published.store(tag.epoch, Ordering::Relaxed);
        if !self.enabled.load(Ordering::Relaxed) {
            return;
        }
        push_frames(
            &mut self.ring,
            &mut self.epoch,
            rate,
            channels,
            samples,
            |v| v,
        );
    }
}

impl SpectrumRt {
    /// Create the rings and start the analysis thread.
    pub fn create(channels: usize) -> std::io::Result<(Self, SpectrumWorker)> {
        let channels = channels.max(1);
        let (pre_tx, pre_rx) = rtrb::RingBuffer::<TapSample>::new(RING_FRAMES * channels);
        let (post_tx, post_rx) = rtrb::RingBuffer::<TapSample>::new(POST_RING_FRAMES * channels);
        let (source_tx, source_rx) =
            rtrb::RingBuffer::<TapSample>::new(SOURCE_RING_FRAMES * channels);
        let enabled = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let shared = Arc::new(SpectrumShared::new());
        let tuning = Arc::new(TuningShared::new());
        let source = SourceTap::new(
            source_tx,
            Arc::clone(&tuning.tap_enabled),
            Arc::clone(&tuning.rt_epoch),
        );

        let rings = AnalyzerRings {
            pre: pre_rx,
            post: post_rx,
            source: source_rx,
        };
        let analyzer_enabled = Arc::clone(&enabled);
        let analyzer_shared = Arc::clone(&shared);
        let analyzer_tuning = Arc::clone(&tuning);
        let analyzer_stop = Arc::clone(&stop);
        let handle = thread::Builder::new()
            .name("audivane-spectrum".into())
            .spawn(move || {
                run_analyzer(
                    channels,
                    rings,
                    analyzer_enabled,
                    analyzer_shared,
                    analyzer_tuning,
                    analyzer_stop,
                );
            })?;

        let rt = Self::from_rings(channels, pre_tx, post_tx, Arc::clone(&enabled), source);
        Ok((
            rt,
            SpectrumWorker {
                enabled,
                shared,
                tuning,
                stop,
                handle: Some(handle),
            },
        ))
    }

    pub(super) fn from_rings(
        channels: usize,
        pre: rtrb::Producer<TapSample>,
        post: rtrb::Producer<TapSample>,
        enabled: Arc<AtomicBool>,
        source: SourceTap,
    ) -> Self {
        let channels = channels.max(1);
        let post_ring_frames = post.buffer().capacity() / channels;
        Self {
            pre,
            post,
            enabled,
            channels,
            pre_epoch: TapEpoch::default(),
            post_epoch: TapEpoch::default(),
            post_fold: PostFold::new(channels),
            post_ring_frames,
            source,
        }
    }

    /// Copy the source frames the DSP path consumes this block
    /// (interleaved `f32`, graph rate: after a planned pull's trim, before
    /// Stems and speed) for a tuning scan. Off (one atomic store and load)
    /// unless a scan listens. Never allocates.
    #[inline]
    pub fn push_source(&mut self, samples: &[f32], graph_rate: u32) {
        self.source.push(samples, graph_rate, self.channels);
    }

    /// Whether a tuning scan listens (the source tap copies).
    #[inline]
    pub fn is_tuning(&self) -> bool {
        self.source.enabled.load(Ordering::Relaxed)
    }

    /// The source is not what plays as itself for a while (a stream reset,
    /// a gap, a measurement, another sink): the next source push starts a
    /// new epoch, which a scan reads as a break.
    #[inline]
    pub fn break_source(&mut self) {
        self.source.epoch.gap = true;
    }

    #[inline]
    fn on(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    /// Whether a client is currently subscribed (used to skip the post tap
    /// copy entirely).
    #[inline]
    pub fn is_enabled(&self) -> bool {
        self.on()
    }

    /// Copy chain input samples (interleaved `f32`, graph rate). Drops
    /// whole frames when the ring is full. Never allocates.
    #[inline]
    pub fn push_pre(&mut self, samples: &[f32], graph_rate: u32) {
        if !self.on() {
            // Keep the tag current even while disabled, so a client that
            // subscribes after a rate change starts on a fresh epoch.
            self.pre_epoch.tag(graph_rate);
            return;
        }
        push_frames(
            &mut self.pre,
            &mut self.pre_epoch,
            graph_rate,
            self.channels,
            samples,
            |v| v,
        );
    }

    /// Copy the floating-point chain output at the output rate, immediately
    /// before quantization/dither, folded when a period is larger than half
    /// the ring (`PostFold`). Drops when the ring is full. Never allocates.
    #[inline]
    pub fn push_post_f32(&mut self, samples: &[f32], output_rate: u32) {
        if !self.on() {
            self.post_epoch.tag(output_rate);
            return;
        }
        push_folded(
            &mut self.post,
            &mut self.post_epoch,
            &mut self.post_fold,
            self.post_ring_frames,
            output_rate,
            samples,
            |v| v,
        );
    }

    /// Copy quantized output (interleaved left-justified `i32`) as `f32`.
    /// Used only on paths with no float signal (Direct / bypass). Never
    /// allocates.
    #[inline]
    pub fn push_post_i32(&mut self, samples: &[i32], output_rate: u32) {
        if !self.on() {
            self.post_epoch.tag(output_rate);
            return;
        }
        const SCALE: f32 = 1.0 / 2_147_483_648.0;
        push_folded(
            &mut self.post,
            &mut self.post_epoch,
            &mut self.post_fold,
            self.post_ring_frames,
            output_rate,
            samples,
            |s| s as f32 * SCALE,
        );
    }
}
