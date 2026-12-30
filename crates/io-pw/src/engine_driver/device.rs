//! ALSA device backend and the open/negotiate handshake with the control
//! thread.

use super::*;
use crate::clock::{EventFd, mono_now_ns};
use crate::error::{PwError, Result};
use crate::lifecycle::{
    DesiredDspConfig, DeviceBackend, DeviceLifecycle, DeviceRates, NegotiatedKey, OpenedDevice,
    negotiated_key,
};
use crate::rate_caps::{GraphRate, MoveAttempts};
use audivane_io_alsa::{
    AlsaConfig, AlsaError, AlsaOutput, DeviceReservation, NegotiatedParams, OpenPcm,
    card_index_from_device,
};
use audivane_protocol::ipc::{DeviceCapabilities, EngineState, RatePolicy, SinkChoice};
use audivane_protocol::{RateRatio, SampleFormat};
use pipewire as pw;
use std::sync::atomic::Ordering;
use std::sync::{Arc, mpsc};
use std::time::Duration;

pub(crate) struct RealDeviceBackend {
    pub(crate) formats: Vec<SampleFormat>,
    pub(crate) channels: u32,
    pub(crate) buffer_periods: u32,
    pub(crate) ctrl_efd: Arc<EventFd>,
    pub(crate) shared: Arc<SharedEngineState>,
    /// Driver config the effective rate policy is computed from (configured
    /// `rate_policy`, formats, quantum, max ratio).
    pub(crate) config: EngineDriverConfig,
    /// Device the cached probe belongs to (set even when the probe failed,
    /// so a failing probe is not retried on every rate switch).
    pub(crate) probed_device: Option<String>,
    pub(crate) caps: Option<DeviceCapabilities>,
    /// PCM opened for the probe, handed to the next `open_and_prepare` so the
    /// device is opened once per reopen.
    pub(crate) probe_handle: Option<OpenPcm>,
    /// Last computed effective rate policy for `probed_device`.
    pub(crate) effective: Option<RatePolicy>,
    /// Back-to-back attempts to move the graph that PipeWire did not follow
    /// ([`MoveAttempts`]).
    pub(crate) moves: Option<MoveAttempts>,
    /// Whether the last resolve/open failure was transient (see
    /// [`DeviceBackend::last_open_transient`]). Reset at the start of
    /// each `resolve_graph_rate` and `open_and_prepare` attempt.
    pub(crate) open_failure_transient: bool,
}

/// Whether an open/configure failure may pass on a later attempt: every
/// confirmed refusal ([`AlsaError::is_capability`]) is permanent, anything
/// else (a sleeping USB DAC wedging at `hw_params`, a busy or vanishing
/// device, an open error) is transient.
fn open_error_is_transient(e: &AlsaError) -> bool {
    !e.is_capability()
}

/// Waits between the fresh-handle retries of [`configure_and_prepare_with_retry`].
const OPEN_RETRY_DELAYS: [Duration; 2] = [Duration::from_millis(100), Duration::from_millis(300)];

/// Run `attempt` (configure + prepare) on `first` if given, else on a
/// freshly opened handle. A transient failure (see
/// [`open_error_is_transient`]) sleeps briefly and retries on a fresh
/// [`OpenPcm::open`] handle, three attempts in all: a sleeping USB DAC
/// often accepts the retry once awake, where the wedged handle never
/// recovers. Capability failures return at once, and a failed fresh open
/// counts as that attempt's failure. The last failure is returned.
fn configure_and_prepare_with_retry<F>(
    device: &str,
    mut first: Option<OpenPcm>,
    mut attempt: F,
) -> std::result::Result<(AlsaOutput, audivane_io_alsa::RatioOpen), AlsaError>
where
    F: FnMut(OpenPcm) -> std::result::Result<(AlsaOutput, audivane_io_alsa::RatioOpen), AlsaError>,
{
    for attempt_no in 0..=OPEN_RETRY_DELAYS.len() {
        let retry_delay = OPEN_RETRY_DELAYS.get(attempt_no).copied();
        let pcm = match first.take() {
            Some(p) => Ok(p),
            None => OpenPcm::open(device, true),
        };
        let result = match pcm {
            Ok(p) => attempt(p),
            Err(e) => Err(e),
        };
        match result {
            Ok(v) => return Ok(v),
            Err(e) if open_error_is_transient(&e) && retry_delay.is_some() => {
                log::warn!(
                    "Opening '{device}' failed (attempt {}/{}): {e}; retrying with a fresh handle",
                    attempt_no + 1,
                    OPEN_RETRY_DELAYS.len() + 1
                );
                std::thread::sleep(retry_delay.expect("checked above"));
            }
            Err(e) => return Err(e),
        }
    }
    unreachable!("the last attempt always returns")
}

