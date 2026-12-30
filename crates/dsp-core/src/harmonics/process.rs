//! The harmonics stage's audio-thread path.

use super::follow::SUB;
use super::{CHUNK, Harmonics, INPUT_LIMIT, InputDelay};
use crate::Stage;
use crate::harmonics::circuit::{
    CircuitStage,
    source::{FEEDBACK_SOURCE_FRAMES, SourceScale},
};
use crate::harmonics::layer::dispatch::LayerGroup;
use crate::harmonics::layer::input_hp::InputHighPass;
use std::time::Duration;
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
use std::time::Instant;

/// A mono worker channel's pre-dispatch history. The filters describe the
/// same fixed path as the live channel. Only their section state is refreshed.
#[derive(Default)]
pub(crate) struct InputHighPassSnapshot {
    filters: Vec<InputHighPass>,
    valid: bool,
}

impl InputHighPassSnapshot {
    pub(crate) fn new(harmonics: &Harmonics) -> Self {
        let mut snapshot = Self::default();
        harmonics.visit_input_high_passes(&mut |hp| snapshot.filters.push(hp.clone()));
        snapshot
    }

    pub(crate) fn capture(&mut self, harmonics: &Harmonics) {
        if self.filters.is_empty() {
            return;
        }
        let mut filters = self.filters.iter_mut();
        harmonics.visit_input_high_passes(&mut |hp| {
            let saved = filters.next().expect("the worker's filter layout is fixed");
            saved.copy_mono_state_from(hp);
        });
        debug_assert!(filters.next().is_none());
        self.valid = true;
    }

    pub(crate) fn invalidate(&mut self) {
        self.valid = false;
    }

    pub(crate) fn filter(&self, owner: &str) -> Option<&InputHighPass> {
        if !self.valid {
            return None;
        }
        self.filters.iter().find(|hp| hp.owner() == owner)
    }
}

/// What a stage's `raw` buffer holds for its groups ([`Harmonics::reach_input`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RawInput {
    None,
    Full,
    Reach,
}

/// Which input a group takes ([`Harmonics::source`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Source {
    /// The clamped input (delayed when the stage runs late).
    Clamped,
    /// Running late: the clamped input now.
    Now,
    /// `raw`: as it comes (or as far as a reach takes it).
    Raw,
}

/// The input clamped to `±(1 + edge)`, non-finite samples 0: a late
/// group's and, past a series layer's edge, a group's that continues by
/// itself (module docs, "Series edge"; `edge` 0: [`clamp_input`]).
#[inline(always)]
pub(crate) fn clamp_reach(chan: &[f64], out: &mut [f64], edge: f64) {
    let r = 1.0 + edge;
    for (x, &s) in out.iter_mut().zip(chan) {
        let v = if s.is_finite() { s } else { 0.0 };
        *x = v.clamp(-r, r);
    }
}

/// The input every layer sees, as the bank clamps it: non-finite samples
/// are 0, the rest clamped to full scale.
#[inline(always)]
pub(crate) fn clamp_input(chan: &[f64], xc: &mut [f64]) {
    for (x, &s) in xc.iter_mut().zip(chan) {
        let v = if s.is_finite() { s } else { 0.0 };
        *x = v.clamp(-1.0, 1.0);
    }
}

impl Stage for Harmonics {
    fn process(&mut self, chans: &mut [&mut [f64]]) {
        self.process_layers(chans);
        self.process_output(chans);
    }

    /// A runtime circuit's latency (its resampling) when one runs instead
    /// of the layers; otherwise the tape layers' (module docs, "Latency"),
    /// in series the layers' sum.
    fn latency_frames(&self) -> usize {
        if !self.enabled {
            return 0;
        }
        let circuit_delay = self.circuit.as_ref().map_or(0, |c| c.latency_frames());
        if self.is_series() {
            return circuit_delay + self.series.iter().map(Stage::latency_frames).sum::<usize>();
        }
        circuit_delay
            + self.delay.as_ref().map_or(0, InputDelay::len)
            + self.protect.as_ref().map_or(0, |p| p.latency_frames())
    }

