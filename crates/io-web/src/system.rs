//! `WebSystem` and `WebDac`: the browser's [`DacSystem`] and [`Dac`] over an
//! AudioWorklet ring in shared wasm memory.
//!
//! The audio thread is the producer: it writes one period per `write()`,
//! parks in `wait()` on the ring state word until `fill <= lead - period` or
//! the command event, and reads the DAC position from the worklet's played
//! counter. The worklet is the consumer (see `ring.rs` and `worklet.js`).

use crate::host;
use crate::lead;
use crate::ring::{Ring, WaitOutcome};
use audivane_dsp_core::output::bypass::i32_to_f32;
use audivane_io_core::output_plan::RatioOpen;
use audivane_io_win::soft::{SoftCore, SoftEndpoints};
use audivane_io_win::system::{
    CmdEvent, Dac, DacError, DacParams, DacSystem, OpenRequest, Reading, Wake,
};
use audivane_protocol::ipc::{
    DeviceCapabilities, FormatCapability, OutputChannels, RateCapability,
};
use audivane_protocol::{RateRatio, SampleFormat};
use std::sync::Arc;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// What went wrong opening or using the browser output.
#[derive(Debug, Clone)]
pub struct WebError {
    message: String,
    transient: bool,
}

impl WebError {
    fn refused(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            transient: false,
        }
    }

    fn transient(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            transient: true,
        }
    }

    fn timeout() -> Self {
        Self::transient("browser audio open timed out")
    }
}

impl std::fmt::Display for WebError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for WebError {}

impl DacError for WebError {
    fn is_lost(&self) -> bool {
        false
    }

    fn retry_open(&self) -> bool {
        self.transient
    }

    fn refuses_format(&self) -> bool {
        !self.transient
    }
}

/// The auto-reset command event the driver waits on.
#[cfg(all(target_family = "wasm", target_os = "wasi", target_feature = "atomics"))]
pub struct WebEvent {
    flag: std::sync::atomic::AtomicU32,
}

#[cfg(all(target_family = "wasm", target_os = "wasi", target_feature = "atomics"))]
impl WebEvent {
    fn new() -> Self {
        Self {
            flag: std::sync::atomic::AtomicU32::new(0),
        }
    }
}

#[cfg(all(target_family = "wasm", target_os = "wasi", target_feature = "atomics"))]
impl CmdEvent for WebEvent {
    fn set(&self) {
        self.flag.store(1, std::sync::atomic::Ordering::Release);
        crate::ring::notify_word(&self.flag);
    }

    fn wait(&self, timeout_ms: u32) -> bool {
        use std::sync::atomic::Ordering;
        if self.flag.swap(0, Ordering::AcqRel) == 1 {
            return true;
        }
        if timeout_ms == 0 {
            return false;
        }
        let deadline = Instant::now() + Duration::from_millis(u64::from(timeout_ms));
        loop {
            let now = Instant::now();
            if now >= deadline {
                return self.flag.swap(0, Ordering::AcqRel) == 1;
            }
            let ns = deadline
                .saturating_duration_since(now)
                .as_nanos()
                .min(i64::MAX as u128) as i64;
            crate::ring::wait_word(&self.flag, 0, ns);
            if self.flag.swap(0, Ordering::AcqRel) == 1 {
                return true;
            }
        }
    }
}

/// Native command event; its host calls run against the in-process fake host.
#[cfg(not(all(target_family = "wasm", target_os = "wasi", target_feature = "atomics")))]
pub struct WebEvent {
    set: std::sync::Mutex<bool>,
    cv: std::sync::Condvar,
}

#[cfg(not(all(target_family = "wasm", target_os = "wasi", target_feature = "atomics")))]
impl WebEvent {
    fn new() -> Self {
        Self {
            set: std::sync::Mutex::new(false),
            cv: std::sync::Condvar::new(),
        }
    }
}

#[cfg(not(all(target_family = "wasm", target_os = "wasi", target_feature = "atomics")))]
impl CmdEvent for WebEvent {
    fn set(&self) {
        let mut g = self.set.lock().unwrap_or_else(|e| e.into_inner());
        *g = true;
        self.cv.notify_all();
    }