impl RealDeviceBackend {
    /// Forget the probe (release, error, replug): the next open probes again.
    pub(crate) fn invalidate_caps(&mut self) {
        self.probed_device = None;
        self.caps = None;
        self.probe_handle = None;
        self.effective = None;
        self.moves = None;
    }

    /// After a failed open: probe `device` again (holding no handle), so
    /// the status says whether it is there now and what it plays, never
    /// what an earlier probe of it found.
    pub(crate) fn reprobe_after_failure(&mut self, device: &str) {
        self.invalidate_caps();
        let caps = match self.ensure_caps(device) {
            Ok(()) => self.caps_for(device).cloned(),
            Err(_) => None,
        };
        self.probe_handle = None;
        self.shared.set_device_caps(caps);
    }

    pub(crate) fn caps_for(&self, device: &str) -> Option<&DeviceCapabilities> {
        if self.probed_device.as_deref() == Some(device) {
            self.caps.as_ref()
        } else {
            None
        }
    }

    /// Probe `device` unless it is the one probed last.
    pub(crate) fn ensure_caps(&mut self, device: &str) -> std::result::Result<(), String> {
        if self.probed_device.as_deref() == Some(device) {
            return Ok(());
        }
        self.invalidate_caps();
        #[cfg(feature = "pipewire-test-faults")]
        if self.shared.test_faults.unplugged() {
            return Err(super::test_faults::UNPLUGGED_MSG.into());
        }
        let open = OpenPcm::open(device, true).map_err(|e| e.to_string())?;
        let caps = match open.probe(
            self.channels,
            &engine_probe_rates(self.config.max_dsp_ratio),
        ) {
            Ok(c) => {
                let c = self.config.caps_view(&c);
                log::info!("Device '{device}' supports {}", c.summary());
                self.shared.note_probe();
                Some(c)
            }
            Err(e) => {
                log::warn!("Probing '{device}' failed ({e}); trying rates blind");
                None
            }
        };
        self.probed_device = Some(device.to_string());
        self.caps = caps;
        self.probe_handle = Some(open);
        Ok(())
    }

    /// Recompute the effective policy for the cached probe (after a config
    /// change). `None` when the cache is for another device.
    pub(crate) fn refresh_effective(
        &mut self,
        desired: DesiredDspConfig,
    ) -> Option<std::result::Result<RatePolicy, String>> {
        if self.probed_device.as_deref() != Some(self.config.device.as_str()) {
            return None;
        }
        let res = compute_effective_policy(&self.config, desired, self.caps.as_ref()).map(|p| {
            crate::rate_caps::rate_policies(p, self.caps.as_ref(), &self.config.formats, desired)
        });
        if let Ok(p) = &res {
            self.effective = Some(p.published.clone());
            self.shared.set_policies(p);
        }
        Some(res.map(|p| p.published))
    }
}

impl DeviceBackend for RealDeviceBackend {
    type Reservation = DeviceReservation;
    type Output = Box<AlsaOutput>;

    fn playback_session(&self) -> u64 {
        self.shared.playback_session.load(Ordering::Acquire)
    }

    fn last_open_transient(&self) -> bool {
        self.open_failure_transient
    }

    fn card_index(&mut self, device: &str) -> std::result::Result<u32, String> {
        // First backend hook of a reserved handoff attempt: a stale
        // transient classification from the last attempt must not leak
        // into a card/reserve failure here (those keep today's
        // permanent treatment). `resolve_graph_rate` resets again for
        // the unreserved path.
        self.open_failure_transient = false;
        #[cfg(feature = "pipewire-test-faults")]
        if self.shared.test_faults.unplugged() {
            return Err(super::test_faults::UNPLUGGED_MSG.into());
        }
        card_index_from_device(device).map_err(|e| e.to_string())
    }

    fn reserve(
        &mut self,
        device: &str,
        _card: u32,
        priority: i32,
    ) -> std::result::Result<Self::Reservation, String> {
        let efd_cb = Arc::clone(&self.ctrl_efd);
        let flag_cb = Arc::clone(&self.shared);
        DeviceReservation::acquire_for_device_with_wakeup(
            device,
            priority,
            Arc::new(move || {
                flag_cb.release_requested.store(true, Ordering::Release);
                efd_cb.signal();
            }),
        )
        .map_err(|e| e.to_string())
    }

