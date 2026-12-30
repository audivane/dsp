//! The processor as the driver's audio processor.

use super::DaemonProcessor;
use super::block::out_rate;
use super::chain::ActiveChain;
use super::cmd::{PlayMode, RtDspCmd};
use super::swap::{SwapPhase, Transition};
use crate::engine::measure::BlockCtx;
use audivane_dsp_core::chain::Side;
use audivane_dsp_core::output::bypass::f32_to_i32;
use audivane_io_core::driver::EngineAudioProcessor;
use audivane_io_core::varispeed::rt::VarispeedPort;
use audivane_protocol::RateRatio;
use audivane_protocol::ipc::{AbSide, OutputChannels, SinkChoice};
use std::sync::atomic::Ordering;

impl DaemonProcessor {
    fn publish_stage_overlap_delay(&self, sink: SinkChoice, ratio: RateRatio) {
        let delay = match &self.active_chain {
            ActiveChain::Single(c) if sink == SinkChoice::Dsp && self.plays_active(sink, ratio) => {
                c.stage_overlap_delay_out_frames()
            }
            _ => 0,
        };
        self.meters.set_stage_overlap_delay(delay);
    }

    /// The stem stage's delay on `sink` (it runs on the DSP sink only),
    /// graph frames.
    fn stems_delay(&self, sink: SinkChoice) -> usize {
        if sink == SinkChoice::Dsp {
            self.stems.delay_frames()
        } else {
            0
        }
    }

    /// The output path's DSP delay, output frames: the chain and the stage,
    /// and the multi-device alignment ahead of them (`0, 0` on Direct or
    /// bypass).
    fn latency_parts(&self, active_sink: SinkChoice) -> (usize, usize) {
        if !self.chain_runs(active_sink, self.running_ratio) {
            (0, 0)
        } else {
            // The stage's delay (nominal frames) counts at the output rate.
            let stage = if self.mode(active_sink, self.running_ratio) == PlayMode::Full {
                self.vs
                    .latency_frames(self.active_rate, self.vs_channels())
                    .map_or(0, |l| (l * self.running_ratio.as_f64()).round() as usize)
            } else {
                0
            };
            // The alignment delay (multi-device), source frames ahead of
            // the stage: at its speed, at the output rate.
            // The stem stage's delay is source delay ahead of the tee too.
            let align = self.tee.delay_frames() + self.stems_delay(active_sink);
            let align = if align > 0 && self.mode(active_sink, self.running_ratio) == PlayMode::Full
            {
                let s = if stage > 0 {
                    self.vs.tee_view().map_or(1.0, |v| v.speed)
                } else {
                    1.0
                };
                (align as f64 / s * self.running_ratio.as_f64()).round() as usize
            } else {
                0
            };
            (self.active_chain.latency_out_frames() + stage, align)
        }
    }
}

impl EngineAudioProcessor for DaemonProcessor {
    fn note_output_route(&mut self, device: &str, pair: OutputChannels) {
        self.measure.note_output_route(device, pair);
    }

    fn set_device_period(&mut self, period_out: u32) {
        self.device_period = (period_out != 0).then_some(period_out);
    }

    fn note_processing_load(&mut self, load: f64) {
        if load.is_finite() && load >= 0.0 {
            self.last_processing_load = Some(load);
            self.processing_load = Some(load.max(self.processing_load.unwrap_or(0.0) * 0.98));
        }
    }

    fn running_generation(&self) -> u64 {
        self.newest_running_generation()
    }

