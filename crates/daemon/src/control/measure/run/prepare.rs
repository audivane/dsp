//! The job: wait for the engine and the followers, then build each device's
//! buffer.

use super::{Run, RunFailure};
use crate::engine::measure::{MeasureDevice, MeasureJob};
use audivane_protocol::ipc::{
    FollowerState, MeasureCeilingPreflight, MeasureChain, MeasureDeviceTiming, MeasureErrorCode,
    MeasureErrorReason,
};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::super::limits::{
    MAX_SAMPLES, max_peak_dbfs, peak_dbfs, projected_samples, readings_capacity,
};
use super::super::ready::{ReadyGate, readiness};

impl Run {
    /// Wait for the engine and the followers, then build the job.
    pub(super) fn prepare(&mut self) -> Result<Arc<MeasureJob>, RunFailure> {
        let mut gate = ReadyGate::new(Instant::now());
        let plan = loop {
            if self.stopped() {
                return Err(RunFailure::cancelled());
            }
            let snap = self.engine.snapshot();
            if snap.device != self.master && !snap.device.is_empty() {
                let reason = if self
                    .output_pairs
                    .as_ref()
                    .is_some_and(|pairs| pairs.has_master())
                {
                    MeasureErrorReason::OutputPair
                } else {
                    MeasureErrorReason::MainDevice
                };
                return Err(RunFailure::precondition(
                    reason,
                    format!(
                        "the main device changed ({} to {})",
                        self.master, snap.device
                    ),
                ));
            }
            if snap.waiting_for_device {
                return Err(RunFailure::new(
                    MeasureErrorCode::DeviceLost,
                    format!("the main device {} is unavailable", self.master),
                ));
            }
            let outputs = self.engine.outputs().unwrap_or_default();
            if let Some(lost) = outputs.followers.iter().find(|f| {
                f.state == FollowerState::Lost
                    && self
                        .routes
                        .iter()
                        .any(|(dev, _)| dev.as_deref() == Some(&f.device))
            }) {
                return Err(RunFailure::new(
                    MeasureErrorCode::DeviceLost,
                    format!("follower {} is unavailable", lost.device),
                ));
            }
            let check = readiness(&snap, &outputs, &self.routes, self.req.chain)?;
            if let Some(plan) = gate.step(Instant::now(), check)? {
                break plan;
            }
            std::thread::sleep(Duration::from_millis(50));
        };

        // The lead-in in graph frames, a whole number of the ratio's
        // `down` (so it is whole at the output rate too).
        let down = u64::from(plan.ratio.down.max(1));
        let lead_graph = ((self.req.lead_in_ms * 1e-3 * f64::from(plan.graph_rate) / down as f64)
            .ceil() as u64)
            * down;
        let injection_rate = |dev: &Option<String>| {
            if dev.is_none() && self.req.chain == MeasureChain::Bypass {
                plan.output_rate
            } else {
                plan.graph_rate
            }
        };
        // The buffers' size before any is built (a resample grows them).
        let projected = projected_samples(
            self.wav.channels[0].len(),
            self.wav.rate,
            self.routes
                .iter()
                .map(|(dev, chans)| (injection_rate(dev), chans.len())),
        );
        if projected > MAX_SAMPLES as u128 {
            return Err(format!(
                "the file is too long for these routes at {} Hz ({} M samples for every device together, at most {} M)",
                plan.graph_rate.max(plan.output_rate),
                projected >> 20,
                MAX_SAMPLES >> 20
            ).into());
        }
        let limit = max_peak_dbfs(self.req.chain);
        let mut devices = Vec::new();
        let mut notes = Vec::new();
        let mut total = 0usize;
        let mut timing = Vec::new();
        for ((dev, chans), (role, name, out_rate)) in self.routes.iter().zip(&plan.devices) {
            let master_bypass = dev.is_none() && self.req.chain == MeasureChain::Bypass;
            let rate = injection_rate(dev);
            let lead = if master_bypass {
                lead_graph * u64::from(plan.ratio.up) / down
            } else {
                lead_graph
            };
            let resampled = rate != self.wav.rate;
            if resampled {
                notes.push(format!(
                    "{name}: the file was resampled from {} to {rate} Hz",
                    self.wav.rate
                ));
            }
            if self.stopped() {
                return Err(RunFailure::cancelled());
            }
            let mut prepared_peak = f64::NEG_INFINITY;
            let mut routes = Vec::new();
            for &(channel, src) in chans {
                let x = &self.wav.channels[src];
                let samples = if resampled {
                    audivane_dsp_core::upsampling::resample::resample_offline(
                        x,
                        self.wav.rate,
                        rate,
                    )
                } else {
                    x.clone()
                };
                let p = peak_dbfs(&samples);
                prepared_peak = prepared_peak.max(p);
                if p > limit {
                    return Err(format!(
                        "after resampling to {rate} Hz the file peaks at {p:.2} dBFS on {name} channel {channel}, above {limit} dBFS"
                    ).into());
                }
                total += samples.len();
                if total > MAX_SAMPLES {
                    return Err(format!(
                        "the file is too long for {rate} Hz (more than {} M samples for every device together)",
                        MAX_SAMPLES >> 20
                    ).into());
                }
                routes.push((channel, samples));
            }
            if master_bypass && self.req.mute_others {
                self.check_bypass_ceiling(name, prepared_peak)?;
            }
            timing.push(MeasureDeviceTiming {
                device: name.clone(),
                role: role.clone(),
                channels: chans.iter().map(|(c, _)| *c as u32).collect(),
                rate_hz: *out_rate,
                injection_rate_hz: rate,
                resampled,
                latency_frames: 0.0,
                latency_us: 0.0,
                chain_latency_frames: 0.0,
                queue_frames: 0.0,
                start_frame: None,
                start_time_ns: None,
                frames_played: 0,
                clamped_samples: 0,
                drained: false,
                continuity: None,
                peak_dbfs: None,
                over_ceiling: None,
            });
            let readings = readings_capacity(
                self.req.lead_in_ms,
                self.wav.channels[0].len() as f64 / f64::from(self.wav.rate),
            );
            devices.push(
                MeasureDevice::new(dev.clone(), rate, *out_rate, routes, lead)
                    .with_readings(readings),
            );
        }
        let keepalive = self
            .req
            .keepalive_db
            .map_or(0.0, |db| 10f64.powf(db / 20.0));
        let mut job = MeasureJob::new(
            self.req.chain,
            self.req.mute_others,
            keepalive,
            lead_graph,
            plan.graph_rate,
            devices,
        );
        job.master_device = Some(plan.master);
        job.expect_main = self.expect_main.clone();
        job.expect_calibration = self.expect_calibration;
        job.output_pairs = self.output_pairs.take();
        job.cancel = Arc::clone(&self.state.stop);
        if let Some(db) = self.ceiling_dbfs {
            job = job.with_ceiling_dbfs(db);
        }
        let job = Arc::new(job);
        self.set(|s| {
            s.graph_rate_hz = plan.graph_rate;
            s.devices = timing;
            s.notes = notes;
        });
        Ok(job)
    }

