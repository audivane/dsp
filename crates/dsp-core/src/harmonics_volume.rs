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
//! it applies the learned virtual DAC headroom (the output's, [`crate::dac_headroom`])
//! and, with the volume digital, the knob. It records each block's input peak
//! (before both gains) for the chain to learn the headroom from.
//!
//! A knob that has played nothing yet jumps to a new level (nothing was
//! heard at the old one), so a stage built at one level and set to another
//! before its first block never ramps from the built level. A stage built
//! without a level ([`Knob::silent`]) plays silence until the first finite
//! level arrives.

use crate::db_to_lin;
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

/// Ramp time of a load calibration that lowers the level, s.
pub const LOAD_GAIN_FALL_S: f64 = 0.1;
/// Ramp time of a load calibration that raises the level, s: the slow rise
/// of every level increase ([`crate::dac_headroom::SWITCH_FALL_SECONDS`]).
pub const LOAD_GAIN_RISE_S: f64 = crate::dac_headroom::SWITCH_FALL_SECONDS;
/// The largest load calibration applied either way, dB (a 600 ohm load on
/// a tube output stage needs about +26.5).
pub const LOAD_GAIN_MAX_DB: f64 = 30.0;

/// A load calibration as applied: within [`LOAD_GAIN_MAX_DB`], 0 when not
/// finite.
#[inline]
pub fn load_gain_db(db: f64) -> f64 {
    if db.is_finite() {
        db.clamp(-LOAD_GAIN_MAX_DB, LOAD_GAIN_MAX_DB)
    } else {
        0.0
    }
}

/// Initial reserve for a load released without a measurement, in dB.
const UNMEASURED_LOAD_RESERVE_DB: f64 = 20.0;

/// A correction and the identities it was measured for. The unclamped
/// correction also tells us the expected residual level after clamping.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct LoadCalibration {
    pub key: u64,
    pub system: u64,
    pub load: u64,
    pub required_db: Option<f64>,
}

impl LoadCalibration {
    pub fn target_db(self) -> f64 {
        load_gain_db(self.required_db.unwrap_or(0.0))
    }

    /// Land a result only on the chain built for it.
    pub fn land(&mut self, key: u64, required_db: Option<f64>) -> bool {
        let required_db = required_db.filter(|db| db.is_finite());
        if key == 0 || self.key != key || self.required_db == required_db {
            return false;
        }
        self.required_db = required_db;
        true
    }

    pub fn edits_load(self, old: Self) -> bool {
        self.system != 0 && self.system == old.system && self.load != old.load
    }

    /// The incoming correction that preserves the outgoing residual level
    /// on the calibrated reference signal. A timeout has no known residual;
    /// start conservatively below unity until a keyed result can tell us more.
    /// This model describes the measured reference. It cannot bound the
    /// sample peaks of different material. The output limiter remains last.
    pub fn entry_db(self, old: Self, outgoing_db: f64, incoming_trim_db: f64) -> f64 {
        if self.key == old.key {
            return outgoing_db - incoming_trim_db;
        }
        let residual = match old.required_db {
            Some(required) => outgoing_db - required,
            None => outgoing_db.min(0.0) - UNMEASURED_LOAD_RESERVE_DB,
        };
        let correction = residual - incoming_trim_db;
        match self.required_db {
            // The target is capped. With two measurements the entry gain
            // can be outside that cap while preserving the reference level.
            Some(required) if old.required_db.is_some() => required + correction,
            Some(required) => (required + correction).min(LOAD_GAIN_MAX_DB),
            None => correction.min(-UNMEASURED_LOAD_RESERVE_DB),
        }
    }
}

/// `N` load calibration gains on one timeline: a change ramps in dB with a
/// raised cosine, over [`LOAD_GAIN_RISE_S`] when any gain rises and
/// [`LOAD_GAIN_FALL_S`] otherwise, so the gains move together (an A/B
/// pair's sides stay matched through it) and a rise never outruns the
/// slow rise. Before it first plays it takes a new value at once.
/// Real-time safe.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CalibrationRamp<const N: usize> {
    db: [f64; N],
    from: [f64; N],
    to: [f64; N],
    lin: [f64; N],
    pos: usize,
    len: usize,
    wait: usize,
    primed: bool,
}

