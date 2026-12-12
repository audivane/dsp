//! The master volume inside a wired Harmonics path, and its Source point.
//!
//! The knob is a real gain where `volume_position` puts it (a pot before
//! the first played device, a device's own pot, or at the Source), so turning it up drives the simulated amp
//! harder, as a pot before a power amp does. A change ramps the linear gain
//! over [`KNOB_RAMP_S`] with a raised cosine: no click, and at the circuit
//! solvers' rates a slow operating-point move.
//!
//! The Source point is the virtual DAC's output: its own full scale, where
//! samples clip at `±1` as a real DAC's output stage does. Before the clip
//! it applies the learned virtual DAC headroom (the output's, [`crate::output::dac_headroom`])
//! and, with the volume digital, the knob. It records each block's input peak
//! (before both gains) for the chain to learn the headroom from.
//!
//! A knob that has played nothing yet jumps to a new level (nothing was
//! heard at the old one), so a stage built at one level and set to another
//! before its first block never ramps from the built level. A stage built
//! without a level ([`Knob::silent`]) plays silence until the first finite
//! level arrives.

pub mod load_gain;
pub mod protect;
pub mod real_pot;

use crate::math::db::db_to_lin;
use std::f64::consts::PI;

/// Ramp time of a knob or headroom change, s.
pub const KNOB_RAMP_S: f64 = 0.010;

/// The in-stage offset projected from the pair's playback ramp, with
/// the same output-rate frame cursor as the calibration in the mix.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct MatchTrim {
    from: f64,
    to: f64,
    to_gain: f64,
    pos: usize,
    len: usize,
    wait: usize,
}

impl Default for MatchTrim {
    fn default() -> Self {
        Self {
            from: 0.0,
            to: 0.0,
            to_gain: 1.0,
            pos: 0,
            len: 0,
            wait: 0,
        }
    }
}

impl MatchTrim {
    #[inline]
    pub(crate) fn db(&self, frame: usize) -> f64 {
        let pos = self.pos + (frame + 1).saturating_sub(self.wait);
        if self.from == self.to || pos >= self.len {
            self.to
        } else {
            let t = pos as f64 / self.len as f64;
            self.from + (self.to - self.from) * (0.5 - 0.5 * (PI * t).cos())
        }
    }

    #[inline]
    pub(crate) fn gain(&self, frame: usize) -> f64 {
        if self.from == self.to || self.pos + (frame + 1).saturating_sub(self.wait) >= self.len {
            self.to_gain
        } else {
            db_to_lin(self.db(frame))
        }
    }

    fn moving(&self) -> bool {
        self.from != self.to && (self.wait > 0 || self.pos + 1 < self.len)
    }

    fn advance(&mut self, frames: usize) {
        self.pos = (self.pos + frames.saturating_sub(self.wait)).min(self.len);
        self.wait = self.wait.saturating_sub(frames);
    }
}

/// A raised-cosine ramp of one linear gain, the same for every channel.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Knob {
    from: f64,
    to: f64,
    pos: usize,
    len: usize,
    ramp: usize,
    /// Whether a block has gone through it (until then a change jumps).
    played: bool,
    trim: MatchTrim,
}

impl Knob {
    /// Settled at `db` (`None`: silent until the first level arrives).
    pub fn new(db: Option<f64>, rate: f64) -> Self {
        let gain = db.filter(|v| v.is_finite()).map_or(0.0, db_to_lin);
        Self {
            from: gain,
            to: gain,
            pos: 0,
            len: 0,
            ramp: ((rate.max(8_000.0) * KNOB_RAMP_S).round() as usize).max(1),
            played: false,
            trim: MatchTrim::default(),
        }
    }

    /// Silent until the first level arrives.
    pub fn silent(rate: f64) -> Self {
        Self::new(None, rate)
    }

    /// The gain now (linear).
    #[inline]
    pub fn current(&self) -> f64 {
        self.frame(0)
    }

    /// The gain it is going to (linear).
    pub fn target(&self) -> f64 {
        self.to
    }

    pub(crate) fn trimmed_target(&self) -> f64 {
        self.to * self.trim.gain(0)
    }

    /// Whether it is moving (not settled at its target).
    pub(crate) fn is_ramping(&self) -> bool {
        self.pos < self.len || self.trim.moving()
    }

    #[inline]
    fn at(&self, pos: usize) -> f64 {
        if pos >= self.len {
            self.to
        } else {
            let t = pos as f64 / self.len as f64;
            self.from + (self.to - self.from) * (0.5 - 0.5 * (PI * t).cos())
        }
    }

    /// Ramp to `db` (a value that is not finite is ignored: the gain holds).
    /// Real-time safe.
    pub fn set_db(&mut self, db: f64) {
        if db.is_finite() {
            self.set_linear(db_to_lin(db));
        }
    }

    /// Ramp to `gain` (linear, finite, at least 0). Real-time safe.
    pub fn set_linear(&mut self, gain: f64) {
        if !gain.is_finite() || gain < 0.0 || gain == self.to {
            return;
        }
        let now = if self.played { self.at(self.pos) } else { gain };
        self.from = now;
        self.to = gain;
        self.pos = 0;
        self.len = if now == gain { 0 } else { self.ramp };
    }

    /// Jump to the target (a reset: the stage starts over).
    pub fn settle(&mut self) {
        self.from = self.to;
        self.pos = 0;
        self.len = 0;
    }

