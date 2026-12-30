//! The follower's ALSA device (Linux).

use super::*;
use std::sync::atomic::AtomicBool;

/// The follower's ALSA device.
pub struct AlsaFollowerPcm {
    pub(in crate::engine::follower) out: audivane_io_alsa::AlsaOutput,
    guard: audivane_io_alsa::RunGuard,
    /// `ReserveDevice1`, so a session server lets the device go (dropped
    /// after the device).
    _reservation: Option<audivane_io_alsa::DeviceReservation>,
    release_pcm: Arc<AtomicBool>,
}

fn lost(e: audivane_io_alsa::AlsaError) -> PcmFault {
    match e {
        audivane_io_alsa::AlsaError::Alsa(a) => PcmFault::Lost(a.errno()),
        // Not reached (the per-period calls fail with ALSA errors only).
        _ => PcmFault::Lost(0),
    }
}

impl AlsaFollowerPcm {
    fn probe_open(
        open: &audivane_io_alsa::OpenPcm,
    ) -> audivane_io_alsa::Result<DeviceCapabilities> {
        let rates =
            audivane_io_core::driver::engine_probe_rates(crate::engine::MAX_DSP_RATIO as u32);
        open.probe(2, &rates)
    }

    /// Refresh a closed follower's capabilities without configuring its PCM
    /// (every width from two: one probe serves any output pair).
    pub(in crate::engine::follower) fn probe(
        device: &str,
        _pair: Option<OutputChannels>,
        controls: &Arc<FollowerControls>,
    ) -> Option<Arc<DeviceCapabilities>> {
        let (_reservation, release_pcm) = Self::reserve(device, controls);
        if controls.yielded() || release_pcm.load(Ordering::Acquire) {
            return None;
        }
        let open = audivane_io_alsa::OpenPcm::open(device, true).ok()?;
        Self::probe_open(&open).ok().map(Arc::new)
    }

    fn reserve(
        device: &str,
        controls: &Arc<FollowerControls>,
    ) -> (Option<audivane_io_alsa::DeviceReservation>, Arc<AtomicBool>) {
        let controls = Arc::clone(controls);
        let release_pcm = Arc::new(AtomicBool::new(false));
        let release = Arc::clone(&release_pcm);
        let reservation = match audivane_io_alsa::DeviceReservation::acquire_for_device_with_wakeup(
            device,
            audivane_io_alsa::DEFAULT_RESERVE_PRIORITY,
            Arc::new(move || {
                if controls.request_yield() {
                    // An acquire can clear the host latch. This PCM still owes its close.
                    release.store(true, Ordering::Release);
                }
            }),
        ) {
            Ok(r) => Some(r),
            Err(e) => {
                log::warn!("follower {device}: no reservation ({e}); opening anyway");
                None
            }
        };
        (reservation, release_pcm)
    }

