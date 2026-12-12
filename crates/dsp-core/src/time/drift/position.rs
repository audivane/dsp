//! Device readings and the source positions of the device frames they carry.

use super::MAP_LEN;

/// One device reading: how many frames the device has been given, how many
/// of those are still queued ahead of the DAC, and when that was read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reading {
    /// Device frames written since the stream started.
    pub written: u64,
    /// Device frames queued ahead of the DAC (the ALSA delay).
    pub delay: i64,
    /// When the delay was read, ns, on one clock for every device
    /// (`CLOCK_MONOTONIC`).
    pub time_ns: i64,
}

impl Reading {
    /// The device frame at the DAC (`written − delay`), or `None` when the
    /// delay is negative or more than written (an xrun).
    pub fn played(&self) -> Option<u64> {
        u64::try_from(self.delay)
            .ok()
            .and_then(|d| self.written.checked_sub(d))
    }
}

/// Source positions of device frames: two entries per period written, its
/// first and its last frame with the source positions (64.64 source
/// frames) they carry, linear in between. The curvature ε adds within one
/// period is below 1e-7 frames. Keeping the last frame too means a skip
/// (a jump in source position between periods) never falls inside a span,
/// and every frame written is covered without extrapolation.
#[derive(Clone, Debug)]
pub struct PositionMap {
    frames: [u64; MAP_LEN],
    pos: [i128; MAP_LEN],
    /// Entries held (at most `MAP_LEN`).
    len: usize,
    /// Index the next entry goes to.
    head: usize,
}

impl Default for PositionMap {
    fn default() -> Self {
        Self::new()
    }
}

impl PositionMap {
    pub fn new() -> Self {
        Self {
            frames: [0; MAP_LEN],
            pos: [0; MAP_LEN],
            len: 0,
            head: 0,
        }
    }

    /// Forget every entry (a reopen or a reset).
    pub fn clear(&mut self) {
        self.len = 0;
        self.head = 0;
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The `i`-th newest entry (0 is the newest).
    fn entry(&self, i: usize) -> (u64, i128) {
        let j = (self.head + MAP_LEN - 1 - i) % MAP_LEN;
        (self.frames[j], self.pos[j])
    }

    /// Device frame `frame` carries source position `pos` (64.64 source
    /// frames). Frames must increase; an entry at or before the newest one
    /// replaces the history (a discontinuity).
    pub fn push(&mut self, frame: u64, pos: i128) {
        if self.len > 0 && frame <= self.entry(0).0 {
            self.clear();
        }
        self.frames[self.head] = frame;
        self.pos[self.head] = pos;
        self.head = (self.head + 1) % MAP_LEN;
        self.len = (self.len + 1).min(MAP_LEN);
    }

    /// Shift every recorded position by `delta` (a skip of whole source
    /// frames: what was recorded plays `delta` later in the source).
    pub fn shift(&mut self, delta: i128) {
        for p in &mut self.pos {
            *p += delta;
        }
    }

    /// The source position of device frame `frame` (64.64): interpolated
    /// between the entries around it (the newest entry itself included),
    /// `None` outside the entries.
    pub fn source_at(&self, frame: u64) -> Option<i128> {
        if self.len == 0 {
            return None;
        }
        let (f1, p1) = self.entry(0);
        if frame == f1 {
            return Some(p1);
        }
        if frame > f1 {
            return None;
        }
        for i in 1..self.len {
            let (fa, pa) = self.entry(i);
            if frame >= fa {
                let (fb, pb) = self.entry(i - 1);
                return Some(lerp(fa, pa, fb, pb, frame));
            }
        }
        None
    }
}

/// `pa + (pb − pa) (x − fa) / (fb − fa)`, rounded, in `i128`.
fn lerp(fa: u64, pa: i128, fb: u64, pb: i128, x: u64) -> i128 {
    let span = i128::from(fb - fa);
    let dx = i128::from(x) - i128::from(fa);
    // (pb − pa) is at most a period of source frames (< 2^80), dx < 2^40.
    pa + ((pb - pa) * dx + span / 2).div_euclid(span)
}
