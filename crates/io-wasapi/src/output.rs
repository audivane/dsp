//! An exclusive-mode, event-driven render stream ([`WasapiOutput`]).
//!
//! # Open
//!
//! `IMMDevice::Activate(IAudioClient)`, then `Initialize` in exclusive
//! mode with `AUDCLNT_STREAMFLAGS_EVENTCALLBACK` and buffer = periodicity
//! = the configured period at the output rate, never below the device
//! minimum (`GetDevicePeriod`). A driver that wants another size answers
//! `AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED`; the open then reads the aligned
//! size, activates a fresh client and initializes again with it. Formats
//! are PCM `WAVEFORMATEXTENSIBLE` in the engine's preference order (32/32,
//! 32 with 24 valid, packed 24, 16), each followed for mono or stereo by
//! its plain `WAVEFORMATEX` form when every container bit is valid (some
//! drivers take only that); `AUDCLNT_E_UNSUPPORTED_FORMAT` is a refusal
//! (the next form or format, or the next ratio of a ladder), anything else
//! ends the attempt. A rate change is a new open: drop the stream (which
//! stops it and releases the device) and open at the new rate.
//!
//! # Render
//!
//! Per period, on the render thread (see [`crate::render`] for the loop):
//! [`WasapiOutput::wait`] on the stream event,
//! [`WasapiOutput::wakeup_reading`] for the device position, delay and QPC
//! time, then one [`WasapiOutput::write_i32`] of exactly one period
//! (exclusive event mode fills the whole buffer each time). These calls do
//! not allocate, lock or log; an error on them (the device went away)
//! builds a plain [`WasapiError::Os`].
//!
//! A device can also stop firing its event without failing a call (an
//! unplug the driver misses, the audio service going down): a wait that
//! times out checks the stream with `GetPosition`, which returns the
//! invalidation error when there is one, and after [`EVENT_DROUGHT_MS`]
//! without an event (startup included) the wait returns
//! [`WasapiError::EventDrought`]. Both are [`WasapiError::is_device_lost`]:
//! close and reopen.
//!
//! # Threads
//!
//! A stream belongs to the thread that opened it: Microsoft requires the
//! client and its services to be released on the thread that got them,
//! so [`WasapiOutput`] is not `Send`. Open, play and drop it on the
//! render thread, in the multithreaded apartment (an STA thread gets
//! [`WasapiError::NotMta`]); the stream holds its own membership and
//! leaves the apartment only after releasing every interface. A control
//! thread that drives the open (a rate change, the ratio ladder) asks the
//! render thread to open and waits for the result, as `play_wav` does.

use audivane_io_core::output_plan::{channel_map_error, min_device_channels};
use audivane_protocol::ipc::{DeviceCapabilities, OutputChannels};
use audivane_protocol::{RateRatio, SampleFormat};
use std::sync::Arc;
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_EVENT, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_EXCLUSIVE, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
    IAudioClient, IAudioClock, IAudioRenderClient, IMMDevice, WAVEFORMATEX, WAVEFORMATEXTENSIBLE,
    WAVEFORMATEXTENSIBLE_0,
};
use windows::Win32::System::Com::{CLSCTX_ALL, CoTaskMemFree};
use windows::Win32::System::Threading::{
    CreateEventW, SetEvent, WaitForMultipleObjects, WaitForSingleObject,
};
use windows::core::GUID;

use crate::com::{ComApartment, os};
use crate::endpoint;
use crate::error::{Result, WasapiError, hr};
use crate::time::qpc_now_ns;
use crate::tracker::DacTracker;
use crate::wire::{
    self, EXTENSIBLE_EXTRA_BYTES, FORMAT_PREFERENCE, RatioOpen, SUBTYPE_PCM,
    WAVE_FORMAT_EXTENSIBLE, WAVE_FORMAT_PCM, WaveFormat, bytes_per_sample, candidate_formats,
    channel_counts, channel_mask, frames_to_hns, hns_to_frames, output_map, period_hns, plan_modes,
    scaled_period, walk_ladder,
};

