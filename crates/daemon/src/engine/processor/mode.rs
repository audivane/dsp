//! What plays for a sink and ratio: the mode, and whether a chain runs.

use super::chain::ActiveChain;
use super::{DaemonProcessor, PlayMode};
use audivane_protocol::RateRatio;
use audivane_protocol::ipc::SinkChoice;

impl DaemonProcessor {
    /// What `sink` plays at `ratio`: the DSP sink with DSP on plays the
    /// configured chain at any ratio; Direct and DSP off play the samples
    /// unchanged at x1 and only the resample-only chain away from it.
    pub fn mode(&self, sink: SinkChoice, ratio: RateRatio) -> PlayMode {
        if sink == SinkChoice::Dsp && self.dsp_enabled {
            PlayMode::Full
        } else if ratio.is_unity() {
            PlayMode::Bypass
        } else {
            PlayMode::ResampleOnly
        }
    }

    /// Whether `sink` plays through a chain at `ratio` (not [`PlayMode::Bypass`]).
    pub(super) fn chain_runs(&self, sink: SinkChoice, ratio: RateRatio) -> bool {
        self.mode(sink, ratio) != PlayMode::Bypass
    }

    /// Whether `chain` is what `sink` plays at `ratio` at the graph rate
    /// running now: the ratio and input rate are its identity (filters are
    /// tuned for the input rate), and the resample-only chain plays exactly
    /// in [`PlayMode::ResampleOnly`].
    pub(super) fn fits(&self, chain: &ActiveChain, sink: SinkChoice, ratio: RateRatio) -> bool {
        chain.ratio() == ratio
            && chain.input_rate().is_none_or(|r| r == self.active_rate)
            && chain.is_resample() == (self.mode(sink, ratio) == PlayMode::ResampleOnly)
    }

    /// Whether the active chain may play for `sink` at `ratio` (and complete
    /// a resume there).
    pub(crate) fn chain_fits(&self, sink: SinkChoice, ratio: RateRatio) -> bool {
        self.fits(&self.active_chain, sink, ratio)
    }

    /// Whether the active chain plays for `sink` at `ratio`: it fits, or it is
    /// the outgoing chain of a DSP toggle at the same ratio on the DSP sink (the
    /// DSP chain with DSP just turned off, or the resample-only chain with DSP
    /// just turned on) whose incoming chain is on its way
    /// ([`RtDspCmd::SetDspEnabledHolding`](super::RtDspCmd::SetDspEnabledHolding)). The outgoing chain stays audible, on
    /// the same input, until the incoming one has warmed up and taken over
    /// ([`Self::begin_swap`]), so the toggle never steps through silence or a
    /// cold filter. Without a chain on its way (PipeWire converts, after a
    /// reopen) it is silence until then. Readiness ([`Self::chain_fits`]) stays
    /// strict.
    pub(super) fn plays_active(&self, sink: SinkChoice, ratio: RateRatio) -> bool {
        self.chain_fits(sink, ratio)
            || (self.hold_outgoing
                && sink == SinkChoice::Dsp
                && !ratio.is_unity()
                && self.active_chain.ratio() == ratio
                && self
                    .active_chain
                    .input_rate()
                    .is_none_or(|r| r == self.active_rate)
                && !matches!(self.active_chain, ActiveChain::Bypass))
    }

    pub(super) fn is_dsp_live(
        &self,
        active_sink: SinkChoice,
        actual_ratio: RateRatio,
        is_streaming: bool,
    ) -> bool {
        is_streaming
            && self.chain_runs(active_sink, actual_ratio)
            && self.plays_active(active_sink, actual_ratio)
    }
}
