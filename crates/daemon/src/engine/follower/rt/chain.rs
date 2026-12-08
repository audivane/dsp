//! The chain, its swaps and what each call leaves for a measurement.

use super::super::heard_level;
use super::super::num::fixed;
use super::super::status::PeriodTiming;
use super::super::swaps::{
    CHAIN_QUEUE, OfferedChain, PlaybackIdentity, SWAP_CROSSFADE_MS, SWAP_FADE_HALF_MS, rise,
};
use super::{FollowerRt, STAGE_FRAMES, Swap};
use crate::engine::measure::MeasureFault;
use crate::engine::processor::{
    ActiveChain, DspIn, OutFade, SerialFadeIn, handover_budget, warm_ring_cap,
};
use audivane_dsp_core::chain::StageTiming;
use audivane_dsp_core::drift::{FRAME, Reading};
use audivane_dsp_core::gain::StereoGainRamp;
use audivane_protocol::ipc::MeasureChain;
use std::sync::atomic::Ordering;
use std::time::Instant;

/// Readings held after a chain latency change on either side, seconds: the
/// other side's swap lands within it, and the loop never sees the step.
const CHAIN_HOLD_S: f64 = 3.0;
/// Let an outstanding incoming job finish for at most two PCM periods.
const SERIAL_LANE_HOLD_PERIODS: u64 = 2;

#[derive(Clone, Copy, PartialEq, Eq)]
enum SwapRender {
    Ready,
    Late,
    Unavailable,
}

pub(in crate::engine::follower) struct PeriodStart {
    start: Instant,
    stages: StageTiming,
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
        let stages = self.timed_chain().and_then(|chain| chain.stage_timing());
        let Some(stages) = stages else {
            self.status.class_ab_cap.inactive();
            return None;
        };
        let ActiveChain::Single(chain) = &mut self.chain else {
            return None;
        };
        let landing =
            crate::control::overload::class_ab::CapLanding::follower(self.identity.bits());
        let mode = self.status.class_ab_cap.desired(landing);
        let cap = chain.set_class_ab_work_cap(mode).then_some((landing, mode));
        if cap.is_none() {
            self.status.class_ab_cap.inactive();
        }
        Some(PeriodStart {
            stages,
            start: Instant::now(),
            swaps: self.swaps_done,
            cap,
            cap_denials: chain
                .circuit_totals()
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
        let Some(before) = before.filter(|t| t.swaps == self.swaps_done) else {
            return false;
        };
        let Some(chain) = self.timed_chain() else {
            return false;
        };
        let after = chain
            .stage_timing()
            .filter(|t| t.frames > before.stages.frames);
        let late = chain.worker_late_blocks() != before.late_blocks;
        let late = late || self.render_missed;
        let Some(after) = after else { return false };
        let scale = f64::from(self.p.device_rate) / self.p.period as f64;
        let reduced = chain
            .config()
            .harmonics
            .as_ref()
            .and_then(|h| h.active_circuit())
            .is_some_and(|c| c.solver_rate == audivane_protocol::CircuitSolverRate::Reduced);
        let load = before.start.elapsed().as_secs_f64() * scale;
        if let Some((landing, mode)) = before.cap
            && !late
            && after.class_ab > before.stages.class_ab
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
                    upsampler: (after.upsampler - before.stages.upsampler).as_secs_f64() * scale,
                    circuit: (after.circuit - before.stages.circuit).as_secs_f64() * scale,
                    class_ab: (after.class_ab - before.stages.class_ab).as_secs_f64() * scale,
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
                if !required && deadline.is_some_and(|limit| Instant::now() >= limit) {
                    other_missed = true;
                    return SwapRender::Late;
                }
                c.set_harmonics_master_volume(knob);
                let mut g = gain;
                let rendered = c.process_follower(
                    DspIn::planar(stage_out, m),
                    &mut buf[..n_out * ch],
                    ch,
                    STAGE_FRAMES,
                    &mut g,
                    worker_window.filter(|_| !required),
                );
                other_missed |= rendered.late
                    || (!required && deadline.is_some_and(|limit| Instant::now() >= limit));
                if rendered.complete {
                    SwapRender::Ready
                } else if c.follower_worker_poisoned() {
                    SwapRender::Unavailable
                } else {
                    SwapRender::Late
                }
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
                    self.incoming_config = offer.identity.config;
                    let mut next = offer.chain;
                    next.attach_headroom(&self.dac_headroom);
                    // As the master's: an edit before an unchanged
                    // convolution takes the playing chain over in place
                    // (on the grid first: a chain that has not run clears
                    // nothing there) and plays at once.
                    next.align_to(grid + m as u64);
                    let budget = handover_budget(self.p.period, self.p.device_rate);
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
                        || self.chain.swap_exceeds_budget(&next)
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
                        } else if next.latency_out_frames() == self.chain.latency_out_frames() {
                            self.measure.chain_swapped(false);
                            let old_identity = self.identity;
                            let old = self.install(next);
                            Swap::Crossfade {
                                old,
                                old_identity,
                                pos: 0,
                                len: self.out_ms(SWAP_CROSSFADE_MS),
                            }
                        } else {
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
                    Swap::Idle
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
                    next.align_to(grid + m as u64);
                    let warm_frames = next.serial_handover_warm_frames(
                        &mut self.chain,
                        handover_budget(self.p.period, self.p.device_rate),
                        ring_cap,
                        self.p.device_rate,
                    );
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
            Swap::FadeIn { pos, len } => {
                for f in 0..n_out {
                    let w = rise(pos + f, len);
                    for x in &mut self.fifo[at + f * ch..at + (f + 1) * ch] {
                        *x = (f64::from(*x) * w).round() as i32;
                    }
                }
                if pos + n_out >= len {
                    Swap::Idle
                } else {
                    Swap::FadeIn {
                        pos: pos + n_out,
                        len,
                    }
                }
            }
        };
        self.render_missed |= other_missed;
    }

