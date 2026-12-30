//! The follower's WASAPI exclusive device (Windows).
//!
//! The same exclusive event-driven stream the master plays through
//! (`audivane_io_wasapi::WasapiOutput`), driven by the follower loop
//! ([`run_device`]):
//!
//! - **Identity.** The device is an exact render endpoint ID, checked again
//!   at every probe and open ([`audivane_io_wasapi::physical_output`]): no
//!   friendly-name fallback, never an input or an Audivane endpoint. The
//!   open reports the endpoint pair it actually plays on.
//! - **Probe.** Taken before the open, never while this follower holds the
//!   device (exclusive mode answers "in use" then), at the output pair's
//!   width and the device's own layout
//!   ([`crate::control::follower_chain::probe_width`]). A probe that met a
//!   busy device or read nothing is not kept: the rates stay unknown and
//!   the last good probe stands while it still describes the pair. One
//!   taken for another pair's width is dropped
//!   ([`crate::control::follower_chain::probe_fits`]): its wider mode
//!   would refuse rates the pair's own width plays.
//! - **Periods.** Exclusive event mode has one buffer of one period: the
//!   prime fills it before `Start`, then each stream event takes one clock
//!   reading and one full period. [`FollowerPcm::avail`] is that period
//!   after an event and nothing otherwise; [`FollowerPcm::status`] is the
//!   whole delay ahead of the DAC (the driver's own latency included), in
//!   QPC ns like the master's readings.
//! - **Clock.** The DAC tracker ([`audivane_io_wasapi::DacTracker`]) holds
//!   its readings back from the loop while the position settles after a
//!   start or an underrun. An underrun after the loop has been steered is
//!   a discontinuity: the next event runs the loop's xrun path (shut,
//!   placed again from fresh readings) without resetting the stream, whose
//!   queue cannot be dropped in exclusive mode. A resync of the tracker's
//!   lead is the queue's depth moving, not the position: no gap.
//! - **Sync time.** A USB driver's reading times scatter about its clock
//!   by up to about a packet ([`audivane_io_wasapi::clock_fit`]), on this
//!   side of the link as on the master's. The loop takes each reading at
//!   its time on a coherent fit of this device's clock
//!   ([`audivane_io_wasapi::ClockFit`], [`FollowerPcm::sync_time_ns`]);
//!   measurements keep the raw QPC time. The fit starts again while the
//!   position settles (a start, an underrun), and no reading steers the
//!   loop until it is ready, or while one is off it. A step the fit finds
//!   itself (readings off the line in a row) is a discontinuity like an
//!   underrun: once the loop has been steered, the xrun path places the
//!   follower again from the new line, never slewing across it.
//! - **Faults.** A lost device, a stream the driver tore down and an event
//!   drought end the run as [`PcmFault::Lost`] with the HRESULT (or a code
//!   of this module), formatted off the audio path by [`fault_text`].
//!   Another application holding the device fails the open as busy
//!   ([`OpenError::busy`]), retried with a growing pause.
//!
//! The stream lives on the follower thread, which opens, plays and drops
//! it in its own COM apartment; the per-period calls neither allocate nor
//! lock.

use super::*;
use audivane_io_wasapi::{
    ClockFit, EVENT_DROUGHT_MS, FORMAT_PREFERENCE, Wake, WasapiConfig, WasapiError, WasapiOutput,
};

/// [`PcmFault::Lost`] codes of this module (an HRESULT otherwise; these
/// are no HRESULT a device call returns).
const NO_EVENTS: i32 = -1;
const WAIT_FAILED: i32 = -2;
const BAD_WRITE: i32 = -3;
const UNKNOWN: i32 = -4;

/// A device call's error as a fault (allocation-free: on the audio path).
#[inline]
fn fault(e: &WasapiError) -> PcmFault {
    PcmFault::Lost(match e {
        WasapiError::Os { hr, .. } => *hr,
        WasapiError::EventDrought { .. } => NO_EVENTS,
        WasapiError::WaitFailed => WAIT_FAILED,
        WasapiError::InvalidSampleLength { .. } => BAD_WRITE,
        _ => UNKNOWN,
    })
}

