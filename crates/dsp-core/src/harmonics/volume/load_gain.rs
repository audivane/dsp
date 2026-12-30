use super::MatchTrim;
use crate::math::db::db_to_lin;
use std::f64::consts::PI;

/// Ramp time of a load calibration that lowers the level, s.
pub const LOAD_GAIN_FALL_S: f64 = 0.1;
/// Ramp time of a load calibration that raises the level, s: the slow rise
/// of every level increase ([`crate::output::dac_headroom::SWITCH_FALL_SECONDS`]).
pub const LOAD_GAIN_RISE_S: f64 = crate::output::dac_headroom::SWITCH_FALL_SECONDS;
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
    /// An imported path starts attenuated until a finite result lands.
    pub reserve_unmeasured: bool,
}

impl LoadCalibration {
    pub fn target_db(self) -> f64 {
        load_gain_db(self.required_db.unwrap_or(if self.reserve_unmeasured {
            -LOAD_GAIN_MAX_DB
        } else {
            0.0
        }))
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
        if self.reserve_unmeasured && self.required_db.is_none() {
            return (-LOAD_GAIN_MAX_DB - incoming_trim_db.max(0.0))
                .min(outgoing_db - incoming_trim_db);
        }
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
