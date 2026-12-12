//! Upstream edits: filter state handover between chains and the fade at the
//! convolution's input.

use super::pipeline::Pipeline;
use super::tail::ChannelTail;
use super::{AbChain, Chain, MAX_CHANNELS};
use crate::Stage;
use crate::chain::workers::{Lane, LaneWork};
use crate::eq::biquad::Eq;
use crate::eq::dc_block::DcBlock;
use crate::harmonics::Harmonics;
use crate::harmonics::layer::input_hp::InputHighPass;
use crate::harmonics::process::InputHighPassSnapshot;
use crate::stereo::crossfeed::Crossfeed;
use std::f64::consts::PI;

/// The stages before the convolution of the chain an upstream edit
/// replaced (taken from it, with their state, at the takeover), and the
/// fade from their output to the new stages' at the convolution's input:
/// `(1 - g) * old + g * new`, `g` exactly 0 for `hold` input frames (the
/// new stages' fresh sections settle meanwhile, on the same input), then
/// a raised cosine over `len`. Inactive outside a fade; the stages stay
/// until the chain is dropped (off the audio thread).
#[derive(Default)]
pub(super) struct Outgoing {
    pub(super) dc_block: Option<DcBlock>,
    pub(super) crossfeed: Option<Crossfeed>,
    /// The whole EQ (a split pipeline without a matrix keeps each
    /// channel's in its lane: [`ChannelTail::out_eq`]).
    pub(super) eq: Option<Eq>,
    pub(super) pos: usize,
    pub(super) hold: usize,
    pub(super) len: usize,
    pub(super) active: bool,
}

/// A block's place in an upstream edit's fade: the frame it starts at,
/// the hold and the ramp's length ([`Outgoing`]).
pub(super) type FadeAt = (usize, usize, usize);

impl Outgoing {
    /// The fade's place for this block, advanced by `frames`; `None`
    /// outside a fade.
    pub(super) fn advance(&mut self, frames: usize) -> Option<FadeAt> {
        if !self.active {
            return None;
        }
        let at = (self.pos, self.hold, self.len);
        self.pos += frames;
        if self.pos >= self.hold + self.len {
            self.active = false;
        }
        Some(at)
    }
}

/// The fade weight of the new stages at frame `i` of a fade: exactly 0
/// through the hold, then a raised cosine to exactly 1 (from `hold + len`
/// on).
fn fade_weight(i: usize, hold: usize, len: usize) -> f64 {
    if i < hold {
        0.0
    } else if i - hold >= len {
        1.0
    } else {
        0.5 - 0.5 * (PI * (i - hold) as f64 / len as f64).cos()
    }
}

/// `new = (1 - g) * old + g * new` over a block at `at` in the fade (`g`
/// exactly 0 at the takeover and through the hold, exactly 1 after).
pub(super) fn mix_fade(new: &mut [f64], old: &[f64], at: FadeAt) {
    let (pos, hold, len) = at;
    for (i, (n, &o)) in new.iter_mut().zip(old).enumerate() {
        let g = fade_weight(pos + i, hold, len);
        *n = (1.0 - g) * o + g * *n;
    }
}

/// The whole pipeline's fade before the convolution, for a block: the
/// outgoing EQ on `fade_buf`, then `planar` faded from it. Nothing
/// outside a fade.
pub(super) fn fade_in(
    out: &mut Outgoing,
    fade_buf: &mut [Vec<f64>],
    planar: &mut [Vec<f64>],
    channels: usize,
    frames: usize,
) {
    let Some(at) = out.advance(frames) else {
        return;
    };
    if let Some(eq) = &mut out.eq {
        make_chans!(chans, fade_buf, channels, frames);
        eq.process(chans);
    }
    for (p, b) in planar.iter_mut().zip(fade_buf.iter()).take(channels) {
        mix_fade(&mut p[..frames], &b[..frames], at);
    }
}

/// The shortest fade of an upstream edit at the convolution's input
/// ([`Chain::take_over_upstream`]), ms: the chain swap's crossfade.
pub const UPSTREAM_FADE_MIN_MS: f64 = 10.0;
/// The longest hold before an upstream edit's ramp, ms: its fresh EQ
/// sections' settling time ([`SETTLE_TIME_CONSTANTS`] of the slowest), a
/// few seconds for a high-Q bell in the deep bass (20 Hz, Q 30: 3.3 s).
/// One that takes longer warms a new chain up instead.
pub const UPSTREAM_SETTLE_MAX_MS: f64 = 5_000.0;
/// Time constants a fresh section settles in, to -60 dB (`ln 1000`).
pub const SETTLE_TIME_CONSTANTS: f64 = 6.908;
/// The longest the IR's fade bound may ask for, ms (a large edit on an IR
/// with long ringing: it starts at once and is in within half a second).
pub const UPSTREAM_FADE_BOUND_MAX_MS: f64 = 500.0;

impl Pipeline {
    pub(super) fn settle_out_frames(&self) -> f64 {
        if self.has_conv {
            (SETTLE_TIME_CONSTANTS * self.fresh_decay * self.ratio.as_f64()).ceil()
        } else {
            0.0
        }
    }

    fn binaural_ear_gain(&self) -> [f64; 2] {
        self.crossfeed
            .as_ref()
            .map_or([1.0; 2], Crossfeed::binaural_ear_gain)
    }

