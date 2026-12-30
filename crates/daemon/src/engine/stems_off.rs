//! The stem stage slot when `stems` is not compiled in.
//!
//! The browser core module leaves the stem separation crate (and tract) out.
//! The processor, builder and startup still carry the slot and host types;
//! here the slot never holds a stage, the host never loads a model, and the
//! control plane answers stem calls with its unavailable error.

use audivane_protocol::ipc::StemsConfig;
use std::path::{Path, PathBuf};

/// Where models would live (`None` without the stems crate).
#[derive(Clone, Debug, Default)]
pub struct Models {
    pub user: Option<PathBuf>,
    pub bundled: Option<PathBuf>,
}

impl Models {
    pub fn discover(_data_dir: Option<&Path>) -> Self {
        Self::default()
    }
}

/// A slot that never holds a stage.
pub struct StemsSlot;

impl StemsSlot {
    pub fn inert() -> StemsSlot {
        StemsSlot
    }

    pub fn poll(&mut self, _streaming: bool) {}

    pub fn take(&mut self) -> Option<Box<StemsRt>> {
        None
    }

    pub fn put(&mut self, _stage: Option<Box<StemsRt>>) {}

    pub fn is_active(&self) -> bool {
        false
    }

    pub fn delay_frames(&self) -> usize {
        0
    }

    pub fn max_delay_frames(&self) -> usize {
        0
    }

    pub fn reset(&mut self) {}
}

/// Placeholder stage type for [`StemsSlot`].
pub struct StemsRt;

/// Pass the block through untouched.
pub fn run_stage<'a>(
    _stage: &'a mut Option<Box<StemsRt>>,
    input: &'a [f32],
    _channels: usize,
    _rate: u32,
    _full: bool,
    _measuring: bool,
) -> &'a [f32] {
    input
}

/// The stem stage's control side without the stems crate.
pub struct StemsHost;

impl StemsHost {
    pub fn pair(_models: Models, _rate: u32) -> (StemsHost, StemsSlot) {
        (StemsHost, StemsSlot::inert())
    }

    pub fn shutdown(&mut self) {}

    pub fn set_thread_budget(&mut self, _cores: usize) {}

    pub fn threads(&self) -> usize {
        0
    }

    pub fn reserve_for_followers(&mut self) -> usize {
        0
    }

    pub fn reserved_for_followers(&self) -> usize {
        0
    }

    pub fn apply(&mut self, _cfg: &StemsConfig, _quantum: u32, _retry: bool) -> bool {
        false
    }

    pub fn tick(&mut self) -> bool {
        false
    }
}