    fn is_release_requested(&self, res: &Self::Reservation) -> bool {
        res.release_requested()
    }

    fn release_reservation(&mut self, res: Self::Reservation) {
        drop(res);
    }

    fn resolve_graph_rate(
        &mut self,
        device: &str,
        graph_rate: u32,
        quantum: u32,
        target_sink: SinkChoice,
        desired_dsp: DesiredDspConfig,
    ) -> std::result::Result<(u32, u32), String> {
        self.open_failure_transient = false;
        if let Err(e) = self.ensure_caps(device) {
            // Not there (or not answering): no capabilities of an earlier
            // probe stay in the status. A probe failure is transient: the
            // device may answer on a later attempt.
            self.open_failure_transient = true;
            self.shared.set_device_caps(None);
            return Err(e);
        }
        let caps = self.caps_for(device).cloned();
        let eff = match compute_effective_policy(&self.config, desired_dsp, caps.as_ref()) {
            Ok(p) => p,
            Err(msg) => {
                // Unusable device: still report what it supports. This is
                // a permanent refusal, not a transient failure.
                self.probe_handle = None;
                self.shared.set_device_caps(caps);
                self.shared.clear_policies();
                return Err(msg);
            }
        };
        let policies =
            crate::rate_caps::rate_policies(eff, caps.as_ref(), &self.config.formats, desired_dsp);
        let eff = policies.published.clone();
        self.shared.set_device_caps(caps);
        self.shared.set_policies(&policies);
        self.effective = Some(eff.clone());
        let rate = match crate::rate_caps::plan_graph_rate(&policies, graph_rate, target_sink) {
            GraphRate::Keep => {
                self.moves = None;
                return Ok((graph_rate, quantum));
            }
            GraphRate::Move(rate) => rate,
            GraphRate::DirectCannotPlay => {
                let rates: Vec<String> = eff.allowed_rates.iter().map(u32::to_string).collect();
                let supports = self
                    .caps_for(device)
                    .map(|c| c.summary())
                    .unwrap_or_else(|| "unknown".into());
                self.probe_handle = None;
                return Err(format!(
                    "Audivane Direct cannot play on '{device}': it does not upsample, and none of the allowed rates ({} Hz) is native to the device (device supports {supports}). Route the app to Audivane DSP, or allow a native rate",
                    rates.join(", ")
                ));
            }
        };
        let bypass = target_sink == SinkChoice::Direct || !desired_dsp.dsp_enabled;
        if MoveAttempts::note(
            &mut self.moves,
            graph_rate,
            rate,
            mono_now_ns(),
            self.shared.graph_landings.load(Ordering::Acquire),
        ) {
            // The graph stays where it is (another driver or client fixes
            // the rate): reopening for the rate it would move to only
            // loops. Say so; the DSP path keeps working.
            self.moves = None;
            self.probe_handle = None;
            return Err(if bypass {
                format!(
                    "{} cannot play {graph_rate} Hz on '{device}': the device does not play it natively, and PipeWire keeps the graph at {graph_rate} Hz instead of moving it to {rate} Hz (another client or driver fixes the rate). {}",
                    if target_sink == SinkChoice::Direct {
                        "Audivane Direct"
                    } else {
                        "With DSP off, Audivane"
                    },
                    if target_sink == SinkChoice::Direct {
                        "Route the app to Audivane DSP, or let the graph rate change"
                    } else {
                        "Turn DSP on, or let the graph rate change"
                    }
                )
            } else {
                format!(
                    "'{device}' cannot play a {graph_rate} Hz graph, and PipeWire keeps it there instead of moving it to {rate} Hz (another client or driver fixes the rate)"
                )
            });
        }
        if target_sink == SinkChoice::Direct {
            // Direct is bit-perfect at x1, and the device does not play this
            // rate natively (it may only take it upsampled through DSP):
            // run the graph at a native rate instead; PipeWire resamples the
            // stream into Direct, which status reports as not bit-perfect.
            log::info!(
                "'{device}' cannot play {graph_rate} Hz natively for Audivane Direct; moving the graph to {rate} Hz (the stream is resampled)"
            );
        } else {
            // The graph is at a rate this device cannot play (device switch,
            // DSP off, or PipeWire had not applied our allowed rates yet).
            // Open at the rate we are about to force instead; never at graph
            // rate != device rate / ratio.
            log::info!(
                "'{device}' cannot play a {graph_rate} Hz graph; moving the graph to {rate} Hz"
            );
        }
        Ok((rate, scaled_quantum(self.config.quantum, rate)))
    }

