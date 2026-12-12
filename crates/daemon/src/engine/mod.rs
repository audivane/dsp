//! Real-time side: owns the DAC (ALSA hw), the two PipeWire driver sinks
//! ("Audivane DSP", "Audivane Direct") and the DSP chains.
//!
//! Split by concern: `mixer` reads the DAC's playback switch, `builder`
//! holds the config and builds/publishes chains, `handle` is the
//! control-plane handle, `shared` the status the driver callbacks read,
//! `landing` where an open lands, `chain_build` the chains themselves,
//! `conv_guard` the convolution guards and `validation` the config checks.

pub mod bypass_design;
pub mod clocks;
pub mod follower;
pub mod harmonics_live;
pub mod ir;
pub mod measure;
pub mod processor;
pub mod spectrum;
pub mod tee;
pub mod varispeed;
pub mod volume;
pub mod waiting;
pub(crate) mod workers;

mod amp_clip;
mod builder;
mod chain_build;
mod conv_guard;
mod cpu_projection;
mod floor;
mod handle;
mod landing;
mod load_cal;
mod mixer;
mod platform;
mod shared;
mod validation;

#[cfg(test)]
#[path = "../../../../test-support/worker_gate.rs"]
mod worker_gate;

#[cfg(test)]
pub(crate) use chain_build::build_active_chain;
pub(crate) use conv_guard::{ConvBoostCap, conv_guard, load_conv_items};
pub use handle::{RealEngine, VarispeedStatus};
pub(crate) use landing::{ab_level_only_offset, follower_landings};
pub use landing::{predicted_landings, preview_landings, source_landings};
pub(crate) use validation::{cap_dither_bits, validate_engine_config};

use crate::api::{ApplyKind, Engine, EngineError, EngineSnapshot};
use audivane_dsp_core::chain::{AbChain, Chain, ChainSpec, Side};
use audivane_dsp_core::level::ab_level::{AbGains, AbLevel};
use audivane_dsp_core::output::bypass::{hash_i32, i32_to_f32};
use audivane_io_core::driver::{EngineDriverConfig, NegotiatedChain, RatioNegotiator};
use audivane_io_core::lifecycle::{NegotiatedKey, Rungs};
use audivane_io_core::output_plan::DEFAULT_RESERVE_PRIORITY;
use audivane_io_core::sink_volume::{SinkVolumeRequest, SinkVolumeView};
use audivane_protocol::ipc::{
    AbSide, AbStatus, BALANCE_MAX_DB, BypassResampler, BypassResamplerStatus, EngineConfig,
    EngineState, MAX_QUANTUM, MIN_QUANTUM, Meters, OutputsStatus, RpcError, SelfTestResult,
    SinkChoice, SinkVolumePolicy, Spectrum, VOLUME_MAX_DB, VOLUME_MIN_DB, VolumeStatus,
};
use audivane_protocol::{
    ChainConfig, RateRatio, RateTarget, SampleFormat, UpsamplerConfig, effective_dither_bits,
    resolve_rate_ratio,
};
use builder::{BuilderState, follower_host};
use chain_build::{build_fallback_chain, bypass_chain_builder};
use conv_guard::{binaural_guard, check_chain_conv, load_and_combine_irs};
use ir::IrCache;
use landing::{
    bypass_muted_error, chain_has_effect, desired_ratio_for, diff_requires_reopen, dsp_active,
    dsp_has_effect, follower_ratio_for, plays_resample_only, sink_view, to_driver_config,
    warm_dsp_ratio,
};
// The driver's methods: inherent on Linux's driver, through the traits on
// the stand-in.
use mixer::{Clock, HardwareSwitchFn, initial_volume_target, read_alsa_switch};
pub use platform::HAS_OUTPUT_DRIVER;
#[cfg_attr(target_os = "linux", allow(unused_imports))]
use platform::{DriverBypassNotify, DriverHandle, DriverSinkVolume, DriverWake};
use platform::{DriverWaker, PlatformDriver, SinkVolumePort};
use processor::{
    ActiveChain, DaemonProcessor, MeterBank, PendingSwap, RtDspCmd, SelfTestJob, SharedVolume,
    VolumeTarget,
};
use shared::{SharedMirror, ab_status, side_to_u8};
use spectrum::SpectrumWorker;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use validation::{estimate_ab_gains, varispeed_hold_ack, with_actual_ratio};

pub const DEFAULT_CHANNELS: usize = 2;
const DEFAULT_BUFFER_PERIODS: u32 = 3;
const DEFAULT_RT_PRIORITY: u32 = 20;
/// Largest upsampling ratio the engine builds. [`engine_ratio`] is the one
/// place a target becomes the ratio the engine asks for; config validation
/// uses it too, so a change of limit (or rational ratios) lands here.
pub const MAX_DSP_RATIO: usize = audivane_protocol::MAX_INTEGER_RATIO as usize;

/// The ratio the engine asks the output for: the target resolved at
/// `rate`, an integer ratio clamped to [`MAX_DSP_RATIO`] (a rational one
/// as resolved). The device may then open a lower ratio from
/// `audivane_io_core::output_plan::ratio_ladder` of this one.
pub fn engine_ratio(target: RateTarget, rate: u32) -> RateRatio {
    let r = audivane_protocol::resolve_rate_ratio(target, rate.max(8_000));
    match r.as_integer() {
        Some(k) => RateRatio::integer(k.clamp(1, MAX_DSP_RATIO as u32)),
        None => r,
    }
}
