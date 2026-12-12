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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::mpsc;

    /// `-60..=0` dB cards in 0.5 dB steps, keyed by the `CARD=` part of
    /// the device. Writes round down to a step; `gate`, when set, holds
    /// each write until the test lets it go.
    struct FakeMixer {
        levels: Mutex<HashMap<String, f64>>,
        writes: Mutex<Vec<(String, f64)>>,
        gate: Option<Mutex<mpsc::Receiver<()>>>,
        entered: AtomicUsize,
        held: AtomicBool,
        swapped: AtomicBool,
        /// Cards without a usable volume element.
        no_control: Vec<&'static str>,
    }

    impl FakeMixer {
        fn new(gate: Option<mpsc::Receiver<()>>) -> Self {
            Self {
                levels: Mutex::new(HashMap::new()),
                writes: Mutex::new(Vec::new()),
                gate: gate.map(Mutex::new),
                entered: AtomicUsize::new(0),
                held: AtomicBool::new(false),
                swapped: AtomicBool::new(false),
                no_control: Vec::new(),
            }
        }
    }

    fn card_of(device: &str) -> Option<String> {
        let rest = device.strip_prefix("hw:CARD=")?;
        Some(rest.split(',').next()?.to_string())
    }

    impl HardwareMixer for FakeMixer {
        fn card(&self, device: &str) -> Result<CardFacts, MixerError> {
            if self.held.load(Ordering::Acquire) {
                return Err(MixerError::Unresolved);
            }
            let id = card_of(device).ok_or(MixerError::NotACard)?;
            let first = (id == "USB") ^ self.swapped.load(Ordering::Acquire);
            Ok(CardFacts {
                index: 0,
                id,
                usb_id: None,
                serial: Some(if first { "first" } else { "second" }.into()),
                port: None,
            })
        }
        fn read(&self, device: &str, expected: &CardFacts) -> Result<MixerLevel, MixerError> {
            let card = self.card(device)?;
            if &card != expected {
                return Err(MixerError::Unresolved);
            }
            let card = card.id;
            if self.no_control.contains(&card.as_str()) {
                return Err(MixerError::NoControl);
            }
            Ok(MixerLevel {
                control: "PCM".into(),
                level_db: *self.levels.lock().unwrap().get(&card).unwrap_or(&-30.0),
                min_db: -60.0,
                max_db: 0.0,
            })
        }
        fn write(
            &self,
            device: &str,
            expected: &CardFacts,
            change: MixerChange,
        ) -> Result<(), MixerError> {
            let card = self.card(device)?;
            if &card != expected {
                return Err(MixerError::Unresolved);
            }
            let card = card.id;
            let MixerChange::Level(level_db) = change else {
                unreachable!("fake mixer tests use absolute volume changes");
            };
            if self.no_control.contains(&card.as_str()) {
                return Err(MixerError::NoControl);
            }
            self.entered.fetch_add(1, Ordering::SeqCst);
            if let Some(gate) = &self.gate {
                gate.lock().unwrap().recv_timeout(WAIT_LIMIT).unwrap();
            }
            self.writes
                .lock()
                .unwrap()
                .push((device.to_string(), level_db));
            let stepped = (level_db.clamp(-60.0, 0.0) * 2.0).floor() / 2.0;
            self.levels.lock().unwrap().insert(card, stepped);
            Ok(())
        }
    }

    const MASTER: &str = "hw:CARD=USB,DEV=0";
    const FOLLOWER: &str = "hw:CARD=Pro,DEV=0";

    fn outputs(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn a_write_reads_back_the_cards_step() {
        let hw = HardwareVolumeControl::new(Arc::new(FakeMixer::new(None)));
        let outs = outputs(&[MASTER]);
        let all = hw.get_all(&outs);
        assert_eq!(all.len(), 1);
        let v = &all[0];
        assert!(v.available);
        assert_eq!(v.device, MASTER);
        assert_eq!(v.level_db, Some(-30.0));
        assert_eq!((v.min_db, v.max_db), (Some(-60.0), Some(0.0)));
        assert_eq!(v.control.as_deref(), Some("PCM"));
        let v = hw
            .set(
                &outs,
                MASTER,
                v.card_token.as_deref().unwrap(),
                MixerChange::Level(-20.3),
            )
            .unwrap();
        assert_eq!(v.level_db, Some(-20.5), "rounded down, never up");
    }

    /// Each DAC is its own slider and a write reaches only its card;
    /// two outputs on one card share one entry.
    #[test]
    fn one_entry_per_card_and_writes_stay_on_their_card() {
        let fake = Arc::new(FakeMixer::new(None));
        let hw = HardwareVolumeControl::new(fake.clone());
        let outs = outputs(&[MASTER, FOLLOWER, "hw:CARD=USB,DEV=1"]);
        let all = hw.get_all(&outs);
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].outputs, outputs(&[MASTER, "hw:CARD=USB,DEV=1"]));
        assert_eq!(all[1].outputs, outputs(&[FOLLOWER]));

        let v = hw
            .set(
                &outs,
                FOLLOWER,
                all[1].card_token.as_deref().unwrap(),
                MixerChange::Level(-12.0),
            )
            .unwrap();
        assert_eq!((v.device.as_str(), v.level_db), (FOLLOWER, Some(-12.0)));
        let all = hw.get_all(&outs);
        assert_eq!(
            all[0].level_db,
            Some(-30.0),
            "the master's card is untouched"
        );
        assert_eq!(all[1].level_db, Some(-12.0));

        // The second output on the master's card addresses that card.
        let v = hw
            .set(
                &outs,
                "hw:CARD=USB,DEV=1",
                all[0].card_token.as_deref().unwrap(),
                MixerChange::Level(-6.0),
            )
            .unwrap();
        assert_eq!((v.device.as_str(), v.level_db), (MASTER, Some(-6.0)));
        assert_eq!(
            *fake.writes.lock().unwrap(),
            vec![
                (FOLLOWER.to_string(), -12.0),
                ("hw:CARD=USB,DEV=1".to_string(), -6.0)
            ]
        );
    }

    #[test]
    fn a_write_with_the_previous_cards_token_is_refused() {
        let fake = Arc::new(FakeMixer::new(None));
        let hw = HardwareVolumeControl::new(fake.clone());
        let outs = outputs(&[MASTER, FOLLOWER]);
        let old = hw.get_all(&outs);
        fake.swapped.store(true, Ordering::Release);
        let reassigned = hw.get_all(&outs);
        for (before, now) in old.iter().zip(reassigned) {
            assert_eq!(before.device, now.device);
            assert_ne!(before.card_token, now.card_token);
            assert_eq!(
                hw.set(
                    &outs,
                    &before.device,
                    before.card_token.as_deref().unwrap(),
                    MixerChange::Level(-10.0)
                ),
                Err(MixerError::CardChanged)
            );
        }
        assert!(fake.writes.lock().unwrap().is_empty());
    }

    #[test]
    fn parking_removes_the_mixer_and_invalidates_a_previous_selection() {
        let mut cfg = EngineConfig {
            device: MASTER.into(),
            ..Default::default()
        };
        cfg.outputs
            .followers
            .push(audivane_protocol::ipc::FollowerConfig::new(FOLLOWER));
        let fake = Arc::new(FakeMixer::new(None));
        let hw = HardwareVolumeControl::new(fake.clone());
        let token = hw
            .get_all(&hardware_outputs(&cfg))
            .remove(1)
            .card_token
            .unwrap();
        assert!(output_identity(&cfg, FOLLOWER).is_ok());

        cfg.outputs.max_followers = 0;
        let live = hardware_outputs(&cfg);
        assert_eq!(live, outputs(&[MASTER]));
        assert_eq!(hw.get_all(&live).len(), 1);
        assert_eq!(
            hw.set(&live, FOLLOWER, &token, MixerChange::Level(-10.0)),
            Err(MixerError::NotAnOutput)
        );
        assert!(fake.writes.lock().unwrap().is_empty());
        assert_eq!(
            output_identity(&cfg, FOLLOWER),
            Err(MixerError::NotAnOutput)
        );
    }

    #[test]
    fn a_device_that_is_not_an_output_is_refused() {
        let fake = Arc::new(FakeMixer::new(None));
        let hw = HardwareVolumeControl::new(fake.clone());
        assert_eq!(
            hw.set(&outputs(&[MASTER]), FOLLOWER, "", MixerChange::Level(-10.0)),
            Err(MixerError::NotAnOutput)
        );
        assert!(fake.writes.lock().unwrap().is_empty());
    }

    #[test]
    fn a_card_without_a_control_is_unavailable() {
        let mut fake = FakeMixer::new(None);
        fake.no_control.push("Pro");
        let hw = HardwareVolumeControl::new(Arc::new(fake));
        let outs = outputs(&[MASTER, FOLLOWER]);
        let all = hw.get_all(&outs);
        assert!(all[0].available);
        let v = &all[1];
        assert!(!v.available);
        assert_eq!(v.level_db, None);
        assert_eq!(
            v.reason.as_deref(),
            Some("This DAC has no volume control Audivane can set.")
        );
        assert_eq!(
            hw.set(
                &outs,
                FOLLOWER,
                v.card_token.as_deref().unwrap(),
                MixerChange::Level(-10.0)
            ),
            Err(MixerError::NoControl)
        );
        assert_eq!(
            status(&outputs(&[""]), None, Err(MixerError::NotACard))
                .reason
                .as_deref(),
            Some("No output device is set.")
        );
    }

    fn wait_for(mut ready: impl FnMut() -> bool) {
        let deadline = std::time::Instant::now() + WAIT_LIMIT;
        while !ready() {
            assert!(std::time::Instant::now() < deadline, "mixer test timed out");
            std::thread::yield_now();
        }
    }

    fn waiting(control: &HardwareVolumeControl) -> Option<MixerChange> {
        let cards = control.cards.lock().unwrap();
        cards.values().next().and_then(|c| {
            c.writes
                .lock()
                .unwrap()
                .pending
                .as_ref()
                .map(|(_, change)| *change)
        })
    }

    #[test]
    fn a_queued_write_rechecks_an_output_that_became_unresolved() {
        let (tx, rx) = mpsc::channel();
        let fake = Arc::new(FakeMixer::new(Some(rx)));
        let hw = Arc::new(HardwareVolumeControl::new(fake.clone()));
        let outs = outputs(&[MASTER]);
        let token = hw.get_all(&outs).remove(0).card_token.unwrap();
        let spawn = |db| {
            let hw = Arc::clone(&hw);
            let outs = outs.clone();
            let token = token.clone();
            std::thread::spawn(move || hw.set(&outs, MASTER, &token, MixerChange::Level(db)))
        };
        let first = spawn(-40.0);
        wait_for(|| fake.entered.load(Ordering::SeqCst) == 1);
        let next = spawn(-20.0);
        wait_for(|| waiting(&hw) == Some(MixerChange::Level(-20.0)));
        fake.held.store(true, Ordering::Release);
        tx.send(()).unwrap();
        assert_eq!(first.join().unwrap(), Err(MixerError::Unresolved));
        assert_eq!(next.join().unwrap(), Err(MixerError::Unresolved));
        assert_eq!(fake.writes.lock().unwrap().len(), 1);
        let level = hw.get_all(&outputs(&[MASTER])).remove(0);
        assert!(!level.available);
        assert!(level.reason.unwrap().contains("cannot identify"));
    }

    /// While one write runs, three more calls arrive: only the newest is
    /// written next, the ones in between never reach the card, and every
    /// call answers with the level the card ends at.
    #[test]
    fn calls_during_a_write_coalesce_to_the_newest() {
        let (tx, rx) = mpsc::channel();
        let fake = Arc::new(FakeMixer::new(Some(rx)));
        let hw = Arc::new(HardwareVolumeControl::new(fake.clone()));
        let outs = outputs(&[MASTER]);
        let token = hw.get_all(&outs).remove(0).card_token.unwrap();
        let spawn = |db: f64| {
            let hw = Arc::clone(&hw);
            let outs = outs.clone();
            let token = token.clone();
            std::thread::spawn(move || {
                hw.set(&outs, MASTER, &token, MixerChange::Level(db))
                    .unwrap()
            })
        };
        let first = spawn(-40.0);
        wait_for(|| fake.entered.load(Ordering::SeqCst) == 1);
        let mut later = Vec::new();
        for db in [-35.0, -30.0, -25.0] {
            later.push(spawn(db));
            // Each is queued before the next one starts.
            wait_for(|| waiting(&hw) == Some(MixerChange::Level(db)));
        }
        tx.send(()).unwrap(); // the first write finishes
        wait_for(|| fake.entered.load(Ordering::SeqCst) == 2);
        tx.send(()).unwrap(); // the coalesced one finishes
        let first = first.join().unwrap();
        let later: Vec<_> = later.into_iter().map(|t| t.join().unwrap()).collect();
        let written: Vec<f64> = fake.writes.lock().unwrap().iter().map(|w| w.1).collect();
        assert_eq!(written, vec![-40.0, -25.0]);
        assert_eq!(first.level_db, Some(-25.0));
        assert!(first.superseded);
        for (index, v) in later.into_iter().enumerate() {
            assert_eq!(v.level_db, Some(-25.0));
            assert_eq!(v.superseded, index != 2);
        }
    }
}
