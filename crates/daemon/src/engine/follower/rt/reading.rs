//! One period's reading: the master's published position, the loop, the pad
//! and the status.

use super::super::controls::{rate_family, seed_loop};
use super::super::pad::{PAD_SETTLE_S, PadPlan, pad_plan};
use super::{FollowerRt, Swap, period_seconds};
use crate::engine::tee::{MAX_COMP_MS, decode_pos, max_comp_frames, step_frames};
use audivane_dsp_core::time::drift::{BiasTracker, FRAME, Reading};
use std::sync::atomic::Ordering;

/// The standard deviations of the devices' short-window reading bias a
/// placement allows for, where it is not taken out of the readings.
const BIAS_SIGMAS: f64 = 2.0;

/// What the readings' bias may be beyond what the bias trackers see
/// (seconds, an RMS; `windows`: on Windows devices). WASAPI readings wander
/// slower than the trackers' window: against their long-run line, the mean
/// of a placement's readings (0.13 to 0.7 s of them) was off by 15 to 46 µs
/// RMS on hardware at 256 and 512-frame periods. Counted into the bias bound
/// ([`BIAS_SIGMAS`] of it), so a placed follower is not muted on that
/// wander, nor a short window's slope taken for drift. Three times the bound
/// (what the gate and the skip thresholds allow for) stays within the
/// acquisition's skip threshold, and the bound within the Windows placement
/// floor (the lock waits for it there).
fn reading_wander_s(windows: bool) -> f64 {
    if windows { 50e-6 } else { 0.0 }
}

/// How far a point of the master's off its line is held back for a period
/// (seconds): past a coarse 1 ms grid's step and its async packets. A late
/// reading spans a whole master period of the follower's readings (seven
/// at 128-frame periods against the master's 1024): read as a jump, it
/// would place the follower out and back.
const MASTER_ODD_S: f64 = 1.5e-3;

impl FollowerRt {
    /// The pad's length the master's chain latency and compensation ask for
    /// (device frames), and whether the master's compensation still falls
    /// short of this follower's chain (it would play late). `None` without
    /// compensation or before the master has mapped a block.
    fn pad_target(&self) -> Option<PadPlan> {
        if !self.controls.compensate() {
            return None;
        }
        let master = self.shared.master_chain_graph.get();
        if !master.is_finite() {
            return None;
        }
        let comp = self.shared.comp_frames.load(Ordering::Relaxed) as f64;
        let own = self.out_graph(self.chain.latency_out_frames());
        let r = self.p.ratio;
        let want = (master + comp - own) * f64::from(r.up) / f64::from(r.down.max(1));
        let can_grow = comp < max_comp_frames(self.p.graph_rate) as f64
            && own - master <= MAX_COMP_MS * 1e-3 * f64::from(self.p.graph_rate);
        Some(pad_plan(want, self.pad.max(), can_grow))
    }

    /// Once a period: the pad follows its target once that has held still
    /// for [`PAD_SETTLE_S`] with no chain of its own on the way (a chain
    /// edit swaps both sides a little apart); until then, and while the
    /// master's compensation is short, the follower is shut (it would play
    /// out of place). Before the loop has placed it, at once.
    fn update_pad(&mut self) {
        let Some(plan) = self.pad_target() else {
            self.pad.set(0, false);
            self.status
                .comp_late_ms
                .store(f64::to_bits(0.0), Ordering::Relaxed);
            return;
        };
        let (want, short) = (plan.target, plan.short);
        self.status.comp_late_ms.store(
            f64::to_bits(plan.late_frames / f64::from(self.p.device_rate) * 1e3),
            Ordering::Relaxed,
        );
        if want != self.pad_want {
            self.pad_want = want;
            self.pad_since = self.rendered;
        }
        if !self.lp.aligned() {
            if want != self.pad.delay() {
                self.pad.jump(want);
            }
            self.pad.set(want, false);
            return;
        }
        let in_flight = !matches!(self.swap, Swap::Idle)
            || self.swaps.as_ref().is_some_and(|s| s.incoming.slots() > 0);
        let settled = self.rendered.saturating_sub(self.pad_since) as f64
            >= PAD_SETTLE_S * f64::from(self.p.device_rate);
        // (A frame of rounding is the loop's.)
        let off = want.abs_diff(self.pad.delay()) > 1;
        let target = if settled && !in_flight && off {
            want
        } else {
            self.pad.delay()
        };
        self.pad.set(target, short || off);
    }
}

