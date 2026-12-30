//! The Windows system: WASAPI exclusive output (`audivane-io-wasapi`), the
//! software endpoints, MMCSS and QPC.

use crate::composite::Composite;
use crate::endpoint::EndpointBackend;
use crate::kernel::KernelEndpoints;
use crate::soft::SoftCore;
use crate::system::{CmdEvent, Dac, DacError, DacParams, DacSystem, OpenRequest, Reading, Wake};
use audivane_io_core::output_plan::RatioOpen;
use audivane_io_wasapi::render::{self, RenderThread};
use audivane_io_wasapi::{
    ClockFit, Event, TimerResolution, Wake as WWake, WasapiConfig, WasapiError, WasapiOutput,
    qpc_now_ns,
};
use audivane_protocol::ipc::{DeviceCapabilities, OutputChannels};
use std::sync::Arc;
use windows::Win32::Foundation::WAIT_OBJECT_0;
use windows::Win32::System::Threading::WaitForSingleObject;

/// The WASAPI system ([`DacSystem`]).
pub struct WasapiSystem;

/// A Win32 auto-reset event ([`CmdEvent`]).
pub struct WinEvent(Event);

impl CmdEvent for WinEvent {
    fn set(&self) {
        self.0.set();
    }

    fn wait(&self, timeout_ms: u32) -> bool {
        // SAFETY: waits on a live event handle.
        unsafe { WaitForSingleObject(self.0.handle(), timeout_ms) == WAIT_OBJECT_0 }
    }
}

impl DacError for WasapiError {
    fn is_lost(&self) -> bool {
        self.is_device_lost()
    }

    fn retry_open(&self) -> bool {
        self.is_in_use() || self.is_device_lost()
    }

    fn refuses_format(&self) -> bool {
        WasapiError::is_capability(self)
    }
}

/// An open WASAPI stream ([`Dac`]) and the coherent fit of its clock
/// followers sync to; lives on the audio thread.
pub struct WasapiDac(WasapiOutput, ClockFit);

impl Dac for WasapiDac {
    type Error = WasapiError;
    type Event = WinEvent;

    fn params(&self) -> DacParams {
        let p = self.0.params();
        DacParams {
            format: p.format,
            rate: p.rate,
            channels: p.channels,
            device_channels: p.device_channels,
            period_frames: p.buffer_frames,
            latency_frames: p.stream_latency_frames,
        }
    }

    fn output_route(&self) -> (&Arc<str>, OutputChannels) {
        self.0.output_route()
    }

    fn start(&mut self) -> Result<(), WasapiError> {
        self.0.start()
    }

    fn stop_reset(&mut self) -> Result<(), WasapiError> {
        self.0.reset()
    }

    #[inline]
    fn wait(&mut self, cmd: &WinEvent, timeout_ms: u32) -> Result<Wake, WasapiError> {
        Ok(match self.0.wait_with(&cmd.0, timeout_ms)? {
            WWake::Buffer => Wake::Buffer,
            WWake::Other => Wake::Command,
            WWake::Timeout => Wake::Timeout,
        })
    }

    #[inline]
    fn reading(&mut self) -> Result<Reading, WasapiError> {
        let settled = self.0.tracker().position_stable();
        let r = self.0.wakeup_reading()?;
        // The fit starts again at every gap in the position (a start, a
        // reset, an underrun) and at a step it finds itself, not at a
        // resync of the queue's lead. Followers wait while it is young: a
        // reading's own time can sit a packet's worth off the clock.
        let sync_qpc_ns = self.1.sync_time(settled, r.position, r.qpc_ns);
        Ok(Reading {
            clock_gap: !self.1.ready(),
            delay_frames: r.delay_frames,
            qpc_ns: r.qpc_ns,
            sync_qpc_ns,
        })
    }

    #[inline]
    fn write(&mut self, samples: &[i32], tap: &mut dyn FnMut(&[u8])) -> Result<(), WasapiError> {
        self.0.write_i32_inspect(samples, |b| tap(b))
    }

    #[inline]
    fn write_silence(&mut self) -> Result<(), WasapiError> {
        self.0.write_silence()
    }

    fn underruns(&self) -> u64 {
        self.0.underruns()
    }

