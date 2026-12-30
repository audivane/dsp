//! Render both sides, align and mix them, then limit and quantize the shared output.

use super::super::MAX_CHANNELS;
use super::super::block::{BlockIn, planar_peaks, silence};
use super::super::pipeline::Readiness;
use super::{AbChain, LIMITED_DB, MatchDelay, Parallel, reset_level_delays, slots_db};
use crate::harmonics::volume::{MatchTrim, load_gain::CalibrationRamp};
use crate::level::gain::StereoGainRamp;
use crate::math::db::{db_to_lin, lin_to_db};
use crate::output::{dither::ClipStats, limiter::Limiter};
use std::sync::Arc;

impl AbChain {
    /// `out`: interleaved left-justified i32, at least
    /// [`Self::output_frames`]`(frames) * channels` samples.
    pub fn process_f32(&mut self, input: &[f32], out: &mut [i32]) -> ClipStats {
        let mut unity = StereoGainRamp::unity(self.output_rate());
        self.process_f32_with_gain(input, out, &mut unity)
    }

    /// Like [`AbChain::process_f32`], applying `gain` in `f64` immediately
    /// before the shared limiter and quantizer/dither.
    pub fn process_f32_with_gain(
        &mut self,
        input: &[f32],
        out: &mut [i32],
        gain: &mut StereoGainRamp,
    ) -> ClipStats {
        self.process_f32_with_gain_tapped(input, out, gain, None)
    }

    /// Like [`AbChain::process_f32_with_gain`], additionally copying the
    /// shared pre-quantizer mix into `tap` as interleaved `f32`.
    pub fn process_f32_with_gain_tapped(
        &mut self,
        input: &[f32],
        out: &mut [i32],
        gain: &mut StereoGainRamp,
        tap: Option<&mut [f32]>,
    ) -> ClipStats {
        self.process_block_in(BlockIn::F32(input), out, gain, tap)
    }

