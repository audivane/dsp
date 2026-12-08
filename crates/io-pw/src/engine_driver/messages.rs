//! Messages between the driver's threads.

use super::*;
use crate::error::Result;
use crate::lifecycle::{DesiredDspConfig, NegotiatedKey};
use audivane_io_alsa::{AlsaOutput, NegotiatedParams};
use audivane_protocol::RateRatio;
use audivane_protocol::ipc::{RatePolicy, SinkChoice};
use std::sync::mpsc;

pub(crate) enum PwMsg {
    ApplyRatePolicy {
        policy: RatePolicy,
        last_rate: u32,
    },
    DisconnectAndRestore {
        ack_tx: mpsc::SyncSender<Result<()>>,
    },
    Reconnect {
        config: Box<EngineDriverConfig>,
        last_rate: u32,
        dsp_prod: rtrb::Producer<f32>,
        direct_prod: rtrb::Producer<f32>,
        reply_tx: mpsc::SyncSender<Result<SendRawStream>>,
    },
    /// The engine's volume or the ownership mode changed.
    SinkVolume {
        follow_changed: bool,
    },
    Stop,
}

pub(crate) enum CtrlReq {
    UpdateConfig {
        config: Box<EngineDriverConfig>,
        force_reopen: bool,
    },
    ReleaseDevice {
        reply_tx: mpsc::SyncSender<Result<()>>,
    },
    AcquireDevice {
        reply_tx: mpsc::SyncSender<Result<()>>,
    },
    /// [`BypassNotifier::send`].
    Bypass(crate::lifecycle::BypassNote),
}

#[allow(clippy::large_enum_variant)]
pub(crate) enum RtControlCmd {
    UpdateDesiredDsp(DesiredDspConfig),
    Resume {
        alsa: Box<AlsaOutput>,
        alsa_fds: Vec<libc::pollfd>,
        params: NegotiatedParams,
        graph_rate: u32,
        actual_ratio: RateRatio,
        target_sink: SinkChoice,
        desired_dsp: DesiredDspConfig,
        negotiated_key: NegotiatedKey,
        required_chain_seq: Option<u64>,
        /// Chain rebuild failed without a usable fallback: stay in `Error`
        /// instead of resuming with a stale/mismatched chain.
        hold_error: bool,
        new_driver_stream: Option<SendRawStream>,
        new_dsp_cons: Option<rtrb::Consumer<f32>>,
        new_direct_cons: Option<rtrb::Consumer<f32>>,
        dsp_in_buf: Option<Vec<f32>>,
        direct_in_buf: Option<Vec<f32>>,
        out_buf: Option<Vec<i32>>,
        fade_in_frames: usize,
    },
    ReplacePipeWireStream {
        stream: SendRawStream,
        dsp_cons: rtrb::Consumer<f32>,
        direct_cons: rtrb::Consumer<f32>,
    },
    SuspendForRelease,
    ReopenAborted,
}

pub(crate) enum RtEvent {
    NeedReopen {
        target_rate: u32,
        target_quantum: u32,
        target_sink: SinkChoice,
        old_alsa: Option<Box<AlsaOutput>>,
        old_fds: Vec<libc::pollfd>,
        /// The device failed in a way a restart of the stream cannot fix
        /// (usually unplugged): a failed reopen waits for it to come back.
        device_failed: bool,
    },
    ReleasedIdle {
        old_alsa: Option<Box<AlsaOutput>>,
        old_fds: Vec<libc::pollfd>,
    },
    Resumed,
    PipeWireParked,
    RecycleBuffers {
        old_fds: Vec<libc::pollfd>,
        old_dsp_cons: Option<rtrb::Consumer<f32>>,
        old_direct_cons: Option<rtrb::Consumer<f32>>,
        old_dsp_in: Option<Vec<f32>>,
        old_direct_in: Option<Vec<f32>>,
        old_out: Option<Vec<i32>>,
    },
    FatalError {
        msg: &'static str,
    },
}