/// What a fault of this device means (off the audio path); `None` for a
/// code that is not one of its own or an HRESULT.
pub(super) fn fault_text(code: i32) -> Option<String> {
    use audivane_io_wasapi::error::{hr, hr_text};
    Some(match code {
        NO_EVENTS => {
            format!("the device stopped asking for audio ({EVENT_DROUGHT_MS} ms without an event)")
        }
        WAIT_FAILED => "waiting for the device failed".into(),
        BAD_WRITE => "a write of the wrong size".into(),
        UNKNOWN => "device error".into(),
        hr::AUDCLNT_E_DEVICE_INVALIDATED => "removed or reconfigured".into(),
        hr::AUDCLNT_E_RESOURCES_INVALIDATED => "its stream was torn down by Windows".into(),
        hr::AUDCLNT_E_SERVICE_NOT_RUNNING => "the Windows audio service stopped".into(),
        hr::E_NOTFOUND => "not found".into(),
        c if c < 0 => format!("device error {}", hr_text(c)),
        _ => return None,
    })
}

/// The follower's WASAPI exclusive stream.
pub struct WasapiFollowerPcm {
    out: WasapiOutput,
    /// Frames of one period, and samples of one (interleaved).
    period: usize,
    samples: usize,
    /// Frames the device takes now: one period after its event, and before
    /// `Start` (the prime); nothing once written.
    room: usize,
    /// The reading taken at the last event (delay, raw QPC ns).
    reading: (i64, i64),
    /// The coherent fit of this device's clock, and the last reading's
    /// time on it (`None`: the reading must not steer the loop).
    fit: ClockFit,
    sync_ns: Option<i64>,
    /// A discontinuity since the loop was last steered: run the xrun path.
    restart: bool,
    /// A reading steered the loop since the open or the last restart.
    fed: bool,
    /// The tracker's underrun count already acted on.
    underruns: u64,
}

impl WasapiFollowerPcm {
    /// The engine rates a probe asks for, as the master's.
    fn probe_rates() -> Vec<u32> {
        audivane_io_core::driver::engine_probe_rates(crate::engine::MAX_DSP_RATIO as u32)
    }

    /// Probe exact endpoint `device` (not held by this follower) for output
    /// `pair`: its width and the device's layout. `None` for a busy device
    /// or one that answered nothing: a cached probe for the pair stays.
    fn probe_endpoint(
        device: &str,
        name: &str,
        pair: Option<OutputChannels>,
    ) -> Option<Arc<DeviceCapabilities>> {
        let width = crate::control::follower_chain::probe_width(pair);
        match audivane_io_wasapi::probe_free(device, width, &Self::probe_rates()) {
            Ok(c) if c.rate_max == 0 => {
                log::warn!("follower {name}: the probe found no format; rates unknown");
                None
            }
            Ok(c) => {
                log::info!("follower {name}: supports {}", c.summary());
                Some(Arc::new(c))
            }
            Err(e) if e.is_in_use() => {
                log::info!("follower {name}: in use by another application; probe kept");
                None
            }
            Err(e) => {
                log::warn!("follower {name}: probing failed ({e}); rates unknown");
                None
            }
        }
    }

    /// Refresh a closed follower's capabilities for output `pair` without
    /// opening a stream.
    pub(in crate::engine::follower) fn probe(
        device: &str,
        pair: Option<OutputChannels>,
        controls: &Arc<FollowerControls>,
    ) -> Option<Arc<DeviceCapabilities>> {
        if controls.yielded() {
            return None;
        }
        match audivane_io_wasapi::physical_output(device) {
            Ok(endpoint) => Self::probe_endpoint(&endpoint.id, &endpoint.name, pair),
            Err(e) => {
                log::info!("follower {device}: not probed ({e})");
                None
            }
        }
    }

