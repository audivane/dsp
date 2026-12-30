//! What the last open found ([`NegotiatedKey`]), the playback sessions it
//! holds for, and the RT thread's reopen decision.

use audivane_protocol::RateRatio;
use audivane_protocol::ipc::SinkChoice;

use super::desired::DesiredDspConfig;
use super::rungs::{DeviceRates, Rungs};
use crate::driver::EngineAudioProcessor;

/// What the last ALSA open found: the device rates it planned with (as
/// [`DeviceRates::playable`] gives them; `None` without a probe) and, for
/// an open without a probe, the ladder entries the device refused before
/// the one it took: `refused` for a capability error (it cannot play
/// that), `transient` for a failure a later attempt may get past (busy,
/// gone during a hot-plug, a timeout). A fresh open would skip the refused
/// entries, so [`DesiredDspConfig::open_landing`] predicts it exactly.
/// Transient failures only hold for the negotiation the open was made for
/// (`generation`, which only an edit that changes negotiation advances,
/// [`DesiredDspConfig::next`]): such an edit tries them again, while the
/// RT thread's own checks and other edits (volume) do not reopen into them
/// over and over. Both only hold within the playback session the open was
/// made in (`session`, [`PlaybackSessions`]): a fresh stream start on
/// either sink tries every entry again, for the RT thread and the daemon
/// alike ([`Self::in_session`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NegotiatedKey {
    pub graph_rate: u32,
    pub period_out: Option<u32>,
    /// Actual main ALSA buffer capacity, in the same DAC frames as the period.
    pub buffer_out: Option<u32>,
    pub rates: Option<DeviceRates>,
    pub refused: Rungs,
    pub transient: Rungs,
    pub generation: u64,
    pub session: u64,
}

impl NegotiatedKey {
    /// The period the open actually negotiated, in DAC frames.
    pub fn with_period(self, period_out: u32) -> Self {
        Self {
            period_out: Some(period_out),
            ..self
        }
    }

    /// Record both ALSA results from the same open, before publishing the key.
    pub fn with_alsa_buffer(self, period_out: u32, buffer_out: u32) -> Self {
        Self {
            period_out: Some(period_out),
            buffer_out: Some(buffer_out),
            ..self
        }
    }

    /// The key of an open made in playback session `session`.
    pub fn with_session(self, session: u64) -> Self {
        Self { session, ..self }
    }

    /// The key as it holds in playback session `session`: an open from an
    /// earlier session keeps what it probed but no refusals (every entry
    /// gets another try).
    pub fn in_session(self, session: u64) -> Self {
        if self.session == session {
            self
        } else {
            Self {
                refused: Rungs::EMPTY,
                transient: Rungs::EMPTY,
                ..self
            }
        }
    }

    /// The entries a fresh open under `cfg` at `graph_rate` would skip.
    pub fn skipped(&self, cfg: DesiredDspConfig, graph_rate: u32) -> Rungs {
        if self.graph_rate != graph_rate {
            return Rungs::EMPTY;
        }
        let mut skipped = self.refused;
        if cfg.generation == self.generation {
            self.transient
                .as_slice()
                .iter()
                .for_each(|&q| skipped.push(q));
        }
        skipped
    }
}

/// The key of an open of `sink` at `graph_rate` under `cfg` on a device
/// that plays `rates` (`None`: no probe), from what the open took and saw
/// fail ([`crate::output_plan::RatioOpen`]).
pub fn negotiated_key(
    cfg: DesiredDspConfig,
    _sink: SinkChoice,
    graph_rate: u32,
    rates: Option<DeviceRates>,
    open: &crate::output_plan::RatioOpen,
) -> NegotiatedKey {
    let rungs = |list: &[RateRatio]| {
        let mut r = Rungs::EMPTY;
        list.iter().for_each(|&q| r.push(q));
        r
    };
    NegotiatedKey {
        graph_rate,
        period_out: None,
        buffer_out: None,
        rates,
        refused: rungs(&open.refused),
        transient: rungs(&open.transient),
        generation: cfg.generation,
        session: 0,
    }
}

/// Playback sessions: a new one starts whenever a sink starts streaming
/// (per sink, so a stream starting on one sink while the other streams
/// counts too). [`NegotiatedKey::in_session`] drops refusals from an
/// earlier one. The RT thread observes the streams and publishes the
/// session; the daemon reads it, so both predict the same open.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PlaybackSessions {
    dsp: bool,
    direct: bool,
    session: u64,
}

impl PlaybackSessions {
    /// The session after seeing the sinks' streaming flags.
    pub fn observe(&mut self, dsp: bool, direct: bool) -> u64 {
        if (dsp && !self.dsp) || (direct && !self.direct) {
            self.session = self.session.wrapping_add(1);
        }
        self.dsp = dsp;
        self.direct = direct;
        self.session
    }

    pub fn current(&self) -> u64 {
        self.session
    }
}

/// Pure decision function called by the RT thread (and the daemon): whether a
/// graph rate change, sink transition or DSP config update reopens ALSA, and
/// `Some(ratio)` for where a fresh open would land. The prediction follows
/// the real open plan ([`DesiredDspConfig::open_landing`] with the last
/// open's [`NegotiatedKey`]), so a fresh open and any sequence of edits, DSP
/// toggles and sink switches end at the same ratio, and an edit that would
/// land where the device already runs (a device that fell back, an entry only
/// in another format) never reopens. Where nothing lands (Direct or DSP off
/// at a rate the device does not play, without the engine leg) a device away
/// from ×1 is handed to control, which moves the graph to a native rate or
/// reports the error.
///
/// Allocation-free. The rules are in `docs/architecture.md` ("Sample rate
/// and clock").
#[inline]
pub fn decide_rt_reopen(
    rt_cfg: DesiredDspConfig,
    last_negotiated_key: Option<NegotiatedKey>,
    active_sink: SinkChoice,
    target_sink: SinkChoice,
    active_graph_rate: u32,
    cur_rate: u32,
    active_ratio: RateRatio,
) -> Option<RateRatio> {
    let rates = last_negotiated_key.and_then(|k| k.rates);
    if cur_rate != active_graph_rate {
        let landing = rt_cfg.open_landing(target_sink, cur_rate, rates, &Rungs::EMPTY);
        return Some(landing.unwrap_or(RateRatio::ONE));
    }
    let skipped = last_negotiated_key.map_or(Rungs::EMPTY, |k| k.skipped(rt_cfg, cur_rate));
    match rt_cfg.open_landing(target_sink, cur_rate, rates, &skipped) {
        Some(q) => (q != active_ratio).then_some(q),
        // Landing unavailable (not unchanged): bypass without the engine
        // leg cannot play away from x1, so hand the device to control.
        None => (!active_ratio.is_unity() || target_sink != active_sink).then_some(RateRatio::ONE),
    }
}

/// Readiness of the chain requested by a resume. Each backend decides when
/// to acknowledge the resume after the chain is ready.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResumeChainStatus {
    NoRequest,
    Waiting,
    Ready,
}

/// Check the installed chain for the resumed sink and ratio. An outer
/// `None` means there is no request; an inner `None` requests the chain
/// without a minimum sequence.
#[inline]
pub fn resume_chain_status(
    processor: &impl EngineAudioProcessor,
    sink: SinkChoice,
    ratio: RateRatio,
    request: Option<Option<u64>>,
) -> ResumeChainStatus {
    match request {
        None => ResumeChainStatus::NoRequest,
        Some(seq) if processor.is_chain_ready(sink, ratio, seq) => ResumeChainStatus::Ready,
        Some(_) => ResumeChainStatus::Waiting,
    }
}
