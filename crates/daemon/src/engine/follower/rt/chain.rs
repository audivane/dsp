//! The chain, its swaps and what each call leaves for a measurement.

use super::super::heard_level;
use super::super::status::PeriodTiming;
use super::super::swaps::{CHAIN_QUEUE, OfferedChain, PlaybackIdentity, rise};
use super::{FollowerRt, STAGE_FRAMES, Swap, fixed};
use crate::engine::measure::MeasureFault;
use crate::engine::processor::{
    ActiveChain, DspIn, FollowerSwapWindow, OutFade, SWAP_CROSSFADE_MS, SWAP_FADE_HALF_MS,
    SerialFadeIn, SerialHandover, SwapFade, SwapRender, handover_budget, warm_ring_cap,
};
use audivane_dsp_core::chain::StageTiming;
use audivane_dsp_core::level::gain::StereoGainRamp;
use audivane_dsp_core::time::drift::{EPS_MAX, FRAME, Reading};
use audivane_protocol::ipc::MeasureChain;
use std::sync::atomic::Ordering;
use std::time::Instant;

/// Readings held after a chain latency change on either side, seconds: the
/// other side's swap lands within it, and the loop never sees the step.
const CHAIN_HOLD_S: f64 = 3.0;
/// Let an outstanding incoming job finish for at most two PCM periods.
const SERIAL_LANE_HOLD_PERIODS: u64 = 2;

fn fade_in_block(pcm: &mut [i32], channels: usize, pos: usize, len: usize) -> Swap {
    for (f, frame) in pcm.chunks_exact_mut(channels).enumerate() {
        let gain = rise(pos + f, len);
        for x in frame {
            *x = (f64::from(*x) * gain).round() as i32;
        }
    }
    let pos = pos + pcm.len() / channels;
    if pos >= len {
        Swap::Idle
    } else {
        Swap::FadeIn { pos, len }
    }
}

pub(in crate::engine::follower) struct PeriodStart {
    start: Instant,
    stages: Option<StageTiming>,
    rendered: u64,
    swaps: u64,
    cap: Option<(
        crate::control::overload::class_ab::CapLanding,
        audivane_protocol::ipc::ClassAbWorkCap,
    )>,
    cap_denials: u64,
    late_blocks: u64,
}

impl FollowerRt {
    pub(super) fn check_measurement_chain(&self) {
        let requested = self.status.requested(self.identity.open);
        self.measure.check_guard(
            self.identity == requested && matches!(self.swap, Swap::Idle) && self.held.is_none(),
            self.identity != requested && self.status.rejected(requested),
        );
    }

    fn reject_incoming(&self) {
        self.status.reject(PlaybackIdentity {
            open: self.identity.open,
            config: self.incoming_config,
        });
    }

    fn timed_chain(&self) -> Option<&audivane_dsp_core::chain::Chain> {
        let requested = self.status.requested(self.identity.open);
        if !self.master_valid
            || !self.controls.enabled()
            || (self.identity != requested && !self.status.rejected(requested))
            || !matches!(self.swap, Swap::Idle)
            || self.held.is_some()
            || self.measure.tracking().is_some()
        {
            return None;
        }
        match &self.chain {
            ActiveChain::Single(chain) => Some(chain),
            _ => None,
        }
    }

    pub(in crate::engine::follower) fn start_period_timing(&mut self) -> Option<PeriodStart> {
        self.cap_write = None;
        self.period_swapping = !matches!(self.swap, Swap::Idle) || self.chain.upstream_fading();
        let stages = self.timed_chain().and_then(|chain| chain.stage_timing());
        if !self.master_valid || !self.controls.enabled() {
            self.status.class_ab_cap.inactive();
            return None;
        }
        let ActiveChain::Single(chain) = &mut self.chain else {
            self.status.class_ab_cap.inactive();
            return None;
        };
        let landing =
            crate::control::overload::class_ab::CapLanding::follower(self.identity.bits());
        let mode = self.status.class_ab_cap.desired(landing);
        let cap = stages
            .is_some_and(|_| chain.set_class_ab_work_cap(mode))
            .then_some((landing, mode));
        if cap.is_none() {
            self.status.class_ab_cap.inactive();
        }
        Some(PeriodStart {
            stages,
            rendered: self.rendered,
            start: Instant::now(),
            swaps: self.swaps_done,
            cap,
            cap_denials: cap
                .and_then(|_| chain.circuit_totals())
                .map_or(0, |totals| totals.cap_denials),
            late_blocks: chain.worker_late_blocks(),
        })
    }

