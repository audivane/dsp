//! Output device identity: cards, pins, reassignment and the device list.

use super::helpers::*;
use super::*;

impl Service {
    // ------------------------------------------------------------ device identity

    pub(super) fn lock_identity(&self) -> MutexGuard<'_, IdentityState> {
        self.identity.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(super) fn scan_cards(&self) -> Vec<CardFacts> {
        let roots = self.lock_identity().roots.clone();
        crate::platform::devices::scan_cards(&roots)
    }

    /// The cards now when `needed`, else none (nothing to look up).
    pub(super) fn cards_if(&self, needed: bool) -> Vec<CardFacts> {
        if needed {
            self.scan_cards()
        } else {
            Vec::new()
        }
    }

    /// After an edit that changed the outputs' devices: find them among
    /// the cards (renaming none normally, since each just took its card's
    /// identity) and say what to pin. `None` when nothing was looked at.
    pub(super) fn reconcile_edit(
        &self,
        old: &EngineConfig,
        next: &mut EngineConfig,
        cards: Vec<CardFacts>,
    ) -> Option<(device_identity::Outcome, Vec<CardFacts>)> {
        if !device_identity::outputs_changed(old, next) {
            return None;
        }
        let outcome = device_identity::reconcile(next, &cards);
        for note in &outcome.notes {
            log::info!("{note}");
        }
        Some((outcome, cards))
    }

    /// [`Self::engine_apply`], with the pins of a reconcile in place first
    /// (the engine checks them when it opens a device); a failure leaves
    /// the pins to the next look at the cards.
    pub(super) fn engine_apply_identified(
        &self,
        cfg: &EngineConfig,
        identity: Option<(device_identity::Outcome, Vec<CardFacts>)>,
        kind: ApplyKind,
    ) -> Result<(), RpcError> {
        let Some((outcome, cards)) = identity else {
            return self.engine_apply(cfg, kind);
        };
        crate::platform::devices::set_pins(outcome.pins);
        let applied = self.engine_apply(cfg, kind);
        let mut state = self.lock_identity();
        if applied.is_ok() {
            state.cards = Some(cards);
            state.unresolved = outcome.unresolved;
        } else {
            state.cards = None;
        }
        applied
    }

    /// One look at the cards (the daemon's device thread, twice a second):
    /// when they changed, find every output's device again and rename the
    /// outputs to the cards that are theirs.
    pub fn identity_tick(&self) {
        let cards = self.scan_cards();
        if self.lock_identity().cards.as_ref() == Some(&cards) {
            return;
        }
        let _mutation = self.lock_mutation();
        let current = self.config();
        let mut next = current.clone();
        let outcome = device_identity::reconcile(&mut next, &cards);
        for note in &outcome.notes {
            log::info!("{note}");
        }
        if next == current {
            crate::platform::devices::set_pins(outcome.pins);
            let mut state = self.lock_identity();
            state.cards = Some(cards);
            state.unresolved = outcome.unresolved;
            return;
        }
        if let Err(e) = config::validate(&next) {
            log::warn!("cannot follow the output devices to their cards: {e}");
            crate::platform::devices::set_pins(outcome.pins);
            let mut state = self.lock_identity();
            state.cards = Some(cards);
            state.unresolved = outcome.unresolved;
            return;
        }
        if let Err(e) =
            self.engine_apply_identified(&next, Some((outcome, cards)), ApplyKind::Internal)
        {
            log::warn!(
                "cannot follow the output devices to their cards: {}",
                e.message
            );
            return;
        }
        {
            let mut guard = self.lock_config();
            *guard = next.clone();
        }
        self.note_config_change();
        let _ = self.persist(&next);
    }

    /// Outputs held closed until the user says which card each is.
    pub fn unresolved_devices(&self) -> Vec<UnresolvedDevice> {
        self.lock_identity().unresolved.clone()
    }

