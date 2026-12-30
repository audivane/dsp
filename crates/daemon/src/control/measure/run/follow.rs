//! Following a posted job to its end: its progress, the drain, the release
//! and the continuity check.

use super::*;
use crate::engine::measure::{MeasureFault, MeasureJob, OutputPairState};
use audivane_protocol::ipc::{EngineState, MeasureContinuity, MeasureState};

use super::super::continuity::{continuity, continuity_note};
use super::super::limits::{ARM_TIMEOUT, DRAIN_MARGIN, RELEASE_TIMEOUT, STALL_TIMEOUT};

/// Allow time for pre-existing playback to drain without letting a
/// changing path extend the wait indefinitely. At most 15 s including
/// the ordinary arm allowance, within Roomcal's 60 s burst timeout.
fn arm_budget(job: &MeasureJob) -> Duration {
    let frames = job.pre_mute_frames.load(Ordering::Relaxed);
    let seconds = frames as f64 / f64::from(job.graph_rate.max(1));
    ARM_TIMEOUT + Duration::from_secs_f64(seconds.min(12.0))
}

/// A follower may still report i64::MIN for a tick after arming. Start
/// the stall clock then, excluding the whole pre-arm wait.
fn stalled(last: &mut Option<(Instant, i64)>, now: Instant, pos: i64) -> bool {
    if let Some((at, previous)) = *last
        && pos == previous
    {
        return now.duration_since(at) > STALL_TIMEOUT;
    }
    *last = Some((now, pos));
    false
}

impl Run {
    /// Publish the job's progress and timing.
    fn publish(&self, job: &MeasureJob, state: MeasureState) {
        self.set(|s| {
            s.state = state;
            s.source_frame = job.s0();
            let ceiling_dbfs = s.ceiling_dbfs;
            let mut progress = f64::INFINITY;
            for (t, d) in s.devices.iter_mut().zip(&job.devices) {
                let pos = d.pos.load(Ordering::Relaxed);
                let played = if pos == i64::MIN {
                    0
                } else {
                    pos.max(0) as u64
                };
                t.frames_played = played;
                progress = progress.min(played as f64 / f64::from(d.rate.max(1)));
                if let Some(sf) = d.start_frame() {
                    t.start_frame = Some(sf.round() as u64);
                }
                let ts = d.start_time_ns.load(Ordering::Acquire);
                t.start_time_ns = (ts != 0).then_some(ts);
                t.chain_latency_frames = d.chain();
                t.clamped_samples = d.clamped.load(Ordering::Relaxed);
                t.peak_dbfs = d.peak_dbfs();
                t.over_ceiling = d.over_ceiling(ceiling_dbfs);
                t.drained = d.done.load(Ordering::Acquire);
                if let Some(q) = d.queue() {
                    t.queue_frames = q;
                    t.latency_frames = t.chain_latency_frames + q;
                    t.latency_us = t.latency_frames * 1e6 / f64::from(t.rate_hz.max(1));
                }
            }
            s.progress_s = if progress.is_finite() { progress } else { 0.0 };
        });
    }

    /// How long the devices may take to drain after the injection's end:
    /// the longest processing and queue (an estimate until read), and a
    /// margin.
    fn drain_budget(&self, job: &MeasureJob) -> Duration {
        let s = self.state.lock();
        let longest = job
            .devices
            .iter()
            .zip(&s.devices)
            .map(|(d, t)| {
                let rate = f64::from(t.rate_hz.max(1));
                // From the injection's end to the device's last touched
                // frame (the chain's whole tail included), then the queue.
                let queue = d.queue().unwrap_or(0.2 * rate);
                (d.tail() + queue) / rate
            })
            .fold(0.0f64, f64::max);
        Duration::from_secs_f64(longest.min(60.0)) + DRAIN_MARGIN
    }

