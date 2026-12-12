//! The alignment delay: whole source frames in front of the master's stage,
//! changed under a cross-fade.

use super::limits::MAX_BLOCK_FRAMES;
use std::f64::consts::PI;

/// A source sample at most this large (−80 dBFS) counts as silence for a
/// shrink of the alignment ([`TeeHost::shrink_alignment_ms`](super::TeeHost::shrink_alignment_ms)).
pub const QUIET_LEVEL: f32 = 1e-4;

/// The cross-fade of an alignment change, and the fade-in after the delay
/// line's history restarts, ms.
pub const ALIGN_FADE_MS: f64 = 5.0;

// ---------------------------------------------------------------------------
// The alignment delay.

/// A delay line of whole source frames in front of the master's stage
/// (interleaved `f32`, as the processor's blocks).
///
/// - A change of the delay cross-fades from the old read point to the new
///   one over [`ALIGN_FADE_MS`].
/// - The history restarts when the DSP path stops taking blocks (Direct,
///   DSP off) or on a reset: frames older than the restart read as silence,
///   and the first real ones fade in, so no stale audio and no step plays.
/// - At a delay of zero (no fade) the block passes unchanged, bit for bit;
///   the history is still written so a later delay has it.
/// - It counts the silent frames at the end of its history
///   ([`Self::quiet_frames`]): a shrink of the alignment waits for them.
pub struct AlignDelay {
    channels: usize,
    /// Frames of history.
    cap: usize,
    buf: Vec<f32>,
    out: Vec<f32>,
    /// Frames written since the history restarted counting.
    w: u64,
    /// The first frame of real history (`None`: the next block restarts
    /// it).
    valid_from: Option<u64>,
    pub(super) delay: usize,
    /// The delay being faded from, and how far the fade is.
    pub(super) from: usize,
    fade_pos: usize,
    fade_len: usize,
    /// Silent frames ([`QUIET_LEVEL`]) at the end of the history
    /// (`u64::MAX` after a restart: the history reads as silence).
    quiet: u64,
}

impl AlignDelay {
    /// For `channels` channels, up to `max_delay` frames (allocates).
    pub fn new(channels: usize, max_delay: usize) -> Self {
        let channels = channels.max(1);
        let cap = max_delay + 1;
        Self {
            channels,
            cap,
            buf: vec![0.0; cap * channels],
            out: vec![0.0; MAX_BLOCK_FRAMES * channels],
            w: 0,
            valid_from: None,
            delay: 0,
            from: 0,
            fade_pos: 0,
            fade_len: 1,
            quiet: u64::MAX,
        }
    }

    /// Silent frames at the end of the history (saturating; `u64::MAX`
    /// right after a restart).
    pub fn quiet_frames(&self) -> u64 {
        self.quiet
    }

    /// Count `input`'s silent frames into [`Self::quiet`].
    fn note_quiet(&mut self, input: &[f32]) {
        let ch = self.channels;
        let frames = input.len() / ch;
        let last_loud = input
            .chunks_exact(ch)
            .rposition(|f| f.iter().any(|x| x.abs() > QUIET_LEVEL));
        self.quiet = match last_loud {
            None => self.quiet.saturating_add(frames as u64),
            Some(i) => (frames - 1 - i) as u64,
        };
    }

    /// The most frames it delays.
    pub fn max_delay(&self) -> usize {
        self.cap - 1
    }

    /// The delay applied once a fade in progress ends, frames.
    pub fn delay(&self) -> usize {
        self.delay
    }

    /// The most frames a block's output lags its input by now (the old
    /// delay during a cross-fade).
    pub fn held(&self) -> usize {
        self.delay.max(self.from)
    }

    /// The delay passes blocks unchanged.
    pub fn is_identity(&self) -> bool {
        self.delay == 0 && self.from == 0
    }

    /// Delay by `frames` (capped), cross-fading over `fade_len` frames.
    pub fn set_delay(&mut self, frames: usize, fade_len: usize) {
        let frames = frames.min(self.max_delay());
        if frames == self.delay {
            return;
        }
        // Mid-fade, the new fade starts from the delay the old one headed
        // for.
        self.from = self.delay;
        self.delay = frames;
        self.fade_len = fade_len.max(1);
        self.fade_pos = 0;
    }

    /// Restart the history (a reset): older frames read as silence.
    pub fn restart(&mut self) {
        self.valid_from = None;
        self.quiet = u64::MAX;
    }

    /// The gain of history frame `r`: 0 before the real history, then a
    /// fade-in.
    fn gain(&self, r: u64, vf: u64) -> f32 {
        if r < vf {
            return 0.0;
        }
        let k = (r - vf) as usize;
        if k >= self.fade_len {
            1.0
        } else {
            (0.5 - 0.5 * (PI * (k + 1) as f64 / self.fade_len as f64).cos()) as f32
        }
    }

    /// Run a block. `full`: the DSP path takes it (otherwise it passes
    /// unchanged and the history restarts at the next block that does).
    /// Returns the delayed block (or `input` itself).
    pub fn process<'a>(&'a mut self, input: &'a [f32], channels: usize, full: bool) -> &'a [f32] {
        let ch = self.channels;
        let frames = input.len() / ch;
        if !full || channels != ch || frames > MAX_BLOCK_FRAMES {
            self.restart();
            return input;
        }
        self.note_quiet(input);
        let vf = *self.valid_from.get_or_insert(self.w);
        let cap = self.cap as u64;
        if self.is_identity() {
            // Bit for bit, but the history keeps up.
            for (i, frame) in input.chunks_exact(ch).enumerate() {
                let at = ((self.w + i as u64) % cap) as usize * ch;
                self.buf[at..at + ch].copy_from_slice(frame);
            }
            self.w += frames as u64;
            return input;
        }
        for (i, frame) in input.chunks_exact(ch).enumerate() {
            let now = self.w;
            let at = (now % cap) as usize * ch;
            self.buf[at..at + ch].copy_from_slice(frame);
            let read = |d: usize, me: &Self| -> (usize, f32) {
                match now.checked_sub(d as u64) {
                    Some(r) => ((r % cap) as usize * ch, me.gain(r, vf)),
                    None => (0, 0.0),
                }
            };
            let (pn, gn) = read(self.delay, self);
            if self.from != self.delay {
                let (po, go) = read(self.from, self);
                self.fade_pos += 1;
                let t = self.fade_pos as f64 / self.fade_len as f64;
                let wn = (0.5 - 0.5 * (PI * t.min(1.0)).cos()) as f32;
                for c in 0..ch {
                    self.out[i * ch + c] =
                        (1.0 - wn) * go * self.buf[po + c] + wn * gn * self.buf[pn + c];
                }
                if self.fade_pos >= self.fade_len {
                    self.from = self.delay;
                }
            } else {
                for c in 0..ch {
                    self.out[i * ch + c] = gn * self.buf[pn + c];
                }
            }
            self.w += 1;
        }
        &self.out[..frames * ch]
    }
}
