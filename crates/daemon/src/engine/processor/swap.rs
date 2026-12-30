//! Chain swaps: the transition the processor runs from the playing chain to
//! a rebuilt one, at equal latencies (crossfade) or not (fade out, switch,
//! fade in).

use super::block::{chunk_in_cap, out_rate};
use super::chain::{ActiveChain, DspIn, handover_budget, warm_ring_cap};
use super::{DaemonProcessor, PlayMode};
use crate::control::cpu_budget::RT_BUDGET;
use audivane_dsp_core::level::gain::StereoGainRamp;
use audivane_protocol::RateRatio;
use audivane_protocol::ipc::{AbSide, SinkChoice};
use std::f64::consts::PI;
use std::sync::atomic::Ordering;

pub(crate) const SWAP_CROSSFADE_MS: usize = 10;
pub(crate) const SWAP_FADE_HALF_MS: usize = 5;

/// The transition between two warmed chains.
pub(crate) enum SwapFade {
    Crossfade,
    ThroughSilence,
}

impl SwapFade {
    #[inline]
    pub(crate) fn for_latencies(first: usize, second: usize) -> Self {
        if first == second {
            Self::Crossfade
        } else {
            Self::ThroughSilence
        }
    }
}

/// Active chain-swap state machine. At most two chains render a block on
/// the RT thread:
/// - `Warming`: feeds the same `dsp_in` into `new_chain` in parallel while
///   `active_chain` serves audio until `new_chain` has emitted at least
///   `latency_out_frames + settling_margin` output frames.
/// - `Crossfading`: when `old_lat == new_lat`, equal-latency raised-cosine
///   crossfade over 10 ms.
/// - `FadeOutOld` -> `FadeInNew`: when `old_lat != new_lat`, smoothly fades
///   `old` to zero over 5 ms (keeping `pending_new` warmed in parallel), switches
///   at zero without comb-filtering, then fades `new` in over 5 ms.
/// - `SerialFadeOut` -> `SerialFadeIn`: push-pull tube circuits switch at a silent
///   block boundary, then warm the incoming chain under silence.
pub(crate) enum SwapPhase {
    Idle,
    Warming {
        new_chain: ActiveChain,
        generation: u64,
        swap_seq: u64,
        target_frames: usize,
        warmed_frames: usize,
        crossfade: bool,
    },
    Crossfading {
        fading_old: ActiveChain,
        fade_pos: usize,
        fade_len: usize,
    },
    FadeOutOld {
        pending_new: ActiveChain,
        generation: u64,
        swap_seq: u64,
        fade_pos: usize,
        fade_len: usize,
    },
    FadeInNew(OutFade),
    SerialFadeOut {
        pending_new: ActiveChain,
        generation: u64,
        swap_seq: u64,
        fade: OutFade,
    },
    SerialFadeIn(SerialFadeIn),
}

/// A raised-cosine fade on the output, `pos` of `len` frames done, from
/// gain `from` (a fade can start where another one stopped).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct OutFade {
    pos: usize,
    len: usize,
    from: f64,
}

impl OutFade {
    pub(crate) fn new(len: usize, from: f64) -> Self {
        Self {
            pos: 0,
            len: len.max(1),
            from,
        }
    }

    pub(super) fn after_frames(mut self, frames: usize) -> Self {
        self.pos = frames;
        self
    }

    pub(crate) fn frames(&self) -> usize {
        self.len
    }

    /// `0.5 + 0.5 cos(π t)`: 1 at `t = 0`, 0 at `t = 1`.
    fn down(t: f64) -> f64 {
        0.5 + 0.5 * (PI * t.clamp(0.0, 1.0)).cos()
    }

    /// The gain a fade-out has reached.
    fn out_gain(&self) -> f64 {
        self.from * Self::down(self.pos as f64 / self.len as f64)
    }

    /// The gain a fade-in has reached.
    fn in_gain(&self) -> f64 {
        self.from + (1.0 - self.from) * (1.0 - Self::down(self.pos as f64 / self.len as f64))
    }