    /// Follow a posted job to its end: the state it ended in. It ends once
    /// every device's DAC has played the measurement out (or the run gave
    /// up on one), and the master's mute is back up.
    pub(super) fn follow(&self, job: &Arc<MeasureJob>) -> Result<MeasureState, RunFailure> {
        let posted = Instant::now();
        let mut last_progress = None;
        let mut stall: Option<String> = None;
        // When the injection ended everywhere (or the run began to end).
        let mut fed_at: Option<Instant> = None;
        let mut release_at: Option<Instant> = None;
        let mut drain_timed_out = false;
        loop {
            std::thread::sleep(Duration::from_millis(10));
            if self.state.engine_closed.load(Ordering::Acquire) {
                self.publish(job, MeasureState::Tail);
                self.set(|s| s.output_ended = Some(true));
                return Err(RunFailure::new(
                    MeasureErrorCode::DeviceLost,
                    "the daemon closed the measurement output",
                ));
            }
            let snap = self.engine.snapshot();
            if snap.format.is_none()
                && matches!(snap.state, EngineState::Error | EngineState::Idle)
                && job.s0().is_some()
            {
                if let Some(d) = job.devices.iter().find(|d| d.follower.is_none()) {
                    d.output_gone.store(true, Ordering::Release);
                }
                job.set_fault(MeasureFault::Interrupted);
            }
            let ending = job.ending();
            let disarmed = ending && job.disarm_unstarted();
            let armed = job.s0().is_some();
            // Claim the pending arm before reporting that nothing played.
            if !armed && !ending && posted.elapsed() > arm_budget(job) && job.disarm_unstarted() {
                let message = format!(
                    "the engine did not arm the measurement within {:.2} s ({:?} on {:?})",
                    arm_budget(job).as_secs_f64(),
                    snap.state,
                    snap.active_sink,
                );
                return Err(if job.expect_calibration.is_some() {
                    RunFailure::precondition(MeasureErrorReason::Calibration, message)
                } else {
                    RunFailure::new(MeasureErrorCode::PlaybackFailed, message)
                });
            }
            let fed = job
                .devices
                .iter()
                .all(|d| d.fed.load(Ordering::Acquire) || d.finished(disarmed));
            // Progress: the slowest device's position must move while it
            // injects (the audio thread stopped: a lost device, a stop).
            let pos = job
                .devices
                .iter()
                .filter(|d| !d.fed.load(Ordering::Relaxed))
                .map(|d| d.pos.load(Ordering::Relaxed))
                .min()
                .unwrap_or(i64::MAX);
            if armed && !fed && !ending && stalled(&mut last_progress, Instant::now(), pos) {
                job.set_fault(MeasureFault::Interrupted);
                stall = Some(format!(
                    "playback stopped ({:?}: {})",
                    snap.state,
                    snap.error.clone().unwrap_or_else(|| "no progress".into())
                ));
                continue;
            }
            if (fed || ending) && fed_at.is_none() {
                fed_at = Some(Instant::now());
            }
            match release_at {
                None => {
                    let drained = job.devices.iter().all(|d| d.finished(disarmed));
                    // (Read again each time: a follower knows its tail once
                    // its start reached the output.)
                    let late = fed_at.is_some_and(|t| t.elapsed() >= self.drain_budget(job));
                    if late && !drained && !drain_timed_out {
                        drain_timed_out = true;
                        self.state.drain_unconfirmed();
                        log::warn!(
                            "measure: {} did not drain",
                            self.undrained(job, disarmed).join(", ")
                        );
                    }
                    // Keep an explicit guard on the tail until the samples
                    // have drained or the old output has been dropped.
                    if drained || (late && job.ceiling.is_none()) {
                        job.release.store(true, Ordering::Release);
                        release_at = Some(Instant::now());
                    }
                }
                Some(t) => {
                    if job.released.load(Ordering::Acquire) || t.elapsed() > RELEASE_TIMEOUT {
                        self.publish(job, MeasureState::Tail);
                        self.check_continuity(job);
                        let undrained = self.undrained(job, disarmed);
                        self.set(|s| {
                            s.output_ended = Some(undrained.is_empty());
                            let ceiling_dbfs = s.ceiling_dbfs.unwrap_or(-1.0);
                            for t in &s.devices {
                                if t.clamped_samples > 0 {
                                    let n = format!(
                                        "{}: {} samples were clamped at {ceiling_dbfs} dBFS",
                                        t.device, t.clamped_samples
                                    );
                                    s.notes.push(n);
                                }
                            }
                        });
                        let fault = job.any_fault();
                        return if let Some(e) = stall {
                            Err(RunFailure::new(MeasureErrorCode::DeviceLost, e))
                        } else if fault == MeasureFault::OutputPair
                            || (!armed && job.accepted_output_pairs() == OutputPairState::Mismatch)
                        {
                            Err(RunFailure::precondition(
                                MeasureErrorReason::OutputPair,
                                MeasureFault::OutputPair.text(),
                            ))
                        } else if fault == MeasureFault::Precondition {
                            let message = job.expect_calibration.map_or(fault.text(), |expected| {
                                self.engine.calibration_change_message(expected)
                            });
                            Err(RunFailure::precondition(
                                self.precondition_reason(&snap.device),
                                message,
                            ))
                        } else if fault != MeasureFault::None {
                            let code = match fault {
                                MeasureFault::OverCeiling => MeasureErrorCode::OverCeiling,
                                MeasureFault::Interrupted => MeasureErrorCode::DeviceLost,
                                _ => MeasureErrorCode::PlaybackFailed,
                            };
                            Err(RunFailure::new(code, fault.text()))
                        } else if !undrained.is_empty() || drain_timed_out {
                            let message = if undrained.is_empty() {
                                "measurement output drained after its deadline".to_string()
                            } else {
                                format!(
                                    "{} did not finish playing the file within {:.1} s of its end",
                                    undrained.join(", "),
                                    self.drain_budget(job).as_secs_f64()
                                )
                            };
                            Err(RunFailure::new(MeasureErrorCode::StopUnconfirmed, message))
                        } else if job.cancel.load(Ordering::Acquire) {
                            Ok(MeasureState::Stopped)
                        } else {
                            Ok(MeasureState::Done)
                        };
                    }
                    continue;
                }
            }
            let state = if !armed
                || job
                    .devices
                    .iter()
                    .all(|d| d.pos.load(Ordering::Relaxed) < 0)
            {
                MeasureState::LeadIn
            } else if fed || ending {
                MeasureState::Tail
            } else {
                MeasureState::Playing
            };
            self.publish(job, state);
        }
    }