    /// [`Chain::inherit_filter_state`] on this pipeline: unchanged stages
    /// before the convolution take `from`'s state ([`Eq::inherit_state`]).
    /// The convolution takes `from`'s only when its input is then the same
    /// signal (every stage before it taken over whole, no pitch shifter) and
    /// `copy` allows it: a fresh or edited stage before it starts with a
    /// transient a long IR would carry past the crossfade. A measured
    /// crossfeed's history is a convolution too, held to the same `copy` (it
    /// is part of [`Self::conv_bytes`]). Returns whether the convolution
    /// was handed over (true without one, a measured crossfeed's included).
    /// Real-time safe.
    pub(super) fn inherit_filter_state(&mut self, from: &mut Pipeline, copy: bool) -> bool {
        if self.channels != from.channels {
            return !self.has_conv;
        }
        if let (Some(next), Some(playing)) = (&mut self.harmonics, &mut from.harmonics) {
            next.inherit_supply_state(playing);
        }
        carry_input_high_passes(self, from);
        let (new_trim, old_trim) = (self.binaural_ear_gain(), from.binaural_ear_gain());
        let trimmed = new_trim != [1.0; 2] || old_trim != [1.0; 2];
        let mut same_input = self.pitch.is_none() && from.pitch.is_none();
        let mut decay = 0.0f64;
        let dc_kept = match (&mut self.dc_block, &from.dc_block) {
            (None, None) => true,
            (Some(d), Some(s)) => d.inherit_state(s),
            _ => false,
        };
        if !dc_kept {
            decay = self.dc_block.as_ref().map_or(0.0, DcBlock::decay_frames);
        }
        same_input &= dc_kept;
        let cf_kept = match (&mut self.crossfeed, &from.crossfeed) {
            (None, None) => true,
            (Some(d), Some(s)) => d.inherit_state(s, copy && (dc_kept || !trimmed)),
            _ => false,
        };
        let trim_ratio = if same_input && new_trim != old_trim {
            match (&self.crossfeed, &from.crossfeed) {
                (Some(d), Some(s))
                    if d.binaural_conv_inherited()
                        && d.binaural_width_if_compatible(s) == Some(true) =>
                {
                    Some(std::array::from_fn::<_, 2, _>(|ear| {
                        new_trim[ear] / old_trim[ear]
                    }))
                }
                _ => None,
            }
        } else {
            None
        };
        same_input &= cf_kept;
        let mut eq_decay = |d: &mut Option<Eq>, s: &Option<Eq>| match (d, s) {
            (None, None) => true,
            (Some(d), src) if self.has_conv && trimmed && !cf_kept => {
                // Clear any partial copy left by a refused fade. When
                // only gain changed, the same history scaled per ear
                // gives the EQ's exact state under the incoming trim.
                d.reset();
                let t = match (src, trim_ratio.as_ref()) {
                    (Some(s), Some(ratio)) => d.inherit_state_decay_scaled(s, ratio).1,
                    _ => d.decay_frames(),
                };
                decay = decay.max(t);
                false
            }
            (Some(d), Some(s)) => {
                let (whole, t) = d.inherit_state_decay(s);
                decay = decay.max(t);
                whole
            }
            (Some(d), None) => {
                decay = decay.max(d.decay_frames());
                false
            }
            (None, Some(_)) => false,
        };
        same_input &= eq_decay(&mut self.eq, &from.eq);
        // The lanes' EQs (a split pipeline without a matrix), only from
        // lanes no worker holds (a stalled one is still running: its state
        // is not the chain's).
        let lanes_fit = match (&mut self.split, &mut from.split) {
            (None, None) => true,
            (Some(d), Some(s)) => {
                let fits = !s.stalled
                    && d.lanes.len() == s.lanes.len()
                    && d.lanes.iter().all(Lane::is_idle)
                    && s.lanes.iter().all(Lane::is_idle);
                if fits {
                    for (dl, sl) in d.lanes.iter_mut().zip(s.lanes.iter_mut()) {
                        let (Some(dw), Some(sw)) = (dl.get_mut(), sl.get_mut()) else {
                            return !self.has_conv;
                        };
                        same_input &= dw.tails.len() == sw.tails.len();
                        for (dt, st) in dw.tails.iter_mut().zip(&mut sw.tails) {
                            same_input &= eq_decay(&mut dt.eq, &st.eq);
                            if let (Some(next), Some(playing)) =
                                (&mut dt.harm.harmonics, &mut st.harm.harmonics)
                            {
                                next.inherit_supply_state(playing);
                            }
                        }
                    }
                }
                fits
            }
            // One side split: the EQ and room filters must all be whole.
            (Some(split), None) | (None, Some(split)) => split.input_filters_whole(),
        };
        // What starts fresh, and how slowly it settles (lanes not taken
        // over: everything, as built).
        if lanes_fit {
            self.fresh_decay = decay;
        }
        if !self.has_conv {
            // A measured crossfeed's convolver rings like a room one: when
            // it is not taken over (a change, or over the copy budget), the
            // chain warms up for its tail ([`Self::tail_out`] counts it).
            let cf_conv = self
                .crossfeed
                .as_ref()
                .is_some_and(|c| c.is_binaural() && c.is_active());
            // Width and trim edits can keep the measured history, so the
            // swap can fade the edit without warming up the measured tail.
            let cf_tail_kept = self
                .crossfeed
                .as_ref()
                .is_some_and(Crossfeed::binaural_conv_inherited);
            return cf_kept || cf_tail_kept || !cf_conv;
        }
        if !(same_input && lanes_fit && copy) {
            return false;
        }
        self.conv_clean = false;
        let mut ok = true;
        if let Some(d) = &mut self.matrix {
            ok &= from.matrix.as_ref().is_some_and(|s| d.inherit_state(s));
        }
        if let Some(d) = &mut self.conv {
            ok &= from.conv.as_ref().is_some_and(|s| d.inherit_state(s));
        }
        if let (Some(d), Some(s)) = (&mut self.split, &mut from.split) {
            for (dl, sl) in d.lanes.iter_mut().zip(s.lanes.iter_mut()) {
                let (Some(dw), Some(sw)) = (dl.get_mut(), sl.get_mut()) else {
                    return false;
                };
                for (dt, st) in dw.tails.iter_mut().zip(&sw.tails) {
                    if let Some(d) = &mut dt.conv {
                        ok &= st.conv.as_ref().is_some_and(|s| d.inherit_state(s));
                    }
                }
            }
        }
        ok
    }

