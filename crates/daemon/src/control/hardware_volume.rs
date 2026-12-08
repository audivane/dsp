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

pub use crate::platform::devices::{MixerError, MixerLevel};
use audivane_protocol::ipc::HardwareVolume;
use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

/// The cards' mixers, as the controller sees them (a fake in tests).
pub trait HardwareMixer: Send + Sync {
    /// What identifies the card of `device` (outputs on one card share
    /// one mixer); `None` when it cannot be told.
    fn card(&self, device: &str) -> Option<String>;
    fn read(&self, device: &str) -> Result<MixerLevel, MixerError>;
    /// Set the level, rounded down to a card step, never a mute step.
    fn write(&self, device: &str, level_db: f64) -> Result<(), MixerError>;
}

/// The real mixers ([`crate::platform::devices`]).
pub struct AlsaMixer;

impl HardwareMixer for AlsaMixer {
    fn card(&self, device: &str) -> Option<String> {
        crate::platform::devices::mixer_card(device)
    }
    fn read(&self, device: &str) -> Result<MixerLevel, MixerError> {
        crate::platform::devices::hardware_volume(device)
    }
    fn write(&self, device: &str, level_db: f64) -> Result<(), MixerError> {
        crate::platform::devices::set_hardware_volume(device, level_db)
    }
}

/// How long a call waits for the write before it, at most. A mixer write
/// takes milliseconds; past this the call answers with what the card holds.
const WAIT_LIMIT: Duration = Duration::from_secs(2);

/// One card's writes.
#[derive(Default)]
struct Writes {
    /// The newest level asked for and not yet taken by the writer.
    pending: Option<(String, f64)>,
    /// A write is running.
    writing: bool,
    /// Calls accepted so far; each takes the next number.
    asked: u64,
    /// Calls covered by a finished write, and that write's error.
    done: u64,
    error: Option<MixerError>,
}

#[derive(Default)]
struct Card {
    writes: Mutex<Writes>,
    cv: Condvar,
}

pub struct HardwareVolumeControl {
    mixer: Arc<dyn HardwareMixer>,
    cards: Mutex<HashMap<String, Arc<Card>>>,
}

/// The outputs grouped by card, in the order given (the master first):
/// each group's first output addresses it.
fn group_by_card(mixer: &dyn HardwareMixer, outputs: &[String]) -> Vec<(String, Vec<String>)> {
    let mut groups: Vec<(String, Vec<String>)> = Vec::new();
    for out in outputs {
        // Unknown card: its own group, keyed by the device.
        let key = mixer.card(out).unwrap_or_else(|| format!("device:{out}"));
        match groups.iter_mut().find(|(k, _)| *k == key) {
            Some((_, g)) => {
                if !g.contains(out) {
                    g.push(out.clone());
                }
            }
            None => groups.push((key, vec![out.clone()])),
        }
    }
    groups
}

impl HardwareVolumeControl {
    pub fn new(mixer: Arc<dyn HardwareMixer>) -> Self {
        Self {
            mixer,
            cards: Mutex::new(HashMap::new()),
        }
    }

    /// Each card's level now, one entry per card of `outputs` (the master
    /// first, then the followers).
    pub fn get_all(&self, outputs: &[String]) -> Vec<HardwareVolume> {
        group_by_card(&*self.mixer, outputs)
            .into_iter()
            .map(|(_, group)| status(&group, self.mixer.read(&group[0])))
            .collect()
    }

    /// Write `level_db` to the card of `device`, one of `outputs` (coalesced
    /// with the calls around it), then read it back. `Err` when the write
    /// failed.
    pub fn set(
        &self,
        outputs: &[String],
        device: &str,
        level_db: f64,
    ) -> Result<HardwareVolume, MixerError> {
        let (key, group) = group_by_card(&*self.mixer, outputs)
            .into_iter()
            .find(|(_, g)| g.iter().any(|o| o == device))
            .ok_or(MixerError::NotAnOutput)?;
        let card = Arc::clone(
            self.cards
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .entry(key)
                .or_default(),
        );
        let read = || status(&group, self.mixer.read(&group[0]));
        let mut w = card.writes.lock().unwrap_or_else(|e| e.into_inner());
        w.asked += 1;
        let mine = w.asked;
        w.pending = Some((group[0].clone(), level_db));
        if w.writing {
            // The writer takes ours (or a newer one) next.
            let (w, _) = card
                .cv
                .wait_timeout_while(w, WAIT_LIMIT, |w| w.done < mine)
                .unwrap_or_else(|e| e.into_inner());
            if w.done >= mine
                && let Some(e) = w.error.clone()
            {
                return Err(e);
            }
            drop(w);
            return Ok(read());
        }
        w.writing = true;
        let mut result = Ok(());
        while let Some((dev, db)) = w.pending.take() {
            let covers = w.asked;
            drop(w);
            let r = self.mixer.write(&dev, db);
            w = card.writes.lock().unwrap_or_else(|e| e.into_inner());
            w.done = covers;
            w.error = r.clone().err();
            result = r;
            card.cv.notify_all();
        }
        w.writing = false;
        drop(w);
        // The last write is the one that answers for this call too.
        result.map(|()| read())
    }
}

