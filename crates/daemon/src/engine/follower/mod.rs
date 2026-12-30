//! The follower output: each follower DAC plays the master's source on its
//! own clock, held in sync with the master at the DAC.
//!
//! ```text
//! tee ring ──► source queue ──► fade ──► stage at v (1 + ε) ──► chain ──► ALSA
//!   (index)      (by index)               (log replay)          (its own)    │
//!                                ▲                                            │
//!                                └── drift loop ◄── detector ◄── readings ◄──┘
//!                                                       ▲
//!                                     the master's position at its DAC
//! ```
//!
//! - **The source** comes from the follower's tee ring by source index
//!   (`SourceQueue`): a gap (Direct, DSP off, a stalled ring) reads as
//!   silence, a skip moves the index, and a little history behind the read
//!   point lets a repeat or a stage restart take frames again.
//! - **The stage** is the varispeed stage in follower mode
//!   (`Varispeed::set_follower`): the master's commands, replayed from the
//!   command log at the source positions they were logged at, with ε from
//!   the drift loop on every step. It always runs (a follower is on another
//!   clock, so it is never bit-perfect).
//! - **The chain** is the follower's own instance, built for its device from
//!   its config slot (the master's config, chain A only). A config edit
//!   builds a new one on the control side (`FollowerHost::config_changed`);
//!   it warms beside the playing one and takes over under a crossfade (or a
//!   fade through silence when the latency changes), as the master's; the
//!   old one goes back to the control side to be dropped.
//! - **The drift loop** runs once per period on the follower's own wakeup:
//!   the follower's reading through its [`PositionMap`](audivane_dsp_core::time::drift::PositionMap), the master's
//!   published position, the [`PhaseDetector`](audivane_dsp_core::time::drift::PhaseDetector) and the [`DriftLoop`](audivane_dsp_core::time::drift::DriftLoop) (with
//!   the outlier gate). Large errors skip whole source frames while muted.
//! - **Audible** only while locked, with the master playing the DSP path,
//!   source to play and no skip or restart pending: otherwise the source
//!   fades out over [`FADE_MS`] (raised cosine) before the stage, and back in.
//! - **Loss.** An xrun re-primes and the loop sees a phase jump (a skip). An
//!   unplug or another device error closes the device, marks the follower
//!   lost and reopens it once the device is back.
//! - **Placement.** Once a follower has locked, its loop's rate state is
//!   remembered ([`FollowerControls::memory_at`], per rate family) and
//!   kept through a pause: a new master stream (a new position epoch), a
//!   reopen (seeded from the memory) or a phase jump from lock places it
//!   from its first readings (`DriftLoop::realign`), heard within the
//!   placement floor in a fraction of a second, instead of an acquisition.
//!   The master never waits on any of it: the tee drops what a follower's
//!   ring cannot take.
//!
//! **Threads.** One audio thread per follower ([`FollowerHost`]), at
//! real-time priority one step below the master's ([`FOLLOWER_RT_PRIORITY`]).
//! A dedicated channel worker at the same priority can share its DSP. The
//! audio thread opens the
//! device and builds the stage and chain off the audio path, then runs
//! [`run_device`], which is fixed-size and allocation-free per period
//! ([`FollowerRt`], `tests/processor_no_alloc.rs`). Its device comes through
//! [`FollowerPcm`]: ALSA on Linux, WASAPI exclusive on Windows
//! ([`PlatformFollowerPcm`]), or a simulation in tests.
//!
//! Followers are added through the engine's internal API
//! (`RealEngine::add_follower`); nothing reaches the protocol yet.

mod align;
mod controls;
mod device;
mod governor;
pub(super) mod host;
mod opening;
mod pad;
mod rt;
mod status;
mod swaps;

pub use align::{
    AlignControl, COMP_SETTLE_S, CompControl, DEFAULT_LEAD_MS, LEAD_MARGIN_MS, LagControl,
    NEED_FIXED_MS, SHRINK_MARGIN_MS, SHRINK_MEASURED_S, SHRINK_MIN_MS, comp_need_of,
    expected_need_ms, floor_lag_ms, lead_needed_ms, master_lead_ms, need_ms_of, need_of,
    next_alignment_ms, next_lag_ms, shrunk_alignment_ms, shrunk_lag_ms, unplaced,
};
pub use controls::{ClockMemory, FollowerControls, MAX_LAG_MS, MAX_TRIM_MS};
#[cfg(target_os = "linux")]
pub use device::AlsaFollowerPcm;
pub use device::{
    FollowerPcm, FollowerPcmOpen, PcmFault, PlatformFollowerPcm, RunExit, fault_text, prime_device,
    run_device, step_device,
};
pub use host::{
    FollowerHost, FollowerOptions, RatioFn, follow_offset_db, followed_level_db,
    muted_by_calibration,
};
pub(crate) use opening::{BuiltFollowerChain, ChainBuilder};
pub use opening::{ChainBuildError, FOLLOWER_RT_PRIORITY, period_graph_for};
pub use pad::{OutPad, PadPlan, pad_plan};
pub use rt::{BuildError, FADE_MS, FollowerParams, FollowerRt, STAGE_FRAMES};
pub(crate) use status::heard_level;
pub use status::{FollowerSnapshot, FollowerState, FollowerStatus, view};
pub use swaps::{ChainSwapHost, ChainSwaps, OfferedChain, PlaybackIdentity, chain_swaps};

#[cfg(test)]
mod tests;