    pub(crate) fn hold_out(&self, out: &mut [i32], channels: usize) {
        let gain = self.out_gain();
        for frame in out.chunks_exact_mut(channels) {
            scale_frame(frame, gain);
        }
    }

    /// Fade `out` (interleaved) down. A block that reaches the end goes to
    /// silence at its own last frame (so the switch is at a block edge).
    /// Returns whether it reached silence.
    pub(crate) fn apply_out(&mut self, out: &mut [i32], channels: usize) -> bool {
        let frames = out.len() / channels.max(1);
        let last = self.pos + frames >= self.len;
        let w0 = self.out_gain();
        for (i, frame) in out.chunks_exact_mut(channels.max(1)).enumerate() {
            let w = if last {
                w0 * Self::down((i + 1) as f64 / frames as f64)
            } else {
                self.from * Self::down((self.pos + i + 1) as f64 / self.len as f64)
            };
            scale_frame(frame, w);
        }
        self.pos += frames;
        last
    }

    /// Fade `out` up. Returns whether it reached full gain.
    pub(super) fn apply_in(&mut self, out: &mut [i32], channels: usize) -> bool {
        for frame in out.chunks_exact_mut(channels.max(1)) {
            if self.pos >= self.len {
                break;
            }
            self.pos += 1;
            scale_frame(frame, self.in_gain());
        }
        self.pos >= self.len
    }
}

/// Warm the newly installed chain in real time under silence, then fade
/// it up as soon as its history is ready, including within a block.
pub(crate) struct SerialFadeIn {
    warm_frames: usize,
    fade: OutFade,
}

impl SerialFadeIn {
    pub(crate) fn new(chain: &mut ActiveChain, warm_frames: usize, fade_in_len: usize) -> Self {
        chain.set_limiter_audible(warm_frames == 0);
        Self {
            warm_frames,
            fade: OutFade::new(fade_in_len, 0.0),
        }
    }

    pub(crate) fn recover(fade_out: OutFade) -> Self {
        Self {
            warm_frames: 0,
            fade: OutFade::new(fade_out.frames(), fade_out.out_gain()),
        }
    }

    pub(crate) fn restart(&mut self, chain: &mut ActiveChain, ring_cap: usize) {
        *self = Self::new(chain, chain.cold_warm_frames(ring_cap), self.fade.frames());
    }

    pub(crate) fn apply(
        &mut self,
        chain: &mut ActiveChain,
        out: &mut [i32],
        channels: usize,
    ) -> bool {
        let muted = self.warm_frames.min(out.len() / channels);
        if muted > 0 {
            out[..muted * channels].fill(0);
            self.warm_frames -= muted;
            if self.warm_frames == 0 {
                chain.set_limiter_audible(true);
            }
        }
        self.fade.apply_in(&mut out[muted * channels..], channels)
    }
}

fn scale_frame(frame: &mut [i32], w: f64) {
    for x in frame {
        *x = (f64::from(*x) * w)
            .round()
            .clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32;
    }
}

/// The DSP sink's transition between what it plays: one at a time, driven
/// by [`DaemonProcessor::poll_updates`](audivane_io_core::driver::EngineAudioProcessor::poll_updates) and `process_block`, and ended in
/// one place ([`DaemonProcessor::complete_transition`]), also by a reset
/// or a stop that cuts it short.
#[derive(Debug)]
pub(super) enum Transition {
    Idle,
    /// Fading out before a switch, then `toggle` applies (and, after an
    /// output fade, the held swap installs). `out: Some`: the chain leaves
    /// with the switch (DSP off at x1, a passthrough chain under the
    /// stage), so the processor fades its rendered output, a delayed
    /// chain's included. `None`: the chain stays (DSP off away from x1);
    /// the stage fades on the source side and the switch follows its stop.
    FadingOut {
        toggle: Option<(bool, bool)>,
        out: Option<OutFade>,
    },
    /// After the switch (or a stop of the stage): the output fades in.
    FadingIn(OutFade),
}

