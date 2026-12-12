//! The accepted output identity checked at measurement arming.

use super::MeasureJob;
use audivane_protocol::ipc::{EngineConfig, OutputChannels};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};

#[derive(Clone, Copy, Debug)]
pub(crate) enum RevisionChange {
    Bundle = 1,
    Gain = 2,
    Enable = 3,
    Selection = 4,
    Device = 5,
}

impl RevisionChange {
    pub(crate) fn between(old: &EngineConfig, new: &EngineConfig) -> Option<Self> {
        if old.calibration != new.calibration {
            if let (Some(old), Some(new)) = (&old.calibration, &new.calibration)
                && old.path == new.path
            {
                if old.enabled != new.enabled {
                    return Some(Self::Enable);
                }
                let master = |c: &audivane_protocol::ipc::CalibrationConfig| {
                    c.master.as_ref().map(|item| item.gain_db)
                };
                if master(old) != master(new)
                    || !old
                        .followers
                        .iter()
                        .map(|f| f.item.gain_db)
                        .eq(new.followers.iter().map(|f| f.item.gain_db))
                {
                    return Some(Self::Gain);
                }
            }
            return Some(Self::Bundle);
        }
        if old.device != new.device {
            return Some(Self::Device);
        }
        if old.ab.as_ref().and_then(|ab| ab.calibration_b.as_ref())
            != new.ab.as_ref().and_then(|ab| ab.calibration_b.as_ref())
            || old.ab.is_some() != new.ab.is_some()
        {
            return Some(Self::Selection);
        }
        None
    }
}

/// Even values are stable. An edit writes the next odd value before it
/// can publish any audio changes and finishes at the following even value.
#[derive(Debug, Default)]
pub(crate) struct Revision {
    epoch: AtomicU64,
    reason: AtomicU8,
    /// The last explicit reload's build generation. Ordinary edits can
    /// advance the config generation without building a master chain.
    main_generation: AtomicU64,
    /// Only the control thread upgrades this reference, under the builder lock.
    output_pair_job: Mutex<Weak<MeasureJob>>,
}

impl Revision {
    pub(crate) fn track_output_pairs(&self, job: Option<&Arc<MeasureJob>>) {
        *self.output_pair_job.lock().unwrap() = job
            .filter(|job| job.output_pairs.is_some())
            .map_or_else(Weak::new, Arc::downgrade);
    }

    pub(crate) fn begin_output_pair_edit(&self, cfg: &EngineConfig) -> Option<OutputPairEdit> {
        let job = self.output_pair_job.lock().unwrap().upgrade()?;
        let pairs = job.output_pairs.as_ref()?;
        let before = job.accepted_output_pairs();
        let after = if pairs
            .check_config(cfg, job.master_device.as_deref())
            .is_ok()
        {
            OutputPairState::Matching
        } else {
            OutputPairState::Mismatch
        };
        if after == before {
            return None;
        }
        job.set_accepted_output_pairs(OutputPairState::Waiting);
        Some(OutputPairEdit {
            job,
            outcome: before,
            after,
        })
    }

    pub(crate) fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::Acquire)
    }

    pub(crate) fn begin(&self) -> u64 {
        self.epoch.fetch_add(1, Ordering::AcqRel)
    }

    pub(crate) fn end(&self, before: u64, change: Option<RevisionChange>) {
        if let Some(reason) = change {
            self.reason.store(reason as u8, Ordering::Relaxed);
        }
        self.epoch
            .store(before + u64::from(change.is_some()) * 2, Ordering::Release);
    }

    pub(crate) fn require_main_generation(&self, generation: u64) {
        self.main_generation.store(generation, Ordering::Release);
    }

    pub(super) fn required_main_generation(&self) -> u64 {
        self.main_generation.load(Ordering::Acquire)
    }

    pub(crate) fn change_message(&self, want: u64) -> &'static str {
        if self.epoch() != want.saturating_add(2) {
            return "the calibration revision changed";
        }
        match self.reason.load(Ordering::Relaxed) {
            1 => "the calibration bundle changed",
            2 => "the calibration gain changed",
            3 => "the calibration was enabled or disabled",
            4 => "the calibration selection changed",
            5 => "the main device changed",
            _ => "the calibration revision changed",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum OutputPairState {
    Waiting,
    Matching,
    Mismatch,
}

impl OutputPairState {
    pub(super) fn load(state: &AtomicU8) -> Self {
        Self::from_bits(state.load(Ordering::Acquire))
    }

    pub(super) fn from_bits(bits: u8) -> Self {
        match bits {
            0 => Self::Waiting,
            1 => Self::Matching,
            _ => Self::Mismatch,
        }
    }

    pub(super) fn store(self, state: &AtomicU8) {
        state.store(self as u8, Ordering::Release);
    }
}

/// The physical destination required for each routed output. Control checks the
/// accepted configuration. The audio threads check the mapping of their own PCM.
#[derive(Debug)]
pub(crate) struct OutputPairGuard {
    pub(super) master: Option<(String, OutputChannels)>,
    pub(super) followers: BTreeMap<String, OutputChannels>,
}

impl OutputPairGuard {
    pub(crate) fn has_master(&self) -> bool {
        self.master.is_some()
    }

    pub(crate) fn new(
        master: Option<(String, OutputChannels)>,
        followers: BTreeMap<String, OutputChannels>,
    ) -> Self {
        Self { master, followers }
    }

    pub(crate) fn check_config(
        &self,
        cfg: &EngineConfig,
        master_selector: Option<&str>,
    ) -> Result<(), String> {
        let check = |name: &str, expected, actual: OutputChannels| {
            if expected == actual {
                Ok(())
            } else {
                Err(format!(
                    "{name}: confirmed physical output pair {expected}, configured pair {actual}"
                ))
            }
        };
        if let Some((name, pair)) = &self.master {
            if master_selector != Some(cfg.device.as_str()) {
                return Err(format!(
                    "the confirmed main output {name} changed to {}",
                    cfg.device
                ));
            }
            check(
                name,
                *pair,
                cfg.output_channels.unwrap_or(OutputChannels::DEFAULT),
            )?;
        }
        for (name, pair) in &self.followers {
            let output = cfg
                .outputs
                .playing()
                .iter()
                .find(|f| f.device == *name)
                .ok_or_else(|| {
                    format!("the confirmed output {name} is no longer an active follower")
                })?;
            check(
                name,
                *pair,
                output.output_channels.unwrap_or(OutputChannels::DEFAULT),
            )?;
        }
        Ok(())
    }
}

/// Settle the routing check when an edit commits or roll it back on error.
pub(crate) struct OutputPairEdit {
    job: Arc<MeasureJob>,
    outcome: OutputPairState,
    after: OutputPairState,
}

impl OutputPairEdit {
    pub(crate) fn accept(mut self) {
        self.outcome = self.after;
    }
}

impl Drop for OutputPairEdit {
    fn drop(&mut self) {
        self.job.set_accepted_output_pairs(self.outcome);
    }
}

#[derive(Debug)]
pub(crate) struct ArmGuard {
    pub(crate) epoch: u64,
    pub(crate) revision: Arc<Revision>,
    pub(crate) pending_main_swap: Arc<AtomicBool>,
    pub(crate) calibration: bool,
}

impl ArmGuard {
    /// An in-progress edit can still fail. Wait while arming, or fault a
    /// sounding run before any output from the edited chain is accepted.
    pub(super) fn current(&self) -> u64 {
        self.revision.epoch()
    }

    pub(super) fn pending(&self) -> bool {
        self.pending_main_swap.load(Ordering::Acquire)
    }
}
