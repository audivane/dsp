//! The follower's device: the PCM trait the loop drives, its ALSA
//! implementation, and the loop itself.

use super::controls::FollowerControls;
use super::host::RatioFn;
use super::rt::FollowerRt;
use audivane_dsp_core::drift::Reading;
use audivane_protocol::ipc::{DeviceCapabilities, EngineConfig};
use audivane_protocol::{ALLOWED_RATES, RateRatio, SampleFormat};
use std::sync::Arc;
use std::sync::atomic::Ordering;

// ---------------------------------------------------------------------------
// The device.

/// A device fault the follower cannot play through, as the errno the
/// device gave (carried out of the audio loop as is: nothing is formatted
/// or recovered on it, [`fault_text`] after it).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PcmFault {
    /// The device is gone (unplugged), suspended or failed: close it,
    /// reopen later.
    Lost(i32),
}

/// What a fault's errno means (off the audio path).
pub fn fault_text(errno: i32) -> String {
    match errno {
        libc::ESTRPIPE => "suspended".into(),
        e if e > 0 => std::io::Error::from_raw_os_error(e).to_string(),
        _ => "device error".into(),
    }
}

/// The follower's device, as [`run_device`] drives it.
pub trait FollowerPcm {
    /// Device frames queued ahead of the DAC, and when that was read
    /// (`CLOCK_MONOTONIC_RAW` ns, the master's readings' clock).
    fn status(&mut self) -> Result<(i64, i64), PcmFault>;
    /// Frames that can be written now.
    fn avail(&mut self) -> Result<usize, PcmFault>;
    /// Write interleaved frames (non-blocking): frames written.
    fn write(&mut self, samples: &[i32]) -> Result<usize, PcmFault>;
    /// Start playing what was written (after a prime).
    fn start(&mut self) -> Result<(), PcmFault>;
    /// Wait until a period can be written, or `timeout_ms`; false on a
    /// timeout.
    fn wait(&mut self, timeout_ms: u32) -> Result<bool, PcmFault>;
    /// An xrun was recovered: the device stopped, waiting for a prime and
    /// a start.
    fn needs_restart(&self) -> bool;
    /// Drop whatever the device still holds and make it ready for a prime
    /// (a recovery may leave it prepared with frames written after it).
    fn discard(&mut self) -> Result<(), PcmFault> {
        Ok(())
    }
    /// The run should end (a stop, or the master's rate changed).
    fn interrupted(&self) -> bool {
        false
    }
    /// A point where the overload guard runs.
    fn checkpoint(&mut self) {}
}

/// Why [`run_device`] returned.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RunExit {
    /// Asked to stop.
    Stopped,
    /// The master's graph rate changed: rebuild for it.
    Rebuild,
    /// The device faulted ([`PcmFault`]'s errno).
    Lost(i32),
}

/// Prime the device's buffer with rendered periods and start it.
pub fn prime_device<P: FollowerPcm>(pcm: &mut P, rt: &mut FollowerRt) -> Result<(), PcmFault> {
    let p = rt.params();
    let periods = (p.buffer / p.period).max(1);
    for _ in 0..periods {
        rt.fill(p.period);
        let n = pcm.write(rt.pending(p.period))?;
        rt.advance(n);
        if n < p.period {
            break;
        }
    }
    pcm.start()
}

/// One wakeup of the follower's audio loop (allocation-free): the reading,
/// then as many periods as the device takes. `Some` ends the run.
pub fn step_device<P: FollowerPcm>(
    pcm: &mut P,
    rt: &mut FollowerRt,
    stop: &FollowerControls,
) -> Option<RunExit> {
    let p = rt.params();
    let r = (|| -> Result<Option<RunExit>, PcmFault> {
        if stop.stopping() || pcm.interrupted() {
            return Ok(Some(RunExit::Stopped));
        }
        if rt.shared.graph_rate.load(Ordering::Relaxed) != p.graph_rate || stop.take_reopen() {
            return Ok(Some(RunExit::Rebuild));
        }
        let timeout = ((p.buffer as f64 / f64::from(p.device_rate) * 1e3) as u32).max(10) + 100;
        if !pcm.wait(timeout)? {
            return Ok(None);
        }
        pcm.checkpoint();
        // A recovered xrun (here, or inside the status or room query):
        // shut, the device's queue dropped, primed and started again;
        // nothing rendered before it is written after it.
        let restart = |pcm: &mut P, rt: &mut FollowerRt| -> Result<Option<RunExit>, PcmFault> {
            rt.xrun();
            pcm.discard()?;
            prime_device(pcm, rt)?;
            Ok(None)
        };
        if pcm.needs_restart() {
            return restart(pcm, rt);
        }
        let (delay, time_ns) = pcm.status()?;
        if pcm.needs_restart() {
            return restart(pcm, rt);
        }
        rt.on_reading(Reading {
            written: rt.written(),
            delay,
            time_ns,
        });
        let mut room = pcm.avail()?;
        if pcm.needs_restart() {
            return restart(pcm, rt);
        }
        while room >= p.period {
            let timing = rt.start_period_timing();
            rt.fill(p.period);
            let rendered_reduced = rt.finish_period_timing(timing);
            let n = match pcm.write(rt.pending(p.period)) {
                Ok(n) => n,
                Err(err) => {
                    rt.note_pcm_miss();
                    return Err(err);
                }
            };
            rt.advance(n);
            let full = n == p.period && !pcm.needs_restart();
            rt.note_pcm_write(rendered_reduced, full);
            if !full {
                break;
            }
            room -= n;
        }
        Ok(None)
    })();
    match r {
        Ok(x) => x,
        Err(PcmFault::Lost(e)) => Some(RunExit::Lost(e)),
    }
}

