//! The compensation pad after a follower's chain.

use std::f64::consts::PI;

/// How long a follower's compensation target holds still before its pad
/// follows it, seconds: a chain edit that reaches both sides swaps them a
/// little apart, and the target comes back by itself. Longer than the
/// master's ([`COMP_SETTLE_S`](super::COMP_SETTLE_S)), so a change the master's compensation
/// takes up never moves the pad.
pub(super) const PAD_SETTLE_S: f64 = 0.5;

// ---------------------------------------------------------------------------
// The compensation pad.

/// What a follower's pad does about a need of `want` device frames (the
/// master's chain and compensation less its own chain; negative: its own
/// is longer).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PadPlan {
    /// The pad's length: the need, within `0..=max`.
    pub target: usize,
    /// The master's compensation still grows to cover the follower's
    /// longer chain: shut until it has.
    pub short: bool,
    /// What neither covers, device frames: later than the master
    /// (positive: its chain is longer than the master's compensation can
    /// cover) or earlier (negative: the pad is at its most).
    pub late_frames: f64,
}

/// [`PadPlan`] for a need of `want` frames, a pad of at most `max` frames,
/// and whether the master's compensation can still grow.
pub fn pad_plan(want: f64, max: usize, comp_can_grow: bool) -> PadPlan {
    if want < -0.5 {
        PadPlan {
            target: 0,
            short: comp_can_grow,
            late_frames: if comp_can_grow { 0.0 } else { -want },
        }
    } else if want > max as f64 + 0.5 {
        PadPlan {
            target: max,
            short: false,
            late_frames: -(want - max as f64),
        }
    } else {
        PadPlan {
            target: want.round().max(0.0) as usize,
            short: false,
            late_frames: 0.0,
        }
    }
}

/// A delay of whole device frames after the follower's chain (interleaved
/// `i32`, exact), which pads its path to the master's chain latency.
///
/// The ring always keeps its whole capacity of history, so a new length
/// reads frames already there: a change fades the output out
/// (`PAD_FADE_MS`), switches at silence, and fades back in, as a chain
/// swap of another latency does. Muted, it fades out and stays shut. Open
/// at length 0 it passes the samples unchanged.
pub struct OutPad {
    ch: usize,
    cap: usize,
    buf: Vec<i32>,
    w: usize,
    len: usize,
    target: usize,
    muted: bool,
    /// The fade's position (`fade_len`: open) and length.
    g: usize,
    fade_len: usize,
}

impl OutPad {
    /// For `ch` channels, up to `max` frames of delay, fading over
    /// `fade_len` frames (allocates).
    pub fn new(ch: usize, max: usize, fade_len: usize) -> Self {
        let cap = max + 1;
        Self {
            ch: ch.max(1),
            cap,
            buf: vec![0; cap * ch.max(1)],
            w: 0,
            len: 0,
            target: 0,
            muted: false,
            g: fade_len.max(1),
            fade_len: fade_len.max(1),
        }
    }

    /// Its delay now, frames.
    pub fn delay(&self) -> usize {
        self.len
    }

    pub fn max(&self) -> usize {
        self.cap - 1
    }

    /// The length it moves to (through a fade), and whether it stays shut.
    pub fn set(&mut self, target: usize, muted: bool) {
        self.target = target.min(self.max());
        self.muted = muted;
    }

    /// Set the length at once (before it plays: no fade).
    pub fn jump(&mut self, len: usize) {
        self.len = len.min(self.max());
        self.target = self.len;
    }

    /// Discard samples from the previous stream without changing the delay.
    pub(super) fn clear_history(&mut self) {
        self.buf.fill(0);
    }

    /// Fully open (no fade running, not muted).
    pub fn open(&self) -> bool {
        self.g == self.fade_len && !self.muted && self.len == self.target
    }

    /// Delay `out` (interleaved frames) in place. Returns whether the
    /// length changed in it.
    pub fn process(&mut self, out: &mut [i32]) -> bool {
        let ch = self.ch;
        let mut switched = false;
        for frame in out.chunks_exact_mut(ch) {
            let at = self.w * ch;
            self.buf[at..at + ch].copy_from_slice(frame);
            let closing = self.muted || self.len != self.target;
            if closing {
                self.g = self.g.saturating_sub(1);
                if self.g == 0 && self.len != self.target {
                    self.len = self.target;
                    switched = true;
                }
            } else if self.g < self.fade_len {
                self.g += 1;
            }
            let r = (self.w + self.cap - self.len) % self.cap * ch;
            if self.g == self.fade_len {
                if self.len != 0 {
                    frame.copy_from_slice(&self.buf[r..r + ch]);
                }
            } else {
                let w = 0.5 - 0.5 * (PI * self.g as f64 / self.fade_len as f64).cos();
                for (c, x) in frame.iter_mut().enumerate() {
                    *x = (f64::from(self.buf[r + c]) * w).round() as i32;
                }
            }
            self.w = (self.w + 1) % self.cap;
        }
        switched
    }
}

/// The pad's fade out and in around a change of its length, ms.
pub(super) const PAD_FADE_MS: f64 = 5.0;
