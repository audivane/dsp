//! The harmonics stage's state and its introspection.

use super::HarmonicsAnalysisConfig;
use super::follow;
use super::{
    ChebyshevBank, HarmonicsError, LayerReach, READOUT_FLOOR_DB, READOUT_SETTLE_SECONDS,
    SERIES_LAYER_COST, StageSim, clamp_input, peak_reach,
};
use crate::harmonics::circuit::CircuitStage;
use crate::harmonics::layer::dispatch::LayerGroup;
use crate::harmonics::output_stage::OutputRun;
use crate::harmonics::readouts::sim::{READOUT_CACHE, ReadoutCache, SimUnit, max_threads};
use crate::level::loudness::{
    STAGE_LOUDNESS_RATE, stage_loudness_change, stage_loudness_reference,
};
use crate::{Stage, math::db::lin_to_db};
use audivane_protocol::HARMONICS_ORDERS;

/// The live state of one sag/bias layer ([`Harmonics::live_layers`]).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct LiveLayer {
    /// Its index in the config's layers.
    pub layer: usize,
    /// How far its rail has sagged now, dB (0 at rest, up to the sag
    /// depth, the screen's included).
    pub sag_db: f64,
    /// Its operating point now, fraction of full scale (0 at rest).
    pub bias: f64,
}

/// The layered harmonics stage: the Chebyshev bank plus each per-layer
/// kind's path (`crate::harmonics::layer`).
#[derive(Clone, Debug)]
pub struct Harmonics {
    pub(super) enabled: bool,
    pub(super) channels: usize,
    pub(super) bank: ChebyshevBank,
    /// The per-layer kinds, one group per kind in rank order (config order
    /// within one).
    pub(super) groups: Vec<LayerGroup>,
    /// Whether a group runs channel pairs in lockstep.
    pub(super) paired: bool,
    /// The layer chain (module docs, "Series"): the active layers as their
    /// own stages, in list order (empty: the bank and groups above run). The
    /// bank and groups of a chain stage are empty.
    pub(super) series: Vec<Harmonics>,
    pub(super) shared_supply: Option<super::supply::SharedSupply>,
    /// The certified bound of the stage's output for `|x| <= 1` (in
    /// series, the chain's: `series_reach`), before the output stage.
    pub(super) bound: f64,
    /// The output stage (module docs, "Output stage"), after the layers;
    /// `None` without one (and in a chain stage's layers).
    pub(super) output: Option<OutputRun>,
    /// A fitted device's buffered output trim, after its output network.
    pub(super) output_trim: f64,
    /// The output calibration for the load in use, live (the stage's end;
    /// [`Self::set_load_calibration_db`]).
    pub(super) load_gain: crate::harmonics::volume::load_gain::LoadGain,
    /// Voltage conversion at the input of a fitted device.
    pub(super) input_trim: f64,
    /// A fitted device's sub-sonic input high-pass, after its input trim
    /// ([`crate::harmonics::layer::input_hp`]; `None`: none).
    pub(super) input_hp: Option<Box<crate::harmonics::layer::input_hp::InputHighPass>>,
    /// Ideal voltage transfer for a cable endpoint or passive divider.
    pub(super) wire_gain: Option<f64>,
    /// The owning device index for live meters of fitted parts.
    pub(super) device_index: Option<usize>,
    pub(super) fitted_supply: Option<super::chassis::FittedSupply>,
    /// The drive following the master volume ([`follow`]; `None`: off,
    /// and in a series stage, whose layers each carry their own).
    pub(super) follow: Option<Box<follow::StageFollow>>,
    pub(super) follow_delay: Option<Box<follow::ControlDelay>>,
    /// The input delay that lines the bank and the other layers up with
    /// the tape layers' latency (module docs, "Latency"; `None`: none).
    pub(crate) delay: Option<InputDelay>,
    /// The runtime circuit when it runs instead of the layers
    /// ([`crate::harmonics::circuit`]; the bank and groups are then empty,
    /// and there is no output stage: the circuit has its own).
    pub(super) circuit: Option<Box<CircuitStage>>,
    /// The master volume on a wire stage at the knob's position
    /// (`volume_position` `pot` or `device`, [`crate::harmonics::volume`]).
    pub(super) knob: Option<Box<crate::harmonics::volume::Knob>>,
    /// A real pot's treble loss on a wire stage (the knob's, or a trim's,
    /// [`crate::harmonics::volume::real_pot::RealPot`]).
    pub(super) pot: Option<Box<crate::harmonics::volume::real_pot::RealPot>>,
    /// The Source point on the wired path's first wire stage.
    pub(super) source: Option<Box<crate::harmonics::volume::SourcePoint>>,
    /// Amp protection on the stage that holds the knob.
    pub(super) protect: Option<Box<crate::harmonics::volume::protect::AmpProtect>>,
    /// A wired path with an amp: where its loudest output is measured
    /// (the knob's stage, the rate and channels; see
    /// [`Harmonics::amp_output_peak_dbfs`]).
    pub(super) output_probe: Option<(usize, f64, usize)>,
    /// A wired path with a knob: where its amp's clip is measured on
    /// request (see [`Harmonics::measure_amp_clip_db`]).
    pub(super) clip_probe: Option<super::wiring::ClipProbe>,
    /// A wired path with an amp, as measured at build (with protection
    /// on): the knob level at which a full-scale sine at the Source
    /// reaches the amp's clip, dB, its gain switch included
    /// ([`Harmonics::amp_clip_db`]).
    pub(super) amp_clip_db: Option<f64>,
    /// A wired path with a feedback amp: what turns its input, as the
    /// overload budget reads it at the Source ([`SourceScale`]), into the
    /// amp's own drive, from the amp's clip measured at build (1 otherwise).
    ///
    /// [`SourceScale`]: crate::harmonics::circuit::source::SourceScale
    pub(super) source_drive: f64,
}

