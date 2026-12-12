//! The command log: each varispeed command with the source position of the
//! call it starts at, and the playback state a follower resyncs from.

use super::limits::READ_TRIES;
use std::sync::atomic::{AtomicU64, Ordering, fence};

/// Entries the command log keeps for readers that fall behind.
pub const LOG_LEN: usize = 64;

// ---------------------------------------------------------------------------
// The command log.

/// A command the master's stage was given, as a follower's stage replays
/// it (the same calls on `dsp_core::time::varispeed::Varispeed`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum VsCommand {
    /// `set_speed(speed, ramp_ms)`.
    Speed { speed: f64, ramp_ms: f64 },
    /// `set_speed_limit(max)` (the cap the stage applied).
    Limit(f64),
    /// `set_speed_limit(limit)`, `set_speed(speed, ramp_ms)`, `reset()`: a
    /// restart with no history, holding at the capped speed. Every earlier
    /// command is superseded.
    Reset {
        speed: f64,
        limit: f64,
        ramp_ms: f64,
    },
    /// The master's stage retired: from here the source plays at unity,
    /// with no stage. Every earlier command is superseded.
    Off,
    /// Commands were lost before this point (more than the stage's buffer
    /// between two calls): a follower resyncs from the snapshot
    /// ([`PlaybackStateSlot`]).
    Lost,
}

impl VsCommand {
    fn encode(self) -> [u64; 4] {
        match self {
            Self::Speed { speed, ramp_ms } => [0, speed.to_bits(), ramp_ms.to_bits(), 0],
            Self::Limit(max) => [1, max.to_bits(), 0, 0],
            Self::Reset {
                speed,
                limit,
                ramp_ms,
            } => [2, speed.to_bits(), limit.to_bits(), ramp_ms.to_bits()],
            Self::Off => [4, 0, 0, 0],
            Self::Lost => [3, 0, 0, 0],
        }
    }

    fn decode([kind, a, b, c]: [u64; 4]) -> Self {
        let (a, b, c) = (f64::from_bits(a), f64::from_bits(b), f64::from_bits(c));
        match kind {
            0 => Self::Speed {
                speed: a,
                ramp_ms: b,
            },
            1 => Self::Limit(a),
            2 => Self::Reset {
                speed: a,
                limit: b,
                ramp_ms: c,
            },
            4 => Self::Off,
            _ => Self::Lost,
        }
    }
}

/// One entry of the log.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LoggedCommand {
    /// Its place in the log (0, 1, 2, ...).
    pub seq: u64,
    /// The source position (64.64, the tee's index domain, the stage's
    /// filter delays excluded) of the first output of the stage call the
    /// command starts at.
    pub at: i128,
    pub cmd: VsCommand,
}

/// What [`CommandLog::get`] found.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum LogRead {
    Entry(LoggedCommand),
    /// Not written yet.
    NotYet,
    /// Overwritten: the reader fell more than [`LOG_LEN`] behind.
    Lost,
}

#[derive(Debug, Default)]
struct LogSlot {
    /// `2 n + 1` while entry `n` is written, `2 n + 2` once it is.
    stamp: AtomicU64,
    at_hi: AtomicU64,
    at_lo: AtomicU64,
    words: [AtomicU64; 4],
}

impl LogSlot {
    /// Write `(at, cmd)` with the seqlock stamps `odd` then `odd + 1`.
    fn store(&self, odd: u64, at: i128, cmd: VsCommand) {
        self.stamp.store(odd, Ordering::Relaxed);
        fence(Ordering::Release);
        let bits = at as u128;
        self.at_hi.store((bits >> 64) as u64, Ordering::Relaxed);
        self.at_lo.store(bits as u64, Ordering::Relaxed);
        for (w, x) in self.words.iter().zip(cmd.encode()) {
            w.store(x, Ordering::Relaxed);
        }
        self.stamp.store(odd + 1, Ordering::Release);
    }

    /// Read it: the stamp seen and the entry, or `None` when a write got in
    /// the way.
    fn load(&self) -> (u64, Option<(i128, VsCommand)>) {
        let s1 = self.stamp.load(Ordering::Acquire);
        if s1 & 1 == 1 {
            return (s1, None);
        }
        let hi = self.at_hi.load(Ordering::Relaxed);
        let lo = self.at_lo.load(Ordering::Relaxed);
        let words = std::array::from_fn(|i| self.words[i].load(Ordering::Relaxed));
        fence(Ordering::Acquire);
        if self.stamp.load(Ordering::Relaxed) != s1 {
            return (s1, None);
        }
        let at = ((u128::from(hi) << 64) | u128::from(lo)) as i128;
        (s1, Some((at, VsCommand::decode(words))))
    }
}