impl DaemonProcessor {
    /// Take the queued swaps into [`Self::held_swap`], latest wins, as far
    /// as the recycle queue can retire the ones passed over (one slot stays
    /// for the chain the winner replaces).
    pub(super) fn take_swaps(&mut self) {
        loop {
            let need = if self.held_swap.is_some() { 2 } else { 1 };
            if self.recycle_capacity() < need {
                break;
            }
            let Ok(newer) = self.swap_rx.pop() else {
                break;
            };
            self.newest_queued_seq = self.newest_queued_seq.max(newer.swap_seq);
            let requested = self.requested_swap();
            if requested != 0 && newer.swap_seq < requested {
                self.push_recycle(newer.chain);
                continue;
            }
            if let Some(old) = self.held_swap.replace(newer) {
                self.push_recycle(old.chain);
            }
        }
    }

    /// A change that has not taken over can still be superseded. If its
    /// outgoing fade already started, bring the playing path back from
    /// the gain it actually reached.
    pub(super) fn discard_superseded_swap(&mut self, ratio: RateRatio) {
        let requested = self.requested_swap();
        let (seq, outgoing_gain) = match &self.swap_phase {
            SwapPhase::Warming { swap_seq, .. } => (*swap_seq, None),
            SwapPhase::FadeOutOld {
                swap_seq,
                fade_pos,
                fade_len,
                ..
            } => (
                *swap_seq,
                Some(OutFade::down(*fade_pos as f64 / *fade_len as f64)),
            ),
            SwapPhase::SerialFadeOut { swap_seq, fade, .. } => (*swap_seq, Some(fade.out_gain())),
            _ => return,
        };
        if seq >= requested || self.recycle_capacity() < 2 {
            return;
        }
        let restore = outgoing_gain
            .filter(|&gain| gain < 1.0)
            .map_or(SwapPhase::Idle, |gain| {
                SwapPhase::FadeInNew(OutFade::new(
                    self.fade_len_for(SWAP_FADE_HALF_MS, ratio),
                    gain,
                ))
            });
        let obsolete = std::mem::replace(&mut self.swap_phase, restore);
        if let SwapPhase::Warming { new_chain, .. }
        | SwapPhase::FadeOutOld {
            pending_new: new_chain,
            ..
        }
        | SwapPhase::SerialFadeOut {
            pending_new: new_chain,
            ..
        } = obsolete
        {
            self.push_recycle(new_chain);
        }
    }

    /// Decide the transition for this update: a toggle that arrived (`toggle`),
    /// the swap in hand (already coalesced), and what plays. DSP off at x1, or a
    /// passthrough chain under a playing stage, drops the chain: its output fades
    /// first. DSP off away from x1 with the stage playing fades the stage (the
    /// chain stays). Anything else applies at once, and takes back a fade that no
    /// longer has a reason.
    pub(super) fn plan_transition(
        &mut self,
        toggle: Option<(bool, bool)>,
        sink: SinkChoice,
        ratio: RateRatio,
        streaming: bool,
    ) {
        let toggle = match (&self.transition, toggle) {
            (_, Some(t)) => Some(t),
            (Transition::FadingOut { toggle, .. }, None) => *toggle,
            _ => None,
        };
        // Nothing to switch: a toggle to the state it is in.
        let toggle = toggle
            .filter(|(en, holding)| *en != self.dsp_enabled || *holding != self.hold_outgoing);
        let target_on = toggle.map_or(self.dsp_enabled, |t| t.0);
        let chain_audible = streaming
            && sink == SinkChoice::Dsp
            && self.dsp_enabled
            && !matches!(self.active_chain, ActiveChain::Bypass);
        let full = self.mode(sink, ratio) == PlayMode::Full;
        let stage_plays = self.vs.plays_now(streaming, full);
        let passthrough = matches!(
            self.held_swap.as_ref().map(|s| &s.chain),
            Some(ActiveChain::Bypass)
        );
        let leaves =
            chain_audible && ratio.is_unity() && (!target_on || (passthrough && stage_plays));
        let stage_fade = !leaves && !target_on && self.dsp_enabled && stage_plays;
        if leaves {
            let len = self.fade_len_for(SWAP_FADE_HALF_MS, ratio);
            let out = match std::mem::replace(&mut self.transition, Transition::Idle) {
                Transition::FadingOut { out: Some(f), .. } => f,
                Transition::FadingIn(f) => OutFade::new(len, f.in_gain()),
                _ => OutFade::new(len, 1.0),
            };
            self.vs.prepare_cut();
            self.transition = Transition::FadingOut {
                toggle,
                out: Some(out),
            };
        } else if stage_fade {
            if !matches!(self.transition, Transition::FadingOut { out: None, .. }) {
                self.cancel_out_fade();
            }
            self.vs.request_suspend(streaming);
            self.transition = Transition::FadingOut { toggle, out: None };
        } else {
            match &self.transition {
                Transition::FadingOut { out: None, .. } if !self.vs.cancel_stop() => {
                    // The stage is already fading: it stops, and nothing
                    // is switched after it.
                    self.transition = Transition::FadingOut {
                        toggle: None,
                        out: None,
                    };
                }
                Transition::FadingOut { .. } => self.cancel_out_fade(),
                _ => {}
            }
            if let Some((en, holding)) = toggle {
                self.apply_dsp_enabled(en, holding);
            }
        }
    }