/// A per-channel delay of the stage's input by its tape layers' latency
/// (module docs, "Latency").
#[derive(Clone, Debug)]
pub(crate) struct InputDelay {
    len: usize,
    buf: Vec<f64>,
    pos: Vec<usize>,
}

impl InputDelay {
    /// `len` samples on `channels` (`None` for no delay).
    pub(crate) fn new(len: usize, channels: usize) -> Option<Self> {
        (len > 0).then(|| Self {
            len,
            buf: vec![0.0; len * channels],
            pos: vec![0; channels],
        })
    }

    /// Samples of delay.
    pub(crate) fn len(&self) -> usize {
        self.len
    }

    /// `x` delayed in place on channel `c`.
    #[inline]
    pub(crate) fn run(&mut self, c: usize, x: &mut [f64]) {
        let Some(pos) = self.pos.get_mut(c) else {
            return;
        };
        let ring = &mut self.buf[c * self.len..(c + 1) * self.len];
        for v in x {
            let old = ring[*pos];
            ring[*pos] = *v;
            *pos = if *pos + 1 >= self.len { 0 } else { *pos + 1 };
            *v = old;
        }
    }

    pub(crate) fn reset(&mut self) {
        self.buf.fill(0.0);
        self.pos.fill(0);
    }

    /// One single-channel delay per channel, from this one's state.
    pub(super) fn split_channels(&self) -> Vec<InputDelay> {
        (0..self.pos.len())
            .map(|c| InputDelay {
                len: self.len,
                buf: self.buf[c * self.len..(c + 1) * self.len].to_vec(),
                pos: vec![self.pos[c]],
            })
            .collect()
    }
}

impl Harmonics {
    /// Output frames between the physical knob and the end of this path.
    pub(crate) fn knob_to_output_frames(&self) -> Option<usize> {
        use crate::Stage;
        if self.knob.is_some() || self.source.as_ref().is_some_and(|s| s.knob.is_some()) {
            return Some(self.latency_frames());
        }
        let mut after = self.circuit.as_ref().map_or(0, |c| c.latency_frames());
        for stage in self.series.iter().rev() {
            if let Some(frames) = stage.knob_to_output_frames() {
                return Some(after + frames);
            }
            after += stage.latency_frames();
        }
        None
    }

    /// The wired path's knob sits at its Source (digital volume), so its
    /// attenuation counts as the Source's headroom.
    pub fn knob_at_source(&self) -> bool {
        self.source.as_ref().is_some_and(|s| s.knob.is_some())
            || self.series.iter().any(Harmonics::knob_at_source)
    }

    /// The gain a wire stage's volume point is going to (the knob, and at
    /// the Source its headroom): 1 elsewhere.
    pub(crate) fn volume_point_gain(&self) -> f64 {
        let knob = self.knob.as_ref().map_or(1.0, |k| k.trimmed_target());
        let source = self.source.as_ref().map_or(1.0, |s| s.volume_point_gain());
        knob * source
    }

    /// The knob level from which amp protection acts, dB (`None`: off, or
    /// the amp never clips with the knob at or below 0 dB).
    pub fn amp_protection_db(&self) -> Option<f64> {
        self.protect
            .as_ref()
            .map(|p| p.from_db())
            .or_else(|| self.series.iter().find_map(Harmonics::amp_protection_db))
    }