    fn open_and_prepare(
        &mut self,
        device: &str,
        graph_rate: u32,
        ladder: &[RateRatio],
        quantum: u32,
    ) -> std::result::Result<OpenedDevice<Self::Output>, String> {
        self.open_failure_transient = false;
        let desired_ratio = ladder.first().copied().unwrap_or(RateRatio::ONE);
        let alsa_cfg = AlsaConfig {
            device: device.to_string(),
            rate: desired_ratio.output_rate(graph_rate).unwrap_or(graph_rate),
            channels: self.channels,
            channel_map: self.config.channel_map(),
            period_frames: desired_ratio.scale_to_output(quantum),
            buffer_periods: self.buffer_periods.max(2),
            preferred_format: self.formats.first().copied(),
            strict_format: false,
            nonblock: true,
        };
        let first = match self.probe_handle.take() {
            Some(h) if h.device() == device => Some(h),
            _ => None,
        };
        let caps = self.caps_for(device).cloned();
        let formats = &self.formats;
        let (alsa, plan) = configure_and_prepare_with_retry(device, first, |pcm| {
            let (mut alsa, plan) = pcm.configure_with_ratio_plan(
                &alsa_cfg,
                graph_rate,
                ladder,
                quantum,
                formats,
                caps.as_ref(),
            )?;
            alsa.prepare()?;
            Ok((alsa, plan))
        })
        .map_err(|e| {
            self.open_failure_transient = open_error_is_transient(&e);
            e.to_string()
        })?;
        let output_rate = alsa.params().rate;
        Ok(OpenedDevice {
            output: Box::new(alsa),
            actual_ratio: plan.ratio,
            output_rate,
            graph_rate,
            quantum,
            plan,
            session: 0,
        })
    }

    fn close_output(&mut self, out: Self::Output) {
        drop(out);
    }

    fn ratio_ladder(
        &self,
        desired_dsp: DesiredDspConfig,
        target_sink: SinkChoice,
        graph_rate: u32,
    ) -> Vec<RateRatio> {
        // `resolve_graph_rate` probed the target device just before.
        let caps = self.probed_device.as_ref().and(self.caps.as_ref());
        desired_dsp.ratio_ladder_for(target_sink, graph_rate, caps, &self.formats)
    }
}

impl RealDeviceBackend {
    /// The probed rates of the device [`DeviceBackend::ratio_ladder`] opens
    /// (the key of the open, [`negotiated_key`]).
    pub(crate) fn device_rates(&self) -> Option<DeviceRates> {
        DeviceRates::playable(
            self.probed_device.as_ref().and(self.caps.as_ref()),
            &self.formats,
        )
    }
}

pub(crate) fn finish_waiters(
    waiters: &mut Vec<mpsc::SyncSender<Result<()>>>,
    make_err: impl Fn() -> Result<()>,
) {
    for tx in waiters.drain(..) {
        let _ = tx.send(make_err());
    }
}

