//! The non-RT builder: the config it holds, its mixer and status handles,
//! and the impl blocks split into the submodules below.

use super::*;

mod apply;
mod design;
mod followers;
mod load_levels;
mod master_volume;
mod negotiate;
mod publish;
mod recovery;
#[cfg(test)]
pub(super) mod tests;
mod varispeed_control;

pub(super) use apply::ChainBuild;
pub(super) use followers::follower_chain;
pub(crate) use followers::{follower_host, follower_paths_differ};

pub(crate) use negotiate::NegotiatedLanding;
pub(crate) use publish::Publication;

pub(crate) struct BuilderState {
    pub(crate) cfg: EngineConfig,
    pub(crate) ir_cache: IrCache,
    /// IRs used by the latest accepted full master build, including queued swaps.
    pub(crate) built_convolution: Option<super::ir::ConvolutionSources>,
    pub(crate) ab_side: AbSide,
    /// Selection to apply to incoming chains, written only under the builder lock.
    pub(crate) incoming_ab_side: Arc<AtomicU8>,
    pub(super) ab_selects: processor::AbSelectCursor,
    pub(crate) ab_gains: Option<AbGains>,
    pub(crate) landing: NegotiatedLanding,
    /// Format ALSA negotiated on the last open: caps the dither depth.
    pub(crate) out_format: Option<SampleFormat>,
    /// Latest forced output reopen and whether it still needs a matching open.
    pub(crate) output_request: u64,
    pub(crate) awaiting_output: bool,
    pub(crate) publication: Publication,
    /// Shared handle to the RT varispeed stage's applied state (used to gate
    /// over-budget chain swaps on stage retirement).
    pub(crate) varispeed_applied: Arc<varispeed::VarispeedApplied>,
    pub(crate) shared_volume: Arc<SharedVolume>,
    /// Reads (never writes) a DAC's playback switch: `Some(false)` off.
    pub(crate) hardware_switch: fn(&str) -> Option<bool>,
    /// The master DAC's playback switch was off at the last open.
    pub(crate) hardware_muted: bool,
    /// Measures where the playing amps clip on the volume (the slider's
    /// marker), in the background.
    pub(crate) amp_clip: super::amp_clip::AmpClipProber,
    /// Measures each Harmonics side's output calibration for the load in
    /// use, in the background ([`super::load_cal`]).
    pub(crate) load_cal: super::load_cal::LoadCalibrator,
    /// The last requested calibration for each side of the latest build.
    pub(crate) load_requested: [Option<super::load_cal::SideCal>; 2],
    /// Each side's calibration (key, dB) the chains have: built with it or
    /// sent ([`RtDspCmd::LoadCalibration`]).
    pub(crate) load_sent: [(u64, Option<f64>); 2],
    /// Digital master gain currently applied on the DSP path, dB.
    pub(crate) software_db: f64,
    /// The DAC format's bit depth, for the processor's Direct / bypass
    /// dither.
    pub(crate) dac_bits: Arc<AtomicU32>,
    pub(crate) clock: Arc<dyn Fn() -> Instant + Send + Sync>,
    /// Shows the effective volume on our sinks (`sink_volume: follow`); set
    /// once the driver runs.
    pub(crate) sink_port: Option<SinkVolumePort>,
    pub(crate) cmd_tx: rtrb::Producer<RtDspCmd>,
    /// The engine bypass resampler's designs, checked off this lock
    /// ([`bypass_design`]).
    pub(crate) designer: bypass_design::BypassDesigner<ActiveChain>,
    /// An edit asked for the resample-only chain while its design ran
    /// (the previous chain keeps playing): built when the design is done
    /// ([`Self::commit_designed`]), if nothing moved on meanwhile.
    pub(crate) pending_resample: Option<PendingResample>,
    /// The pair a negotiation fell back to PipeWire for while its chain is
    /// built (status says so until it is done).
    pub(crate) designing: Option<bypass_design::DesignKey>,
    /// Tells the driver about the designs ([`audivane_io_core::lifecycle::BypassNote`]):
    /// a pair's design is done (a pair that fell back to PipeWire comes
    /// back, or a failed one stays out), or the design epoch moved on (the
    /// pairs it holds back are released). Set once the driver runs.
    pub(crate) bypass_notify: Option<BypassNotify>,
    /// Counts negotiations: a request an edit made is only served in the
    /// negotiation it was made in.
    pub(crate) negotiation_seq: u64,
    /// Bumped by an edit of what the designs depend on (device, the output
    /// section as the negotiated format caps it, quantum, bypass mode): a
    /// design requested before it no longer speaks for the driver's pairs,
    /// and the driver releases the pairs it held for one
    /// ([`audivane_io_core::lifecycle::BypassHeld::retire`]).
    pub(crate) design_epoch: u64,
    /// The designs the driver waits for (a negotiation fell back for them),
    /// with the epoch they were asked for in.
    pub(crate) design_requests: Vec<(bypass_design::DesignKey, u64)>,
    /// Builds and retires the varispeed stage for the running graph rate.
    pub(crate) varispeed: varispeed::VarispeedHost,
    /// The last requested speed, and requests so far (the overload
    /// fallback ends a varispeed step on a new one).
    pub(crate) varispeed_speed: f64,
    pub(crate) varispeed_requests: u64,
    /// The overload fallback's hold on varispeed, and the sequence the
    /// driver gave it.
    pub(crate) varispeed_hold: audivane_io_core::varispeed::rt::VarispeedHold,
    pub(crate) varispeed_hold_seq: u64,
    /// The stem stage's control side (`engine::stems`).
    pub(crate) stems: crate::engine::stems::StemsHost,
    /// Multi-device: the followers' per-device slots (chain config, tee
    /// ring) and the processor's tee slot they drive.
    pub(crate) tee: tee::TeeHost,
    /// The followers' threads (added through [`RealEngine::add_follower`], not
    /// in the protocol yet), and the master's alignment applied for them, ms.
    pub(crate) followers: follower::FollowerHost,
    pub(crate) align: follower::AlignControl,
    /// The master's chain compensation (`TeeShared::comp_frames`).
    pub(crate) comp: follower::CompControl,
    pub(crate) align_t0: Instant,
    /// The per-rate upsampler plan ([`crate::api::RatePlan`]), and the
    /// upsampler it put in the latest DSP chain built (`None`: the config's
    /// own): an edit rebuilds when that moves.
    /// Per-rate upsampler substitutes from CPU admission; shared with the
    /// followers' chain builder so followers respect the same plan.
    pub(crate) rate_plan: Arc<Mutex<crate::api::RatePlan>>,
    pub(crate) built_substitute: Option<UpsamplerConfig>,
    /// Master worker panics already handled, and the bounded automatic
    /// rebuilds after them ([`recovery`]).
    pub(crate) master_worker_panics_seen: u64,
    pub(crate) master_panic_retry: workers::PanicRetry,
}

/// [`BuilderState::bypass_notify`].
pub(crate) type BypassNotify = Arc<dyn Fn(audivane_io_core::lifecycle::BypassNote) + Send + Sync>;

/// The resample-only chain an edit waits for ([`BuilderState::pending_resample`]).
#[derive(Clone, Debug)]
pub(crate) struct PendingResample {
    pub(crate) key: bypass_design::DesignKey,
    /// The config generation it serves (carried over edits that leave the
    /// key alone, such as a volume change).
    pub(crate) generation: u64,
    /// The negotiation it was made in ([`BuilderState::negotiation_seq`]).
    pub(crate) negotiation: u64,
}