    /// Room history needs the same convolver and input grid, with idle
    /// lanes and no pending fade or pitch shifter. A live upstream fade
    /// also keeps the downstream stages and requires their matching layout.
    fn can_take_over(&mut self, from: &mut Pipeline, keep_output: bool) -> bool {
        let same_conv = match (&self.conv, &from.conv) {
            (None, None) => true,
            (Some(d), Some(s)) => d.can_inherit(s),
            _ => false,
        } && match (&self.matrix, &from.matrix) {
            (None, None) => true,
            (Some(d), Some(s)) => d.same_filter(s),
            _ => false,
        };
        let same_tail = |d: &ChannelTail, s: &ChannelTail| {
            (!keep_output
                || (d.up.is_some() == s.up.is_some()
                    && d.harm.harmonics.is_some() == s.harm.harmonics.is_some()
                    && d.out_input.len() == s.out_input.len()))
                && match (&d.conv, &s.conv) {
                    (None, None) => true,
                    (Some(d), Some(s)) => d.can_inherit(s),
                    _ => false,
                }
        };
        let same_split = match (&mut self.split, &mut from.split) {
            (None, None) => true,
            (Some(d), Some(s)) => {
                !s.stalled
                    && !d.stalled
                    && d.lanes.len() == s.lanes.len()
                    && (!keep_output
                        || d.overlap.as_ref().map(|o| o.block_frames)
                            == s.overlap.as_ref().map(|o| o.block_frames))
                    && d.all_idle()
                    && s.all_idle()
                    && !d.poisoned()
                    && !s.poisoned()
            }
            // Room history alone moves with whole input filters.
            (Some(split), None) | (None, Some(split)) => {
                !keep_output && split.input_filters_whole()
            }
        };
        self.has_conv == from.has_conv
            && self.channels == from.channels
            && self.ratio == from.ratio
            && self.pos == from.pos
            && (!keep_output
                || (self.latency_out == from.latency_out
                    && self.tail_out == from.tail_out
                    && self.up.is_some() == from.up.is_some()
                    && self.harmonics.is_some() == from.harmonics.is_some()))
            && (if keep_output {
                self.pitch.is_none() && from.pitch.is_none()
            } else {
                self.pitch.is_some() == from.pitch.is_some()
            })
            && !from.out.active
            && same_conv
            && same_split
            && self
                .split
                .as_mut()
                .zip(from.split.as_mut())
                .is_none_or(|(d, s)| {
                    // Idle (checked above): no worker holds either.
                    d.lanes.iter_mut().zip(s.lanes.iter_mut()).all(|(dl, sl)| {
                        dl.get_mut().zip(sl.get_mut()).is_some_and(|(dw, sw)| {
                            dw.tails.len() == sw.tails.len()
                                && dw.tails.iter().zip(&sw.tails).all(|(d, s)| same_tail(d, s))
                        })
                    })
                })
    }

    /// Move matched room convolvers and their bookkeeping between idle
    /// pipelines, leaving a complete chain for off-thread recycling.
    fn swap_room_convolution(&mut self, from: &mut Self) {
        std::mem::swap(&mut self.conv_clean, &mut from.conv_clean);
        std::mem::swap(&mut self.conv, &mut from.conv);
        std::mem::swap(&mut self.matrix, &mut from.matrix);
        if let (Some(d), Some(s)) = (&mut self.split, &mut from.split) {
            for (dl, sl) in d.lanes.iter_mut().zip(s.lanes.iter_mut()) {
                let (Some(dw), Some(sw)) = (dl.get_mut(), sl.get_mut()) else {
                    unreachable!("idle lanes (can_take_over)");
                };
                for (dt, st) in dw.tails.iter_mut().zip(sw.tails.iter_mut()) {
                    std::mem::swap(&mut dt.conv, &mut st.conv);
                }
            }
        }
    }