/// Fold a [`NegotiatedChain`] result into driver state before `Resume`.
///
/// - A recovered failure (fallback chain installed) is surfaced through the
///   snapshot error field while playback still resumes.
/// - Pending acquire waiters are failed immediately with the rebuild error
///   instead of waiting for the `acquire_device` timeout.
/// - A fatal failure keeps playback suspended in `Error`; the returned flag
///   tells the RT thread to stay suspended instead of reporting `Playing`.
pub(crate) fn apply_negotiated_chain(
    negotiated: NegotiatedChain,
    shared: &SharedEngineState,
    pending_acquire_waiters: &mut Vec<mpsc::SyncSender<Result<()>>>,
) -> (Option<u64>, bool) {
    let generation = negotiated.generation;
    let Some(err) = negotiated.error else {
        // A chain valid for this generation was published: any fallback
        // warning from an older (or the same) build is stale now.
        shared.clear_chain_warning_through(generation);
        return (negotiated.required_chain_seq, false);
    };
    if negotiated.fatal {
        log::error!("DSP chain rebuild failed without a usable fallback: {err}");
        shared.set_error(err.clone());
    } else {
        log::warn!("DSP chain rebuild failed; playing fallback chain: {err}");
        shared.set_chain_warning(err.clone(), generation);
    }
    finish_waiters(pending_acquire_waiters, || Err(PwError::Init(err.clone())));
    (negotiated.required_chain_seq, negotiated.fatal)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn complete_release_teardown<B: DeviceBackend, F>(
    backend: &mut B,
    lifecycle: &mut DeviceLifecycle<B>,
    shared: &SharedEngineState,
    old_alsa: Option<B::Output>,
    awaiting_release_teardown: &mut bool,
    released_externally: bool,
    pending_release_waiters: &mut Vec<mpsc::SyncSender<Result<()>>>,
    pending_acquire_waiters: &mut Vec<mpsc::SyncSender<Result<()>>>,
    disconnect_and_wait: F,
) -> bool
where
    F: FnOnce() -> Result<()>,
{
    // Playback has stopped; the card is still ours. Whatever the engine
    // must do to it (a safe hardware volume) happens before anyone else
    // can open it.
    if let Some(device) = lifecycle.active_device.clone() {
        run_release_hook(shared, ReleaseKind::HandOver, &device);
    }
    if let Some(out) = old_alsa {
        backend.close_output(out);
    }
    let teardown_res = disconnect_and_wait();
    lifecycle.finish_release_to_idle(backend, None);
    shared.format.store(0, Ordering::Release);
    shared.clear_policies();
    shared.active_sink.store(0, Ordering::Release);
    shared.alsa_delay_frames.store(0, Ordering::Relaxed);
    *awaiting_release_teardown = false;

    match teardown_res {
        Ok(()) => {
            shared.clear_error_if(RELEASE_TIMEOUT_MSG);
            shared.set_state(EngineState::Idle);
            log::info!("Engine released device to Idle");
            finish_waiters(pending_release_waiters, || Ok(()));
            !pending_acquire_waiters.is_empty() && !released_externally
        }
        Err(err) => {
            let msg = err.to_string();
            log::error!("Release teardown failed: {msg}");
            lifecycle.state = EngineState::Error;
            lifecycle.last_error = Some(msg.clone());
            shared.set_error(msg.clone());
            finish_waiters(pending_release_waiters, || Err(PwError::Init(msg.clone())));
            finish_waiters(pending_acquire_waiters, || Err(PwError::Init(msg.clone())));
            false
        }
    }
}

/// Reopen's and reacquire's open, for
/// [`crate::lifecycle::open_with_bypass_fallback`]: the lifecycle's
/// handoff, then the engine's negotiation.
/// What start-up found on the device ([`startup_open`]), or the stand-in
/// for a device that is not there ([`startup_missing`]).
pub(crate) struct StartupDevice {
    pub(crate) reservation: Option<(u32, DeviceReservation)>,
    pub(crate) caps: Option<DeviceCapabilities>,
    pub(crate) effective: RatePolicy,
    pub(crate) bypass_held: crate::lifecycle::BypassHeld,
    pub(crate) desired: DesiredDspConfig,
    pub(crate) rate: u32,
    pub(crate) quantum: u32,
    pub(crate) ratio: RateRatio,
    /// `None`: started without the device.
    pub(crate) alsa: Option<AlsaOutput>,
    /// The open's parameters, or the nominal ones the RT thread sizes its
    /// buffers from while there is no device.
    pub(crate) params: NegotiatedParams,
    pub(crate) key: Option<NegotiatedKey>,
    pub(crate) negotiated: Option<NegotiatedChain>,
}

/// Start-up without the device: the published rates are the configured
/// ones (nothing was probed), the graph starts at the default rate, and no
/// card is reserved. The RT thread runs the graph on its own clock until
/// the control thread opens the device.
pub(crate) fn startup_missing(
    config: &EngineDriverConfig,
    desired: DesiredDspConfig,
    shared: &SharedEngineState,
) -> Result<StartupDevice> {
    let effective = compute_effective_policy(config, desired, None).map_err(PwError::Init)?;
    let policies = crate::rate_caps::rate_policies(effective, None, &config.formats, desired);
    shared.set_device_caps(None);
    shared.set_policies(&policies);
    let rate = policies.published.default_rate.max(8_000);
    let quantum = scaled_quantum(config.quantum, rate);
    shared.device_missing.store(true, Ordering::Release);
    shared.set_error(waiting_text(&config.device));
    shared.set_state(EngineState::Error);
    Ok(StartupDevice {
        reservation: None,
        caps: None,
        effective: policies.published,
        bypass_held: crate::lifecycle::BypassHeld::NONE,
        desired,
        rate,
        quantum,
        ratio: RateRatio::ONE,
        alsa: None,
        params: NegotiatedParams {
            format: config.formats.first().copied().unwrap_or(SampleFormat::S32),
            rate,
            channels: config.channels.max(1),
            device_channels: config.min_device_channels(),
            device_channels_max: 0,
            period_frames: quantum,
            buffer_frames: quantum * config.buffer_periods.max(2),
        },
        key: None,
        negotiated: None,
    })
}

/// Start-up's open: reserve the card, open and probe the PCM, pick the
/// graph rate and ratio from what it plays, and negotiate the chain.
pub(crate) fn startup_open(
    config: &EngineDriverConfig,
    init_desired: DesiredDspConfig,
    shared: &Arc<SharedEngineState>,
    ctrl_efd: &Arc<EventFd>,
    on_negotiated: Option<&RatioNegotiator>,
) -> Result<StartupDevice> {
    let channels = config.channels.max(1);
    let reservation = if config.reserve_device {
        let efd_cb = Arc::clone(ctrl_efd);
        let flag_cb = Arc::clone(shared);
        let card = card_index_from_device(&config.device)?;
        let res = DeviceReservation::acquire_for_device_with_wakeup(
            &config.device,
            config.reserve_priority,
            Arc::new(move || {
                flag_cb.release_requested.store(true, Ordering::Release);
                efd_cb.signal();
            }),
        )?;
        Some((card, res))
    } else {
        None
    };

    // Open the PCM, probe what it accepts on this very handle (no second
    // open, so a device we already reserved is never EBUSY), then pick
    // the graph rate and ratio from that.
    let open = match OpenPcm::open(&config.device, true) {
        Ok(o) => o,
        Err(e) => {
            drop(reservation);
            return Err(e.into());
        }
    };
    let caps = match open.probe(channels, &engine_probe_rates(config.max_dsp_ratio)) {
        Ok(c) => {
            let c = config.caps_view(&c);
            log::info!("Device '{}' supports {}", config.device, c.summary());
            shared.note_probe();
            Some(c)
        }
        Err(e) => {
            log::warn!(
                "Probing '{}' failed ({e}); trying rates blind",
                config.device
            );
            None
        }
    };
    let effective = match compute_effective_policy(config, init_desired, caps.as_ref()) {
        Ok(p) => p,
        Err(msg) => {
            drop(open);
            drop(reservation);
            return Err(PwError::Init(msg));
        }
    };
    let policies =
        crate::rate_caps::rate_policies(effective, caps.as_ref(), &config.formats, init_desired);
    shared.set_device_caps(caps.clone());
    shared.set_policies(&policies);

    // The open and its negotiation, falling back to PipeWire before
    // anything resumes when the engine bypass resampler's chain is not
    // there (as reopen and reacquire do).
    let mut init_bypass_held = crate::lifecycle::BypassHeld::NONE;
    let mut opener = StartupOpen {
        pcm: Some(open),
        config,
        caps: caps.as_ref(),
        shared,
        on_negotiated,
        rate: policies.published.default_rate.max(8_000),
        policies,
        channels,
        error: None,
        negotiated: false,
    };
    let base = |keep| config.desired_dsp(0).keep_bypass(keep);
    let mut init_desired = init_desired;
    let opened = crate::lifecycle::open_and_keep(
        &mut opener,
        &mut init_desired,
        &mut init_bypass_held,
        base,
    );
    let StartupOpen {
        policies,
        error,
        negotiated: negotiated_once,
        ..
    } = opener;
    let (opened, (init_negotiated, init_key)) = match opened {
        Ok(v) => v,
        Err(msg) => {
            if negotiated_once {
                run_release_hook(shared, ReleaseKind::HandOver, &config.device);
            }
            drop(reservation);
            return Err(error.unwrap_or(PwError::Init(msg)));
        }
    };
    let params = opened.alsa.params();
    Ok(StartupDevice {
        reservation,
        caps,
        effective: policies.published,
        bypass_held: init_bypass_held,
        desired: init_desired,
        rate: opened.rate,
        quantum: opened.quantum,
        ratio: opened.plan.ratio,
        alsa: Some(opened.alsa),
        params,
        key: Some(init_key),
        negotiated: Some(init_negotiated),
    })
}

pub(crate) struct DeviceOpen<'a> {
    pub(crate) lifecycle: &'a mut DeviceLifecycle<RealDeviceBackend>,
    pub(crate) backend: &'a mut RealDeviceBackend,
    /// The output the RT thread handed back (reopen), closed by the first
    /// open.
    pub(crate) old: Option<Box<AlsaOutput>>,
    pub(crate) config: &'a EngineDriverConfig,
    pub(crate) shared: &'a Arc<SharedEngineState>,
    pub(crate) pw_tx: &'a pw::channel::Sender<PwMsg>,
    pub(crate) published: &'a mut SentRatePolicies,
    pub(crate) on_negotiated: Option<&'a RatioNegotiator>,
    pub(crate) graph_rate: u32,
    pub(crate) quantum: u32,
    pub(crate) sink: SinkChoice,
}