    /// Like [`AbChain::process_f32_with_gain_tapped`], from planar `f64`
    /// input (see [`crate::chain::Chain::process_planar_with_gain_tapped`]; an A/B pair
    /// has no passthrough shortcut, so the flag only documents the input).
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
        let mut stats = self.process_block(input, out, gain, tap);
        // Every block of a pair reports its headroom, a silent one too.
        stats.ab_headroom_db = Some(self.gains.headroom_db);
        stats
    }

    fn process_block(
        &mut self,
        input: BlockIn<'_>,
        out: &mut [i32],
        gain: &mut StereoGainRamp,
        tap: Option<&mut [f32]>,
    ) -> ClipStats {
        let channels = self.channels;
        let frames = input.frames(channels);
        assert!(
            frames <= self.max_block,
            "{frames} frames is more than the {} frame max_block",
            self.max_block
        );
        let out_frames = self.output_frames(frames);
        assert!(
            out.len() >= out_frames * channels,
            "output buffer too small: {} samples for {out_frames} output frames x {channels}",
            out.len()
        );
        let ready_b = match &mut self.parallel {
            Some(p) => p.recover(&mut self.b),
            None => self.b.ready(),
        };
        self.a.clear_harmonics_tap();
        self.b.clear_harmonics_tap();
        self.route_harmonics_tap();
        if frames == 0 {
            return ClipStats::default();
        }

        let ready_a = self.a.ready();
        if ready_a == Readiness::Silent || ready_b == Readiness::Silent {
            self.a.skip(frames);
            self.b.skip(frames);
            self.skip_volume(gain, out_frames);
            return silence(out, out_frames, channels, tap, gain);
        }
        let recovering = ready_a == Readiness::Recovered || ready_b == Readiness::Recovered;
        if recovering {
            self.reset_pair(self.a.pos, true);
        }

        if !self.levels.moving()
            && let Some((db, seconds)) = self.queued_levels.take()
        {
            self.start_levels(db, seconds);
        }
        let Self {
            a,
            b,
            parallel,
            faults,
            ratio,
            delay_a,
            delay_b,
            mix,
            weights,
            quantizer,
            quantizer_b,
            discard,
            limiter,
            fade,
            coef_a,
            coef_b,
            lvl_a,
            lvl_b,
            meter_gain,
            weights_out,
            weight_delay,
            weight_pos,
            overs,
            meter,
            cut,
            fall,
            volume_db: last_volume,
            gains,
            fixed_cut,
            knob_db,
            vol_in,
            dac_src,
            vol,
            levels,
            level_delays,
            ..
        } = self;
        let vol_in = *vol_in;
        let dac_src = *dac_src;
        if !levels.has_played() {
            reset_level_delays(level_delays, levels.gains());
        }
        let trims: [MatchTrim; 2] =
            std::array::from_fn(|k| levels.match_trim(k, level_delays[k].gains.len()));
        if knob_db.is_finite() {
            for (k, side) in [&mut *a, &mut *b].into_iter().enumerate() {
                side.harm_volume = *knob_db;
                if vol_in[k] {
                    side.match_trim = trims[k];
                }
            }
        }

        // One virtual DAC headroom for the pair, the output's store: the
        // need as the pair applies it, and a switch's fall, before the
        // stages run (a reference count for the block: no allocation).
        let store = Arc::clone(&a.dac);
        let learning = a.learning;
        let now = slots_db(gain.current());
        match cut.as_mut() {
            Some(cut) => {
                cut.sync(&store);
                fall.start_block(&store, cut.target_db(&now), learning);
                let need = cut.source_need_db(&now);
                for (k, side) in [&mut *a, &mut *b].into_iter().enumerate() {
                    if let Some(s) = side.source.as_mut().filter(|_| dac_src[k]) {
                        s.need_db = need;
                        s.excess_db = fall.excess_db();
                    }
                }
            }
            None => {
                // The fixed cut at the mix, a Harmonics side's Source cut
                // on top. Continue from the cut heard on the selected
                // side, or the active blend during a side fade.
                let knob = if knob_db.is_finite() { *knob_db } else { 0.0 };
                let source = [&mut *a, &mut *b].map(|side| match &mut side.source {
                    Some(s) => {
                        s.need_db = if s.auto {
                            store.max_need_db(channels)
                        } else {
                            0.0
                        };
                        s.excess_db = 0.0;
                        s.target_db(knob)
                    }
                    None => 0.0,
                });
                let heard = blended_cut_db(source, fade.value);
                fall.start_block(&store, gains.headroom_db + heard, learning);
            }
        }

        input.load(&mut a.planar, frames, channels);
        input.load(&mut b.planar, frames, channels);
        // A shared pool needs one idle snapshot and exclusive use during
        // A's chassis solve. With separate pools each side samples its own.
        let idle_a = a.idle_lanes();
        let idle_b = if parallel.is_some() {
            b.idle_lanes()
        } else {
            idle_a | b.idle_lanes()
        };
        let concurrent = parallel.as_ref().is_some_and(Parallel::available);
        let a_chassis = a.has_chassis_worker();
        let defer_b = !concurrent && a_chassis;
        // Preserve the shared-pool snapshot point. With a joint A stage
        // the mix sees B's Source state before its start.
        let b_before_start = b.source;
        let pos = a.pos;
        let mut block_faults = super::fault::Faults::default();
        a.start(frames, if parallel.is_some() { idle_a } else { idle_b });
        if !defer_b {
            b.start(frames, idle_b);
        }
        let deadline = parallel
            .as_mut()
            .filter(|_| concurrent)
            .and_then(|p| p.dispatch(b, frames, out_frames));
        let sources = [a.source, if a_chassis { b_before_start } else { b.source }];
        block_faults.observe(a);
        let a_out = a.finish(frames, out_frames);
        if defer_b {
            // A's line solve may have fallen back while its worker is still busy.
            b.start(frames, b.idle_lanes());
        }
        block_faults.observe(b);
        let audible = faults.latch(block_faults, out_frames, *ratio, pos);
        if faults.muted() {
            meter.set_epoch(0);
        }
        let measuring = meter.epoch() != 0;
        let b_out = if let Some(deadline) = deadline {
            parallel.as_mut().unwrap().join(b, deadline).then(|| {
                let buf = if b.upsampled.is_empty() {
                    &mut b.planar
                } else {
                    &mut b.upsampled
                };
                (&mut buf[..channels], out_frames)
            })
        } else {
            b.finish(frames, out_frames)
        };
        let (Some((a_buf, _)), Some((b_buf, _))) = (a_out, b_out) else {
            a.complete_feedback_block(frames);
            b.complete_feedback_block(frames);
            self.skip_volume(gain, out_frames);
            return silence(out, out_frames, channels, tap, gain);
        };
        delay_a.process(a_buf, out_frames);
        delay_b.process(b_buf, out_frames);
        // Keep both sides advancing, but exclude pending delay output from
        // peak learning and limiter detection after either side faults.
        if audible < out_frames {
            for ch in a_buf.iter_mut().chain(b_buf.iter_mut()) {
                ch[audible..out_frames].fill(0.0);
            }
        }
        let knob = if knob_db.is_finite() { *knob_db } else { 0.0 };
        // While a measurement runs, each side's loudest sample as it would
        // play alone ([`measure_sides`]).
        let mut side_peaks = [0.0; 2];

        // `auto`: each frame's peaks, then the cut at that frame's level
        // gains and volume (a peek at the volume ramp, which runs after the
        // mix), recomputed only while something moves.
        if let Some(cut) = cut.as_mut() {
            let volume_ramps = gain.is_ramping();
            let mut volume = *gain;
            let mut v = slots_db(gain.current());
            // The need may have snapped and a fall started with the block.
            let mut dirty = true;
            for i in 0..out_frames {
                let w = fade.next();
                let ([ga, gb], [ca, cb]) =
                    mix_levels(levels, level_delays, trims, vol_in, i, measuring);
                let rose = learning && cut.push(a_buf, b_buf, i, (ga, gb), &store);
                // The frame a rise or a fall ends on still moves the cut.
                let moving = cut.need.moving() || fall.active();
                cut.need.advance();
                fall.advance();
                if volume_ramps {
                    v = slots_db(volume.next_frame());
                }
                if dirty || rose || moving || volume_ramps {
                    cut.update(&v, fall.excess_db());
                    dirty = false;
                }
                weights[i] = w;
                // The shared cut on the plain sides (a Harmonics side
                // takes it at its Source point).
                let [a, b] = cut.side_lin;
                lvl_a[i] = ga * a;
                lvl_b[i] = gb * b;
                if measuring {
                    meter_gain[0][i] = ca * a;
                    meter_gain[1][i] = cb * b;
                }
                coef_a[i] = (1.0 - w) * lvl_a[i];
                coef_b[i] = w * lvl_b[i];
            }
            *last_volume = v;
            // The cut heard: the plain sides' at the mix, a Harmonics
            // side's at its Source point (the same need, so the same cut
            // at a centred balance).
            let mut heard = if cut.plain[0] || cut.plain[1] {
                cut.db
            } else {
                0.0
            };
            for k in 0..2 {
                if let Some(s) = sources[k].filter(|_| dac_src[k]) {
                    heard = heard.max(s.heard_db(knob));
                }
            }
            gains.headroom_db = heard;
            if learning {
                store.set_heard_db(heard);
            }
        } else {
            let mut excess = db_to_lin(-fall.excess_db());
            for i in 0..out_frames {
                let w = fade.next();
                let ([ga, gb], [ca, cb]) =
                    mix_levels(levels, level_delays, trims, vol_in, i, measuring);
                if fall.active() {
                    fall.advance();
                    excess = db_to_lin(-fall.excess_db());
                }
                weights[i] = w;
                let cut = *fixed_cut * excess;
                lvl_a[i] = ga * cut;
                lvl_b[i] = gb * cut;
                if measuring {
                    meter_gain[0][i] = ca * cut;
                    meter_gain[1][i] = cb * cut;
                }
                coef_a[i] = (1.0 - w) * lvl_a[i];
                coef_b[i] = w * lvl_b[i];
            }
            if learning {
                let source = sources.map(|s| s.map_or(0.0, |s| s.heard_db(knob)));
                let heard = blended_cut_db(source, fade.value);
                store.set_heard_db(gains.headroom_db + heard + fall.excess_db());
            }
        }
        let chain_peaks = match vol {
            None => {
                if measuring {
                    side_peaks = measure_sides(
                        [a_buf, b_buf],
                        out_frames,
                        [lvl_a, lvl_b],
                        *gain,
                        [None, None],
                        meter_gain,
                    );
                    meter.push_gains(a_buf, b_buf, out_frames, [&meter_gain[0], &meter_gain[1]]);
                }
                for (c, dst) in mix.iter_mut().enumerate() {
                    let ac = &a_buf[c];
                    let bc = &b_buf[c];
                    for (i, s) in dst[..out_frames].iter_mut().enumerate() {
                        *s = coef_a[i] * ac[i] + coef_b[i] * bc[i];
                    }
                }
                let chain_peaks = planar_peaks(mix, out_frames);
                gain.process_planar(mix, out_frames);
                chain_peaks
            }
            Some(v) => {
                v.update_ends(gain, knob, vol_in, recovering);
                for c in 0..channels {
                    let (ac, bc) = (&a_buf[c], &b_buf[c]);
                    for i in 0..out_frames {
                        let (pa, pb) = (coef_a[i] * ac[i], coef_b[i] * bc[i]);
                        let mut rest = 0.0;
                        for (k, x) in [(0, pa), (1, pb)] {
                            match &mut v.side[k] {
                                Some(side) => side.mix[c][i] = x,
                                None => rest += x,
                            }
                        }
                        mix[c][i] = rest;
                    }
                }
                if measuring {
                    side_peaks = measure_sides(
                        [a_buf, b_buf],
                        out_frames,
                        [lvl_a, lvl_b],
                        *gain,
                        [0, 1].map(|k| v.side[k].as_ref().map(|s| s.end)),
                        meter_gain,
                    );
                    meter.push_gains(a_buf, b_buf, out_frames, [&meter_gain[0], &meter_gain[1]]);
                }
                gain.process_planar(mix, out_frames);
                for side in v.side.iter_mut().flatten() {
                    side.end.process_planar(&mut side.mix, out_frames);
                    for (m, l) in mix.iter_mut().zip(&side.mix) {
                        for (x, y) in m[..out_frames].iter_mut().zip(&l[..out_frames]) {
                            *x += y;
                        }
                    }
                }
                planar_peaks(mix, out_frames)
            }
        };
        let mut block_overs = [0.0; 2];
        let count = |overs: &mut [f64; 2], w: f64| {
            overs[0] += 1.0 - w;
            overs[1] += w;
        };
        if let Some(limiter) = limiter {
            make_chans!(limited, mix, channels, out_frames);
            // The frame that caused an event entered `age` frames earlier:
            // in this block, or still in the ring of the previous ones.
            let len = weight_delay.len();
            limiter.process_with(limited, |i, age| {
                let w = if age <= i {
                    weights[i - age]
                } else {
                    weight_delay[(*weight_pos + len - (age - i).min(len)) % len]
                };
                count(&mut block_overs, w);
            });
        }
        // The frames leaving the limiter entered it its latency earlier.
        if weight_delay.is_empty() {
            weights_out[..out_frames].copy_from_slice(&weights[..out_frames]);
        } else {
            for (out, &w) in weights_out[..out_frames]
                .iter_mut()
                .zip(&weights[..out_frames])
            {
                *out = std::mem::replace(&mut weight_delay[*weight_pos], w);
                *weight_pos = (*weight_pos + 1) % weight_delay.len();
            }
        }
        // Limiters can still emit earlier frames. Never tap or dither them
        // beyond the common valid prefix, including in output comparisons.
        out[audible * channels..out_frames * channels].fill(0);
        make_chans_ref!(inputs, mix, channels, audible);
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
        let mut stats = match quantizer_b {
            None => {
                // One over per clipped frame, whatever the channels.
                let mut last_clip = usize::MAX;
                quantizer.process_with(inputs, &mut out[..audible * channels], |i| {
                    if i != last_clip {
                        last_clip = i;
                        count(&mut block_overs, weights_out[i]);
                    }
                })
            }
            Some(quantizer_b) => {
                // Runs of frames from one quantizer: B's where the frame's B
                // weight is at least one half. Both quantize every frame;
                // the other one's frames go to `discard`.
                let mut stats = ClipStats::default();
                let mut start = 0;
                while start < audible {
                    let from_b = weights_out[start] >= 0.5;
                    let end = weights_out[start..audible]
                        .iter()
                        .position(|&w| (w >= 0.5) != from_b)
                        .map_or(audible, |n| start + n);
                    let mut run: [&[f64]; MAX_CHANNELS] = [&[]; MAX_CHANNELS];
                    for (slot, chan) in run.iter_mut().zip(inputs.iter()) {
                        *slot = &chan[start..end];
                    }
                    let run = &run[..channels];
                    let (heard, other) = if from_b {
                        (&mut *quantizer_b, &mut *quantizer)
                    } else {
                        (&mut *quantizer, &mut *quantizer_b)
                    };
                    let samples = start * channels..end * channels;
                    let side = usize::from(from_b);
                    let mut last_clip = usize::MAX;
                    stats.merge(heard.process_with(run, &mut out[samples.clone()], |i| {
                        if i != last_clip {
                            last_clip = i;
                            block_overs[side] += 1.0;
                        }
                    }));
                    other.process(run, &mut discard[samples]);
                    start = end;
                }
                stats
            }
        };
        overs[0] += block_overs[0];
        overs[1] += block_overs[1];
        stats.chain_peak_ch = chain_peaks;
        stats.ab_overs = block_overs;
        stats.limiter = limiter.as_mut().map_or(
            audivane_protocol::LimiterStatus::default(),
            Limiter::take_status,
        );
        // Limiting (the cut is applied before the limiter): a measured
        // match must not lock on it silently. On either side: the one not
        // heard would be limited as much when selected.
        let ceiling = limiter.as_ref().map_or(0.0, Limiter::ceiling_dbfs);
        if stats.limiter.gain_reduction_db > LIMITED_DB
            || side_peaks
                .iter()
                .any(|&p| lin_to_db(p) - ceiling > LIMITED_DB)
        {
            meter.note_block_limited(out_frames);
        }
        // The pair's virtual DAC headroom: the cut at the mix and the
        // output's need.
        if let Some(cut) = cut.as_mut() {
            let l = &mut stats.limiter;
            l.active = true;
            l.headroom_db = gains.headroom_db;
            l.learned_db = store.max_need_db(channels);
            l.events += std::mem::take(&mut cut.events);
        }
        // The Harmonics sides' virtual DAC headroom (their Source points).
        for side in [&mut *a, &mut *b] {
            if let Some((headroom_db, learned_db, events)) = side.take_source_status() {
                let l = &mut stats.limiter;
                l.active = true;
                l.headroom_db = l.headroom_db.max(headroom_db);
                l.learned_db = l.learned_db.max(learned_db);
                l.events += events;
            }
        }
        a.complete_feedback_block(frames);
        b.complete_feedback_block(frames);
        stats
    }

    fn skip_volume(&mut self, gain: &StereoGainRamp, frames: usize) {
        self.a.discard_block();
        self.b.discard_block();
        if let Some(v) = &mut self.vol {
            let knob = if self.knob_db.is_finite() {
                self.knob_db
            } else {
                0.0
            };
            v.skip(gain, knob, self.vol_in, frames);
        }
    }
}