    /// Open exact endpoint `device` at `graph_rate × ratio` (the ratio's
    /// ladder from `ladder_for`), about `period_graph` graph frames per
    /// period (the device minimum and alignment win), its left and right on
    /// `output_channels` (`None`: the first two). Off the audio path, on the
    /// follower thread, which then plays and drops the stream.
    ///
    /// `caps`: the cached probe; without one, or with one taken for another
    /// pair's width, it probes first (the device is not held yet), and a
    /// failed probe leaves none rather than the stale one, whose wider mode
    /// would refuse a ratio the pair plays before trying it.
    /// `buffer_periods` does not apply: exclusive event mode has one buffer
    /// of one period.
    #[allow(clippy::too_many_arguments)]
    pub fn open(
        device: &str,
        graph_rate: u32,
        ladder_for: &dyn Fn(Option<&DeviceCapabilities>) -> Vec<RateRatio>,
        period_graph: u32,
        _buffer_periods: u32,
        output_channels: Option<OutputChannels>,
        caps: &mut Option<Arc<DeviceCapabilities>>,
        controls: &Arc<FollowerControls>,
    ) -> Result<FollowerPcmOpen, OpenError> {
        if controls.yielded() {
            return Err(format!("{device}: released on request").into());
        }
        let endpoint = audivane_io_wasapi::physical_output(device)
            .map_err(|e| open_error(device, device, e))?;
        let name = endpoint.name.as_str();
        if caps
            .as_deref()
            .is_none_or(|c| !crate::control::follower_chain::probe_fits(c, output_channels))
        {
            *caps = Self::probe_endpoint(&endpoint.id, name, output_channels);
        }
        let view = caps
            .as_deref()
            .map(|c| crate::control::follower_chain::output_view(c, output_channels));
        let ladder = ladder_for(view.as_ref());
        let Some(first) = ladder.first() else {
            return Err(
                format!("{name} cannot play {graph_rate} Hz with its current settings").into(),
            );
        };
        let cfg = WasapiConfig {
            device: endpoint.id.clone(),
            rate: graph_rate,
            channels: 2,
            channel_map: output_channels.map(|p| p.0.to_vec()).unwrap_or_default(),
            period_frames: first.scale_to_output(period_graph),
            preferred_format: None,
            strict_format: false,
        };
        let (out, opened) = WasapiOutput::open_with_ratio_fallback(
            &cfg,
            graph_rate,
            &ladder,
            period_graph,
            &FORMAT_PREFERENCE,
            caps.as_deref(),
        )
        .map_err(|e| open_error(device, name, e))?;
        if !opened.refused.is_empty() {
            log::info!(
                "follower {name}: refused {} ratio(s) before {}",
                opened.refused.len(),
                opened.ratio
            );
        }
        let p = out.params();
        // The endpoint is the exact ID checked above; the pair is where the
        // open mapped left and right on it.
        let (_, output_pair) = out.output_route();
        // The format carries the bits the device takes, the chain's dither
        // and level target (32 with 24 valid opens as S24).
        log::info!(
            "follower {name}: {} Hz {} period {} (latency {}), on {:?}",
            p.rate,
            p.format.name(),
            p.period_frames,
            p.stream_latency_frames,
            output_pair.0
        );
        if p.hw_muted == Some(true) {
            log::warn!("follower {name}: the endpoint is muted in Windows");
        }
        let period = p.period_frames as usize;
        let samples = period * p.channels as usize;
        let underruns = out.tracker().underruns();
        Ok(FollowerPcmOpen {
            pcm: Self {
                out,
                period,
                samples,
                room: period,
                reading: (0, 0),
                fit: ClockFit::new(p.rate),
                sync_ns: None,
                restart: false,
                fed: false,
                underruns,
            },
            output_pair,
            ratio: opened.ratio,
            format: p.format,
            period: p.period_frames,
            buffer: p.buffer_frames,
            device_channels: p.device_channels,
            device_channels_max: p
                .device_channels
                .max(caps.as_deref().map_or(0, |c| c.channels_max)),
        })
    }
}

