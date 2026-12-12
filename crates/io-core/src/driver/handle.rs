//! The engine's handle on its platform output driver: what `RealEngine`
//! calls, and nothing more. The Linux driver (`audivane-io-pw`'s
//! `EngineDriverHandle`: PipeWire sinks driven by the ALSA DAC clock)
//! implements it; [`UnsupportedDriver`] stands in where there is no driver
//! yet, so the engine builds there and its start fails cleanly.

use super::{
    EngineAudioProcessor, EngineDriverConfig, EngineDriverSnapshot, RatioNegotiator, ReleaseHook,
};
use crate::lifecycle::BypassNote;
use crate::sink_volume::{SinkVolumeRequest, SinkVolumeView};
use crate::varispeed::rt::VarispeedHold;
use audivane_protocol::ipc::EngineState;
use std::sync::mpsc;
use std::time::Duration;

/// Wakes the driver's audio thread so it polls its lock-free queues now.
pub trait DriverWake: Clone + Send + Sync + 'static {
    fn wake_rt(&self);
}

/// Tells the driver's control thread about bypass designs and epochs.
pub trait DriverBypassNotify: Clone + Send + Sync + 'static {
    fn send(&self, note: BypassNote);
}

/// Shows the engine's volume on the driver's sinks (and switches who owns
/// the sink volume).
pub trait DriverSinkVolume: Send + Sync + 'static {
    fn set(&self, follow: bool, view: SinkVolumeView);
}

/// A running output driver. Methods mirror the Linux driver's; see its docs
/// for the details of each.
pub trait DriverHandle: Sized + Send + Sync + 'static {
    type Error: std::fmt::Display;
    type Waker: DriverWake;
    type BypassNotifier: DriverBypassNotify;
    type SinkVolumePort: DriverSinkVolume;

    /// Start the driver threads with `processor`; returns once the device
    /// is open (or the driver runs on its own clock without it).
    fn spawn<P: EngineAudioProcessor>(
        config: EngineDriverConfig,
        processor: P,
        on_negotiated: Option<RatioNegotiator>,
        before_release: Option<ReleaseHook>,
    ) -> Result<Self, Self::Error>;
    fn snapshot(&self) -> EngineDriverSnapshot;
    fn open_endpoint_id(&self) -> Option<std::sync::Arc<str>> {
        None
    }
    fn direct_precision_limited(&self) -> bool {
        false
    }
    fn windows_endpoint_status(&self) -> Option<audivane_protocol::ipc::WindowsEndpointStatus> {
        None
    }
    /// Windows: hear this input instead of the one playing.
    fn play_windows_input(
        &self,
        _sink: audivane_protocol::ipc::SinkChoice,
        _source: audivane_protocol::ipc::WindowsInputSource,
    ) {
    }
    fn update_config(&self, config: EngineDriverConfig, force_reopen: bool);
    fn release_device(&self) -> Result<(), Self::Error>;
    fn acquire_device(&self) -> Result<(), Self::Error>;
    fn set_varispeed_speed(&self, speed: f64, ramp_ms: f64);
    fn set_varispeed_hold(&self, hold: VarispeedHold) -> u64;
    fn sink_volume_requests(&self) -> mpsc::Receiver<SinkVolumeRequest>;
    fn sink_volume_port(&self) -> Self::SinkVolumePort;
    fn waker(&self) -> Self::Waker;
    fn bypass_notifier(&self) -> Self::BypassNotifier;
    fn wake_rt(&self);
    fn output_latency_probe(&self) -> impl Fn() -> Option<Duration> + Send + Sync + 'static;
    fn state_probe(&self) -> impl Fn() -> EngineState + Send + Sync + 'static;
    fn set_before_release(&self, hook: ReleaseHook);
    fn clear_chain_warning_through(&self, generation: u64);
    fn audio_thread_ended(&self) -> bool;
    fn stop(&self);
}

/// No output driver on this platform yet: [`DriverHandle::spawn`] always
/// fails, so no value of this type (or of its waker, notifier or port)
/// ever exists. The field is private so that callers' code after a spawn
/// does not count as unreachable.
pub struct UnsupportedDriver(Never);

/// See [`UnsupportedDriver`].
#[derive(Clone)]
pub struct NoWaker(Never);

/// See [`UnsupportedDriver`].
#[derive(Clone)]
pub struct NoBypassNotifier(Never);

/// See [`UnsupportedDriver`].
pub struct NoSinkVolumePort(Never);

#[derive(Clone, Copy)]
enum Never {}

impl DriverWake for NoWaker {
    fn wake_rt(&self) {
        match self.0 {}
    }
}

impl DriverBypassNotify for NoBypassNotifier {
    fn send(&self, _note: BypassNote) {
        match self.0 {}
    }
}

impl DriverSinkVolume for NoSinkVolumePort {
    fn set(&self, _follow: bool, _view: SinkVolumeView) {
        match self.0 {}
    }
}

impl DriverHandle for UnsupportedDriver {
    type Error = String;
    type Waker = NoWaker;
    type BypassNotifier = NoBypassNotifier;
    type SinkVolumePort = NoSinkVolumePort;

    fn spawn<P: EngineAudioProcessor>(
        _config: EngineDriverConfig,
        _processor: P,
        _on_negotiated: Option<RatioNegotiator>,
        _before_release: Option<ReleaseHook>,
    ) -> Result<Self, String> {
        Err("there is no audio output driver on this platform yet".into())
    }
    fn snapshot(&self) -> EngineDriverSnapshot {
        match self.0 {}
    }
    fn update_config(&self, _config: EngineDriverConfig, _force_reopen: bool) {
        match self.0 {}
    }
    fn release_device(&self) -> Result<(), String> {
        match self.0 {}
    }
    fn acquire_device(&self) -> Result<(), String> {
        match self.0 {}
    }
    fn set_varispeed_speed(&self, _speed: f64, _ramp_ms: f64) {
        match self.0 {}
    }
    fn set_varispeed_hold(&self, _hold: VarispeedHold) -> u64 {
        match self.0 {}
    }
    fn sink_volume_requests(&self) -> mpsc::Receiver<SinkVolumeRequest> {
        match self.0 {}
    }
    fn sink_volume_port(&self) -> NoSinkVolumePort {
        match self.0 {}
    }
    fn waker(&self) -> NoWaker {
        match self.0 {}
    }
    fn bypass_notifier(&self) -> NoBypassNotifier {
        match self.0 {}
    }
    fn wake_rt(&self) {
        match self.0 {}
    }
    #[allow(unreachable_code)]
    fn output_latency_probe(&self) -> impl Fn() -> Option<Duration> + Send + Sync + 'static {
        match self.0 {}
        || -> Option<Duration> { None }
    }
    #[allow(unreachable_code)]
    fn state_probe(&self) -> impl Fn() -> EngineState + Send + Sync + 'static {
        match self.0 {}
        || -> EngineState { unreachable!() }
    }
    fn set_before_release(&self, _hook: ReleaseHook) {
        match self.0 {}
    }
    fn clear_chain_warning_through(&self, _generation: u64) {
        match self.0 {}
    }
    fn audio_thread_ended(&self) -> bool {
        match self.0 {}
    }
    fn stop(&self) {
        match self.0 {}
    }
}