    /// Open `device` at `graph_rate × ratio` (the ratio's ladder from
    /// `desired`), `period_graph` graph frames per period and
    /// `buffer_periods` periods, its left and right on `output_channels`
    /// (`None`: the first two; allocates, off the audio path).
    ///
    /// `caps`: a probe from an earlier open, which then needs no probe of
    /// its own; without one it probes the device it opens (once, on the
    /// same handle) at two channels, as the master does, and keeps the
    /// probe there even when the configure below fails: the rates it plays
    /// are what greys the master's, and a rate the device cannot play is
    /// one reason the open fails.
    #[allow(clippy::too_many_arguments)]
    pub fn open(
        device: &str,
        graph_rate: u32,
        ladder_for: &dyn Fn(Option<&DeviceCapabilities>) -> Vec<RateRatio>,
        period_graph: u32,
        buffer_periods: u32,
        output_channels: Option<audivane_protocol::ipc::OutputChannels>,
        caps: &mut Option<Arc<DeviceCapabilities>>,
        controls: &Arc<FollowerControls>,
    ) -> Result<FollowerPcmOpen, String> {
        let channel_map = output_channels.map(|p| p.0.to_vec()).unwrap_or_default();
        let mut cfg = audivane_io_alsa::AlsaConfig {
            device: device.to_string(),
            rate: graph_rate,
            channels: 2,
            channel_map: channel_map.clone(),
            period_frames: period_graph,
            buffer_periods: buffer_periods.max(2),
            preferred_format: None,
            strict_format: false,
            nonblock: true,
        };
        let (reservation, release_pcm) = Self::reserve(device, controls);
        if controls.yielded() || release_pcm.load(Ordering::Acquire) {
            return Err(format!("{device}: released on request"));
        }
        let open =
            audivane_io_alsa::OpenPcm::open(device, true).map_err(|e| format!("{device}: {e}"))?;
        // Probe the handle it is about to configure (no second open, so a
        // device it already reserved is never EBUSY): the status says which
        // engine rates it plays, which greys the master's. Two channels,
        // as the master: which of them an output pair uses is picked from
        // the probe later (`for_output`, `modes_for`).
        if caps.is_none() {
            match Self::probe_open(&open) {
                Ok(c) => {
                    log::info!("follower {device}: supports {}", c.summary());
                    *caps = Some(Arc::new(c));
                }
                Err(e) => {
                    log::warn!("follower {device}: probing failed ({e}); rates unknown");
                }
            }
        }
        let view = caps
            .as_deref()
            .map(|c| crate::control::follower_chain::output_view(c, output_channels));
        let ladder = ladder_for(view.as_ref());
        if ladder.is_empty() {
            return Err(format!("{device}: no remaining playback ratio"));
        }
        if let Some(ratio) = ladder.first() {
            cfg.period_frames = ratio.scale_to_output(period_graph);
        }
        let (mut out, ratio) = open
            .configure_with_ratio_fallback(
                &cfg,
                graph_rate,
                &ladder,
                period_graph,
                &audivane_io_core::output_plan::FORMAT_PREFERENCE,
                caps.as_deref(),
            )
            .map_err(|e| format!("{device}: {e}"))?;
        // A suspend ends the run (resumed by the reopen, off the audio
        // loop): alsa-lib's own resume waits in 1 s steps.
        out.set_suspend_recovery(false);
        let p = out.params();
        let (_, output_pair) = out.output_route();
        Ok(FollowerPcmOpen {
            pcm: Self {
                out,
                guard: audivane_io_alsa::RunGuard::new(audivane_io_alsa::rt::MAX_RUN_WITHOUT_SLEEP),
                _reservation: reservation,
                release_pcm,
            },
            output_pair,
            ratio,
            format: p.format,
            period: p.period_frames,
            buffer: p.buffer_frames,
            device_channels: p.device_channels,
            device_channels_max: p.device_channels_max,
        })
    }
}

impl FollowerPcm for AlsaFollowerPcm {
    fn status(&mut self) -> Result<(i64, i64), PcmFault> {
        let (ts, delay) = self.out.status_timestamp_ns().map_err(lost)?;
        Ok((delay, ts as i64))
    }

    fn avail(&mut self) -> Result<usize, PcmFault> {
        Ok(self.out.avail().map_err(lost)? as usize)
    }

    fn write(&mut self, samples: &[i32]) -> Result<usize, PcmFault> {
        self.out.write_i32_interleaved(samples).map_err(lost)
    }

    fn start(&mut self) -> Result<(), PcmFault> {
        self.out.start().map_err(lost)
    }

    fn wait(&mut self, timeout_ms: u32) -> Result<bool, PcmFault> {
        self.out.wait_for_period(timeout_ms).map_err(lost)
    }

    fn needs_restart(&self) -> bool {
        self.out.needs_restart()
    }

    fn discard(&mut self) -> Result<(), PcmFault> {
        self.out.drop_frames().map_err(lost)?;
        self.out.prepare().map_err(lost)
    }

    fn release_requested(&self) -> bool {
        self.release_pcm.load(Ordering::Acquire)
    }

    fn checkpoint(&mut self) {
        self.guard.check();
    }
}

impl Drop for AlsaFollowerPcm {
    fn drop(&mut self) {
        let _ = self.out.drop_frames();
    }
}
