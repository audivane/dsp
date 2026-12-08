//! The source fade of a stage call: gaps and restarts.

use std::f64::consts::PI;

/// A raised-cosine gain on the stage's source frames (gaps and restarts).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct SourceFade {
    /// Gain at the next frame, before this frame's step.
    pub(super) from: f64,
    /// Frames into the fade-in (`len` = done, gain 1).
    pub(super) pos: usize,
    pub(super) len: usize,
    /// New real frames silenced before the fade-in starts (they went to
    /// the raw block's fade-out instead: each frame plays on one side).
    pub(super) mute: usize,
}

impl SourceFade {
    pub(super) fn open(len: usize) -> Self {
        Self {
            from: 1.0,
            pos: len,
            len,
            mute: 0,
        }
    }

    pub(super) fn is_open(&self) -> bool {
        self.pos >= self.len && self.from == 1.0 && self.mute == 0
    }

    /// Fade in from silence.
    pub(super) fn restart(&mut self) {
        self.from = 0.0;
        self.pos = 0;
        self.mute = 0;
    }

    fn gain_at(&self, pos: usize) -> f64 {
        if pos >= self.len {
            return 1.0;
        }
        let t = (pos + 1) as f64 / self.len as f64;
        self.from + (1.0 - self.from) * (0.5 - 0.5 * (PI * t).cos())
    }

    /// Apply to a call's source, `ext[..hold + n]`: the `hold` frames held
    /// back from earlier calls, then the `n` new ones, the first `valid`
    /// real. The fade-in runs over the new real frames. With `underfeed`,
    /// the frames before the gap (at `hold + valid`) fade out over the fade
    /// length, held-back frames included, so a gap at the call's very start
    /// still fades; after it, silence, and a fade-in from the next frames
    /// on. Returns whether it faded out.
    pub(super) fn apply(
        &mut self,
        ext: &mut [Vec<f64>],
        hold: usize,
        n: usize,
        valid: usize,
        underfeed: bool,
    ) -> bool {
        let valid = valid.min(n);
        if !self.is_open() {
            let real = if underfeed { valid } else { n };
            let muted = real.min(self.mute);
            for c in ext.iter_mut() {
                c[hold..hold + muted].fill(0.0);
            }
            self.mute -= muted;
            for i in muted..real {
                let g = self.gain_at(self.pos + i - muted);
                if g != 1.0 {
                    for c in ext.iter_mut() {
                        c[hold + i] *= g;
                    }
                }
            }
            self.pos = (self.pos + real - muted).min(self.len);
            if self.pos >= self.len {
                self.from = 1.0;
            }
        }
        if !underfeed {
            return false;
        }
        let gap = hold + valid;
        let start = gap.saturating_sub(self.len);
        let span = (gap - start) as f64;
        for c in ext.iter_mut() {
            for (j, x) in c[start..gap].iter_mut().enumerate() {
                let t = (j + 1) as f64 / span;
                *x *= 0.5 + 0.5 * (PI * t).cos();
            }
            c[gap..hold + n].fill(0.0);
        }
        self.restart();
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_gap_fades_out_before_it_and_in_after_it() {
        let len = 8;
        let mut f = SourceFade::open(len);
        // Held back: `len` frames, then 32 new ones.
        let mut ext = vec![vec![1.0; len + 32]];
        // Steady: untouched.
        assert!(!f.apply(&mut ext, len, 32, 32, false));
        assert!(ext[0].iter().all(|&x| x == 1.0));
        // A gap 20 frames into the new ones (index 28): fades from 20 to
        // 28, zeros after.
        assert!(f.apply(&mut ext, len, 32, 20, true));
        assert!(ext[0][..20].iter().all(|&x| x == 1.0));
        assert!(ext[0][20..27].windows(2).all(|w| w[1] < w[0]));
        assert!(ext[0][27].abs() < 1e-15);
        assert!(ext[0][28..].iter().all(|&x| x == 0.0));
        // Then a fade-in from silence over `len` new frames.
        let mut ext = vec![vec![1.0; len + 32]];
        f.apply(&mut ext, len, 32, 32, false);
        assert!(
            ext[0][..len].iter().all(|&x| x == 1.0),
            "held back: untouched"
        );
        assert!(ext[0][len] > 0.0 && ext[0][len] < 0.1);
        assert!(ext[0][len..2 * len].windows(2).all(|w| w[1] > w[0]));
        assert!(ext[0][2 * len - 1..].iter().all(|&x| x == 1.0));
        assert!(f.is_open());
    }

    #[test]
    fn padding_reported_as_a_gap_keeps_the_fade_in_pending() {
        let len = 8;
        let mut f = SourceFade::open(len);
        let mut ext = vec![vec![1.0; len + 32]];
        assert!(f.apply(&mut ext, len, 32, 20, true));
        // Calls of padding only (a source's end): the fade-in waits.
        for _ in 0..4 {
            let mut ext = vec![vec![0.0; len + 32]];
            assert!(f.apply(&mut ext, len, 32, 0, true));
            assert!(ext[0].iter().all(|&x| x == 0.0));
        }
        // The next real frames ramp in from silence.
        let mut ext = vec![vec![1.0; len + 32]];
        f.apply(&mut ext, len, 32, 32, false);
        assert!(ext[0][len] > 0.0 && ext[0][len] < 0.1);
        assert!(f.is_open());
        // Padding not reported as a gap is the fade-in's frames: after
        // `len` of it, real frames come in at full gain.
        let mut ext = vec![vec![1.0; len + 32]];
        assert!(f.apply(&mut ext, len, 32, 20, true));
        let mut ext = vec![vec![0.0; len + 32]];
        assert!(!f.apply(&mut ext, len, 32, 0, false));
        assert!(f.is_open());
    }
}