    /// Record work even when PCM cannot take the rendered period.
    /// The return value is eligible for confirmation after a full write.
    pub(in crate::engine::follower) fn finish_period_timing(
        &mut self,
        before: Option<PeriodStart>,
    ) -> bool {
        if self.render_missed {
            self.note_pcm_miss();
            self.status.class_ab_cap.missed_deadline();
        }
        let scale = f64::from(self.p.device_rate) / self.p.period as f64;
        let before = before.filter(|t| t.swaps == self.swaps_done);
        let load = before
            .as_ref()
            .map_or(0.0, |t| t.start.elapsed().as_secs_f64() * scale);
        let steady =
            !self.period_swapping && before.as_ref().is_some_and(|t| t.rendered < self.rendered);
        if steady {
            self.recent_render_load = load.max(self.recent_render_load * 0.98);
        }
        self.status.cpu_projection.publish(
            self.identity.bits(),
            self.chain
                .callback_projection(if steady { self.recent_render_load } else { 0.0 }),
        );
        let Some(before) = before else { return false };
        let Some(chain) = self.timed_chain() else {
            return false;
        };
        let Some(previous) = before.stages else {
            return false;
        };
        let after = chain.stage_timing().filter(|t| t.frames > previous.frames);
        let late = chain.worker_late_blocks() != before.late_blocks;
        let late = late || self.render_missed;
        let Some(after) = after else { return false };
        let reduced = chain
            .config()
            .harmonics
            .as_ref()
            .and_then(|h| h.active_circuit())
            .is_some_and(|c| c.solver_rate == audivane_protocol::CircuitSolverRate::Reduced);
        if let Some((landing, mode)) = before.cap
            && !late
            && after.class_ab > previous.class_ab
        {
            let denied = chain
                .circuit_totals()
                .is_some_and(|totals| totals.cap_denials != before.cap_denials);
            self.status.class_ab_cap.rendered(landing, mode, denied);
            self.cap_write = before.cap;
        }
        self.status.record_period_timing(
            self.identity,
            PeriodTiming {
                load,
                stages: crate::api::StageLoad {
                    upsampler: (after.upsampler - previous.upsampler).as_secs_f64() * scale,
                    circuit: (after.circuit - previous.circuit).as_secs_f64() * scale,
                    class_ab: (after.class_ab - previous.class_ab).as_secs_f64() * scale,
                },
                reduced,
            },
        );
        reduced && !late
    }

    pub(in crate::engine::follower) fn note_pcm_miss(&self) {
        if self.master_valid && self.controls.enabled() {
            self.status.note_pcm_miss(self.identity);
        }
    }

    pub(in crate::engine::follower) fn note_pcm_write(
        &mut self,
        rendered_reduced: bool,
        full: bool,
    ) {
        let audible = self.status.audible.load(Ordering::Relaxed);
        if self.status.worker_pending.load(Ordering::Relaxed) {
            if !self.locked || !full || !audible || self.render_missed {
                self.worker_reopen_after = None;
                self.status
                    .worker_can_reopen
                    .store(false, Ordering::Release);
            } else {
                // Let the first audible PCM reach the DAC before giving the
                // control side a chance to reopen with a late-starting lane.
                let target = self
                    .worker_reopen_after
                    .get_or_insert(self.written.saturating_add(self.p.buffer as u64));
                if self.written >= *target {
                    self.status.worker_can_reopen.store(true, Ordering::Release);
                }
            }
        }
        if !full {
            self.note_pcm_miss();
        } else if audible {
            if rendered_reduced {
                self.status.note_reduced_write(self.identity);
            }
            if let Some((landing, mode)) = self.cap_write {
                self.status.class_ab_cap.acknowledge(landing, mode);
            }
        }
    }
}

impl FollowerRt {
    /// Hand a chain back to the control side (or keep it until the queue
    /// has room).
    pub(super) fn retire_chain(&mut self, c: ActiveChain) {
        let c = match self.swaps.as_mut() {
            Some(s) => match s.retired.push(c) {
                Ok(()) => return,
                Err(rtrb::PushError::Full(c)) => c,
            },
            None => {
                // Not reached (chains arrive only with the queues).
                debug_assert!(false, "a chain to retire without queues");
                std::mem::forget(c);
                return;
            }
        };
        if self.retire_stash.is_none() {
            self.retire_stash = Some(c);
        } else {
            // Not reached (a chain is taken only with room for two).
            debug_assert!(false, "follower chain stash full");
            std::mem::forget(c);
        }
    }

