//! A block through the processor: the DSP path, its staged and stretched
//! paths, and a self-test.

use super::chain::{DspIn, SerialHandover, warm_ring_cap};
use super::cmd::SelfTestJob;
use super::meters::CustomTarget;
use super::swap::{SerialFadeIn, SwapPhase};
use super::{ActiveChain, DaemonProcessor, PlayMode};
use crate::control::overload::class_ab::CapLanding;
use crate::engine::harmonics_live::HarmonicsLiveRt;
use crate::engine::spectrum::SpectrumRt;
use crate::engine::varispeed::StopKind;
use audivane_dsp_core::output::bypass::{f32_to_i32, hash_i32};
use audivane_dsp_core::output::dither::ClipStats;
use audivane_dsp_core::time::drift::FRAME;
use audivane_protocol::RateRatio;
use audivane_protocol::SampleFormat;
use audivane_protocol::ipc::SinkChoice;
use std::f64::consts::PI;
use std::sync::atomic::Ordering;

impl DaemonProcessor {
    pub(super) fn execute_selftest(&mut self, job: &SelfTestJob) {
        let total = job.input_f32.len();
        if self.selftest_scratch.len() >= total && job.output_format != Some(SampleFormat::S16) {
            let out = &mut self.selftest_scratch[..total];
            f32_to_i32(&job.input_f32, out);
            let h = hash_i32(out);
            job.actual_hash.store(h, Ordering::Release);
        } else {
            let chunk_cap = self.selftest_scratch.len().max(256);
            if job.output_format == Some(SampleFormat::S16) {
                const OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
                const PRIME: u64 = 0x0000_0100_0000_01b3;
                let mut hash = OFFSET_BASIS;
                let mut offset = 0;
                while offset < total {
                    let take = (total - offset).min(chunk_cap);
                    let out = &mut self.selftest_scratch[..take];
                    f32_to_i32(&job.input_f32[offset..offset + take], out);
                    for &raw in out.iter() {
                        let truncated = raw & !0xffff_i32;
                        for byte in truncated.to_le_bytes() {
                            hash ^= u64::from(byte);
                            hash = hash.wrapping_mul(PRIME);
                        }
                    }
                    offset += take;
                }
                job.actual_hash.store(hash, Ordering::Release);
            } else {
                const OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
                const PRIME: u64 = 0x0000_0100_0000_01b3;
                let mut hash = OFFSET_BASIS;
                let mut offset = 0;
                while offset < total {
                    let take = (total - offset).min(chunk_cap);
                    let out = &mut self.selftest_scratch[..take];
                    f32_to_i32(&job.input_f32[offset..offset + take], out);
                    for &s in out.iter() {
                        for byte in s.to_le_bytes() {
                            hash ^= u64::from(byte);
                            hash = hash.wrapping_mul(PRIME);
                        }
                    }
                    offset += take;
                }
                job.actual_hash.store(hash, Ordering::Release);
            }
        }
        job.actual_frames
            .store((total / 2) as u64, Ordering::Release);
        job.done.store(true, Ordering::Release);
    }
}

impl DaemonProcessor {
    fn meter_block(&self, out: &[i32], channels: usize, stats: ClipStats) {
        // Keep limiter and clipping diagnostics from the chain even when
        // the measurement path supplies the actual PCM later in this call.
        let pcm = if self.meter_after_injection {
            &[][..]
        } else {
            out
        };
        self.meters.record_i32_output(pcm, channels, stats);
    }