    /// The knob level at which a full-scale sine at the Source reaches the
    /// amp's clip, dB, with its gain switch (measured at build when amp
    /// protection is on; above 0 dB: it does not clip on the knob).
    pub fn amp_clip_db(&self) -> Option<f64> {
        self.amp_clip_db
            .or_else(|| self.series.iter().find_map(Harmonics::amp_clip_db))
    }

    /// [`Self::amp_clip_db`], measured now when the build did not (amp
    /// protection off): renders a copy of the path (about a second of
    /// audio), so off the audio thread, and only when asked.
    pub fn measure_amp_clip_db(&self) -> Option<f64> {
        if let Some(db) = self.amp_clip_db {
            return Some(db);
        }
        if let Some(probe) = &self.clip_probe {
            return probe.measure(self).map(|(db, _)| db);
        }
        self.series.iter().find_map(Harmonics::measure_amp_clip_db)
    }

    /// The largest gain reduction of the protection limiter since the last
    /// call, dB (0 without one). Real-time safe.
    pub fn take_amp_limiting_db(&mut self) -> f64 {
        let own = match self.protect.as_deref_mut() {
            Some(crate::harmonics::volume::protect::AmpProtect(l)) => l.take_reduction_db(),
            _ => 0.0,
        };
        self.series
            .iter_mut()
            .map(Harmonics::take_amp_limiting_db)
            .fold(own, f64::max)
    }

    /// A wired path with an amp: its loudest output, dBFS, for full-scale
    /// material at the Source (sines and squares) with the knob at its top
    /// (protection and the gain switch in place), as it plays. Where the
    /// amp's clip keeps it under the limiter's ceiling, the limiter's
    /// `auto` need not run (`ChainConfig::limiter_runs`). Renders a copy of
    /// the path (well under a second of audio): off the audio thread, and
    /// only when that question is asked. It stops early once the output
    /// passes `stop_above_dbfs` (the peak so far is then above it).
    pub fn amp_output_peak_dbfs(&self, stop_above_dbfs: f64) -> Option<f64> {
        match self.output_probe {
            Some((at, rate, channels)) => Some(crate::math::db::lin_to_db(
                super::wiring::probe_output_peak(
                    self,
                    at,
                    rate,
                    channels,
                    crate::math::db::db_to_lin(stop_above_dbfs),
                ),
            )),
            None => self
                .series
                .iter()
                .find_map(|s| s.amp_output_peak_dbfs(stop_above_dbfs)),
        }
    }

    /// The path has a Source point (a wired Harmonics path).
    pub fn has_source_point(&self) -> bool {
        self.source.is_some() || self.series.iter().any(Harmonics::has_source_point)
    }

    pub(crate) fn set_class_ab_work_cap(&mut self, level: audivane_protocol::ipc::ClassAbWorkCap) {
        if let Some(circuit) = &mut self.circuit {
            circuit.set_class_ab_work_cap(level);
        }
        for stage in &mut self.series {
            stage.set_class_ab_work_cap(level);
        }
    }

    /// Every circuit of the stage and its series (research).
    #[cfg(feature = "classab-research")]
    pub(crate) fn for_each_circuit_mut(
        &mut self,
        f: &mut impl FnMut(&mut crate::harmonics::circuit::CircuitStage),
    ) {
        if let Some(circuit) = &mut self.circuit {
            f(circuit);
        }
        for stage in &mut self.series {
            stage.for_each_circuit_mut(f);
        }
    }

    /// No work cap on any circuit: for build-time renders that measure the path.
    pub(crate) fn lift_work_cap(&mut self) {
        if let Some(circuit) = &mut self.circuit {
            circuit.lift_work_cap();
        }
        for stage in &mut self.series {
            stage.lift_work_cap();
        }
    }

    /// Clip at the Source point's full scale, as a DAC's output does (the
    /// chain's playback; a bare stage for analysis passes overs as given).
    pub fn set_source_clip(&mut self, on: bool) {
        if let Some(s) = &mut self.source {
            s.clip = on;
        }
        for stage in &mut self.series {
            stage.set_source_clip(on);
        }
    }

    /// Ramp the Source point's headroom to `db` of attenuation: a cut at
    /// the virtual DAC (with the knob there, the cut left after the knob's
    /// own attenuation). Real-time safe.
    pub fn set_source_headroom_db(&mut self, db: f64) {
        if let Some(s) = &mut self.source {
            s.headroom.set_db(-db.max(0.0));
        }
        for stage in &mut self.series {
            stage.set_source_headroom_db(db);
        }
    }

    /// The output calibration for the load in use, dB: a gain at the
    /// stage's end, ramped to from the next block (taken at once before
    /// the stage first plays), `rate` the stage's rate. Real-time safe.
    pub fn set_load_calibration_db(&mut self, db: f64, rate: f64) {
        self.load_gain.set_db(db, rate);
    }