impl crate::lifecycle::BypassOpen for DeviceOpen<'_> {
    type Output = crate::lifecycle::OpenedDevice<Box<AlsaOutput>>;
    type Negotiated = (NegotiatedChain, NegotiatedKey);

    fn open(
        &mut self,
        previous: Option<Self::Output>,
        desired: DesiredDspConfig,
    ) -> std::result::Result<Self::Output, String> {
        let old = previous.map(|p| p.output).or_else(|| self.old.take());
        let shared = self.shared;
        self.lifecycle.handoff_and_open(
            self.backend,
            old,
            &self.config.device,
            self.config.reserve_device,
            self.config.reserve_priority,
            self.graph_rate,
            self.quantum,
            self.sink,
            desired,
            &|kind, device| run_release_hook(shared, kind, device),
        )
    }

    fn negotiate(
        &mut self,
        out: &Self::Output,
        desired: DesiredDspConfig,
    ) -> (Self::Negotiated, Option<crate::lifecycle::BypassMiss>) {
        let params = out.output.params();
        let key = negotiated_key(
            desired,
            self.sink,
            out.graph_rate,
            self.backend.device_rates(),
            &out.plan,
        )
        .with_session(out.session)
        .with_alsa_buffer(params.period_frames, params.buffer_frames);
        // Rebuild the chain for (graph rate, ratio) off-RT before Resume.
        let negotiated = self
            .on_negotiated
            .map(|cb| {
                cb(
                    self.config,
                    out.graph_rate,
                    out.actual_ratio,
                    self.sink,
                    params.format,
                    &key,
                )
            })
            .unwrap_or_default();
        let miss = negotiated.bypass_miss(out.graph_rate, params.rate);
        if let Some(m) = miss {
            log::info!(
                "{} Hz to {} Hz: the engine's resampler {}; PipeWire converts instead",
                m.input,
                m.output,
                if m.pending {
                    "is still being designed"
                } else {
                    "cannot be built"
                }
            );
        }
        ((negotiated, key), miss)
    }

    fn dsp_miss(&self, out: &Self::Output, result: &Self::Negotiated) -> Option<(u32, u32)> {
        result
            .0
            .dsp_miss(out.graph_rate, out.actual_ratio, self.sink)
    }

    fn republish(&mut self, desired: DesiredDspConfig) {
        if let Some(Ok(eff)) = self.backend.refresh_effective(desired) {
            self.published
                .note(eff.clone(), self.shared.sink_policies());
            let _ = self.pw_tx.send(PwMsg::ApplyRatePolicy {
                policy: eff,
                last_rate: self.graph_rate,
            });
        }
    }
}

