//! Reservation and PCM open/close handoff: the [`DeviceBackend`] seam and
//! [`DeviceLifecycle`].

use audivane_protocol::RateRatio;
use audivane_protocol::ipc::{EngineState, SinkChoice};

use crate::driver::ReleaseKind;

use super::desired::DesiredDspConfig;

/// Abstract backend for reservation + PCM open/close so device handoff and
/// error-state invariants can be tested exhaustively without ALSA/D-Bus.
pub trait DeviceBackend {
    type Reservation;
    type Output;

    fn card_index(&mut self, device: &str) -> std::result::Result<u32, String>;
    fn reserve(
        &mut self,
        device: &str,
        card: u32,
        priority: i32,
    ) -> std::result::Result<Self::Reservation, String>;
    fn is_release_requested(&self, res: &Self::Reservation) -> bool;
    fn release_reservation(&mut self, res: Self::Reservation);
    fn open_and_prepare(
        &mut self,
        device: &str,
        graph_rate: u32,
        ladder: &[RateRatio],
        quantum: u32,
    ) -> std::result::Result<OpenedDevice<Self::Output>, String>;
    fn close_output(&mut self, out: Self::Output);

    /// Whether the last `resolve_graph_rate`/`open_and_prepare` failure
    /// was transient (a later attempt may get past it), as opposed to a
    /// capability or permanent refusal. The default is permanent, so a
    /// present device that fails this way is not retried blindly.
    fn last_open_transient(&self) -> bool {
        false
    }

    /// The ratios `open_and_prepare` should try for `(sink, graph_rate)`
    /// ([`DesiredDspConfig::ratio_ladder_for`]); a backend with a device
    /// probe passes it in.
    fn ratio_ladder(
        &self,
        desired_dsp: DesiredDspConfig,
        target_sink: SinkChoice,
        graph_rate: u32,
    ) -> Vec<RateRatio> {
        desired_dsp.ratio_ladder_for(target_sink, graph_rate, None, &[])
    }

    /// The playback session ([`super::negotiate::PlaybackSessions`]) as the RT thread
    /// publishes it now.
    fn playback_session(&self) -> u64 {
        0
    }

    /// Called once the reservation is held, right before `open_and_prepare`.
    /// The backend may move the graph rate (and its quantum) to one the
    /// device can play; [`DeviceLifecycle::handoff_and_open`] then opens at
    /// the returned rate and reports it in [`OpenedDevice::graph_rate`].
    fn resolve_graph_rate(
        &mut self,
        _device: &str,
        graph_rate: u32,
        quantum: u32,
        _target_sink: SinkChoice,
        _desired_dsp: DesiredDspConfig,
    ) -> std::result::Result<(u32, u32), String> {
        Ok((graph_rate, quantum))
    }
}

/// Result returned by [`DeviceBackend::open_and_prepare`].
#[derive(Debug)]
pub struct OpenedDevice<O> {
    pub output: O,
    pub actual_ratio: RateRatio,
    pub output_rate: u32,
    /// Graph rate the device was opened for (filled in by
    /// [`DeviceLifecycle::handoff_and_open`]; may differ from the requested
    /// one after [`DeviceBackend::resolve_graph_rate`]).
    pub graph_rate: u32,
    /// Quantum used for that graph rate.
    pub quantum: u32,
    /// What the open took and saw fail on the way (`plan.ratio` is
    /// `actual_ratio`).
    pub plan: crate::output_plan::RatioOpen,
    /// The playback session the open ran in (filled in by
    /// [`DeviceLifecycle::handoff_and_open`]): what it saw refused belongs
    /// to that session ([`super::negotiate::NegotiatedKey::with_session`]).
    pub session: u64,
}

/// Lifecycle manager enforcing full close-old -> release-old -> reserve-new ->
/// open-new handoff semantics and explicit `Error` state on any failure.
pub struct DeviceLifecycle<B: DeviceBackend> {
    pub state: EngineState,
    pub last_error: Option<String>,
    pub reservation: Option<(u32, B::Reservation)>,
    pub active_device: Option<String>,
    pub active_graph_rate: u32,
    pub active_ratio: RateRatio,
    pub active_sink: SinkChoice,
    pub output_held: bool,
}

impl<B: DeviceBackend> Default for DeviceLifecycle<B> {
    fn default() -> Self {
        Self::new()
    }
}

impl<B: DeviceBackend> DeviceLifecycle<B> {
    pub fn new() -> Self {
        Self {
            state: EngineState::Idle,
            last_error: None,
            reservation: None,
            active_device: None,
            active_graph_rate: 48_000,
            active_ratio: RateRatio::ONE,
            active_sink: SinkChoice::Dsp,
            output_held: false,
        }
    }

    pub fn release_reservation(&mut self, backend: &mut B) {
        if let Some((_, res)) = self.reservation.take() {
            backend.release_reservation(res);
        }
    }

    pub fn reservation_release_requested(&self, backend: &B) -> bool {
        self.reservation
            .as_ref()
            .is_some_and(|(_, r)| backend.is_release_requested(r))
    }

