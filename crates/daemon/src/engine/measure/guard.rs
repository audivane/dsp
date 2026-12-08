//! The accepted output identity checked at measurement arming.

use audivane_protocol::ipc::EngineConfig;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};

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
}

impl Revision {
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