/// The knob has already applied its trim at the correct sample. Keep the
/// actual trim history for the meter, and apply calibration now on both sides.
#[inline]
fn mix_levels(
    levels: &mut CalibrationRamp<4>,
    delays: &mut [MatchDelay; 2],
    trims: [MatchTrim; 2],
    vol_in: [bool; 2],
    frame: usize,
    measuring: bool,
) -> ([f64; 2], [f64; 2]) {
    let [a, b, ca, cb] = levels.next_frame();
    let mut playback = [a, b];
    let mut meter = [ca, cb];
    for k in 0..2 {
        if vol_in[k] {
            let trim = delays[k].next(trims[k].gain(frame));
            playback[k] = meter[k];
            if measuring {
                meter[k] /= trim.max(f64::MIN_POSITIVE);
            }
        }
    }
    (playback, meter)
}

/// Finish each side's meter gain by removing the master volume while
/// retaining its calibration and headroom. Also return each side's peak
/// as it would play alone, including volume and level match.
fn measure_sides(
    bufs: [&[Vec<f64>]; 2],
    frames: usize,
    lvl: [&[f64]; 2],
    mut volume: StereoGainRamp,
    mut ends: [Option<StereoGainRamp>; 2],
    meter_gain: &mut [Vec<f64>; 2],
) -> [f64; 2] {
    let mut peaks = [0.0_f64; 2];
    for i in 0..frames {
        let vol = volume.next_frame();
        for k in 0..2 {
            let (play, applied) = match &mut ends[k] {
                Some(end) => {
                    let e = end.next_frame();
                    (e, e[2] / vol[2])
                }
                None => (vol, 1.0),
            };
            let g = applied * meter_gain[k][i];
            meter_gain[k][i] = if g.is_finite() && g > 0.0 { g } else { 1.0 };
            for (c, chan) in bufs[k].iter().enumerate() {
                let p = (chan[i] * lvl[k][i] * play[c.min(2)]).abs();
                if p.is_finite() {
                    peaks[k] = peaks[k].max(p);
                }
            }
        }
    }
    peaks
}

/// The amplitude-weighted Source cut during a side fade.
fn blended_cut_db([a, b]: [f64; 2], weight_b: f64) -> f64 {
    if weight_b == 0.0 || a == b {
        a
    } else if weight_b == 1.0 {
        b
    } else {
        -lin_to_db((1.0 - weight_b) * db_to_lin(-a) + weight_b * db_to_lin(-b))
    }
}
