//! Per-block helpers: input forms, silence, peaks and the interleaved
//! output conversion.

use crate::level::gain::StereoGainRamp;
use crate::output::dither::{ClipStats, MAX_CLIP_CHANNELS};

/// A block of digital silence (a stalled or poisoned split pipeline,
/// [`super::Chain::attach_workers`]): `out_frames` frames of zeros out and into
/// `tap`, no statistics. The volume ramp still moves through it, so a mute
/// (or any change) set meanwhile is as far along when sound comes back as
/// if the block had played.
pub(super) fn silence(
    out: &mut [i32],
    out_frames: usize,
    channels: usize,
    tap: Option<&mut [f32]>,
    gain: &mut StereoGainRamp,
) -> ClipStats {
    gain.advance(out_frames);
    out[..out_frames * channels].fill(0);
    if let Some(tap) = tap {
        let n = (out_frames * channels).min(tap.len());
        tap[..n].fill(0.0);
    }
    ClipStats::default()
}

/// Per-channel peak |x| of the first `frames` samples of planar buffers.
pub(super) fn planar_peaks<C: AsRef<[f64]>>(
    chans: &[C],
    frames: usize,
) -> [f64; MAX_CLIP_CHANNELS] {
    let mut peaks = [0.0; MAX_CLIP_CHANNELS];
    for (c, chan) in chans.iter().enumerate() {
        let slot = &mut peaks[c.min(MAX_CLIP_CHANNELS - 1)];
        for &x in &chan.as_ref()[..frames] {
            let a = x.abs();
            if a > *slot && a.is_finite() {
                *slot = a;
            }
        }
    }
    peaks
}

fn deinterleave(input: &[f32], planar: &mut [Vec<f64>], frames: usize, channels: usize) {
    for (c, chan) in planar.iter_mut().enumerate() {
        for (i, s) in chan[..frames].iter_mut().enumerate() {
            *s = f64::from(input[i * channels + c]);
        }
    }
}

/// A chain's input block: interleaved `f32` as PipeWire delivers it, or
/// planar `f64` handed over by the processor.
#[derive(Clone, Copy)]
pub(super) enum BlockIn<'a> {
    F32(&'a [f32]),
    Planar {
        input: &'a [&'a [f64]],
        transparent: bool,
    },
}

impl BlockIn<'_> {
    /// Frames in the block (panics on a malformed block: caller bugs).
    pub(super) fn frames(&self, channels: usize) -> usize {
        match self {
            Self::F32(input) => {
                assert_eq!(
                    input.len() % channels,
                    0,
                    "input length {} is not a multiple of {channels} channels",
                    input.len()
                );
                input.len() / channels
            }
            Self::Planar { input, .. } => {
                assert_eq!(input.len(), channels, "input channel count mismatch");
                let frames = input.first().map_or(0, |c| c.len());
                assert!(
                    input.iter().all(|c| c.len() == frames),
                    "planar input channels differ in length"
                );
                frames
            }
        }
    }

    /// The samples are the source's `f32` values exactly.
    pub(super) fn transparent(&self) -> bool {
        match self {
            Self::F32(_) => true,
            Self::Planar { transparent, .. } => *transparent,
        }
    }

    /// Fill the first `frames` samples of `planar`. `f32 → f64` is exact,
    /// so both forms give the same `f64` values for the same samples.
    pub(super) fn load(&self, planar: &mut [Vec<f64>], frames: usize, channels: usize) {
        match self {
            Self::F32(input) => deinterleave(input, planar, frames, channels),
            Self::Planar { input, .. } => {
                for (dst, src) in planar.iter_mut().zip(input.iter()) {
                    dst[..frames].copy_from_slice(&src[..frames]);
                }
            }
        }
    }
}

/// Planar `f64` holding `f32` values → interleaved left-justified `i32`,
/// exactly as [`crate::output::bypass::f32_to_i32`] converts them, and the same
/// values as `f32` into `tap`.
pub(super) fn planar_to_i32(
    input: &[&[f64]],
    out: &mut [i32],
    frames: usize,
    tap: Option<&mut [f32]>,
) {
    let channels = input.len();
    for (c, chan) in input.iter().enumerate() {
        for (i, &x) in chan[..frames].iter().enumerate() {
            out[i * channels + c] = (x * 2_147_483_648.0).round() as i32;
        }
    }
    if let Some(tap) = tap {
        for (c, chan) in input.iter().enumerate() {
            for (i, &x) in chan[..frames].iter().enumerate() {
                if let Some(t) = tap.get_mut(i * channels + c) {
                    *t = x as f32;
                }
            }
        }
    }
}