/// The reply for a card, read on the first of `outputs`.
pub fn status(outputs: &[String], read: Result<MixerLevel, MixerError>) -> HardwareVolume {
    let device = outputs.first().cloned().unwrap_or_default();
    let base = HardwareVolume {
        device: device.clone(),
        outputs: outputs.to_vec(),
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
        MixerError::NotAnOutput => format!("{device:?} is not one of Audivane's outputs."),
        MixerError::Absent => "The DAC is not connected.".into(),
        MixerError::Failed(e) => format!("Could not reach the DAC's mixer: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;

    /// `-60..=0` dB cards in 0.5 dB steps, keyed by the `CARD=` part of
    /// the device. Writes round down to a step; `gate`, when set, holds
    /// each write until the test lets it go.
    struct FakeMixer {
        levels: Mutex<HashMap<String, f64>>,
        writes: Mutex<Vec<(String, f64)>>,
        gate: Option<Mutex<mpsc::Receiver<()>>>,
        entered: AtomicUsize,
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
                no_control: Vec::new(),
            }
        }
    }

    fn card_of(device: &str) -> Option<String> {
        let rest = device.strip_prefix("hw:CARD=")?;
        Some(rest.split(',').next()?.to_string())
    }

    impl HardwareMixer for FakeMixer {
        fn card(&self, device: &str) -> Option<String> {
            card_of(device)
        }
        fn read(&self, device: &str) -> Result<MixerLevel, MixerError> {
            let card = card_of(device).ok_or(MixerError::NotACard)?;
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
        fn write(&self, device: &str, level_db: f64) -> Result<(), MixerError> {
            let card = card_of(device).ok_or(MixerError::NotACard)?;
            if self.no_control.contains(&card.as_str()) {
                return Err(MixerError::NoControl);
            }
            self.entered.fetch_add(1, Ordering::SeqCst);
            if let Some(gate) = &self.gate {
                gate.lock().unwrap().recv().unwrap();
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
        let v = hw.set(&outs, MASTER, -20.3).unwrap();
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

        let v = hw.set(&outs, FOLLOWER, -12.0).unwrap();
        assert_eq!((v.device.as_str(), v.level_db), (FOLLOWER, Some(-12.0)));
        let all = hw.get_all(&outs);
        assert_eq!(
            all[0].level_db,
            Some(-30.0),
            "the master's card is untouched"
        );
        assert_eq!(all[1].level_db, Some(-12.0));

        // The second output on the master's card addresses that card.
        let v = hw.set(&outs, "hw:CARD=USB,DEV=1", -6.0).unwrap();
        assert_eq!((v.device.as_str(), v.level_db), (MASTER, Some(-6.0)));
        assert_eq!(
            *fake.writes.lock().unwrap(),
            vec![(FOLLOWER.to_string(), -12.0), (MASTER.to_string(), -6.0)]
        );
    }

    #[test]
    fn a_device_that_is_not_an_output_is_refused() {
        let fake = Arc::new(FakeMixer::new(None));
        let hw = HardwareVolumeControl::new(fake.clone());
        assert_eq!(
            hw.set(&outputs(&[MASTER]), FOLLOWER, -10.0),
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
        assert_eq!(hw.set(&outs, FOLLOWER, -10.0), Err(MixerError::NoControl));
        assert_eq!(
            status(&outputs(&[""]), Err(MixerError::NotACard))
                .reason
                .as_deref(),
            Some("No output device is set.")
        );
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
        let spawn = |db: f64| {
            let hw = Arc::clone(&hw);
            let outs = outs.clone();
            std::thread::spawn(move || hw.set(&outs, MASTER, db).unwrap())
        };
        let asked = || {
            let cards = hw.cards.lock().unwrap();
            cards
                .values()
                .next()
                .map_or(0, |c| c.writes.lock().unwrap().asked)
        };
        let first = spawn(-40.0);
        while fake.entered.load(Ordering::SeqCst) < 1 {
            std::thread::yield_now();
        }
        let mut later = Vec::new();
        for db in [-35.0, -30.0, -25.0] {
            later.push(spawn(db));
            // Each is queued before the next one starts.
            while asked() < later.len() as u64 + 1 {
                std::thread::yield_now();
            }
        }
        tx.send(()).unwrap(); // the first write finishes
        while fake.entered.load(Ordering::SeqCst) < 2 {
            std::thread::yield_now();
        }
        tx.send(()).unwrap(); // the coalesced one finishes
        let first = first.join().unwrap();
        let later: Vec<_> = later.into_iter().map(|t| t.join().unwrap()).collect();
        let written: Vec<f64> = fake.writes.lock().unwrap().iter().map(|w| w.1).collect();
        assert_eq!(written, vec![-40.0, -25.0]);
        assert_eq!(first.level_db, Some(-25.0));
        for v in later {
            assert_eq!(v.level_db, Some(-25.0));
        }
    }
}