/// What to open.
#[derive(Clone, Debug)]
pub struct WasapiConfig {
    /// Endpoint id ([`crate::Endpoint::id`]).
    pub device: String,
    /// Output rate in Hz.
    pub rate: u32,
    /// Channels the caller writes per frame.
    pub channels: u32,
    /// The device channel each written channel plays on, 0-based (empty:
    /// the first ones). The other device channels get exact zeros.
    pub channel_map: Vec<u32>,
    /// Wanted period in output frames; the device minimum wins when
    /// larger, and the driver may align it.
    pub period_frames: u32,
    /// Format to try first; `None` tries [`FORMAT_PREFERENCE`].
    pub preferred_format: Option<SampleFormat>,
    /// Only `preferred_format`, no fallback.
    pub strict_format: bool,
}

impl Default for WasapiConfig {
    fn default() -> Self {
        Self {
            device: String::new(),
            rate: 48_000,
            channels: 2,
            channel_map: Vec::new(),
            period_frames: 480,
            preferred_format: None,
            strict_format: false,
        }
    }
}

impl WasapiConfig {
    /// The fewest device channels the open needs.
    pub fn min_device_channels(&self) -> u32 {
        min_device_channels(self.channels, &self.channel_map)
    }
}

/// What an open took.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NegotiatedParams {
    pub format: SampleFormat,
    pub rate: u32,
    /// Channels the caller writes per frame.
    pub channels: u32,
    /// Channels the stream opened at.
    pub device_channels: u32,
    /// Frames per period, which is also the buffer (exclusive event mode).
    pub period_frames: u32,
    pub buffer_frames: u32,
    /// Bits that carry signal: the dither target (24 for 32/24).
    pub valid_bits: u32,
    /// `GetStreamLatency` in frames: the driver's fixed latency.
    pub stream_latency_frames: u32,
    /// The endpoint's mute switch at open (`IAudioEndpointVolume`), a
    /// status hint only: never written.
    pub hw_muted: Option<bool>,
}

/// One reading of the DAC clock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DacReading {
    /// Frames the device has played since start, as `IAudioClock` reports
    /// them (never less than an earlier reading).
    pub position: u64,
    /// QPC time of the position, ns ([`crate::time`]).
    pub qpc_ns: u64,
    /// Frames written and not yet played at `qpc_ns`:
    /// `written + credited - position`, where `credited` covers frames the
    /// device counted while starved ([`DacTracker`]).
    pub delay_frames: i64,
}

/// Why a wait returned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wake {
    /// The stream wants the next period.
    Buffer,
    /// The other event of [`WasapiOutput::wait_with`] was signaled.
    Other,
    /// Nothing within the timeout: counted as a missed event.
    Timeout,
}

/// How long a running stream may go without its event before a wait
/// gives up on it ([`WasapiError::EventDrought`]). Well above the slowest
/// startup seen (events about 7 ms apart for the first periods) and any
/// period the engine opens.
pub const EVENT_DROUGHT_MS: u64 = 2_000;

/// An auto-reset event, closed on drop: the stream's own, and a command
/// event a render loop waits on with it ([`WasapiOutput::wait_with`]).
pub struct Event(HANDLE);

// SAFETY: a kernel event handle may be waited on and set from any thread.
unsafe impl Send for Event {}
unsafe impl Sync for Event {}

impl Event {
    /// A new auto-reset event, not signaled.
    pub fn new() -> Result<Self> {
        // SAFETY: plain call; the handle is owned by the result.
        unsafe { CreateEventW(None, false, false, None) }
            .map(Self)
            .map_err(|e| os("CreateEventW", &e))
    }

    /// Signal it (wakes one waiter).
    pub fn set(&self) {
        // SAFETY: a live event handle.
        let _ = unsafe { SetEvent(self.0) };
    }

    /// The raw handle, valid while `self` lives.
    pub fn handle(&self) -> HANDLE {
        self.0
    }
}