impl<const N: usize> Default for CalibrationRamp<N> {
    fn default() -> Self {
        Self {
            db: [0.0; N],
            from: [0.0; N],
            to: [0.0; N],
            lin: [1.0; N],
            pos: 0,
            len: 0,
            wait: 0,
            primed: false,
        }
    }
}

impl<const N: usize> CalibrationRamp<N> {
    /// Go to `db` (each through [`load_gain_db`]) with frames at `rate` Hz.
    pub fn set_db(&mut self, db: [f64; N], rate: f64) {
        self.set_levels_db(db.map(load_gain_db), rate, N, None);
    }

    /// Set prevalidated dB gains. Only the first `audible` entries
    /// determine whether a slow rise is needed.
    pub(crate) fn set_levels_db(
        &mut self,
        to: [f64; N],
        rate: f64,
        audible: usize,
        seconds: Option<f64>,
    ) {
        if to == self.to {
            return;
        }
        self.to = to;
        self.wait = 0;
        if !self.primed {
            self.settle();
            return;
        }
        let rises = (0..audible).any(|k| to[k] > self.db[k]);
        let seconds = seconds.unwrap_or(if rises {
            LOAD_GAIN_RISE_S
        } else {
            LOAD_GAIN_FALL_S
        });
        self.from = self.db;
        self.pos = 0;
        self.len = ((seconds * rate).round() as usize).max(1);
    }

    /// Install a starting gain before the path is audible, or freeze it
    /// at the current frame when a newer edit supersedes it.
    pub(crate) fn seed(&mut self, db: [f64; N]) {
        self.to = db;
        self.settle();
        self.primed = true;
    }

    /// The gains of the last frame played, in dB.
    pub(crate) fn current_db(&self) -> [f64; N] {
        self.db
    }

    /// The gains it is going to, dB.
    pub fn target_db(&self) -> [f64; N] {
        self.to
    }

    /// It is moving.
    #[inline]
    pub fn moving(&self) -> bool {
        self.wait > 0 || self.pos < self.len
    }

    /// The linear gains now.
    #[inline]
    pub fn gains(&self) -> [f64; N] {
        self.lin
    }

    /// Advance one frame and return the linear gains.
    #[inline]
    pub fn next_frame(&mut self) -> [f64; N] {
        self.primed = true;
        if self.wait > 0 {
            self.wait -= 1;
        } else if self.pos < self.len {
            self.pos += 1;
            if self.pos >= self.len {
                self.db = self.to;
            } else {
                let t = self.pos as f64 / self.len as f64;
                let shape = 0.5 - 0.5 * (PI * t).cos();
                for k in 0..N {
                    self.db[k] = self.from[k] + (self.to[k] - self.from[k]) * shape;
                }
            }
            self.lin = self.db.map(db_to_lin);
        }
        self.lin
    }

    /// Settle at the target (a new stream, or not played yet).
    pub fn settle(&mut self) {
        self.db = self.to;
        self.from = self.to;
        self.lin = self.to.map(db_to_lin);
        self.pos = 0;
        self.len = 0;
        self.wait = 0;
    }
}

impl CalibrationRamp<4> {
    /// Freeze the calibration without interrupting a trim already sent
    /// to a physical knob. The trim is the difference between two tracks.
    pub(crate) fn freeze_load(&mut self, held: [bool; 2]) {
        for (side, held) in held.into_iter().enumerate() {
            if held {
                let cal = side + 2;
                for db in [&mut self.from, &mut self.to] {
                    db[side] += self.db[cal] - db[cal];
                    db[cal] = self.db[cal];
                }
            }
        }
    }

    pub(crate) fn match_trim(&self, side: usize, lead: usize) -> MatchTrim {
        let to = self.to[side] - self.to[side + 2];
        MatchTrim {
            from: self.from[side] - self.from[side + 2],
            to,
            to_gain: db_to_lin(to),
            pos: self.pos + lead.saturating_sub(self.wait),
            len: self.len,
            wait: self.wait.saturating_sub(lead),
        }
    }