    fn steady(&self) -> bool {
        self.0.tracker().is_steady()
    }

    fn steady_lead(&self) -> i64 {
        self.0.tracker().steady_lead()
    }
}

/// MMCSS, COM and the fine timer for the process while audio runs.
pub struct AudioThread(
    #[allow(
        dead_code,
        reason = "held so the MMCSS, COM and timer setup lives as long as the audio thread"
    )]
    Option<RenderThread>,
);

impl DacSystem for WasapiSystem {
    type Error = WasapiError;
    type Event = WinEvent;
    type Dac = WasapiDac;
    type Endpoints = Box<dyn EndpointBackend>;
    type ThreadGuard = AudioThread;
    type TimerGuard = TimerResolution;

    fn event() -> Result<WinEvent, String> {
        Event::new().map(WinEvent).map_err(|e| e.to_string())
    }

    fn endpoints(channels: u32) -> Result<Self::Endpoints, String> {
        if !crate::soft_endpoints_enabled() {
            if channels != 2 {
                return Err(format!(
                    "the virtual endpoints require a stereo engine, got {channels} channels"
                ));
            }
            // The player outputs run in both versions; a failure to set
            // them up (a squatted name) leaves the Windows endpoints on.
            let player = crate::player_out::win::endpoints()
                .map_err(|err| log::error!("player output endpoints: {err}"))
                .ok();
            // The limited version has no driver: only players feed the
            // endpoints.
            if crate::kernel::driver_not_installed() {
                let player = player.ok_or("player output endpoints could not start")?;
                return Ok(Box::new(Composite::<KernelEndpoints, _>::new(
                    None,
                    Some(player),
                )));
            }
            let kernel = KernelEndpoints::new().map_err(|err| err.to_string())?;
            return Ok(Box::new(Composite::new(Some(kernel), player)));
        }
        let core = SoftCore::global();
        if core.channels() != channels {
            return Err(format!(
                "the endpoints carry {} channels; the engine runs {channels}",
                core.channels()
            ));
        }
        core.endpoints()
            .map(|ep| Box::new(ep) as Self::Endpoints)
            .ok_or_else(|| "the endpoints are held by another engine".into())
    }

    fn set_idle_rate(rate: u32) {
        crate::set_endpoint_idle_rate(rate);
    }

    fn audio_thread() -> AudioThread {
        match render::prepare() {
            Ok(t) => {
                if !t.mmcss() {
                    log::warn!("the audio thread runs without MMCSS (normal priority)");
                }
                AudioThread(Some(t))
            }
            Err(e) => {
                log::error!("audio thread setup failed: {e}");
                AudioThread(None)
            }
        }
    }

    fn fine_timer() -> Option<TimerResolution> {
        TimerResolution::new(1)
    }

    fn open(req: &OpenRequest) -> Result<(WasapiDac, RatioOpen), WasapiError> {
        let cfg = WasapiConfig {
            device: audivane_io_wasapi::resolve_output(&req.device)?.id,
            rate: req.graph_rate,
            channels: req.channels,
            channel_map: req.channel_map.clone(),
            period_frames: req.quantum,
            preferred_format: req.formats.first().copied(),
            strict_format: false,
        };
        WasapiOutput::open_with_ratio_fallback(
            &cfg,
            req.graph_rate,
            &req.ladder,
            req.quantum,
            &req.formats,
            req.caps.as_ref(),
        )
        .map(|(out, ro)| {
            let fit = ClockFit::new(out.params().rate);
            (WasapiDac(out, fit), ro)
        })
    }

    fn probe(device: &str, min_channels: u32, rates: &[u32]) -> Result<DeviceCapabilities, String> {
        audivane_io_wasapi::resolve_output(device)
            .and_then(|endpoint| audivane_io_wasapi::probe(&endpoint.id, min_channels, rates))
            .map_err(|e| e.to_string())
    }

    fn open_timeout() -> WasapiError {
        WasapiError::WaitFailed
    }

    fn present(device: &str) -> bool {
        audivane_io_wasapi::resolve_output(device).is_ok()
    }

    #[inline]
    fn now_ns() -> u64 {
        qpc_now_ns()
    }
}