    /// The load calibration's gain at the last frame played, linear (1
    /// without one; [`Self::set_load_calibration_db`]). Real-time safe.
    pub fn load_calibration_gain(&self) -> f64 {
        self.load_gain.current()
    }

    /// The Source point's headroom cut at the last frame played, dB (0
    /// without a Source point; [`Self::set_source_headroom_db`]).
    /// Real-time safe.
    pub fn source_headroom_db(&self) -> f64 {
        match &self.source {
            Some(s) => s.headroom_db(),
            None => self
                .series
                .iter()
                .map(Harmonics::source_headroom_db)
                .fold(0.0, f64::max),
        }
    }

    /// A level ramp of the path is moving (or set and not played yet): the
    /// knob on a wire stage, the Source point's headroom and knob, or the
    /// load calibration. Real-time safe.
    pub fn level_ramping(&self) -> bool {
        self.load_gain.moving()
            || self.knob.as_ref().is_some_and(|k| k.is_ramping())
            || self.source.as_ref().is_some_and(|s| s.ramping())
            || self.series.iter().any(Harmonics::level_ramping)
    }

    /// The Source point's largest input sample since the last call, before
    /// headroom and knob (0 without one). Real-time safe.
    pub fn take_source_peak(&mut self) -> f64 {
        let own = self.source.as_mut().map_or(0.0, |s| s.take_peak());
        self.series
            .iter_mut()
            .fold(own, |peak, stage| peak.max(stage.take_source_peak()))
    }

    /// Samples the Source point clipped since the last call. Real-time safe.
    pub fn take_source_clips(&mut self) -> u64 {
        let own = self.source.as_mut().map_or(0, |s| s.take_clips());
        self.series
            .iter_mut()
            .fold(own, |n, stage| n + stage.take_source_clips())
    }
}

impl Harmonics {
    /// Signed Chebyshev amplitudes `[a2, …, a9]` of the merged layers (0 =
    /// no term).
    /// In series, the sum over the layers (each layer's own table).
    pub fn amplitudes(&self) -> [f64; HARMONICS_ORDERS] {
        let mut a = self.bank.amps;
        for layer in &self.series {
            for (s, l) in a.iter_mut().zip(layer.amplitudes()) {
                *s += l;
            }
        }
        a
    }

    /// `f` of this stage, or summed over its layers in series.
    fn count(&self, f: impl Fn(&Harmonics) -> usize + Copy) -> usize {
        f(self) + self.series.iter().map(|l| l.count(f)).sum::<usize>()
    }

    /// Number of flux layers applied.
    pub fn flux_layers(&self) -> usize {
        self.count(Self::own_flux_layers)
    }

    fn own_flux_layers(&self) -> usize {
        self.groups
            .iter()
            .filter(|g| matches!(g, LayerGroup::Flux(_)))
            .map(LayerGroup::len)
            .sum()
    }

    /// Number of filtered (tilted) Chebyshev terms applied.
    pub fn tilted_terms(&self) -> usize {
        self.count(|s| s.bank.tilt.len())
    }

    /// Number of active hysteresis layers applied.
    pub fn hysteresis_layers(&self) -> usize {
        self.count(Self::own_hysteresis_layers)
    }

    fn own_hysteresis_layers(&self) -> usize {
        self.groups
            .iter()
            .filter(|g| matches!(g, LayerGroup::Hysteresis(_)))
            .map(LayerGroup::len)
            .sum()
    }

    #[cfg(test)]
    pub(crate) fn lone_hysteresis_state(
        &self,
        channel: usize,
    ) -> &crate::harmonics::layer::hysteresis::ChannelState {
        let [LayerGroup::Hysteresis(group)] = self.groups.as_slice() else {
            panic!("expected a lone active hysteresis layer");
        };
        group.lone_state(channel)
    }

    /// Number of Chebyshev layers with sag or bias applied (each runs on
    /// its own, outside the merged table).
    pub fn dynamic_layers(&self) -> usize {
        self.count(Self::own_dynamic_layers)
    }

    fn own_dynamic_layers(&self) -> usize {
        self.groups.iter().map(LayerGroup::dynamic_len).sum()
    }

    /// `(layer index, depth, reach)` of each sag/bias layer whose bias reach
    /// the bound cut short of its depth (the peak budget, see
    /// [`crate::harmonics::layer::tube_dynamics`]), in config order.
    pub fn bias_limits(&self) -> Vec<(usize, f64, f64)> {
        let mut out: Vec<_> = self
            .groups
            .iter()
            .flat_map(LayerGroup::bias_limits)
            .chain(self.series.iter().flat_map(Harmonics::bias_limits))
            .collect();
        out.sort_by_key(|l| l.0);
        out
    }

