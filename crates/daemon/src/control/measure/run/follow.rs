//! Following a posted job to its end: its progress, the drain, the release
//! and the continuity check.

use super::*;
use crate::engine::measure::{MeasureFault, MeasureJob};
use audivane_protocol::ipc::MeasureContinuity;

use super::super::continuity::{continuity, continuity_note};
use super::super::limits::{ARM_TIMEOUT, DRAIN_MARGIN, RELEASE_TIMEOUT, STALL_TIMEOUT};

impl Run {
    /// Publish the job's progress and timing.
    fn publish(&self, job: &MeasureJob, state: MeasureState) {
        self.set(|s| {
            s.state = state;
            s.source_frame = job.s0();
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
        let s = self.status.lock().unwrap_or_else(|e| e.into_inner());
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
    pub(super) fn follow(&self, job: &Arc<MeasureJob>) -> Result<MeasureState, String> {
        let posted = Instant::now();
        let mut last_progress = (Instant::now(), i64::MIN);
        let mut stall: Option<String> = None;
        // When the injection ended everywhere (or the run began to end).
        let mut fed_at: Option<Instant> = None;
        let mut release_at: Option<Instant> = None;
        let mut undrained: Vec<String> = Vec::new();
        loop {
            std::thread::sleep(Duration::from_millis(10));
            let snap = self.engine.snapshot();
            if self.stopped() {
                job.cancel.store(true, Ordering::Release);
            }
            let ending = job.ending();
            let armed = job.s0().is_some();
            if !armed && !ending && posted.elapsed() > ARM_TIMEOUT {
                // Nothing played (the mute never fell).
                return Err(format!(
                    "the engine did not start the measurement within {} s ({:?} on {:?})",
                    ARM_TIMEOUT.as_secs(),
                    snap.state,
                    snap.active_sink
                ));
            }
            let fed = job.devices.iter().all(|d| {
                d.fed.load(Ordering::Acquire) || (ending && !d.started.load(Ordering::Acquire))
            });
            // Progress: the slowest device's position must move while it
            // injects (the audio thread stopped: a lost device, a stop).
            let pos = job
                .devices
                .iter()
                .filter(|d| !d.fed.load(Ordering::Relaxed))
                .map(|d| d.pos.load(Ordering::Relaxed))
                .min()
                .unwrap_or(i64::MAX);
            if pos != last_progress.1 {
                last_progress = (Instant::now(), pos);
            } else if armed && !fed && !ending && last_progress.0.elapsed() > STALL_TIMEOUT {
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
                    let drained = job.devices.iter().all(|d| d.finished(ending));
                    // (Read again each time: a follower knows its tail once
                    // its start reached the output.)
                    let late = fed_at.is_some_and(|t| t.elapsed() >= self.drain_budget(job));
                    if drained || late {
                        if !drained {
                            undrained = self.undrained(job, ending);
                            log::warn!(
                                "measure: {} did not drain; lifting the mute anyway",
                                undrained.join(", ")
                            );
                        }
                        job.release.store(true, Ordering::Release);
                        release_at = Some(Instant::now());
                    }
                }
                Some(t) => {
                    if job.released.load(Ordering::Acquire) || t.elapsed() > RELEASE_TIMEOUT {
                        self.publish(job, MeasureState::Tail);
                        self.check_continuity(job);
                        self.set(|s| {
                            for t in &s.devices {
                                if t.clamped_samples > 0 {
                                    let n = format!(
                                        "{}: {} samples were clamped at -1 dBFS",
                                        t.device, t.clamped_samples
                                    );
                                    s.notes.push(n);
                                }
                            }
                        });
                        let fault = job.any_fault();
                        return if let Some(e) = stall {
                            Err(e)
                        } else if fault != MeasureFault::None {
                            Err(fault.text().to_string())
                        } else if !undrained.is_empty() {
                            Err(format!(
                                "{} did not finish playing the file within {:.1} s of its end",
                                undrained.join(", "),
                                self.drain_budget(job).as_secs_f64()
                            ))
                        } else if job.cancel.load(Ordering::Acquire) {
                            Ok(MeasureState::Stopped)
                        } else {
                            self.publish(job, MeasureState::Done);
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
            let s = self.status.lock().unwrap_or_else(|e| e.into_inner());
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
    fn undrained(&self, job: &MeasureJob, ending: bool) -> Vec<String> {
        let s = self.status.lock().unwrap_or_else(|e| e.into_inner());
        job.devices
            .iter()
            .zip(&s.devices)
            .filter(|(d, _)| !d.finished(ending))
            .map(|(_, t)| t.device.clone())
            .collect()
    }
}
