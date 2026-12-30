//! What the driver needs from the platform: the DAC, the endpoints, an
//! event to wake the audio thread, the probe and the clock. The Windows
//! implementation is `crate::wasapi::WasapiSystem`; the tests use a fake.

use crate::endpoint::EndpointBackend;
use audivane_io_core::output_plan::RatioOpen;
use audivane_protocol::ipc::{DeviceCapabilities, OutputChannels};
use audivane_protocol::{RateRatio, SampleFormat};
use std::sync::Arc;

/// An auto-reset event: set from any thread, waited on by one.
pub trait CmdEvent: Send + Sync + 'static {
    fn set(&self);
    /// Wait until set or `timeout_ms` passed; `true` when set.
    fn wait(&self, timeout_ms: u32) -> bool;
}

/// What an open took.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DacParams {
    pub format: SampleFormat,
    /// Output rate, Hz.
    pub rate: u32,
    /// Channels written per frame (the engine's).
    pub channels: u32,
    /// Channels the device opened at.
    pub device_channels: u32,
    /// Frames per period: every write is exactly one period.
    pub period_frames: u32,
    /// The driver's fixed latency, frames.
    pub latency_frames: u32,
}

/// One reading of the DAC clock at a wakeup.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reading {
    /// Frames written and not played yet.
    pub delay_frames: i64,
    /// QPC time of the reading, ns.
    pub qpc_ns: u64,
    /// The same reading's time on a coherent fit of the DAC clock, ns
    /// (`audivane_io_wasapi::ClockFit`): what followers are synced to.
    /// `None` holds the previous position for an isolated bad reading.
    pub sync_qpc_ns: Option<u64>,
    /// The clock is settling or its position jumped at this reading (or
    /// its fit is too young to sync followers to).
    pub clock_gap: bool,
}

/// Why a wait returned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wake {
    /// The device wants the next period.
    Buffer,
    /// The command event was set.
    Command,
    /// Neither within the timeout.
    Timeout,
}

/// A DAC error the loop acts on.
pub trait DacError: std::fmt::Display + Send + 'static {
    /// The device is gone (unplugged, invalidated, stopped answering):
    /// close it and wait for it.
    fn is_lost(&self) -> bool;
    /// The same open may work after the device or audio service recovers.
    fn retry_open(&self) -> bool;
    /// The device refused the format or rate itself (not a busy device,
    /// a lost one, or exclusive mode turned off).
    fn refuses_format(&self) -> bool {
        false
    }
}

/// An open DAC stream. It lives on the audio thread that opened it.
pub trait Dac {
    type Error: DacError;
    type Event: CmdEvent;
    fn params(&self) -> DacParams;
    /// The resolved endpoint ID and physical stereo mapping of this stream.
    fn output_route(&self) -> (&Arc<str>, OutputChannels);
    /// Start playing (one period must have been written).
    fn start(&mut self) -> Result<(), Self::Error>;
    /// Stop and drop what is queued: the next start begins a fresh
    /// stream.
    fn stop_reset(&mut self) -> Result<(), Self::Error>;
    /// Wait for the device's event or `cmd`.
    fn wait(&mut self, cmd: &Self::Event, timeout_ms: u32) -> Result<Wake, Self::Error>;
    /// The DAC reading at a wakeup (once per [`Wake::Buffer`]).
    fn reading(&mut self) -> Result<Reading, Self::Error>;
    /// Write one period of left-justified samples; `tap` sees the exact
    /// bytes handed to the device.
    fn write(&mut self, samples: &[i32], tap: &mut dyn FnMut(&[u8])) -> Result<(), Self::Error>;
    /// Write one period of silence.
    fn write_silence(&mut self) -> Result<(), Self::Error>;
    /// Underruns counted on this stream.
    fn underruns(&self) -> u64;
    /// Whether the device runs on a steady grid yet (events on time).
    fn steady(&self) -> bool;
    /// Frames queued ahead of the DAC in steady state (0 until known).
    fn steady_lead(&self) -> i64;
}

/// What the control thread asks the audio thread to open.
#[derive(Clone, Debug)]
pub struct OpenRequest {
    pub device: String,
    pub graph_rate: u32,
    /// Ratios to try, best first.
    pub ladder: Vec<RateRatio>,
    /// The period at the graph rate (scaled by the ratio for the device).
    pub quantum: u32,
    pub formats: Vec<SampleFormat>,
    pub caps: Option<DeviceCapabilities>,
    pub channels: u32,
    pub channel_map: Vec<u32>,
}

/// The platform.
pub trait DacSystem: Send + Sync + 'static {
    type Error: DacError;
    type Event: CmdEvent;
    type Dac: Dac<Error = Self::Error, Event = Self::Event>;
    type Endpoints: EndpointBackend;
    /// What the audio thread holds while it runs (MMCSS, COM).
    type ThreadGuard;
    /// What the audio thread holds while a stream is open (the 1 ms
    /// system timer).
    type TimerGuard;

    fn event() -> Result<Self::Event, String>;
    /// The endpoints the audio thread consumes (`channels` per frame).
    fn endpoints(channels: u32) -> Result<Self::Endpoints, String>;
    /// Set the endpoints' rate while they have no client (the shared
    /// format the daemon chooses).
    fn set_idle_rate(rate: u32);
    /// Enter real-time scheduling on the calling (audio) thread.
    fn audio_thread() -> Self::ThreadGuard;
    fn fine_timer() -> Option<Self::TimerGuard>;
    /// Open on the calling thread: the first ratio of the ladder the
    /// device takes.
    fn open(req: &OpenRequest) -> Result<(Self::Dac, RatioOpen), Self::Error>;
    /// Probe `device` (not while this process holds it).
    fn probe(device: &str, min_channels: u32, rates: &[u32]) -> Result<DeviceCapabilities, String>;
    /// The error of an open the audio thread did not answer in time.
    fn open_timeout() -> Self::Error;
    /// Whether `device` is there now.
    fn present(device: &str) -> bool;
    /// Monotonic time, ns (QPC on Windows).
    fn now_ns() -> u64;
}