    /// Put every layer's slow state (sag and bias envelopes) where `input`,
    /// looped forever on every channel, would leave it at the loop's start.
    /// In series each layer is presettled on its input: `input` through the
    /// layers before it (presettled, from rest otherwise). Off the audio
    /// thread (allocates).
    pub(crate) fn presettle(&mut self, input: &[f64]) {
        if let Some(supply) = &self.shared_supply {
            if input.is_empty() {
                return;
            }
            // Play a periodic history through the actual return path. The
            // last pre-roll sample is the one just before input[0].
            let frames = supply.settle_frames;
            let start = (input.len() - frames % input.len()) % input.len();
            let mut looped = input.iter().copied().cycle().skip(start);
            let mut bufs = vec![[0.0; super::CHUNK]; self.channels];
            let mut chans: Vec<&mut [f64]> = bufs.iter_mut().map(|b| b.as_mut_slice()).collect();
            let mut left = frames;
            while left > 0 {
                let n = left.min(super::CHUNK);
                for (i, x) in looped.by_ref().take(n).enumerate() {
                    for ch in &mut chans {
                        ch[i] = x;
                    }
                }
                if n < super::CHUNK {
                    for ch in &mut chans {
                        *ch = &mut std::mem::take(ch)[..n];
                    }
                }
                self.process_layers(&mut chans);
                left -= n;
            }
            return;
        }
        if self.is_series() {
            let mut x = input.to_vec();
            let last = self.series.len() - 1;
            for (j, layer) in self.series.iter_mut().enumerate() {
                layer.presettle(&x);
                if j < last {
                    let mut probe = layer.clone();
                    probe.process(&mut [x.as_mut_slice()]);
                }
            }
            return;
        }
        let mut xc = vec![0.0; input.len()];
        clamp_input(input, &mut xc);
        for c in 0..self.channels {
            for group in &mut self.groups {
                group.presettle(c, &xc);
            }
        }
    }

    /// Certified worst-case peak gain in dB for inputs within full scale:
    /// how far over 0 dBFS the stage can take them (0 when off). Nothing
    /// cuts it; the limiter and the output headroom after the stage handle
    /// what goes over.
    pub fn peak_gain_db(&self) -> f64 {
        if self.enabled {
            lin_to_db(peak_reach(&self.peak_bounds(), 1.0) * self.output_l1())
        } else {
            0.0
        }
    }

    /// Each layer's certified bound for inputs within full scale, in the
    /// order they run (one for a single layer, empty when off): what
    /// [`peak_reach`] composes. The output stage after them multiplies the
    /// result by [`Self::output_l1`].
    pub fn peak_bounds(&self) -> Vec<LayerReach> {
        let mut bounds = Vec::new();
        self.push_peak_bounds(&mut bounds);
        bounds
    }

    fn push_peak_bounds(&self, bounds: &mut Vec<LayerReach>) {
        if self.enabled {
            if let Some(gain) = self.wire_gain {
                bounds.push(LayerReach::linear(gain.abs()));
                return;
            }
            if self.input_trim != 1.0 {
                bounds.push(LayerReach::linear(self.input_trim.abs()));
            }
            if let Some(hp) = &self.input_hp {
                bounds.push(LayerReach::linear(hp.l1()));
            }
            if self.is_series() && self.circuit.is_none() {
                for stage in &self.series {
                    stage.push_peak_bounds(bounds);
                    let gain = stage.output_l1();
                    if gain != 1.0 {
                        bounds.push(LayerReach::linear(gain));
                    }
                }
            } else {
                bounds.push(self.layer_reach());
            }
        }
    }

    /// This stage's reach as one layer of a series chain.
    pub(super) fn layer_reach(&self) -> LayerReach {
        LayerReach {
            bound: self.bound,
            past: self.bank.reach.clone(),
        }
    }

    /// Loudness change of the stage on music, dB: the BS.1770 (K-weighted)
    /// loudness of a reference signal after the stage minus before. The
    /// reference is 4 s of deterministic pink noise at -14 dBFS RMS (a loud
    /// master, peaks near full scale), so it counts the odd terms'
    /// compression on loud passages, the flux layers' and the
    /// added harmonics' energy. Simulated at 48 kHz. 0 when off. Off the
    /// audio thread: it allocates.
    pub fn analysis_loudness_change_db(
        config: &HarmonicsAnalysisConfig,
    ) -> Result<f64, HarmonicsError> {
        if !config.is_active() {
            return Ok(0.0);
        }
        Self::loudness_change_db_from(&follow::resolved(config), &READOUT_CACHE, max_threads())
    }

