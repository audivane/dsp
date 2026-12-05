//! The job: wait for the engine and the followers, then build each device's
//! buffer.

use super::{Run, STOPPED};
use crate::engine::measure::{MeasureDevice, MeasureJob};
use audivane_protocol::ipc::{MeasureChain, MeasureDeviceTiming};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::super::limits::{
    MAX_SAMPLES, max_peak_dbfs, peak_dbfs, projected_samples, readings_capacity,
};
use super::super::ready::{ReadyGate, readiness};

impl Run {
    /// Wait for the engine and the followers, then build the job.
    pub(super) fn prepare(&self) -> Result<Arc<MeasureJob>, String> {
        let mut gate = ReadyGate::new(Instant::now());
        let plan = loop {
            if self.stopped() {
                return Err(STOPPED.into());
            }
            let snap = self.engine.snapshot();
            let outputs = self.engine.outputs().unwrap_or_default();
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
            ));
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
            let mut routes = Vec::new();
            for &(channel, src) in chans {
                let x = &self.wav.channels[src];
                let samples = if resampled {
                    audivane_dsp_core::resample::resample_offline(x, self.wav.rate, rate)
                } else {
                    x.clone()
                };
                let p = peak_dbfs(&samples);
                if p > limit {
                    return Err(format!(
                        "after resampling to {rate} Hz the file peaks at {p:.2} dBFS on {name} channel {channel}, above {limit} dBFS"
                    ));
                }
                total += samples.len();
                if total > MAX_SAMPLES {
                    return Err(format!(
                        "the file is too long for {rate} Hz (more than {} M samples for every device together)",
                        MAX_SAMPLES >> 20
                    ));
                }
                routes.push((channel, samples));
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
        let job = Arc::new(job);
        self.set(|s| {
            s.graph_rate_hz = plan.graph_rate;
            s.devices = timing;
            s.notes = notes;
        });
        Ok(job)
    }
}