    /// Take back an output fade-out: back up from where it got (a fade
    /// that had not started is simply dropped).
    pub(super) fn cancel_out_fade(&mut self) {
        self.vs.cancel_cut();
        self.transition = match std::mem::replace(&mut self.transition, Transition::Idle) {
            Transition::FadingOut { out: Some(f), .. } if f.pos > 0 => {
                Transition::FadingIn(OutFade::new(f.len, f.out_gain()))
            }
            Transition::FadingIn(f) => Transition::FadingIn(f),
            _ => Transition::Idle,
        };
    }

    /// The one place a fade-out ends, at its switch or cut short (a reset,
    /// nothing streaming, the stage's stop ended elsewhere): the toggle
    /// applies; after an output fade the stage stops and the held swap
    /// installs at once (nothing is audible). `fade_in`: the output fades
    /// in after it.
    pub(super) fn complete_transition(&mut self, fade_in: bool, ratio: RateRatio) {
        let Transition::FadingOut { toggle, out } =
            std::mem::replace(&mut self.transition, Transition::Idle)
        else {
            if !fade_in {
                self.transition = Transition::Idle;
            }
            return;
        };
        if let Some((en, holding)) = toggle {
            self.apply_dsp_enabled(en, holding);
        }
        if out.is_some() {
            self.vs.cut();
            self.install_held_swap();
        }
        if fade_in {
            self.start_fade_in(ratio);
        }
    }

    pub(super) fn start_fade_in(&mut self, ratio: RateRatio) {
        self.transition = Transition::FadingIn(OutFade::new(
            self.fade_len_for(SWAP_FADE_HALF_MS, ratio),
            0.0,
        ));
    }

    /// Install the held swap now (a switch at silence, or a reset): any
    /// swap phase in progress is settled first.
    pub(super) fn install_held_swap(&mut self) {
        let Some(swap) = self.held_swap.take() else {
            return;
        };
        self.settle_swap_phase();
        let mut chain = swap.chain;
        self.prepare_incoming(&mut chain);
        let old = self.install_chain(chain);
        self.set_active_swap(swap.generation, swap.swap_seq);
        self.push_recycle(old);
    }

    /// End a swap phase at once: the incoming chain installs, the outgoing
    /// one retires.
    pub(super) fn settle_swap_phase(&mut self) {
        let phase = std::mem::replace(&mut self.swap_phase, SwapPhase::Idle);
        match phase {
            SwapPhase::Idle | SwapPhase::FadeInNew(_) => {}
            SwapPhase::SerialFadeIn(_) => self.active_chain.set_limiter_audible(true),
            SwapPhase::Warming {
                new_chain,
                generation,
                swap_seq,
                ..
            }
            | SwapPhase::FadeOutOld {
                pending_new: new_chain,
                generation,
                swap_seq,
                ..
            }
            | SwapPhase::SerialFadeOut {
                pending_new: new_chain,
                generation,
                swap_seq,
                ..
            } => {
                let old = self.install_chain(new_chain);
                self.set_active_swap(generation, swap_seq);
                self.push_recycle(old);
            }
            SwapPhase::Crossfading { fading_old, .. } => {
                self.push_recycle(fading_old);
            }
        }
    }
}