    fn wait(&self, timeout_ms: u32) -> bool {
        let mut g = self.set.lock().unwrap_or_else(|e| e.into_inner());
        if *g {
            *g = false;
            return true;
        }
        if timeout_ms == 0 {
            return false;
        }
        let deadline = Instant::now() + Duration::from_millis(u64::from(timeout_ms));
        loop {
            let now = Instant::now();
            if now >= deadline {
                let got = *g;
                *g = false;
                return got;
            }
            let (next, _) = self
                .cv
                .wait_timeout(g, deadline.saturating_duration_since(now))
                .unwrap_or_else(|e| e.into_inner());
            g = next;
            if *g {
                *g = false;
                return true;
            }
        }
    }
}

/// An open browser output stream: the ring in shared memory plus its device
/// parameters. Lives on the audio thread.
pub struct WebDac {
    ring: Ring,
    params: DacParams,
    endpoint_id: Arc<str>,
    output_pair: OutputChannels,
    scratch: Vec<f32>,
    /// Jitter growth step in frames (0 in RenderAhead).
    jitter_step: u32,
    /// Lifetime underruns already observed from the worklet.
    last_underruns: u64,
    /// RenderAhead/deep lead: wait for the ring to fill before starting.
    buffered_start: bool,
    /// The ring is filling for a buffered start (ACTIVE still 0).
    pending_start: bool,
    /// Fill target for the deferred start (the producer's wait threshold).
    start_target: u32,
}

impl WebDac {
    /// Notice worklet underruns and grow the lead within the mode's bound,
    /// then activate a deferred deep-lead start once the ring is filled.
    fn after_write(&mut self) {
        let total = u64::from(self.ring.total_underruns());
        if total > self.last_underruns {
            let delta = total - self.last_underruns;
            self.last_underruns = total;
            if self.jitter_step > 0 {
                let step = self.jitter_step.saturating_mul(delta.min(4) as u32);
                self.ring.grow_lead(step);
            }
        }
        if !self.pending_start {
            return;
        }
        let fill = self.ring.fill();
        if fill >= self.start_target {
            self.pending_start = false;
            self.ring.start();
            lead::clear_buffering_progress();
        } else {
            let progress = fill as f32 / self.start_target.max(1) as f32;
            lead::set_buffering_progress(progress);
        }
    }
}

impl Dac for WebDac {
    type Error = WebError;
    type Event = WebEvent;

    fn params(&self) -> DacParams {
        self.params
    }

    fn output_route(&self) -> (&Arc<str>, OutputChannels) {
        (&self.endpoint_id, self.output_pair)
    }

    fn start(&mut self) -> Result<(), WebError> {
        if self.buffered_start && self.ring.fill() < self.start_target {
            self.pending_start = true;
            self.after_write();
        } else {
            self.pending_start = false;
            self.ring.start();
            lead::clear_buffering_progress();
        }
        Ok(())
    }

    fn stop_reset(&mut self) -> Result<(), WebError> {
        self.pending_start = false;
        lead::clear_buffering_progress();
        self.ring.stop_reset();
        Ok(())
    }

    fn wait(&mut self, cmd: &WebEvent, timeout_ms: u32) -> Result<Wake, WebError> {
        Ok(match self.ring.wait_for_space(|| cmd.wait(0), timeout_ms) {
            WaitOutcome::Buffer => Wake::Buffer,
            WaitOutcome::Command => Wake::Command,
            WaitOutcome::Timeout => Wake::Timeout,
        })
    }

    fn reading(&mut self) -> Result<Reading, WebError> {
        Ok(Reading {
            delay_frames: self.ring.delay_frames(),
            qpc_ns: WebSystem::now_ns(),
            // No followers in the browser: there is no coherent fit to sync
            // to and no second DAC.
            sync_qpc_ns: None,
            clock_gap: false,
        })
    }