    /// A new chain that fits this follower, when one has arrived and there
    /// is room to retire the playing one later.
    fn accepts(&self, identity: PlaybackIdentity) -> bool {
        identity.open == self.identity.open
            && identity.config == self.status.config_generation.load(Ordering::Acquire)
    }

    pub(super) fn take_chain(&mut self) -> Option<OfferedChain> {
        if let Some(c) = self.retire_stash.take() {
            self.retire_chain(c);
        }
        let s = self.swaps.as_mut()?;
        if self.retire_stash.is_some() || s.retired.slots() < 2 {
            return None;
        }
        let c = s.incoming.pop().ok()?;
        let fits = c.chain.input_rate().is_none_or(|r| r == self.p.graph_rate)
            && c.chain.ratio() == self.p.ratio
            && self.accepts(c.identity);
        if !fits {
            self.retire_chain(c.chain);
            return None;
        }
        Some(c)
    }
}

impl FollowerRt {
    /// The step after the playing chain's call (`n_out` frames at `at` in
    /// the fifo, `gain` its volume ramp before it): a swap's other chain on
    /// the same input, and the mix.
    pub(super) fn run_swap(
        &mut self,
        m: usize,
        at: usize,
        n_out: usize,
        gain: StereoGainRamp,
        playing_ok: bool,
    ) {
        let ch = self.p.channels;
        let phase = std::mem::replace(&mut self.swap, Swap::Idle);
        self.period_swapping |= !matches!(phase, Swap::Idle);
        let grid = self.chain_in;
        let knob = self.level.map_or(f64::NAN, |l| l.0);
        let deadline = self.period_deadline;
        let worker_window = self.worker_window;
        let mut other_missed = false;
        let mut other =
            |c: &mut ActiveChain, buf: &mut [i32], stage_out: &[Vec<f64>], required: bool| {
                c.align_to(grid);
                if c.output_frames(m) != n_out || n_out * ch > buf.len() {
                    return SwapRender::Unavailable;
                }
                let mut g = gain;
                let block = c.render_swap_block(
                    move || (DspIn::planar(stage_out, m), &mut buf[..n_out * ch]),
                    ch,
                    STAGE_FRAMES,
                    &mut g,
                    Some(FollowerSwapWindow {
                        deadline: deadline.filter(|_| !required),
                        worker_window: worker_window.filter(|_| !required),
                        master_volume: knob,
                    }),
                );
                other_missed |= block.missed_deadline;
                block.render
            };
        let out = at..at + n_out * ch;
        let ring_cap = warm_ring_cap(self.p.graph_rate, self.p.ratio);
        // Coalesce: every chain that has come waits in `held`, the newest
        // only (an older one retired), until the swap in flight ends. At
        // most a queue's worth a call (the rest the next).
        for _ in 0..CHAIN_QUEUE {
            let Some(c) = self.take_chain() else { break };
            if let Some(old) = self.held.replace(c) {
                self.retire_chain(old.chain);
            }
        }
        self.swap = match phase {
            // An upstream edit's fade still running: the next chain waits.
            Swap::Idle if self.chain.upstream_fading() => Swap::Idle,
            Swap::Idle => match self.held.take() {
                Some(offer) if !self.accepts(offer.identity) => {
                    self.retire_chain(offer.chain);
                    Swap::Idle
                }
                Some(offer) => {
                    self.period_swapping = true;
                    self.incoming_config = offer.identity.config;
                    let mut next = offer.chain;
                    next.attach_headroom(&self.dac_headroom);
                    // As the master's: an edit before an unchanged
                    // convolution takes the playing chain over in place
                    // (on the grid first: a chain that has not run clears
                    // nothing there) and plays at once.
                    next.align_to(grid + m as u64);
                    let combined = self
                        .chain
                        .combined_swap_load(&next, self.recent_render_load);
                    let budget = handover_budget(self.p.period, self.p.device_rate, combined);
                    if playing_ok && next.take_over_upstream(&mut self.chain, budget) {
                        // A swap all the same: a run through this chain
                        // faults (the file would cross the fade).
                        self.measure.chain_swapped(false);
                        self.set_playback_identity(PlaybackIdentity {
                            config: self.incoming_config,
                            ..self.identity
                        });
                        let old = std::mem::replace(&mut self.chain, next);
                        self.retire_chain(old);
                        self.swaps_done += 1;
                        return;
                    }
                    if !playing_ok
                        || combined > crate::control::cpu_budget::RT_BUDGET
                        || self.chain.needs_serial_circuit_handover()
                        || next.needs_serial_circuit_handover()
                    {
                        Swap::SerialFadeOut {
                            next,
                            fade: OutFade::new(self.out_ms(SWAP_FADE_HALF_MS), 1.0),
                            waiting_since: None,
                        }
                    } else {
                        next.set_limiter_audible(false);
                        let target = next.handover_warm_frames(
                            &mut self.chain,
                            budget,
                            ring_cap,
                            self.p.device_rate,
                            false,
                        );
                        Swap::Warming {
                            next,
                            warmed: 0,
                            target,
                            first_missed_period: None,
                        }
                    }
                }
                None => Swap::Idle,
            },
            Swap::Warming {
                mut next,
                mut warmed,
                mut target,
                first_missed_period,
            } => {
                if first_missed_period == Some(self.render_period) {
                    Swap::Warming {
                        next,
                        warmed,
                        target,
                        first_missed_period,
                    }
                } else {
                    if next.align_to(grid) {
                        // Off the grid after all (not reached): its state is
                        // gone; it warms up from here as a cold chain.
                        target = target.max(warmed + next.cold_warm_frames(ring_cap));
                    }
                    let result = other(&mut next, &mut self.swap_buf, &self.stage_out, false);
                    if result == SwapRender::Late && self.held.is_none() {
                        if first_missed_period.is_some() {
                            // Repeated contention can prevent a full warm-up
                            // indefinitely. Render one chain at a time.
                            Swap::SerialFadeOut {
                                next,
                                fade: OutFade::new(self.out_ms(SWAP_FADE_HALF_MS), 1.0),
                                waiting_since: None,
                            }
                        } else {
                            Swap::Warming {
                                target: target.max(next.cold_warm_frames(ring_cap)),
                                next,
                                warmed: 0,
                                first_missed_period: Some(self.render_period),
                            }
                        }
                    } else if result != SwapRender::Ready {
                        if result == SwapRender::Unavailable {
                            self.reject_incoming();
                        }
                        self.retire_chain(next);
                        Swap::Idle
                    } else {
                        warmed += n_out;
                        if warmed < target {
                            Swap::Warming {
                                next,
                                warmed,
                                target,
                                first_missed_period,
                            }
                        } else {
                            match SwapFade::for_latencies(
                                next.latency_out_frames(),
                                self.chain.latency_out_frames(),
                            ) {
                                SwapFade::Crossfade => {
                                    self.measure.chain_swapped(false);
                                    let old_identity = self.identity;
                                    let old = self.install(next);
                                    Swap::Crossfade {
                                        old,
                                        old_identity,
                                        pos: 0,
                                        len: self.out_ms(SWAP_CROSSFADE_MS),
                                    }
                                }
                                SwapFade::ThroughSilence => {
                                    self.measure.chain_swapped(true);
                                    Swap::FadeOut {
                                        next,
                                        pos: 0,
                                        len: self.out_ms(SWAP_FADE_HALF_MS),
                                    }
                                }
                            }
                        }
                    }
                }
            }
            Swap::Crossfade {
                mut old,
                old_identity,
                pos,
                len,
            } => {
                // Keep the outgoing side of the blend even if the playing
                // side failed or left no time for another worker wait.
                self.render_missed =
                    self.render_missed || deadline.is_some_and(|limit| Instant::now() >= limit);
                let old_result = other(
                    &mut old,
                    &mut self.swap_buf,
                    &self.stage_out,
                    !playing_ok || self.render_missed,
                );
                if self.chain.follower_worker_poisoned()
                    || (self.chain.follower_worker_pending() && old_result == SwapRender::Ready)
                {
                    if old_result == SwapRender::Ready {
                        self.fifo[out].copy_from_slice(&self.swap_buf[..n_out * ch]);
                    }
                    // The old chain already ran on this block's grid.
                    // Preserve its state and restore its playback receipt.
                    let failed_identity = self.identity;
                    self.set_playback_identity(old_identity);
                    self.status.reject(failed_identity);
                    self.cap_write = None;
                    let failed = std::mem::replace(&mut self.chain, old);
                    self.retire_chain(failed);
                    Swap::Idle
                } else if !playing_ok && old_result != SwapRender::Unavailable {
                    if old_result == SwapRender::Ready {
                        self.fifo[out].copy_from_slice(&self.swap_buf[..n_out * ch]);
                    }
                    Swap::Crossfade {
                        old,
                        old_identity,
                        pos: 0,
                        len,
                    }
                } else if old_result != SwapRender::Ready {
                    self.retire_chain(old);
                    if playing_ok {
                        // The missing side is silent. Finish the incoming
                        // side's rise on the original crossfade curve.
                        fade_in_block(&mut self.fifo[out], ch, pos, len)
                    } else {
                        Swap::Idle
                    }
                } else {
                    let (fifo, buf) = (&mut self.fifo[out], &self.swap_buf[..n_out * ch]);
                    for f in 0..n_out {
                        let w = rise(pos + f, len);
                        for c in 0..ch {
                            let i = f * ch + c;
                            let x = f64::from(fifo[i]) * w + f64::from(buf[i]) * (1.0 - w);
                            fifo[i] =
                                x.round().clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32;
                        }
                    }
                    if pos + n_out >= len {
                        self.retire_chain(old);
                        self.swaps_done += 1;
                        Swap::Idle
                    } else {
                        Swap::Crossfade {
                            old,
                            old_identity,
                            pos: pos + n_out,
                            len,
                        }
                    }
                }
            }
            Swap::FadeOut { mut next, pos, len } => {
                let result = other(&mut next, &mut self.swap_buf, &self.stage_out, false);
                let warm = result == SwapRender::Ready;
                // The fade-out's frames left in this call; the new chain
                // fades in from the next one on (its output for the call is
                // in `swap_buf`), as the master switches within a block.
                let end = if warm { (len - pos).min(n_out) } else { n_out };
                for f in 0..n_out {
                    let frame = at + f * ch..at + (f + 1) * ch;
                    if f < end {
                        let w = 1.0 - rise(pos + f, len);
                        for x in &mut self.fifo[frame] {
                            *x = (f64::from(*x) * w).round() as i32;
                        }
                    } else {
                        let w = rise(f - end, len);
                        let new = &self.swap_buf[f * ch..(f + 1) * ch];
                        for (x, &y) in self.fifo[frame].iter_mut().zip(new) {
                            *x = (f64::from(y) * w).round() as i32;
                        }
                    }
                }
                if result == SwapRender::Late {
                    // Finish this edit a chain at a time after a late
                    // incoming render during the fade.
                    Swap::SerialFadeOut {
                        next,
                        fade: OutFade::new(len, 1.0 - rise(pos + n_out, len)),
                        waiting_since: None,
                    }
                } else if !warm {
                    // The fade ends here and the playing chain stays.
                    self.reject_incoming();
                    self.retire_chain(next);
                    Swap::FadeIn { pos: 0, len }
                } else if pos + n_out >= len {
                    // At zero: the switch. Its latency steps the follower's
                    // position, as the master's swap steps the master's.
                    let old = self.install(next);
                    self.retire_chain(old);
                    self.swaps_done += 1;
                    self.hold_chain();
                    let done = n_out - end;
                    if done >= len {
                        Swap::Idle
                    } else {
                        Swap::FadeIn { pos: done, len }
                    }
                } else {
                    Swap::FadeOut {
                        next,
                        pos: pos + n_out,
                        len,
                    }
                }
            }
            Swap::SerialFadeOut {
                mut next,
                mut fade,
                mut waiting_since,
            } => {
                let latency_changed = next.latency_out_frames() != self.chain.latency_out_frames();
                self.measure.chain_swapped(latency_changed);
                let pending = next.follower_worker_pending();
                let wait = pending
                    && self
                        .render_period
                        .wrapping_sub(*waiting_since.get_or_insert(self.render_period))
                        < SERIAL_LANE_HOLD_PERIODS;
                if wait {
                    // Hold the old gain while the worker owns the incoming lane.
                    fade.hold_out(&mut self.fifo[out], ch);
                    Swap::SerialFadeOut {
                        next,
                        fade,
                        waiting_since,
                    }
                } else if pending || next.follower_worker_poisoned() {
                    self.reject_incoming();
                    self.retire_chain(next);
                    let mut recovery = SerialFadeIn::recover(fade);
                    if recovery.apply(&mut self.chain, &mut self.fifo[out], ch) {
                        Swap::Idle
                    } else {
                        Swap::SerialFadeIn(recovery)
                    }
                } else if fade.apply_out(&mut self.fifo[out], ch) {
                    let warm_frames = next.prepare_serial_handover(grid + m as u64, |_| {
                        let outgoing_load = self.chain.swap_load().max(self.recent_render_load);
                        let copy_budget =
                            handover_budget(self.p.period, self.p.device_rate, outgoing_load);
                        SerialHandover {
                            outgoing: &mut self.chain,
                            copy_budget,
                            ring_cap,
                            out_rate: self.p.device_rate,
                        }
                    });
                    let old = self.install(next);
                    self.retire_chain(old);
                    self.swaps_done += 1;
                    if latency_changed {
                        self.hold_chain();
                    }
                    Swap::SerialFadeIn(SerialFadeIn::new(
                        &mut self.chain,
                        warm_frames,
                        fade.frames(),
                    ))
                } else {
                    Swap::SerialFadeOut {
                        next,
                        fade,
                        waiting_since: None,
                    }
                }
            }
            Swap::SerialFadeIn(_) if self.chain.follower_worker_poisoned() => Swap::Idle,
            Swap::SerialFadeIn(mut fade) => {
                self.measure.chain_swapped(false);
                if !playing_ok {
                    self.fifo[out].fill(0);
                    fade.restart(&mut self.chain, ring_cap);
                    Swap::SerialFadeIn(fade)
                } else if fade.apply(&mut self.chain, &mut self.fifo[out], ch) {
                    Swap::Idle
                } else {
                    Swap::SerialFadeIn(fade)
                }
            }
            Swap::FadeIn { pos, len } => fade_in_block(&mut self.fifo[out], ch, pos, len),
        };
        self.render_missed |= other_missed;
    }

