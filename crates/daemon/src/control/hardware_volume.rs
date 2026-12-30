//! The DACs' hardware levels (`get_hardware_volume`, `set_hardware_volume`):
//! a plain mixer slider per card Audivane plays on (the master and the
//! followers), read and written live on a connection thread, never on the
//! audio thread. Nothing is stored or restored: each card keeps whatever
//! level was last set, as any mixer does.
//!
//! Writes are coalesced per card: one runs at a time, and calls that arrive
//! while it runs wait for it; only the newest of them is written next (a
//! drag sends many). Every reply reads the card back, so it shows the
//! card's step.

use crate::platform::devices::{self, CardFacts};
pub use crate::platform::devices::{MixerChange, MixerError, MixerLevel};
use audivane_protocol::ipc::{DeviceIdentity, EngineConfig, HardwareVolume};
use std::collections::{HashMap, hash_map::RandomState};
use std::hash::BuildHasher;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

/// The cards' mixers, as the controller sees them (a fake in tests).
pub trait HardwareMixer: Send + Sync {
    fn card(&self, device: &str) -> Result<CardFacts, MixerError>;
    fn read(&self, device: &str, card: &CardFacts) -> Result<MixerLevel, MixerError>;
    fn write(&self, device: &str, card: &CardFacts, change: MixerChange) -> Result<(), MixerError>;
}

/// The configured DACs and their real mixers.
pub struct AlsaMixer(pub Arc<Mutex<EngineConfig>>);

/// Only devices that can be open have hardware controls. A write can
/// outlive this snapshot, so the mixer checks membership again below.
pub(super) fn hardware_outputs(cfg: &EngineConfig) -> Vec<String> {
    std::iter::once(cfg.device.clone())
        .chain(cfg.outputs.playing().iter().map(|f| f.device.clone()))
        .collect()
}

fn output_identity<'a>(
    cfg: &'a EngineConfig,
    device: &str,
) -> Result<Option<&'a DeviceIdentity>, MixerError> {
    if device == cfg.device {
        return Ok(cfg.device_identity.as_ref());
    }
    cfg.outputs
        .playing()
        .iter()
        .find(|f| f.device == device)
        .map(|f| f.identity.as_ref())
        .ok_or(MixerError::NotAnOutput)
}

impl HardwareMixer for AlsaMixer {
    fn card(&self, device: &str) -> Result<CardFacts, MixerError> {
        let identity = {
            let cfg = self.0.lock().unwrap_or_else(|e| e.into_inner());
            output_identity(&cfg, device)?.cloned()
        };
        devices::mixer_card(device, identity.as_ref())
    }
    fn read(&self, device: &str, card: &CardFacts) -> Result<MixerLevel, MixerError> {
        devices::hardware_volume(device, card, || self.card(device).as_ref() == Ok(card))
    }
    fn write(&self, device: &str, card: &CardFacts, change: MixerChange) -> Result<(), MixerError> {
        devices::set_hardware_volume(device, card, change, || {
            self.card(device).as_ref() == Ok(card)
        })
    }
}

/// How long a call waits for the write before it, at most. A mixer write
/// takes milliseconds; past this the call returns a timeout.
const WAIT_LIMIT: Duration = Duration::from_secs(2);

/// One card's writes.
#[derive(Default)]
struct Writes {
    /// The newest level asked for and not yet taken by the writer.
    pending: Option<(String, MixerChange)>,
    /// A write is running.
    writing: bool,
    /// Change actually applied, with its readback or error.
    result: Option<(MixerChange, Result<MixerLevel, MixerError>)>,
}

#[derive(Default)]
struct Card {
    writes: Mutex<Writes>,
    cv: Condvar,
}

pub struct HardwareVolumeControl {
    mixer: Arc<dyn HardwareMixer>,
    cards: Mutex<HashMap<CardFacts, Arc<Card>>>,
    token_key: RandomState,
}

/// The outputs grouped by card, in the order given (the master first):
/// each group's first output addresses it.
fn group_by_card(
    mixer: &dyn HardwareMixer,
    outputs: &[String],
) -> Vec<(Result<CardFacts, MixerError>, Vec<String>)> {
    let mut groups: Vec<(Result<CardFacts, MixerError>, Vec<String>)> = Vec::new();
    for out in outputs {
        let card = mixer.card(out);
        let same_card = card
            .as_ref()
            .ok()
            .and_then(|card| groups.iter_mut().find(|(key, _)| key.as_ref() == Ok(card)));
        match same_card {
            Some((_, group)) if !group.contains(out) => group.push(out.clone()),
            Some(_) => {}
            None => groups.push((card, vec![out.clone()])),
        }
    }
    groups
}

