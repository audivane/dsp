//! `Chain`'s block entry points: interleaved f32 or planar f64 in,
//! quantized output out.

use super::block::{BlockIn, planar_peaks, planar_to_i32, silence};
use super::pipeline::{KnobPlace, Readiness};
use super::{Chain, MAX_CHANNELS};
use crate::Stage;
use crate::level::gain::StereoGainRamp;
use crate::output::dither::ClipStats;
use crate::output::limiter::Limiter;

impl Chain {
    fn skip_volume(&mut self, gain: &StereoGainRamp, frames: usize) {
        self.pipeline.discard_block();
        if let Some(end) = update_end_gain(&self.pipeline, &mut self.end_gain, gain, true) {
            end.advance(frames);
        }
    }

    // A single collision with the outgoing chain recovers automatically.
    // A stuck worker may never report its own stage time to the supervisor.
    // Count consecutive missing blocks across grid recovery until one plays.
    fn missed_custom_worker(&mut self) {
        if self.require_custom_worker {
            self.custom_worker_misses = self.custom_worker_misses.saturating_add(1);
            if self.custom_worker_misses >= 4 {
                self.hold_custom_overload(self.custom_hold_token());
            }
        }
    }

    /// `input`: interleaved f32 at the source rate (as PipeWire delivers).
    /// `out`: interleaved left-justified i32, at least
    /// [`Self::output_frames`]`(frames) * channels` samples; only that many
    /// are written.
    pub fn process_f32(&mut self, input: &[f32], out: &mut [i32]) -> ClipStats {
        let mut unity = StereoGainRamp::unity(self.output_rate());
        self.process_f32_with_gain(input, out, &mut unity)
    }

    /// Like [`Chain::process_f32`], applying `gain` in `f64` before the
    /// optional limiter and final quantizer/dither.
    ///
    /// When the chain is passthrough and `gain` is settled at unity, this runs
    /// the bit-exact bypass path directly.
    pub fn process_f32_with_gain(
        &mut self,
        input: &[f32],
        out: &mut [i32],
        gain: &mut StereoGainRamp,
    ) -> ClipStats {
        self.process_f32_with_gain_tapped(input, out, gain, None)
    }

    /// Like [`Chain::process_f32_with_gain`], additionally copying the
    /// floating-point chain output (after gain, immediately before
    /// quantization/dither) into `tap` as interleaved `f32`.
    pub fn process_f32_with_gain_tapped(
        &mut self,
        input: &[f32],
        out: &mut [i32],
        gain: &mut StereoGainRamp,
        tap: Option<&mut [f32]>,
    ) -> ClipStats {
        self.process_block_in(BlockIn::F32(input), out, gain, tap)
    }

    /// Like [`Chain::process_f32_with_gain_tapped`], from planar `f64`
    /// input: `input[c]` holds the block's frames for channel `c` (every
    /// channel the same length). This is how the processor hands one block
    /// to every chain (the varispeed stage's output, or the source
    /// deinterleaved once).
    ///
    /// `transparent` says the samples are the source's `f32` values exactly
    /// (no stage changed them): only then may a passthrough chain take its
    /// bit-exact shortcut. With `transparent` set, the result is bit for bit
    /// that of the `f32` entry point on the same samples.
    pub fn process_planar_with_gain_tapped(
        &mut self,
        input: &[&[f64]],
        out: &mut [i32],
        gain: &mut StereoGainRamp,
        tap: Option<&mut [f32]>,
        transparent: bool,
    ) -> ClipStats {
        self.process_block_in(BlockIn::Planar { input, transparent }, out, gain, tap)
    }