    /// [`Self::loudness_change_db`] with the slow units' paths from
    /// `cache`.
    pub(super) fn loudness_change_db_from(
        config: &HarmonicsAnalysisConfig,
        cache: &ReadoutCache,
        threads: usize,
    ) -> Result<f64, HarmonicsError> {
        if !config.is_active() {
            return Ok(0.0);
        }
        let stage = Self::try_analysis(config, STAGE_LOUDNESS_RATE, 1)?;
        if stage.is_series() {
            let sim = StageSim::new(&stage);
            return Ok(sim.loudness_change_db(config, cache, threads));
        }
        Ok(settled_loudness_change_db(&stage, config, cache, threads))
    }

    /// The linear part of the stage for the live view
    /// ([`crate::chain::HarmonicsTap`]): its small-signal gain, linear
    /// (sag/bias layers at rest; 1 when the stage is off). Every order's
    /// slope at 0 is in it; the DC blockers and tilt
    /// filters are not (they sit on the distortion terms only, so the
    /// music's own path is this one gain with no delay).
    pub fn linear_gain(&self) -> f64 {
        if self.enabled {
            self.small_signal_gain()
        } else {
            1.0
        }
    }

    /// The sag and bias state of every sag/bias layer now, merged over the
    /// channels (the deepest sag, the bias point farthest from 0), into
    /// `out` by config index; returns how many entries it filled (at most
    /// `out.len()`; in series a layer's index is its place in the list).
    /// Allocation-free: a read of the envelopes, for the audio thread.
    pub fn live_layers(&self, out: &mut [LiveLayer]) -> usize {
        let mut n = 0;
        self.live_layers_into(out, &mut n);
        n
    }

    /// The state of the even terms' DC blocker on channel `c` now (the
    /// TDF-II state the next sample adds), for the live view's split
    /// ([`crate::harmonics::live::LiveCurve::eval_with`]). Linear wiring
    /// around one bank leaves its state in the bank's own units. Returns
    /// `None` for multiple banks, a disabled blocker, or a missing channel.
    /// Allocation-free, for the audio thread.
    #[inline]
    pub fn live_dc(&self, c: usize) -> Option<f64> {
        if !self.enabled
            || self.wire_gain.is_some()
            || self.circuit.is_some()
            || self.output.is_some()
        {
            return None;
        }
        if self.series.is_empty() {
            self.bank.dc_block.then_some(())?;
            return self.bank.dc_state.get(c).copied();
        }
        let mut banks = self.series.iter().filter(|stage| stage.wire_gain.is_none());
        let bank = banks.next()?;
        if banks.next().is_some() {
            return None;
        }
        bank.live_dc(c)
    }

    /// [`Self::live_layers`], appending after the first `n` entries
    /// (merging into an entry with the same index).
    pub fn live_layers_into(&self, out: &mut [LiveLayer], n: &mut usize) {
        if !self.enabled {
            return;
        }
        self.live_layers_at(out, n, None);
    }

    fn live_layers_at(&self, out: &mut [LiveLayer], n: &mut usize, index: Option<usize>) {
        let device_index = self.device_index.or(index);
        for layer in &self.series {
            layer.live_layers_at(out, n, device_index);
        }
        for group in &self.groups {
            for c in 0..self.channels {
                group.live(c, |index, d, b| {
                    let index = device_index.unwrap_or(index);
                    let sag_db = if d > 0.0 { -20.0 * d.log10() } else { 0.0 };
                    let filled = &mut out[..*n];
                    if let Some(e) = filled.iter_mut().find(|e| e.layer == index) {
                        e.sag_db = e.sag_db.max(sag_db);
                        if b.abs() > e.bias.abs() {
                            e.bias = b;
                        }
                    } else if let Some(e) = out.get_mut(*n) {
                        *e = LiveLayer {
                            layer: index,
                            sag_db,
                            bias: b,
                        };
                        *n += 1;
                    }
                });
            }
        }
    }

    /// Gain for small signals in dB: `L = 1 + Σ_odd a_k T_k'(0)`
    /// over every Chebyshev layer (sag/bias layers with their envelopes at
    /// rest; flux and hysteresis layers pass small signals at unity).
    /// In series, the product of the layers' gains.
    pub fn small_signal_gain_db(&self) -> f64 {
        if self.enabled {
            let linear = self.small_signal_gain();
            // Floored as the readouts are (stacked layers can cancel the
            // direct path exactly; -inf would not survive JSON).
            let db = lin_to_db(linear.abs());
            if db.is_finite() {
                db.max(READOUT_FLOOR_DB)
            } else {
                READOUT_FLOOR_DB
            }
        } else {
            0.0
        }
    }

