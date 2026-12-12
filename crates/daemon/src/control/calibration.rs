//! Room-calibration bundles (`bundle_load`, `bundle_unload`, `bundle_show`,
//! `bundle_ab`): one manifest that installs a room calibration across the
//! devices, loaded as one config edit.
//!
//! A bundle maps onto what exists:
//! - the master's part is one convolution matrix item in chain A, tagged
//!   `calibration`, so loading or unloading replaces only that item;
//! - a follower's part is that follower's whole `chain_patch.convolution`
//!   (one tagged item) and its `trim_ms` (a follower the config lacks is
//!   added);
//! - each part's `gain_db` is its item's gain, so the boost cap counts it.
//!
//! The installed state lives in `EngineConfig.calibration`, with what the
//! bundle replaced on each follower. [`normalize`] keeps the tagged items in
//! place on every config edit (a preset load, `set_convolution`, A/B side B),
//! so the calibration stays with the room whatever else changes; only
//! [`uninstall`] removes it.

mod binding;
mod install;
mod lead;
mod legacy;
mod manifest;

pub use binding::{bind_replacement, follow_edits};
pub(crate) use install::validate_follower_limit;
pub use install::{
    ab_side, drop_if_unreadable, install, normalize, place, place_b, set_enabled, set_gain,
    uninstall,
};
pub use lead::status;
pub use legacy::prepare_legacy;
pub use manifest::{BUNDLE_VERSION, Loaded, check_files, ir_files_readable, read};

#[cfg(test)]
mod tests;
