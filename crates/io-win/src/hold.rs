//! The measurement hold: keeps the DSP endpoint playing with no client.
//!
//! On Linux a measurement starts a silent PipeWire stream so the graph
//! (and the DAC) runs. Here the audio thread plays only while an endpoint
//! has a client, so a measurement holds the DSP endpoint "active" instead:
//! while any [`DspHold`] lives, the DSP endpoint counts as running and
//! plays silence when it has no frames.

use std::sync::atomic::{AtomicUsize, Ordering};

static HOLDS: AtomicUsize = AtomicUsize::new(0);

/// Keeps the DSP endpoint active while it lives.
#[must_use = "the hold ends when this is dropped"]
pub struct DspHold(());

impl DspHold {
    pub fn new() -> Self {
        HOLDS.fetch_add(1, Ordering::AcqRel);
        Self(())
    }
}

impl Default for DspHold {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for DspHold {
    fn drop(&mut self) {
        HOLDS.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Whether a hold is in place (read by the audio thread).
#[inline]
pub fn dsp_held() -> bool {
    HOLDS.load(Ordering::Acquire) > 0
}