    pub(crate) fn trim_changes(&self, to: [f64; 4], in_stage: [bool; 2]) -> bool {
        (0..2).any(|k| {
            in_stage[k] && ((self.db[k] - self.db[k + 2]) - (to[k] - to[k + 2])).abs() > 1e-9
        })
    }

    pub(crate) fn delay_start(&mut self, frames: usize) {
        if self.moving() {
            self.wait = frames;
        }
    }

    pub(crate) fn has_played(&self) -> bool {
        self.primed
    }
}

/// Output calibration applies a gain for the current load at the end of the
/// stage. A new measurement updates the gain live
/// ([`crate::harmonics::Harmonics::set_load_calibration_db`]) and ramped
/// ([`CalibrationRamp`]), so a new value never steps and a rise takes the
/// slow rise. A stage that has not played yet takes it at once.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct LoadGain(CalibrationRamp<1>);

impl LoadGain {
    /// Go to `db` with the stage at `rate` (Hz). Real-time safe.
    pub fn set_db(&mut self, db: f64, rate: f64) {
        self.0.set_db([db], rate);
    }

    pub(crate) fn seed_db(&mut self, db: f64) {
        self.0.seed([db]);
    }

    pub(crate) fn current_db(&self) -> f64 {
        self.0.current_db()[0]
    }

    pub(crate) fn process_tap(&mut self, samples: &mut [f32]) {
        let gain = self.current() as f32;
        if self.moving() {
            for sample in samples {
                *sample *= self.0.next_frame()[0] as f32;
            }
        } else if gain != 1.0 {
            for sample in samples {
                *sample *= gain;
            }
        }
    }

    /// The gain it is going to, linear.
    pub fn target(&self) -> f64 {
        db_to_lin(self.0.target_db()[0])
    }

    /// Play it on `chans`. Real-time safe.
    pub fn process(&mut self, chans: &mut [&mut [f64]]) {
        let frames = chans.first().map_or(0, |c| c.len());
        if !self.0.moving() {
            self.0.primed = true;
            let g = self.0.gains()[0];
            if g != 1.0 {
                for chan in chans.iter_mut() {
                    for x in chan.iter_mut() {
                        *x *= g;
                    }
                }
            }
            return;
        }
        for i in 0..frames {
            let g = self.0.next_frame()[0];
            for chan in chans.iter_mut() {
                chan[i] *= g;
            }
        }
    }

    /// Settle at the target (a new stream).
    pub fn settle(&mut self) {
        self.0.settle();
    }

    /// The gain of the last frame played, linear (its target before it
    /// first plays).
    pub fn current(&self) -> f64 {
        self.0.gains()[0]
    }

    /// It is moving.
    pub fn moving(&self) -> bool {
        self.0.moving()
    }
}

/// Margin below the amp's clip point that protection keeps, dB (rail sag
/// under load, overs the probe's steady sine does not show).
pub const AMP_PROTECTION_MARGIN_DB: f64 = 1.0;
/// Compression of the amp's fundamental that counts as its rails, dB.
pub const AMP_CLIP_COMPRESSION_DB: f64 = 0.5;
/// The protection limiter's look-ahead, s (its latency).
pub const AMP_LIMITER_LOOKAHEAD_S: f64 = 0.002;
/// The protection limiter's release time constant, s.
pub const AMP_LIMITER_RELEASE_S: f64 = 0.050;

/// Amp protection at the volume point (`HarmonicsConfig::amp_protection`):
/// a look-ahead peak limiter after the knob at the clip level.
#[derive(Clone, Debug, PartialEq)]
pub struct AmpProtect(pub PeakLimiter);

impl AmpProtect {
    /// The knob level from which protection acts, dB.
    pub fn from_db(&self) -> f64 {
        self.0.from_db
    }

    pub fn latency_frames(&self) -> usize {
        self.0.lookahead
    }

    pub(crate) fn process(&mut self, chans: &mut [&mut [f64]]) {
        self.0.process(chans);
    }

    pub(crate) fn reset(&mut self) {
        self.0.reset();
    }