    /// [`Self::small_signal_gain_db`], linear (not floored).
    pub(super) fn small_signal_gain(&self) -> f64 {
        self.wire_gain
            .unwrap_or_else(|| self.internal_small_signal_gain() * self.input_trim)
    }

    fn internal_small_signal_gain(&self) -> f64 {
        if self.is_series() || self.circuit.is_some() {
            let front = self
                .series
                .iter()
                .map(|stage| stage.small_signal_gain() * stage.output_trim)
                .product::<f64>();
            return front * self.circuit.as_ref().map_or(1.0, |c| c.calibrated_gain());
        }
        let rest: f64 = self.groups.iter().map(LayerGroup::rest_gain).sum();
        if rest == 0.0 {
            self.bank.linear
        } else {
            self.bank.linear + rest
        }
    }

    /// Cost of simulating the stage in a readout at `rate`, in tape layers
    /// (0: every layer has a closed form). In series every layer is
    /// simulated: its own cost plus [`SERIES_LAYER_COST`].
    pub(super) fn readout_cost(&self, rate: f64) -> f64 {
        if self.is_series() {
            return self
                .series
                .iter()
                .map(|l| l.readout_cost(rate) + SERIES_LAYER_COST)
                .sum();
        }
        self.groups.iter().map(|g| g.readout_cost(rate)).sum()
    }

    /// Whether the stage runs (enabled with a layer on).
    pub(crate) fn shares_channel_state(&self) -> bool {
        self.fitted_supply.is_some() && self.channels > 1
            || self
                .circuit
                .as_ref()
                .is_some_and(|c| c.shares_channel_state())
            || self.series.iter().any(Self::shares_channel_state)
    }

    pub(crate) fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// Whether a load-following layer runs in a series stage (its layers
    /// simulated in series: what a clipped curve folds back depends on the
    /// rate).
    pub(crate) fn loads_in_series(&self) -> bool {
        self.series.iter().any(|s| {
            s.groups.iter().any(|g| matches!(g, LayerGroup::Load(_))) || s.loads_in_series()
        })
    }

    /// Whether a clipping layer runs (in series: in a layer). What its
    /// clipped curve folds back depends on the rate, so its simulated
    /// readouts run at the output rate. A crossover-only core (a load or
    /// dynamic layer's crossing, under its feedback tens of dB below the
    /// curve) does not count: what it folds back is below the readout's
    /// floor, and the output rate would thin the sweeps for nothing.
    pub(crate) fn clips(&self) -> bool {
        self.groups.iter().any(|g| match g {
            LayerGroup::Clip(g) => g.cores.iter().any(|c| !c.is_crossover_only()),
            _ => false,
        }) || self.series.iter().any(Harmonics::clips)
    }

    pub(super) fn resamples_load(&self) -> bool {
        self.groups
            .iter()
            .any(|g| matches!(g, LayerGroup::Load(_)) && g.latency() > 0)
            || self.series.iter().any(Harmonics::resamples_load)
    }

    /// A load core with a separate crossover path must be measured as one
    /// layer to capture their interference at folded bins.
    pub(super) fn has_load_and_crossover(&self) -> bool {
        self.enabled
            && matches!(
                self.groups.as_slice(),
                [LayerGroup::Load(_), LayerGroup::Clip(_)]
            )
    }

    /// Whether a tape (hysteresis) layer runs (in series: in a layer).
    pub(crate) fn has_tape(&self) -> bool {
        self.groups
            .iter()
            .any(|g| matches!(g, LayerGroup::Hysteresis(_)))
            || self.series.iter().any(Harmonics::has_tape)
    }

    /// Whether a load-following layer with sag or bias runs (in series: in
    /// a layer).
    pub(crate) fn loads_dynamically(&self) -> bool {
        self.groups.iter().any(LayerGroup::loads_dynamically)
            || self.series.iter().any(Harmonics::loads_dynamically)
    }

    /// Whether [`Self::steady_tone`] is exact at every order: a
    /// static Chebyshev layer (no per-layer kinds), whose curve has
    /// degree 9 at most.
    pub(crate) fn alias_closed_form(&self) -> bool {
        !self.is_series() && self.groups.is_empty() && self.circuit.is_none()
    }

    /// Whether a layer has no closed-form tone (in series: always).
    pub(crate) fn simulated(&self) -> bool {
        self.is_series() || self.circuit.is_some() || self.groups.iter().any(LayerGroup::simulated)
    }

    pub(crate) fn has_circuit_hum(&self) -> bool {
        self.circuit.as_ref().is_some_and(|c| c.has_mains_hum())
            || self.series.iter().any(Self::has_circuit_hum)
    }