    /// [`Chain::take_over_upstream`] on this pipeline. The fade's weight
    /// stays exactly 0 for a hold of [`SETTLE_TIME_CONSTANTS`] time constants
    /// of the slowest fresh section (to -60 dB of its start-up: the fresh
    /// sections run on the live input meanwhile, unheard), then the edit
    /// fades in over `fade_min`, or as long as the IR's [`crate::convolution::fade_bound::FadeBound`] asks
    /// (no hold or fade when nothing before the convolution changed). False,
    /// with nothing of `from` changed, when it cannot
    /// ([`Self::can_take_over`]), the hold passes `settle_max` or no measured
    /// fade keeps the bound. A measured crossfeed must be able to keep its
    /// response history within `max_copy_bytes`. The ordinary swap warms
    /// a fresh response and its tail when this path refuses it. Real-time
    /// safe: moves, fixed copies and the bound's fixed sums.
    pub(super) fn take_over_upstream(
        &mut self,
        from: &mut Pipeline,
        fade_min: usize,
        settle_max: usize,
        max_copy_bytes: usize,
    ) -> bool {
        if !self.has_conv || self.fade_buf.len() != self.channels || !self.can_take_over(from, true)
        {
            return false;
        }
        let (new_trim, old_trim) = (self.binaural_ear_gain(), from.binaural_ear_gain());
        let trimmed = new_trim != [1.0; 2] || old_trim != [1.0; 2];
        // Preflight the measured history before copying any of it. A cold
        // measured response needs the ordinary swap's full ring warm-up.
        let binaural_width =
            if let Some(dst) = self.crossfeed.as_ref().filter(|cf| cf.is_binaural()) {
                if dst.state_bytes() > max_copy_bytes {
                    return false;
                }
                let Some(same_width) = from
                    .crossfeed
                    .as_ref()
                    .and_then(|src| dst.binaural_width_if_compatible(src))
                else {
                    return false;
                };
                Some(same_width)
            } else if trimmed {
                return false;
            } else {
                None
            };
        // The stages before the convolution: what runs unchanged carries
        // its state over; what changed starts fresh and fades in.
        let mut same = true;
        let mut decay = 0.0f64;
        let dc_kept = match (&mut self.dc_block, &from.dc_block) {
            (None, None) => true,
            (Some(d), Some(s)) => d.inherit_state(s),
            _ => false,
        };
        if !dc_kept {
            // The copied BRIR history would contain the old blocker's
            // output. A trim fade needs both responses on settled input.
            if trimmed {
                return false;
            }
            same = false;
            decay = decay.max(self.dc_block.as_ref().map_or(0.0, DcBlock::decay_frames));
        }
        // The hold covers a fresh filter or width pole. A measured
        // convolver's history is copied only after the fade is accepted.
        let cf_kept = binaural_width
            .map(|same_width| same_width && new_trim == old_trim)
            .unwrap_or_else(|| match (&mut self.crossfeed, &from.crossfeed) {
                (None, None) => true,
                (Some(d), Some(s)) => d.inherit_state(s, false),
                _ => false,
            });
        same &= cf_kept;
        let fresh_width = trimmed && binaural_width == Some(false);
        if !cf_kept && !trimmed {
            decay = decay.max(fade_min as f64 / SETTLE_TIME_CONSTANTS);
        }
        let trim_ratio: [f64; 2] = std::array::from_fn(|ear| new_trim[ear] / old_trim[ear]);
        let mut eq_step = |d: &mut Option<Eq>, s: &Option<Eq>| match (d, s) {
            (None, None) => {}
            (Some(d), Some(s)) if !fresh_width => {
                let (whole, t) = d.inherit_state_decay_scaled(s, &trim_ratio);
                same &= whole;
                decay = decay.max(t);
            }
            (Some(d), _) => {
                same = false;
                decay = decay.max(d.decay_frames());
            }
            (None, Some(_)) => same = false,
        };
        eq_step(&mut self.eq, &from.eq);
        if let (Some(d), Some(s)) = (&mut self.split, &mut from.split) {
            for (dl, sl) in d.lanes.iter_mut().zip(s.lanes.iter_mut()) {
                let (Some(dw), Some(sw)) = (dl.get_mut(), sl.get_mut()) else {
                    unreachable!("idle lanes (can_take_over)");
                };
                for (dt, st) in dw.tails.iter_mut().zip(&sw.tails) {
                    eq_step(&mut dt.eq, &st.eq);
                }
            }
        }
        // The hold: the fresh sections settle (to -60 dB) on the same
        // input before the ramp, so the new stages play what they would
        // had they run all along when they are faded in. Longer than
        // `settle_max`, or a section that does not decay: no takeover
        // (the edit warms a new chain up; nothing of `from` changed so
        // far). The ramp: the shortest fade, or what the IR's bound asks.
        // If width starts fresh, first let its pole settle, then allow
        // any fresh EQ sections fed by it to settle as well.
        let width_hold = if fresh_width { fade_min } else { 0 };
        let hold = width_hold as f64 + (SETTLE_TIME_CONSTANTS * decay).ceil();
        if !same && (hold.is_nan() || hold > settle_max as f64) {
            return false;
        }
        let hold = hold as usize;
        let mut len = fade_min.max(1);
        let mut chosen = None;
        if !same {
            let Some(bound) = self.fade_bound.as_deref() else {
                return false;
            };
            // Either EQ not kept at the fine points (a section too narrow
            // for them): refused.
            let (new, old) = (&self.up_resp, &from.up_resp);
            if new.len() != self.channels || old.len() != self.channels {
                return false;
            }
            if trimmed {
                let peaks = |cf: &Option<Crossfeed>| {
                    cf.as_ref()
                        .and_then(Crossfeed::binaural_untrimmed_peaks)
                        .expect("compatible measured stages")
                };
                let (old_peak, new_peak) = (peaks(&from.crossfeed), peaks(&self.crossfeed));
                let weights = |ear: usize| {
                    if fresh_width {
                        // With different width filters, bound the whole
                        // change by the sum of both trimmed row peaks.
                        (
                            0.0,
                            old_trim[ear] * old_peak[ear] + new_trim[ear] * new_peak[ear],
                        )
                    } else {
                        // Common BRIR and width, with a common DC filter
                        // (sine gain at most unity). Bound the EQ change
                        // and the trim change before multiplying them
                        // by the untrimmed row peak.
                        let peak = old_peak[ear].max(new_peak[ear]);
                        (
                            peak * old_trim[ear].max(new_trim[ear]),
                            peak * (old_trim[ear] - new_trim[ear]).abs(),
                        )
                    }
                };
                crate::convolution::fade_bound::weighted_edit_size(
                    old,
                    new,
                    weights,
                    &mut self.edit_buf,
                );
            } else {
                // A changed DC block or crossfeed: their part taken at
                // twice full scale (no response kept for them).
                let flat = if dc_kept && cf_kept { 0.0 } else { 2.0 };
                crate::convolution::fade_bound::edit_size(old, new, flat, &mut self.edit_buf);
            }
            let Some((l, t)) = bound.fade_len(&self.edit_buf) else {
                return false;
            };
            len = len.max(l);
            chosen = Some(t);
        }
        // A refused fade leaves the copy budget for the ordinary swap.
        if binaural_width.is_some()
            && let (Some(d), Some(s)) = (&mut self.crossfeed, &from.crossfeed)
        {
            d.inherit_state(s, true);
        }
        // The convolution and every stage after it: `from`'s.
        self.swap_room_convolution(from);
        std::mem::swap(&mut self.up, &mut from.up);
        std::mem::swap(&mut self.harmonics, &mut from.harmonics);
        // The Harmonics stages run on: their Source point's state goes with
        // them (its headroom as it plays, the need learnt; the same config).
        std::mem::swap(&mut self.source, &mut from.source);
        if let (Some(next), Some(playing)) = (&mut self.harm_tap, &mut from.harm_tap)
            && playing.on
        {
            next.on = true;
            std::mem::swap(&mut next.rings, &mut playing.rings);
            std::mem::swap(&mut next.ring_pos, &mut playing.ring_pos);
        }
        // `from`'s stages before it: the fade's outgoing ones.
        std::mem::swap(&mut self.out.dc_block, &mut from.dc_block);
        std::mem::swap(&mut self.out.crossfeed, &mut from.crossfeed);
        std::mem::swap(&mut self.out.eq, &mut from.eq);
        if let (Some(d), Some(s)) = (&mut self.split, &mut from.split) {
            // The queued samples and Harmonics state share one timeline.
            std::mem::swap(&mut d.overlap, &mut s.overlap);
            for (dl, sl) in d.lanes.iter_mut().zip(s.lanes.iter_mut()) {
                let (Some(dw), Some(sw)) = (dl.get_mut(), sl.get_mut()) else {
                    unreachable!("idle lanes (can_take_over)");
                };
                for (dt, st) in dw.tails.iter_mut().zip(sw.tails.iter_mut()) {
                    std::mem::swap(&mut dt.up, &mut st.up);
                    std::mem::swap(&mut dt.harm.harmonics, &mut st.harm.harmonics);
                    std::mem::swap(&mut dt.out_eq, &mut st.eq);
                }
            }
        }
        self.out.len = len;
        self.out.hold = hold;
        self.out.pos = 0;
        self.out.active = !same;
        self.fade_chosen = chosen.map(|t| (self.out.len, t));
        self.fade_hold = if same { 0 } else { hold };
        true
    }
}

