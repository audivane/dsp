//! The master's commands and known steps: the log replay, restarts and the
//! skips that move the read point.

use super::super::num::fixed;
use super::{FollowerRt, STAGE_FRAMES, STARVED_S};
use crate::engine::tee::{LOG_LEN, LogRead, LoggedCommand, VsCommand};
use audivane_dsp_core::time::drift::{EPS_MAX, FRAME};
use audivane_dsp_core::time::varispeed::MAX_SPEED;
use std::sync::atomic::Ordering;

/// Log entries one call looks at, at most (bounded RT time).
const LOG_STEPS: usize = 2 * LOG_LEN;

impl FollowerRt {
    /// A due command that restarts the stage (`Reset`, `Off`): applied at
    /// once when it changes nothing audible, otherwise once muted.
    pub(super) fn request_reset(&mut self, cmd: VsCommand) {
        let (speed, limit, ramp_ms) = match cmd {
            VsCommand::Reset {
                speed,
                limit,
                ramp_ms,
            } => (speed, limit, ramp_ms),
            VsCommand::Off => (1.0, MAX_SPEED, 0.0),
            _ => return,
        };
        let st = &mut self.stage;
        let target = speed.min(limit);
        if !st.ramping() && st.envelope_step().to_f64() == target {
            // Already there: the cap and the request, no restart.
            st.set_speed_limit(limit);
            let _ = st.set_speed(speed, ramp_ms);
            return;
        }
        self.pending_reset = Some(cmd);
    }

    /// Apply a pending restart (muted): the stage restarts at the state,
    /// taking again the frames its filters held so its position carries on.
    pub(super) fn apply_reset(&mut self, cmd: VsCommand) {
        let (speed, limit, ramp_ms) = match cmd {
            VsCommand::Reset {
                speed,
                limit,
                ramp_ms,
            } => (speed, limit, ramp_ms),
            _ => (1.0, MAX_SPEED, 0.0),
        };
        let held = ((i128::from(self.want) * FRAME - self.here()) / FRAME)
            .clamp(0, self.src.history as i128);
        let st = &mut self.stage;
        st.set_speed_limit(limit);
        let _ = st.set_speed(speed, ramp_ms);
        st.reset();
        self.want -= (held as u64).min(self.want);
        self.origin = i128::from(self.want) * FRAME;
        self.hold_until = self.hold_until.max(self.rendered);
    }

    /// Move the read point by the pending skip (muted), never before the ring's
    /// first frame. When the source it lands on is not there (a repeat further
    /// back than the history, or ahead of what the master has written), the
    /// follower stays shut until it is: the fade opens only on frames held
    /// (`stage_call`), and ahead of the source it starves, its slack says so
    /// and the alignment or its lateness grows to cover it.
    pub(super) fn apply_skip(&mut self) {
        let mut s = std::mem::take(&mut self.pending_skip);
        if self.stage.ramping() {
            // Inside a ramp (a step past its deadline): the skip moves the
            // ramp the follower should play by `s` frames of source, but
            // the stage's envelope keeps its timing, so over the rest of the
            // ramp the follower gains `s · (v_end − v) / v` frames on where
            // it should be. Taken out here: the readings, held through the
            // ramp, find it in place after it.
            let v = self.stage.envelope_step().to_f64();
            let v_end = self.stage.target();
            if v > 0.0 && v_end.is_finite() {
                s += (s as f64 * (v_end - v) / v).round() as i64;
            }
        }
        // The slack moves by the skip (a skip of the loop's has started it
        // again already).
        self.slack_best -= s as f64 / self.loop_rate * 1e3;
        self.slack_low -= s as f64 / self.loop_rate * 1e3;
        let from = self.want;
        self.want = self.want.saturating_add_signed(s);
        self.origin += (i128::from(self.want) - i128::from(from)) * FRAME;
        // (A hold already running, a chain swap's, keeps its end.)
        self.hold_until = self.hold_until.max(self.rendered);
        let ahead = self.want + self.fade.len as u64;
        if self.want < self.src.base || ahead > self.src.known_end(&self.reader) {
            self.starved = self
                .starved
                .max((STARVED_S * f64::from(self.p.graph_rate)) as usize);
        } else {
            // What it ran short of was at the read point it left (ahead of
            // the source, through a pause).
            self.starved = 0;
        }
    }