impl Drop for Event {
    fn drop(&mut self) {
        // SAFETY: the handle came from CreateEventW and is closed once.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// An open exclusive render stream. It lives on the thread that opened it
/// (see the module docs); dropping it stops the stream and releases the
/// device there.
pub struct WasapiOutput {
    // Fields drop in order: the services, then the client, then its event
    // handle, and the apartment last.
    render: IAudioRenderClient,
    clock: IAudioClock,
    client: IAudioClient,
    event: Event,
    /// `IAudioClock` units per second.
    clock_freq: u64,
    device: Arc<str>,
    params: NegotiatedParams,
    /// Device channel per written channel; `None` for the plain pack.
    map: Option<Vec<usize>>,
    frame_bytes: usize,
    tracker: DacTracker,
    missed_events: u64,
    running: bool,
    /// QPC ns of the last stream event (or of `Start`).
    last_event_ns: u64,
    /// The thread's MTA membership (not `Send`, so neither is the stream).
    _com: ComApartment,
}

impl WasapiOutput {
    /// Open `config.device` at `config.rate`, trying the configured
    /// formats in order.
    pub fn open(config: &WasapiConfig) -> Result<Self> {
        let formats = candidate_formats(config.preferred_format, config.strict_format);
        Self::open_with_formats(config, &formats)
    }

    /// Open trying `formats` in order: at the fewest channels first, at
    /// the device's own count only when every format was refused there.
    pub fn open_with_formats(config: &WasapiConfig, formats: &[SampleFormat]) -> Result<Self> {
        let _com = ComApartment::mta()?;
        let opener = Opener::new(config)?;
        let mut first_err = None;
        for &channels in &opener.counts {
            match opener.open(config, formats, channels) {
                Ok(out) => return Ok(out),
                Err(e) if e.is_capability() => {
                    first_err.get_or_insert(e);
                }
                Err(e) => return Err(e),
            }
        }
        Err(first_err.unwrap_or_else(|| opener.refusal(config.rate, formats)))
    }

    /// Open at `source_rate * ratio` for the first ratio of `ladder`
    /// (usually [`wire::ratio_ladder`] of the wanted ratio) the device
    /// takes, with the period scaled from the graph `quantum`. With `caps`
    /// (a [`crate::probe`] result) the ratio, format and channel count are
    /// planned from it; when the driver then refuses the plan anyway, the
    /// ladder goes on blind from the next ratio. Reports the ratio taken
    /// and the ratios refused or failed on the way ([`RatioOpen`]).
    pub fn open_with_ratio_fallback(
        config: &WasapiConfig,
        source_rate: u32,
        ladder: &[RateRatio],
        quantum: u32,
        formats: &[SampleFormat],
        caps: Option<&DeviceCapabilities>,
    ) -> Result<(Self, RatioOpen)> {
        let _com = ComApartment::mta()?;
        let formats: Vec<SampleFormat> = if formats.is_empty() {
            FORMAT_PREFERENCE.to_vec()
        } else {
            formats.to_vec()
        };
        let mut ladder: Vec<RateRatio> = if ladder.is_empty() {
            vec![RateRatio::ONE]
        } else {
            ladder.to_vec()
        };
        let cfg_for = |ratio: RateRatio| WasapiConfig {
            rate: ratio.output_rate(source_rate).unwrap_or(source_rate),
            period_frames: scaled_period(quantum, ratio, config.period_frames),
            ..config.clone()
        };
        let opener = Opener::new(config)?;
        let mut refused_by_plan = Vec::new();
        let planned = caps.and_then(|c| {
            plan_modes(
                c,
                config.min_device_channels(),
                source_rate,
                &ladder,
                &formats,
            )
        });
        if let Some(plan) = planned {
            let (view, ratio, format) = plan?;
            let cfg = cfg_for(ratio);
            let mut order = vec![format];
            order.extend(
                formats
                    .iter()
                    .copied()
                    .filter(|&f| f != format && view.supports(cfg.rate, f)),
            );
            match opener.open(&cfg, &order, view.channels) {
                Ok(out) => return Ok((out, RatioOpen::at(ratio))),
                Err(e) if e.is_capability() => {
                    log::info!(
                        "WASAPI '{}' refused {} Hz despite the probe: {e}; trying the rest of the ladder",
                        config.device,
                        cfg.rate
                    );
                    let at = ladder.iter().position(|&r| r == ratio).unwrap_or(0);
                    refused_by_plan = ladder[..=at].to_vec();
                    ladder.drain(..=at);
                }
                Err(e) => return Err(e),
            }
        }
        let (taken, refused_blind, transient) = walk_ladder(
            &opener.counts,
            &ladder,
            source_rate,
            WasapiError::is_capability,
            |channels, ratio| opener.open(&cfg_for(ratio), &formats, channels),
        );
        let mut refused = refused_by_plan;
        refused.extend(refused_blind);
        match taken {
            Ok((ratio, out)) => Ok((
                out,
                RatioOpen {
                    ratio,
                    refused,
                    transient,
                },
            )),
            Err(e) => Err(e.unwrap_or_else(|| opener.refusal(source_rate, &formats))),
        }
    }

    pub fn params(&self) -> NegotiatedParams {
        self.params
    }

    pub fn device(&self) -> &str {
        &self.device
    }

    /// The endpoint ID and physical stereo mapping of this open stream.
    pub fn output_route(&self) -> (&Arc<str>, OutputChannels) {
        let pair = match self.map.as_deref() {
            Some([left, right, ..]) => OutputChannels([*left as u32, *right as u32]),
            _ => OutputChannels::DEFAULT,
        };
        (&self.device, pair)
    }

    pub fn is_running(&self) -> bool {
        self.running
    }

    /// Underruns counted so far ([`DacTracker`]).
    pub fn underruns(&self) -> u64 {
        self.tracker.underruns()
    }

    /// Waits that timed out (all of them: a caller that waits with a
    /// long timeout during startup counts its own).
    pub fn missed_events(&self) -> u64 {
        self.missed_events
    }

    pub fn written_frames(&self) -> u64 {
        self.tracker.written()
    }

    pub fn tracker(&self) -> &DacTracker {
        &self.tracker
    }
}

impl Drop for WasapiOutput {
    fn drop(&mut self) {
        if self.running {
            // SAFETY: plain COM call on a live client, on its own thread.
            let _ = unsafe { self.client.Stop() };
        }
    }
}

impl WasapiOutput {
    /// Start playing. Writes a period of silence first when nothing was
    /// written yet (the first buffer must be filled before `Start`).
    pub fn start(&mut self) -> Result<()> {
        if self.tracker.written() == 0 {
            self.write_silence()?;
        }
        // SAFETY: plain COM call on a live, initialized client.
        unsafe { self.client.Start() }.map_err(|e| os("IAudioClient::Start", &e))?;
        self.running = true;
        self.last_event_ns = qpc_now_ns();
        Ok(())
    }

    /// Stop playing; written frames not yet played stay queued.
    pub fn stop(&mut self) -> Result<()> {
        self.running = false;
        unsafe { self.client.Stop() }.map_err(|e| os("IAudioClient::Stop", &e))
    }

    /// Stop and drop everything queued; the next [`Self::start`] begins a
    /// fresh stream (position 0).
    pub fn reset(&mut self) -> Result<()> {
        self.stop()?;
        unsafe { self.client.Reset() }.map_err(|e| os("IAudioClient::Reset", &e))?;
        self.tracker.reset();
        Ok(())
    }

    /// Wait for the stream to want the next period, at most `timeout_ms`
    /// (`INFINITE` included). A timeout counts as a missed event and checks
    /// the stream (see the module docs): an error then means close and
    /// reopen. While the stream runs, no wait outlasts the drought budget,
    /// so a dead stream ends any wait with [`WasapiError::EventDrought`].
    #[inline]
    pub fn wait(&mut self, timeout_ms: u32) -> Result<Wake> {
        let timeout_ms = self.capped(timeout_ms);
        // SAFETY: waits on a live event handle.
        let r = unsafe { WaitForSingleObject(self.event.0, timeout_ms) };
        self.wake(r)
    }

    /// [`Self::wait`] that also returns when `other` (a command event) is
    /// signaled. The stream event wins a tie.
    #[inline]
    pub fn wait_with(&mut self, other: &Event, timeout_ms: u32) -> Result<Wake> {
        let timeout_ms = self.capped(timeout_ms);
        let handles = [self.event.0, other.0];
        // SAFETY: both handles are owned by live events for the call.
        let r = unsafe { WaitForMultipleObjects(&handles, false, timeout_ms) };
        self.wake(r)
    }

    /// `timeout_ms`, at most what is left of the drought budget (plus a
    /// millisecond, so the wait that runs it out ends past it).
    #[inline]
    fn capped(&self, timeout_ms: u32) -> u32 {
        if !self.running {
            return timeout_ms;
        }
        let dry_ms = qpc_now_ns().saturating_sub(self.last_event_ns) / 1_000_000;
        let left = EVENT_DROUGHT_MS.saturating_sub(dry_ms) + 1;
        timeout_ms.min(left as u32)
    }

    #[inline]
    fn wake(&mut self, r: WAIT_EVENT) -> Result<Wake> {
        let wake = match r {
            WAIT_OBJECT_0 => {
                self.last_event_ns = qpc_now_ns();
                return Ok(Wake::Buffer);
            }
            WAIT_TIMEOUT => {
                self.missed_events += 1;
                // A lost device fails here even when its events stopped.
                self.position()?;
                Wake::Timeout
            }
            r if r.0 == WAIT_OBJECT_0.0 + 1 => Wake::Other,
            _ => return Err(WasapiError::WaitFailed),
        };
        if self.running {
            let dry_ms = qpc_now_ns().saturating_sub(self.last_event_ns) / 1_000_000;
            if dry_ms >= EVENT_DROUGHT_MS {
                return Err(WasapiError::EventDrought { ms: dry_ms });
            }
        }
        Ok(wake)
    }

    /// The DAC reading at a wakeup, before this wakeup's write: position,
    /// its QPC time and the delay. Call exactly once per [`Wake::Buffer`]:
    /// it sets the deadline the next write is checked against.
    #[inline]
    pub fn wakeup_reading(&mut self) -> Result<DacReading> {
        let (position, qpc_ns) = self.position()?;
        // The event grid runs on the wakeup times (when the wait returned).
        let lead = self.tracker.at_wakeup(position, self.last_event_ns);
        Ok(DacReading {
            position: lead.position,
            qpc_ns,
            delay_frames: lead.delay,
        })
    }

    /// A DAC reading at any time, counting nothing.
    #[inline]
    pub fn reading(&self) -> Result<DacReading> {
        let (position, qpc_ns) = self.position()?;
        let lead = self.tracker.reading_at(position);
        Ok(DacReading {
            position: lead.position,
            qpc_ns,
            delay_frames: lead.delay,
        })
    }

    /// Device position in frames and its QPC time in ns. Until the device
    /// reports its first position (the first periods after `Start`) its
    /// QPC time is 0; the time of the call stands in for it.
    #[inline]
    fn position(&self) -> Result<(u64, u64)> {
        let (mut pos, mut qpc) = (0u64, 0u64);
        // SAFETY: writes two u64s.
        unsafe { self.clock.GetPosition(&mut pos, Some(&mut qpc)) }
            .map_err(|e| os("IAudioClock::GetPosition", &e))?;
        let frames =
            (u128::from(pos) * u128::from(self.params.rate) / u128::from(self.clock_freq)) as u64;
        // GetPosition's QPC value is in 100 ns units.
        let qpc_ns = match qpc {
            0 => qpc_now_ns(),
            t => t.saturating_mul(100),
        };
        Ok((frames, qpc_ns))
    }

    /// Write one period of interleaved left-justified samples
    /// (`period_frames * channels`). Allocation-free.
    #[inline]
    pub fn write_i32(&mut self, samples: &[i32]) -> Result<()> {
        self.write_i32_inspect(samples, |_| {})
    }

    /// [`Self::write_i32`], showing `inspect` the exact bytes in the
    /// device buffer before they are released to it.
    #[inline]
    pub fn write_i32_inspect(
        &mut self,
        samples: &[i32],
        inspect: impl FnOnce(&[u8]),
    ) -> Result<()> {
        let frames = self.params.buffer_frames;
        let expected = frames as usize * self.params.channels as usize;
        if samples.len() != expected {
            return Err(WasapiError::InvalidSampleLength {
                len: samples.len(),
                expected,
            });
        }
        // SAFETY: GetBuffer returns `len` writable bytes, valid until
        // ReleaseBuffer. They may be uninitialized, so they are zeroed
        // through the raw pointer before a slice is formed over them.
        let ptr = unsafe { self.render.GetBuffer(frames) }
            .map_err(|e| os("IAudioRenderClient::GetBuffer", &e))?;
        let len = frames as usize * self.frame_bytes;
        let dst = unsafe {
            std::ptr::write_bytes(ptr, 0, len);
            std::slice::from_raw_parts_mut(ptr, len)
        };
        let n = wire::pack(
            self.params.format,
            samples,
            self.map.as_deref(),
            self.params.device_channels as usize,
            dst,
        );
        inspect(&dst[..n]);
        unsafe { self.render.ReleaseBuffer(frames, 0) }
            .map_err(|e| os("IAudioRenderClient::ReleaseBuffer", &e))?;
        self.tracker.wrote(frames, qpc_now_ns());
        Ok(())
    }

    /// Write one period of silence.
    #[inline]
    pub fn write_silence(&mut self) -> Result<()> {
        let frames = self.params.buffer_frames;
        // SAFETY: the buffer is never read or formed into a slice; the
        // SILENT flag makes the driver ignore its contents.
        unsafe { self.render.GetBuffer(frames) }
            .map_err(|e| os("IAudioRenderClient::GetBuffer", &e))?;
        unsafe {
            self.render
                .ReleaseBuffer(frames, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)
        }
        .map_err(|e| os("IAudioRenderClient::ReleaseBuffer", &e))?;
        self.tracker.wrote(frames, qpc_now_ns());
        Ok(())
    }
}

/// The device side of an open, shared by its attempts.
struct Opener {
    dev: IMMDevice,
    device: String,
    /// The device's own channel count and speaker mask.
    layout: Option<(u32, u32)>,
    counts: Vec<u32>,
}

impl Opener {
    fn new(config: &WasapiConfig) -> Result<Self> {
        if let Some(why) = channel_map_error(config.channels, &config.channel_map) {
            return Err(WasapiError::Unsupported {
                device: config.device.clone(),
                rejected: why,
                supported: "a map naming each written channel once".into(),
            });
        }
        let dev = endpoint::device(&config.device)?;
        let layout = device_layout(&activate_client(&dev)?);
        let counts = channel_counts(config.min_device_channels(), layout.map(|(c, _)| c));
        Ok(Self {
            dev,
            device: config.device.clone(),
            layout,
            counts,
        })
    }

    fn refusal(&self, rate: u32, formats: &[SampleFormat]) -> WasapiError {
        let names: Vec<&str> = formats.iter().map(|f| f.name()).collect();
        WasapiError::Unsupported {
            device: self.device.clone(),
            rejected: format!("{rate} Hz in {}", names.join("/")),
            supported: "see the device probe".into(),
        }
    }

    /// One attempt: `config.rate` at `channels`, formats in order.
    fn open(
        &self,
        config: &WasapiConfig,
        formats: &[SampleFormat],
        channels: u32,
    ) -> Result<WasapiOutput> {
        let mask = channel_mask(channels, self.layout);
        for &fmt in formats {
            let wf = WaveFormat::new(fmt, config.rate, channels, mask);
            match self.initialize(&wf, config.period_frames) {
                Ok((client, form)) => return self.finish(client, config, &wf, fmt, form),
                Err(e) if e.is_capability() => continue,
                Err(e) => return Err(e),
            }
        }
        let names: Vec<&str> = formats.iter().map(|f| f.name()).collect();
        Err(WasapiError::Unsupported {
            device: self.device.clone(),
            rejected: format!(
                "{} Hz at {channels} channels in {}",
                config.rate,
                names.join("/")
            ),
            supported: "see the device probe".into(),
        })
    }

    /// Activate and initialize a client for `wf`: in the extensible form,
    /// then (when refused and the format has one) the plain form. Returns
    /// the client and the form's name.
    fn initialize(
        &self,
        wf: &WaveFormat,
        period_frames: u32,
    ) -> Result<(IAudioClient, &'static str)> {
        let mut refused = None;
        for form in wfx_forms(wf) {
            match self.initialize_form(wf, &form, period_frames) {
                Ok(client) => return Ok((client, form.name())),
                Err(e) if e.is_capability() => {
                    refused.get_or_insert(e);
                }
                Err(e) => return Err(e),
            }
        }
        Err(refused.unwrap_or_else(|| self.refused(wf)))
    }

    fn refused(&self, wf: &WaveFormat) -> WasapiError {
        WasapiError::Unsupported {
            device: self.device.clone(),
            rejected: format!(
                "{} Hz, {}-bit in {} at {} channels",
                wf.rate, wf.valid_bits, wf.container_bits, wf.channels
            ),
            supported: "see the device probe".into(),
        }
    }

    /// One form of `wf`, with the alignment retry, and one retry at the
    /// device's default period when the driver refuses the period itself.
    fn initialize_form(
        &self,
        wf: &WaveFormat,
        wfx: &Wfx,
        period_frames: u32,
    ) -> Result<IAudioClient> {
        let client = activate_client(&self.dev)?;
        let (mut default_hns, mut min_hns) = (0i64, 0i64);
        unsafe { client.GetDevicePeriod(Some(&mut default_hns), Some(&mut min_hns)) }
            .map_err(|e| os("IAudioClient::GetDevicePeriod", &e))?;
        let hns = period_hns(period_frames, wf.rate, min_hns);
        let refused_or = |code: i32, op: &'static str| {
            if code == hr::AUDCLNT_E_UNSUPPORTED_FORMAT {
                self.refused(wf)
            } else {
                WasapiError::os(op, code)
            }
        };
        match init(&client, hns, wfx) {
            Ok(()) => Ok(client),
            Err(code) if code == hr::AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED => {
                // The size the driver can do, in frames, then a fresh
                // client (a failed Initialize leaves this one unusable).
                let frames = unsafe { client.GetBufferSize() }
                    .map_err(|e| os("IAudioClient::GetBufferSize", &e))?;
                drop(client);
                let client = activate_client(&self.dev)?;
                init(&client, frames_to_hns(frames, wf.rate), wfx)
                    .map_err(|c| refused_or(c, "IAudioClient::Initialize (aligned)"))?;
                Ok(client)
            }
            Err(code)
                if (code == hr::AUDCLNT_E_INVALID_DEVICE_PERIOD
                    || code == hr::AUDCLNT_E_BUFFER_SIZE_ERROR)
                    && hns != default_hns =>
            {
                drop(client);
                let client = activate_client(&self.dev)?;
                init(&client, default_hns, wfx)
                    .map_err(|c| refused_or(c, "IAudioClient::Initialize (default period)"))?;
                Ok(client)
            }
            Err(code) => Err(refused_or(code, "IAudioClient::Initialize")),
        }
    }

    /// Wire an initialized client into a stream.
    fn finish(
        &self,
        client: IAudioClient,
        config: &WasapiConfig,
        wf: &WaveFormat,
        fmt: SampleFormat,
        form: &str,
    ) -> Result<WasapiOutput> {
        // The stream's own membership, held until its interfaces are
        // released (the caller's open holds one already: this one nests).
        let com = ComApartment::mta()?;
        // SAFETY: plain COM calls on live objects, on this thread; the
        // event outlives the client and the services go before it (field
        // order in WasapiOutput).
        let event = Event::new()?;
        unsafe { client.SetEventHandle(event.0) }
            .map_err(|e| os("IAudioClient::SetEventHandle", &e))?;
        let buffer_frames =
            unsafe { client.GetBufferSize() }.map_err(|e| os("IAudioClient::GetBufferSize", &e))?;
        let render: IAudioRenderClient = unsafe { client.GetService() }
            .map_err(|e| os("IAudioClient::GetService(IAudioRenderClient)", &e))?;
        let clock: IAudioClock = unsafe { client.GetService() }
            .map_err(|e| os("IAudioClient::GetService(IAudioClock)", &e))?;
        let clock_freq = unsafe { clock.GetFrequency() }
            .map_err(|e| os("IAudioClock::GetFrequency", &e))?
            .max(1);
        let latency_hns = unsafe { client.GetStreamLatency() }.unwrap_or(0);
        let hw_muted = unsafe { self.dev.Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None) }
            .ok()
            .and_then(|v| unsafe { v.GetMute() }.ok())
            .map(|b| b.as_bool());
        let device_channels = u32::from(wf.channels);
        let params = NegotiatedParams {
            format: fmt,
            rate: wf.rate,
            channels: config.channels,
            device_channels,
            period_frames: buffer_frames,
            buffer_frames,
            valid_bits: u32::from(wf.valid_bits),
            stream_latency_frames: hns_to_frames(latency_hns, wf.rate),
            hw_muted,
        };
        let map = output_map(config.channels, device_channels, &config.channel_map);
        log::info!(
            "Opened WASAPI exclusive '{}' format={:?} ({}/{}, {form}) rate={} ch={}{} period={} latency={}{}",
            self.device,
            fmt,
            wf.valid_bits,
            wf.container_bits,
            wf.rate,
            config.channels,
            match &map {
                Some(m) => format!(" (device {device_channels}, on {m:?})"),
                None => String::new(),
            },
            buffer_frames,
            params.stream_latency_frames,
            if hw_muted == Some(true) {
                " (endpoint muted)"
            } else {
                ""
            },
        );
        Ok(WasapiOutput {
            render,
            clock,
            client,
            event,
            clock_freq,
            device: Arc::from(self.device.as_str()),
            params,
            map,
            frame_bytes: device_channels as usize * bytes_per_sample(fmt),
            tracker: DacTracker::new(buffer_frames, wf.rate, params.stream_latency_frames),
            missed_events: 0,
            running: false,
            last_event_ns: 0,
            _com: com,
        })
    }
}