    /// The same protection for `channels` channels (a stage split into
    /// lanes: each lane limits its own).
    pub(crate) fn for_channels(&self, channels: usize) -> Self {
        let l = &self.0;
        Self(PeakLimiter::new(
            l.ceiling,
            l.from_db,
            l.lookahead,
            l.release,
            channels,
        ))
    }
}

/// A linked look-ahead peak limiter: every channel's output stays at or
/// below `ceiling`. The gain is the minimum of what the next `lookahead`
/// frames need, averaged over `lookahead` frames (each value in the average
/// covers the frame it applies to, so the average does too, and it reaches
/// a new minimum over the look-ahead: no step), then released slowly. All
/// memory is allocated at construction.
#[derive(Clone, Debug, PartialEq)]
pub struct PeakLimiter {
    ceiling: f64,
    from_db: f64,
    lookahead: usize,
    release: f64,
    delay: Vec<Vec<f64>>,
    pos: usize,
    /// Monotonic deque of `(frame, needed gain)`, a ring.
    queue: Vec<(u64, f64)>,
    head: usize,
    len: usize,
    /// The last `lookahead` minima and their sum.
    boxed: Vec<f64>,
    box_sum: f64,
    box_pos: usize,
    frame: u64,
    gain: f64,
    /// Smallest gain since the last [`Self::take_reduction`].
    least: f64,
}

impl PeakLimiter {
    pub fn new(
        ceiling: f64,
        from_db: f64,
        lookahead: usize,
        release: f64,
        channels: usize,
    ) -> Self {
        let lookahead = lookahead.max(1);
        Self {
            ceiling,
            from_db,
            lookahead,
            release,
            delay: vec![vec![0.0; lookahead]; channels],
            pos: 0,
            queue: vec![(0, 1.0); lookahead + 2],
            head: 0,
            len: 0,
            boxed: vec![1.0; lookahead],
            box_sum: lookahead as f64,
            box_pos: 0,
            frame: 0,
            gain: 1.0,
            least: 1.0,
        }
    }

    /// For a stage at `rate`: look-ahead and release from the constants.
    pub fn at_rate(ceiling: f64, from_db: f64, rate: f64, channels: usize) -> Self {
        let lookahead = (rate * AMP_LIMITER_LOOKAHEAD_S).ceil() as usize;
        let release = 1.0 - (-1.0 / (rate * AMP_LIMITER_RELEASE_S)).exp();
        Self::new(ceiling, from_db, lookahead, release, channels)
    }

    pub fn reset(&mut self) {
        for d in &mut self.delay {
            d.fill(0.0);
        }
        self.pos = 0;
        self.head = 0;
        self.len = 0;
        self.boxed.fill(1.0);
        self.box_sum = self.lookahead as f64;
        self.box_pos = 0;
        self.frame = 0;
        self.gain = 1.0;
    }

    /// The largest gain reduction since the last call, dB.
    pub fn take_reduction_db(&mut self) -> f64 {
        let r = -20.0 * self.least.max(1e-12).log10();
        self.least = self.gain;
        r
    }

    fn push_need(&mut self, need: f64) {
        let cap = self.queue.len();
        while self.len > 0 {
            let back = (self.head + self.len - 1) % cap;
            if self.queue[back].1 >= need {
                self.len -= 1;
            } else {
                break;
            }
        }
        let at = (self.head + self.len) % cap;
        self.queue[at] = (self.frame, need);
        self.len += 1;
        // Keep the window `frame - lookahead ..= frame`.
        let oldest = self.frame.saturating_sub(self.lookahead as u64);
        while self.len > 0 && self.queue[self.head].0 < oldest {
            self.head = (self.head + 1) % cap;
            self.len -= 1;
        }
    }