    fn write(&mut self, samples: &[i32], tap: &mut dyn FnMut(&[u8])) -> Result<(), WebError> {
        let ch = self.params.channels as usize;
        let expected = self.params.period_frames as usize * ch;
        if samples.len() != expected {
            return Err(WebError::transient(format!(
                "period write of {} samples, expected {expected}",
                samples.len()
            )));
        }
        i32_to_f32(samples, &mut self.scratch[..samples.len()]);
        // The exact bytes handed to the device/worklet are the interleaved
        // f32 payload (S24 in f32, native little-endian in wasm).
        // SAFETY: `scratch` is a live f32 slice; reading its bytes is valid.
        let bytes = unsafe {
            std::slice::from_raw_parts(
                self.scratch.as_ptr().cast::<u8>(),
                samples.len() * std::mem::size_of::<f32>(),
            )
        };
        tap(bytes);
        self.ring
            .write_f32(&self.scratch[..samples.len()])
            .map_err(WebError::transient)?;
        self.after_write();
        Ok(())
    }

    fn write_silence(&mut self) -> Result<(), WebError> {
        self.ring.write_silence().map_err(WebError::transient)?;
        self.after_write();
        Ok(())
    }

    fn underruns(&self) -> u64 {
        self.ring.underruns()
    }

    fn steady(&self) -> bool {
        // The worklet ticks on a steady grid and wakes the producer through
        // the ring state word; there is no device-event latency to learn.
        true
    }

    fn steady_lead(&self) -> i64 {
        i64::from(self.ring.lead())
    }
}

impl Drop for WebDac {
    fn drop(&mut self) {
        if self.pending_start {
            self.pending_start = false;
            lead::clear_buffering_progress();
        }
        self.ring.shutdown();
    }
}

/// The browser's [`DacSystem`]: an AudioWorklet ring over the software
/// endpoints ([`SoftCore::global`], the same endpoint core the player feeds).
pub struct WebSystem;

/// The period at the device rate for a ratio: `quantum * up / down`, as the
/// Windows backend scales it, with the graph-rate quantum as fallback for
/// tiny calls.
fn scaled_period(quantum: u32, ratio: RateRatio, fallback: u32) -> u32 {
    if quantum < 32 {
        return fallback.max(1);
    }
    let num = u64::from(quantum) * u64::from(ratio.up);
    let den = u64::from(ratio.down.max(1));
    ((num + den / 2) / den).max(32) as u32
}

impl DacSystem for WebSystem {
    type Error = WebError;
    type Event = WebEvent;
    type Dac = WebDac;
    type Endpoints = SoftEndpoints;
    type ThreadGuard = ();
    type TimerGuard = ();

    fn event() -> Result<WebEvent, String> {
        Ok(WebEvent::new())
    }

    fn endpoints(channels: u32) -> Result<SoftEndpoints, String> {
        let core = SoftCore::global();
        if core.channels() != channels {
            return Err(format!(
                "the software endpoints carry {} channels; the engine runs {channels}",
                core.channels()
            ));
        }
        core.endpoints()
            .ok_or_else(|| "the endpoints are held by another engine".into())
    }

    fn set_idle_rate(rate: u32) {
        SoftCore::global().set_idle_rate(rate);
    }

    fn audio_thread() {}

    fn fine_timer() -> Option<()> {
        Some(())
    }