    /// Make `next` the playing chain (it reads the output's virtual DAC
    /// headroom); returns the old one.
    pub(super) fn install(&mut self, mut next: ActiveChain) -> ActiveChain {
        self.set_playback_identity(PlaybackIdentity {
            config: self.incoming_config,
            ..self.identity
        });
        next.attach_headroom(&self.dac_headroom);
        next.set_limiter_audible(true);
        std::mem::replace(&mut self.chain, next)
    }

    /// Device frames of `ms`.
    pub(super) fn out_ms(&self, ms: usize) -> usize {
        ((ms as f64 * 1e-3 * f64::from(self.p.device_rate)).round() as usize).max(1)
    }

    /// A chain latency changed (here or on the master): hold the readings
    /// until the other side's swap has surely landed too.
    pub(super) fn hold_chain(&mut self) {
        let hold = (CHAIN_HOLD_S * f64::from(self.p.device_rate)) as u64;
        self.hold_until = self.hold_until.max(self.rendered + hold);
        // Either path's length moved: the slack with it.
        self.slack_best = f64::NAN;
        self.slack_low = f64::NAN;
    }
}

impl FollowerRt {
    /// The level it plays at: when it follows, the master's
    /// ([`TeeShared::master_level`](crate::engine::tee::TeeShared::master_level), read without blocking) plus its offset
    /// to it (at most 0 dB), with the master's balance and mute; its own
    /// volume alone otherwise. Set on the ramps when it changes (the first
    /// block snaps: nothing has played yet). Never allocates.
    pub(super) fn update_level(&mut self) {
        if let Some(t) = self
            .shared
            .master_level
            .read_if_changed(&mut self.master_gen)
        {
            self.master_level = t;
        }
        // One load: its own volume and its following together.
        let (own, offset) = self.controls.level();
        let level = heard_level(own, offset, &self.master_level);
        self.own_lin = audivane_dsp_core::math::db::db_to_lin(own);
        // Its knob reaches a Harmonics stage's volume point from this same
        // read as the gain (the chain divides it out of that gain).
        self.chain.set_harmonics_master_volume(level.0);
        if self.level == Some(level) {
            return;
        }
        let ramp = self.level.is_some();
        self.level = Some(level);
        let (volume, balance, muted) = level;
        self.status.level_db.set(volume);
        self.gain
            .set_volume_targets(volume, 0.0, muted, false, false, ramp);
        self.in_gain
            .set_volume_targets(0.0, balance, false, false, false, ramp);
    }