impl Chain {
    fn same_upsampler(&self, from: &Chain) -> bool {
        self.config.upsampler == from.config.upsampler
            && (self.ratio.is_integer() || self.upsampler_hash() == from.upsampler_hash())
    }

    /// Carry the playing chain's filter state over to this one, which is
    /// about to warm up next to it for a swap. The stages before the
    /// convolution take what runs exactly as in `from` (unchanged DC
    /// block, each EQ channel's unchanged start; a changed section starts
    /// fresh, as in a new chain). The convolution, when its filter and its
    /// input are the same (every stage before it taken over whole) and its
    /// state is at most `max_copy_bytes`, takes `from`'s input history,
    /// pending output and place in its sliced work: this chain then plays on
    /// as `from` does, the IR's whole ring included. A measured crossfeed's
    /// state is part of that budget ([`Self::conv_state_bytes`] counts it):
    /// over it, both start fresh. Otherwise the convolution starts fresh and
    /// needs [`Self::conv_ring_frames`] of warm-up. Returns whether the
    /// convolution was handed over (true without one). Real-time safe:
    /// copies into this chain's own buffers, at most `max_copy_bytes` for
    /// the convolution.
    pub fn inherit_filter_state(&mut self, from: &mut Chain, max_copy_bytes: usize) -> bool {
        if self.passthrough {
            return true;
        }
        if from.passthrough {
            return !self.pipeline.has_conv;
        }
        let copy = self.pipeline.conv_bytes <= max_copy_bytes;
        self.pipeline.inherit_filter_state(&mut from.pipeline, copy)
    }