impl DaemonProcessor {
    pub(super) fn clear_unadvanceable_swap_phase(
        &mut self,
        active_sink: SinkChoice,
        actual_ratio: RateRatio,
        is_streaming: bool,
    ) {
        let dsp_live = self.is_dsp_live(active_sink, actual_ratio, is_streaming);
        let phase_ratio_matches = match &self.swap_phase {
            SwapPhase::Idle | SwapPhase::FadeInNew(_) | SwapPhase::SerialFadeIn(_) => true,
            SwapPhase::Warming { new_chain, .. } => new_chain.ratio() == actual_ratio,
            SwapPhase::Crossfading { fading_old, .. } => fading_old.ratio() == actual_ratio,
            SwapPhase::FadeOutOld { pending_new, .. }
            | SwapPhase::SerialFadeOut { pending_new, .. } => pending_new.ratio() == actual_ratio,
        };
        if dsp_live && phase_ratio_matches {
            return;
        }
        match &self.swap_phase {
            SwapPhase::Idle => {}
            SwapPhase::FadeInNew(_) | SwapPhase::SerialFadeIn(_) => self.settle_swap_phase(),
            _ if self.recycle_capacity() >= 1 => self.settle_swap_phase(),
            _ => {}
        }
    }

    pub(super) fn fade_len_for(&self, ms: usize, ratio: RateRatio) -> usize {
        let out_rate = out_rate(self.active_rate, ratio) as usize;
        ((out_rate * ms) / 1000).max(64)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn begin_swap(
        &mut self,
        mut new_chain: ActiveChain,
        generation: u64,
        swap_seq: u64,
        crossfade: bool,
        active_sink: SinkChoice,
        actual_ratio: RateRatio,
        is_streaming: bool,
    ) {
        self.prepare_incoming(&mut new_chain);

        // A chain of the other kind (resample-only vs DSP) takes over
        // smoothly only when it is what the sink plays now (a DSP toggle at
        // the same ratio): the outgoing chain keeps playing while it warms
        // up, then they crossfade (or fade through silence when their
        // latencies differ). Otherwise it is installed at once.
        let same_kind = self.active_chain.is_resample() == new_chain.is_resample();
        let same_ratio = self.active_chain.ratio() == new_chain.ratio()
            && (same_kind || self.fits(&new_chain, active_sink, actual_ratio));
        let dsp_live = self.is_dsp_live(active_sink, actual_ratio, is_streaming);

        // If audio/DSP is not currently live (idle, Direct, bypass, or ratio changed
        // between chains), promote the new chain immediately without warming or fading.
        if !dsp_live || !same_ratio {
            let old = self.install_chain(new_chain);
            self.set_active_swap(generation, swap_seq);
            self.push_recycle(old);
            self.swap_phase = SwapPhase::Idle;
            return;
        }

        // An edit before an unchanged convolution: the new chain takes the
        // playing one over in place (its convolution and later stages, with
        // their state) and fades the edit in at the convolution's input,
        // so its first outputs are the playing chain's next: it replaces it
        // now, no warm-up, no crossfade after. Not when the IR's fade bound
        // refuses the edit (it warms up below), nor when the state it would
        // copy is over the period's budget.
        let load_edit = new_chain.load_edit_from(&self.active_chain);
        let seeded = new_chain.seed_load_from(&self.active_chain);
        let outgoing_load = self.outgoing_render_load();
        let incoming_load = new_chain.swap_load();
        let takeover_budget = self.copy_budget(actual_ratio, outgoing_load.max(incoming_load));
        if !seeded && new_chain.take_over_upstream(&mut self.active_chain, takeover_budget) {
            if new_chain.is_resample() != self.dsp_enabled {
                self.hold_outgoing = false;
            }
            // A chain installed (a measurement faults on it), its fade
            // heard as a swap ([`Self::chain_swapping`]).
            self.chain_installs = self.chain_installs.wrapping_add(1);
            self.fractional_rungs.store(
                new_chain.fractional_rungs(),
                std::sync::atomic::Ordering::Release,
            );
            let old = std::mem::replace(&mut self.active_chain, new_chain);
            self.set_active_swap(generation, swap_seq);
            self.push_recycle(old);
            self.swap_phase = SwapPhase::Idle;
            return;
        }

        let needs_serial = self.active_chain.needs_serial_circuit_handover()
            || new_chain.needs_serial_circuit_handover();
        // Estimate a second similar path from the measured single-chain load.
        let can_overlap = self
            .processing_load
            .is_some_and(|load| 2.0 * load <= RT_BUDGET)
            && !self.active_chain.uses_stage_overlap()
            && !new_chain.uses_stage_overlap();
        let combined = outgoing_load + incoming_load;
        if self.active_chain.expert_active()
            || new_chain.expert_active()
            || combined > RT_BUDGET
            || same_kind
                && if load_edit {
                    !can_overlap
                } else {
                    needs_serial
                }
        {
            self.begin_serial_swap(new_chain, generation, swap_seq, actual_ratio);
            return;
        }

        // A chain of the other kind always warms up: a short rational
        // minimum-phase kernel can have a latency rounded to zero.
        let budget = self.copy_budget(actual_ratio, combined);
        let target_frames = new_chain.handover_warm_frames(
            &mut self.active_chain,
            budget,
            warm_ring_cap(self.active_rate, actual_ratio),
            out_rate(self.active_rate, actual_ratio),
            !same_kind || load_edit,
        );

        if target_frames == 0 {
            self.promote_warmed_chain(new_chain, generation, swap_seq, crossfade);
        } else {
            new_chain.set_limiter_audible(false);
            self.swap_phase = SwapPhase::Warming {
                new_chain,
                generation,
                swap_seq,
                target_frames,
                warmed_frames: 0,
                crossfade,
            };
        }
    }

    pub(super) fn outgoing_render_load(&self) -> f64 {
        self.active_chain
            .swap_load()
            .max(self.processing_load.unwrap_or(0.0))
    }

    pub(super) fn copy_budget(&self, ratio: RateRatio, render_load: f64) -> usize {
        match self.device_period {
            Some(period) => handover_budget(
                period as usize,
                out_rate(self.active_rate, ratio),
                render_load,
            ),
            None => handover_budget(self.period_frames, self.active_rate, render_load),
        }
    }

    fn begin_serial_swap(
        &mut self,
        next: ActiveChain,
        generation: u64,
        swap_seq: u64,
        ratio: RateRatio,
    ) {
        self.swap_phase = SwapPhase::SerialFadeOut {
            pending_new: next,
            generation,
            swap_seq,
            fade: OutFade::new(self.fade_len_for(SWAP_FADE_HALF_MS, ratio), 1.0),
        };
    }

    pub(super) fn check_warmup_budget(&mut self, ratio: RateRatio) {
        if self
            .last_processing_load
            .is_none_or(|load| load <= RT_BUDGET)
            || !matches!(&self.swap_phase, SwapPhase::Warming { .. })
        {
            return;
        }
        let phase = std::mem::replace(&mut self.swap_phase, SwapPhase::Idle);
        if let SwapPhase::Warming {
            new_chain,
            generation,
            swap_seq,
            ..
        } = phase
        {
            self.begin_serial_swap(new_chain, generation, swap_seq, ratio);
        }
    }

    pub(super) fn sync_load_gain(&mut self) {
        if self.active_swap_seq != self.requested_swap() {
            self.active_chain.freeze_load();
        } else if matches!(
            self.swap_phase,
            SwapPhase::Idle | SwapPhase::Crossfading { .. }
        ) {
            self.active_chain.release_load();
        }
    }

    /// Forward the keyed result. A still-muted replacement may use the
    /// measured residual in its seed. Flush the old seed from its latency
    /// before exposing any of the replacement.
    pub(super) fn land_load_measurement(&mut self, key: u64, required_db: Option<f64>) {
        self.load_landed.rotate_left(1);
        self.load_landed[super::LOAD_LANDED - 1] = (key, required_db);
        self.active_chain.land_load_calibration(key, required_db);
        match &mut self.swap_phase {
            SwapPhase::Warming {
                new_chain,
                warmed_frames,
                target_frames,
                ..
            } => {
                if new_chain.land_load_calibration(key, required_db)
                    && new_chain.seed_load_from(&self.active_chain)
                {
                    *target_frames =
                        (*target_frames).max(*warmed_frames + new_chain.latency_out_frames());
                }
            }
            SwapPhase::SerialFadeOut { pending_new, .. } => {
                if pending_new.land_load_calibration(key, required_db) {
                    pending_new.seed_load_from(&self.active_chain);
                }
            }
            SwapPhase::FadeOutOld { pending_new, .. } => {
                pending_new.land_load_calibration(key, required_db);
            }
            SwapPhase::Crossfading { fading_old, .. } => {
                fading_old.land_load_calibration(key, required_db);
            }
            _ => {}
        }
        if let Some(held) = &mut self.held_swap {
            held.chain.land_load_calibration(key, required_db);
        }
    }

    /// Ready a chain to join the stream: its frame grid, the latest A/B
    /// side and the outgoing chain's limiter state.
    pub(super) fn prepare_incoming(&self, new_chain: &mut ActiveChain) {
        // A rational chain joins the stream on its frame grid, so it writes
        // the same output counts as the chain it runs next to. It has not
        // run yet: its convolution is clean and the reset clears nothing
        // of it (no clear to budget).
        new_chain.align_to(self.next_pos);
        // Re-apply the latest A/B selection to the chain being installed. A
        // chain built before an `AbSelect` arrived (and still sitting in the
        // swap ring) must not pin the old side.
        let latest_side = match self.ab_side.load(Ordering::Acquire) {
            1 => AbSide::B,
            _ => AbSide::A,
        };
        new_chain.apply_ab_side(latest_side);
        // The output's virtual DAC headroom: read while it warms up. A load
        // calibration for what it was built for that landed after its
        // build, taken before it first plays.
        new_chain.attach_headroom(&self.dac_headroom);
        for &(key, db) in &self.load_landed {
            if key != 0 {
                new_chain.land_load_calibration(key, db);
            }
        }
    }

    /// `f` on every chain the processor holds: the audible one, any in a
    /// swap with it, and one taken off the queue but not begun.
    pub(super) fn each_chain(&mut self, mut f: impl FnMut(&mut ActiveChain)) {
        f(&mut self.active_chain);
        match &mut self.swap_phase {
            SwapPhase::Idle | SwapPhase::FadeInNew(_) | SwapPhase::SerialFadeIn(_) => {}
            SwapPhase::Warming { new_chain, .. } => f(new_chain),
            SwapPhase::Crossfading { fading_old, .. } => f(fading_old),
            SwapPhase::FadeOutOld { pending_new, .. }
            | SwapPhase::SerialFadeOut { pending_new, .. } => f(pending_new),
        }
        if let Some(held) = &mut self.held_swap {
            f(&mut held.chain);
        }
    }

    /// A swap is audible now: its crossfade, its fade through silence, or
    /// an upstream edit's fade at the convolution's input.
    pub(super) fn chain_swapping(&self) -> bool {
        matches!(
            self.swap_phase,
            SwapPhase::Crossfading { .. }
                | SwapPhase::FadeOutOld { .. }
                | SwapPhase::FadeInNew(_)
                | SwapPhase::SerialFadeOut { .. }
                | SwapPhase::SerialFadeIn(_)
        ) || self.active_chain.upstream_fading()
    }

    pub(super) fn audible_ab_swap_seq(&self) -> u64 {
        if matches!(self.active_chain, ActiveChain::Ab(_))
            && matches!(self.transition, Transition::Idle)
            && !self.chain_swapping()
            && self.active_chain.load_settled()
        {
            self.active_swap_seq
        } else {
            0
        }
    }

    /// Make `incoming` the audible chain and return the outgoing one. It
    /// reads the output's virtual DAC headroom (a chain at another output
    /// rate starts a new stream there).
    pub(super) fn install_chain(&mut self, mut incoming: ActiveChain) -> ActiveChain {
        if matches!(incoming, ActiveChain::Bypass) || incoming.is_resample() != self.dsp_enabled {
            self.hold_outgoing = false;
        }
        if !matches!(incoming, ActiveChain::Bypass) {
            self.dac_headroom
                .bind_rate(out_rate(self.active_rate, incoming.ratio()));
        }
        incoming.attach_headroom(&self.dac_headroom);
        incoming.set_limiter_audible(true);
        self.meters.clear_ab_headroom();
        self.chain_installs = self.chain_installs.wrapping_add(1);
        self.fractional_rungs.store(
            incoming.fractional_rungs(),
            std::sync::atomic::Ordering::Release,
        );
        std::mem::replace(&mut self.active_chain, incoming)
    }

    pub(super) fn promote_warmed_chain(
        &mut self,
        new_chain: ActiveChain,
        generation: u64,
        swap_seq: u64,
        crossfade: bool,
    ) {
        let old_lat = self.active_chain.latency_out_frames();
        let new_lat = new_chain.latency_out_frames();
        let ratio = new_chain.ratio();

        // Keep the failed pair installed for reporting and reset. An
        // outgoing chain must never supply audio in place of its mute.
        if !crossfade || new_chain.stage_faulted() {
            let old = self.install_chain(new_chain);
            self.set_active_swap(generation, swap_seq);
            self.push_recycle(old);
            self.swap_phase = SwapPhase::Idle;
        } else {
            self.swap_phase = match SwapFade::for_latencies(old_lat, new_lat) {
                SwapFade::Crossfade => {
                    let old = self.install_chain(new_chain);
                    self.set_active_swap(generation, swap_seq);
                    let fade_len = self.fade_len_for(SWAP_CROSSFADE_MS, ratio);
                    SwapPhase::Crossfading {
                        fading_old: old,
                        fade_pos: 0,
                        fade_len,
                    }
                }
                SwapFade::ThroughSilence => {
                    // Switching at zero avoids comb-filtering with no extra
                    // latency or RT allocation for a delay line.
                    let fade_len = self.fade_len_for(SWAP_FADE_HALF_MS, ratio);
                    SwapPhase::FadeOutOld {
                        pending_new: new_chain,
                        generation,
                        swap_seq,
                        fade_pos: 0,
                        fade_len,
                    }
                }
            };
        }
        self.publish_swap_state();
    }

    pub(super) fn warm_chain_block(
        chain: &mut ActiveChain,
        dsp_in: DspIn<'_>,
        scratch: &mut [i32],
        channels: usize,
        max_block: usize,
        gain: &mut StereoGainRamp,
    ) -> usize {
        let in_frames = dsp_in.frames(channels);
        let chunk_in_cap = chunk_in_cap(scratch.len(), channels, chain.ratio());
        let mut done_in = 0usize;
        let mut done_out = 0usize;
        while done_in < in_frames {
            let take_in = (in_frames - done_in).min(chunk_in_cap);
            let out_frames = chain.output_frames(take_in);
            let out_samples = out_frames * channels;
            let in_slice = dsp_in.slice(channels, done_in, take_in);
            let out_slice = &mut scratch[..out_samples];
            chain.render_swap_block(
                move || (in_slice, out_slice),
                channels,
                max_block,
                gain,
                None,
            );
            done_in += take_in;
            done_out += out_frames;
        }
        done_out
    }
}