    /// Run `m` stage output frames through the chain into the fifo, and
    /// map them (`v0`: the first one's source position; `None` maps
    /// nothing).
    pub(super) fn chain_out(&mut self, m: usize, v0: Option<i128>) {
        let ch = self.p.channels;
        let n_out = self.chain.output_frames(m);
        let at = self.fifo_frames * ch;
        let room = self.fifo.len() - at;
        if n_out * ch > room {
            // Not reached (the fifo holds a buffer and a call's output).
            debug_assert!(false, "follower fifo full");
            return;
        }
        self.update_level();
        self.in_gain.process_planar(&mut self.stage_out, m);
        let gain_before = self.gain;
        let input = DspIn::planar(&self.stage_out, m);
        // Serial fades always have the inline budget. Keep the ramp
        // independent of the worker, including recovery of the old chain.
        let worker_window = match self.swap {
            Swap::SerialFadeOut { .. } | Swap::SerialFadeIn(_) => None,
            _ => self.worker_window,
        };
        let rendered = self.chain.process_follower(
            input,
            &mut self.fifo[at..at + n_out * ch],
            ch,
            STAGE_FRAMES,
            &mut self.gain,
            worker_window,
        );
        self.render_missed |= rendered.late;
        self.run_swap(m, at, n_out, gain_before, rendered.complete);
        if self.render_missed
            && self
                .measure
                .tracking()
                .is_some_and(|(kind, _)| kind == MeasureChain::Active)
        {
            self.measure.fault(MeasureFault::Worker);
        }
        if self
            .pad
            .process(&mut self.fifo[at..at + n_out * self.p.channels])
        {
            // Its path's length moved: the loop never sees it as a step.
            self.hold_chain();
        }
        if self.out_mute > 0 {
            let k = self.out_mute.min(n_out);
            self.fifo[at..at + k * ch].fill(0);
            self.out_mute -= k;
        }
        let first = self.rendered;
        if self.measure.tapped == m && n_out == m {
            // The tapped stage output, at the follower's own volume (never
            // the master's level) and the measurement's ceiling,
            // crossfaded with the chain's output.
            let g = self.own_lin;
            let out = &mut self.fifo[at..at + n_out * ch];
            for c in 0..ch {
                if self.measure.routed(c) {
                    for f in 0..n_out {
                        let w = self.measure.tap_weight(f);
                        let t = self.measure.ceiling(self.measure.tap[c][f] * g);
                        let x = f64::from(out[f * ch + c]) * (1.0 - w) + t * w * 2_147_483_648.0;
                        out[f * ch + c] = x.round().clamp(i32::MIN as f64, i32::MAX as f64) as i32;
                    }
                }
            }
            self.measure.end_tap(m, first);
        }
        self.fifo_frames += n_out;
        self.rendered += n_out as u64;
        self.chain_in += m as u64;
        self.graph_out += m as u64;
        if self.stage.ramping() {
            // The ramp reaches the DAC after the path: hold until then.
            let tail = (self.stage.latency_frames() + self.chain_graph())
                * f64::from(self.p.ratio.up)
                / f64::from(self.p.ratio.down.max(1));
            self.hold_until = self.hold_until.max(self.rendered + tail.ceil() as u64 + 1);
        }
        if let Some(p0) = v0
            && n_out > 0
        {
            // Two entries per call: its first and its last device frame.
            let p1 = self.out_position();
            self.map.push(first, p0);
            if n_out > 1 {
                let last = p0 + (p1 - p0) * (n_out as i128 - 1) / n_out as i128;
                self.map.push(first + n_out as u64 - 1, last);
            }
            self.note_measure_span(first, n_out, p0, p1);
        } else if v0.is_none() && n_out > 0 {
            // No map (the path shut): what the stage held is gone.
            self.note_measure_unmapped(first, n_out);
        }
        // `active`: the keepalive after the chain (a low-pass chain would
        // take one at its input down), once the call's spans above have
        // told where the measurement ends: nothing of it after that frame.
        let bits = self.chain.output_bits();
        self.measure.post_keepalive(
            &mut self.fifo[at..at + n_out * ch],
            ch,
            first,
            self.p.device_rate,
            bits,
        );
        if self.measure.clamps_output() {
            // `active`: the file goes through the pad; shut, it would
            // leave a silent capture that looks like a clean run.
            if !self.pad.open()
                && self
                    .measure
                    .tracking()
                    .is_some_and(|(c, _)| c == MeasureChain::Active)
            {
                self.measure.fault(MeasureFault::Muted);
            }
            // While the measurement runs here: the whole output at the
            // ceiling, whatever the chain's limiter does.
            self.measure.clamp_output(
                &mut self.fifo[at..at + n_out * ch],
                first,
                ch,
                self.pcm_bits,
            );
        }
    }