    fn reset(&mut self) {
        if let Some(supply) = &mut self.fitted_supply {
            supply.reset();
        }
        if let Some(c) = &mut self.circuit {
            c.reset();
        }
        if let Some(k) = &mut self.knob {
            k.settle();
        }
        if let Some(p) = &mut self.pot {
            p.reset();
        }
        if let Some(s) = &mut self.source {
            s.reset();
        }
        if let Some(p) = &mut self.protect {
            p.reset();
        }
        if let Some(d) = &mut self.delay {
            d.reset();
        }
        if let (Some(d), Some(f)) = (&mut self.follow_delay, &self.follow) {
            d.reset(f.offset_db());
        }
        self.bank.reset();
        for group in &mut self.groups {
            group.reset();
        }
        for layer in &mut self.series {
            layer.reset();
        }
        if let Some(supply) = &mut self.shared_supply {
            supply.flush_pos = 0;
            for tap in &mut supply.taps {
                tap.drop.fill(0.0);
            }
        }
        if let Some(out) = &mut self.output {
            out.reset();
        }
        if let Some(hp) = &mut self.input_hp {
            hp.reset();
        }
        self.load_gain.settle();
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct CircuitTiming {
    pub total: Duration,
    pub class_ab: Duration,
}

impl std::ops::AddAssign for CircuitTiming {
    fn add_assign(&mut self, other: Self) {
        self.total += other.total;
        self.class_ab += other.class_ab;
    }
}

impl std::iter::Sum for CircuitTiming {
    fn sum<I: Iterator<Item = Self>>(iter: I) -> Self {
        iter.fold(Self::default(), |mut sum, timing| {
            sum += timing;
            sum
        })
    }
}

impl Harmonics {
    /// The layers on every channel, in place, without the output stage
    /// ([`Self::process_output`]): what the live tap reads. Real-time safe.
    #[inline]
    pub fn process_layers(&mut self, chans: &mut [&mut [f64]]) {
        self.process_layers_timed(chans, false);
    }

    /// The same render with optional timing of the circuit alone.
    #[inline]
    pub(crate) fn process_layers_timed(
        &mut self,
        chans: &mut [&mut [f64]],
        time_circuit: bool,
    ) -> CircuitTiming {
        let frames = chans.iter().map(|chan| chan.len()).max().unwrap_or(0);
        if frames > FEEDBACK_SOURCE_FRAMES && self.has_feedback() {
            // Offline callers can supply more than one graph quantum. Wired
            // stages support up to 32 channels.
            let nch = chans.len().min(self.channels).min(32);
            let mut total = CircuitTiming::default();
            for start in (0..frames).step_by(FEEDBACK_SOURCE_FRAMES) {
                let mut chunk: [&mut [f64]; 32] = std::array::from_fn(|_| &mut [][..]);
                for (out, chan) in chunk.iter_mut().zip(chans.iter_mut()) {
                    let start = start.min(chan.len());
                    let end = (start + FEEDBACK_SOURCE_FRAMES).min(chan.len());
                    *out = &mut chan[start..end];
                }
                total += self.process_layers_block(&mut chunk[..nch], time_circuit);
            }
            return total;
        }
        self.process_layers_block(chans, time_circuit)
    }

    pub(crate) fn has_feedback(&self) -> bool {
        self.circuit().is_some_and(CircuitStage::has_feedback)
            || self.series.iter().any(Self::has_feedback)
    }

    fn process_layers_block(
        &mut self,
        chans: &mut [&mut [f64]],
        time_circuit: bool,
    ) -> CircuitTiming {
        // The power amp and any upstream lines share the same callback
        // budget. Hot input can make rails costly before the first miss
        // and keep them costly through blocks where the latch clears.
        // The drive as the amps get it: through the Source point's clip,
        // the knob and the gain switch.
        let scale = self.feedback_source_scale();
        let mut hot = None;
        let allow_circuit_workers = !self.prepare_feedback_block(
            &mut || {
                *hot.get_or_insert_with(|| {
                    chans
                        .iter()
                        .any(|channel| channel.first().is_some_and(|&v| scale.apply(v).abs() > 1.0))
                })
            },
            chans,
            scale,
        );
        self.process_layers_with_circuit_workers(chans, time_circuit, allow_circuit_workers)
    }

    pub(super) fn prepare_feedback_block(
        &mut self,
        hot_input: &mut impl FnMut() -> bool,
        source: &[&mut [f64]],
        scale: SourceScale,
    ) -> bool {
        let mut inline = false;
        if let Some(amp) = &mut self.circuit {
            amp.prepare_feedback_source(source, scale);
            inline =
                amp.feedback_overload_rendering() || (amp.has_adaptive_feedback() && hot_input());
        }
        for stage in &mut self.series {
            inline |= stage.prepare_feedback_block(hot_input, source, scale);
        }
        inline
    }

    /// [`SourceScale`] for this path: its Source point and knob stages
    /// (each knob at the larger of where it is and where it is going).
    pub(crate) fn feedback_source_scale(&self) -> SourceScale {
        let mut scale = SourceScale::UNITY;
        scale.post = self.source_drive;
        for stage in &self.series {
            let Some(gain) = stage.wire_gain else {
                continue;
            };
            if let Some(source) = &stage.source {
                scale.source = Some(source.ramp_ahead());
                scale.clip |= source.clip;
                scale.post *= gain;
            }
            if let Some(knob) = &stage.knob {
                scale.knob = Some(**knob);
                scale.post *= gain;
            }
            if stage.protect.is_some() {
                scale.cap = crate::harmonics::circuit::source::FEEDBACK_CLIP_DRIVE
                    * crate::math::db::db_to_lin(
                        -crate::harmonics::volume::protect::AMP_PROTECTION_MARGIN_DB,
                    );
            }
        }
        scale
    }

    pub(super) fn process_layers_with_circuit_workers(
        &mut self,
        chans: &mut [&mut [f64]],
        time_circuit: bool,
        allow_circuit_workers: bool,
    ) -> CircuitTiming {
        if !self.enabled {
            return CircuitTiming::default();
        }
        if let Some(gain) = self.wire_gain {
            if let Some(source) = &mut self.source {
                source.process(chans);
            }
            let start = self.knob.as_deref().copied();
            if let Some(knob) = &mut self.knob {
                knob.apply(chans);
            }
            if let Some(pot) = &mut self.pot {
                match start {
                    Some(ramp) => pot.process_knob(chans, ramp),
                    None => pot.process(chans, 1.0),
                }
            }
            if let Some(protect) = &mut self.protect {
                protect.process(chans);
            }
            scale_channels(chans, gain);
            return CircuitTiming::default();
        }
        if self.input_trim != 1.0 {
            scale_channels(chans, self.input_trim);
        }
        if let Some(hp) = &mut self.input_hp {
            hp.process(chans);
        }
        if self.fitted_supply.is_some() {
            clamp_series_input(chans);
            self.process_fitted_supply(chans, allow_circuit_workers);
            return CircuitTiming::default();
        }
        if let Some(c) = &mut self.circuit {
            // The browser build never times the circuit (no clock there).
            #[cfg_attr(all(target_arch = "wasm32", target_os = "unknown"), allow(unused_mut))]
            let mut upstream: CircuitTiming = self
                .series
                .iter_mut()
                .map(|layer| {
                    let elapsed = layer.process_layers_with_circuit_workers(
                        chans,
                        time_circuit,
                        allow_circuit_workers,
                    );
                    layer.process_output(chans);
                    elapsed
                })
                .sum();
            #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
            let start = time_circuit.then(Instant::now);
            c.process_with_circuit_workers(chans, allow_circuit_workers);
            #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
            if let Some(start) = start {
                let elapsed = start.elapsed();
                upstream.total += elapsed;
                if c.policy().caps.selectable() {
                    upstream.class_ab += elapsed;
                }
            }
            return upstream;
        }
        if self.shared_supply.is_some() {
            return self.process_shared_supply(
                chans,
                |_, _, _| {},
                time_circuit,
                allow_circuit_workers,
            );
        }
        if !self.series.is_empty() {
            clamp_series_input(chans);
            return self
                .series
                .iter_mut()
                .map(|layer| {
                    let duration = layer.process_layers_with_circuit_workers(
                        chans,
                        time_circuit,
                        allow_circuit_workers,
                    );
                    layer.process_output(chans);
                    duration
                })
                .sum();
        }
        self.process_approx_layers(chans);
        CircuitTiming::default()
    }

    fn process_approx_layers(&mut self, chans: &mut [&mut [f64]]) {
        clamp_series_input(chans);
        if self.follow.is_some() {
            return if self.follow_delay.is_some() {
                self.process_follow::<true>(chans)
            } else {
                self.process_follow::<false>(chans)
            };
        }
        let nch = chans.len().min(self.channels);
        let chans = &mut chans[..nch];
        if self.groups.is_empty() {
            // The bank alone.
            for (c, chan) in chans.iter_mut().enumerate() {
                self.bank.run(c, chan);
                self.bank.end_block(c);
            }
            return;
        }
        // Channel pairs in lockstep when a kind pairs, so its two serial
        // recurrences (hysteresis) run as 2-lane packed instructions, bit for
        // bit as the single-channel path the channel workers use.
        let mut xc = [[0.0; CHUNK]; 2];
        let mut acc = [[0.0; CHUNK]; 2];
        let mut c = 0;
        while self.paired && c + 1 < nch {
            let (head, tail) = chans.split_at_mut(c + 1);
            let (a, b) = (&mut *head[c], &mut *tail[0]);
            let len = a.len().min(b.len());
            let (a, a_rest) = a.split_at_mut(len);
            let (b, b_rest) = b.split_at_mut(len);
            for (ca, cb) in a.chunks_mut(CHUNK).zip(b.chunks_mut(CHUNK)) {
                self.pair_chunk(c, [ca, cb], &mut xc, &mut acc);
            }
            for ca in a_rest.chunks_mut(CHUNK) {
                self.chunk(c, ca, &mut xc[0], &mut acc[0]);
            }
            for cb in b_rest.chunks_mut(CHUNK) {
                self.chunk(c + 1, cb, &mut xc[1], &mut acc[1]);
            }
            self.end_block(c);
            self.end_block(c + 1);
            c += 2;
        }
        // The rest (every channel when no kind pairs), one at a time.
        for (c, chan) in chans.iter_mut().enumerate().skip(c) {
            for chunk in chan.chunks_mut(CHUNK) {
                self.chunk(c, chunk, &mut xc[0], &mut acc[0]);
            }
            self.end_block(c);
        }
    }
}

impl Harmonics {
    /// Run only the linked spans in frame order. Each receiver sees the
    /// previous frame's RC output, even when its donor is downstream.
    fn process_shared_supply(
        &mut self,
        chans: &mut [&mut [f64]],
        mut trace: impl FnMut(usize, usize, &[f64]),
        time_circuit: bool,
        allow_circuit_workers: bool,
    ) -> CircuitTiming {
        let supply = self.shared_supply.as_mut().expect("linked supplies");
        let nch = chans.len().min(self.channels);
        let chans = &mut chans[..nch];
        let frames = chans.iter().map(|x| x.len()).max().unwrap_or(0);
        let mut next = 0;
        let mut duration = CircuitTiming::default();
        for span in &supply.spans {
            for (offset, layer) in self.series[next..span.layers.start].iter_mut().enumerate() {
                duration += layer.process_series_block(chans, time_circuit, allow_circuit_workers);
                if let Some(first) = chans.first() {
                    trace(next + offset, 0, first);
                }
            }
            let taps = &mut supply.taps[span.taps.clone()];
            let first = span.layers.start;
            let layers = &mut self.series[span.layers.clone()];
            let mut start = 0;
            let mut flush_pos = supply.flush_pos;
            while start < frames {
                let until_flush = SUB - flush_pos;
                let n = layers
                    .iter_mut()
                    .fold(until_flush.min(frames - start), |n, layer| {
                        layer.prepare_series_follow(n)
                    });
                let end = start + n;
                // Rails are channel-local. Each channel can run the entire
                // interval with the same precomputed ramps.
                for (c, chan) in chans.iter_mut().enumerate() {
                    let Some(block) = chan.get_mut(start..end.min(chan.len())) else {
                        continue;
                    };
                    for (i, x) in block.iter_mut().enumerate() {
                        for tap in &*taps {
                            let (_, state) = layers[tap.receiver - first].supply_state(c);
                            state.shared_drop = tap.drop[c];
                        }
                        for (j, layer) in layers.iter_mut().enumerate() {
                            layer.process_series_sample(c, x, i);
                            if c == 0 {
                                trace(first + j, start + i, std::slice::from_ref(x));
                            }
                        }
                        for tap in &mut *taps {
                            let (core, state) = layers[tap.donor - first].supply_state(c);
                            tap.step(c, core.plate_now(state));
                        }
                    }
                    if n == until_flush && !block.is_empty() {
                        for layer in &mut *layers {
                            layer.end_block(c);
                        }
                    }
                }
                for layer in &mut *layers {
                    layer.advance_series_follow(n);
                }
                flush_pos = (flush_pos + n) % SUB;
                start = end;
            }
            next = span.layers.end;
        }
        supply.flush_pos = (supply.flush_pos + frames) % SUB;
        for (offset, layer) in self.series[next..].iter_mut().enumerate() {
            duration += layer.process_series_block(chans, time_circuit, allow_circuit_workers);
            if let Some(first) = chans.first() {
                trace(next + offset, 0, first);
            }
        }
        duration
    }

    /// For a layer outside a supply span, use the ordinary block kernels
    /// with the linked chain's callback-independent follow clock.
    fn process_series_block(
        &mut self,
        chans: &mut [&mut [f64]],
        time_circuit: bool,
        allow_circuit_workers: bool,
    ) -> CircuitTiming {
        if self.follow.is_some() {
            clamp_series_input(chans);
            self.process_follow::<true>(chans);
            CircuitTiming::default()
        } else {
            self.process_layers_with_circuit_workers(chans, time_circuit, allow_circuit_workers)
        }
    }

    /// Output after the first `layers` active stages, keeping downstream
    /// plate donors in the simulation. Used only by mono spectrum traces.
    pub(crate) fn process_trace_after(
        &mut self,
        input: &mut [f64],
        layers: usize,
        out: &mut [f64],
    ) {
        if self.shared_supply.is_some() {
            self.process_shared_supply(
                &mut [input],
                |layer, start, samples| {
                    if layer + 1 == layers {
                        out[start..start + samples.len()].copy_from_slice(samples);
                    }
                },
                false,
                false,
            );
        } else {
            for layer in &mut self.series[..layers] {
                layer.process(&mut [input]);
            }
            out.copy_from_slice(input);
        }
    }

    fn supply_state(
        &mut self,
        channel: usize,
    ) -> (
        &crate::harmonics::layer::tube_dynamics::DynamicsCore,
        &mut crate::harmonics::layer::tube_dynamics::DynamicsState,
    ) {
        self.groups
            .iter_mut()
            .find_map(|group| group.supply_state(channel))
            .expect("the active supply layer has a plate detector")
    }

    fn rectified_runtime(&mut self) -> Option<&mut crate::harmonics::circuit::CircuitStage> {
        self.circuit
            .as_deref_mut()
            .filter(|c| c.is_rectified_set())
            .or_else(|| self.series.iter_mut().find_map(Self::rectified_runtime))
    }

    /// Carry the reservoir and RC voltages of a retained physical link
    /// across a chain edit. Read only idle channels, as the pipeline does
    /// for its other filter state. No allocation.
    pub(crate) fn inherit_supply_state(&mut self, from: &mut Self) {
        if let (Some(next), Some(previous)) = (self.rectified_runtime(), from.rectified_runtime()) {
            next.inherit_rectified_state(previous);
        }
        self.inherit_ordered_supply_state(from);
    }

    /// Channel `c` continues from the matching device's live or saved
    /// input high-pass. Only idle destinations are writable.
    pub(crate) fn inherit_input_high_pass<'a>(
        &mut self,
        c: usize,
        find: &impl Fn(&str) -> Option<(&'a InputHighPass, usize)>,
    ) {
        if let Some(next) = &mut self.input_hp
            && let Some((previous, from_c)) = find(next.owner())
        {
            next.inherit_channel(c, previous, from_c);
        }
        for next in &mut self.series {
            next.inherit_input_high_pass(c, find);
        }
    }

    /// The input high-pass of device `owner` in this stage or its chain.
    pub(crate) fn input_high_pass_of(&self, owner: &str) -> Option<&InputHighPass> {
        self.input_hp
            .as_deref()
            .filter(|hp| hp.owner() == owner)
            .or_else(|| self.series.iter().find_map(|s| s.input_high_pass_of(owner)))
    }

    fn visit_input_high_passes(&self, visit: &mut impl FnMut(&InputHighPass)) {
        if let Some(hp) = &self.input_hp {
            visit(hp);
        }
        for stage in &self.series {
            stage.visit_input_high_passes(visit);
        }
    }

    fn inherit_ordered_supply_state(&mut self, from: &mut Self) {
        if let (Some(next), Some(previous)) = (&mut self.circuit, &from.circuit) {
            next.inherit_line_state(previous);
        }
        for (next, previous) in self.series.iter_mut().zip(&mut from.series) {
            next.inherit_ordered_supply_state(previous);
        }
        let (Some(new), Some(old)) = (&mut self.shared_supply, &from.shared_supply) else {
            return;
        };
        for tap in &mut new.taps {
            let Some(id) = tap.identity else {
                continue;
            };
            let Some(previous) = old.taps.iter().find(|old| old.identity == Some(id)) else {
                continue;
            };
            for (c, (dest, &src)) in tap.drop.iter_mut().zip(&previous.drop).enumerate() {
                *dest = src.min(tap.max_drop);
                let (_, state) = self.series[tap.donor].supply_state(c);
                let (_, old_state) = from.series[previous.donor].supply_state(c);
                state.inherit_plate_envelope(old_state);
            }
        }
    }

    #[inline]
    pub(super) fn process_series_sample(&mut self, c: usize, x: &mut f64, i: usize) {
        let out = series_sample(x);
        if self.follow.is_some() {
            self.follow_sample(c, out, i);
        } else if self.groups.is_empty() {
            self.bank.run(c, out);
        } else {
            self.chunk(c, out, &mut [0.0], &mut [0.0]);
        }
    }

    /// End of a block on channel `c`: the bank's and the layers' filter
    /// states flush their decaying tails.
    #[inline]
    pub(super) fn end_block(&mut self, c: usize) {
        self.bank.end_block(c);
        for group in &mut self.groups {
            group.end_block(c);
        }
    }

    /// With the stage running late (module docs, "Latency"): channel `c`'s
    /// input now, clamped, into `now` for the late groups (and into `raw`
    /// as far as a late clipping or crossover layer reads it), and `out`
    /// delayed in place for everything else; `true` then (else nothing
    /// happens).
    #[inline]
    pub(crate) fn align(
        &mut self,
        c: usize,
        out: &mut [f64],
        now: &mut [f64],
        raw: &mut [f64],
    ) -> bool {
        let Some(d) = self.delay.as_mut() else {
            return false;
        };
        clamp_input(out, now);
        // Clipping layers take all of it; crossover-only ones read as far
        // as the bank's curve does.
        let late = |g: &&LayerGroup| g.latency() > 0;
        if self.groups.iter().filter(late).any(LayerGroup::full_input) {
            clamp_reach(out, raw, INPUT_LIMIT);
        } else if self
            .groups
            .iter()
            .filter(late)
            .any(|g| g.reach_bound().is_some())
        {
            clamp_reach(out, raw, self.bank.edge);
        }
        d.run(c, out);
        true
    }

    /// Which input a group takes: running late, a late group the input now
    /// ([`Self::align`]: as it comes for a clipping layer, clamped for the
    /// others) and the rest the delayed clamped input; on time, the groups
    /// [`Self::reach_input`] filled `raw` for take it.
    #[inline(always)]
    pub(crate) fn source(late: bool, raw: RawInput, group: &LayerGroup) -> Source {
        if late {
            if group.latency() == 0 {
                return Source::Clamped;
            }
            return if group.full_input() || group.reach_bound().is_some() {
                Source::Raw
            } else {
                Source::Now
            };
        }
        let takes = match raw {
            RawInput::None => false,
            RawInput::Full => group.full_input(),
            RawInput::Reach => group.reach_bound().is_some(),
        };
        if takes { Source::Raw } else { Source::Clamped }
    }

    /// When not running late: `raw` the input as it comes for the groups
    /// that take all of it (clipping layers: their curve runs past full
    /// scale and they mix their own dry signal), else, past a series
    /// layer's edge, clamped to `1 + ε` for the groups that continue that
    /// far (module docs, "Series edge"). With both kinds in one stage the
    /// second takes the clamped input and holds.
    #[inline(always)]
    pub(crate) fn reach_input(&self, late: bool, out: &[f64], raw: &mut [f64]) -> RawInput {
        if late {
            return RawInput::None;
        }
        if self.groups.iter().any(LayerGroup::full_input) {
            clamp_reach(out, raw, INPUT_LIMIT);
            RawInput::Full
        } else if self.bank.edge > 0.0 {
            clamp_reach(out, raw, self.bank.edge);
            RawInput::Reach
        } else {
            RawInput::None
        }
    }

    /// One block (at most [`CHUNK`]) of channel `c`: the clamped input
    /// kept, the bank in place, then each group's sum added.
    #[inline]
    fn chunk<const N: usize>(
        &mut self,
        c: usize,
        out: &mut [f64],
        xc: &mut [f64; N],
        acc: &mut [f64; N],
    ) {
        let n = out.len().min(N);
        let (out, xc, acc) = (&mut out[..n], &mut xc[..n], &mut acc[..n]);
        let mut now = [0.0; N];
        let mut raw = [0.0; N];
        let late = self.align(c, out, &mut now[..n], &mut raw[..n]);
        let reach = self.reach_input(late, out, &mut raw[..n]);
        clamp_input(out, xc);
        self.bank.run(c, out);
        for group in &mut self.groups {
            let input: &[f64] = match Self::source(late, reach, group) {
                Source::Clamped => &*xc,
                Source::Now => &now[..n],
                Source::Raw => &raw[..n],
            };
            group.run(c, input, acc, 0);
            for (y, &v) in out.iter_mut().zip(acc.iter()) {
                *y += v;
            }
        }
    }

    /// [`Self::chunk`] on channels `c` and `c + 1` in lockstep (blocks of
    /// equal length).
    #[inline]
    fn pair_chunk(
        &mut self,
        c: usize,
        out: [&mut [f64]; 2],
        xc: &mut [[f64; CHUNK]; 2],
        acc: &mut [[f64; CHUNK]; 2],
    ) {
        let [o0, o1] = out;
        let n = o0.len().min(o1.len()).min(CHUNK);
        let (o0, o1) = (&mut o0[..n], &mut o1[..n]);
        let [x0, x1] = xc;
        let (x0, x1) = (&mut x0[..n], &mut x1[..n]);
        let [a0, a1] = acc;
        let (a0, a1) = (&mut a0[..n], &mut a1[..n]);
        let mut now = [[0.0; CHUNK]; 2];
        let mut raw = [[0.0; CHUNK]; 2];
        let [n0, n1] = &mut now;
        let [r0, r1] = &mut raw;
        let late = self.align(c, o0, &mut n0[..n], &mut r0[..n]);
        self.align(c + 1, o1, &mut n1[..n], &mut r1[..n]);
        let reach = self.reach_input(late, o0, &mut r0[..n]);
        self.reach_input(late, o1, &mut r1[..n]);
        clamp_input(o0, x0);
        clamp_input(o1, x1);
        self.bank.run(c, o0);
        self.bank.run(c + 1, o1);
        for group in &mut self.groups {
            let input: [&[f64]; 2] = match Self::source(late, reach, group) {
                Source::Clamped => [&*x0, &*x1],
                Source::Now => [&n0[..n], &n1[..n]],
                Source::Raw => [&r0[..n], &r1[..n]],
            };
            group.run_pair(c, input, [&mut *a0, &mut *a1], 0);
            for (y, &v) in o0.iter_mut().zip(a0.iter()) {
                *y += v;
            }
            for (y, &v) in o1.iter_mut().zip(a1.iter()) {
                *y += v;
            }
        }
    }
}

fn clamp_series_input(chans: &mut [&mut [f64]]) {
    // An extreme finite input (a broken source) is held at +120 dBFS, so
    // nothing after it overflows (a non-finite one stays: every layer
    // reads it as silence).
    for chan in chans.iter_mut() {
        for s in chan.iter_mut() {
            if s.is_finite() {
                *s = s.clamp(-INPUT_LIMIT, INPUT_LIMIT);
            }
        }
    }
}

/// The series runner applies the same input limit as a block of a layer.
#[inline]
pub(super) fn series_sample(x: &mut f64) -> &mut [f64] {
    if x.is_finite() {
        *x = x.clamp(-INPUT_LIMIT, INPUT_LIMIT);
    }
    std::slice::from_mut(x)
}

#[inline]
fn scale_channels(chans: &mut [&mut [f64]], gain: f64) {
    for channel in chans {
        for sample in channel.iter_mut() {
            *sample = if sample.is_finite() {
                *sample * gain
            } else {
                0.0
            };
        }
    }
}
