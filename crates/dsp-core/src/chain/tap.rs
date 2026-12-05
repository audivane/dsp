//! The harmonics stage's live tap: a pipeline's copied blocks and the view
//! the caller reads.

use crate::harmonics::LiveLayer;

/// Capacity of the fixed-size sag/bias telemetry, independent of playback.
pub const HARMONICS_TAP_LAYERS: usize = 8;

/// A pipeline's live tap of its harmonics stage, all allocated at build.
pub(super) struct HarmTap {
    /// Copy this block's samples ([`super::Chain::set_harmonics_tap`]).
    pub(super) on: bool,
    /// Frames copied in the last block (0: nothing this block).
    pub(super) frames: usize,
    /// The mono sum (channel mean) of the stage's input and output.
    pub(super) input: Vec<f32>,
    pub(super) output: Vec<f32>,
    /// The stage's input on channels 0 and 1 (channel 0 twice in mono).
    pub(super) input0: Vec<f32>,
    pub(super) input1: Vec<f32>,
    pub(super) channels: usize,
    /// [`crate::harmonics::Harmonics::linear_gain`].
    pub(super) linear_gain: f64,
    /// [`crate::harmonics::Harmonics::drive_offset_db`].
    pub(super) drive_offset_db: Option<f64>,
    /// The master volume the stage played the block at, dB
    /// ([`HarmonicsTap::volume_db`]).
    pub(super) volume_db: f64,
    /// [`HarmonicsTap::load_gain`].
    pub(super) load_gain: f64,
    /// [`HarmonicsTap::source_cut_db`].
    pub(super) source_cut_db: f64,
    /// [`HarmonicsTap::ramping`].
    pub(super) ramping: bool,
    /// The even terms' DC blocker state at the block's end, channels 0 and
    /// 1 ([`crate::harmonics::Harmonics::live_dc`]).
    pub(super) dc: Option<[f64; 2]>,
    pub(super) layers: [LiveLayer; HARMONICS_TAP_LAYERS],
    pub(super) n_layers: usize,
    /// The input copies delayed by the stage's own latency (its tape
    /// layers', a runtime circuit's resampling; [`HarmTap::align`]): one
    /// ring per copy.
    pub(super) rings: [Vec<f32>; 3],
    pub(super) ring_pos: usize,
}

/// `len` zeros, written (not a lazily mapped `calloc`), so the audio
/// thread's first writes never page-fault. Off the audio thread.
pub fn touched_vec<T: Copy + Default>(len: usize) -> Vec<T> {
    let mut v: Vec<T> = Vec::with_capacity(len);
    // Keeps the allocation and the fill apart (no fused `calloc`).
    std::hint::black_box(v.as_mut_ptr());
    v.resize(len, T::default());
    std::hint::black_box(&mut v);
    v
}

impl HarmTap {
    pub(super) fn new(len: usize, linear_gain: f64, channels: usize, delay: usize) -> Self {
        Self {
            rings: std::array::from_fn(|_| touched_vec(delay)),
            ring_pos: 0,
            on: false,
            frames: 0,
            input: touched_vec(len),
            output: touched_vec(len),
            input0: touched_vec(len),
            input1: touched_vec(len),
            channels,
            linear_gain,
            drive_offset_db: None,
            volume_db: f64::NAN,
            load_gain: 1.0,
            source_cut_db: 0.0,
            ramping: false,
            dc: None,
            layers: [LiveLayer::default(); HARMONICS_TAP_LAYERS],
            n_layers: 0,
        }
    }

    /// The level gains inside the tapped boundary as `h` ended the block
    /// (its load calibration, Source cut and whether a level ramp moves).
    /// Real-time safe.
    pub(super) fn take_levels(&mut self, h: &crate::harmonics::Harmonics) {
        self.load_gain = h.load_calibration_gain();
        self.source_cut_db = h.source_headroom_db();
        self.ramping = h.level_ramping();
    }

    /// Delay this block's `n` input frames (all three copies) by the
    /// stage's latency, so `input[i]` and `output[i]` are the same instant.
    /// Real-time safe.
    pub(super) fn align(&mut self, n: usize) {
        let d = self.rings[0].len();
        if d == 0 {
            return;
        }
        let pos = self.ring_pos;
        for (buf, ring) in [&mut self.input, &mut self.input0, &mut self.input1]
            .into_iter()
            .zip(self.rings.iter_mut())
        {
            let mut k = pos;
            for x in buf[..n].iter_mut() {
                std::mem::swap(x, &mut ring[k]);
                k += 1;
                if k == d {
                    k = 0;
                }
            }
        }
        self.ring_pos = (pos + n) % d;
    }

