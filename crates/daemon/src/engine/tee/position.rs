//! The master's position at its DAC: the published slot and the map's
//! 64.64 source positions.

use super::command::VsCommand;
use super::limits::READ_TRIES;
use audivane_dsp_core::time::drift::FRAME;
use std::sync::atomic::{AtomicU64, Ordering, fence};

/// `x` source frames in 64.64.
pub(super) fn fixed(x: f64) -> i128 {
    (x * FRAME as f64).round() as i128
}

// ---------------------------------------------------------------------------
// The master's position at the DAC.

/// The master's position at its DAC, as published.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MasterPoint {
    /// The source position at the DAC (64.64 source frames, the tee's
    /// index domain).
    pub pos: i128,
    /// When the DAC was read, ns (`CLOCK_MONOTONIC`).
    pub time_ns: i64,
    /// The applied speed (1 without a stage).
    pub speed: f64,
    /// The stage ramps (a follower's loop holds).
    pub ramping: bool,
    /// Bumped at every discontinuity of the master's path (reset, reopen,
    /// a block that played something else): positions of different epochs
    /// do not follow on.
    pub epoch: u64,
    /// The master's known steps up to the frame at the DAC
    /// ([`TeeShared::steps`](super::rt::TeeShared::steps)); inside a block that steps, the total before
    /// it (the map interpolates across that block: a follower holds).
    pub shift: i64,
}

/// A seqlock slot the master's RT thread writes at every DAC reading and
/// followers read without waiting (followers are RT threads: a read that
/// keeps meeting the writer gives up).
#[derive(Debug, Default)]
pub struct MasterPositionSlot {
    seq: AtomicU64,
    pos_hi: AtomicU64,
    pos_lo: AtomicU64,
    time: AtomicU64,
    speed: AtomicU64,
    shift: AtomicU64,
    /// Bit 0: valid; bit 1: ramping; the epoch above.
    flags: AtomicU64,
}

impl MasterPositionSlot {
    fn write(&self, pos: i128, time_ns: i64, speed: f64, shift: i64, flags: u64) {
        let s = self.seq.load(Ordering::Relaxed);
        self.seq.store(s.wrapping_add(1), Ordering::Relaxed);
        fence(Ordering::Release);
        let bits = pos as u128;
        self.pos_hi.store((bits >> 64) as u64, Ordering::Relaxed);
        self.pos_lo.store(bits as u64, Ordering::Relaxed);
        self.time.store(time_ns as u64, Ordering::Relaxed);
        self.speed.store(speed.to_bits(), Ordering::Relaxed);
        self.shift.store(shift as u64, Ordering::Relaxed);
        self.flags.store(flags, Ordering::Relaxed);
        self.seq.store(s.wrapping_add(2), Ordering::Release);
    }

    /// Publish a position (RT, the single writer).
    pub fn publish(&self, p: MasterPoint) {
        let flags = 1 | (u64::from(p.ramping) << 1) | (p.epoch << 2);
        self.write(p.pos, p.time_ns, p.speed, p.shift, flags);
    }

    /// No position (RT): the master plays nothing a follower can follow.
    pub fn invalidate(&self, epoch: u64) {
        self.write(0, 0, 1.0, 0, epoch << 2);
    }

    /// The last position published, or `None` when there is none valid (or
    /// the writer kept the read from settling).
    pub fn read(&self) -> Option<MasterPoint> {
        for _ in 0..READ_TRIES {
            let s1 = self.seq.load(Ordering::Acquire);
            if s1 & 1 == 1 {
                std::hint::spin_loop();
                continue;
            }
            let hi = self.pos_hi.load(Ordering::Relaxed);
            let lo = self.pos_lo.load(Ordering::Relaxed);
            let time = self.time.load(Ordering::Relaxed);
            let speed = self.speed.load(Ordering::Relaxed);
            let shift = self.shift.load(Ordering::Relaxed);
            let flags = self.flags.load(Ordering::Relaxed);
            fence(Ordering::Acquire);
            if self.seq.load(Ordering::Relaxed) != s1 {
                continue;
            }
            if flags & 1 == 0 {
                return None;
            }
            return Some(MasterPoint {
                pos: ((u128::from(hi) << 64) | u128::from(lo)) as i128,
                time_ns: time as i64,
                speed: f64::from_bits(speed),
                ramping: flags & 2 != 0,
                epoch: flags >> 2,
                shift: shift as i64,
            });
        }
        None
    }

    /// The epoch of the last write (valid or not), for status.
    pub fn epoch(&self) -> u64 {
        self.flags.load(Ordering::Relaxed) >> 2
    }
}

/// A source position (whole frames) as [`TeeShared::step_announce`](super::rt::TeeShared::step_announce)
/// holds it (never 0).
pub fn encode_pos(frames: i64) -> u64 {
    ((frames as u64) ^ (1 << 63)).max(1)
}

/// [`encode_pos`] back (`None`: 0, nothing announced).
pub fn decode_pos(v: u64) -> Option<i64> {
    (v != 0).then_some((v ^ (1 << 63)) as i64)
}

/// One unit of [`TeeShared::steps`](super::rt::TeeShared::steps), in 64.64 source frames.
pub const STEP_UNIT_SHIFT: u32 = 32;
/// A jump of the master's map smaller than this (64.64) is not a step (the
/// rounding between two blocks' ends).
pub(super) const STEP_MIN: i128 = FRAME >> 10;

/// A step total in source frames.
pub fn step_frames(units: i64) -> f64 {
    units as f64 / (1u64 << STEP_UNIT_SHIFT) as f64
}

/// Where the stage was, for the master's map and the log (see
/// `VarispeedRt::tee_view`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StageView {
    /// The core's position at its next output (64.64 frames on the ×2
    /// grid, from the stage's last reset).
    pub acc: u128,
    /// Source frames the stage has taken since its last reset.
    pub fed: u64,
    /// The slot's source look-ahead, frames.
    pub hold: usize,
    pub speed: f64,
    /// The stage's filter delay at its speed, source frames.
    pub delay_src: f64,
    pub ramping: bool,
    /// The stage's request (speed and ramp) and cap: with `ramping` false,
    /// the state a [`VsCommand::Reset`] reproduces.
    pub requested: f64,
    pub requested_ramp_ms: f64,
    /// The step at the core's next output (64.64 bits).
    pub step: u128,
    pub limit: f64,
    /// The slowest speed it plays at until it settles (no further
    /// command).
    pub slowest: f64,
    /// The fastest, a command waiting included.
    pub fastest: f64,
}

impl StageView {
    /// The command that leaves a fresh stage as this one is, when it is
    /// settled.
    pub fn settled_state(&self) -> Option<VsCommand> {
        (!self.ramping).then_some(VsCommand::Reset {
            speed: self.requested,
            limit: self.limit,
            ramp_ms: self.requested_ramp_ms,
        })
    }
}
