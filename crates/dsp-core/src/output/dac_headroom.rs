//! The virtual DAC headroom of one output: one owner per output (the main
//! output and each follower), outside the chains.
//!
//! The music's need (how far its peaks go over the virtual DAC's full
//! scale, per channel, in [`STEP_DB`] steps, never dropping within a
//! stream) lives in a [`DacHeadroom`] the output's real-time loop owns and
//! hands to every chain it plays ([`crate::chain::Chain::attach_headroom`]).
//! Chains, A/B sides and their Harmonics Source points learn into it and
//! read it; nothing copies it, so a chain swap, a rebuild, an edit or an
//! A/B switch keeps it by construction. Only the owner resets it (a new
//! stream, a rate change).
//!
//! Each reader applies the need as its position decides: given back by
//! the digital volume (Digital before Harmonics, a plain chain), or as a
//! plain cut (a pot, a device's pot, after Harmonics, and both sides of an
//! A/B pair with such a side). A switch between those (A/B on or off, a
//! volume position change, a preset load) can leave the new chain's cut
//! lower than the one playing; the new chain then starts from the cut
//! heard ([`DacHeadroom::heard_db`]) and falls to its own over
//! [`SWITCH_FALL_SECONDS`] ([`SwitchFall`]), so the level never steps up.
//!
//! Everything here is lock-free and allocation-free after construction.

use std::f64::consts::PI;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering::Relaxed};

/// The need's step, dB.
pub const STEP_DB: f64 = 0.5;
/// Largest applied cut, dB. Anything beyond is left to the output limiter,
/// so one absurd sample cannot mute the session.
pub const MAX_CUT_DB: f64 = 12.0;
/// Largest need kept per channel, dB (the cut is capped at
/// [`MAX_CUT_DB`] after the volume; this only keeps the need finite).
const MAX_NEED_DB: f64 = 240.0;
/// Channels a store holds.
pub const STORE_CHANNELS: usize = crate::chain::MAX_CHANNELS;
/// A mode switch that lowers the cut reaches the new one over this long
/// (owner, round 3: about 500 ms, never a step).
pub const SWITCH_FALL_SECONDS: f64 = 0.5;

/// One output's learned need and the cut it plays (see the module docs).
#[derive(Debug)]
pub struct DacHeadroom {
    /// dB per channel as `f64` bits (non-negative, so the bits order as the
    /// values do and `fetch_max` raises).
    need: [AtomicU64; STORE_CHANNELS],
    /// The cut the audible chain applies now, dB bits.
    heard: AtomicU64,
    /// Bumped by every reset.
    epoch: AtomicU64,
    /// The output rate the need was learnt at (0: none yet).
    rate: AtomicU32,
}

impl DacHeadroom {
    /// A fresh store, shared.
    pub fn new_shared() -> Arc<Self> {
        Arc::new(Self {
            need: std::array::from_fn(|_| AtomicU64::new(0)),
            heard: AtomicU64::new(0),
            epoch: AtomicU64::new(0),
            rate: AtomicU32::new(0),
        })
    }

    /// Channel `c`'s need, dB (0 past the store's channels).
    #[inline]
    pub fn need_db(&self, c: usize) -> f64 {
        self.need
            .get(c)
            .map_or(0.0, |n| f64::from_bits(n.load(Relaxed)))
    }

    /// The largest need of the first `channels` channels, dB.
    pub fn max_need_db(&self, channels: usize) -> f64 {
        (0..channels.min(STORE_CHANNELS))
            .map(|c| self.need_db(c))
            .fold(0.0, f64::max)
    }

    /// Raise channel `c`'s need to `db` (never lowers it). Returns whether
    /// it rose.
    #[inline]
    pub fn raise(&self, c: usize, db: f64) -> bool {
        let Some(n) = self.need.get(c) else {
            return false;
        };
        if db.is_nan() || db <= 0.0 {
            return false;
        }
        let bits = db.min(MAX_NEED_DB).to_bits();
        n.fetch_max(bits, Relaxed) < bits
    }

    /// The cut the audible chain plays now, dB.
    pub fn heard_db(&self) -> f64 {
        f64::from_bits(self.heard.load(Relaxed))
    }

    /// The audible chain's cut, dB (see [`SwitchFall`]).
    pub fn set_heard_db(&self, db: f64) {
        let db = if db.is_finite() { db.max(0.0) } else { 0.0 };
        self.heard.store(db.to_bits(), Relaxed);
    }

    /// Changes with every [`Self::reset`].
    pub fn epoch(&self) -> u64 {
        self.epoch.load(Relaxed)
    }