impl FollowerRt {
    /// One period's reading of the follower's device (`written` its frames
    /// written so far): the master's published position, the detector, the
    /// loop, ε for the coming period, skips and the status.
    pub fn on_reading(&mut self, reading: Reading) {
        self.on_reading_synced(reading, Some(reading.time_ns));
    }

    /// [`Self::on_reading`] where the loop takes the reading at `sync_ns`
    /// (the device's coherent clock fit,
    /// [`super::super::device::FollowerPcm::sync_time_ns`]); measurements
    /// keep its own time. `None`: the reading does not steer the loop (as an
    /// outlier), the period goes on without it.
    pub fn on_reading_synced(&mut self, reading: Reading, sync_ns: Option<i64>) {
        self.note_measure_time(&reading);
        let synced = sync_ns.map(|time_ns| Reading { time_ns, ..reading });
        self.update_pad();
        let g = f64::from(self.p.graph_rate);
        let period_s = period_seconds(&self.p);
        let chain_seq = self.shared.chain_seq.load(Ordering::Relaxed);
        if chain_seq != self.chain_seq {
            self.chain_seq = chain_seq;
            self.hold_chain();
            // (The master's position at its DAC moves with its chain.)
            self.bias_m.rebase();
        }
        let pair_gen = self.controls.pair_gen.load(Ordering::Acquire);
        if pair_gen != self.pair_gen {
            // Another master (or the disk's memory for this pair): its
            // clock ratio is not the last master's.
            self.pair_gen = pair_gen;
            let mem = self.controls.memory_at(rate_family(self.p.device_rate));
            seed_loop(&mut self.lp, mem);
            self.locked = false;
            self.bias_m = BiasTracker::new();
            self.bias_m.remember_rms_s(mem.master_bias_s);
            self.bias_f.remember_rms_s(mem.follower_bias_s);
        }
        let point = self.shared.position.read();
        self.master_valid = point.is_some();
        if !self.master_valid {
            // The master stopped (or plays nothing to follow): the ring's
            // end stops while the follower plays on, so what it has ahead
            // falls without anything an alignment could cover (hundreds of
            // ms before a rate change).
            self.slack_min = f64::INFINITY;
            self.known_jump = 0;
            self.slack_best = f64::NAN;
            self.slack_low = f64::NAN;
            self.slack_void = true;
        }
        if let Some(p) = point {
            if self.master_epoch.is_some_and(|e| e != p.epoch) && self.started {
                // A new master stream: where it plays from is measured
                // again (the follower played on, its read point ran on
                // through a pause).
                self.lp.realign();
            }
            if self.master_epoch != Some(p.epoch) {
                self.bias_m.rebase();
            }
            self.master_epoch = Some(p.epoch);
            // The master's reading against its clock: a new stream, a known
            // step, a speed change or a ramp starts its fit again.
            let (t_seen, shift_seen, speed_seen) = self.bias_m_seen;
            if p.ramping || p.shift != shift_seen || p.speed != speed_seen {
                self.bias_m.rebase();
            }
            if p.time_ns != t_seen {
                self.bias_m_dev = if p.ramping {
                    f64::NAN
                } else {
                    self.bias_m
                        .push(
                            p.pos as f64 / FRAME as f64,
                            p.time_ns as f64 * 1e-9,
                            g * p.speed,
                        )
                        .unwrap_or(f64::NAN)
                };
            }
            if p.time_ns != t_seen {
                let odd = !self.master_odd
                    && !p.ramping
                    && self.master_line.is_some_and(|(pos, t, epoch, shift)| {
                        let line =
                            pos as f64 / FRAME as f64 + (p.time_ns - t) as f64 * 1e-9 * g * p.speed;
                        epoch == p.epoch
                            && shift == p.shift
                            && (p.pos as f64 / FRAME as f64 - line).abs() > MASTER_ODD_S * g
                    });
                self.master_odd = odd;
                if !odd {
                    self.master_line = Some((p.pos, p.time_ns, p.epoch, p.shift));
                }
            }
            self.bias_m_seen = (p.time_ns, p.shift, p.speed);
            if !self.master_odd {
                self.det.master_position(p.pos, p.time_ns);
            }
            if p.speed != self.master_speed && p.speed.is_finite() && p.speed > 0.0 {
                self.master_speed = p.speed;
                self.det.set_master_rate(g * p.speed);
            }
            self.master_ramping = p.ramping;
        }
        // The master's known steps (an alignment change, its stage
        // installed or retired), stored before the point above was: the
        // same step here at once, and the readings held until the master's
        // DAC has played it too.
        // (The announcement first: the master clears it only after the
        // step it announced is in `steps`.)
        self.announced = decode_pos(self.shared.step_announce.load(Ordering::Acquire));
        let steps = self.shared.steps.load(Ordering::Acquire) as i64;
        if steps != self.step_seen {
            let frames = step_frames(steps.wrapping_sub(self.step_seen));
            self.step_seen = steps;
            let at = self.shared.step_at.load(Ordering::Relaxed) as i64;
            if self.known_step(frames, 0.0) {
                self.deferred_at = Some(at);
            }
        }
        // The trim and the lateness are playback time. A change of either is a
        // step the follower takes exactly (later: it repeats), in source frames
        // at its own stage's speed: the skip moves its read point there, so its
        // output in time moves by the frames over that speed (through a master
        // ramp the master's DAC still plays the old speed while the follower's
        // stage, ahead of it, plays the new). A speed change is not a step: the
        // follower replays the master's commands at the same source positions,
        // so its lateness in frames follows the speed by itself, and only the
        // detector's offset follows it, at the master's published speed.
        let lateness = self.controls.trim_ms() + self.controls.lag_ms();
        if lateness != self.lateness_ms {
            if self.lateness_ms.is_finite() {
                self.known_step(0.0, lateness - self.lateness_ms);
            }
            self.lateness_ms = lateness;
        }
        let offset = lateness * 1e-3 * g * self.master_speed;
        if offset != self.offset {
            self.offset = offset;
            self.det.set_offset(offset);
        }
        let rate_now = g * self.stage.envelope_step().to_f64();
        if rate_now != self.loop_rate {
            self.loop_rate = rate_now;
            self.lp.set_rate(rate_now);
            // (The slack in playback time moves with the speed.)
            self.slack_best = f64::NAN;
            self.slack_low = f64::NAN;
        }
        // The reading counts when the master is valid and steady, past its
        // known steps, and the frame at the DAC was written after the last
        // skip or restart (none pending).
        let usable = self.master_valid
            && !self.master_odd
            && self.started
            && !self.master_ramping
            && point.is_some_and(|p| p.shift == self.step_seen)
            && self.pending_skip == 0
            && !self.deferred
            && reading.played().is_some_and(|f| f >= self.hold_until);
        let e = match synced {
            Some(r) if usable => self.det.follower(r, &self.map),
            _ => None,
        };
        let e = e.unwrap_or(f64::NAN);
        // Each device's reading bias against its long-run mean, taken out
        // where its fit has run (both devices' reading noise goes with it);
        // where it has not, what a short window's bias may be bounds the
        // placement and the lock.
        let dev_f = synced
            .and_then(|r| {
                self.bias_f.push(
                    r.played()? as f64,
                    r.time_ns as f64 * 1e-9,
                    f64::from(self.p.device_rate),
                )
            })
            .unwrap_or(f64::NAN);
        let r = self.p.ratio;
        let src_per_device =
            self.stage.envelope_step().to_f64() * f64::from(r.down) / f64::from(r.up.max(1));
        let out = (self.bias_m.established(), self.bias_f.established());
        if out != self.bias_out {
            // The readings before do not compare with these (a device's
            // bias was in them, or is now).
            self.bias_out = out;
            self.lp.forget_readings();
        }
        // (A device whose deviations are taken out, without one for this
        // reading: an outlier, not used.)
        let outlier = (out.0 && !self.bias_m_dev.is_finite()) || (out.1 && !dev_f.is_finite());
        let mut e = if outlier { f64::NAN } else { e };
        if out.0 && self.bias_m_dev.is_finite() {
            e -= self.bias_m_dev;
        }
        if out.1 && dev_f.is_finite() {
            e += dev_f * src_per_device;
        }
        // What each device's reading bias may still be (seconds), as a
        // bound (placement and the lock wait for the floor less it) and a
        // spread (how far the readings may stray without the follower being
        // out of place): where it is taken out, what the line's offset may
        // be off by (nothing once a whole fit has run); on a coarse grid not
        // yet seen through a whole sweep, nothing to wait for but a step of
        // spread (heard at once, up to about a packet off until the sweep
        // has been seen: at a wrap the readings jump a whole packet from a
        // follower that went along with them); its short-window RMS where that was
        // measured (now or on an earlier run); unknown before its grid is
        // told. On Windows the readings' slow wander adds to the bound.
        let left = |t: &BiasTracker| -> (f64, f64) {
            if t.established() {
                (BIAS_SIGMAS * t.left_s(), 0.0)
            } else if let Some(q) = t.coarse_grid_s() {
                (0.0, q)
            } else if t.rms_known() {
                (BIAS_SIGMAS * t.rms_s(), 0.0)
            } else if !t.grid_known() {
                // (Not placed before its grid is told, a fraction of a
                // second once.)
                (f64::INFINITY, 0.0)
            } else {
                (0.0, 0.0)
            }
        };
        let (bm, sm) = left(&self.bias_m);
        let (bf, sf) = left(&self.bias_f);
        let mut bound_s = bm.hypot(bf);
        if cfg!(windows) {
            bound_s = bound_s.hypot(BIAS_SIGMAS * reading_wander_s(true));
        }
        let bound = bound_s * self.loop_rate;
        self.lp.set_spread(sm.hypot(sf) * self.loop_rate);
        self.lp.set_bias_bound(bound);
        let c = self.lp.update(e, period_s);
        self.rate_est.push(e, self.loop_rate);
        if c.skip != 0 {
            // The loop places the follower anew: no remainder carries.
            self.step_rest = 0.0;
            self.pending_skip += c.skip;
            self.rate_est.skipped(c.skip as f64);
            self.status.skips.fetch_add(1, Ordering::Relaxed);
        }
        if c.skip != 0 || self.lp.skip_pending() || !self.lp.aligned() {
            // The read point was not where it should be (a skip moves it:
            // a re-sync from lock, or a second skip of the acquisition
            // after a first alignment that was off): the slack measured
            // against it is not what the follower lacks, and would grow
            // the alignment or its lateness by as much (once by seconds,
            // after a reopen).
            self.slack_min = f64::INFINITY;
            self.known_jump = 0;
            self.slack_best = f64::NAN;
            self.slack_low = f64::NAN;
        }
        self.locked = c.locked;
        // ε over the coming period, from where the stage is.
        let from = self.stage.epsilon();
        self.rate_est.advance(period_s, self.seg_from, self.seg_to);
        self.seg_start = self.graph_out;
        self.seg_from = from;
        self.seg_to = (c.eps, c.eps_slope);
        self.seg_h = period_s;
        // The source slack, as playback time, at the worst phase of the
        // two clocks: the window's samples are a follower period apart, and
        // the ring's end steps by a master write, so the least within the
        // window can miss the worst by the shorter of the two (the
        // spacing). The window's least less the spacing is a lower bound of
        // the worst at any phase, and so is the best of them since the
        // last change: the phase drifts (by ppm), and a bound taken at the
        // worst phase itself would count the spacing twice, growing the
        // alignment by it once per session. Its own known steps shift the
        // best by what they move; anything else starts it again (a skip, an
        // xrun, a chain or speed change, a new master write size), and so
        // does a window that came within 1 ms of running out.
        self.slack_age += period_s;
        let window = if self.slack_first {
            FIRST_SLACK_WINDOW_S
        } else {
            SLACK_WINDOW_S
        };
        if self.slack_age >= window {
            let spacing = (period_s * self.loop_rate).min(self.known_jump as f64);
            self.slack_last = if self.slack_min.is_finite() && !self.slack_void {
                let ms = |f: f64| f / self.loop_rate * 1e3;
                let bound = ms(self.slack_min - spacing);
                let moved = ms((spacing - self.spacing_prev).abs());
                if ms(self.slack_min) < 1.0
                    || moved.is_nan()
                    || moved > 1.0
                    || self.slack_best.is_nan()
                {
                    self.slack_best = bound;
                } else {
                    self.slack_best = self.slack_best.max(bound);
                }
                self.slack_low = if self.slack_low.is_nan() {
                    bound
                } else {
                    self.slack_low.min(bound)
                };
                self.spacing_prev = spacing;
                self.slack_best
            } else {
                f64::NAN
            };
            if self.slack_last.is_finite() {
                self.slack_first = false;
            }
            self.slack_min = f64::INFINITY;
            self.known_jump = 0;
            self.slack_age = 0.0;
            self.slack_void = false;
            if self.lead_max.is_finite() {
                self.lead_last = self.lead_max / self.loop_rate * 1e3;
            }
            self.lead_max = f64::NEG_INFINITY;
        }
        self.publish(reading);
    }
}

