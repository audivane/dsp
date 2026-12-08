//! Persistent daemon configuration.
//!
//! The file lives at `$XDG_CONFIG_HOME/audivane-dsp/config.json`
//! (Windows: `%APPDATA%\Audivane\DSP\config.json`)
//! (default `~/.config/audivane-dsp/config.json`; override with
//! `audivane-dsp --config PATH`).
//!
//! Format: a small versioned envelope around [`EngineConfig`]:
//!
//! ```json
//! { "version": 1, "config": { "device": "hw:0,0", ... } }
//! ```
//!
//! A bare [`EngineConfig`] object (no envelope) is also accepted, so a hand
//! written config keeps working. Unknown fields are ignored at both levels.
//! Writes are atomic: a temporary file in the same directory is written,
//! fsynced and renamed over the old one, so a crash never leaves a truncated
//! config behind.
//!
//! A file that cannot be parsed or validated is not silently discarded: it is
//! copied to `config.json.corrupt-<unix-seconds>` and the built-in defaults are
//! used (the daemon logs both facts).

mod bypass;
mod design_check;
mod devices;
mod harmonics_migration;
mod normalize;
mod rates;
mod store;
mod upsampler;
mod validate;

#[cfg(test)]
pub(crate) mod tests;

pub use bypass::{
    bypass_buildable_rate_pairs, bypass_chain_config, bypass_output, bypass_upsampler,
    check_bypass_design, resolve_upsampler_for_output,
};
pub use design_check::{
    check_design, check_stage_budget_for, check_varispeed_budget, check_varispeed_budget_for,
    max_rational_taps_per_input,
};
pub use devices::{
    default_device_from_listing, default_playback_device, device_present, devices_from_listing,
    mark_active, mark_active_in, playback_devices, stable_device_name, stable_device_name_in,
    usb_playback_channels,
};
pub(crate) use harmonics_migration::migrate_chain as migrate_preset_harmonics;
pub use normalize::{
    normalize_ab, normalize_config, normalize_followers, normalize_rates, normalize_volume,
};
pub use rates::{
    ChainAFailure, buildable_rate_pairs, chain_a_builds_at, chain_builds_at, design_builds_at,
    design_ratios, engine_buildable_rate_pairs, rational_ratios, reachable_rate_pairs,
    recommended_upsampler, runtime_outputs, upsampler_variants, worst_case_ratio,
};
pub use store::{ConfigStore, Loaded, first_run_config};
pub(crate) use store::{migrate_safety_modes, write_atomic};
pub use upsampler::{
    chain_a_landings, chain_a_verdict, check_rational_at, falls_back_per_rate, rational_pipelines,
    validate_upsampler, validate_upsampler_at,
};
pub use validate::{
    GUARD_RISE_MAX_DB_PER_S, allowed_rates_text, caps_view, validate, validate_against_device,
    validate_chain, validate_chain_at, validate_crossfeed, validate_dc_block,
    validate_followers_budget, validate_harmonics, validate_outputs, validate_pitch,
    validate_varispeed, validate_varispeed_budget,
};

use audivane_dsp_core::design::{
    self, BuildContext, FilterDesign, Length, Shape, StoredDesign, catalogue,
    upsampler::preset_error,
};
use audivane_dsp_core::minphase::INTERMEDIATE_MAX_GROWTH;
use audivane_dsp_core::resample::{ManualConfig, band_design_for};
use audivane_protocol::ipc::{
    AB_HEADROOM_MAX_DB, AbB, AbConfig, AbHeadroom, BALANCE_MAX_DB, DeviceInfo, EngineConfig,
    FOLLOWED_MAX_SPEED, FOLLOWER_MAX_TRIM_MS, FOLLOWER_PERIOD_MS_RANGE, LevelMatch, MAX_FOLLOWERS,
    MAX_QUANTUM, MIN_QUANTUM, OutputChannels, RatePolicy, RoutingMode, VOLUME_MAX_DB,
    VOLUME_MIN_DB,
};
use audivane_protocol::{
    BINAURAL_AZIMUTH_MAX_DEG, BINAURAL_AZIMUTH_MIN_DEG, BINAURAL_ELEVATION_MAX_DEG,
    BINAURAL_ELEVATION_MIN_DEG, CROSSFEED_CUTOFF_MAX_HZ, CROSSFEED_CUTOFF_MIN_HZ,
    CROSSFEED_FEED_MAX_DB, CROSSFEED_FEED_MIN_DB, ChainConfig, CrossfeedConfig,
    DC_BLOCK_CUTOFF_MAX_HZ, DC_BLOCK_CUTOFF_MIN_HZ, DcBlockConfig, DitherKind, HarmonicsConfig,
    OutputConfig, PitchConfig, RateRatio, RateTarget, STEREO_WIDTH_CORNER_MAX_HZ,
    STEREO_WIDTH_CORNER_MIN_HZ, STEREO_WIDTH_MAX, STEREO_WIDTH_MIN, SampleFormat, TILT_MAX_HZ,
    TILT_MIN_HZ, TONE_MAX_DB, TiltConfig, TiltPivot, UpsamplerConfig, check_tilt_sections,
    resolve_rate_ratio,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::io::{self, Write};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// On-disk envelope version. Bumped only when the meaning of existing fields
/// changes; new optional fields do not need a bump.
pub const CONFIG_VERSION: u32 = 1;

/// Sample rates the engine may run at (source rates, before upsampling).
/// The 44.1 kHz and 48 kHz families up to 768k (see `docs/architecture.md`).
pub use audivane_protocol::ALLOWED_RATES;

/// Kernel length limits of a Custom design ([`design::budget`]): 4M =
/// 2^22 at most, so every length step in the UI is a power of two.
pub use audivane_dsp_core::design::budget::{MAX_KERNEL_TAPS as MAX_TAPS, MIN_TAPS};
pub const MAX_BANDS: usize = 4096;