    /// Forget everything heard: a new stream.
    pub fn reset(&self) {
        for n in &self.need {
            n.store(0, Relaxed);
        }
        self.heard.store(0, Relaxed);
        self.epoch.fetch_add(1, Relaxed);
    }

    /// The output now runs at `rate`: a different rate is a new stream (the
    /// need was learnt on other material, usually another track).
    pub fn bind_rate(&self, rate: u32) {
        if self.rate.swap(rate, Relaxed) != rate {
            self.reset();
        }
    }
}

/// `over_db` above full scale as a need: whole [`STEP_DB`] steps.
#[inline]
pub fn stepped_need_db(over_db: f64) -> f64 {
    if over_db.is_nan() || over_db <= 0.0 {
        return 0.0;
    }
    ((over_db / STEP_DB).ceil() * STEP_DB).min(MAX_NEED_DB)
}

/// The cut for per-channel needs `need[c]` under gains `gain_db(c)` (dB,
/// at most 0, `-inf` when muted): the largest `need[c] + gain_db(c)`, from
/// 0 to [`MAX_CUT_DB`].
#[inline]
pub fn cut_db(need: &[f64], gain_db: impl Fn(usize) -> f64) -> f64 {
    applied_cut_db(need_under(need, gain_db))
}

/// The need under per-channel gains `gain_db(c)` (dB, `-inf` when muted):
/// the largest `need[c] + gain_db(c)`, 0 when none is finite. Not capped:
/// [`applied_cut_db`] caps it once the whole volume is in.
#[inline]
pub fn need_under(need: &[f64], gain_db: impl Fn(usize) -> f64) -> f64 {
    let m = need
        .iter()
        .enumerate()
        .fold(f64::NEG_INFINITY, |m, (c, n)| m.max(n + gain_db(c)));
    if m.is_finite() { m } else { 0.0 }
}

/// The cut every virtual DAC applies for a need with the volume counted
/// (dB): from 0 to [`MAX_CUT_DB`]. A plain chain's end, an A/B pair and a
/// Harmonics Source point all decide their cut with it, so the same need
/// and volume give the same cut wherever the volume sits.
#[inline]
pub fn applied_cut_db(db: f64) -> f64 {
    if db.is_finite() {
        db.clamp(0.0, MAX_CUT_DB)
    } else {
        0.0
    }
}

/// A reader's copy of the store's need as it applies it: a need that rose
/// reaches it over `rise` frames (raised cosine in dB), so the cut does not
/// click. A reader that has not run yet, or a store reset, takes the
/// store's need at once. Fixed-size after construction.
#[derive(Clone, Debug)]
pub struct NeedRamp {
    applied: Vec<f64>,
    from: Vec<f64>,
    to: Vec<f64>,
    pos: Vec<usize>,
    rise: usize,
    moving: bool,
    epoch: Option<u64>,
}

impl NeedRamp {
    pub fn new(channels: usize, rise: usize) -> Self {
        let channels = channels.clamp(1, STORE_CHANNELS);
        Self {
            applied: vec![0.0; channels],
            from: vec![0.0; channels],
            to: vec![0.0; channels],
            pos: vec![0; channels],
            rise: rise.max(1),
            moving: false,
            epoch: None,
        }
    }

    /// The need as applied now, per channel.
    #[inline]
    pub fn applied(&self) -> &[f64] {
        &self.applied
    }

    /// A rise is in progress.
    #[inline]
    pub fn moving(&self) -> bool {
        self.moving
    }

    /// Follow `store`: a need that rose starts a rise from where it is
    /// applied. Returns whether one started.
    pub fn sync(&mut self, store: &DacHeadroom) -> bool {
        let epoch = store.epoch();
        if self.epoch != Some(epoch) {
            self.epoch = Some(epoch);
            for c in 0..self.applied.len() {
                let n = store.need_db(c);
                self.applied[c] = n;
                self.from[c] = n;
                self.to[c] = n;
            }
            self.moving = false;
            return false;
        }
        let mut started = false;
        for c in 0..self.applied.len() {
            let n = store.need_db(c);
            if n > self.to[c] {
                self.from[c] = self.applied[c];
                self.to[c] = n;
                self.pos[c] = 0;
                self.moving = true;
                started = true;
            }
        }
        started
    }