    /// Whether the spectrum plot should taper this trace. These stages may
    /// have mains components or state still moving after the tone settles.
    pub(crate) fn spectrum_needs_window(&self) -> bool {
        self.enabled
            && (self.circuit.is_some()
                || self.input_hp.is_some()
                || self.shared_supply.is_some()
                || self.fitted_supply.is_some()
                || self
                    .groups
                    .iter()
                    .any(|g| matches!(g, LayerGroup::Hysteresis(_)) || g.dynamic_len() > 0)
                || self.series.iter().any(Self::spectrum_needs_window))
    }

    /// Filter decay time for spectrum preroll. In a series, allow each
    /// downstream filter time to settle on the preceding stage's output.
    pub(crate) fn spectrum_filter_decay_s(&self, through_output: bool) -> f64 {
        let input = self.input_hp.as_ref().map_or(0.0, |hp| hp.filter_decay_s());
        let flux = self
            .groups
            .iter()
            .filter_map(|g| {
                if let LayerGroup::Flux(group) = g {
                    Some(&group.cores)
                } else {
                    None
                }
            })
            .flatten()
            .map(crate::harmonics::layer::flux::FluxCore::filter_decay_s)
            .fold(0.0, f64::max);
        let output = self
            .output_filter()
            .filter(|_| through_output)
            .map_or(0.0, |f| f.filter_decay_s());
        input
            + flux
            + output
            + self
                .series
                .iter()
                .map(|s| s.spectrum_filter_decay_s(true))
                .sum::<f64>()
    }

    /// The longest settle a layer needs in a simulated readout tone (in
    /// series at least [`READOUT_SETTLE_SECONDS`], for the DC blockers
    /// between the layers).
    pub(crate) fn readout_settle_s(&self) -> f64 {
        if self.last_circuit().is_some() {
            return self.circuit.as_ref().map_or(0.0, |c| c.settle_s())
                + self.series.iter().map(Self::readout_settle_s).sum::<f64>();
        }
        if self.is_series() {
            return self
                .series
                .iter()
                .map(Harmonics::readout_settle_s)
                .fold(READOUT_SETTLE_SECONDS, f64::max);
        }
        self.groups
            .iter()
            .map(LayerGroup::readout_settle_s)
            .fold(0.0, f64::max)
    }

    /// The parts of a single layer that a readout simulates separately
    /// ([`crate::harmonics::readouts::sim`]). A chain is simulated whole ([`StageSim`]).
    pub(crate) fn sim_units(&self) -> Vec<SimUnit> {
        self.groups.iter().flat_map(LayerGroup::sim_units).collect()
    }

    /// The stage without the layers [`Self::sim_units`] simulates: the bank
    /// and the flux layers.
    pub(crate) fn without_simulated(&self) -> Harmonics {
        let mut rest = self.clone();
        rest.groups.retain(|g| !g.simulated());
        rest.paired = rest.groups.iter().any(LayerGroup::paired);
        // The units' paths are read lined up ([`LayerGroup::path`]).
        rest.delay = None;
        rest
    }
}

/// The stage loudness change ([`crate::level::loudness::stage_loudness_change`])
/// with the sag/bias envelopes presettled on the reference looped
/// ([`Harmonics::presettle`]): the level of music that has been playing a
/// while, however slow the envelopes (the reference's first half second is
/// skipped for the faster states).
///
/// Separable ([`crate::harmonics::readouts::sim`]): the reference through the stage
/// without its slow units, plus each unit's path on it, from `cache`
/// or simulated (the whole stage's output up to the order of the additions).
fn settled_loudness_change_db(
    stage: &Harmonics,
    config: &HarmonicsAnalysisConfig,
    cache: &ReadoutCache,
    threads: usize,
) -> f64 {
    let input = stage_loudness_reference();
    let units = stage.sim_units();
    let mut output = input.clone();
    let mut rest = stage.without_simulated();
    rest.process_layers(&mut [output.as_mut_slice()]);
    if !units.is_empty() {
        let mut xc = vec![0.0; input.len()];
        clamp_input(&input, &mut xc);
        let keys: Vec<String> = units.iter().map(|u| u.key(config)).collect();
        let paths = cache.paths(&keys, STAGE_LOUDNESS_RATE, threads, |u| {
            units[u].group.path(&xc, xc.len())
        });
        for path in paths {
            for (y, &p) in output.iter_mut().zip(path.iter()) {
                *y += p;
            }
        }
    }
    if let Some(out) = &stage.output {
        out.apply_fresh(&mut output);
    }
    stage_loudness_change(&input, &output)
}
