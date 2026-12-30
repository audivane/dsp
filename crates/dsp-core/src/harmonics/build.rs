//! Building the harmonics stage: reaches, the layer chain and its groups.

use super::follow;
use super::{
    ChebyshevBank, DC_BLOCK_HZ, Harmonics, HarmonicsAnalysisConfig, HarmonicsError, InputDelay,
    LEN, T_SLOPE_0, TiltTerm, amplitudes, chebyshev_bound, joint_terms, split_terms,
    tilt_term_bound,
};
use crate::Stage;
use crate::harmonics::circuit::{CircuitStage, FeedbackWork};
use crate::harmonics::layer::clip::past::{PastEdge, PastReach};
use crate::harmonics::layer::dispatch::LayerGroup;
use crate::harmonics::layer::tilt::{JointBound, TiltState};
use crate::harmonics::layer::{Built, build_layer_scaled, compose_bound};
use crate::harmonics::output_stage::{OutputFilter, OutputRun};
use audivane_protocol::{ChebyshevLayer, HarmonicsLayer};
use std::f64::consts::PI;
use std::sync::Arc;

/// One layer's certified reach ([`Harmonics::peak_bounds`]; module docs,
/// "Series", "Series edge"): its bound for inputs within full scale, and
/// past it either the excess at unity or its own curve's reach.
#[derive(Clone, Debug, PartialEq)]
pub struct LayerReach {
    /// The bound within full scale (its margin in it).
    pub bound: f64,
    pub(super) past: Option<Arc<PastReach>>,
}

impl LayerReach {
    /// A layer whose excess past full scale passes at unity.
    pub fn plain(bound: f64) -> Self {
        Self { bound, past: None }
    }

    pub(super) fn linear(gain: f64) -> Self {
        Self {
            bound: gain,
            past: Some(Arc::new(PastReach::linear(gain))),
        }
    }

    /// Its output's bound for an input sequence bounded by `±r`.
    pub fn at(&self, r: f64) -> f64 {
        if r <= 1.0 {
            return self.bound;
        }
        // Past full scale: the excess path rounds (one sum per sample).
        let past = match &self.past {
            Some(p) => p.at(r - 1.0),
            None => r - 1.0,
        };
        (self.bound + past) * (1.0 + 1e-12)
    }
}

/// Certified bound of a stage's output for every input within `±r`, from
/// its layers' reaches in order (one stage alone; [`Harmonics::peak_bounds`];
/// module docs, "Series", "Bound"). `r` for none.
pub fn peak_reach(layers: &[LayerReach], r: f64) -> f64 {
    layers.iter().fold(r, |r, l| l.at(r))
}

/// The reach past full scale of a stage whose groups take all of the
/// input ([`LayerKind::full_input`](super::layer::LayerKind::full_input)): a clipping layer is `(1 − a) x +
/// a y` with `y` held, so past its edge only the dry fraction grows. With
/// bank terms (`top >= 2`) or other groups in the stage, the excess bound
/// stays at unity (`None`), which also covers it.
fn full_reach(top: usize, groups: &[LayerGroup]) -> Option<Arc<PastReach>> {
    if top >= 2 || groups.is_empty() || !groups.iter().all(LayerGroup::full_input) {
        return None;
    }
    let wet: f64 = groups.iter().map(LayerGroup::full_amount).sum();
    Some(Arc::new(PastReach::linear((1.0 - wet).abs())))
}

/// How far past full scale a series layer continues its curve (module
/// docs, "Series edge"): beyond it the excess passes at unity.
pub(crate) const SERIES_EDGE: f64 = 0.125;

/// The certified peak gain of a series chain for inputs within full scale:
/// `R_n`, each layer's reach composed in list order.
fn series_reach(series: &[Harmonics]) -> f64 {
    let layers: Vec<LayerReach> = series.iter().map(Harmonics::layer_reach).collect();
    peak_reach(&layers, 1.0)
}