/// Start-up's open, for [`crate::lifecycle::open_with_bypass_fallback`]:
/// the probed PCM handle first (a fallback opens a fresh one; the card
/// stays reserved), at the DSP sink's graph rate.
pub(crate) struct StartupOpen<'a> {
    pub(crate) pcm: Option<OpenPcm>,
    pub(crate) config: &'a EngineDriverConfig,
    pub(crate) caps: Option<&'a DeviceCapabilities>,
    pub(crate) shared: &'a Arc<SharedEngineState>,
    pub(crate) on_negotiated: Option<&'a RatioNegotiator>,
    pub(crate) policies: crate::rate_caps::RatePolicies,
    pub(crate) rate: u32,
    pub(crate) channels: u32,
    /// The open's own error, returned as is.
    pub(crate) error: Option<PwError>,
    /// The engine heard of an open (it may have written the mixer): a
    /// failure after it hands the card over.
    pub(crate) negotiated: bool,
}

pub(crate) struct StartupOpened {
    pub(crate) alsa: AlsaOutput,
    pub(crate) plan: audivane_io_alsa::RatioOpen,
    pub(crate) rate: u32,
    pub(crate) quantum: u32,
}

impl StartupOpen<'_> {
    pub(crate) fn fail(&mut self, e: PwError) -> String {
        let msg = e.to_string();
        self.error = Some(e);
        msg
    }
}