    fn process_block_in(
        &mut self,
        input: BlockIn<'_>,
        out: &mut [i32],
        gain: &mut StereoGainRamp,
        tap: Option<&mut [f32]>,
    ) -> ClipStats {
        let channels = self.channels;
        assert!(channels != 0, "chain has no channels");
        let frames = input.frames(channels);
        let max_block = self.max_block();
        assert!(
            frames <= max_block,
            "{frames} frames is more than the {max_block} frame max_block"
        );
        let out_frames = self.output_frames(frames);
        assert!(
            out.len() >= out_frames * channels,
            "output buffer too small: {} samples for {out_frames} output frames x {channels}",
            out.len(),
        );
        self.pipeline.clear_harmonics_tap();
        if frames == 0 {
            return ClipStats::default();
        }

        if self.passthrough && gain.is_unity_settled() && input.transparent() {
            match input {
                BlockIn::F32(input) => {
                    if let Some(tap) = tap {
                        let n = input.len().min(tap.len());
                        tap[..n].copy_from_slice(&input[..n]);
                    }
                    crate::output::bypass::f32_to_i32(input, &mut out[..frames * channels]);
                }
                BlockIn::Planar { input, .. } => {
                    planar_to_i32(input, &mut out[..frames * channels], frames, tap);
                }
            }
            // The passthrough copy reports no statistics; the bytes are the
            // input, so the caller can meter it directly.
            return ClipStats::default();
        }

        if self.require_custom_worker
            && (!self.custom_worker_attached() || self.pipeline.idle_lanes() & 2 == 0)
        {
            if !self.custom_worker_attached() {
                self.hold_custom_overload(self.custom_hold_token());
            }
            // Our frame grid advances even when the shared worker is
            // busy with the outgoing chain. Rephase before resuming.
            if let Some(split) = &mut self.pipeline.split {
                split.stalled = true;
                split.note_silence();
            }
            let out_frames = self.pipeline.skip(frames);
            self.skip_volume(gain, out_frames);
            self.missed_custom_worker();
            return silence(out, out_frames, channels, tap, gain);
        }
        let ready = self.pipeline.ready();
        match ready {
            Readiness::Ready => {}
            Readiness::Recovered => {
                self.pipeline
                    .prepare_recovery(self.pipeline.harm_volume, self.pipeline.match_trim);
                self.reset_to(self.pipeline.pos);
            }
            Readiness::Silent => {
                if let Some(split) = &mut self.pipeline.split
                    && split.follower.is_some()
                {
                    split.note_silence();
                }
                let out_frames = self.pipeline.skip(frames);
                self.skip_volume(gain, out_frames);
                self.missed_custom_worker();
                return silence(out, out_frames, channels, tap, gain);
            }
        }
        let Self {
            pipeline,
            quantizer,
            limiter,
            load_gain,
            end_gain,
            plain_dac,
            fall,
            ..
        } = self;
        // The output's store, held for the block (a reference count: no
        // allocation, never the last one).
        let store = std::sync::Arc::clone(&pipeline.dac);
        let learning = pipeline.learning;
        // A Source point: the need to apply and a switch's fall, before the
        // stage runs.
        let knob = pipeline.source_knob_db();
        if let Some(s) = &mut pipeline.source {
            s.need_db = if s.auto {
                store.max_need_db(channels)
            } else {
                0.0
            };
            s.excess_db = 0.0;
            fall.start_block(&store, s.target_db(knob), learning);
            s.excess_db = fall.excess_db();
        }
        input.load(&mut pipeline.planar, frames, channels);
        let idle = pipeline.idle_lanes();
        #[cfg(all(
            feature = "coupled-fit",
            any(not(target_family = "wasm"), target_os = "wasi")
        ))]
        let pos = pipeline.pos;
        let out_frames = pipeline.start(frames, idle);
        // Mute from the faulting frame on the current rational grid. Downstream
        // filters still advance through the full block, but neither their
        // pending output nor dither may leak through a latched speaker mute.
        #[cfg(all(
            feature = "coupled-fit",
            any(not(target_family = "wasm"), target_os = "wasi")
        ))]
        let audible = pipeline
            .speaker
            .as_ref()
            .filter(|s| s.model.fault().is_some())
            .map_or(out_frames, |s| {
                pipeline.ratio.frames_out(pos, s.model.valid_frames())
            });
        #[cfg(not(all(
            feature = "coupled-fit",
            any(not(target_family = "wasm"), target_os = "wasi")
        )))]
        let audible = out_frames;
        // A failed packet invalidates the block, including delayed output and dither.
        let audible = if pipeline.codec_fault { 0 } else { audible };
        // The worker slot could have been claimed after the readiness
        // check. A required stereo split has only one possible submission.
        // With none outstanding, skip finish (which would run both lanes).
        if self.require_custom_worker
            && pipeline.split.as_ref().is_none_or(|s| s.submitted & 2 == 0)
        {
            if let Some(split) = &mut pipeline.split {
                split.stalled = true;
                split.note_silence();
            }
            self.skip_volume(gain, out_frames);
            self.missed_custom_worker();
            return silence(out, out_frames, channels, tap, gain);
        }
        let end = update_end_gain(pipeline, end_gain, gain, ready == Readiness::Recovered);
        let source = pipeline.source.is_some();
        let Some((chans, out_frames)) = pipeline.finish(frames, out_frames) else {
            pipeline.complete_feedback_block(frames);
            if source {
                fall.advance_by(out_frames);
            }
            self.skip_volume(gain, out_frames);
            self.missed_custom_worker();
            return silence(out, out_frames, channels, tap, gain);
        };
        self.custom_worker_misses = 0;
        // Keep inaudible filter tails out of DAC headroom learning and
        // limiter detection once a codec or speaker fault has latched.
        if audible < out_frames {
            for ch in chans.iter_mut().take(channels) {
                ch[audible..out_frames].fill(0.);
            }
        }
        let mut tap_gain = *load_gain;
        make_chans!(calibrated, chans, channels, out_frames);
        load_gain.process(calibrated);
        let chain_peaks = planar_peaks(chans, audible);
        match (end, plain_dac.as_mut()) {
            (Some(end), _) => {
                end.process_planar(chans, out_frames);
                gain.advance(out_frames);
            }
            (None, Some(dac)) => dac.process(&store, fall, chans, out_frames, gain, learning),
            (None, None) => gain.process_planar(chans, out_frames),
        }
        if source {
            fall.advance_by(out_frames);
        }
        if let Some(limiter) = limiter {
            make_chans!(limited, chans, channels, out_frames);
            limiter.process(limited);
        }
        make_chans_ref!(inputs, chans, channels, audible);
        if let Some(tap) = tap {
            assert!(
                tap.len() >= out_frames * channels,
                "tap buffer too small: {} samples for {out_frames} frames x {channels}",
                tap.len()
            );
            tap[audible * channels..out_frames * channels].fill(0.0);
            for i in 0..audible {
                for (ch, chan) in inputs.iter().enumerate() {
                    tap[i * channels + ch] = chan[i] as f32;
                }
            }
        }
        out[audible * channels..out_frames * channels].fill(0);
        let mut stats = quantizer.process(inputs, &mut out[..audible * channels]);
        if let Some(t) = pipeline.harm_tap.as_mut().filter(|t| t.on) {
            tap_gain.process_tap(&mut t.output[..t.frames]);
            t.load_gain = tap_gain.current();
            t.ramping |= tap_gain.moving();
        }
        stats.chain_peak_ch = chain_peaks;
        stats.limiter = limiter.as_mut().map_or(
            audivane_protocol::LimiterStatus::default(),
            Limiter::take_status,
        );
        // The virtual DAC headroom (the output limiter only limits): the
        // plain end's, or the Source point's. The cut heard is the store's
        // while the chain is audible.
        if let Some(dac) = plain_dac.as_mut().filter(|d| d.auto() || d.db > 0.0) {
            stats.limiter.active = true;
            stats.limiter.headroom_db = dac.db;
            stats.limiter.learned_db = store.max_need_db(channels);
            stats.limiter.events += dac.take_events();
        }
        if let Some((headroom_db, learned_db, events)) = pipeline.take_source_status() {
            stats.limiter.active = true;
            stats.limiter.headroom_db = headroom_db;
            stats.limiter.learned_db = learned_db;
            stats.limiter.events += events;
            if learning {
                store.set_heard_db(headroom_db);
            }
        }
        pipeline.complete_feedback_block(frames);
        // Output processing can use up the rest of the follower's window
        // after all the lanes have returned valid samples.
        if let Some(split) = &mut pipeline.split {
            split.note_follower_overrun();
        }
        stats
    }
}

fn update_end_gain<'a>(
    pipeline: &super::pipeline::Pipeline,
    end_gain: &'a mut Option<(StereoGainRamp, bool)>,
    gain: &StereoGainRamp,
    recover: bool,
) -> Option<&'a mut StereoGainRamp> {
    // A Harmonics path: the end takes the caller's gain without the
    // knob where the stage carries it. The caller's ramp moves on
    // untouched (it plays Direct and the next chain).
    match end_gain {
        Some((end, primed)) => {
            let inside = pipeline.source.is_none_or(|s| s.place != KnobPlace::After);
            let knob = if inside {
                crate::math::db::db_to_lin(pipeline.harm_volume)
            } else {
                1.0
            };
            // Never a boost: what the caller asks beyond the knob is
            // the trim, balance and mute, all at or below unity.
            let normalize = |t: f64| {
                if knob.is_finite() && knob > 0.0 {
                    (t / knob).min(1.0)
                } else {
                    0.0
                }
            };
            if recover {
                *end = gain.map_levels(normalize);
            } else {
                end.set_targets(gain.target().map(normalize), *primed);
            }
            *primed = true;
            Some(end)
        }
        None => None,
    }
}
