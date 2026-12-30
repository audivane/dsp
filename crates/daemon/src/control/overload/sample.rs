//! One reading of the engine, and the periods the window is judged over.

use crate::api::{StageLoad, VarispeedRequest};
use audivane_protocol::RateRatio;

/// Sampling period of the engine.
pub const TICK: std::time::Duration = std::time::Duration::from_millis(100);
/// Samples judged together (one second).
pub(super) const WINDOW: usize = 10;
/// Samples at or above real time that make the window overloaded.
pub(super) const LOADED_SAMPLES: usize = 8;
/// Share of the window's processed periods that underran which makes it
/// overloaded.
pub(super) const FAILED_SHARE: f64 = 0.1;
/// Fewest underruns in the window for [`FAILED_SHARE`] to count (a reopen
/// or a start may underrun once or twice).
pub(super) const MIN_FAILED: u64 = 3;
/// Samples a fallback step gets before the next judgement (two seconds).
pub(super) const SETTLE: usize = 20;
/// Calm samples (load under [`CALM_LOAD`], no underrun) after which a
/// requested config counts as running fine (three seconds).
pub(super) const GOOD_AFTER: usize = 30;
pub(super) const CALM_LOAD: f64 = 0.8;
/// Samples after which a step the audio thread has not confirmed (its
/// chain generation not reached: a bypass design PipeWire stands in for
/// meanwhile, say) stops holding back the judgement (ten seconds).
pub(super) const CONFIRM_WAIT: usize = 100;

/// One reading of the engine.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Sample {
    /// The DSP chain is running (playing on the DSP sink).
    pub running: bool,
    /// The engine is in its `Error` state (an open that failed).
    pub error: bool,
    /// The engine is in its `Switching` state (a reopen, or the audio
    /// thread waiting for a chain before it resumes).
    pub switching: bool,
    /// A client streams to the DSP sink: playback is requested.
    pub wanted: bool,
    /// Callback time over period time (1.0 = all of real time).
    pub load: f64,
    /// Main circuit revision eligible for a timing hold, or zero.
    pub custom_hold_token: u64,
    /// Fresh stage wall time for this generation.
    pub stage_load: Option<StageLoad>,
    pub class_ab_cap: Option<super::class_ab::CapFeedback>,
    /// Cumulative underruns, across reopens.
    pub xrun_events: u64,
    /// Cumulative periods the audio thread processed, across reopens.
    pub periods: u64,
    /// Cumulative real-time to normal transitions of the audio thread (a
    /// `SIGXCPU` demotion that took): the only `SIGXCPU` count that is an
    /// overload.
    pub rt_overloads: u64,
    /// Cumulative `SIGXCPU` signals the audio thread saw (also those that
    /// found it at normal priority already).
    pub rt_signals: u64,
    /// Cumulative demotions of the real-time audio thread the kernel
    /// refused.
    pub rt_failed_demotions: u64,
    /// Output rate, Hz.
    pub output_rate: u32,
    /// DAC rate over graph rate.
    pub ratio: RateRatio,
    /// The chain generation on the audio thread at the last
    /// `rt_overloads` demotion (the active chain, or one warming up next to
    /// it), published with the event: a demotion is that chain's.
    pub rt_overload_generation: u64,
    /// The varispeed hold's sequence the audio thread had applied at that
    /// demotion (published with it): one before a hold applied is not the
    /// hold's.
    pub rt_overload_hold_seq: u64,
    /// Config generation the audio thread's chain runs.
    pub chain_generation: u64,
    /// Sequence of the installed chain, even when the config is unchanged.
    pub chain_swap_seq: u64,
    /// The device the engine plays on, as probed (a fingerprint of its
    /// capabilities); 0 while none is known.
    pub device: u64,
    /// Device probes that answered, cumulative (the driver probes again
    /// after a failed open): one after an attempt began says the device was
    /// there for it.
    pub probes: u64,
    /// Varispeed's request and whether its stage runs.
    pub varispeed: VarispeedRequest,
    /// The per-rate plan ([`crate::api::RatePlan`]) builds another
    /// upsampler than the request's at the rate playing: a calm is not the
    /// request's own.
    pub substituted: bool,
    /// The source (graph) rate, Hz; 0 when unknown.
    pub source_rate: u32,
    /// Current browser output lead mode (wasm only).
    #[cfg(target_os = "wasi")]
    pub lead: audivane_protocol::ipc::LeadMode,
}

impl Sample {
    pub(crate) fn cap_landing(self) -> super::class_ab::CapLanding {
        super::class_ab::CapLanding::main(self.chain_swap_seq, self.source_rate, self.output_rate)
    }
}

impl Default for Sample {
    fn default() -> Self {
        Self {
            running: false,
            error: false,
            switching: false,
            wanted: false,
            load: 0.0,
            custom_hold_token: 0,
            stage_load: None,
            class_ab_cap: None,
            xrun_events: 0,
            periods: 0,
            rt_overloads: 0,
            rt_signals: 0,
            rt_failed_demotions: 0,
            output_rate: 0,
            ratio: RateRatio::ONE,
            rt_overload_generation: 0,
            rt_overload_hold_seq: 0,
            chain_generation: 0,
            chain_swap_seq: 0,
            device: 0,
            probes: 0,
            varispeed: VarispeedRequest::default(),
            substituted: false,
            source_rate: 0,
            #[cfg(target_os = "wasi")]
            lead: audivane_protocol::ipc::LeadMode::Live,
        }
    }
}