impl crate::lifecycle::BypassOpen for StartupOpen<'_> {
    type Output = StartupOpened;
    type Negotiated = (NegotiatedChain, NegotiatedKey);

    fn open(
        &mut self,
        previous: Option<Self::Output>,
        desired: DesiredDspConfig,
    ) -> std::result::Result<Self::Output, String> {
        drop(previous);
        let first = self.pcm.take();
        // A fallback moves the graph to a native rate.
        if let crate::rate_caps::GraphRate::Move(r) =
            crate::rate_caps::plan_graph_rate(&self.policies, self.rate, SinkChoice::Dsp)
        {
            self.rate = r;
        }
        let rate = self.rate;
        let quantum = scaled_quantum(self.config.quantum, rate);
        let ratio = desired.resolve_ratio_for(SinkChoice::Dsp, rate);
        let ladder =
            desired.ratio_ladder_for(SinkChoice::Dsp, rate, self.caps, &self.config.formats);
        let alsa_cfg = AlsaConfig {
            device: self.config.device.clone(),
            rate: ratio.output_rate(rate).unwrap_or(rate),
            channels: self.channels,
            channel_map: self.config.channel_map(),
            period_frames: ratio.scale_to_output(quantum),
            buffer_periods: self.config.buffer_periods.max(2),
            preferred_format: self.config.formats.first().copied(),
            strict_format: false,
            nonblock: true,
        };
        let (alsa, plan) = configure_and_prepare_with_retry(&self.config.device, first, |pcm| {
            let (mut alsa, plan) = pcm.configure_with_ratio_plan(
                &alsa_cfg,
                rate,
                &ladder,
                quantum,
                &self.config.formats,
                self.caps,
            )?;
            alsa.prepare()?;
            Ok((alsa, plan))
        })
        .map_err(|e| self.fail(e.into()))?;
        Ok(StartupOpened {
            alsa,
            plan,
            rate,
            quantum,
        })
    }

    fn negotiate(
        &mut self,
        out: &Self::Output,
        desired: DesiredDspConfig,
    ) -> (Self::Negotiated, Option<crate::lifecycle::BypassMiss>) {
        let params = out.alsa.params();
        let key = negotiated_key(
            desired,
            SinkChoice::Dsp,
            out.rate,
            DeviceRates::playable(self.caps, &self.config.formats),
            &out.plan,
        )
        .with_alsa_buffer(params.period_frames, params.buffer_frames);
        self.negotiated |= self.on_negotiated.is_some();
        let negotiated = self
            .on_negotiated
            .map(|cb| {
                cb(
                    self.config,
                    out.rate,
                    out.plan.ratio,
                    SinkChoice::Dsp,
                    params.format,
                    &key,
                )
            })
            .unwrap_or_default();
        let miss = negotiated.bypass_miss(out.rate, params.rate);
        ((negotiated, key), miss)
    }

    fn dsp_miss(&self, out: &Self::Output, result: &Self::Negotiated) -> Option<(u32, u32)> {
        result.0.dsp_miss(out.rate, out.plan.ratio, SinkChoice::Dsp)
    }

    fn republish(&mut self, desired: DesiredDspConfig) {
        if let Ok(eff) = compute_effective_policy(self.config, desired, self.caps) {
            self.policies =
                crate::rate_caps::rate_policies(eff, self.caps, &self.config.formats, desired);
            self.shared.set_policies(&self.policies);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_error_classification_separates_transient_from_capability() {
        // The wedged-DAC case: an I/O error at hw_params is not a
        // confirmed refusal, so a fresh handle may get past it.
        let transient = AlsaError::Io(std::io::Error::from_raw_os_error(libc::EPIPE));
        assert!(open_error_is_transient(&transient));
        assert!(open_error_is_transient(&AlsaError::WriteTimeout));
        assert!(open_error_is_transient(&AlsaError::InvalidDeviceName(
            "hw:CARD=Audio,DEV=0".into()
        )));
        let capability = AlsaError::Unsupported {
            device: "hw:CARD=Audio,DEV=0".into(),
            rejected: "rate 96000 Hz".into(),
            supported: "48000 Hz".into(),
        };
        assert!(!open_error_is_transient(&capability));
    }
}