    fn open(req: &OpenRequest) -> Result<(WebDac, RatioOpen), WebError> {
        if !(1..=2).contains(&req.channels) {
            return Err(WebError::refused(format!(
                "browser output supports mono or stereo, got {} channels",
                req.channels
            )));
        }
        if !req.formats.is_empty() && !req.formats.contains(&SampleFormat::S24) {
            return Err(WebError::refused(
                "browser output is S24 (f32 carrying 24 bits) only",
            ));
        }
        let ladder: Vec<RateRatio> = if req.ladder.is_empty() {
            vec![RateRatio::ONE]
        } else {
            req.ladder.clone()
        };
        let mut refused = Vec::new();
        let mut last_host_error: Option<i32> = None;
        for ratio in ladder {
            let Some(out_rate) = ratio.output_rate(req.graph_rate) else {
                refused.push(ratio);
                continue;
            };
            if out_rate == 0 {
                refused.push(ratio);
                continue;
            }
            let period = scaled_period(req.quantum, ratio, req.quantum);
            let mode = lead::lead_mode();
            let plan = match lead::lead_plan(mode, out_rate, period, req.channels) {
                Ok(plan) => plan,
                Err(e) => return Err(WebError::transient(e)),
            };
            let ring = match Ring::new_with_max_lead(
                plan.cap_frames,
                req.channels,
                out_rate,
                plan.frames,
                plan.max_frames,
                period,
            ) {
                Ok(ring) => ring,
                Err(e) => return Err(WebError::transient(e)),
            };
            let actual = host::open(ring.header_ptr(), out_rate, req.channels);
            if actual == out_rate as i32 {
                ring.mark_attached();
                let latency = host::latency_frames();
                let latency_frames = if latency > 0 { latency as u32 } else { 0 };
                let params = DacParams {
                    format: SampleFormat::S24,
                    rate: out_rate,
                    channels: req.channels,
                    device_channels: 2,
                    period_frames: period,
                    latency_frames,
                };
                let endpoint_id: Arc<str> = Arc::from(req.device.as_str());
                let output_pair = match req.channel_map.as_slice() {
                    [left, right, ..] => OutputChannels([*left, *right]),
                    _ => OutputChannels::DEFAULT,
                };
                let scratch = vec![0.0f32; period as usize * req.channels as usize];
                log::info!(
                    "browser output open: {} Hz, S24, period {period} frames, lead {} frames (max {}), latency {latency_frames} frames",
                    out_rate,
                    plan.frames,
                    plan.max_frames
                );
                lead::clear_buffering_progress();
                return Ok((
                    WebDac {
                        ring,
                        params,
                        endpoint_id,
                        output_pair,
                        scratch,
                        jitter_step: mode.jitter_step_frames(out_rate),
                        last_underruns: 0,
                        buffered_start: mode.starts_buffered(out_rate),
                        pending_start: false,
                        start_target: plan.frames.saturating_sub(period).max(period),
                    },
                    RatioOpen {
                        ratio,
                        refused,
                        transient: Vec::new(),
                    },
                ));
            }
            // Any failed open (wrong rate, host error, or a worker timeout
            // whose host node may still attach later) must stop the ring and
            // ask the host to detach before the ring drops. abort_open sets
            // STOP, calls audio_close and clears MAGIC before dealloc.
            ring.abort_open();
            lead::clear_buffering_progress();
            last_host_error = Some(actual);
            refused.push(ratio);
        }
        let detail =
            last_host_error.map_or_else(String::new, |code| format!(" (host error {code})"));
        Err(WebError::refused(format!(
            "browser output refused {} Hz at every ratio in the ladder{detail}",
            req.graph_rate
        )))
    }

    fn probe(device: &str, min_channels: u32, rates: &[u32]) -> Result<DeviceCapabilities, String> {
        if min_channels > 2 {
            return Err(format!(
                "browser output supports stereo (2 channels); the engine asked for {min_channels}"
            ));
        }
        let channels = min_channels.clamp(1, 2);
        let mut supported = Vec::new();
        for &rate in rates {
            if rate == 0 || supported.contains(&rate) {
                continue;
            }
            // Header pointer 0 asks the host to try a context at `rate`
            // without attaching a worklet.
            let actual = host::open(0, rate, channels);
            if actual == rate as i32 {
                supported.push(rate);
            }
        }
        if supported.is_empty() {
            return Err("browser output accepted none of the probed rates".into());
        }
        supported.sort_unstable();
        let caps_rates = supported
            .iter()
            .map(|&rate| RateCapability {
                rate,
                formats: vec![FormatCapability {
                    format: SampleFormat::S24,
                    sbits: Some(24),
                }],
            })
            .collect();
        Ok(DeviceCapabilities {
            device: device.to_string(),
            channels,
            channels_min: 1,
            channels_max: 2,
            rates: caps_rates,
            rate_min: supported[0],
            rate_max: *supported.last().unwrap(),
            formats: vec![SampleFormat::S24],
            modes: Vec::new(),
        })
    }

    fn open_timeout() -> WebError {
        WebError::timeout()
    }

    fn present(_device: &str) -> bool {
        true
    }

    fn now_ns() -> u64 {
        static T0: OnceLock<Instant> = OnceLock::new();
        T0.get_or_init(Instant::now).elapsed().as_nanos() as u64 + 1
    }
}
