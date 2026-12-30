//! A lone wired clip on the chassis supply, rendered without the general
//! loop's per-sample lookups.
//!
//! The stage is the bank and one full-input clip group, on time (no
//! delay), with no drive follow. Each frame runs exactly what
//! [`Harmonics::process_series_sample`] runs for it: the series clamp, the
//! clip's input as it comes ([`Harmonics::reach_input`]), the bank in
//! place, then the clip's `0 + tick` added, on the envelope the chassis
//! holds for that frame. The channels, the envelope update and the flush
//! grid keep the general loop's order.

use super::FittedSupply;
use crate::harmonics::bank::ChebyshevBank;
use crate::harmonics::follow::SUB;
use crate::harmonics::layer::clip::ClipState;
use crate::harmonics::layer::clip::wired::WiredClip;
use crate::harmonics::layer::dispatch::LayerGroup;
use crate::harmonics::process::{clamp_reach, series_sample};
use crate::harmonics::{Harmonics, INPUT_LIMIT};

/// A stage whose chassis renders it this way: its bank, its clip and both
/// channels' clip states.
pub(super) struct WiredLeaf<'a> {
    pub(super) bank: &'a mut ChebyshevBank,
    pub(super) clip: WiredClip<'a>,
    pub(super) states: [&'a mut ClipState; 2],
}

impl Harmonics {
    /// Everything but the groups: a stereo stage of layers alone.
    pub(super) fn wired_stage(&self) -> bool {
        self.channels == 2
            && self.follow.is_none()
            && self.delay.is_none()
            && self.circuit.is_none()
            && self.series.is_empty()
            && self.shared_supply.is_none()
    }

    /// The stage as a [`WiredLeaf`] (`None`: any other shape).
    pub(super) fn wired_leaf(&mut self) -> Option<WiredLeaf<'_>> {
        if !self.wired_stage() {
            return None;
        }
        let Self { bank, groups, .. } = self;
        let [LayerGroup::Clip(group)] = groups.as_mut_slice() else {
            return None;
        };
        let (clip, states) = group.wired_stereo()?;
        Some(WiredLeaf { bank, clip, states })
    }
}

/// One frame of channel `c` in place on chassis envelope `envelope`: the
/// channel's chassis demand.
#[inline(always)]
pub(super) fn wired_frame(
    bank: &mut ChebyshevBank,
    c: usize,
    clip: &WiredClip<'_>,
    st: &mut ClipState,
    x: &mut f64,
    envelope: f64,
) -> f64 {
    let out = series_sample(x);
    let mut raw = [0.0];
    clamp_reach(out, &mut raw, INPUT_LIMIT);
    bank.run(c, out);
    let (y, demand) = clip.tick(st, envelope, raw[0]);
    out[0] += y;
    demand
}

impl FittedSupply {
    /// The general stereo loop on a [`WiredLeaf`]: left then right on the
    /// envelope, the envelope on their draw, the flush on the shared grid.
    pub(super) fn run_wired(&mut self, leaf: WiredLeaf<'_>, [left, right]: [&mut [f64]; 2]) {
        let WiredLeaf {
            bank,
            clip,
            states: [sl, sr],
        } = leaf;
        let frames = left.len().min(right.len());
        let mut start = 0;
        while start < frames {
            let until_flush = SUB - self.pos;
            let n = until_flush.min(frames - start);
            let end = start + n;
            for (l, r) in left[start..end].iter_mut().zip(&mut right[start..end]) {
                let mut draw = 0.0;
                draw += wired_frame(bank, 0, &clip, sl, l, self.envelope);
                draw += wired_frame(bank, 1, &clip, sr, r, self.envelope);
                self.envelope = self.next_envelope(self.envelope, draw);
            }
            if n == until_flush {
                for (c, st) in [&mut *sl, &mut *sr].into_iter().enumerate() {
                    bank.end_block(c);
                    clip.end_block(st);
                }
            }
            self.pos = (self.pos + n) % SUB;
            start = end;
        }
    }
}