    /// A measurement: the device frames that carry the file's first frame
    /// and, once the injection is over, its last trace, from a call's span
    /// (source positions at the DAC, `p0..p1` over `n_out` frames from
    /// `first`).
    pub(super) fn note_measure_span(&mut self, first: u64, n_out: usize, p0: i128, p1: i128) {
        let Some((chain, s0)) = self.measure.tracking() else {
            // While the master fades the source, report how far its mute
            // has propagated here. Include the ring even in bypass: the
            // background on every channel will be subject to the cap.
            if let Some(job) = self.measure.inj.job()
                && job.mute_others
                && job.ceiling.is_some()
                && job.s0().is_none()
                && let Some(d) = self.measure.device()
            {
                // p1 subtracts latency at the current speed. Earlier
                // frames can have advanced faster, so start at the stage
                // cursor and bound the entire history at maximum drift.
                let speed = self.stage.speed().max(1.0 + EPS_MAX);
                // Include both halves of the drift filter, the alignment
                // pad and the complete chain history.
                let span = 2.0 * self.stage.latency_frames()
                    + 0.5
                    + self.out_graph(
                        self.chain
                            .pre_mute_out_frames()
                            .saturating_add(self.pad.delay()),
                    );
                let end = self.here() - fixed(span * speed);
                let history = (i128::from(self.want) * FRAME - end).max(0);
                job.note_pre_mute_frames((history / FRAME) as u64);
                d.drained_source
                    .store((end.max(0) / FRAME) as u64, Ordering::Release);
            }
            return;
        };
        let s = self.stage.speed();
        let stage = (self.stage.latency_frames() - 0.5).max(0.0) * s;
        let ratio = self.p.ratio.as_f64();
        // The tap skips the chain: its frames sit the chain's delay ahead.
        let (shift, chain_frames) = match chain {
            MeasureChain::Bypass => (fixed(self.chain_graph() * s), stage * ratio),
            MeasureChain::Active => (0, stage * ratio + self.chain_out_frames() as f64),
        };
        let (a, b) = (p0 + shift, p1 + shift);
        if b <= a {
            return;
        }
        // The fraction of the span before `target` (source frames).
        let frac = |target: i128| ((target - a).max(0)) as f64 / (b - a) as f64;
        let Some(d) = self.measure.device() else {
            return;
        };
        let target = i128::from(s0) * FRAME;
        if d.start_frame().is_none() && target < b {
            let at = first as f64 + frac(target) * n_out as f64;
            d.start_frame.store(at.to_bits(), Ordering::Release);
            d.chain_frames
                .store(chain_frames.to_bits(), Ordering::Release);
        }
        if d.tail() == 0.0 {
            // The stage's filter and, in `active`, the chain's whole tail.
            let tail = match chain {
                MeasureChain::Bypass => stage * ratio,
                MeasureChain::Active => {
                    stage * ratio + (self.chain.tail_out_frames() + self.pad.delay()) as f64
                }
            };
            d.tail_frames.store(tail.to_bits(), Ordering::Release);
        }
        let Some(end) = self.measure.fed_end() else {
            return;
        };
        // Past the stimulus: the stage's filter rings about its latency
        // after it; an active chain rings its tail after its latency.
        let mut margin = (self.stage.latency_frames() + 1.0) * s;
        if chain == MeasureChain::Active {
            let tail = self
                .chain
                .tail_out_frames()
                .saturating_sub(self.chain.latency_out_frames());
            margin += tail as f64 / ratio.max(f64::MIN_POSITIVE);
        }
        let target = (i128::from(s0) + i128::from(end)) * FRAME + fixed(margin);
        if target >= b {
            return;
        }
        if chain == MeasureChain::Bypass && self.measure.tapped > 0 {
            self.measure.note_tap_drained();
        } else {
            // (A bypass that cannot tap, away from x1, faulted: its stage
            // output went through the chain.)
            let at = first as f64 + (frac(target) * n_out as f64).ceil();
            d.set_last_frame(at);
        }
    }