    /// At a silent swap boundary, take unchanged filters through room
    /// convolution from the retiring chain. Both chains must be aligned.
    /// The incoming circuit keeps its configuration and can inherit
    /// compatible state while the room history continues. Real-time safe:
    /// room and measured response buffers move, with small state copies.
    pub fn take_input_filter_state(&mut self, from: &mut Chain) -> bool {
        if self.pipeline.pitch.is_some()
            || from.pipeline.pitch.is_some()
            || !self.move_input_filters(from)
        {
            return false;
        }
        let (next, old) = (&mut self.pipeline, &mut from.pipeline);
        carry_input_high_passes(next, old);
        if let (Some(next), Some(old)) = (&mut next.harmonics, &mut old.harmonics) {
            next.inherit_supply_state(old);
        }
        if let (Some(next), Some(old)) = (&mut next.split, &mut old.split) {
            for (next, old) in next.lanes.iter_mut().zip(&mut old.lanes) {
                let (Some(next), Some(old)) = (next.get_mut(), old.get_mut()) else {
                    unreachable!("idle lanes (can_take_over)");
                };
                for (next, old) in next.tails.iter_mut().zip(&mut old.tails) {
                    if let (Some(next), Some(old)) =
                        (&mut next.harm.harmonics, &mut old.harm.harmonics)
                    {
                        next.inherit_supply_state(old);
                    }
                }
            }
        }
        true
    }

    fn move_input_filters(&mut self, from: &mut Chain) -> bool {
        let (c, f) = (&self.config, &from.config);
        let measured = self
            .pipeline
            .crossfeed
            .as_ref()
            .is_some_and(Crossfeed::is_binaural)
            && from
                .pipeline
                .crossfeed
                .as_ref()
                .is_some_and(Crossfeed::is_binaural);
        if self.passthrough
            || from.passthrough
            || self.sample_rate != from.sample_rate
            || self.max_block != from.max_block
            || c.dc_block != f.dc_block
            || c.pitch != f.pitch
            || (!measured && c.crossfeed != f.crossfeed)
            || c.eq != f.eq
            || c.convolution != f.convolution
        {
            return false;
        }
        let (d, s) = (&mut self.pipeline, &mut from.pipeline);
        // These filters are on the shared input grid, ahead of any
        // upsampler or circuit that may change the output latency.
        if !d.can_take_over(s, false) {
            return false;
        }
        // Installation also inherits the blocker's state. Leave it in the
        // outgoing chain so that copy cannot reset the incoming filter.
        let same_dc = match (&mut d.dc_block, &s.dc_block) {
            (None, None) => true,
            (Some(d), Some(s)) => d.inherit_state(s),
            _ => false,
        };
        if !same_dc {
            return false;
        }
        // The measured taps, width and trim must match. A change here
        // would mix old and new input inside the room convolver.
        match (&mut d.crossfeed, &mut s.crossfeed) {
            (None, None) => {}
            (Some(d), Some(s)) if measured => {
                if !d.take_binaural_state(s) {
                    return false;
                }
            }
            (Some(d), Some(s)) => {
                if !d.inherit_state(s, false) {
                    return false;
                }
                std::mem::swap(d, s);
            }
            _ => return false,
        }
        // The opaque pitch processor owns its complete stream history.
        // Same config, channel count, rate and build capacity were checked.
        std::mem::swap(&mut d.pitch, &mut s.pitch);
        d.swap_room_convolution(s);
        std::mem::swap(&mut d.eq, &mut s.eq);
        if let (Some(d), Some(s)) = (&mut d.split, &mut s.split) {
            for (dl, sl) in d.lanes.iter_mut().zip(s.lanes.iter_mut()) {
                let (Some(dw), Some(sw)) = (dl.get_mut(), sl.get_mut()) else {
                    unreachable!("idle lanes (can_take_over)");
                };
                for (dt, st) in dw.tails.iter_mut().zip(sw.tails.iter_mut()) {
                    std::mem::swap(&mut dt.eq, &mut st.eq);
                }
            }
        }
        d.fresh_decay = 0.0;
        true
    }