    /// The playback continuity check of every device, into the status and
    /// its notes.
    fn check_continuity(&self, job: &MeasureJob) {
        let checks: Vec<Option<MeasureContinuity>> = {
            let s = self.state.lock();
            job.devices
                .iter()
                .zip(&s.devices)
                .map(|(d, t)| {
                    continuity(
                        &d.readings.snapshot(),
                        t.rate_hz,
                        t.start_time_ns,
                        d.readings.dropped(),
                    )
                })
                .collect()
        };
        self.set(|s| {
            for (t, c) in s.devices.iter_mut().zip(checks) {
                if let Some(c) = &c {
                    if let Some(n) = continuity_note(&t.device, c) {
                        log::warn!("measure: {n}");
                        s.notes.push(n);
                    }
                    if c.dropped > 0 {
                        s.notes.push(format!(
                            "{}: the continuity check covers its first {} readings ({} more found no room)",
                            t.device, c.readings, c.dropped
                        ));
                    }
                }
                t.continuity = c;
            }
        });
    }

    /// The devices still playing the measurement out.
    fn undrained(&self, job: &MeasureJob, disarmed: bool) -> Vec<String> {
        let s = self.state.lock();
        job.devices
            .iter()
            .zip(&s.devices)
            .filter(|(d, _)| !d.finished(disarmed))
            .map(|(_, t)| t.device.clone())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use audivane_protocol::ipc::MeasureChain;

    #[test]
    fn long_pre_mute_extends_only_the_arm_budget_and_never_without_bound() {
        let job = MeasureJob::new(MeasureChain::Bypass, true, 1e-5, 72_000, 48_000, vec![])
            .with_ceiling_dbfs(-40.0);
        assert_eq!(arm_budget(&job), ARM_TIMEOUT);
        job.note_pre_mute_frames(192_000);
        job.note_pre_mute_frames(48_000);
        assert_eq!(arm_budget(&job), ARM_TIMEOUT + Duration::from_secs(4));
        let armed = Instant::now() + Duration::from_secs(4);
        let mut last = None;
        assert!(!stalled(&mut last, armed, i64::MIN));
        assert!(!stalled(&mut last, armed + STALL_TIMEOUT, -1));
        assert!(stalled(&mut last, armed + 3 * STALL_TIMEOUT, -1));
        job.note_pre_mute_frames(u64::MAX);
        assert_eq!(arm_budget(&job), Duration::from_secs(15));
    }
}