    /// The block after the stage (if it ran): `input` is what the chains
    /// get, `input_tap` the same block interleaved (for the input meter
    /// and the pre spectrum; the source itself when no chain runs).
    #[allow(clippy::too_many_arguments)]
    pub(super) fn process_block_in(
        &mut self,
        active_sink: SinkChoice,
        input: DspIn<'_>,
        input_tap: &[f32],
        out: &mut [i32],
        channels: usize,
        ratio: RateRatio,
        graph_rate: u32,
        in_pos: u64,
    ) {
        self.active_rate = graph_rate.max(8_000);
        self.sync_volume_state(out_rate(self.active_rate, ratio), true);
        let in_frames = input.frames(channels);
        self.next_pos = in_pos + in_frames as u64;
        self.flush_recycle_stash();
        self.meters.record_input_peaks(input_tap, channels);

        self.running_ratio = ratio;
        let mode = self.mode(active_sink, ratio);
        let bypass = mode == PlayMode::Bypass;
        let plays_active = self.plays_active(active_sink, ratio);
        // Only the audible, steady main chain can receive this request.
        // Both lanes see the same mute before the worker is dispatched.
        if plays_active
            && !bypass
            && active_sink == SinkChoice::Dsp
            && matches!(self.swap_phase, SwapPhase::Idle)
            && let ActiveChain::Single(chain) = &self.active_chain
        {
            let target = match chain.custom_hold_token() {
                0 if chain.custom_overload_held() => CustomTarget::Held,
                0 => CustomTarget::Inactive,
                token
                    if (self.custom_hold_target == CustomTarget::Ready(token)
                        && self.meters.custom_hold.requested())
                        || (self.active_chain.expert_active()
                            && !chain.custom_worker_attached()) =>
                {
                    if chain.hold_custom_overload(token) {
                        CustomTarget::Held
                    } else {
                        CustomTarget::Inactive
                    }
                }
                token => CustomTarget::Ready(token),
            };
            if target != self.custom_hold_target {
                self.custom_hold_target = target;
                self.meters.change_custom_target(target);
            }
        } else {
            self.clear_custom_target();
        }
        if bypass || !plays_active || active_sink != SinkChoice::Dsp {
            self.meters.class_ab_cap.inactive();
            self.meters.clear_speaker_fault();
            self.meters.set_codec_fault(false);
        }
        if (bypass || !plays_active)
            && let Some(live) = &mut self.harmonics_live
        {
            live.push(None, false, out_rate(graph_rate, ratio), None);
        }
        // Direct or DSP off away from x1 without the resample-only chain
        // (the engine bypass resampler off, or its chain not there yet):
        // nothing can play the source unchanged there, so silence, reported
        // (`MeterBank::bypass_muted`).
        let muted = mode == PlayMode::ResampleOnly && !plays_active;
        self.meters.set_bypass_muted(muted);
        if muted {
            out.fill(0);
            self.meter_block(out, channels, ClipStats::default());
            self.tap_spectrum_i32(input_tap, out, graph_rate, ratio);
            return;
        }
        if bypass {
            // Only at x1 (`chain_runs`).
            let src = input_tap;
            match ratio.as_integer() {
                // Bit-perfect: at most the mute.
                Some(r) if self.dsp_gain.is_unity_settled() => {
                    self.direct_mute.process_f32_to_i32(src, out, channels, r);
                }
                Some(r) => {
                    // The hardware does not carry the whole volume: these
                    // paths must not play louder than requested, so they get
                    // the same digital gain (which includes a digital mute).
                    self.direct_mute.set_muted(self.volume_target.muted, false);
                    let bits = self.dac_bits.load(Ordering::Relaxed);
                    self.dsp_gain.process_f32_to_i32_repeat(
                        src,
                        out,
                        channels,
                        r,
                        Some((&mut self.direct_dither, bits)),
                    );
                }
                // Not reached: bypass plays only at x1.
                None => out.fill(0),
            }
            self.meter_block(out, channels, ClipStats::default());
            self.tap_spectrum_i32(src, out, graph_rate, ratio);
            return;
        }

        // The chain hears the sink that plays (Direct for the resample-only
        // chain), after the stage when it ran.
        let dsp_in = input;
        // Guard against any chain/ALSA transition mismatch cleanly: never
        // emit unprocessed audio, or a chain built for another ratio or
        // graph rate; mute output until a chain that fits is installed.
        if !plays_active {
            out.fill(0);
            self.meter_block(out, channels, ClipStats::default());
            self.tap_spectrum_i32(input_tap, out, graph_rate, ratio);
            return;
        }

        let harmonics_volume_db = self.sync_harmonics_volume();
        let gain_before = self.dsp_gain;
        let ab_swap_seq = self.audible_ab_swap_seq();
        let spectrum_on = self.spectrum.as_ref().is_some_and(SpectrumRt::is_enabled);
        let tap_len = out.len().min(self.post_scratch.len());
        let post_tap = if spectrum_on {
            Some(&mut self.post_scratch[..tap_len])
        } else {
            None
        };
        self.active_chain.align_to(in_pos);
        let epoch = if ab_swap_seq != 0 {
            self.meters.ab_measure_epoch.load(Ordering::Acquire)
        } else {
            0
        };
        self.active_chain.set_ab_measure_epoch(epoch);
        // The harmonics live view: one flag read; copies only while watched.
        let live_on = self
            .harmonics_live
            .as_ref()
            .is_some_and(HarmonicsLiveRt::is_enabled);
        self.active_chain.set_harmonics_tap(live_on);
        let live_rate = out_rate(graph_rate, ratio);
        let live = self.harmonics_live.as_mut().filter(|_| live_on).map(|l| {
            l.set_volume(harmonics_volume_db);
            (l, live_rate)
        });
        let cap_period = if active_sink == SinkChoice::Dsp
            && matches!(self.swap_phase, SwapPhase::Idle)
            && let ActiveChain::Single(chain) = &mut self.active_chain
        {
            let landing = CapLanding::main(self.active_swap_seq, graph_rate, live_rate);
            if let Some(previous) = self.cap_landing.replace(landing)
                && previous != landing
            {
                self.meters.class_ab_cap.retire(previous);
            }
            let mode = self.meters.class_ab_cap.desired(landing);
            chain
                .set_class_ab_work_cap(mode)
                .then(|| (landing, mode, chain.worker_late_blocks()))
        } else {
            None
        };
        if cap_period.is_none() {
            self.meters.class_ab_cap.inactive();
        }
        let timing_before = match &self.active_chain {
            ActiveChain::Single(chain) if matches!(self.swap_phase, SwapPhase::Idle) => {
                chain.stage_timing()
            }
            _ => None,
        };
        let circuit_before = self.active_chain.circuit_totals();
        let mut stats = self.active_chain.process_in_with_gain_live(
            dsp_in,
            out,
            channels,
            self.max_block,
            &mut self.dsp_gain,
            post_tap,
            live,
        );
        if let Some(before) = timing_before
            && let ActiveChain::Single(chain) = &self.active_chain
            && let Some(after) = chain.stage_timing()
        {
            self.meters.record_stage_load(
                self.active_swap_seq,
                graph_rate,
                in_frames,
                before,
                after,
            );
        }
        let circuit_delta = circuit_before
            .zip(self.active_chain.circuit_totals())
            .map(|(before, after)| after.since(before));
        if let Some(delta) = circuit_delta {
            self.meters.record_circuit(delta);
        }
        if let Some((landing, mode, late_before)) = cap_period
            && let ActiveChain::Single(chain) = &self.active_chain
        {
            if chain.worker_late_blocks() != late_before {
                self.meters.class_ab_cap.missed_deadline();
            }
            if timing_before
                .zip(chain.stage_timing())
                .is_some_and(|(before, after)| {
                    after.frames > before.frames && after.class_ab > before.class_ab
                })
            {
                let denied = circuit_delta.is_some_and(|delta| delta.cap_denials != 0);
                self.meters.class_ab_cap.rendered(landing, mode, denied);
                self.meters.class_ab_cap.acknowledge(landing, mode);
            }
        }
        self.active_chain.drain_ab_hops(&self.meters, ab_swap_seq);
        let installs = self.chain_installs;

        let phase = std::mem::replace(&mut self.swap_phase, SwapPhase::Idle);
        match phase {
            SwapPhase::Idle => {}
            SwapPhase::Warming {
                mut new_chain,
                generation,
                swap_seq,
                mut target_frames,
                mut warmed_frames,
                crossfade,
            } => {
                if new_chain.ratio() != ratio {
                    self.push_recycle(new_chain);
                } else if self.requested_swap() > swap_seq {
                    // The next poll can recycle it when there is room.
                    self.swap_phase = SwapPhase::Warming {
                        new_chain,
                        generation,
                        swap_seq,
                        target_frames,
                        warmed_frames,
                        crossfade,
                    };
                } else {
                    if new_chain.align_to(in_pos) {
                        target_frames = target_frames.max(
                            warmed_frames
                                + new_chain
                                    .cold_warm_frames(warm_ring_cap(self.active_rate, ratio)),
                        );
                    }
                    let mut warm_gain = gain_before;
                    warmed_frames += Self::warm_chain_block(
                        &mut new_chain,
                        dsp_in,
                        &mut self.swap_scratch,
                        channels,
                        self.max_block,
                        &mut warm_gain,
                    );
                    if warmed_frames >= target_frames || new_chain.stage_faulted() {
                        self.promote_warmed_chain(new_chain, generation, swap_seq, crossfade);
                    } else {
                        self.swap_phase = SwapPhase::Warming {
                            new_chain,
                            generation,
                            swap_seq,
                            target_frames,
                            warmed_frames,
                            crossfade,
                        };
                    }
                }
            }
            SwapPhase::Crossfading {
                mut fading_old,
                mut fade_pos,
                fade_len,
            } => {
                // Preserve the pair's own fault boundary, including a
                // speaker's valid prefix. Never blend across the mute.
                if fading_old.ratio() != ratio || self.active_chain.stage_faulted() {
                    self.push_recycle(fading_old);
                } else {
                    fading_old.align_to(in_pos);
                    let mut old_gain = gain_before;
                    let total_in_frames = dsp_in.frames(channels);
                    let chunk_in_cap = chunk_in_cap(self.swap_scratch.len(), channels, ratio);
                    let mut done_in = 0usize;
                    let mut done_out = 0usize;
                    while done_in < total_in_frames {
                        let take_in = (total_in_frames - done_in).min(chunk_in_cap);
                        let out_frames = fading_old.output_frames(take_in);
                        let out_samples = out_frames * channels;
                        let in_slice = dsp_in.slice(channels, done_in, take_in);
                        let out_slice =
                            &mut out[done_out * channels..(done_out + out_frames) * channels];
                        let old_buf = &mut self.swap_scratch[..out_samples];
                        fading_old.process_in_with_gain(
                            in_slice,
                            old_buf,
                            channels,
                            self.max_block,
                            &mut old_gain,
                            None,
                        );

                        for f in 0..out_frames {
                            let w_new = if fade_pos < fade_len {
                                fade_pos += 1;
                                let t = (fade_pos as f64) / (fade_len as f64);
                                0.5 - 0.5 * (PI * t).cos()
                            } else {
                                1.0
                            };
                            let w_old = 1.0 - w_new;
                            let base = f * channels;
                            for ch in 0..channels {
                                let blended = (old_buf[base + ch] as f64) * w_old
                                    + (out_slice[base + ch] as f64) * w_new;
                                out_slice[base + ch] =
                                    blended.round().clamp(i32::MIN as f64, i32::MAX as f64) as i32;
                            }
                        }
                        done_in += take_in;
                        done_out += out_frames;
                    }
                    if fade_pos < fade_len {
                        self.swap_phase = SwapPhase::Crossfading {
                            fading_old,
                            fade_pos,
                            fade_len,
                        };
                    } else {
                        self.push_recycle(fading_old);
                    }
                }
            }
            SwapPhase::FadeOutOld {
                mut pending_new,
                generation,
                swap_seq,
                mut fade_pos,
                fade_len,
            } => {
                if pending_new.ratio() != ratio {
                    self.push_recycle(pending_new);
                } else {
                    pending_new.align_to(in_pos);
                    let mut new_gain = gain_before;
                    let total_in_frames = dsp_in.frames(channels);
                    let chunk_in_cap = chunk_in_cap(self.swap_scratch.len(), channels, ratio);
                    let mut done_in = 0usize;
                    let mut done_out = 0usize;
                    let mut switched = false;
                    let mut in_fade_pos = 0usize;
                    while done_in < total_in_frames {
                        let take_in = (total_in_frames - done_in).min(chunk_in_cap);
                        let out_frames = pending_new.output_frames(take_in);
                        let out_samples = out_frames * channels;
                        let in_slice = dsp_in.slice(channels, done_in, take_in);
                        let out_slice =
                            &mut out[done_out * channels..(done_out + out_frames) * channels];
                        let new_buf = &mut self.swap_scratch[..out_samples];
                        pending_new.process_in_with_gain(
                            in_slice,
                            new_buf,
                            channels,
                            self.max_block,
                            &mut new_gain,
                            None,
                        );

                        for f in 0..out_frames {
                            let base = f * channels;
                            if !switched {
                                fade_pos += 1;
                                let t = (fade_pos as f64) / (fade_len as f64);
                                let w_old = 0.5 + 0.5 * (PI * t).cos();
                                for ch in 0..channels {
                                    let scaled = (out_slice[base + ch] as f64) * w_old;
                                    out_slice[base + ch] =
                                        scaled.round().clamp(i32::MIN as f64, i32::MAX as f64)
                                            as i32;
                                }
                                if fade_pos >= fade_len {
                                    switched = true;
                                }
                            } else {
                                let w_new = if in_fade_pos < fade_len {
                                    in_fade_pos += 1;
                                    let t = (in_fade_pos as f64) / (fade_len as f64);
                                    0.5 - 0.5 * (PI * t).cos()
                                } else {
                                    1.0
                                };
                                for ch in 0..channels {
                                    let scaled = (new_buf[base + ch] as f64) * w_new;
                                    out_slice[base + ch] =
                                        scaled.round().clamp(i32::MIN as f64, i32::MAX as f64)
                                            as i32;
                                }
                            }
                        }
                        done_in += take_in;
                        done_out += out_frames;
                    }

                    let faulted = pending_new.stage_faulted();
                    if switched || faulted {
                        let old = self.install_chain(pending_new);
                        self.set_active_swap(generation, swap_seq);
                        self.push_recycle(old);
                        if !faulted && in_fade_pos < fade_len {
                            self.swap_phase = SwapPhase::FadeInNew(
                                super::OutFade::new(fade_len, 0.0).after_frames(in_fade_pos),
                            );
                        }
                    } else {
                        self.swap_phase = SwapPhase::FadeOutOld {
                            pending_new,
                            generation,
                            swap_seq,
                            fade_pos,
                            fade_len,
                        };
                    }
                }
            }
            SwapPhase::SerialFadeOut {
                mut pending_new,
                generation,
                swap_seq,
                mut fade,
            } => {
                if pending_new.ratio() != ratio {
                    self.push_recycle(pending_new);
                } else if fade.apply_out(out, channels) {
                    let warm_frames = pending_new.prepare_serial_handover(self.next_pos, |_| {
                        let copy_budget = self.copy_budget(ratio, self.outgoing_render_load());
                        SerialHandover {
                            outgoing: &mut self.active_chain,
                            copy_budget,
                            ring_cap: warm_ring_cap(self.active_rate, ratio),
                            out_rate: out_rate(self.active_rate, ratio),
                        }
                    });
                    let old = self.install_chain(pending_new);
                    self.set_active_swap(generation, swap_seq);
                    self.push_recycle(old);
                    self.swap_phase = SwapPhase::SerialFadeIn(SerialFadeIn::new(
                        &mut self.active_chain,
                        warm_frames,
                        fade.frames(),
                    ));
                } else {
                    self.swap_phase = SwapPhase::SerialFadeOut {
                        pending_new,
                        generation,
                        swap_seq,
                        fade,
                    };
                }
            }
            SwapPhase::SerialFadeIn(mut fade) => {
                if !fade.apply(&mut self.active_chain, out, channels) {
                    self.swap_phase = SwapPhase::SerialFadeIn(fade);
                }
            }
            SwapPhase::FadeInNew(mut fade) => {
                if !fade.apply_in(out, channels) {
                    self.swap_phase = SwapPhase::FadeInNew(fade);
                }
            }
        }
        self.publish_swap_state();

        // A chain installed below this block's processing: its A/B
        // headroom is the outgoing pair's, not the one now playing.
        if self.chain_installs != installs {
            stats.ab_headroom_db = None;
            // This block still contains outgoing samples. Silence them
            // before publishing a fault from the chain just installed.
            if self.active_chain.stage_faulted() {
                out.fill(0);
                if spectrum_on {
                    self.post_scratch[..tap_len].fill(0.0);
                }
            }
        }
        #[cfg(not(target_family = "wasm"))]
        self.meters.record_speaker_fault(&self.active_chain);
        self.meters.set_codec_fault(match &self.active_chain {
            super::ActiveChain::Single(chain) => chain.codec_fault(),
            super::ActiveChain::Ab(pair) => pair.codec_fault(),
            _ => false,
        });
        self.meter_block(out, channels, stats);
        if spectrum_on && let Some(spectrum) = self.spectrum.as_mut() {
            spectrum.push_pre(input_tap, graph_rate);
            spectrum.push_post_f32(&self.post_scratch[..tap_len], out_rate(graph_rate, ratio));
        }
    }
}