    /// At an overlap swap's silent boundary, also carry the compatible
    /// upsampler, Harmonics supply state, and any matching input queue.
    /// Returns the output frames of latency still needed by the fresh stages.
    pub fn take_stage_overlap_input_state(&mut self, from: &mut Chain) -> Option<usize> {
        if !self.move_input_filters(from) {
            return None;
        }
        let keep_up = self.same_upsampler(from) && self.config.output == from.config.output;
        let (d, s) = (&mut self.pipeline, &mut from.pipeline);
        let mut up_latency: f64 = 0.0;
        let mut move_up =
            |dst: &mut Option<Box<dyn crate::upsampling::presets::UpsamplerRuntime>>,
             src: &mut Option<Box<dyn crate::upsampling::presets::UpsamplerRuntime>>| {
                if keep_up {
                    std::mem::swap(dst, src);
                } else if let Some(up) = dst {
                    up_latency = up_latency.max(up.latency_out_exact());
                }
            };
        move_up(&mut d.up, &mut s.up);
        carry_input_high_passes(d, s);
        if let (Some(next), Some(old)) = (&mut d.harmonics, &mut s.harmonics) {
            next.inherit_supply_state(old);
        }
        let mut queue_latency = 0;
        let mut kept_queue = false;
        if let (Some(d), Some(s)) = (&mut d.split, &mut s.split) {
            {
                // move_input_filters checked that both sets of lanes are idle.
                // A split path keeps Harmonics in either its channel tails or
                // its overlap jobs, both in channel order.
                let mut next_tails = d.overlap.iter_mut().flat_map(|o| o.idle_tails_mut());
                let mut old_tails = s.overlap.iter_mut().flat_map(|o| o.idle_tails_mut());
                for (dl, sl) in d.lanes.iter_mut().zip(&mut s.lanes) {
                    let (Some(dw), Some(sw)) = (dl.get_mut(), sl.get_mut()) else {
                        unreachable!("idle lanes (move_input_filters)");
                    };
                    for (dt, st) in dw.tails.iter_mut().zip(&mut sw.tails) {
                        move_up(&mut dt.up, &mut st.up);
                        let next = next_tails.next().unwrap_or(&mut dt.harm);
                        let old = old_tails.next().unwrap_or(&mut st.harm);
                        if let (Some(next), Some(old)) = (&mut next.harmonics, &mut old.harmonics) {
                            next.inherit_supply_state(old);
                        }
                    }
                }
            }
            if let Some(overlap) = &mut d.overlap {
                kept_queue = keep_up
                    && s.overlap
                        .as_mut()
                        .is_some_and(|source| overlap.take_queued_input(source));
                queue_latency = overlap.unprimed_frames();
            }
        }
        if kept_queue
            && let (Some(next), Some(old)) = (&mut d.harm_tap, &mut s.harm_tap)
            && old.on
            && next.rings[0].len() == old.rings[0].len()
        {
            next.on = true;
            std::mem::swap(&mut next.rings, &mut old.rings);
            std::mem::swap(&mut next.ring_pos, &mut old.ring_pos);
        }
        let harmonics_latency = d.harm_tap.as_ref().map_or(0, |t| t.rings[0].len());
        let limiter_latency = self.limiter.as_ref().map_or(0, Stage::latency_frames);
        Some(up_latency.ceil() as usize + queue_latency + harmonics_latency + limiter_latency)
    }

    /// Take over `from`, the playing chain, for an edit of the stages
    /// before its convolution only (EQ, crossfeed, DC block): when the
    /// convolution and everything after it are the same (filter, upsampler,
    /// harmonics, limiter, output; no pitch shift), this chain takes
    /// `from`'s convolution, upsampler, harmonics, limiter and quantizer
    /// with their state (moved, nothing copied) and `from`'s stages before
    /// the convolution as the outgoing side of a fade at its input
    /// (held at the old side until the sections that start fresh settle,
    /// [`SETTLE_TIME_CONSTANTS`] time constants of the slowest, up to
    /// [`UPSTREAM_SETTLE_MAX_MS`]; then [`UPSTREAM_FADE_MIN_MS`] at least,
    /// or as long as the IR's [`crate::convolution::fade_bound::FadeBound`] asks for this edit, up to
    /// [`UPSTREAM_FADE_BOUND_MAX_MS`]). It plays on `from`'s output
    /// (without an upsampler or harmonics, whose filters reach ahead of
    /// their reported latency, its first `hold + latency + 1` output frames
    /// are `from`'s next, sample for sample; with one, the fade can show a
    /// little earlier: no frame count is promised), so it replaces `from`
    /// at once, no warm-up. Each tap of the IR hears the fade at its own
    /// delay, so it is close to a crossfade of the two chains' outputs only
    /// as the bound allows: an edit whose bound stays over
    /// [`crate::convolution::fade_bound::FADE_TRANSIENT_MAX`] at the longest fade is not
    /// taken over. `from` is left with stages of no use (drop it off the
    /// audio thread). `max_copy_bytes` bounds the state copied (a measured
    /// crossfeed's, [`Crossfeed::state_bytes`]). A measured stage whose
    /// history cannot be kept uses the ordinary swap path. False, with
    /// nothing of `from` changed, when it cannot take over.
    /// Real-time safe.
    pub fn take_over_upstream(&mut self, from: &mut Chain, max_copy_bytes: usize) -> bool {
        let (c, f) = (&self.config, &from.config);
        let same_after = !self.passthrough
            && !from.passthrough
            && self.channels == from.channels
            && self.sample_rate == from.sample_rate
            && self.max_block == from.max_block
            && self.ratio == from.ratio
            && c.convolution == f.convolution
            && self.same_upsampler(from)
            && c.harmonics == f.harmonics
            && c.limiter == f.limiter
            && c.output == f.output
            && !c.pitch.is_active()
            && !f.pitch.is_active()
            && self.limiter.is_some() == from.limiter.is_some();
        if !same_after {
            return false;
        }
        let ms = |ms: f64| (f64::from(self.sample_rate) * ms / 1000.0).round() as usize;
        let (min, max) = (ms(UPSTREAM_FADE_MIN_MS), ms(UPSTREAM_SETTLE_MAX_MS));
        if !self
            .pipeline
            .take_over_upstream(&mut from.pipeline, min, max, max_copy_bytes)
        {
            return false;
        }
        std::mem::swap(&mut self.limiter, &mut from.limiter);
        std::mem::swap(&mut self.quantizer, &mut from.quantizer);
        true
    }