impl HardwareVolumeControl {
    pub fn new(mixer: Arc<dyn HardwareMixer>) -> Self {
        Self {
            mixer,
            cards: Mutex::new(HashMap::new()),
            token_key: RandomState::new(),
        }
    }

    fn token(&self, card: &CardFacts) -> String {
        format!("{:016x}", self.token_key.hash_one(card))
    }

    /// Each card's level now, one entry per card of `outputs` (the master
    /// first, then the followers).
    pub fn get_all(&self, outputs: &[String]) -> Vec<HardwareVolume> {
        group_by_card(&*self.mixer, outputs)
            .into_iter()
            .map(|(card, group)| match card {
                Ok(card) => status(
                    &group,
                    Some(self.token(&card)),
                    self.mixer.read(&group[0], &card),
                ),
                Err(error) => status(&group, None, Err(error)),
            })
            .collect()
    }

    /// Change the card of `device`, one of `outputs`, and then read it
    /// back. All calls in a coalesced batch receive the last write's result.
    pub fn set(
        &self,
        outputs: &[String],
        device: &str,
        card_token: &str,
        change: MixerChange,
    ) -> Result<HardwareVolume, MixerError> {
        let (key, group) = group_by_card(&*self.mixer, outputs)
            .into_iter()
            .find(|(_, g)| g.iter().any(|o| o == device))
            .ok_or(MixerError::NotAnOutput)?;
        let key = key?;
        if self.token(&key) != card_token {
            return Err(MixerError::CardChanged);
        }
        let card = Arc::clone(
            self.cards
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .entry(key.clone())
                .or_default(),
        );
        let reply = |(last, result): (MixerChange, Result<MixerLevel, MixerError>)| {
            result.map(|level| HardwareVolume {
                superseded: last != change,
                ..status(&group, Some(card_token.to_owned()), Ok(level))
            })
        };
        let mut w = card.writes.lock().unwrap_or_else(|e| e.into_inner());
        w.pending = Some((device.to_string(), change));
        if w.writing {
            let (w, timeout) = card
                .cv
                .wait_timeout_while(w, WAIT_LIMIT, |w| w.writing)
                .unwrap_or_else(|e| e.into_inner());
            if timeout.timed_out() && w.writing {
                return Err(MixerError::Failed("The mixer write timed out.".into()));
            }
            return reply(w.result.clone().expect("the writer records its result"));
        }
        w.writing = true;
        let mut result;
        loop {
            let (dev, change) = w
                .pending
                .take()
                .expect("the batch starts with a pending write");
            drop(w);
            let written = self.mixer.write(&dev, &key, change);
            w = card.writes.lock().unwrap_or_else(|e| e.into_inner());
            if w.pending.is_some() {
                continue;
            }
            drop(w);
            result = (change, written.and_then(|()| self.mixer.read(&dev, &key)));
            w = card.writes.lock().unwrap_or_else(|e| e.into_inner());
            if w.pending.is_none() {
                break;
            }
        }
        w.result = Some(result.clone());
        w.writing = false;
        card.cv.notify_all();
        reply(result)
    }
}

/// The reply for a card, read on the first of `outputs`.
fn status(
    outputs: &[String],
    card_token: Option<String>,
    read: Result<MixerLevel, MixerError>,
) -> HardwareVolume {
    let device = outputs.first().cloned().unwrap_or_default();
    let base = HardwareVolume {
        device: device.clone(),
        outputs: outputs.to_vec(),
        card_token,
        ..HardwareVolume::default()
    };
    match read {
        Ok(l) => HardwareVolume {
            available: true,
            control: Some(l.control),
            level_db: Some(l.level_db),
            min_db: Some(l.min_db),
            max_db: Some(l.max_db),
            ..base
        },
        Err(e) => HardwareVolume {
            reason: Some(reason(&device, &e)),
            ..base
        },
    }
}

/// One plain line for the settings page.
pub fn reason(device: &str, e: &MixerError) -> String {
    match e {
        MixerError::NoControl => "This DAC has no volume control Audivane can set.".into(),
        MixerError::NotACard if device.is_empty() => "No output device is set.".into(),
        MixerError::NotACard => "This output has no hardware mixer.".into(),
        MixerError::CardChanged => {
            "This output's DAC changed. Read its current mixer level before adjusting it.".into()
        }
        MixerError::NotAnOutput => format!("{device:?} is not one of Audivane's outputs."),
        MixerError::Absent => "The DAC is not connected.".into(),
        MixerError::Unresolved => {
            "Audivane cannot identify this DAC. Assign the output to its device.".into()
        }
        MixerError::Failed(e) => format!("Could not reach the DAC's mixer: {e}"),
    }
}