/// The output rate of `ratio` from `graph_rate` (the graph rate when it is
/// not a whole number of Hz, which a negotiated ratio never is).
pub(super) fn out_rate(graph_rate: u32, ratio: RateRatio) -> u32 {
    ratio.output_rate(graph_rate).unwrap_or(graph_rate)
}

/// Largest input block whose output (at most `ceil(n up / down)` frames)
/// fits in `scratch_len` interleaved samples.
pub(super) fn chunk_in_cap(scratch_len: usize, channels: usize, ratio: RateRatio) -> usize {
    let out_frames = scratch_len / channels.max(1);
    if ratio.is_integer() {
        return (out_frames / ratio.up.max(1) as usize).max(1);
    }
    let n = (out_frames as u64 * u64::from(ratio.down)) / u64::from(ratio.up);
    (n.saturating_sub(1) as usize).max(1)
}

impl DaemonProcessor {
    /// A block through varispeed's stage (or none): the tee takes the
    /// source frames, the alignment delays them, then the stage runs.
    /// Returns the stop that ended inside the call.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn process_staged(
        &mut self,
        active_sink: SinkChoice,
        planned: Option<(usize, usize)>,
        full: bool,
        inject: bool,
        dsp_in: &[f32],
        direct_in: &[f32],
        out: &mut [i32],
        channels: usize,
        ratio: RateRatio,
        graph_rate: u32,
        in_pos: u64,
    ) -> Option<StopKind> {
        let ch = channels.max(1);
        let src_frames = dsp_in.len() / ch;
        let index = self.tee.begin_block(src_frames);
        let teeing = self.tee.is_active();
        if teeing && full {
            self.tee.write(index, dsp_in, channels);
        }
        if self.tee.has_delay() {
            // The alignment cap is in playback time: at the slowest speed
            // the stage plays until it settles.
            let (slowest, fastest, ramping) = match (planned, full) {
                (Some(_), true) => self
                    .vs
                    .tee_view()
                    .map_or((1.0, 1.0, false), |v| (v.slowest, v.fastest, v.ramping)),
                _ => (1.0, 1.0, false),
            };
            self.tee.bound_speed(slowest, ramping, src_frames);
            self.tee.note_fastest(fastest);
        }
        // (Read before the line is taken out: the tee reads 0 without it.)
        let delay_frames = self.tee.delay_frames();
        let mut delay = self.tee.take_delay();
        let dsp_in = match delay.as_deref_mut() {
            Some(d) => d.process(dsp_in, channels, full),
            None => dsp_in,
        };
        let v0 = if teeing { self.vs.tee_view() } else { None };
        let mut bufs = self.vs.take_buffers();
        let ran = match planned {
            Some(p) if full => self.vs.run(p, dsp_in, channels, &mut bufs),
            _ => None,
        };
        if ran.is_none() && planned.is_none() {
            self.vs
                .note_block_without_stage(active_sink == SinkChoice::Dsp);
        }
        // A stop ended inside this call: a deferred DSP toggle applies to
        // the next call already (the driver ends the call at the fade).
        let stopped = self.vs.take_stopped();
        match (planned, ran) {
            (_, Some(n)) => {
                let input = DspIn::planar(&bufs.out, n);
                let tap = &bufs.tap[..n * channels];
                self.process_block_in(
                    active_sink,
                    input,
                    tap,
                    out,
                    channels,
                    ratio,
                    graph_rate,
                    in_pos,
                );
            }
            (Some((n, _)), None) => {
                // A plan the stage could not run (not reached): the block
                // plays nothing rather than source frames at a wrong count.
                self.vs.note_refused_plan();
                self.vs.note_block_without_stage(false);
                self.next_pos = in_pos + n as u64;
                out.fill(0);
                self.meters
                    .record_i32_output(out, channels, ClipStats::default());
            }
            (None, None) => {
                let tap = if active_sink == SinkChoice::Direct {
                    direct_in
                } else {
                    dsp_in
                };
                // `active`: the file at the chain's input, by the source
                // index the delayed block carries.
                let mut planar = Vec::new();
                let first = index.saturating_sub(delay_frames as u64);
                let injected = if inject {
                    planar = std::mem::take(&mut self.measure.planar);
                    self.measure.active_input(tap, first, &mut planar)
                } else {
                    None
                };
                let input = match injected {
                    Some(exact) => DspIn::planar_with(&planar, tap.len() / ch, exact),
                    None => DspIn::F32(tap),
                };
                self.process_block_in(
                    active_sink,
                    input,
                    tap,
                    out,
                    channels,
                    ratio,
                    graph_rate,
                    in_pos,
                );
                if !planar.is_empty() {
                    self.measure.planar = planar;
                }
                if inject {
                    // `bypass`: the file after the chain, with the
                    // master's digital volume.
                    let unity = self.dsp_gain.is_unity_settled();
                    let gains = self.dsp_gain.current();
                    let bits = self.dac_bits.load(Ordering::Relaxed);
                    self.measure.bypass_output(out, gains, unity, bits);
                    // `active`: the keepalive after the chain, on the word
                    // the chain wrote.
                    let word = bits.min(self.active_chain.output_bits());
                    self.measure.post_keepalive(out, word);
                }
            }
        }
        self.vs.put_buffers(bufs);
        self.tee.put_delay(delay);
        if teeing {
            self.track_master(
                full,
                planned.is_some(),
                index,
                src_frames,
                v0,
                ran.is_some(),
                out.len() / ch,
                ratio,
            );
        }
        // Commands a plan placed go to the log above, or nowhere.
        self.vs.drain_issued(|_, _| {});
        stopped
    }

    /// A block through the stretch (Keep pitch): it runs on the source
    /// first, and the tee, the alignment delay, the map and the log all take its
    /// output, at nominal speed (followers replay no command: their stages only
    /// correct their clocks). The chains get its planar output, or the delayed
    /// `f32` frames while a follower's alignment runs.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn process_stretched(
        &mut self,
        active_sink: SinkChoice,
        planned: (usize, usize),
        dsp_in: &[f32],
        out: &mut [i32],
        channels: usize,
        ratio: RateRatio,
        graph_rate: u32,
        in_pos: u64,
    ) -> Option<StopKind> {
        let ch = channels.max(1);
        let mut bufs = self.vs.take_buffers();
        let ran = self.vs.run(planned, dsp_in, channels, &mut bufs);
        let stopped = self.vs.take_stopped();
        let n = ran.unwrap_or(planned.0);
        let index = self.tee.begin_block(n);
        let teeing = self.tee.is_active();
        match ran {
            Some(n) => {
                let tap = &bufs.tap[..n * channels];
                if teeing {
                    self.tee.write(index, tap, channels);
                }
                if self.tee.has_delay() {
                    self.tee.bound_speed(1.0, false, n);
                }
                let mut delay = self.tee.take_delay();
                match delay.as_deref_mut() {
                    Some(d) => {
                        let x = d.process(tap, channels, true);
                        self.process_block_in(
                            active_sink,
                            DspIn::F32(x),
                            x,
                            out,
                            channels,
                            ratio,
                            graph_rate,
                            in_pos,
                        );
                    }
                    None => self.process_block_in(
                        active_sink,
                        DspIn::planar(&bufs.out, n),
                        tap,
                        out,
                        channels,
                        ratio,
                        graph_rate,
                        in_pos,
                    ),
                }
                self.tee.put_delay(delay);
            }
            None => {
                // Not reached (see `process_staged`).
                self.vs.note_refused_plan();
                self.vs.note_block_without_stage(false);
                self.next_pos = in_pos + n as u64;
                out.fill(0);
                self.meters
                    .record_i32_output(out, channels, ClipStats::default());
            }
        }
        self.vs.put_buffers(bufs);
        if teeing {
            let out_frames = out.len() / ch;
            let chain_graph = self.active_chain.latency_out_frames() as f64 / ratio.as_f64();
            self.tee.note_chain_latency(chain_graph);
            match ran {
                Some(n) => {
                    let first = self.tee.input_position(index);
                    self.tee.plain_block(first, first + n as i128 * FRAME);
                    let span = self.tee.plain_span(index, n, chain_graph);
                    self.tee
                        .note_block(Some(span), out_frames, (1.0, 1.0), false);
                }
                None => self.tee.note_block(None, out_frames, (1.0, 1.0), false),
            }
        }
        self.vs.drain_issued(|_, _| {});
        stopped
    }
}