/// A broadcast log: one writer (the master's RT thread), any number of
/// readers that never hold it up. Readers keep their own position.
#[derive(Debug)]
pub struct CommandLog {
    head: AtomicU64,
    slots: [LogSlot; LOG_LEN],
}

impl Default for CommandLog {
    fn default() -> Self {
        Self {
            head: AtomicU64::new(0),
            slots: std::array::from_fn(|_| LogSlot::default()),
        }
    }
}

impl CommandLog {
    /// Entries written so far (the next entry's `seq`).
    pub fn head(&self) -> u64 {
        self.head.load(Ordering::Acquire)
    }

    /// Append an entry (RT, the single writer).
    pub fn append(&self, at: i128, cmd: VsCommand) {
        let n = self.head.load(Ordering::Relaxed);
        self.slots[(n % LOG_LEN as u64) as usize].store(2 * n + 1, at, cmd);
        self.head.store(n + 1, Ordering::Release);
    }

    /// Entry `seq`.
    pub fn get(&self, seq: u64) -> LogRead {
        let slot = &self.slots[(seq % LOG_LEN as u64) as usize];
        let want = 2 * seq + 2;
        for _ in 0..READ_TRIES {
            match slot.load() {
                (s1, _) if s1 < want - 1 => return LogRead::NotYet,
                (s1, _) if s1 > want => return LogRead::Lost,
                (s1, Some((at, cmd))) if s1 == want => {
                    return LogRead::Entry(LoggedCommand { seq, at, cmd });
                }
                _ => std::hint::spin_loop(),
            }
        }
        LogRead::Lost
    }
}

/// Where a follower starts or resyncs: the master's stage state as one
/// command (a [`VsCommand::Reset`] that leaves a stage in the state the
/// master's is in, or [`VsCommand::Off`]) at a source position, and the log
/// entry that follows it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PlaybackState {
    /// The first log entry after the state (apply from here on).
    pub cursor: u64,
    /// The source position the state holds at (64.64, the log's domain):
    /// the master's next output frame. A stage reset there makes its first
    /// output at it, and from its second call on its positions are the
    /// master's. Entries for the master's next call carry that call's
    /// start, up to half a step earlier (its core runs one output ahead of
    /// a fresh stage's). Without a stage: the next block's first frame.
    pub at: i128,
    pub cmd: VsCommand,
}

/// The latest [`PlaybackState`], published by the master's RT thread after
/// every block that left its stage settled (no ramp, no command waiting,
/// no fade) or played without one; read without waiting. For a follower
/// attaching (the log only has what came after it) and for one that fell
/// more than [`LOG_LEN`] entries behind.
#[derive(Debug, Default)]
pub struct PlaybackStateSlot {
    cursor: AtomicU64,
    slot: LogSlot,
    writes: AtomicU64,
}

impl PlaybackStateSlot {
    /// Publish (RT, the single writer).
    pub fn publish(&self, state: PlaybackState) {
        let n = self.writes.load(Ordering::Relaxed);
        // The cursor goes inside the stamps too.
        self.slot.stamp.store(2 * n + 1, Ordering::Relaxed);
        fence(Ordering::Release);
        self.cursor.store(state.cursor, Ordering::Relaxed);
        self.slot.store(2 * n + 1, state.at, state.cmd);
        self.writes.store(n + 1, Ordering::Release);
    }

    /// The latest state, `None` before the first (or when the writer kept
    /// the read from settling).
    pub fn read(&self) -> Option<PlaybackState> {
        for _ in 0..READ_TRIES {
            let s0 = self.slot.stamp.load(Ordering::Acquire);
            if s0 == 0 {
                return None;
            }
            let cursor = self.cursor.load(Ordering::Relaxed);
            fence(Ordering::Acquire);
            match self.slot.load() {
                (s1, Some((at, cmd))) if s1 == s0 => {
                    return Some(PlaybackState { cursor, at, cmd });
                }
                _ => std::hint::spin_loop(),
            }
        }
        None
    }
}