/// The follower's audio loop on `pcm`: prime, then [`step_device`] until
/// it ends.
pub fn run_device<P: FollowerPcm>(
    pcm: &mut P,
    rt: &mut FollowerRt,
    stop: &FollowerControls,
) -> RunExit {
    if let Err(PcmFault::Lost(e)) = prime_device(pcm, rt) {
        return RunExit::Lost(e);
    }
    loop {
        if let Some(x) = step_device(pcm, rt, stop) {
            return x;
        }
    }
}

/// The follower's ALSA device.
pub struct AlsaFollowerPcm {
    pub(super) out: audivane_io_alsa::AlsaOutput,
    guard: audivane_io_alsa::RunGuard,
    /// `ReserveDevice1`, so a session server lets the device go (dropped
    /// after the device).
    _reservation: Option<audivane_io_alsa::DeviceReservation>,
}

fn lost(e: audivane_io_alsa::AlsaError) -> PcmFault {
    match e {
        audivane_io_alsa::AlsaError::Alsa(a) => PcmFault::Lost(a.errno()),
        // Not reached (the per-period calls fail with ALSA errors only).
        _ => PcmFault::Lost(0),
    }
}

impl AlsaFollowerPcm {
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
    pub fn open(
        device: &str,
        graph_rate: u32,
        desired: RateRatio,
        period_graph: u32,
        buffer_periods: u32,
        output_channels: Option<audivane_protocol::ipc::OutputChannels>,
        caps: &mut Option<Arc<DeviceCapabilities>>,
    ) -> Result<FollowerPcmOpen, String> {
        let channel_map = output_channels.map(|p| p.0.to_vec()).unwrap_or_default();
        let cfg = audivane_io_alsa::AlsaConfig {
            device: device.to_string(),
            rate: graph_rate,
            channels: 2,
            channel_map: channel_map.clone(),
            period_frames: desired.scale_to_output(period_graph),
            buffer_periods: buffer_periods.max(2),
            preferred_format: None,
            strict_format: false,
            nonblock: true,
        };
        let reservation = match audivane_io_alsa::DeviceReservation::acquire_for_device(
            device,
            audivane_io_alsa::DEFAULT_RESERVE_PRIORITY,
        ) {
            Ok(r) => Some(r),
            Err(e) => {
                log::warn!("follower {device}: no reservation ({e}); opening anyway");
                None
            }
        };
        let ladder = audivane_io_alsa::ratio_ladder(desired);
        let open =
            audivane_io_alsa::OpenPcm::open(device, true).map_err(|e| format!("{device}: {e}"))?;
        // Probe the handle it is about to configure (no second open, so a
        // device it already reserved is never EBUSY): the status says which
        // engine rates it plays, which greys the master's. Two channels,
        // as the master: which of them an output pair uses is picked from
        // the probe later (`for_output`, `modes_for`).
        if caps.is_none() {
            let rates = audivane_io_pw::engine_driver::engine_probe_rates(
                crate::engine::MAX_DSP_RATIO as u32,
            );
            match open.probe(2, &rates) {
                Ok(c) => {
                    log::info!("follower {device}: supports {}", c.summary());
                    *caps = Some(Arc::new(c));
                }
                Err(e) => {
                    log::warn!("follower {device}: probing failed ({e}); rates unknown");
                }
            }
        }
        let (mut out, ratio) = open
            .configure_with_ratio_fallback(
                &cfg,
                graph_rate,
                &ladder,
                period_graph,
                &audivane_io_alsa::FORMAT_PREFERENCE,
                caps.as_deref(),
            )
            .map_err(|e| format!("{device}: {e}"))?;
        // A suspend ends the run (resumed by the reopen, off the audio
        // loop): alsa-lib's own resume waits in 1 s steps.
        out.set_suspend_recovery(false);
        let p = out.params();
        Ok(FollowerPcmOpen {
            pcm: Self {
                out,
                guard: audivane_io_alsa::RunGuard::new(audivane_io_alsa::rt::MAX_RUN_WITHOUT_SLEEP),
                _reservation: reservation,
            },
            ratio,
            format: p.format,
            period: p.period_frames,
            buffer: p.buffer_frames,
        })
    }
}

/// What one open of a follower's device took (its probe is the caller's,
/// kept in the slot it was passed).
pub struct FollowerPcmOpen {
    pub pcm: AlsaFollowerPcm,
    pub ratio: RateRatio,
    pub format: SampleFormat,
    pub period: u32,
    pub buffer: u32,
}

/// Every engine rate (`ALLOWED_RATES`) the device `caps` describes plays for
/// follower chain `cfg`: a rate whose chain ladder (`desired_ratio` at it)
/// lands on a (rate, format) the device takes on its output pair. The rates
/// the master can run while this follower follows.
pub(super) fn playable_engine_rates(
    caps: &DeviceCapabilities,
    cfg: &EngineConfig,
    desired_ratio: &RatioFn,
) -> Vec<u32> {
    let map = cfg
        .output_channels
        .map(|p| p.0.to_vec())
        .unwrap_or_default();
    let view = caps.for_output(
        audivane_io_alsa::min_device_channels(2, &map),
        &audivane_io_alsa::FORMAT_PREFERENCE,
    );
    ALLOWED_RATES
        .iter()
        .copied()
        .filter(|&rate| {
            let ladder = audivane_io_alsa::ratio_ladder(desired_ratio(cfg, rate));
            audivane_io_alsa::plan_open(&view, rate, &ladder, &audivane_io_alsa::FORMAT_PREFERENCE)
                .is_ok()
        })
        .collect()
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

    fn checkpoint(&mut self) {
        self.guard.check();
    }
}

impl Drop for AlsaFollowerPcm {
    fn drop(&mut self) {
        let _ = self.out.drop_frames();
    }
}
