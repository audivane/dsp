//! What the control side sends the RT processor, and the self-test it runs.

use super::chain::ActiveChain;
use audivane_protocol::SampleFormat;
use audivane_protocol::ipc::AbSide;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64};

/// What the processor plays for a sink at a device ratio
/// ([`DaemonProcessor::mode`](crate::engine::processor::DaemonProcessor::mode)).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlayMode {
    /// Direct or DSP off at x1: the samples unchanged (volume aside).
    Bypass,
    /// Direct or DSP off away from x1: only the engine bypass resampler's
    /// chain ([`ActiveChain::Resample`]) plays; silence until it is there.
    ResampleOnly,
    /// The DSP sink with DSP on: the configured chain.
    Full,
}

/// Chain replacement queued on the dedicated swap ring buffer.
pub struct PendingSwap {
    pub chain: ActiveChain,
    pub crossfade: bool,
    pub generation: u64,
    pub swap_seq: u64,
}

/// Deterministic self-test job executed on the RT thread at the exact
/// `EngineAudioProcessor` Direct conversion boundary.
pub struct SelfTestJob {
    pub input_f32: Vec<f32>,
    pub output_format: Option<SampleFormat>,
    pub actual_hash: AtomicU64,
    pub actual_frames: AtomicU64,
    pub done: AtomicBool,
}

impl SelfTestJob {
    pub fn new(input_f32: Vec<f32>, output_format: Option<SampleFormat>) -> Arc<Self> {
        Arc::new(Self {
            input_f32,
            output_format,
            actual_hash: AtomicU64::new(0),
            actual_frames: AtomicU64::new(0),
            done: AtomicBool::new(false),
        })
    }
}

/// Non-swap commands pushed from worker threads into
/// [`DaemonProcessor`](crate::engine::processor::DaemonProcessor).
pub enum RtDspCmd {
    AbSelect {
        side: AbSide,
        crossfade_ms: f64,
    },
    /// A new fixed offset for B on the running pair (ramps over 50 ms).
    AbLevel {
        offset_db: f64,
    },
    /// A Harmonics side's output calibration for the load in use landed,
    /// measured for `key` (its system, load and rate): every chain side
    /// built for that key ramps to the clamped correction, no rebuild.
    LoadCalibration {
        key: u64,
        required_db: Option<f64>,
    },
    SetDspEnabled(bool),
    /// As `SetDspEnabled`, with the chain for the new mode on its way (a
    /// DSP toggle at the same ratio on the DSP sink): the outgoing chain
    /// keeps playing until it takes over (`DaemonProcessor::plays_active`).
    SetDspEnabledHolding(bool),
    RunSelfTest(Arc<SelfTestJob>),
}