    /// Advance the rises one frame.
    #[inline]
    pub fn advance(&mut self) {
        if !self.moving {
            return;
        }
        let mut still = false;
        for c in 0..self.applied.len() {
            if self.applied[c] >= self.to[c] {
                continue;
            }
            self.pos[c] += 1;
            let (from, to) = (self.from[c], self.to[c]);
            self.applied[c] = if self.pos[c] >= self.rise {
                to
            } else {
                let t = self.pos[c] as f64 / self.rise as f64;
                from + (to - from) * (0.5 - 0.5 * (PI * t).cos())
            };
            still |= self.applied[c] < to;
        }
        self.moving = still;
    }

    /// Advance `frames` frames.
    pub fn advance_by(&mut self, frames: usize) {
        for _ in 0..frames {
            if !self.moving {
                break;
            }
            self.advance();
        }
    }
}

/// A switch's slow fall: when a chain becomes audible with a cut below the
/// one heard ([`DacHeadroom::heard_db`]), the difference falls to 0 over
/// [`SWITCH_FALL_SECONDS`] (raised cosine in dB) on top of its own cut. A
/// cut above the one heard applies at once (a level decrease takes the
/// normal fast ramps). Armed again whenever the chain goes inaudible.
#[derive(Clone, Copy, Debug)]
pub struct SwitchFall {
    excess: f64,
    from: f64,
    pos: usize,
    len: usize,
    armed: bool,
}

impl SwitchFall {
    pub fn new(rate: u32) -> Self {
        Self {
            excess: 0.0,
            from: 0.0,
            pos: 0,
            len: ((SWITCH_FALL_SECONDS * f64::from(rate.max(1))).round() as usize).max(1),
            armed: true,
        }
    }

    /// The excess over the chain's own cut now, dB.
    #[inline]
    pub fn excess_db(&self) -> f64 {
        self.excess
    }

    /// A fall is in progress.
    #[inline]
    pub fn active(&self) -> bool {
        self.excess > 0.0
    }

    /// The chain plays inaudibly (warming up): it follows the cut heard
    /// until it becomes audible, then falls from there.
    pub fn arm(&mut self) {
        self.armed = true;
    }

    /// The chain's block starts, its own cut `target_db` now. Until the
    /// chain is audible it plays the cut heard where that is higher; its
    /// first audible block starts the fall from there.
    pub fn start_block(&mut self, store: &DacHeadroom, target_db: f64, audible: bool) {
        if self.armed {
            let excess = store.heard_db() - target_db;
            self.from = if excess > 1e-9 { excess } else { 0.0 };
            self.excess = self.from;
            self.pos = 0;
            self.armed = !audible;
        }
    }

    /// Advance one frame.
    #[inline]
    pub fn advance(&mut self) {
        if self.excess <= 0.0 {
            return;
        }
        self.pos += 1;
        self.excess = if self.pos >= self.len {
            0.0
        } else {
            let t = self.pos as f64 / self.len as f64;
            self.from * (0.5 + 0.5 * (PI * t).cos())
        };
    }

    /// Advance `frames` frames.
    pub fn advance_by(&mut self, frames: usize) {
        if self.excess <= 0.0 {
            return;
        }
        self.pos = (self.pos + frames).saturating_sub(1);
        self.advance();
    }

    /// Forget the fall (a new stream).
    pub fn clear(&mut self) {
        self.excess = 0.0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn store_raises_never_lowers_and_resets() {
        let s = DacHeadroom::new_shared();
        assert!(s.raise(1, 3.0));
        assert!(!s.raise(1, 2.5));
        assert_eq!(s.need_db(1), 3.0);
        assert_eq!(s.max_need_db(2), 3.0);
        s.bind_rate(48_000);
        assert_eq!(s.need_db(1), 0.0, "a first rate is a new stream");
        s.raise(0, 1.0);
        s.bind_rate(48_000);
        assert_eq!(s.need_db(0), 1.0);
        s.bind_rate(96_000);
        assert_eq!(s.need_db(0), 0.0);
    }

    #[test]
    fn switch_fall_starts_from_the_cut_heard_and_never_rises() {
        let s = DacHeadroom::new_shared();
        s.set_heard_db(5.0);
        let mut f = SwitchFall::new(48_000);
        f.start_block(&s, 0.0, true);
        let mut last = f.excess_db();
        assert_eq!(last, 5.0);
        let mut frames = 0;
        while f.active() {
            f.advance();
            assert!(f.excess_db() <= last);
            last = f.excess_db();
            frames += 1;
        }
        assert_eq!(frames, 24_000);
        // A cut above the one heard: no excess.
        let mut g = SwitchFall::new(48_000);
        g.start_block(&s, 6.0, true);
        assert_eq!(g.excess_db(), 0.0);
    }
}