    fn poll_updates(
        &mut self,
        active_sink: SinkChoice,
        graph_rate: u32,
        actual_ratio: RateRatio,
        is_streaming: bool,
    ) {
        self.active_rate = graph_rate.max(8_000);
        self.running_ratio = actual_ratio;
        if actual_ratio.is_unity() {
            // The device is at x1 again (a reopen landed): bypass plays.
            self.meters.set_bypass_muted(false);
        }
        self.sync_volume_state(out_rate(self.active_rate, actual_ratio), is_streaming);
        self.flush_recycle_stash();

        // Drain lightweight control commands before processing swaps.
        // A DSP toggle is decided with the swaps below (latest wins).
        let mut toggle = None;
        while let Ok(cmd) = self.cmd_rx.pop() {
            match cmd {
                RtDspCmd::AbSelect { side, crossfade_ms } => {
                    // With a builder, only it writes the incoming side. A
                    // queued command can outlive the pair it addressed.
                    if let Some(selects) = &mut self.ab_selects {
                        if !selects.receive() {
                            continue;
                        }
                    } else {
                        self.ab_side
                            .store(crate::engine::side_to_u8(side), Ordering::Release);
                    }
                    let s = match side {
                        AbSide::A => Side::A,
                        AbSide::B => Side::B,
                    };
                    let out_rate = f64::from(out_rate(self.active_rate, self.active_chain.ratio()));
                    let frames = ((crossfade_ms.max(0.0) / 1000.0) * out_rate).round() as usize;
                    self.active_chain.ab_select(s, frames);
                    match &mut self.swap_phase {
                        SwapPhase::Idle | SwapPhase::FadeInNew(_) | SwapPhase::SerialFadeIn(_) => {}
                        SwapPhase::Warming { new_chain, .. } => new_chain.ab_select(s, frames),
                        SwapPhase::Crossfading { fading_old, .. } => {
                            fading_old.ab_select(s, frames)
                        }
                        SwapPhase::FadeOutOld { pending_new, .. }
                        | SwapPhase::SerialFadeOut { pending_new, .. } => {
                            pending_new.ab_select(s, frames)
                        }
                    }
                }
                RtDspCmd::AbLevel { offset_db } => {
                    // Every pair that may play: the audible one, any in a
                    // swap with it, and one taken off the queue but not
                    // playing yet.
                    self.each_chain(|c| c.ab_set_level_offset(offset_db));
                }
                RtDspCmd::LoadCalibration { key, required_db } => {
                    self.land_load_measurement(key, required_db);
                }
                RtDspCmd::SetDspEnabled(en) => toggle = Some((en, false)),
                RtDspCmd::SetDspEnabledHolding(en) => toggle = Some((en, true)),
                RtDspCmd::RunSelfTest(job) => {
                    self.execute_selftest(&job);
                }
            }
        }

        self.measure.poll();
        // Varispeed stages (install, retire) before the chains.
        let full = self.mode(active_sink, actual_ratio) == PlayMode::Full;
        self.vs.poll_cmds(is_streaming, full);
        // The stem stage: installs, edits, retirement.
        self.stems.poll(is_streaming);
        // The tee: followers' rings, the alignment. Nothing streams (a
        // prime, a pause): the master's map restarts.
        self.tee.set_measuring(!self.measure.idle());
        self.tee.poll_cmds(self.active_rate);
        self.vs.set_command_lead(self.tee.command_lead_frames());
        self.vs.set_followed(self.tee.is_active());
        // After the stretch the alignment delay holds this much of its
        // output: a stop of the stretch lets it play out first.
        self.vs.set_post_delay(self.tee.post_delay_frames());
        if !is_streaming && self.tee.is_active() {
            self.tee.note_block(None, 0, (1.0, 1.0), false);
        }

        // Never allow a swap/fade phase to remain stuck when `process_block`
        // is paused, in passthrough, or running a different ratio.
        self.clear_unadvanceable_swap_phase(active_sink, actual_ratio, is_streaming);

        // Coalesce first, including requests whose replacement still
        // waits off RT for calibration.
        self.take_swaps();
        let requested = self.requested_swap();
        self.discard_superseded_swap(actual_ratio);
        if self.recycle_capacity() >= 2
            && self
                .held_swap
                .as_ref()
                .is_some_and(|s| requested > s.swap_seq)
            && let Some(old) = self.held_swap.take()
        {
            self.push_recycle(old.chain);
        }
        if self.active_swap_seq != self.requested_swap() {
            self.active_chain.freeze_load();
        }
        self.check_warmup_budget(actual_ratio);
        if !is_streaming {
            // Nothing plays: a fade has nothing to cover, so the toggle
            // applies now (before a resume's readiness check).
            self.complete_transition(false, actual_ratio);
        } else if matches!(self.transition, Transition::FadingOut { out: None, .. })
            && !self.vs.stopping()
        {
            // The stage's stop ended without its fade (a reset of the
            // port, its port gone).
            self.complete_transition(true, actual_ratio);
        }
        self.plan_transition(toggle, active_sink, actual_ratio, is_streaming);
        if !matches!(self.transition, Transition::FadingOut { .. })
            && self.can_accept_swap()
            && !(is_streaming && self.active_chain.upstream_fading())
            && self
                .held_swap
                .as_ref()
                .is_some_and(|s| self.requested_swap() <= s.swap_seq)
            && let Some(swap) = self.held_swap.take()
        {
            self.begin_swap(
                swap.chain,
                swap.generation,
                swap.swap_seq,
                swap.crossfade,
                active_sink,
                actual_ratio,
                is_streaming,
            );
        }
        self.sync_load_gain();
        self.publish_swap_state();
        let audible = if self.is_dsp_live(active_sink, actual_ratio, is_streaming) {
            self.audible_ab_swap_seq()
        } else {
            0
        };
        self.meters
            .ab_audible_swap_seq
            .store(audible, Ordering::Release);
        self.publish_stage_overlap_delay(active_sink, actual_ratio);
    }