fn init(client: &IAudioClient, hns: i64, wfx: &Wfx) -> std::result::Result<(), i32> {
    // SAFETY: `wfx` lives across the call; exclusive mode takes buffer =
    // periodicity.
    unsafe {
        client.Initialize(
            AUDCLNT_SHAREMODE_EXCLUSIVE,
            AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
            hns,
            hns,
            wfx.as_ptr(),
            None,
        )
    }
    .map_err(|e| e.code().0)
}

pub(crate) fn activate_client(dev: &IMMDevice) -> Result<IAudioClient> {
    // SAFETY: plain COM call on a live device.
    unsafe { dev.Activate::<IAudioClient>(CLSCTX_ALL, None) }
        .map_err(|e| os("IMMDevice::Activate(IAudioClient)", &e))
}

/// The device's own channel count and speaker mask, from its mix format.
pub(crate) fn device_layout(client: &IAudioClient) -> Option<(u32, u32)> {
    // SAFETY: GetMixFormat returns a CoTaskMemAlloc'd format we read and
    // free; the extensible fields are read only when the tag says so.
    unsafe {
        let p = client.GetMixFormat().ok()?;
        if p.is_null() {
            return None;
        }
        let f = p.read_unaligned();
        let mask = if f.wFormatTag == WAVE_FORMAT_EXTENSIBLE && f.cbSize >= EXTENSIBLE_EXTRA_BYTES {
            p.cast::<WAVEFORMATEXTENSIBLE>()
                .read_unaligned()
                .dwChannelMask
        } else {
            0
        };
        CoTaskMemFree(Some(p as *const _));
        Some((u32::from(f.nChannels), mask))
    }
}