    /// A measurement: a call without a map (the path shut, the stage
    /// reset): nothing of an injection that is over stays in the stage.
    pub(super) fn note_measure_unmapped(&mut self, first: u64, n_out: usize) {
        let Some((chain, _)) = self.measure.tracking() else {
            return;
        };
        if self.measure.fed_end().is_none() {
            return;
        }
        if chain == MeasureChain::Bypass && self.measure.tapped > 0 {
            self.measure.note_tap_drained();
        } else if let Some(d) = self.measure.device() {
            d.set_last_frame((first + n_out as u64) as f64);
        }
    }

    /// A measurement: when the file's first frame leaves the queue, from a
    /// reading.
    pub(super) fn note_measure_time(&self, reading: &Reading) {
        let Some(d) = self.measure.device() else {
            return;
        };
        d.note_reading(
            reading.written as i64 - reading.delay,
            reading.time_ns.max(0) as u64,
        );
        let Some(sf) = d.start_frame() else {
            return;
        };
        if d.start_time_ns.load(Ordering::Relaxed) != 0 || sf > reading.written as f64 {
            return;
        }
        let at_dac = reading.written as f64 - reading.delay as f64;
        let t = reading.time_ns as f64 + (sf - at_dac) * 1e9 / f64::from(self.p.device_rate);
        d.start_time_ns
            .store(t.max(1.0).round() as u64, Ordering::Release);
        let queue = reading.delay as f64 + self.fifo_frames as f64;
        d.queue_frames.store(queue.to_bits(), Ordering::Release);
    }
}

#[cfg(test)]
mod tests;