/// An open's error, off the audio path: busy (another application holds
/// the device, or exclusive use is off for it) or another failure.
fn open_error(device: &str, name: &str, e: WasapiError) -> OpenError {
    if e.is_in_use() {
        return OpenError {
            text: format!("{name}: in use by another application (exclusive); retrying"),
            busy: true,
        };
    }
    if e.is_exclusive_disallowed() {
        return OpenError {
            text: format!(
                "{name}: exclusive control is off for this output in the Windows sound settings"
            ),
            busy: true,
        };
    }
    if e.is_device_lost() {
        return format!("{device}: waiting for the device ({e})").into();
    }
    format!("{name}: {e}").into()
}

impl FollowerPcm for WasapiFollowerPcm {
    #[inline]
    fn status(&mut self) -> Result<(i64, i64), PcmFault> {
        Ok(self.reading)
    }

    #[inline]
    fn reading_usable(&mut self) -> bool {
        self.out.tracker().position_stable()
    }

    #[inline]
    fn sync_time_ns(&mut self, _time_ns: i64) -> Option<i64> {
        // (Only a reading on a ready fit steers the loop.)
        self.fed |= self.sync_ns.is_some();
        self.sync_ns
    }

    #[inline]
    fn avail(&mut self) -> Result<usize, PcmFault> {
        Ok(self.room)
    }

    #[inline]
    fn write(&mut self, samples: &[i32]) -> Result<usize, PcmFault> {
        // Exclusive event mode takes whole buffers only.
        if self.room < self.period || samples.len() < self.samples {
            return Ok(0);
        }
        self.out
            .write_i32(&samples[..self.samples])
            .map_err(|e| fault(&e))?;
        self.room = 0;
        let underruns = self.out.underruns();
        if underruns != self.underruns {
            // The device ran dry before this period: what follows plays
            // that much later (and its clock may count the gap or not).
            self.underruns = underruns;
            self.fit.reset();
            self.restart |= self.fed;
        }
        Ok(self.period)
    }

    fn start(&mut self) -> Result<(), PcmFault> {
        // A restart primes the running stream's next buffer: it goes on.
        if !self.out.is_running() {
            self.out.start().map_err(|e| fault(&e))?;
        }
        Ok(())
    }

    #[inline]
    fn wait(&mut self, timeout_ms: u32) -> Result<bool, PcmFault> {
        match self.out.wait(timeout_ms).map_err(|e| fault(&e))? {
            Wake::Buffer => {}
            Wake::Timeout | Wake::Other => return Ok(false),
        }
        // Exactly one reading per event, before its write (the tracker
        // judges the write against it), also when the loop restarts on it.
        let r = self.out.wakeup_reading().map_err(|e| fault(&e))?;
        self.reading = (r.delay_frames, r.qpc_ns as i64);
        self.room = self.period;
        // A position still settling: the line starts again. A resync of
        // the tracker's lead (the queue's depth) leaves it.
        let settled = self.out.tracker().position_stable();
        self.sync_ns = self
            .fit
            .sync_time(settled, r.position, r.qpc_ns)
            .map(|ns| ns as i64);
        // A fit that is not ready after the loop was steered on it started
        // again: a gap of the tracker's (above, or an underrun at the last
        // write) or a step it found itself. Place the follower again.
        self.restart |= self.fed && !self.fit.ready();
        Ok(true)
    }

    #[inline]
    fn needs_restart(&self) -> bool {
        self.restart
    }

    /// Nothing queued can be dropped from a running exclusive stream; the
    /// loop shuts and places the follower again from the next settled
    /// reading.
    fn discard(&mut self) -> Result<(), PcmFault> {
        self.restart = false;
        self.fed = false;
        Ok(())
    }
}