    /// The main bypass is a prepared device-rate file plus bounded noise at
    /// the live digital volume. Its preflight is conservative; the final
    /// output check still governs after any change to the volume or format.
    fn check_bypass_ceiling(&self, device: &str, file_peak_dbfs: f64) -> Result<(), RunFailure> {
        let Some(ceiling_dbfs) = self.ceiling_dbfs else {
            return Ok(());
        };
        let snapshot = self.engine.snapshot();
        let (Some(volume), Some(format)) = (snapshot.volume, snapshot.format) else {
            return Ok(());
        };
        if volume.muted {
            return Ok(());
        }
        let noise = self
            .req
            .keepalive_db
            .map_or(0.0, |db| 10.0_f64.powf(db / 20.0) * 3.0_f64.sqrt());
        let peak = (10.0_f64.powf(file_peak_dbfs / 20.0) + noise)
            * 10.0_f64.powf(volume.software_db / 20.0);
        let margin = 2.0 * 2.0_f64.powi(1 - format.bits() as i32);
        let estimated_peak_dbfs = 20.0 * (peak + margin).log10();
        if estimated_peak_dbfs <= ceiling_dbfs {
            return Ok(());
        }
        let by_db = estimated_peak_dbfs - ceiling_dbfs;
        self.set(|status| {
            status.ceiling_preflight = Some(MeasureCeilingPreflight {
                device: device.into(),
                ceiling_dbfs,
                estimated_peak_dbfs,
                by_db,
                gain_db: volume.software_db,
            })
        });
        Err(RunFailure::new(
            MeasureErrorCode::OverCeiling,
            format!(
                "{device}: bypass may exceed the {ceiling_dbfs:.2} dBFS ceiling by {by_db:.2} dB"
            ),
        ))
    }
}
