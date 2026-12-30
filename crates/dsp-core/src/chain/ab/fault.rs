//! Pair-wide mute survives worker recovery. Only a stream reset clears it.

use super::{AbChain, Pipeline};
#[cfg(all(
    feature = "coupled-fit",
    any(not(target_family = "wasm"), target_os = "wasi")
))]
use crate::coupled_fit::Fault;
#[cfg(not(all(
    feature = "coupled-fit",
    any(not(target_family = "wasm"), target_os = "wasi")
)))]
use std::convert::Infallible as Fault;

#[derive(Default)]
pub(super) struct Faults {
    codec: bool,
    speaker: Option<(usize, Fault)>,
}

impl Faults {
    pub(super) fn muted(&self) -> bool {
        self.codec || self.speaker.is_some()
    }

    // Capture upstream faults immediately after start, before finish borrows
    // the output buffers or a late worker causes the block to be discarded.
    pub(super) fn observe(&mut self, side: &Pipeline) {
        self.codec |= side.codec_fault;
        #[cfg(all(
            feature = "coupled-fit",
            any(not(target_family = "wasm"), target_os = "wasi")
        ))]
        if let Some(stage) = &side.speaker
            && let Some(fault) = stage.model.fault()
        {
            let valid = stage.model.valid_frames();
            if self.speaker.is_none_or(|(prior, _)| valid < prior) {
                self.speaker = Some((valid, fault));
            }
        }
    }

    pub(super) fn latch(
        &mut self,
        block: Self,
        out_frames: usize,
        ratio: audivane_protocol::RateRatio,
        pos: u64,
    ) -> usize {
        let was_muted = self.muted();
        self.codec |= block.codec;
        self.speaker = self.speaker.or(block.speaker);
        if was_muted || self.codec {
            0
        } else if let Some((valid, _)) = block.speaker {
            ratio.frames_out(pos, valid)
        } else {
            out_frames
        }
    }
}

impl AbChain {
    /// Either side failed to produce a valid codec packet since reset.
    pub fn codec_fault(&self) -> bool {
        self.faults.codec
    }

    /// Earliest speaker fault on either side since reset.
    #[cfg(all(
        feature = "coupled-fit",
        any(not(target_family = "wasm"), target_os = "wasi")
    ))]
    pub fn speaker_fault(&self) -> Option<Fault> {
        self.faults.speaker.map(|(_, fault)| fault)
    }
}