    /// `assign_devices`: set every named output's device at once, each
    /// taking the identity of the card it names now.
    pub(super) fn assign_devices(
        &self,
        assignments: Vec<DeviceAssignment>,
    ) -> Result<(), RpcError> {
        let _mutation = self.lock_mutation();
        let cards = self.scan_cards();
        let current = self.config();
        let mut next = current.clone();
        let mut moved: Vec<(String, String)> = Vec::new();
        for a in &assignments {
            let device = a.device.trim().to_string();
            let Some(identity) = device_identity::identity_of(&cards, &device) else {
                return Err(invalid_params(format!(
                    "{device} is not a connected USB card"
                )));
            };
            if a.output == device_identity::MASTER {
                next.device = device;
                next.device_identity = Some(identity);
            } else {
                let at = current
                    .outputs
                    .followers
                    .iter()
                    .position(|f| f.device == a.output)
                    .ok_or_else(|| invalid_params(format!("{} is not a follower", a.output)))?;
                let f = &mut next.outputs.followers[at];
                moved.push((a.output.clone(), device.clone()));
                f.device = device;
                f.identity = Some(identity);
            }
        }
        // A calibration's parts stay with their followers.
        if let Some(cal) = next.calibration.as_mut() {
            for part in cal.followers.iter_mut().filter(|p| p.removed.is_none()) {
                if let Some((_, new)) = moved.iter().find(|(old, _)| *old == part.device) {
                    part.device = new.clone();
                }
            }
        }
        // The other outputs of those models are looked for again too.
        self.edit_locked(|cfg| *cfg = next, None)?;
        Ok(())
    }

    /// The checks that need the running engine: the device's rates, and
    /// the CPU admission of a new upsampler ([`crate::control::cpu_budget`]). Client
    /// changes only; the config the daemon starts with is never refused.
    pub(super) fn validate_live(
        &self,
        old: &EngineConfig,
        next: &EngineConfig,
    ) -> Result<(), RpcError> {
        self.live_admission(next)
            .validate(self.engine.cpu_rates(), old, next)
    }

    pub(super) fn live_admission(&self, cfg: &EngineConfig) -> LiveAdmission {
        let caps = self.caps_for(cfg);
        let followers = cfg
            .outputs
            .playing()
            .iter()
            .filter(|f| f.enabled)
            .map(|f| self.engine.follower_device_caps(&f.device))
            .collect();
        LiveAdmission {
            caps,
            followers,
            playing_rate: self.playing_rate(),
        }
    }

    /// The device probe viewed for `cfg`'s output pair and formats.
    pub(super) fn caps_for(
        &self,
        cfg: &EngineConfig,
    ) -> Option<audivane_protocol::ipc::DeviceCapabilities> {
        self.engine
            .snapshot()
            .device_caps
            .map(|c| config::caps_view(cfg, &c))
    }

    // ------------------------------------------------------------ devices

    /// ALSA playback devices from `/proc/asound` (nothing is opened).
    pub fn devices(&self) -> Vec<DeviceInfo> {
        let cfg = self.config();
        let mut devices = config::playback_devices();
        config::mark_active(&mut devices, &cfg.device);
        device_identity::annotate(&mut devices, &self.scan_cards());
        devices
    }
}

#[derive(PartialEq)]
pub(super) struct LiveAdmission {
    pub(super) caps: Option<audivane_protocol::ipc::DeviceCapabilities>,
    followers: Vec<Option<Arc<audivane_protocol::ipc::DeviceCapabilities>>>,
    playing_rate: Option<u32>,
}

impl LiveAdmission {
    pub(super) fn validate(
        &self,
        rates: Option<&audivane_dsp_core::upsampling::cpu_bench::KernelRates>,
        old: &EngineConfig,
        next: &EngineConfig,
    ) -> Result<(), RpcError> {
        use crate::control::cpu_budget;
        let caps = self.caps.as_ref();
        config::validate_against_device(next, caps).map_err(invalid_params)?;
        if let Some(rates) = rates {
            cpu_budget::admit(rates, old, next, caps, self.playing_rate).map_err(invalid_params)?;
            for (f, caps) in next
                .outputs
                .playing()
                .iter()
                .filter(|f| f.enabled)
                .zip(&self.followers)
            {
                cpu_budget::admit_follower(rates, old, next, f, caps.as_deref())
                    .map_err(invalid_params)?;
            }
        }
        Ok(())
    }
}