    /// Release any held reservation cleanly when transitioning to `Idle`.
    pub fn finish_release_to_idle(&mut self, backend: &mut B, old_out: Option<B::Output>) {
        if let Some(out) = old_out {
            backend.close_output(out);
        }
        self.output_held = false;
        self.release_reservation(backend);
        self.active_device = None;
        self.state = EngineState::Idle;
    }

    /// Execute a full device handoff / reopen:
    /// 1. Close `old_out` (if provided).
    /// 2. Ensure reservation matches `target_device`'s card (reusing if same
    ///    card and still valid, otherwise releasing old card's reservation BEFORE
    ///    acquiring the new card's reservation).
    /// 3. Resolve desired ratio at `graph_rate` and open `target_device`.
    /// 4. On ANY failure, leave no active output and release any held
    ///    reservation, setting `state = EngineState::Error` and `last_error` so
    ///    device A is never silently kept.
    ///
    /// `on_release` is the engine's release hook: it runs with
    /// [`ReleaseKind::HandOver`] and the card's device while a card is
    /// still ours and about to go (device A before a switch to another
    /// device, before A's reservation is released, and the target before
    /// the reservation is dropped after a failed rate resolve or open).
    /// Card-index and reserve failures leave it to the caller
    /// ([`ReleaseKind::Lost`]).
    #[allow(clippy::too_many_arguments)]
    pub fn handoff_and_open(
        &mut self,
        backend: &mut B,
        old_out: Option<B::Output>,
        target_device: &str,
        reserve_device: bool,
        reserve_priority: i32,
        graph_rate: u32,
        quantum: u32,
        target_sink: SinkChoice,
        desired_dsp: DesiredDspConfig,
        on_release: &dyn Fn(ReleaseKind, &str),
    ) -> std::result::Result<OpenedDevice<B::Output>, String> {
        // Before anything opens: a stream starting meanwhile starts a new
        // session, which retries what this open sees refused.
        let session = backend.playback_session();
        let switching_device = self
            .active_device
            .as_deref()
            .is_some_and(|d| d != target_device);
        if switching_device
            && (old_out.is_some() || self.reservation.is_some())
            && let Some(old) = self.active_device.as_deref()
        {
            on_release(ReleaseKind::HandOver, old);
        }
        if let Some(out) = old_out {
            backend.close_output(out);
        }
        self.output_held = false;

        if reserve_device {
            let target_card = match backend.card_index(target_device) {
                Ok(c) => c,
                Err(e) => {
                    self.release_reservation(backend);
                    self.active_device = None;
                    let msg = format!("Invalid device '{target_device}': {e}");
                    self.last_error = Some(msg.clone());
                    self.state = EngineState::Error;
                    return Err(msg);
                }
            };

            let keep_existing = self.reservation.as_ref().is_some_and(|(held_card, res)| {
                *held_card == target_card && !backend.is_release_requested(res)
            });

            if !keep_existing {
                // Release old card reservation BEFORE reserving new card.
                if self.reservation.is_some() {
                    on_release(
                        ReleaseKind::HandOver,
                        self.active_device.as_deref().unwrap_or(target_device),
                    );
                }
                self.release_reservation(backend);
                match backend.reserve(target_device, target_card, reserve_priority) {
                    Ok(res) => {
                        self.reservation = Some((target_card, res));
                    }
                    Err(e) => {
                        self.active_device = None;
                        let msg = format!("ReserveDevice1 failed for {target_device}: {e}");
                        self.last_error = Some(msg.clone());
                        self.state = EngineState::Error;
                        return Err(msg);
                    }
                }
            }
        } else {
            self.release_reservation(backend);
        }

        let (graph_rate, quantum) = match backend.resolve_graph_rate(
            target_device,
            graph_rate,
            quantum,
            target_sink,
            desired_dsp,
        ) {
            Ok(v) => v,
            Err(e) => {
                on_release(ReleaseKind::HandOver, target_device);
                self.release_reservation(backend);
                self.active_device = None;
                let msg = format!("ALSA open/prepare failed for {target_device}: {e}");
                self.last_error = Some(msg.clone());
                self.state = EngineState::Error;
                return Err(msg);
            }
        };
        let ladder = backend.ratio_ladder(desired_dsp, target_sink, graph_rate);
        match backend.open_and_prepare(target_device, graph_rate, &ladder, quantum) {
            Ok(mut opened) => {
                opened.graph_rate = graph_rate;
                opened.quantum = quantum;
                opened.session = session;
                self.active_device = Some(target_device.to_string());
                self.active_graph_rate = graph_rate;
                self.active_ratio = opened.actual_ratio;
                self.active_sink = target_sink;
                self.output_held = true;
                self.last_error = None;
                self.state = EngineState::Ready;
                Ok(opened)
            }
            Err(e) => {
                // Do not sit on a reservation or claim old device A is still open.
                on_release(ReleaseKind::HandOver, target_device);
                self.release_reservation(backend);
                self.active_device = None;
                let msg = format!("ALSA open/prepare failed for {target_device}: {e}");
                self.last_error = Some(msg.clone());
                self.state = EngineState::Error;
                Err(msg)
            }
        }
    }
}