    fn process_block(
        &mut self,
        active_sink: SinkChoice,
        dsp_in: &[f32],
        direct_in: &[f32],
        out: &mut [i32],
        channels: usize,
        ratio: RateRatio,
        graph_rate: u32,
        in_pos: u64,
    ) {
        // Varispeed: a planned block holds the stage's source frames; the
        // stage runs first, once, and every chain gets its planar output.
        // The taps read what the chains hear.
        self.period_frames = dsp_in.len() / channels.max(1);
        let planned = self.vs.take_planned();
        let full = self.mode(active_sink, ratio) == PlayMode::Full;
        // Multi-device: the block's source frames go to the followers'
        // rings, then through the alignment delay, before the stage. With
        // no follower and no delay line, `dsp_in` passes untouched.
        let ch = channels.max(1);
        let dsp_in = match planned {
            Some((_, n_src)) => &dsp_in[..(n_src * ch).min(dsp_in.len())],
            None => dsp_in,
        };
        // The tuning scan hears the source the DSP sink consumes, ahead of
        // Stems and speed; anything else (another sink, a measurement)
        // breaks its run.
        if let Some(spectrum) = self.spectrum.as_mut() {
            if active_sink == SinkChoice::Dsp && self.measure.idle() {
                spectrum.push_source(dsp_in, graph_rate);
            } else {
                spectrum.break_source();
            }
        }
        // A measurement: arm or check it, and mute the other streams
        // before the tee (the followers hear the mute too), on either
        // branch (Keep pitch faults it here).
        let measuring = !self.measure.idle();
        self.tee.set_measuring(measuring);
        let mut inject = false;
        let mut mute_buf = Vec::new();
        if measuring {
            inject = self.measure.begin_block(BlockCtx {
                full,
                sink: active_sink,
                staged: planned.is_some() || self.vs.is_stretch(),
                ratio,
                graph_rate,
                index: self.tee.next_index(),
                frames: dsp_in.len() / ch,
                delay: self.tee.delay_frames(),
                delay_fading: self.tee.delay_fading(),
                chain_latency: self.active_chain.latency_out_frames(),
                chain_tail: self.active_chain.tail_out_frames(),
                pre_mute: self.active_chain.pre_mute_out_frames(),
                chain_installs: self.chain_installs,
                chain_swapping: self.chain_swapping(),
                chain_ready: self.is_chain_ready(active_sink, ratio, Some(self.requested_swap()))
                    && match &self.active_chain {
                        super::ActiveChain::Ab(ab) => ab.settled_on_a(),
                        _ => true,
                    },
                chain_generation: self.active_generation,
                late_blocks: self.active_chain.worker_late_blocks(),
            });
            mute_buf = std::mem::take(&mut self.measure.mute_buf);
        }
        // Stems: the shared stage remixes the source ahead of the tee, the
        // alignment and varispeed. While a measurement runs it plays
        // neutral with its delay held, and the mute follows it, so the
        // other streams go quiet on time whatever its delay.
        let mut stage = self.stems.take();
        let dsp_in = crate::engine::stems::run_stage(
            &mut stage,
            dsp_in,
            ch,
            graph_rate,
            full && active_sink == SinkChoice::Dsp,
            measuring,
        );
        let muted_len = if measuring && self.measure.mute_source(dsp_in, &mut mute_buf) {
            dsp_in.len()
        } else {
            0
        };
        let dsp_in: &[f32] = if muted_len > 0 {
            &mute_buf[..muted_len]
        } else {
            dsp_in
        };
        self.meter_after_injection = inject;
        let stopped = match planned {
            // Keep pitch: the stretch runs first, and the tee takes its
            // output.
            Some(p) if full && self.vs.is_stretch() => self.process_stretched(
                active_sink,
                p,
                dsp_in,
                out,
                channels,
                ratio,
                graph_rate,
                in_pos,
            ),
            _ => self.process_staged(
                active_sink,
                planned,
                full,
                inject,
                dsp_in,
                direct_in,
                out,
                channels,
                ratio,
                graph_rate,
                in_pos,
            ),
        };
        self.stems.put(stage);
        if measuring {
            self.measure
                .clamp_output(out, self.dac_bits.load(Ordering::Relaxed));
        }
        if inject {
            // Roomcal bypass and keepalive are mixed after the normal
            // meter tap. Accumulate the final guarded PCM exactly once.
            self.meters.record_measurement_output(out, channels);
            self.meter_after_injection = false;
        }
        self.measure
            .end_block(out.len() / ch, self.active_chain.worker_late_blocks());
        if measuring {
            self.measure.mute_buf = mute_buf;
        }
        if self.vs.take_switched() {
            // The stage kind changed (Keep pitch): the tee's frames are
            // source frames or stretched ones, so its map, its epoch and
            // the alignment's history restart, and followers re-sync.
            self.tee.new_stream();
        }
        let channels = channels.max(1);
        match &mut self.transition {
            Transition::FadingOut { out: Some(f), .. } => {
                if f.apply_out(out, channels) {
                    // Silence at this block's end: switch for the next one.
                    self.complete_transition(true, ratio);
                }
            }
            Transition::FadingIn(f) => {
                if f.apply_in(out, channels) {
                    self.transition = Transition::Idle;
                }
            }
            _ => {}
        }
        if stopped.is_some() {
            // The stage stopped under its own fade (inside this call): a
            // toggle waiting for it applies to the next call already (the
            // driver ends the call at the fade), and the raw block fades in.
            if matches!(self.transition, Transition::FadingOut { out: None, .. }) {
                self.complete_transition(true, ratio);
            } else if !matches!(self.transition, Transition::FadingOut { .. }) {
                self.start_fade_in(ratio);
            }
        }
        self.vs.publish();
        self.publish_stage_overlap_delay(active_sink, ratio);
        let live = active_sink == SinkChoice::Dsp && self.plays_active(active_sink, ratio);
        let recent = if matches!(self.swap_phase, SwapPhase::Idle) {
            self.processing_load.unwrap_or(0.0)
        } else {
            0.0
        };
        self.meters.cpu_projection.publish(
            self.active_swap_seq,
            live.then(|| self.active_chain.callback_projection(recent))
                .flatten(),
        );
    }