/// The window the source slack is the minimum over, seconds, and the
/// first one of a stream (the alignment it sets comes within a fraction of
/// a second: a follower is heard from the first second).
const SLACK_WINDOW_S: f64 = 1.0;
const FIRST_SLACK_WINDOW_S: f64 = 0.25;

#[cfg(test)]
mod tests {
    use super::super::{WINDOWS_PLACE_ERROR_S, loop_config};
    use super::{BIAS_SIGMAS, reading_wander_s};
    use audivane_dsp_core::time::drift::{DriftLoop, LoopConfig};

    #[test]
    fn other_platforms_keep_the_default_placement() {
        assert_eq!(loop_config(false), LoopConfig::default());
        assert_eq!(reading_wander_s(false), 0.0);
    }

    #[test]
    fn windows_wander_bound_fits_the_floor_and_the_skips() {
        let cfg = loop_config(true);
        let default = LoopConfig::default();
        assert_eq!(cfg.place_error_s, WINDOWS_PLACE_ERROR_S);
        // Only the floor moves: the skip, gate and lock thresholds stay.
        assert_eq!(
            LoopConfig {
                place_error_s: default.place_error_s,
                ..cfg
            },
            default
        );
        let bound = BIAS_SIGMAS * reading_wander_s(true);
        assert!(bound > 0.0);
        // The gate and the skips allow for three times the bound: not
        // wider than their own thresholds.
        assert!(3.0 * bound < cfg.acquire_skip_s);
        assert!(3.0 * bound < cfg.gate_s);
        // The lock waits for the bound within the floor, and a placement
        // needs room beside it for the readings' noise.
        assert!(bound <= 0.5 * cfg.place_error_s);
        assert!(DriftLoop::new(cfg, 48_000.0, 768.0 / 48_000.0).is_ok());
    }
}
