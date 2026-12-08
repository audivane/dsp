//! The engine bypass resampler's fallback: the pairs held back on the open
//! device and the config that resumes without them.

use super::desired::DesiredDspConfig;
use super::rate_mask::RatePairMask;

/// An open whose engine bypass resampler chain is not there
/// ([`open_with_bypass_fallback`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BypassMiss {
    pub input: u32,
    pub output: u32,
    /// Its design is still running: the pair comes back when it is done
    /// ([`BypassHeld::designed`]). Else it failed, for good on this device.
    pub pending: bool,
    /// The engine's design epoch the negotiation ran in (bumped by an edit
    /// of what the designs depend on: device, output format, quantum,
    /// bypass mode). A hold from an older epoch is retired
    /// ([`BypassHeld::retire`]).
    pub epoch: u64,
}

/// What the engine tells the driver about its bypass designs
/// (the platform driver's `BypassNotifier`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BypassNote {
    /// The design of `input -> output` the driver waits for is done (`ok`:
    /// it builds).
    Designed { input: u32, output: u32, ok: bool },
    /// The designs now belong to `epoch`: what was asked for (or failed)
    /// before it no longer speaks for the pairs.
    Epoch(u64),
}

/// The engine bypass resampler's pairs the driver holds back on the open
/// device: the ones whose chain failed to build, and the ones whose design
/// is still running. Both fall back to PipeWire (the graph moves to a
/// native rate) until a design is done, or until the engine's design epoch
/// moves on (an edit made the designs obsolete: [`Self::retire`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BypassHeld {
    failed: RatePairMask,
    designing: RatePairMask,
    /// The design epoch of the holds ([`BypassMiss::epoch`]).
    epoch: u64,
}

impl BypassHeld {
    /// Nothing held (a new device).
    pub const NONE: Self = Self {
        failed: RatePairMask::ALL,
        designing: RatePairMask::ALL,
        epoch: 0,
    };

    /// The pairs the bypass mask keeps ([`DesiredDspConfig::keep_bypass`]).
    pub fn keep(self) -> RatePairMask {
        self.failed.intersect(self.designing)
    }

    /// Hold back the pair of `miss`. A miss from a newer epoch retires the
    /// older holds first; one from an older epoch is ignored.
    pub fn record(&mut self, miss: BypassMiss) {
        if miss.epoch < self.epoch {
            return;
        }
        self.retire(miss.epoch);
        if miss.pending {
            self.designing = self.designing.without(miss.input, miss.output);
        } else {
            self.failed = self.failed.without(miss.input, miss.output);
        }
    }

    /// The engine's designs moved on to `epoch`: holds from before it are
    /// void (their designs were dropped, or are for another output). Whether
    /// that released a pair.
    pub fn retire(&mut self, epoch: u64) -> bool {
        if epoch <= self.epoch {
            return false;
        }
        let held = self.keep() != Self::NONE.keep();
        *self = Self {
            epoch,
            ..Self::NONE
        };
        held
    }

    /// The design of `input -> output` is done (`ok`: it builds). Whether
    /// that changed what is held.
    pub fn designed(&mut self, input: u32, output: u32, ok: bool) -> bool {
        let before = *self;
        self.designing = self.designing.with(input, output);
        if !ok {
            self.failed = self.failed.without(input, output);
        }
        *self != before
    }
}

/// One entry point's open and negotiation, for
/// [`open_with_bypass_fallback`] (start-up, reacquire and reopen).
pub trait BypassOpen {
    type Output;
    type Negotiated;
    /// Open for `desired` (closing `previous`, the output of an attempt
    /// that fell back, first).
    fn open(
        &mut self,
        previous: Option<Self::Output>,
        desired: DesiredDspConfig,
    ) -> std::result::Result<Self::Output, String>;
    /// Build the chain for the open: what the engine says, and the pair
    /// when the engine bypass resampler's chain is not there.
    fn negotiate(
        &mut self,
        out: &Self::Output,
        desired: DesiredDspConfig,
    ) -> (Self::Negotiated, Option<BypassMiss>);
    /// A fractional DSP pair whose normal and emergency chains both refused
    /// to build. The open can try the next landing without resuming here.
    fn dsp_miss(&self, _out: &Self::Output, _result: &Self::Negotiated) -> Option<(u32, u32)> {
        None
    }

