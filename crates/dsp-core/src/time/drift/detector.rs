//! The phase detector: the master's and the follower's positions in source frames.

use super::{FRAME_F, PositionMap, Reading};

/// The phase error between the master and a follower, in source frames:
/// positive when the follower plays behind the master.
#[derive(Clone, Debug)]
pub struct PhaseDetector {
    /// Master source frames per second (the nominal rate times the speed).
    master_rate: f64,
    /// The latest master position and its time.
    master: Option<(i128, i64)>,
    /// The follower's intended lag behind the master, source frames (a
    /// trim: the devices' own latencies, speaker distance).
    offset: f64,
    /// Readings older than this are not used, ns.
    max_age_ns: i64,
}

impl PhaseDetector {
    /// A detector for a master playing `master_rate` source frames per
    /// second.
    pub fn new(master_rate: f64) -> Self {
        Self {
            master_rate,
            master: None,
            offset: 0.0,
            max_age_ns: 1_000_000_000,
        }
    }

    /// The master's source rate changed (a speed change).
    pub fn set_master_rate(&mut self, rate: f64) {
        self.master_rate = rate;
    }

    /// The follower's intended lag behind the master, source frames.
    pub fn set_offset(&mut self, frames: f64) {
        self.offset = frames;
    }

    /// Forget the master's position (its stream restarted).
    pub fn reset(&mut self) {
        self.master = None;
    }

    /// A master reading, with the master's position map. Returns false when
    /// it could not be placed (an xrun's delay, no map yet).
    pub fn master(&mut self, reading: Reading, map: &PositionMap) -> bool {
        match reading.played().and_then(|f| map.source_at(f)) {
            Some(p) => {
                self.master = Some((p, reading.time_ns));
                true
            }
            None => false,
        }
    }

    /// The master's source position at its DAC (64.64) at `time_ns`, as
    /// the master's own thread works it out from its reading and map and
    /// publishes it.
    pub fn master_position(&mut self, pos: i128, time_ns: i64) {
        self.master = Some((pos, time_ns));
    }

    /// The phase error at a follower reading, source frames: the master's
    /// position moved to the reading's time at the nominal rate, minus the
    /// follower's, minus the offset. `None` without a recent master
    /// position or when the reading cannot be placed.
    pub fn follower(&self, reading: Reading, map: &PositionMap) -> Option<f64> {
        let (pm, tm) = self.master?;
        let pf = map.source_at(reading.played()?)?;
        let dt = reading.time_ns.checked_sub(tm)?;
        if dt.abs() > self.max_age_ns {
            return None;
        }
        let diff = (pm - pf) as f64 / FRAME_F;
        Some(diff + self.master_rate * dt as f64 * 1e-9 - self.offset)
    }
}
