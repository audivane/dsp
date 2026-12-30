//! Measured A/B level matching ("Match to this track"), the control-plane
//! half: BS.1770 gating of the audio thread's 100 ms hops
//! ([`audivane_dsp_core::level::ab_measure`]) and the lock rule.
//!
//! - **Blocks.** Four consecutive hops make a 400 ms block (75 % overlap),
//!   one per hop once four have arrived.
//! - **Gating on A.** A block counts when A's loudness passes the absolute
//!   gate (−70 LUFS) and the relative gate (10 LU below the mean of A's
//!   absolutely gated blocks). The same blocks are used for B, so a quiet
//!   passage cannot be gated in on one side and out on the other.
//! - **The offset** is `10·log10(ΣE_A / ΣE_B)` over the gated blocks: B
//!   plus it is as loud as A.
//! - **Time** counts the blocks that contribute to the offset, those that
//!   pass both of A's gates (0.1 s each): silence, pauses and quiet
//!   passages do not advance it, so the measurement waits. A rise of the
//!   relative gate can take blocks out again, so it can step back.
//! - **Lock rule.** Stable once at least [`MIN_SECONDS`] contribute and
//!   the offset moved by less than [`STABLE_DB`] over the last
//!   [`WINDOW_SECONDS`] of contributing blocks; the measurement locks then,
//!   or at `max_seconds` of them. At `max_seconds` without an offset (B
//!   silent) it ends with no match.
//!
//! Nothing here runs on the audio thread.

use audivane_dsp_core::level::ab_measure::{AbHop, HOP_SECONDS};
use audivane_protocol::ipc::AbMeasuring;
use std::collections::VecDeque;

/// Least measured time before a lock.
pub const MIN_SECONDS: f64 = 20.0;
/// The offset must have settled over this much measured time.
pub const WINDOW_SECONDS: f64 = 10.0;
/// ...to within this much (max − min over the window).
pub const STABLE_DB: f64 = 0.1;

const BLOCK_HOPS: usize = 4;
const ABSOLUTE_GATE_LUFS: f64 = -70.0;
const RELATIVE_GATE_LU: f64 = 10.0;
const LUFS_OFFSET: f64 = -0.691;

fn blocks_for(seconds: f64) -> u64 {
    (seconds / HOP_SECONDS).round() as u64
}

fn loudness(energy: f64) -> f64 {
    LUFS_OFFSET + 10.0 * energy.log10()
}

/// What a measurement comes to.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Outcome {
    /// Lock this offset for B (dB).
    Lock(f64),
    /// `max_seconds` reached without a finite offset (B silent).
    NoMatch,
}

/// One measurement, fed hops in order.
#[derive(Clone, Debug)]
pub struct Measurement {
    epoch: u32,
    max_blocks: u64,
    /// The last hops `(A, B)`, oldest first.
    hops: VecDeque<(f64, f64)>,
    /// Block energies `(A, B)` that passed A's absolute gate.
    blocks: Vec<(f64, f64)>,
    /// Sum of A's energies over `blocks` (for the relative gate).
    sum_a: f64,
    offset_db: Option<f64>,
    /// Blocks that pass both of A's gates (the offset's blocks).
    counted: u64,
    /// `(counted, offset)` after each block, over the last window of
    /// counted blocks; `counted` increases along it.
    history: VecDeque<(u64, f64)>,
    /// The output limiter reduced the level during a hop.
    limited: bool,
}

impl Measurement {
    /// A measurement of the hops tagged `epoch` that locks at
    /// `max_seconds` of measured time at the latest.
    pub fn new(epoch: u32, max_seconds: f64) -> Self {
        Self {
            epoch,
            max_blocks: blocks_for(max_seconds).max(1),
            hops: VecDeque::with_capacity(BLOCK_HOPS),
            blocks: Vec::new(),
            sum_a: 0.0,
            offset_db: None,
            counted: 0,
            history: VecDeque::new(),
            limited: false,
        }
    }

    pub fn epoch(&self) -> u32 {
        self.epoch
    }