    fn run_selftest_direct(&mut self, in_samples: &[f32], out_samples: &mut [i32]) {
        f32_to_i32(in_samples, out_samples);
    }

    fn latency_out_frames(&self, active_sink: SinkChoice) -> usize {
        let (filters, align) = self.latency_parts(active_sink);
        filters + align
    }

    fn align_out_frames(&self, active_sink: SinkChoice) -> usize {
        self.latency_parts(active_sink).1
    }

    fn conv_latency_frames(&self, active_sink: SinkChoice) -> usize {
        if self.chain_runs(active_sink, self.running_ratio) {
            self.active_chain.conv_latency_frames()
        } else {
            0
        }
    }

    fn dac_read(&mut self, delay: i64, time_ns: u64) {
        self.tee.dac_read(delay, time_ns);
        self.measure.dac_read(delay, time_ns);
    }

    fn dac_read_fitted(&mut self, delay: i64, time_ns: u64, sync_ns: Option<u64>) {
        if let Some(sync_ns) = sync_ns {
            self.tee.dac_read(delay, sync_ns);
        }
        self.measure.dac_read(delay, time_ns);
    }

    fn alignment_frames(&self, active_sink: SinkChoice) -> usize {
        if self.mode(active_sink, self.running_ratio) == PlayMode::Full {
            self.tee.delay_frames() + self.stems_delay(active_sink)
        } else {
            0
        }
    }

    fn alignment_max_frames(&self, active_sink: SinkChoice) -> usize {
        if self.mode(active_sink, self.running_ratio) == PlayMode::Full {
            let stems = if active_sink == SinkChoice::Dsp {
                self.stems.max_delay_frames()
            } else {
                0
            };
            self.tee.max_delay_frames() + stems
        } else {
            0
        }
    }