    /// A skip of `k` source frames keeps the follower's stage where the
    /// master's is: the stage's envelope runs on output frames, not on the
    /// source, so a skip inside a ramp, or across a command (one due within
    /// the frames it jumps, or one applied within those it repeats), would
    /// play part of the source at the other speed.
    pub(super) fn skip_clear(&self, k: i64) -> bool {
        if self.stage.ramping() || self.pending_reset.is_some() {
            return false;
        }
        let here = self.here();
        // The skip lands once the fade has shut, at a call's start: the
        // stage runs on that far first (the fade and two periods).
        let r = self.p.ratio;
        let period = self.p.period * r.down as usize / r.up.max(1) as usize;
        let run = (self.fade.len + 2 * period) as f64 * self.stage.peak_until_settled().max(1.0);
        let span = i128::from(k.unsigned_abs()) * FRAME + fixed(run + 2.0);
        if k < 0 {
            return self.last_cmd_at < here - span;
        }
        let Some(cur) = self.log_cursor else {
            return true;
        };
        match self.shared.log.get(cur) {
            LogRead::Entry(e) => {
                !matches!(e.cmd, VsCommand::Speed { .. } | VsCommand::Limit(_))
                    || e.at > here + span
            }
            _ => true,
        }
    }

    /// The log's entries due at the stage's next call; returns the output
    /// frames until the next entry, when it falls ahead.
    pub(super) fn replay_log(&mut self) -> Option<usize> {
        for _ in 0..LOG_STEPS {
            if self.pending_reset.is_some() {
                return None;
            }
            let Some(cur) = self.log_cursor else {
                // Joining: the master's state, then the log after it.
                let st = self.shared.state.read()?;
                self.request_reset(st.cmd);
                self.log_cursor = Some(st.cursor);
                continue;
            };
            match self.shared.log.get(cur) {
                LogRead::NotYet => return None,
                LogRead::Lost => {
                    // More than the log keeps behind: the state again, if
                    // it is newer.
                    match self.shared.state.read() {
                        Some(st) if st.cursor > cur => {
                            self.request_reset(st.cmd);
                            self.log_cursor = Some(st.cursor);
                        }
                        _ => self.log_cursor = Some(self.shared.log.head()),
                    }
                }
                LogRead::Entry(e) => match e.cmd {
                    VsCommand::Reset { .. } | VsCommand::Off => {
                        self.request_reset(e.cmd);
                        self.log_cursor = Some(cur + 1);
                    }
                    VsCommand::Lost => match self.shared.state.read() {
                        Some(st) if st.cursor > cur => {
                            self.request_reset(st.cmd);
                            self.log_cursor = Some(st.cursor);
                        }
                        _ => self.log_cursor = Some(cur + 1),
                    },
                    VsCommand::Speed { .. } | VsCommand::Limit(_) => {
                        let here = self.here();
                        let step = (self.stage.step().bits() as i128).max(1);
                        let gap = e.at - here;
                        if gap > step / 2 {
                            // Ahead (the master logs them ahead, by the
                            // followers' lead). A restart logged after it
                            // supersedes it (the master dropped it).
                            if let Some(j) = self.restart_after(cur) {
                                self.log_cursor = Some(j);
                                continue;
                            }
                            // The call ends where it starts (within half a
                            // step): while the speed moves, short of it at
                            // the fastest step, then closer.
                            let k = if self.stage.ramping() {
                                let peak = fixed(self.stage.peak_until_settled() * (1.0 + EPS_MAX));
                                gap / peak.max(step)
                            } else {
                                (gap + step / 2) / step
                            };
                            return Some(k.clamp(1, STAGE_FRAMES as i128) as usize);
                        }
                        // (Before the loop's first alignment the read
                        // point is anywhere: not late, only unplaced.)
                        if e.at < here - step && self.lp.aligned() {
                            self.status.late_commands.fetch_add(1, Ordering::Relaxed);
                        }
                        match e.cmd {
                            VsCommand::Speed { speed, ramp_ms } => {
                                let _ = self.stage.set_speed(speed, ramp_ms);
                            }
                            VsCommand::Limit(max) => self.stage.set_speed_limit(max),
                            _ => {}
                        }
                        self.last_cmd_at = here;
                        self.log_cursor = Some(cur + 1);
                    }
                },
            }
        }
        None
    }