    /// Publish the rate policies for `desired` (the pair held back).
    fn republish(&mut self, desired: DesiredDspConfig);
}

/// Open and negotiate; when the engine bypass resampler's chain for the
/// open is not there (it failed to build, or its design is still
/// running), hold the pair back in `held`, republish the policies without
/// it, and open again: the open then plans a move to a native rate
/// (PipeWire resamples, the fallback). Nothing resumes at the missing pair.
/// `base` is the desired config for a mask of kept pairs. Returns the open,
/// its negotiation and the desired config it ran with.
pub fn open_with_bypass_fallback<T: BypassOpen>(
    t: &mut T,
    mut desired: DesiredDspConfig,
    held: &mut BypassHeld,
    base: impl Fn(RatePairMask) -> DesiredDspConfig,
) -> std::result::Result<(T::Output, T::Negotiated, DesiredDspConfig), String> {
    let mut previous = None;
    let mut dsp = desired.buildable;
    // Each retry removes a pair. The bound also covers a backend that
    // repeatedly returns a landing it was asked to skip.
    for _ in 0..super::rate_mask::MASK_OUTPUT_RATES.len() {
        let out = t.open(previous.take(), desired)?;
        let (negotiated, bypass_miss) = t.negotiate(&out, desired);
        if let Some(miss) = bypass_miss {
            held.record(miss);
        } else if let Some((input, output)) = t.dsp_miss(&out, &negotiated) {
            let next = dsp.without(input, output);
            if next == dsp {
                return Ok((out, negotiated, desired));
            }
            dsp = next;
        } else {
            return Ok((out, negotiated, desired));
        }
        let mut candidate = base(held.keep());
        candidate.buildable = candidate.buildable.intersect(dsp);
        desired = desired.next(candidate, true);
        t.republish(desired);
        previous = Some(out);
    }
    let out = t.open(previous.take(), desired)?;
    let (negotiated, _) = t.negotiate(&out, desired);
    Ok((out, negotiated, desired))
}

/// [`open_with_bypass_fallback`] for the control thread: `desired` (the
/// config it keeps and sends the RT thread) becomes the one the open ran
/// with, before anything resumes. Every entry point (start-up, reacquire,
/// reopen) goes through it: a fallback's config carries a newer
/// generation, and a control loop that kept the older one would publish
/// policies with the held pair in them and send the RT thread updates it
/// refuses ([`rt_takes`]), so the pair would reopen and fall back again.
pub fn open_and_keep<T: BypassOpen>(
    t: &mut T,
    desired: &mut DesiredDspConfig,
    held: &mut BypassHeld,
    base: impl Fn(RatePairMask) -> DesiredDspConfig,
) -> std::result::Result<(T::Output, T::Negotiated), String> {
    let (out, negotiated, ran) = open_with_bypass_fallback(t, *desired, held, base)?;
    *desired = ran;
    Ok((out, negotiated))
}

/// The control thread hears from the engine ([`BypassNote`]): a design it
/// waits for is done, or the design epoch moved on (an edit dropped the
/// designs a held pair waited for: the pair is released, so the policies
/// offer it again and the next open asks for its new design). `desired`
/// follows what is held now. Whether it changed (the RT thread and the
/// rate policies need the update).
pub fn bypass_note(
    desired: &mut DesiredDspConfig,
    held: &mut BypassHeld,
    note: BypassNote,
    base: impl Fn(RatePairMask) -> DesiredDspConfig,
) -> bool {
    let changed = match note {
        BypassNote::Designed { input, output, ok } => held.designed(input, output, ok),
        BypassNote::Epoch(epoch) => held.retire(epoch),
    };
    if !changed {
        return false;
    }
    *desired = desired.next(base(held.keep()), false);
    true
}

/// The RT thread takes a desired config `cfg` (an update, or the one a
/// resume carries) over the one it runs, `rt`, unless `cfg` is older.
pub fn rt_takes(rt: &DesiredDspConfig, cfg: &DesiredDspConfig) -> bool {
    cfg.generation >= rt.generation
}