    fn chain_tail_frames(&self, active_sink: SinkChoice) -> usize {
        if !self.chain_runs(active_sink, self.running_ratio) {
            return 0;
        }
        // Output frames back to graph frames, rounded up: the flush feeds
        // whole periods anyway.
        let out = self.active_chain.tail_out_frames();
        (out as f64 / self.running_ratio.as_f64().max(f64::MIN_POSITIVE)).ceil() as usize
    }

    fn stream_prepared(&mut self) {
        self.break_tuning_source();
        self.restart_measurement_output();
        self.tee.new_stream();
    }

    fn output_queue_discarded(&mut self) {
        // The driver has already reset DSP history.
        self.measure.take_reset_on_restart();
        self.measure.output_restarted();
    }

    fn output_gap(&mut self, frames: usize) {
        self.break_tuning_source();
        // Driver-inserted silence also advances the measurement clock.
        if frames > 0 {
            self.measure
                .end_block(frames, self.active_chain.worker_late_blocks());
        }
        // A block that played nothing a follower can follow: the device
        // count stays exact and the master's map restarts (a new epoch).
        self.tee.note_block(None, frames, (1.0, 1.0), false);
    }

    fn device_reopened(&mut self) {
        self.break_tuning_source();
        self.restart_measurement_output();
        // A new stream on the device (the same rate too): the output
        // forgets the music's need. It plays from the reopen's fade-in.
        self.dac_headroom.reset();
    }

    fn reset_dsp_state(&mut self) {
        self.clear_custom_target();
        self.settle_swap_phase();
        // A transition ends here (the driver's own fade covers the reset):
        // its toggle applies and a swap it held installs.
        let ratio = self.running_ratio;
        self.complete_transition(false, ratio);
        if self.held_swap.is_some() {
            self.install_held_swap();
        }
        self.active_chain.reset();
        // A new stream: the output forgets the music's need.
        self.dac_headroom.reset();
        self.meters.clear_ab_headroom();
        self.meters.clear_speaker_fault();
        self.meters.set_codec_fault(false);
        self.vs.reset_all();
        self.tee.reset();
        self.stems.reset();
        self.break_tuning_source();
        self.measure.interrupted();
        self.next_pos = 0;
        self.meters.set_bypass_muted(false);
        self.publish_swap_state();
    }

    fn is_chain_ready(
        &self,
        active_sink: SinkChoice,
        actual_ratio: RateRatio,
        required_seq: Option<u64>,
    ) -> bool {
        if !self.chain_runs(active_sink, actual_ratio) {
            return true;
        }
        self.chain_fits(active_sink, actual_ratio)
            && matches!(self.swap_phase, SwapPhase::Idle)
            && required_seq.is_none_or(|req| self.active_swap_seq >= req)
    }

    fn has_chain_for(&self, sink: SinkChoice, ratio: RateRatio) -> bool {
        if !self.chain_runs(sink, ratio) {
            return true;
        }
        let incoming = match &self.swap_phase {
            SwapPhase::Warming { new_chain, .. } => Some(new_chain),
            SwapPhase::FadeOutOld { pending_new, .. }
            | SwapPhase::SerialFadeOut { pending_new, .. } => Some(pending_new),
            _ => None,
        };
        self.chain_fits(sink, ratio) || incoming.is_some_and(|c| self.fits(c, sink, ratio))
    }

    fn varispeed(
        &mut self,
        active_sink: SinkChoice,
        ratio: RateRatio,
        graph_rate: u32,
        channels: usize,
    ) -> Option<&mut dyn VarispeedPort> {
        // The stage feeds the DSP chains only: never Direct or DSP off,
        // never the bypass chain the processor starts with.
        if self.mode(active_sink, ratio) != PlayMode::Full
            || matches!(self.active_chain, ActiveChain::Bypass)
        {
            return None;
        }
        self.vs.port(graph_rate, channels)
    }
}

impl DaemonProcessor {
    /// A tuning scan's source run ends here (a reset, a gap, a reopen).
    fn break_tuning_source(&mut self) {
        if let Some(spectrum) = self.spectrum.as_mut() {
            spectrum.break_source();
        }
    }

    fn restart_measurement_output(&mut self) {
        if self.measure.take_reset_on_restart() {
            self.reset_dsp_state();
        }
        self.measure.output_restarted();
    }
}