/// A [`WaveFormat`] in one of the forms a driver may take it.
pub(crate) enum Wfx {
    Extensible(WAVEFORMATEXTENSIBLE),
    /// `WAVE_FORMAT_PCM`, for [`WaveFormat::has_plain_form`] formats.
    Plain(WAVEFORMATEX),
}

impl Wfx {
    /// The pointer `Initialize` and `IsFormatSupported` take, valid while
    /// `self` lives.
    pub(crate) fn as_ptr(&self) -> *const WAVEFORMATEX {
        match self {
            Self::Extensible(w) => (&raw const *w).cast(),
            Self::Plain(w) => &raw const *w,
        }
    }

    pub(crate) fn name(&self) -> &'static str {
        match self {
            Self::Extensible(_) => "extensible",
            Self::Plain(_) => "plain",
        }
    }
}

/// The forms to try for `wf`, in order: extensible, then plain when the
/// format has a plain form.
pub(crate) fn wfx_forms(wf: &WaveFormat) -> impl Iterator<Item = Wfx> {
    let plain = wf.has_plain_form().then(|| {
        Wfx::Plain(WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_PCM,
            nChannels: wf.channels,
            nSamplesPerSec: wf.rate,
            nAvgBytesPerSec: wf.avg_bytes_per_sec(),
            nBlockAlign: wf.block_align(),
            wBitsPerSample: wf.container_bits,
            cbSize: 0,
        })
    });
    std::iter::once(Wfx::Extensible(to_wfx(wf))).chain(plain)
}

/// The extensible Windows struct for a [`WaveFormat`].
fn to_wfx(wf: &WaveFormat) -> WAVEFORMATEXTENSIBLE {
    WAVEFORMATEXTENSIBLE {
        Format: WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_EXTENSIBLE,
            nChannels: wf.channels,
            nSamplesPerSec: wf.rate,
            nAvgBytesPerSec: wf.avg_bytes_per_sec(),
            nBlockAlign: wf.block_align(),
            wBitsPerSample: wf.container_bits,
            cbSize: EXTENSIBLE_EXTRA_BYTES,
        },
        Samples: WAVEFORMATEXTENSIBLE_0 {
            wValidBitsPerSample: wf.valid_bits,
        },
        dwChannelMask: wf.channel_mask,
        SubFormat: GUID::from_u128(SUBTYPE_PCM),
    }
}