    /// Multiply every channel by the ramp, then advance it by the block.
    pub fn apply(&mut self, chans: &mut [&mut [f64]]) {
        let frames = chans.iter().map(|c| c.len()).max().unwrap_or(0);
        if !self.is_ramping() {
            let g = self.current();
            if g != 1.0 {
                for chan in chans.iter_mut() {
                    for x in chan.iter_mut() {
                        *x *= g;
                    }
                }
            }
        } else {
            for chan in chans.iter_mut() {
                for (i, x) in chan.iter_mut().enumerate() {
                    *x *= self.frame(i);
                }
            }
        }
        self.advance(frames);
    }

    /// The gain of the next frame, then one frame on.
    #[inline]
    pub(crate) fn step(&mut self) -> f64 {
        let g = self.frame(0);
        self.advance(1);
        g
    }

    fn advance(&mut self, frames: usize) {
        self.played |= frames > 0;
        self.trim.advance(frames);
        if self.pos < self.len {
            self.pos = (self.pos + frames).min(self.len);
        }
    }

    /// Settled at exactly `gain`.
    fn is_settled_at(&self, gain: f64) -> bool {
        !self.is_ramping() && self.current() == gain
    }

    pub(crate) fn set_trim(&mut self, trim: MatchTrim) {
        self.trim = trim;
    }

    /// The gain of frame `i` of the current block (before [`Self::advance`]).
    #[inline]
    fn frame(&self, i: usize) -> f64 {
        self.at(self.pos + i) * self.trim.gain(i)
    }
}

/// The virtual DAC at the Harmonics entry (module docs).
#[derive(Clone, Debug, PartialEq)]
pub struct SourcePoint {
    /// The knob, with the volume digital (at the Source).
    pub(crate) knob: Option<Knob>,
    /// The learned headroom's gain (its target; [`Self::gain`] plays it).
    pub(crate) headroom: Knob,
    /// Headroom times knob, ramped as one: a knob change and a headroom
    /// change at once never play above both ends.
    gain: Knob,
    /// Largest `|x|` of the input since the last [`Self::take_peak`].
    peak: f64,
    /// Samples clipped at full scale since the last [`Self::take_clips`].
    clips: u64,
    /// Whether it clips at full scale (playback; off for analysis).
    pub(crate) clip: bool,
}

impl SourcePoint {
    pub(crate) fn new(knob: Option<Knob>, rate: f64) -> Self {
        let mut gain = Knob::new(Some(0.0), rate);
        let g = knob.as_ref().map_or(1.0, Knob::target);
        gain.from = g;
        gain.to = g;
        Self {
            knob,
            headroom: Knob::new(Some(0.0), rate),
            gain,
            peak: 0.0,
            clips: 0,
            clip: false,
        }
    }

    pub(crate) fn set_knob(&mut self, volume_db: f64, trim: MatchTrim) {
        if let Some(k) = &mut self.knob {
            k.set_db(volume_db);
            self.gain.set_trim(trim);
        }
    }

    pub(crate) fn volume_point_gain(&self) -> f64 {
        self.headroom.target()
            * self.knob.as_ref().map_or(1.0, Knob::target)
            * self.gain.trim.gain(0)
    }

    /// The ramp it plays from its next frame: its gain once it takes the
    /// targets it holds (what [`Self::process`] does first).
    pub(crate) fn ramp_ahead(&self) -> Knob {
        let mut gain = self.gain;
        gain.set_linear(self.headroom.target() * self.knob.as_ref().map_or(1.0, Knob::target));
        gain
    }

    pub(crate) fn process(&mut self, chans: &mut [&mut [f64]]) {
        let frames = chans.iter().map(|c| c.len()).max().unwrap_or(0);
        let mut peak = self.peak;
        let mut clips = 0;
        // The knob and the headroom only hold targets: their product is
        // the one ramp played.
        let target = self.headroom.target() * self.knob.as_ref().map_or(1.0, Knob::target);
        self.gain.set_linear(target);
        let unity = !self.clip && self.gain.is_settled_at(1.0);
        for chan in chans.iter_mut() {
            for (i, x) in chan.iter_mut().enumerate() {
                if x.is_finite() {
                    peak = peak.max(x.abs());
                }
                if unity {
                    continue;
                }
                let y = *x * self.gain.frame(i);
                *x = if !self.clip {
                    y
                } else if !y.is_finite() {
                    0.0
                } else {
                    if y.abs() > 1.0 {
                        clips += 1;
                    }
                    y.clamp(-1.0, 1.0)
                };
            }
        }
        self.peak = peak;
        self.clips += clips;
        self.gain.advance(frames);
        self.headroom.advance(frames);
        if let Some(k) = &mut self.knob {
            k.advance(frames);
        }
    }

    pub(crate) fn take_peak(&mut self) -> f64 {
        std::mem::take(&mut self.peak)
    }

    /// The headroom cut now, dB (at least 0).
    pub(crate) fn headroom_db(&self) -> f64 {
        let g = self.headroom.current();
        if g > 0.0 {
            (-20.0 * g.log10()).max(0.0)
        } else {
            0.0
        }
    }

    /// Its gain (headroom times knob) is moving, or a target it holds is
    /// not played yet.
    pub(crate) fn ramping(&self) -> bool {
        let target = self.headroom.target() * self.knob.as_ref().map_or(1.0, Knob::target);
        self.gain.is_ramping() || self.gain.target() != target
    }

    pub(crate) fn take_clips(&mut self) -> u64 {
        std::mem::take(&mut self.clips)
    }

    pub(crate) fn reset(&mut self) {
        self.peak = 0.0;
        self.clips = 0;
        self.headroom.settle();
        if let Some(k) = &mut self.knob {
            k.settle();
        }
        self.gain.to = self.headroom.target() * self.knob.as_ref().map_or(1.0, Knob::target);
        self.gain.settle();
    }
}

#[cfg(test)]
mod tests;