    pub(crate) fn process(&mut self, chans: &mut [&mut [f64]]) {
        let frames = chans.iter().map(|c| c.len()).min().unwrap_or(0);
        for i in 0..frames {
            let mut peak = 0.0f64;
            for c in chans.iter() {
                let v = c[i];
                if v.is_finite() {
                    peak = peak.max(v.abs());
                }
            }
            let need = if peak > self.ceiling {
                self.ceiling / peak
            } else {
                1.0
            };
            self.push_need(need);
            let min = self.queue[self.head].1;
            self.box_sum += min - self.boxed[self.box_pos];
            self.boxed[self.box_pos] = min;
            self.box_pos = (self.box_pos + 1) % self.lookahead;
            // Every minimum in the box covers the frame leaving the delay
            // now (each window spans it), so their average does: the
            // output stays at the ceiling, and a new minimum is reached
            // over the look-ahead (a ramp, never a step).
            let target = (self.box_sum / self.lookahead as f64).clamp(0.0, 1.0);
            self.gain = if target < self.gain {
                target
            } else {
                self.gain + (target - self.gain) * self.release
            };
            self.least = self.least.min(self.gain);
            for (c, d) in chans.iter_mut().zip(&mut self.delay) {
                let x = c[i];
                c[i] = d[self.pos] * self.gain;
                d[self.pos] = if x.is_finite() { x } else { 0.0 };
            }
            self.pos = (self.pos + 1) % self.lookahead;
            self.frame += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ramp_is_monotone_and_bounded() {
        let mut k = Knob::new(Some(-40.0), 48_000.0);
        k.apply(&mut [&mut [1.0][..]]);
        k.set_db(-6.0);
        let mut buf = vec![1.0; 2_000];
        k.apply(&mut [&mut buf]);
        let lo = db_to_lin(-40.0);
        let hi = db_to_lin(-6.0);
        assert!(buf.windows(2).all(|w| w[1] >= w[0]));
        assert!(buf.iter().all(|&g| g >= lo - 1e-15 && g <= hi + 1e-15));
        assert_eq!(*buf.last().unwrap(), hi);
    }

    #[test]
    fn silent_until_a_level_arrives() {
        let mut k = Knob::silent(48_000.0);
        let mut buf = vec![1.0; 64];
        k.apply(&mut [&mut buf]);
        assert!(buf.iter().all(|&x| x == 0.0));
        k.set_db(f64::NAN);
        let mut buf = vec![1.0; 64];
        k.apply(&mut [&mut buf]);
        assert!(buf.iter().all(|&x| x == 0.0));
        k.set_db(-20.0);
        let mut buf = vec![1.0; 1_000];
        k.apply(&mut [&mut buf]);
        assert!(buf[0] < 1e-3 && (buf[999] - 0.1).abs() < 1e-12);
    }

    #[test]
    fn a_change_mid_ramp_starts_from_where_it_is() {
        let mut k = Knob::new(Some(0.0), 48_000.0);
        k.apply(&mut [&mut [1.0][..]]);
        k.set_db(-60.0);
        let mut buf = vec![1.0; 240];
        k.apply(&mut [&mut buf]);
        let mid = k.current();
        k.set_db(0.0);
        let mut next = vec![1.0; 1];
        k.apply(&mut [&mut next]);
        assert!((next[0] - mid).abs() < 1e-6);
    }

    #[test]
    fn a_knob_that_played_nothing_jumps() {
        let mut k = Knob::new(Some(0.0), 48_000.0);
        k.set_db(-40.0);
        let mut buf = vec![1.0; 4];
        k.apply(&mut [&mut buf]);
        assert!(buf.iter().all(|&g| g == db_to_lin(-40.0)));
        k.set_db(0.0);
        let mut buf = vec![1.0; 4];
        k.apply(&mut [&mut buf]);
        assert!(buf[3] < 0.02, "{buf:?}");
    }

    #[test]
    fn source_clips_at_full_scale_and_counts_peaks_before_gain() {
        let mut s = SourcePoint::new(Some(Knob::new(Some(-6.0), 48_000.0)), 48_000.0);
        s.clip = true;
        let mut buf = vec![3.0, -3.0, 0.5, f64::NAN];
        s.process(&mut [&mut buf]);
        assert_eq!(buf[0], 1.0);
        assert_eq!(buf[1], -1.0);
        assert!((buf[2] - 0.5 * db_to_lin(-6.0)).abs() < 1e-12);
        assert_eq!(buf[3], 0.0);
        assert_eq!(s.take_peak(), 3.0);
        assert_eq!(s.take_clips(), 2);
    }

    /// The review's case: with 12 dB of headroom learnt, turning a
    /// Source-position knob from 0 to -12 dB lowers the knob and raises the
    /// headroom at once. Played as one product, the level never goes above
    /// both ends (it was 3.85 dB above them with two ramps).
    #[test]
    fn a_knob_move_during_a_headroom_change_never_overshoots() {
        let rate = 48_000.0;
        for (from, to) in [(0.0, -12.0), (-12.0, 0.0), (0.0, -6.0), (-3.0, -20.0)] {
            let mut s = SourcePoint::new(Some(Knob::new(Some(from), rate)), rate);
            s.clip = true;
            let headroom = |knob: f64| (12.0 + knob).clamp(0.0, 12.0);
            s.headroom.set_db(-headroom(from));
            let mut before = [0.5];
            s.process(&mut [&mut before]);
            s.headroom.set_db(-headroom(to));
            s.knob.as_mut().unwrap().set_db(to);
            let mut ramp = vec![0.5; 2_000];
            s.process(&mut [&mut ramp]);
            let top = before[0].max(*ramp.last().unwrap());
            let peak = ramp.iter().copied().fold(0.0, f64::max);
            assert!(
                peak <= top * (1.0 + 1e-12),
                "{from}->{to}: {peak} above {top}"
            );
        }
    }

    /// A hot sample entering the look-ahead: the gain comes down over the
    /// look-ahead (no step), and the output never passes the ceiling.
    #[test]
    fn the_limiter_never_steps_its_gain() {
        let lookahead = 96;
        let ceiling = 0.25;
        let mut l = PeakLimiter::new(ceiling, -12.0, lookahead, 0.000_42, 1);
        let at = 480;
        let x: Vec<f64> = (0..2_000)
            .map(|i| if i == at { 1.0 } else { 0.2 })
            .collect();
        let mut y = x.clone();
        l.process(&mut [&mut y]);
        // The gain each output frame got (where the input is not near 0).
        let mut last = 1.0_f64;
        for i in lookahead..y.len() {
            let inp = x[i - lookahead];
            assert!(y[i].abs() <= ceiling + 1e-12, "{i}: {}", y[i]);
            if i - lookahead != at {
                let g = y[i] / inp;
                assert!(
                    last - g <= 1.0 / lookahead as f64 + 1e-9,
                    "{i}: {last} -> {g}"
                );
                last = g;
            }
        }
    }
}

/// Capacitance of the interconnect after a pot, F.
pub const INTERCONNECT_F: f64 = 100e-12;
/// A solid-state or unknown input's own capacitance, F.
pub const SOLID_STATE_INPUT_F: f64 = 100e-12;

/// A real pot's treble loss ([`audivane_protocol::HarmonicsPot`]): its
/// output resistance at the attenuation it plays, into the next device's
/// input capacitance, as a one-pole low-pass. The wiper sits where the
/// divider, loaded by the next device's input resistance, gives exactly
/// that attenuation, so the level is the knob's (or the trim's) and only
/// the treble moves: fully open or fully down the pot passes the signal
/// untouched. The coefficient follows the attenuation frame by frame while
/// the knob moves.
#[derive(Clone, Debug, PartialEq)]
pub struct RealPot {
    track: f64,
    /// The next device's input resistance, Ω (infinite: none).
    load: f64,
    /// Input and interconnect capacitance, F.
    cap: f64,
    rate: f64,
    /// A fixed attenuation (a trim); `None`: the knob's.
    fixed: Option<f64>,
    state: Vec<f64>,
}

impl RealPot {
    pub fn new(track: f64, load: f64, cap: f64, rate: f64, channels: usize) -> Self {
        Self {
            track,
            load,
            cap,
            rate,
            fixed: None,
            state: vec![0.0; channels.max(1)],
        }
    }

    /// The same pot held at attenuation `gain` (linear).
    pub fn fixed_at(mut self, gain: f64) -> Self {
        self.fixed = Some(gain);
        self
    }

    /// The pot's output resistance at attenuation `a` (linear, 0 to 1),
    /// Ω: the upper part of the track in parallel with the lower part and
    /// the load, which for the loaded divider at `a` is `a` times the
    /// upper part.
    pub fn output_ohm(&self, a: f64) -> f64 {
        if !(a > 0.0 && a < 1.0) {
            return 0.0;
        }
        let r = self.track;
        let upper = if self.load.is_finite() {
            // a u^2 - (a R + L) u + L R (1 - a) = 0, the root in [0, R].
            let b = a * r + self.load;
            let disc = (b * b - 4.0 * a * self.load * r * (1.0 - a)).max(0.0);
            2.0 * self.load * r * (1.0 - a) / (b + disc.sqrt())
        } else {
            r * (1.0 - a)
        };
        a * upper
    }

    /// The corner frequency at attenuation `a`, Hz (infinite: none).
    pub fn corner_hz(&self, a: f64) -> f64 {
        let ohm = self.output_ohm(a);
        if ohm > 0.0 {
            1.0 / (std::f64::consts::TAU * ohm * self.cap)
        } else {
            f64::INFINITY
        }
    }

    /// Filter `chans` in place behind the knob `ramp` as the block starts
    /// (before it plays the block): while it moves, the coefficient follows
    /// it frame by frame, as the gain does, so the treble never steps at a
    /// block boundary. Real-time safe.
    pub(crate) fn process_knob(&mut self, chans: &mut [&mut [f64]], mut ramp: Knob) {
        if self.fixed.is_some() || !ramp.is_ramping() {
            self.process(chans, ramp.current());
            return;
        }
        let frames = chans.iter().map(|c| c.len()).max().unwrap_or(0);
        let rc = self.cap * self.rate;
        for i in 0..frames {
            let ohm = self.output_ohm(ramp.step());
            let coef = if ohm > 0.0 {
                -(-1.0 / (ohm * rc)).exp_m1()
            } else {
                1.0
            };
            for (chan, state) in chans.iter_mut().zip(&mut self.state) {
                if let Some(x) = chan.get_mut(i) {
                    if x.is_finite() {
                        *state += coef * (*x - *state);
                    }
                    *x = *state;
                }
            }
        }
    }

    /// Filter `chans` in place at the knob's attenuation `knob` (linear)
    /// or the fixed one. Real-time safe.
    pub(crate) fn process(&mut self, chans: &mut [&mut [f64]], knob: f64) {
        let a = self.fixed.unwrap_or(knob);
        let ohm = self.output_ohm(a);
        if ohm <= 0.0 {
            // Fully open or down: no resistance, nothing to filter; the
            // state follows the signal so a later move starts clean.
            for (chan, state) in chans.iter().zip(&mut self.state) {
                if let Some(&last) = chan.last() {
                    *state = if last.is_finite() { last } else { 0.0 };
                }
            }
            return;
        }
        let coef = -(-1.0 / (ohm * self.cap * self.rate)).exp_m1();
        for (chan, state) in chans.iter_mut().zip(&mut self.state) {
            let mut y = *state;
            for x in chan.iter_mut() {
                if x.is_finite() {
                    y += coef * (*x - y);
                }
                *x = y;
            }
            *state = y;
        }
    }

    pub(crate) fn reset(&mut self) {
        self.state.fill(0.0);
    }

    /// The same pot for `channels` channels (a stage split into lanes).
    pub(crate) fn for_channels(&self, channels: usize) -> Self {
        let mut p = self.clone();
        p.state = vec![0.0; channels.max(1)];
        p
    }
}

/// The input capacitance a pot works into at `device` (its first tube's
/// grid with its Miller capacitance at about 0.7 mu of gain, or a
/// solid-state input's), plus an interconnect's, F.
pub fn input_capacitance_f(device: &audivane_protocol::HarmonicsDevice) -> f64 {
    use audivane_protocol::circuit::{TriodeCapacitance, TriodeType};
    use audivane_protocol::{CircuitModel, HarmonicsDeviceKind};
    let circuit = match &device.kind {
        HarmonicsDeviceKind::Amplifier(amp) => amp.circuit.as_deref(),
        _ => None,
    };
    let tube = match circuit.map(|c| &c.model) {
        Some(CircuitModel::LineStage(line)) => Some(line.tube),
        Some(CircuitModel::SeTriode(set)) => Some(set.driver.tube),
        Some(CircuitModel::PpTriode(_) | CircuitModel::PpPentode(_)) => Some(TriodeType::MediumMu),
        _ => None,
    };
    let own = tube.map_or(SOLID_STATE_INPUT_F, |tube| {
        let caps = TriodeCapacitance::for_tube(tube);
        let mu = match tube {
            TriodeType::HighMu => 100.0,
            TriodeType::MediumMu => 20.0,
            TriodeType::LowMuPower => 3.9,
        };
        (caps.grid_cathode_pf + caps.grid_plate_pf * (1.0 + 0.7 * mu)) * 1e-12
    });
    own + INTERCONNECT_F
}

#[cfg(test)]
mod pot_tests {
    use super::{Knob, RealPot};

    /// The wiper sits where the loaded divider gives the attenuation asked
    /// for, and the output resistance is `a` times the upper part: most
    /// near -6 dB (a quarter of the track unloaded), none at either end.
    #[test]
    fn the_output_resistance_follows_the_loaded_divider() {
        let unloaded = RealPot::new(100e3, f64::INFINITY, 200e-12, 96e3, 1);
        assert_eq!(unloaded.output_ohm(1.0), 0.0);
        assert_eq!(unloaded.output_ohm(0.0), 0.0);
        assert!((unloaded.output_ohm(0.5) - 25e3).abs() < 1e-6);
        let loaded = RealPot::new(100e3, 47e3, 200e-12, 96e3, 1);
        for a in [0.01, 0.1, 0.3, 0.5, 0.7, 0.99] {
            let rth = loaded.output_ohm(a);
            let upper = rth / a;
            let lower = 100e3 - upper;
            let shunt = lower * 47e3 / (lower + 47e3);
            assert!((shunt / (upper + shunt) - a).abs() < 1e-9, "{a}");
            assert!(rth > 0.0 && rth < unloaded.output_ohm(a), "{a}");
        }
    }

    /// A knob move changes the pot's treble frame by frame with its gain:
    /// the output does not depend on the block size (a coefficient held for
    /// a block would step at its boundary).
    #[test]
    fn the_treble_follows_a_knob_move_frame_by_frame() {
        let rate = 48e3;
        let run = |block: usize| {
            let mut pot = RealPot::new(1e6, 1e6, 162e-12, rate, 1);
            let mut knob = Knob::new(Some(0.0), rate);
            let mut x: Vec<f64> = (0..4_800)
                .map(|i| (std::f64::consts::TAU * 9_000.0 * i as f64 / rate).sin())
                .collect();
            for (n, chunk) in x.chunks_mut(block).enumerate() {
                if n * block >= 960 {
                    knob.set_db(-12.0);
                }
                let start = knob;
                knob.apply(&mut [&mut *chunk]);
                pot.process_knob(&mut [chunk], start);
            }
            x
        };
        let (fine, coarse) = (run(1), run(480));
        let worst = fine
            .iter()
            .zip(&coarse)
            .map(|(a, b)| (a - b).abs())
            .fold(0.0_f64, f64::max);
        assert!(worst < 1e-12, "the block size moved the output by {worst}");
    }

    /// Fully open the pot passes the signal bit for bit; part way down it
    /// takes a little treble and leaves the midband.
    #[test]
    fn part_way_down_it_loses_a_little_treble() {
        let rate = 96e3;
        let gain_at = |a: f64, hz: f64| {
            let mut pot = RealPot::new(100e3, 1e6, 162e-12, rate, 1);
            let n = (rate * 0.2) as usize;
            let mut x: Vec<f64> = (0..n)
                .map(|i| (std::f64::consts::TAU * hz * i as f64 / rate).sin())
                .collect();
            let input = x.clone();
            for block in x.chunks_mut(256) {
                pot.process(&mut [block], a);
            }
            if a == 1.0 {
                assert_eq!(x, input);
            }
            let tail = n / 2;
            let peak = x[tail..].iter().fold(0.0_f64, |m, v| m.max(v.abs()));
            20.0 * peak.log10()
        };
        gain_at(1.0, 20e3);
        let treble = gain_at(0.5, 20e3);
        assert!(treble < -0.3 && treble > -3.0, "{treble}");
        assert!(gain_at(0.5, 1e3).abs() < 0.01);
    }
}