    /// Empty the input's rings (the tap turned on, or the stage reset: what
    /// they held is old).
    pub(super) fn clear_rings(&mut self) {
        for r in &mut self.rings {
            r.fill(0.0);
        }
        self.ring_pos = 0;
    }

    pub(super) fn view(&self, side: u8) -> Option<HarmonicsTap<'_>> {
        (self.on && self.frames > 0).then(|| HarmonicsTap {
            input: &self.input[..self.frames],
            output: &self.output[..self.frames],
            input0: &self.input0[..self.frames],
            input1: &self.input1[..self.frames],
            channels: self.channels,
            side,
            linear_gain: self.linear_gain,
            drive_offset_db: self.drive_offset_db,
            volume_db: self.volume_db,
            load_gain: self.load_gain,
            source_cut_db: self.source_cut_db,
            ramping: self.ramping,
            dc: self.dc,
            layers: &self.layers[..self.n_layers],
        })
    }
}

/// The last block of a chain's harmonics stage, for the live view
/// ([`crate::chain::Chain::harmonics_tap`]): the mono sum (mean of the channels) of what
/// went into the stage and what came out of its full device path, including
/// the loaded output network, at the output rate. Output headroom and the
/// stages after Harmonics are outside the tap. The input is delayed by the
/// stage's full algorithmic latency to align it with the output.
#[derive(Clone, Copy, Debug)]
pub struct HarmonicsTap<'a> {
    pub input: &'a [f32],
    pub output: &'a [f32],
    /// The stage's input on channels 0 and 1 (channel 0 twice in mono),
    /// for evaluating its curve per channel.
    pub input0: &'a [f32],
    pub input1: &'a [f32],
    /// The chain's channel count (the mono sum is over all of them).
    pub channels: usize,
    /// The side it comes from: 0 = A (a single chain), 1 = B.
    pub side: u8,
    /// The stage's even-term DC blocker state after the block's last frame
    /// on channels 0 and 1, when the path has a single enabled blocker
    /// ([`crate::harmonics::Harmonics::live_dc`]).
    pub dc: Option<[f64; 2]>,
    /// The stage's linear part, [`crate::harmonics::Harmonics::linear_gain`].
    pub linear_gain: f64,
    /// The drive offset the block ended at, dB, with the drive following
    /// the volume ([`crate::harmonics::Harmonics::drive_offset_db`]; `None`: off): the stage's
    /// curve is its config's at the volume `reference_db + offset`.
    pub drive_offset_db: Option<f64>,
    /// The master volume the stage played the block at, dB, with an A/B
    /// side's level offset when the stage carries the knob (NaN: none set
    /// yet): the level a reference of the stage must be built at.
    pub volume_db: f64,
    /// The stage's load calibration at the block's end, linear
    /// ([`crate::harmonics::Harmonics::load_calibration_gain`]): inside the
    /// tap on a single chain (an A/B pair applies its calibration at the
    /// mix, after the tap, and its stages read 1).
    pub load_gain: f64,
    /// The learned Source cut the stage played at the block's end, dB
    /// ([`crate::harmonics::Harmonics::source_headroom_db`]): inside the
    /// tap, before the path's devices.
    pub source_cut_db: f64,
    /// A level ramp inside the tap (knob, Source cut, load calibration)
    /// was still moving at the block's end
    /// ([`crate::harmonics::Harmonics::level_ramping`]).
    pub ramping: bool,
    /// Each sag/bias layer's state at the end of the block.
    pub layers: &'a [LiveLayer],
}

/// `dst[i]` = the mean of `chans[..channels][i]`, as `f32`.
#[inline]
pub(super) fn mono_into(dst: &mut [f32], chans: &[Vec<f64>], channels: usize, frames: usize) {
    let scale = 1.0 / channels.max(1) as f64;
    for (i, d) in dst[..frames].iter_mut().enumerate() {
        let sum: f64 = chans[..channels].iter().map(|c| c[i]).sum();
        *d = (sum * scale) as f32;
    }
}