/// Keep the config indices for diagnostics and the volume position. The
/// output load and the shared drive limit resolved for the chain also
/// travel with the isolated layer.
fn only_layer(config: &HarmonicsAnalysisConfig, index: usize) -> HarmonicsAnalysisConfig {
    let mut c = config.clone();
    for (j, layer) in c.layers.iter_mut().enumerate() {
        if j != index {
            match layer {
                HarmonicsLayer::Chebyshev(l) => l.enabled = false,
                HarmonicsLayer::Flux(l) => l.enabled = false,
                HarmonicsLayer::Hysteresis(l) => l.enabled = false,
                HarmonicsLayer::RectifiedSet(l) => l.enabled = false,
            }
        }
    }
    // A fixed winding has no drive ramp. Keep its stored current through
    // overload recovery on the regular path even if other layers follow.
    if matches!(&c.layers[index], HarmonicsLayer::Flux(flux)
        if flux.transformer.is_some() && !flux.follow_output.is_some_and(|link| link.enabled))
        && !follow::follows_volume(config, index)
    {
        c.drive_follows_volume = None;
    }
    c
}

impl Harmonics {
    /// Build the stage at `output_rate` for `channels` (off the audio
    /// thread: flux and hysteresis layers are calibrated here).
    pub fn try_analysis(
        config: &HarmonicsAnalysisConfig,
        output_rate: f64,
        channels: usize,
    ) -> Result<Self, HarmonicsError> {
        Self::try_analysis_with_clip(config, output_rate, channels, false)
    }