    /// The last upstream takeover's fade ([`Self::take_over_upstream`]):
    /// its length (input frames) and the bound on how far it can take the
    /// output past both settings' ([`crate::convolution::fade_bound::FadeBound`], FS); `None` when nothing
    /// before the convolution changed.
    pub fn upstream_fade(&self) -> Option<(usize, f64)> {
        self.pipeline.fade_chosen
    }

    /// How long the stages before the convolution that start fresh take to
    /// settle ([`SETTLE_TIME_CONSTANTS`] of the slowest), output frames:
    /// what a chain warming up with a convolution waits for beside its
    /// ring (0 without a convolution). After
    /// [`Self::inherit_filter_state`], the sections it did not take over;
    /// before, all of them.
    pub fn settle_out_frames(&self) -> f64 {
        self.pipeline.settle_out_frames()
    }

    /// The last upstream takeover's hold before its ramp, input frames: its
    /// fresh EQ sections' settling time (0 when nothing changed).
    pub fn upstream_hold(&self) -> usize {
        self.pipeline.fade_hold
    }

    /// An upstream edit's fade ([`Self::take_over_upstream`]) is running.
    /// Another takeover waits for its end: it would fade from one side
    /// of a mix.
    pub fn upstream_fading(&self) -> bool {
        self.pipeline.out.active
    }

    /// [`Self::inherit_filter_state`] from an A/B pair's side A (A/B
    /// switched off keeps chain A).
    pub fn inherit_filter_state_from_ab(
        &mut self,
        from: &mut AbChain,
        max_copy_bytes: usize,
    ) -> bool {
        if self.passthrough {
            return true;
        }
        let copy = self.pipeline.conv_bytes <= max_copy_bytes;
        self.pipeline.inherit_filter_state(&mut from.a, copy)
    }
}

/// A channel's Harmonics, or its input high-pass history while a worker
/// owns the live stage.
enum ChannelHarmonics<'a> {
    Live(&'a mut Harmonics, usize),
    Saved(&'a InputHighPassSnapshot),
}

impl ChannelHarmonics<'_> {
    fn input_high_pass_of(&self, owner: &str) -> Option<(&InputHighPass, usize)> {
        match self {
            Self::Live(harmonics, c) => harmonics.input_high_pass_of(owner).map(|hp| (hp, *c)),
            Self::Saved(saved) => saved.filter(owner).map(|hp| (hp, 0)),
        }
    }
}

fn worker_harmonics<'a, W: LaneWork + 'static>(
    lane: &'a mut Lane<W>,
    saved: &'a InputHighPassSnapshot,
    harmonics: impl FnOnce(&mut W) -> Option<&mut Harmonics>,
) -> Option<ChannelHarmonics<'a>> {
    if !lane.is_idle() {
        return Some(ChannelHarmonics::Saved(saved));
    }
    if lane.is_poisoned() {
        return None;
    }
    lane.get_mut()
        .and_then(harmonics)
        .map(|harm| ChannelHarmonics::Live(harm, 0))
}

fn harmonics_of_channel(p: &mut Pipeline, c: usize) -> Option<ChannelHarmonics<'_>> {
    if let Some(harmonics) = &mut p.harmonics {
        return Some(ChannelHarmonics::Live(harmonics, c));
    }
    let split = p.split.as_mut()?;
    let saved = &split.input_hp[c];
    if let Some(jobs) = split.overlap.as_mut().and_then(|o| o.jobs.as_mut()) {
        return worker_harmonics(&mut jobs[c], saved, |job| job.tail.harmonics.as_mut());
    }
    // Invert the channel ranges assigned by Pipeline::split without
    // reading any other lane's work.
    let lanes = split.lanes.len();
    let lane = ((c + 1) * lanes - 1) / p.channels;
    let first_channel = lane * p.channels / lanes;
    worker_harmonics(&mut split.lanes[lane], saved, |work| {
        work.tails[c - first_channel].harm.harmonics.as_mut()
    })
}

/// Carry compatible input high-passes from the playing pipeline, wherever
/// Harmonics runs. Busy source lanes contribute their pre-dispatch history.
pub(super) fn carry_input_high_passes(d: &mut Pipeline, s: &mut Pipeline) {
    if d.channels != s.channels {
        return;
    }
    for c in 0..d.channels {
        if let (Some(ChannelHarmonics::Live(next, nc)), Some(old)) =
            (harmonics_of_channel(d, c), harmonics_of_channel(s, c))
        {
            next.inherit_input_high_pass(nc, &|owner| old.input_high_pass_of(owner));
        }
    }
}