    /// Feed one hop. Hops of another epoch are ignored; a non-finite one
    /// restarts the block (four new hops are needed).
    pub fn push(&mut self, hop: AbHop) {
        if hop.epoch != self.epoch {
            return;
        }
        self.limited |= hop.limited;
        if !(hop.a.is_finite() && hop.b.is_finite()) || hop.a < 0.0 || hop.b < 0.0 {
            self.hops.clear();
            return;
        }
        if self.hops.len() == BLOCK_HOPS {
            self.hops.pop_front();
        }
        self.hops.push_back((hop.a, hop.b));
        if self.hops.len() < BLOCK_HOPS {
            return;
        }
        let n = BLOCK_HOPS as f64;
        let a = self.hops.iter().map(|h| h.0).sum::<f64>() / n;
        let b = self.hops.iter().map(|h| h.1).sum::<f64>() / n;
        // The absolute gate also drops silence (log of 0).
        let la = loudness(a);
        if la.is_nan() || la <= ABSOLUTE_GATE_LUFS {
            return;
        }
        self.blocks.push((a, b));
        self.sum_a += a;
        let (offset_db, counted) = self.integrate();
        self.offset_db = offset_db;
        // A rise of the relative gate can lower the count: the estimate is
        // over another set of blocks now, so the whole window refills
        // before it is stable.
        if counted < self.counted {
            self.history.clear();
        }
        self.counted = counted;
        while self.history.back().is_some_and(|h| h.0 >= counted) {
            self.history.pop_back();
        }
        if let Some(o) = offset_db {
            self.history.push_back((counted, o));
        }
        let window = blocks_for(WINDOW_SECONDS);
        // Keep the newest entry at or before the window start too.
        while self.history.len() > 1 && self.history[1].0 + window <= counted {
            self.history.pop_front();
        }
    }

    /// The offset over the blocks that pass both of A's gates, and how many
    /// they are.
    fn integrate(&self) -> (Option<f64>, u64) {
        let threshold = loudness(self.sum_a / self.blocks.len() as f64) - RELATIVE_GATE_LU;
        let (mut sa, mut sb, mut n) = (0.0, 0.0, 0);
        for &(a, b) in &self.blocks {
            if loudness(a) > threshold {
                sa += a;
                sb += b;
                n += 1;
            }
        }
        let o = 10.0 * (sa / sb).log10();
        ((sb > 0.0 && o.is_finite()).then_some(o), n)
    }

    /// Measured time: the blocks that contribute to the offset.
    pub fn seconds(&self) -> f64 {
        self.counted as f64 * HOP_SECONDS
    }

    /// The running offset for B (dB).
    pub fn offset_db(&self) -> Option<f64> {
        self.offset_db
    }

    /// At least [`MIN_SECONDS`] measured, and over the last
    /// [`WINDOW_SECONDS`] the offset moved by less than [`STABLE_DB`].
    pub fn stable(&self) -> bool {
        let at = self.counted;
        let window = blocks_for(WINDOW_SECONDS);
        if self.offset_db.is_none() || at < blocks_for(MIN_SECONDS) {
            return false;
        }
        // The history must reach back over the whole window.
        if self.history.front().is_none_or(|h| h.0 + window > at) {
            return false;
        }
        let (lo, hi) = self
            .history
            .iter()
            .fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), h| {
                (lo.min(h.1), hi.max(h.1))
            });
        hi - lo < STABLE_DB
    }

    /// The offset to lock now, if the rule says so: stable, or at
    /// `max_seconds` with an offset.
    /// The output limiter reduced the level while this measured: the
    /// level heard is then not the side's level, and no offset matches a
    /// limited side.
    pub fn limited(&self) -> bool {
        self.limited
    }

    pub fn lock(&self) -> Option<f64> {
        match self.outcome() {
            Some(Outcome::Lock(o)) => Some(o),
            _ => None,
        }
    }

    /// Whether the run is over: a lock (stable, or `max_seconds` with an
    /// offset) or no match (`max_seconds` without one).
    pub fn outcome(&self) -> Option<Outcome> {
        let capped = self.counted >= self.max_blocks;
        match self.offset_db {
            Some(o) if capped || self.stable() => Some(Outcome::Lock(o)),
            None if capped => Some(Outcome::NoMatch),
            _ => None,
        }
    }

    pub fn status(&self) -> AbMeasuring {
        AbMeasuring {
            seconds: self.seconds(),
            offset_db: self.offset_db,
            stable: self.stable(),
            max_seconds: self.max_blocks as f64 * HOP_SECONDS,
        }
    }
}