    /// The first restart (`Reset`, `Off`, `Lost`) in the log after entry
    /// `cur`, if one is there yet.
    pub(super) fn restart_after(&self, cur: u64) -> Option<u64> {
        let head = self.shared.log.head();
        (cur + 1..head.min(cur + 1 + LOG_LEN as u64)).find(|&j| {
            matches!(
                self.shared.log.get(j),
                LogRead::Entry(LoggedCommand {
                    cmd: VsCommand::Reset { .. } | VsCommand::Off | VsCommand::Lost,
                    ..
                })
            )
        })
    }
}

impl FollowerRt {
    /// A step of the follower's position it knows exactly: `frames` source
    /// frames (the master's, later negative) and `ms` more lateness (its trim
    /// and lateness, later positive). It waits for a clear stretch of the source
    /// (`skip_clear`; the follower plays on, its readings held), then whole
    /// frames are skipped under the fade, the loop left as it is (locked, its
    /// rate state and filters), so the error carries on within half a frame.
    /// Before the loop's first alignment, that alignment takes it, from readings
    /// after the step only.
    /// Returns whether it waits as a skip (not taken by an alignment).
    pub(super) fn known_step(&mut self, frames: f64, ms: f64) -> bool {
        if !self.started || !frames.is_finite() || !ms.is_finite() {
            return false;
        }
        if !self.lp.aligned() {
            // (A loop placing keeps its rate state: only the readings
            // before the step go.)
            if self.lp.trusted() {
                self.lp.realign();
            } else {
                self.lp.reset();
            }
            self.step_rest = 0.0;
            return false;
        }
        self.status.known_steps.fetch_add(1, Ordering::Relaxed);
        if !self.deferred {
            self.deferred_since = self.graph_out;
        }
        self.deferred = true;
        self.deferred_frames += frames;
        self.deferred_ms += ms;
        true
    }

    /// The waiting known steps in source frames now (the lateness at the
    /// stage's speed: the skip moves its read point, so its output moves
    /// in time by the frames over that speed).
    pub(super) fn deferred_step(&self) -> f64 {
        let v = self.stage.envelope_step().to_f64();
        self.deferred_frames - self.deferred_ms * 1e-3 * f64::from(self.p.graph_rate) * v
    }

    /// Take the waiting known steps (`frames` of them now) as a skip of
    /// whole frames; the rest carries into the next one.
    pub(super) fn commit_step(&mut self, frames: f64) {
        let parts = (
            self.deferred_frames,
            self.deferred_ms,
            self.step_rest,
            self.deferred_since,
        );
        self.deferred = false;
        self.deferred_at = None;
        self.deferred_frames = 0.0;
        self.deferred_ms = 0.0;
        let total = frames + self.step_rest;
        let k = total.round() as i64;
        self.step_rest = total - k as f64;
        if k == 0 {
            return;
        }
        self.pending_skip += k;
        self.committed = Some((parts.0, parts.1, parts.2, k, parts.3));
        // The raw phase carries what the error kept of it.
        self.rate_est.skipped(k as f64 - frames);
        // The slack before it is not what the follower has now.
        self.slack_min = f64::INFINITY;
        self.known_jump = 0;
    }
}