    /// Make `next` the playing chain (it reads the output's virtual DAC
    /// headroom and takes over the DC state); returns the old one.
    pub(super) fn install(&mut self, mut next: ActiveChain) -> ActiveChain {
        self.set_playback_identity(PlaybackIdentity {
            config: self.incoming_config,
            ..self.identity
        });
        next.attach_headroom(&self.dac_headroom);
        next.inherit_dc_block_state(&self.chain);
        next.set_limiter_audible(true);
        std::mem::replace(&mut self.chain, next)
    }

    /// Device frames of `ms`.
    pub(super) fn out_ms(&self, ms: f64) -> usize {
        ((ms * 1e-3 * f64::from(self.p.device_rate)).round() as usize).max(1)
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
    /// ([`TeeShared::master_level`], read without blocking) plus its offset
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
        self.own_lin = audivane_dsp_core::db_to_lin(own);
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
mod tests {
    use super::*;
    use crate::engine::follower::{
        ChainSwapHost, FollowerControls, FollowerParams, FollowerStatus, chain_swaps,
    };
    use crate::engine::pp_swap_tests::{
        CHANNELS, PERIOD, RATE, SWAP_BLOCK, chain, check_transition,
    };
    use crate::engine::tee::TeeHost;
    use audivane_protocol::{RateRatio, ipc::EngineConfig};
    use std::sync::Arc;

    fn test_follower(chain: ActiveChain, graph_rate: u32) -> (FollowerRt, ChainSwapHost) {
        use crate::engine::follower::FollowerParams;
        let (mut tee, _rt) = TeeHost::pair(2);
        let key = "hw:CARD=USB,DEV=0";
        tee.add_follower(key, &EngineConfig::default()).unwrap();
        let reader = tee.slots_mut().get_mut(key).unwrap().reader.take().unwrap();
        let ratio = chain.ratio();
        let period = ratio.frames_out(0, 512);
        let mut rt = FollowerRt::new(
            FollowerParams {
                graph_rate,
                channels: 2,
                device_rate: ratio.output_rate(graph_rate).unwrap(),
                period,
                buffer: 3 * period,
                ratio,
            },
            reader,
            tee.shared().clone(),
            chain,
            Arc::new(FollowerStatus::default()),
            Arc::new(FollowerControls::new(0.0, 0.0)),
        )
        .unwrap();
        let (host, swaps) = chain_swaps();
        rt.set_swaps(Some(swaps));
        (rt, host)
    }

    fn worker_chain(target: audivane_protocol::RateTarget, preamp_db: f64) -> ActiveChain {
        use audivane_dsp_core::chain::{Chain, ChainSpec};
        use audivane_dsp_core::resample::ManualConfig;
        use audivane_protocol::{ChainConfig, DitherKind, EqProfile, OutputConfig, RateTarget};
        ActiveChain::Single(Box::new(Chain::with_seed(
            ChainSpec {
                config: ChainConfig {
                    eq: Some(EqProfile {
                        preamp_db,
                        ..Default::default()
                    }),
                    upsampler: if target == RateTarget::Off {
                        Default::default()
                    } else {
                        ManualConfig {
                            target,
                            taps: if target == RateTarget::Ratio(64) {
                                160_000
                            } else {
                                4096
                            },
                            ..Default::default()
                        }
                        .into_upsampler_config()
                        .unwrap()
                    },
                    output: OutputConfig {
                        bits: 24,
                        dither: DitherKind::Shaped,
                    },
                    ..ChainConfig::neutral()
                },
                sample_rate: 44_100,
                channels: 2,
                max_block: 512,
                irs: None,
            },
            0x8abf,
        )))
    }

    fn pool() -> Arc<audivane_dsp_core::workers::LanePool> {
        use std::time::Duration;
        let pool = audivane_dsp_core::workers::LanePool::spawn(1, |_| ()).unwrap();
        assert!(pool.wait_started(Duration::from_secs(2)));
        pool.set_min_wait(Duration::from_secs(2));
        pool
    }

    fn attach(chain: &mut ActiveChain, pool: &Arc<audivane_dsp_core::workers::LanePool>) {
        let ActiveChain::Single(chain) = chain else {
            panic!("single follower chain")
        };
        assert!(
            chain
                .attach_follower_workers(pool, &Arc::new(std::sync::atomic::AtomicBool::new(true)))
        );
    }

    fn render_block(rt: &mut FollowerRt, n: usize, deadline: Option<Instant>) -> usize {
        rt.begin_render_period(
            deadline.or_else(|| Some(Instant::now() + std::time::Duration::from_secs(2))),
            true,
        );
        render_chunk(rt, n)
    }

    fn render_chunk(rt: &mut FollowerRt, n: usize) -> usize {
        let start = rt.chain_in as usize;
        for (ch, input) in rt.stage_out.iter_mut().enumerate() {
            for (i, sample) in input[..n].iter_mut().enumerate() {
                *sample = 0.3 * ((i + start) as f64 * (0.031 + ch as f64 * 0.021)).sin();
            }
        }
        rt.chain_out(n, Some(start as i128 * FRAME));
        rt.fifo_frames
    }

    #[test]
    fn follower_worker_preserves_pcm_and_phase_across_a_live_edit() {
        use audivane_protocol::RateTarget;

        for target in [RateTarget::Ratio(64), RateTarget::Rate(96_000)] {
            let pool = pool();
            let initial = || worker_chain(target, -1.0);
            let mut split = initial();
            attach(&mut split, &pool);
            let (mut multi, mut multi_host) = test_follower(split, 44_100);
            let (mut single, mut single_host) = test_follower(initial(), 44_100);
            let mut audible = false;
            for block in 0..84 {
                if block == 56 {
                    let next = worker_chain(target, -3.0);
                    let mut split_next = worker_chain(target, -3.0);
                    attach(&mut split_next, &pool);
                    single_host.offer(next, PlaybackIdentity::default());
                    multi_host.offer(split_next, PlaybackIdentity::default());
                }
                let frames = [229, 512, 113][block % 3];
                let n = render_block(&mut multi, frames, None);
                assert_eq!(n, render_block(&mut single, frames, None));
                assert_eq!(
                    multi.pending(n),
                    single.pending(n),
                    "target {target:?}, block {block}"
                );
                assert_eq!(multi.chain.input_pos(), single.chain.input_pos());
                audible |= single.pending(n).iter().any(|v| v.abs() > 1 << 20);
                single.advance(n);
                multi.advance(n);
                single_host.reap();
                multi_host.reap();
            }
            assert!(audible);
            assert_eq!(multi.swaps_done, 1);
            assert_eq!(pool.stats().inline_runs.load(Ordering::Relaxed), 0);
            assert_eq!(pool.stats().late_blocks.load(Ordering::Relaxed), 0);
        }
    }

    #[test]
    fn follower_misses_do_not_advance_warmup_or_drop_the_playing_chain() {
        use audivane_protocol::RateTarget;
        use std::time::Duration;

        let pool = pool();
        let playing = || worker_chain(RateTarget::Rate(96_000), -1.0);
        let (mut active, mut swaps) = test_follower(playing(), 44_100);
        let (mut reference, _swaps) = test_follower(playing(), 44_100);
        let mut incoming = worker_chain(RateTarget::Rate(96_000), -3.0);
        attach(&mut incoming, &pool);
        swaps.offer(incoming, PlaybackIdentity::default());
        let n = render_block(&mut active, 229, None);
        render_block(&mut reference, 229, None);
        assert!(matches!(active.swap, Swap::Warming { .. }));
        active.advance(n);
        reference.advance(n);

        let n = render_block(
            &mut active,
            113,
            Some(Instant::now() - Duration::from_millis(1)),
        );
        render_block(&mut reference, 113, None);
        assert!(active.render_missed);
        assert_eq!(active.pending(n), reference.pending(n));
        assert_eq!(active.chain.input_pos(), reference.chain.input_pos());
        assert!(matches!(active.swap, Swap::Warming { warmed: 0, .. }));
        assert!(swaps.retired.pop().is_err());
        assert_eq!(active.swaps_done, 0);
    }

    #[test]
    fn follower_crossfade_keeps_blending_when_the_playing_block_finishes_late() {
        use audivane_protocol::RateTarget;
        use std::time::Duration;

        let pool = pool();
        let playing = || worker_chain(RateTarget::Rate(96_000), -1.0);
        let mut outgoing = playing();
        attach(&mut outgoing, &pool);
        let (mut late, mut late_swaps) = test_follower(outgoing, 44_100);
        let (mut on_time, mut on_time_swaps) = test_follower(playing(), 44_100);
        for swaps in [&mut late_swaps, &mut on_time_swaps] {
            swaps.offer(
                worker_chain(RateTarget::Rate(96_000), -10.0),
                PlaybackIdentity::default(),
            );
        }
        for _ in 0..40 {
            let n = render_block(&mut late, 113, None);
            assert_eq!(n, render_block(&mut on_time, 113, None));
            assert_eq!(late.pending(n), on_time.pending(n));
            late.advance(n);
            on_time.advance(n);
            if matches!(late.swap, Swap::Crossfade { .. }) {
                break;
            }
        }
        assert!(matches!(late.swap, Swap::Crossfade { .. }));
        assert!(matches!(on_time.swap, Swap::Crossfade { .. }));

        // Enter the blend with a complete playing block and an expired
        // period. Keep the outgoing worker available to catch any dispatch.
        late.begin_render_period(Some(Instant::now() + Duration::from_secs(2)), true);
        late.period_deadline = Some(Instant::now() - Duration::from_millis(1));
        pool.panic_next(0);
        let n = render_chunk(&mut late, 113);
        assert_eq!(n, render_block(&mut on_time, 113, None));
        assert!(matches!(late.swap, Swap::Crossfade { pos, .. } if pos == n));
        assert_eq!(late.pending(n), on_time.pending(n));
        assert!(late.render_missed);
        assert!(late_swaps.retired.is_empty());
        assert_eq!(pool.stats().panics.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn follower_crossfade_panic_restores_the_playing_chain_and_identity() {
        test_crossfade_rollback(false);
    }

    #[test]
    fn follower_crossfade_timeout_recovers_inline_before_the_lane_returns() {
        test_crossfade_rollback(true);
    }

    fn test_crossfade_rollback(timeout: bool) {
        use audivane_protocol::RateTarget;
        use std::time::Duration;

        let pool = pool();
        let playing = || worker_chain(RateTarget::Rate(96_000), -1.0);
        let (mut active, mut swaps) = test_follower(playing(), 44_100);
        let (mut reference, _swaps) = test_follower(playing(), 44_100);
        let old_identity = PlaybackIdentity { open: 3, config: 1 };
        let next_identity = PlaybackIdentity {
            config: 2,
            ..old_identity
        };
        active.set_playback_identity(old_identity);
        active
            .status
            .config_generation
            .store(next_identity.config, Ordering::Release);
        let mut incoming = worker_chain(RateTarget::Rate(96_000), -10.0);
        attach(&mut incoming, &pool);
        swaps.offer(incoming, next_identity);
        for _ in 0..40 {
            let n = render_block(&mut active, 229, None);
            assert_eq!(n, render_block(&mut reference, 229, None));
            active.advance(n);
            reference.advance(n);
            if matches!(active.swap, Swap::Crossfade { .. }) {
                break;
            }
        }
        assert!(matches!(active.swap, Swap::Crossfade { .. }));

        let deadline = if timeout {
            pool.stall_next(0, Duration::from_millis(500));
            Some(Instant::now() + Duration::from_millis(50))
        } else {
            pool.panic_next(0);
            None
        };
        for deadline in [deadline, None, None] {
            let n = render_block(&mut active, 229, deadline);
            assert_eq!(n, render_block(&mut reference, 229, None));
            assert_eq!(active.pending(n), reference.pending(n));
            assert!(active.pending(n).iter().any(|&v| v != 0));
            assert_eq!(active.identity, old_identity);
            active.advance(n);
            reference.advance(n);
        }
        assert!(matches!(active.swap, Swap::Idle));
        assert_eq!(active.swaps_done, 0);
        assert_eq!(active.status.playing(), old_identity);
        assert!(active.status.rejected(next_identity));
        let failed = swaps.retired.pop().unwrap();
        if timeout {
            assert!(failed.follower_worker_pending());
            return;
        }
        assert!(failed.follower_worker_poisoned());
        active.master_valid = true;
        assert!(active.timed_chain().is_some());

        // The route was posted before control saw the rejection.
        use crate::engine::measure::{ArmGuard, MeasureDevice, MeasureJob, Revision};
        let revision = Arc::new(Revision::default());
        let job = Arc::new(MeasureJob::new(
            MeasureChain::Active,
            true,
            0.0,
            0,
            44_100,
            vec![MeasureDevice::new(
                Some("hw:CARD=USB,DEV=0".into()),
                44_100,
                96_000,
                vec![],
                0,
            )],
        ));
        job.arm_guard
            .set(ArmGuard {
                epoch: revision.epoch(),
                revision,
                pending_main_swap: Arc::default(),
                calibration: true,
            })
            .unwrap();
        active
            .controls
            .measure_slot()
            .post(Some((Arc::clone(&job), 0)));
        active.measure.poll();
        active.check_measurement_chain();
        assert!(job.s0().is_none());
        assert_eq!(job.any_fault(), MeasureFault::Precondition);
    }

    #[test]
    fn follower_repeated_warmup_misses_land_the_edit_via_serial_fade() {
        use audivane_protocol::RateTarget;
        use std::time::Duration;

        let pool = pool();
        let playing = worker_chain(RateTarget::Rate(96_000), -1.0);
        let (mut active, mut swaps) = test_follower(playing, 44_100);
        let mut incoming = worker_chain(RateTarget::Rate(96_000), -3.0);
        attach(&mut incoming, &pool);
        swaps.offer(incoming, PlaybackIdentity::default());
        let n = render_block(&mut active, 512, None);
        active.advance(n);
        for _ in 0..2 {
            // The inline playing side succeeds. The incoming side reaches
            // the tail of the two-render period without any time left.
            let expired = Instant::now() - Duration::from_millis(1);
            let n = render_block(&mut active, 512, Some(expired));
            assert!(active.render_missed);
            assert!(active.pending(n).iter().any(|&v| v != 0));
            active.advance(n);
        }
        assert!(matches!(active.swap, Swap::SerialFadeOut { .. }));
        for _ in 0..40 {
            let n = render_block(&mut active, 512, None);
            assert!(!active.render_missed, "either chain fits on its own");
            active.advance(n);
            if matches!(active.swap, Swap::Idle) {
                break;
            }
        }
        assert_eq!(active.swaps_done, 1);
        assert!(matches!(active.swap, Swap::Idle));
    }

    #[test]
    fn follower_split_period_retries_warmup_only_after_a_fresh_deadline() {
        use audivane_protocol::RateTarget;
        use std::time::Duration;

        let pool = pool();
        let (mut rt, mut swaps) =
            test_follower(worker_chain(RateTarget::Rate(96_000), -1.0), 44_100);
        let mut incoming = worker_chain(RateTarget::Rate(96_000), -3.0);
        attach(&mut incoming, &pool);
        swaps.offer(incoming, PlaybackIdentity::default());
        let n = render_block(&mut rt, 229, None);
        rt.advance(n);

        let expired = Some(Instant::now() - Duration::from_millis(1));
        rt.begin_render_period(expired, true);
        for _ in 0..2 {
            let n = render_chunk(&mut rt, 113);
            rt.advance(n);
        }
        assert!(rt.render_missed);
        assert!(matches!(
            rt.swap,
            Swap::Warming { warmed: 0, first_missed_period: Some(period), .. }
                if period == rt.render_period
        ));
        let n = render_block(&mut rt, 113, None);
        rt.advance(n);
        assert!(matches!(rt.swap, Swap::Warming { warmed: 1.., .. }));
        let n = render_block(&mut rt, 113, expired);
        rt.advance(n);
        assert!(matches!(rt.swap, Swap::SerialFadeOut { .. }));
    }

    #[test]
    fn follower_serial_handover_keeps_the_old_chain_if_the_pending_lane_panics() {
        use audivane_protocol::RateTarget;
        use std::time::Duration;

        let pool = pool();
        let (mut rt, mut swaps) =
            test_follower(worker_chain(RateTarget::Rate(96_000), -1.0), 44_100);
        let old_identity = PlaybackIdentity { open: 1, config: 2 };
        let next_identity = PlaybackIdentity {
            config: 3,
            ..old_identity
        };
        rt.set_playback_identity(old_identity);
        rt.status
            .config_generation
            .store(next_identity.config, Ordering::Release);
        let mut next = worker_chain(RateTarget::Rate(96_000), -3.0);
        attach(&mut next, &pool);
        swaps.offer(next, next_identity);
        let n = render_block(&mut rt, 512, None);
        rt.advance(n);

        pool.stall_next(0, Duration::from_millis(200));
        pool.panic_next(0);
        let n = render_block(
            &mut rt,
            512,
            Some(Instant::now() + Duration::from_millis(20)),
        );
        rt.advance(n);
        let n = render_block(
            &mut rt,
            512,
            Some(Instant::now() - Duration::from_millis(1)),
        );
        rt.advance(n);
        assert!(matches!(rt.swap, Swap::SerialFadeOut { .. }));

        let n = render_block(&mut rt, 512, None);
        rt.advance(n);
        assert_eq!(
            rt.identity, old_identity,
            "an outstanding lane must not be installed"
        );
        let limit = Instant::now() + Duration::from_secs(2);
        while matches!(&rt.swap, Swap::SerialFadeOut { next, .. } if next.follower_worker_pending())
        {
            assert!(Instant::now() < limit);
            std::thread::sleep(Duration::from_millis(1));
        }
        let n = render_block(&mut rt, 512, None);
        assert!(rt.pending(n).iter().any(|&sample| sample != 0));
        assert_eq!(rt.identity, old_identity);
        assert_eq!(rt.swaps_done, 0);
        assert!(rt.status.rejected(next_identity));
        assert!(swaps.retired.pop().unwrap().follower_worker_poisoned());
    }

    #[test]
    fn follower_rejects_stuck_serial_handover_and_lands_newer_offer() {
        use audivane_dsp_core::workers::{LanePool, WorkerHook};
        use audivane_protocol::RateTarget;
        use std::sync::mpsc;
        use std::time::Duration;

        struct HoldFirstJob(Option<mpsc::Receiver<()>>);

        impl WorkerHook for HoldFirstJob {
            fn between_jobs(&mut self) {
                if let Some(release) = self.0.take() {
                    let _ = release.recv_timeout(Duration::from_secs(5));
                }
            }
        }

        let (release, held) = mpsc::channel();
        let held = std::sync::Mutex::new(Some(held));
        let pool = LanePool::spawn(1, move |_| HoldFirstJob(held.lock().unwrap().take())).unwrap();
        assert!(pool.wait_started(Duration::from_secs(2)));

        let mut playing = worker_chain(RateTarget::Rate(96_000), -1.0);
        let ActiveChain::Single(c) = &mut playing else {
            unreachable!();
        };
        let playing_assigned = Arc::new(std::sync::atomic::AtomicBool::new(false));
        assert!(c.attach_follower_workers(&pool, &playing_assigned));
        let (mut rt, mut swaps) = test_follower(playing, 44_100);
        let old = PlaybackIdentity { open: 1, config: 2 };
        let stuck = PlaybackIdentity { config: 3, ..old };
        let newest = PlaybackIdentity { config: 4, ..old };
        rt.set_playback_identity(old);
        rt.status
            .config_generation
            .store(stuck.config, Ordering::Release);

        let mut next = worker_chain(RateTarget::Rate(96_000), -3.0);
        attach(&mut next, &pool);
        swaps.offer(next, stuck);
        let n = render_block(&mut rt, 512, None);
        rt.advance(n);
        let n = render_block(
            &mut rt,
            512,
            Some(Instant::now() + Duration::from_millis(50)),
        );
        assert!(matches!(&rt.swap, Swap::Warming { next, .. }
            if next.follower_worker_pending()));
        assert!(rt.render_missed);
        rt.advance(n);

        // The playing chain can still run both lanes even once it is
        // eligible to dispatch to the same busy worker.
        playing_assigned.store(true, Ordering::Release);
        let n = render_block(&mut rt, 512, None);
        assert!(rt.render_missed);
        assert!(rt.pending(n).iter().any(|&v| v != 0));
        rt.advance(n);
        let Swap::SerialFadeOut { fade, .. } = &mut rt.swap else {
            panic!("two missed periods should select serial handover");
        };
        // Exercise a hold that began at the end of a latency-changing fade.
        *fade = OutFade::new(fade.frames(), 0.0);

        rt.status
            .config_generation
            .store(newest.config, Ordering::Release);
        swaps.offer(worker_chain(RateTarget::Rate(96_000), -6.0), newest);
        for _ in 0..SERIAL_LANE_HOLD_PERIODS {
            let n = render_block(&mut rt, 512, None);
            assert!(matches!(&rt.swap, Swap::SerialFadeOut { next, .. }
                if next.follower_worker_pending()));
            assert!(rt.pending(n).iter().all(|&v| v == 0));
            rt.advance(n);
        }
        let n = render_block(&mut rt, 512, None);
        assert!(rt.pending(n).iter().any(|&v| v != 0));
        assert_eq!(rt.identity, old);
        assert!(rt.status.rejected(stuck));
        rt.advance(n);

        for _ in 0..40 {
            swaps.reap();
            assert!(swaps.retired.is_empty());
            let n = render_block(&mut rt, 512, None);
            rt.advance(n);
            if rt.identity == newest && matches!(rt.swap, Swap::Idle) {
                break;
            }
        }
        assert_eq!(rt.identity, newest);
        assert_eq!(rt.swaps_done, 1);
        swaps.reap();
        assert!(swaps.retired.is_empty());
        assert!(!pool.is_idle(0));
        release.send(()).unwrap();
    }

    #[test]
    fn follower_primes_inline_and_skips_a_demoted_worker_during_playback() {
        use crate::engine::follower::{FollowerPcm, PcmFault, prime_device};
        use crate::engine::workers::FollowerWorker;
        use audivane_protocol::RateTarget;

        #[derive(Default)]
        struct Pcm {
            frames: usize,
            started: bool,
        }
        impl FollowerPcm for Pcm {
            fn status(&mut self) -> Result<(i64, i64), PcmFault> {
                unreachable!()
            }
            fn avail(&mut self) -> Result<usize, PcmFault> {
                unreachable!()
            }
            fn wait(&mut self, _: u32) -> Result<bool, PcmFault> {
                unreachable!()
            }
            fn write(&mut self, samples: &[i32]) -> Result<usize, PcmFault> {
                self.frames += samples.len() / 2;
                Ok(samples.len() / 2)
            }
            fn start(&mut self) -> Result<(), PcmFault> {
                self.started = true;
                Ok(())
            }
            fn needs_restart(&self) -> bool {
                false
            }
        }

        let pool = pool();
        let worker = FollowerWorker::with_test_pool(Arc::clone(&pool));
        let mut chain = worker_chain(RateTarget::Rate(96_000), -1.0);
        let ActiveChain::Single(c) = &mut chain else {
            unreachable!()
        };
        assert!(worker.attach(c));
        let (mut rt, _swaps) = test_follower(chain, 44_100);
        let worker = Arc::new(worker);
        rt.set_worker(Some(Arc::clone(&worker)));
        pool.panic_next(0);
        let mut pcm = Pcm::default();
        prime_device(&mut pcm, &mut rt).unwrap();
        assert!(pcm.started && pcm.frames >= rt.p.buffer);
        assert_eq!(pool.stats().panics.load(Ordering::Relaxed), 0);
        assert!(!rt.chain.follower_worker_pending());
        assert!(!rt.render_missed);
        assert!(!rt.status.worker_can_reopen.load(Ordering::Acquire));

        // The worker was ready during prime but lost priority by the next
        // period. Neither path may hand it a lane.
        worker.set_test_realtime(false);
        rt.fill(rt.p.period);
        assert_eq!(pool.stats().panics.load(Ordering::Relaxed), 0);
        assert!(!rt.render_missed);
    }

    #[test]
    fn follower_worker_deadline_survives_an_in_flight_lane_and_recovers() {
        use audivane_protocol::RateTarget;
        use std::time::Duration;

        let pool = pool();
        let mut chain = worker_chain(RateTarget::Rate(96_000), -1.0);
        attach(&mut chain, &pool);
        let (mut rt, _swaps) = test_follower(chain, 44_100);
        pool.stall_next(0, Duration::from_millis(200));
        let deadline = Instant::now() + Duration::from_millis(50);
        let n = render_block(&mut rt, 113, Some(deadline));
        assert!(rt.render_missed);
        assert!(rt.pending(n).iter().all(|&v| v == 0));
        rt.advance(n);

        // Let the worker finish off the audio path, then check recovery
        // starts at the phase the lost block left on its rational grid.
        let limit = Instant::now() + Duration::from_secs(2);
        while rt.chain.follower_worker_pending() {
            assert!(Instant::now() < limit, "worker still busy after its stall");
            std::thread::sleep(Duration::from_millis(1));
        }
        let want = rt.chain.output_frames(229);
        pool.panic_next(0);
        let n = render_block(&mut rt, 229, None);
        assert_eq!(n, want);
        assert!(!rt.render_missed);
        assert_eq!(pool.stats().panics.load(Ordering::Relaxed), 0);
        assert_eq!(
            rt.chain.input_pos(),
            (113 + 229) % u64::from(rt.p.ratio.down)
        );
    }

    #[test]
    fn follower_worker_panic_silences_both_channels_and_keeps_the_frame_grid() {
        use audivane_protocol::RateTarget;

        let pool = pool();
        let mut chain = worker_chain(RateTarget::Rate(96_000), -1.0);
        attach(&mut chain, &pool);
        let (mut rt, _swaps) = test_follower(chain, 44_100);
        pool.panic_next(0);
        for frames in [113, 229, 137] {
            let want = rt.chain.output_frames(frames);
            let n = render_block(&mut rt, frames, None);
            assert_eq!(n, want);
            assert!(rt.render_missed);
            assert!(rt.pending(n).iter().all(|&v| v == 0));
            rt.advance(n);
        }
        assert_eq!(
            rt.chain.input_pos(),
            (113 + 229 + 137) % u64::from(rt.p.ratio.down)
        );
        assert_eq!(pool.stats().panics.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn enabling_pp_triode_renders_a_single_chain_per_follower_period() {
        check_pp_triode_swap(false);
    }

    #[test]
    fn pp_triode_swap_keeps_the_follower_room_history_over_the_copy_budget() {
        check_pp_triode_swap(true);
    }

    #[test]
    fn follower_auto_same_rate_serial_swap_keeps_room_history() {
        use crate::engine::pp_swap_tests::RENDERED_FRAMES;
        use audivane_dsp_core::chain::{Chain, ChainSpec};
        use audivane_dsp_core::resample::ManualConfig;
        use audivane_protocol::{
            ChainConfig, CircuitSolverRate, ConvolutionConfig, RateTarget, harmonics_system,
        };

        for (source, factor) in [(44_100, 4), (48_000, 16)] {
            let ratio = RateRatio::integer(factor);
            let period = PERIOD * factor as usize;
            let output = source * factor;
            let build = |solver_rate| {
                let mut h = harmonics_system("tube_output_stage").unwrap().to_config();
                let circuit = h.active_circuits_mut().next().unwrap();
                circuit.solver_rate = solver_rate;
                let mut ir = vec![0.0; 131_072];
                ir[0] = 0.8;
                ir[131_071] = 0.05;
                ActiveChain::Single(Box::new(Chain::new(ChainSpec {
                    config: ChainConfig {
                        harmonics: Some(h),
                        convolution: vec![ConvolutionConfig {
                            enabled: true,
                            ir_path: "synthetic-calibration.wav".into(),
                            gain_db: 0.0,
                            name: None,
                            matrix: None,
                            calibration: true,
                        }],
                        upsampler: ManualConfig {
                            target: RateTarget::Ratio(factor),
                            taps: 16_384,
                            ..Default::default()
                        }
                        .into_upsampler_config()
                        .unwrap(),
                        ..ChainConfig::neutral()
                    },
                    sample_rate: source,
                    channels: CHANNELS,
                    max_block: PERIOD,
                    irs: Some(vec![ir.clone(), ir].into()),
                })))
            };

            let (mut tee, _host) = TeeHost::pair(CHANNELS);
            let key = "hw:CARD=USB,DEV=0";
            tee.add_follower(key, &EngineConfig::default()).unwrap();
            let reader = tee.slots_mut().get_mut(key).unwrap().reader.take().unwrap();
            let status = Arc::new(FollowerStatus::default());
            let mut rt = FollowerRt::new(
                FollowerParams {
                    graph_rate: source,
                    channels: CHANNELS,
                    device_rate: output,
                    period,
                    buffer: 3 * period,
                    ratio,
                },
                reader,
                tee.shared().clone(),
                build(CircuitSolverRate::Auto),
                status.clone(),
                Arc::new(FollowerControls::new(0.0, 0.0)),
            )
            .unwrap();
            status.set_state(crate::engine::follower::FollowerState::Locked);
            rt.master_valid = true;
            status.audible.store(true, Ordering::Relaxed);
            let identity = PlaybackIdentity { open: 2, config: 1 };
            status
                .config_generation
                .store(identity.config, Ordering::Release);
            rt.set_playback_identity(identity);
            let (mut host, swaps) = chain_swaps();
            rt.set_swaps(Some(swaps));
            let initial_latency = rt.chain.latency_out_frames();
            let mut reduced = build(CircuitSolverRate::Reduced);
            let new_latency = reduced.latency_out_frames();
            // Same source and DAC rates can be reopened while the builder
            // is still working. An offer from either old identity must
            // retire even when its shape and timing otherwise fit.
            for stale in [
                PlaybackIdentity {
                    open: 1,
                    ..identity
                },
                PlaybackIdentity {
                    config: 0,
                    ..identity
                },
            ] {
                status.record_period_timing(
                    stale,
                    PeriodTiming {
                        load: 1.0,
                        stages: crate::api::StageLoad {
                            upsampler: 0.1,
                            circuit: 0.8,
                            class_ab: 0.0,
                        },
                        reduced: true,
                    },
                );
                status.note_reduced_write(stale);
                assert!(status.take_period_timing(identity).is_none());
                assert!(!status.reduced_written(identity));
                host.offer(reduced, stale);
                assert!(rt.take_chain().is_none());
                reduced = host.retired.pop().unwrap();
            }
            let mut reduced = Some(reduced);
            let mut saw_reduced_timing = false;
            let mut muted_periods = 0;
            for block in 0..80 {
                if block == SWAP_BLOCK {
                    host.offer(reduced.take().unwrap(), identity);
                }
                let stable = matches!(rt.swap, Swap::Idle);
                let timing = rt.start_period_timing();
                for channel in &mut rt.stage_out {
                    for (i, sample) in channel[..PERIOD].iter_mut().enumerate() {
                        let at = (block * PERIOD + i) as f64 / f64::from(source);
                        *sample = 0.1 * (std::f64::consts::TAU * 1000.0 * at).sin();
                    }
                }
                RENDERED_FRAMES.set(Some(0));
                rt.chain_out(PERIOD, Some((block * PERIOD) as i128 * FRAME));
                assert_eq!(RENDERED_FRAMES.replace(None), Some(PERIOD));
                let samples = rt.pending(period);
                assert_eq!(samples.len(), period * CHANNELS);
                if block > SWAP_BLOCK && samples.iter().all(|&x| x == 0) {
                    muted_periods += 1;
                }
                let rendered_reduced = rt.finish_period_timing(timing);
                let measured = status.take_period_timing(identity);
                assert!(stable || measured.is_none());
                if rendered_reduced && !saw_reduced_timing {
                    // Reproduce a short/restarting PCM write: timing is
                    // visible and pressure is recorded, but applying Auto
                    // is confirmed only by a full audible write.
                    assert!(measured.is_some_and(|m| m.reduced));
                    rt.note_pcm_write(rendered_reduced, false);
                    assert!(status.take_pcm_miss(identity));
                    assert!(!status.reduced_written(identity));
                    status.audible.store(false, Ordering::Relaxed);
                    saw_reduced_timing = true;
                } else if rendered_reduced && !status.audible.load(Ordering::Relaxed) {
                    // Restart acquisition can remain muted while the governor
                    // continues to see render timing from the installed chain.
                    assert!(measured.is_some_and(|m| m.reduced));
                    rt.note_pcm_write(rendered_reduced, true);
                    assert!(!status.reduced_written(identity));
                    status.audible.store(true, Ordering::Relaxed);
                } else {
                    rt.note_pcm_write(rendered_reduced, true);
                }
                rt.advance(period);
            }
            assert_eq!(rt.params().device_rate, output);
            assert_eq!(rt.swaps_done, 1);
            assert!(new_latency > initial_latency && saw_reduced_timing);
            assert!(status.reduced_written(identity));
            assert!(muted_periods <= new_latency.div_ceil(period) + 3);
            assert!(host.retired.pop().is_ok());
        }
    }

    fn check_pp_triode_swap(room: bool) {
        let (mut host, _tee) = TeeHost::pair(CHANNELS);
        let key = "hw:CARD=USB,DEV=0";
        host.add_follower(key, &EngineConfig::default()).unwrap();
        let reader = host
            .slots_mut()
            .get_mut(key)
            .unwrap()
            .reader
            .take()
            .unwrap();
        let mut rt = FollowerRt::new(
            FollowerParams {
                graph_rate: RATE,
                channels: CHANNELS,
                device_rate: RATE,
                period: PERIOD,
                buffer: 3 * PERIOD,
                ratio: RateRatio::ONE,
            },
            reader,
            host.shared().clone(),
            chain("pp_triode_amp", room, room),
            Arc::new(FollowerStatus::default()),
            Arc::new(FollowerControls::new(0.0, 0.0)),
        )
        .unwrap();
        let (mut host, swaps) = chain_swaps();
        rt.set_swaps(Some(swaps));
        let next = chain("pp_triode_amp_mismatched", room, true);
        let warm = next.latency_out_frames() + 1024;
        let mut incoming = Some(next);
        check_transition("follower", warm, SWAP_BLOCK + 1, |block, input, out| {
            if block == SWAP_BLOCK {
                host.offer(incoming.take().unwrap(), PlaybackIdentity::default());
            }
            for (c, stage) in rt.stage_out.iter_mut().enumerate() {
                for (frame, sample) in stage[..PERIOD].iter_mut().enumerate() {
                    *sample = f64::from(input[frame * CHANNELS + c]);
                }
            }
            rt.chain_out(PERIOD, Some((block * PERIOD) as i128 * FRAME));
            out.copy_from_slice(rt.pending(PERIOD));
            rt.advance(PERIOD);
        });
        assert_eq!(rt.swaps_done, 1);
        assert!(matches!(rt.swap, Swap::Idle));
        assert_eq!(
            host.retired.pop().unwrap().needs_serial_circuit_handover(),
            room
        );
        assert!(host.retired.pop().is_err());
    }
}