    pub(super) fn try_analysis_with_clip(
        config: &HarmonicsAnalysisConfig,
        output_rate: f64,
        channels: usize,
        wired_clip: bool,
    ) -> Result<Self, HarmonicsError> {
        if channels == 0 {
            return Err(HarmonicsError::ZeroChannels);
        }
        if !output_rate.is_finite() || output_rate <= 0.0 {
            return Err(HarmonicsError::InvalidSampleRate);
        }
        super::validate_supply_links(config).map_err(HarmonicsError::InvalidLevel)?;
        // Flux layers that follow the output stage run with the derived
        // fields (`audivane_protocol::flux_link`).
        let config = &*follow::resolved(config);
        let config = &*super::supply::resolve(config);
        // A shared plate link advances all of its stages on one clock.
        // Keep that schedule at playback rate until links can cross rates.
        let mut config = std::borrow::Cow::Borrowed(config);
        if config.active_layers().any(|l| {
            matches!(l, HarmonicsLayer::Chebyshev(c) if c.shared_supply.is_some())
        }) && config.layers.iter().any(|l| {
            matches!(l, HarmonicsLayer::Chebyshev(c) if c.load_law.is_some_and(|law| law.oversample))
        }) {
            for layer in &mut config.to_mut().layers {
                if let HarmonicsLayer::Chebyshev(c) = layer
                    && let Some(law) = &mut c.load_law
                {
                    law.oversample = false;
                }
            }
        }
        let config = &*config;
        let mut stage = 'layers: {
            if config.enabled {
                // Two or more active layers are a chain of devices, in list
                // order (module docs, "Series"). One (or none) is the stage
                // itself (module docs, "Layers").
                if config
                    .layers
                    .iter()
                    .filter(|l| l.enabled() && l.amount() > 0.0)
                    .count()
                    >= 2
                {
                    let series = Self::series_layers(config, output_rate, channels, wired_clip)?;
                    break 'layers Self::try_series(config, output_rate, channels, series)?;
                }
            }
            Self::try_fit_layer(config, output_rate, channels, wired_clip)?
        };
        stage.output = match config.output_stage.as_ref() {
            Some(os) if config.enabled && os.enabled && config.active_rectified_set().is_none() => {
                let filter = crate::harmonics::output_stage::filter(os, output_rate)
                    .map_err(HarmonicsError::OutputStage)?;
                Some(OutputRun::new(filter, channels))
            }
            _ => None,
        };
        Ok(stage)
    }

    /// The running circuit (`None`: the layers run).
    pub fn circuit(&self) -> Option<&CircuitStage> {
        self.circuit.as_deref()
    }

    pub fn last_circuit(&self) -> Option<&CircuitStage> {
        self.circuit()
            .or_else(|| self.series.iter().rev().find_map(Self::last_circuit))
    }

    /// Share `counts` with every circuit of this stage (off the audio
    /// thread). False when it has none.
    pub(crate) fn share_circuit_counts(
        &mut self,
        counts: &std::sync::Arc<crate::harmonics::circuit::channel::CircuitCounts>,
    ) -> bool {
        let mut any = false;
        if let Some(circuit) = &mut self.circuit {
            circuit.share_counts(counts);
            any = true;
        }
        for stage in &mut self.series {
            any |= stage.share_circuit_counts(counts);
        }
        any
    }

    /// Prepare optional parallel solves for each split stereo chassis, and
    /// for independent line stages in graphs with a shared circuit supply.
    pub(crate) fn attach_feedback_workers(
        &mut self,
        pool: &std::sync::Arc<crate::chain::workers::LanePool>,
        frames: usize,
    ) {
        let line = self.has_shared_circuit();
        self.attach_circuit_workers(pool, frames, line);
    }

    /// A stereo chassis whose lanes can solve on a channel worker.
    pub(crate) fn has_split_chassis(&self) -> bool {
        self.circuit
            .as_deref()
            .is_some_and(CircuitStage::splits_lanes)
            || self.series.iter().any(Self::has_split_chassis)
    }

    /// A joint graph may use worker 0 even when the shared supply
    /// requires both lanes to solve together on every sample.
    pub(crate) fn has_circuit_worker(&self) -> bool {
        self.has_split_chassis()
            || (self.channels == 2 && self.has_independent_line() && self.has_shared_circuit())
    }

    fn has_independent_line(&self) -> bool {
        self.circuit().is_some_and(|c| c.policy().line_worker)
            || self.series.iter().any(Self::has_independent_line)
    }

    fn has_shared_circuit(&self) -> bool {
        self.circuit()
            .is_some_and(CircuitStage::shares_channel_state)
            || self.series.iter().any(Self::has_shared_circuit)
    }

    fn attach_circuit_workers(
        &mut self,
        pool: &std::sync::Arc<crate::chain::workers::LanePool>,
        frames: usize,
        line: bool,
    ) {
        if let Some(circuit) = &mut self.circuit {
            circuit.attach_feedback_worker(pool);
            if line {
                circuit.attach_independent_line_worker(pool, frames);
            }
        }
        for stage in &mut self.series {
            stage.attach_circuit_workers(pool, frames, line);
        }
    }

    pub(crate) fn take_feedback_work(&mut self) -> FeedbackWork {
        let circuit = self
            .circuit
            .as_mut()
            .map_or(FeedbackWork::Normal, |stage| stage.take_feedback_work());
        let work = self
            .fitted_supply
            .as_mut()
            .map_or(circuit, |supply| circuit.max(supply.take_work()));
        self.series
            .iter_mut()
            .fold(work, |work, stage| work.max(stage.take_feedback_work()))
    }

    /// The output stage's realised filter (`None` without one).
    pub fn output_filter(&self) -> Option<&OutputFilter> {
        self.output.as_ref().map(OutputRun::filter)
    }

    /// The output stage's certified peak gain (its filter's L1 norm; 1
    /// without one).
    pub fn output_l1(&self) -> f64 {
        self.output_filter().map_or(1.0, OutputFilter::l1) * self.output_trim.abs()
    }

    /// The output stage on every channel, in place (after
    /// [`Self::process_layers`]; [`crate::Stage::process`] runs both). Real-time
    /// safe.
    #[inline]
    pub fn process_output(&mut self, chans: &mut [&mut [f64]]) {
        if !self.enabled {
            return;
        }
        if let Some(out) = &mut self.output {
            out.process(chans);
        }
        if self.output_trim != 1.0 {
            for channel in chans.iter_mut() {
                for sample in channel.iter_mut() {
                    *sample *= self.output_trim;
                }
            }
        }
        self.load_gain.process(chans);
    }

    /// The stage of the layers as configured (module docs, "Layers"), with
    /// its drive following the volume when the config says so ([`follow`]).
    pub(super) fn try_single_layer(
        config: &HarmonicsAnalysisConfig,
        output_rate: f64,
        channels: usize,
    ) -> Result<Self, HarmonicsError> {
        if let Some((_, layer)) = config.active_rectified_set() {
            let circuit =
                CircuitStage::new_rectified_layers(config, &layer.model, output_rate, channels)
                    .map_err(HarmonicsError::Circuit)?;
            let empty = HarmonicsAnalysisConfig {
                layers: Vec::new(),
                drive_follows_volume: None,
                volume_position: None,
                output_stage: None,
                ..config.clone()
            };
            let mut stage = Self::try_single_layer(&empty, output_rate, channels)?;
            stage.bound = circuit.bound();
            stage.circuit = Some(Box::new(circuit));
            return Ok(stage);
        }
        if config.enabled && config.drive_follows_volume.is_some() {
            return Self::try_follow(config, output_rate, channels);
        }
        Self::try_single_layer_scaled(config, output_rate, channels, &[], &[], true, None)
    }

    fn try_fit_layer(
        config: &HarmonicsAnalysisConfig,
        rate: f64,
        channels: usize,
        wired_clip: bool,
    ) -> Result<Self, HarmonicsError> {
        if !wired_clip {
            return Self::try_single_layer(config, rate, channels);
        }
        let held: Vec<_> = config
            .layers
            .iter()
            .map(|layer| {
                let wired_clip = match layer {
                    HarmonicsLayer::Chebyshev(curve) => {
                        curve.enabled && curve.amount > 0.0 && curve.clip.is_some()
                    }
                    _ => false,
                };
                crate::harmonics::layer::Held {
                    wired_clip,
                    ..Default::default()
                }
            })
            .collect();
        Self::try_single_layer_scaled(config, rate, channels, &[], &held, true, None)
    }

    /// The stage of `config` as configured (its follow ignored), with each
    /// flux or tape layer's drive times `scales[i]` (absent: 1),
    /// each sag/bias or load-following layer held as `held[i]` says (absent:
    /// its own, [`crate::harmonics::layer::Held`]), its slow cores from the core cache with `cache` and
    /// the bank's direct gain `bank_linear` instead of its layers' (`None`:
    /// theirs).
    #[allow(clippy::too_many_arguments)]
    pub(super) fn try_single_layer_scaled(
        config: &HarmonicsAnalysisConfig,
        output_rate: f64,
        channels: usize,
        scales: &[f64],
        held: &[crate::harmonics::layer::Held],
        cache: bool,
        bank_linear: Option<f64>,
    ) -> Result<Self, HarmonicsError> {
        let mut bank_config = std::borrow::Cow::Borrowed(config);
        for (i, state) in held.iter().enumerate() {
            if state.wired_clip
                && let HarmonicsLayer::Chebyshev(curve) = &mut bank_config.to_mut().layers[i]
            {
                curve.enabled = false;
            }
        }
        let amps = amplitudes(&bank_config)?;
        let (flat, filtered) = split_terms(&bank_config, output_rate)?;
        let mut groups = Vec::new();
        let output = crate::harmonics::layer::load::output_of(config);
        for (i, layer) in config.layers.iter().enumerate() {
            let scale = scales.get(i).copied().unwrap_or(1.0);
            let built = build_layer_scaled(
                layer,
                i,
                output_rate,
                channels,
                config.dc_block,
                output,
                scale,
                held.get(i).copied().unwrap_or_default(),
                cache,
            )?;
            // Validate zero-amount layers too. Only the active layer
            // contributes a path, with an optional separate crossover.
            if layer.amount() == 0.0 {
                continue;
            }
            match built {
                Built::Layer(l) => groups.push(l),
                Built::Crossing(l, x) => {
                    groups.push(l);
                    groups.push(x);
                }
                Built::Bank | Built::Silent => {}
            }
        }

        // The unfiltered terms (all of them without tilt).
        let mut a = [0.0; LEN];
        a[2..].copy_from_slice(&flat);
        let top = (2..LEN).rev().find(|&k| a[k] != 0.0).unwrap_or(1);
        // Every term's linear part, filtered or not, is on the direct path.
        let mut total = [0.0; LEN];
        total[2..].copy_from_slice(&amps);
        let linear = 1.0
            + (3..LEN)
                .step_by(2)
                .map(|k| total[k] * T_SLOPE_0[k])
                .sum::<f64>();
        // The drive follow's bank holds the reference's direct gain.
        let linear = bank_linear.unwrap_or(linear);

        // 1st-order HPF at DC_BLOCK_HZ via bilinear transform:
        // H(z) = b0 (1 - z^-1) / (1 + a1 z^-1).
        let fc = DC_BLOCK_HZ.min(0.1 * output_rate);
        let k = (PI * fc / output_rate).tan();
        let hpf_b0 = 1.0 / (1.0 + k);
        let hpf_a1 = (k - 1.0) / (1.0 + k);

        // The filtered terms are bounded on their own, whatever the split of
        // the direct gain, or jointly with the unfiltered ones (the tighter
        // of the two, module docs "Tilt"); every per-layer kind adds its
        // split.
        let own: f64 = filtered
            .iter()
            .map(|(k, f, w)| w.abs() * tilt_term_bound(*k, f, config.dc_block, hpf_b0))
            .sum();
        let splits = groups.iter().flat_map(LayerGroup::splits);
        let raw_bound = if filtered.is_empty() {
            compose_bound(
                linear,
                |g| chebyshev_bound(&a, g, config.dc_block, hpf_b0),
                own,
                splits,
            )
        } else {
            let terms = joint_terms(&a, &filtered, config.dc_block);
            let joint = JointBound::new(&terms, (hpf_b0, hpf_a1));
            compose_bound(
                linear,
                |g| (chebyshev_bound(&a, g, config.dc_block, hpf_b0) + own).min(joint.bound(g)),
                0.0,
                splits,
            )
        };
        // Rounding in the tilt filters (as the flux stage); the per-layer
        // kinds' own margins.
        let bank_margin = if filtered.is_empty() { 0.0 } else { 1e-12 };
        let margin = groups
            .iter()
            .map(LayerGroup::margin)
            .fold(bank_margin, f64::max);
        let bound = raw_bound * (1.0 + margin);
        let tilt: Vec<TiltTerm> = filtered
            .into_iter()
            .map(|(k, f, w)| TiltTerm {
                k,
                filter: f.scaled(w),
                weight: 1.0,
            })
            .collect();
        let tilt_top = tilt.iter().map(|t| t.k).max().unwrap_or(1);
        let tilt_state = vec![TiltState::default(); channels * tilt.len()];
        // Only the clip or tape path has latency. The rest of a layer
        // takes the delayed input so all its paths align.
        let latency = groups.last().map_or(0, LayerGroup::latency);

        Ok(Self {
            enabled: config.enabled,
            channels,
            bank: ChebyshevBank {
                amps,
                linear,
                coef: a,
                top,
                dc_block: config.dc_block,
                hpf_b0,
                hpf_a1,
                dc_state: vec![0.0; channels],
                tilt,
                tilt_top,
                tilt_state,
                edge: 0.0,
                past: None,
                reach: full_reach(top.max(tilt_top), &groups),
            },
            paired: groups.iter().any(LayerGroup::paired),
            delay: InputDelay::new(latency, channels),
            groups,
            series: Vec::new(),
            shared_supply: None,
            bound,
            output: None,
            output_trim: 1.0,
            load_gain: Default::default(),
            input_trim: 1.0,
            input_hp: None,
            wire_gain: None,
            device_index: None,
            fitted_supply: None,
            follow: None,
            follow_delay: None,
            circuit: None,
            knob: None,
            pot: None,
            source: None,
            protect: None,
            output_probe: None,
            clip_probe: None,
            amp_clip_db: None,
            source_drive: 1.0,
        })
    }

    /// Each active layer of `config` (enabled, amount above 0) built alone
    /// as its own stage, in list order: its own calibration, bound,
    /// supply and DC blockers. Every enabled layer is built
    /// (validated, calibrated) even at amount 0, as the stage builds them.
    pub(super) fn series_layers(
        config: &HarmonicsAnalysisConfig,
        output_rate: f64,
        channels: usize,
        wired_clip: bool,
    ) -> Result<Vec<Harmonics>, HarmonicsError> {
        let mut out = Vec::new();
        for (i, layer) in config.layers.iter().enumerate() {
            if !layer.enabled() {
                continue;
            }
            let stage =
                Self::try_fit_layer(&only_layer(config, i), output_rate, channels, wired_clip)?;
            // Defensive: every layer's bound is certified finite; one that
            // is not would make the chain's bound meaningless.
            if !(stage.bound.is_finite() && stage.bound > 0.0) {
                return Err(HarmonicsError::Series(
                    i,
                    format!(
                        "its peak bound could not be certified for series (bound {})",
                        stage.bound
                    ),
                ));
            }
            if layer.amount() > 0.0 {
                out.push(stage);
            }
        }
        Ok(out)
    }

    /// The series stage from its layers' stages (module docs, "Series").
    pub(super) fn try_series(
        config: &HarmonicsAnalysisConfig,
        output_rate: f64,
        channels: usize,
        series: Vec<Harmonics>,
    ) -> Result<Self, HarmonicsError> {
        // No layer of its own: the identity bank, never run.
        let empty = HarmonicsAnalysisConfig {
            layers: Vec::new(),
            drive_follows_volume: None,
            volume_position: None,
            ..config.clone()
        };
        let mut stage = Self::try_single_layer(&empty, output_rate, channels)?;
        // Past full scale each layer reads its own curve; the groups that
        // continue by themselves take the input a little past it (module
        // docs, "Series edge").
        let mut series = series;
        let active = config
            .layers
            .iter()
            .filter(|l| l.enabled() && l.amount() > 0.0);
        // (One layer alone is the stage's single-layer path, its excess at
        // unity.)
        let chained = series.len() >= 2;
        for (layer, l) in series.iter_mut().zip(active).filter(|_| chained) {
            layer.set_series_edge(l);
        }
        if series
            .iter()
            .any(|layer| layer.resamples_load() || layer.circuit.is_some())
        {
            let total_latency: usize = series.iter().map(Stage::latency_frames).sum();
            let mut upstream_latency = 0;
            for layer in &mut series {
                let layer_latency = layer.latency_frames();
                let load_delay = usize::from(layer.resamples_load()) * (layer_latency / 2);
                if let Some(circuit) = &mut layer.circuit {
                    circuit.delay_input_gain(upstream_latency);
                } else {
                    layer.align_follow(
                        upstream_latency + load_delay,
                        total_latency - upstream_latency - load_delay,
                    );
                }
                upstream_latency += layer_latency;
            }
        }
        stage.bound = series_reach(&series);
        stage.series = series;
        stage.shared_supply = super::supply::SharedSupply::new(config, output_rate, channels);
        Ok(stage)
    }

    pub(super) fn set_series_edge(&mut self, layer: &HarmonicsLayer) {
        if let HarmonicsLayer::Chebyshev(c) = layer {
            self.set_past(c);
            self.set_edge(SERIES_EDGE);
        } else {
            self.set_magnetic_edge(SERIES_EDGE);
        }
    }

    /// Give the groups that continue by themselves the input up to `1 +
    /// eps` (module docs, "Series edge"), the bound raised by what that
    /// adds.
    fn set_edge(&mut self, eps: f64) {
        if !(self.enabled && eps > 0.0) {
            return;
        }
        // The groups that take the input that far continue by themselves;
        // the rest hold their value at the edge.
        let groups: f64 = self.groups.iter().filter_map(LayerGroup::reach_bound).sum();
        if self.groups.iter().any(|g| g.reach_bound().is_some()) {
            self.bank.edge = eps;
            self.bound += groups * eps * (1.0 + 1e-9);
        }
    }

    /// The magnetic path sees input up to `1 + eps`. Its dry path (delayed
    /// for tape) still has unity reach. Only a winding's magnetising-current
    /// cap grows with input, so add that growth only to the excess reach.
    fn set_magnetic_edge(&mut self, eps: f64) {
        let [group] = self.groups.as_mut_slice() else {
            return;
        };
        if let Some(slope) = group.enable_magnetic_edge(eps, self.follow.is_some()) {
            self.bank.edge = eps;
            if slope > 0.0 {
                self.bank.reach = Some(Arc::new(PastReach::with_capped_growth(slope, eps)));
            }
        }
    }

    /// A bank layer `l` reads its own curve past full scale ([`PastEdge`];
    /// module docs, "Series edge"): in series, and a wired single-layer
    /// approximation.
    pub(super) fn set_past(&mut self, l: &ChebyshevLayer) {
        if !self.enabled
            || self.groups.iter().any(|g| match g {
                LayerGroup::Clip(g) => g.cores.iter().any(|c| !c.is_crossover_only()),
                _ => true,
            })
        {
            return;
        }
        let Some(p) = PastEdge::new(l) else {
            return;
        };
        let blocker = if self.bank.dc_block {
            2.0 * self.bank.hpf_b0.abs()
        } else {
            1.0
        };
        self.bank.reach = Some(Arc::new(p.reach(blocker)));
        self.bank.past = Some(Box::new(p));
    }

    /// Whether the layers run in a chain (two or more active layers).
    pub fn is_series(&self) -> bool {
        !self.series.is_empty()
    }

    /// One single-channel stage per channel, each running its channel
    /// exactly as this one does (bit for bit), from this one's state. Off
    /// the real-time thread; `self` is left without channels.
    pub fn split_channels(&mut self) -> Vec<Harmonics> {
        if self.shares_channel_state() {
            return Vec::new();
        }
        let mut series: Vec<Vec<Harmonics>> = Vec::new();
        let n_layers = self.series.len();
        for layer in &mut self.series {
            for (c, part) in layer.split_channels().into_iter().enumerate() {
                if series.len() <= c {
                    series.push(Vec::with_capacity(n_layers));
                }
                series[c].push(part);
            }
        }
        let banks = self.bank.split_channels();
        let mut groups: Vec<Vec<LayerGroup>> =
            vec![Vec::with_capacity(self.groups.len()); banks.len()];
        for group in &mut self.groups {
            for (part, g) in groups.iter_mut().zip(group.split_channels()) {
                part.push(g);
            }
        }
        self.channels = 0;
        let mut series = series.into_iter();
        let mut delays = self
            .delay
            .as_ref()
            .map(InputDelay::split_channels)
            .unwrap_or_default()
            .into_iter();
        let mut outputs = self
            .output
            .as_ref()
            .map(OutputRun::split_channels)
            .unwrap_or_default()
            .into_iter();
        let mut input_hps = self
            .input_hp
            .as_ref()
            .map(|hp| hp.split_channels())
            .unwrap_or_default()
            .into_iter();
        let mut circuits = self
            .circuit
            .as_mut()
            .map(|c| c.split_channels())
            .unwrap_or_default()
            .into_iter();
        banks
            .into_iter()
            .zip(groups)
            .enumerate()
            .map(|(channel, (bank, groups))| Harmonics {
                enabled: self.enabled,
                channels: 1,
                bank,
                groups,
                paired: self.paired,
                series: series.next().unwrap_or_default(),
                shared_supply: self.shared_supply.as_ref().map(|s| s.for_channel(channel)),
                bound: self.bound,
                output: outputs.next(),
                output_trim: self.output_trim,
                load_gain: self.load_gain,
                input_trim: self.input_trim,
                input_hp: input_hps.next().map(Box::new),
                wire_gain: self.wire_gain,
                device_index: self.device_index,
                fitted_supply: self.fitted_supply.clone(),
                follow: self.follow.clone(),
                follow_delay: self.follow_delay.clone(),
                delay: delays.next(),
                circuit: circuits.next().map(Box::new),
                knob: self.knob.clone(),
                pot: self.pot.as_ref().map(|p| Box::new(p.for_channels(1))),
                source: self.source.clone(),
                protect: self.protect.as_ref().map(|p| Box::new(p.for_channels(1))),
                output_probe: self.output_probe,
                clip_probe: self.clip_probe.clone(),
                amp_clip_db: self.amp_clip_db,
                source_drive: self.source_drive,
            })
            .collect()
    }
}
