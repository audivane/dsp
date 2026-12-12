use super::clip::ClipCore;
use super::flux::FluxCore;
use super::group::Group;
use super::hysteresis::HysteresisCore;
use super::load::LoadCore;
use super::supply::Supply;
use super::tube_dynamics::{DynamicsCore, DynamicsState};
use super::{LayerKind, Split};
use crate::harmonics::ToneSpectrum;
use crate::harmonics::readouts::sim::SimUnit;

/// The layers of one kind, of any kind.
#[derive(Clone, Debug)]
pub(crate) enum LayerGroup {
    Flux(Group<FluxCore>),
    Hysteresis(Group<HysteresisCore>),
    /// A Chebyshev layer with sag or bias.
    Dynamic(Supply),
    /// Chebyshev layers whose distortion follows the load
    /// ([`crate::harmonics::layer::load`]): all with sag or bias, or all without.
    Load(Group<LoadCore>),
    /// Chebyshev layers driven past their edge or crossing over
    /// ([`crate::harmonics::layer::clip`]): each carries the curve whole against the
    /// stage's dry signal, `latency` samples late (the stage delays the rest
    /// to match, `crate::harmonics`, "Latency").
    Clip(Group<ClipCore>),
}

/// `$body` with `$group` bound to the [`Group`] of any [`LayerGroup`].
macro_rules! each_kind {
    ($layers:expr, $group:ident => $body:expr) => {
        match $layers {
            LayerGroup::Flux($group) => $body,
            LayerGroup::Hysteresis($group) => $body,
            LayerGroup::Dynamic($group) => $body,
            LayerGroup::Load($group) => $body,
            LayerGroup::Clip($group) => $body,
        }
    };
}

impl LayerGroup {
    /// An isolated magnetic layer in a series can drive its state past
    /// full scale within the device's certified input range.
    pub(crate) fn enable_magnetic_edge(&mut self, edge: f64, follow: bool) -> Option<f64> {
        match self {
            Self::Flux(g) => match g.cores.as_mut_slice() {
                [FluxCore::Transformer(core)] => core.enable_series_input(follow),
                _ => None,
            },
            Self::Hysteresis(g) => match g.cores.as_mut_slice() {
                [core] => core.enable_series_input(edge),
                _ => None,
            },
            _ => None,
        }
    }

    /// Whether its kind runs channel pairs in lockstep.
    pub(crate) fn paired(&self) -> bool {
        fn paired<K: LayerKind>(_: &Group<K>) -> bool {
            K::PAIRED
        }
        match self {
            LayerGroup::Flux(g) => paired(g),
            LayerGroup::Hysteresis(g) => paired(g),
            LayerGroup::Dynamic(_) | LayerGroup::Load(_) | LayerGroup::Clip(_) => false,
        }
    }

    /// Whether its layers take the stage's input as it comes
    /// ([`LayerKind::full_input`]).
    pub(crate) fn full_input(&self) -> bool {
        each_kind!(self, g => !g.cores.is_empty() && g.cores.iter().all(LayerKind::full_input))
    }

    /// The amounts of its layers that take the input as it comes.
    pub(crate) fn full_amount(&self) -> f64 {
        match self {
            LayerGroup::Clip(g) => g.cores.iter().map(ClipCore::wet_amount).sum(),
            _ => 0.0,
        }
    }

    /// Whether its layers take the input past full scale, and the bound
    /// that adds per unit of reach ([`LayerKind::reach_bound`]): `Some`
    /// only when every one does.
    pub(crate) fn reach_bound(&self) -> Option<f64> {
        each_kind!(self, g => g.cores.iter().map(LayerKind::reach_bound).sum())
    }

    /// Samples its path answers late (a clipping layer's oversampling,
    /// [`HysteresisCore::latency`] for a tape layer's): the stage feeds it
    /// the input now and its other paths the input that far back.
    pub(crate) fn latency(&self) -> usize {
        match self {
            LayerGroup::Load(g) => g.resampling.first().map_or(0, |r| r.fir.latency_frames()),
            LayerGroup::Clip(g) => g.cores.iter().map(ClipCore::latency).max().unwrap_or(0),
            LayerGroup::Hysteresis(g) => g
                .cores
                .iter()
                .map(HysteresisCore::latency)
                .max()
                .unwrap_or(0),
            _ => 0,
        }
    }

    /// Number of layers.
    pub(crate) fn len(&self) -> usize {
        each_kind!(self, g => g.cores.len())
    }

    #[inline]
    pub(crate) fn run(&mut self, c: usize, xc: &[f64], sum: &mut [f64], elapsed: usize) {
        match self {
            Self::Load(g) => g.run_load(c, xc, sum, elapsed),
            _ => each_kind!(self, g => g.run(c, xc, sum, elapsed)),
        }
    }

    #[inline]
    pub(crate) fn run_pair(
        &mut self,
        c: usize,
        xc: [&[f64]; 2],
        sum: [&mut [f64]; 2],
        elapsed: usize,
    ) {
        if let Self::Load(g) = self
            && !g.resampling.is_empty()
        {
            let [a, b] = sum;
            g.run_load(c, xc[0], a, elapsed);
            g.run_load(c + 1, xc[1], b, elapsed);
        } else {
            each_kind!(self, g => g.run_pair(c, xc, sum, elapsed));
        }
    }

    /// The layers' splits, in order.
    pub(crate) fn splits(&self) -> Vec<Split> {
        match self {
            LayerGroup::Flux(g) => g.cores.iter().map(LayerKind::split).collect(),
            LayerGroup::Hysteresis(g) => g.cores.iter().map(LayerKind::split).collect(),
            // One split for the whole supply.
            LayerGroup::Dynamic(g) => vec![g.split()],
            LayerGroup::Load(g) => g.cores.iter().map(LayerKind::split).collect(),
            LayerGroup::Clip(g) => g.cores.iter().map(LayerKind::split).collect(),
        }
    }

    /// The largest margin of its layers.
    pub(crate) fn margin(&self) -> f64 {
        each_kind!(self, g => g.cores.iter().map(LayerKind::margin).fold(0.0, f64::max))
    }

    /// Add each layer's closed-form tone to `y` (a layer without one adds
    /// nothing: [`Self::readout_cost`] says to simulate) and collect any
    /// sampled-bin aliases above order 15 into `extra`.
    pub(crate) fn add_steady_tone_with_aliases(
        &self,
        y: &mut ToneSpectrum,
        extra: &mut Vec<crate::harmonics::layer::load::ExtraAlias>,
        rate: f64,
        freq: f64,
        amp: f64,
    ) {
        match self {
            LayerGroup::Flux(g) => g.add_steady_tone(y, rate, freq, amp),
            LayerGroup::Hysteresis(g) => g.add_steady_tone(y, rate, freq, amp),
            // The envelopes ripple with the tone: simulated; so is a curve
            // past its edge.
            LayerGroup::Dynamic(_) | LayerGroup::Clip(_) => {}
            // Its own follow, not the gains (`crate::harmonics::layer::load`).
            LayerGroup::Load(g) => {
                for core in &g.cores {
                    if let Some((tone, aliases)) = core.steady_tone_with_aliases(rate, freq, amp) {
                        for (ym, f) in y.iter_mut().zip(tone) {
                            *ym += f;
                        }
                        extra.extend(aliases);
                    }
                }
            }
        }
    }

    /// Cost of simulating its layers in a readout at `rate`, in tape layers.
    pub(crate) fn readout_cost(&self, rate: f64) -> f64 {
        each_kind!(self, g => g.cores.iter().map(|c| c.readout_cost(rate)).sum())
    }

    /// Whether a layer has no closed-form tone (the readout simulates it).
    pub(crate) fn simulated(&self) -> bool {
        self.readout_cost(crate::harmonics::READOUT_MAX_SIM_RATE) > 0.0
    }

    /// The longest settle its layers need in a simulated readout tone.
    pub(crate) fn readout_settle_s(&self) -> f64 {
        each_kind!(self, g => g.cores.iter().map(LayerKind::readout_settle_s).fold(0.0, f64::max))
    }

    /// [`LayerKind::presettle`] of its layers on channel `c`.
    pub(crate) fn presettle(&mut self, c: usize, xc: &[f64]) {
        match self {
            Self::Load(g) => g.presettle_load(c, xc),
            _ => each_kind!(self, g => g.presettle(c, xc)),
        }
    }

    /// The plate detector and its state for a single series layer. A
    /// separate crossover path has no plate detector.
    pub(in crate::harmonics) fn supply_state(
        &mut self,
        channel: usize,
    ) -> Option<(&DynamicsCore, &mut DynamicsState)> {
        match self {
            Self::Dynamic(g) => Some((g.cores.first()?, g.states.get_mut(channel)?)),
            Self::Load(g) => Some(g.cores.first()?.supply_state(g.states.get_mut(channel)?)),
            Self::Clip(g) => g.cores.first()?.supply_state(g.states.get_mut(channel)?),
            Self::Flux(_) | Self::Hysteresis(_) => None,
        }
    }

    /// `(config index, depth, reach)` of each layer whose bias reach was cut.
    pub(crate) fn bias_limits(&self) -> Vec<(usize, f64, f64)> {
        each_kind!(self, g => g
            .cores
            .iter()
            .zip(&g.indices)
            .filter_map(|(c, &i)| c.bias_limit().map(|(d, r)| (i, d, r)))
            .collect())
    }

    /// `f(config index, drive d, operating point b)` for each sag/bias
    /// layer on channel `c` now (other kinds have none). A read: no
    /// allocation, nothing steps.
    #[inline]
    pub(crate) fn live(&self, c: usize, mut f: impl FnMut(usize, f64, f64)) {
        if let LayerGroup::Clip(g) = self {
            let n = g.cores.len();
            if let Some(st) = g.states.get(c * n..(c + 1) * n) {
                for ((core, s), &i) in g.cores.iter().zip(st).zip(&g.indices) {
                    if let Some((d, b)) = core.operating_point(s) {
                        f(i, d, b);
                    }
                }
            }
            return;
        }
        if let LayerGroup::Load(g) = self {
            let n = g.cores.len();
            if let Some(st) = g.states.get(c * n..(c + 1) * n) {
                for ((core, s), &i) in g.cores.iter().zip(st).zip(&g.indices) {
                    if core.dynamic() {
                        let (d, b) = g
                            .resampling
                            .get(c)
                            .map_or_else(|| core.operating_point(s), |r| r.live_now);
                        f(i, d, b);
                    }
                }
            }
            return;
        }
        let LayerGroup::Dynamic(g) = self else {
            return;
        };
        let n = g.cores.len();
        if let Some(st) = g.states.get(c * n..(c + 1) * n) {
            for ((core, s), &i) in g.cores.iter().zip(st).zip(&g.indices) {
                let (d, b) = core.operating_point(s);
                f(i, d, b);
            }
        }
    }

    /// Whether a load-following layer with sag or bias is in it (its
    /// simulated tones depend on the rate: [`crate::harmonics::readout`]).
    pub(crate) fn loads_dynamically(&self) -> bool {
        matches!(self, LayerGroup::Load(g) if g.cores.iter().any(LoadCore::dynamic))
    }

    /// Number of its layers with sag or bias (the readouts' under-load
    /// sweep runs for them).
    pub(crate) fn dynamic_len(&self) -> usize {
        match self {
            LayerGroup::Dynamic(g) => g.cores.len(),
            LayerGroup::Load(g) => g.cores.iter().filter(|c| c.dynamic()).count(),
            LayerGroup::Clip(g) => g.cores.iter().filter(|c| c.dynamic()).count(),
            LayerGroup::Flux(_) | LayerGroup::Hysteresis(_) => 0,
        }
    }

    /// The sum of its layers' [`LayerKind::rest_gain`].
    pub(crate) fn rest_gain(&self) -> f64 {
        each_kind!(self, g => g.cores.iter().map(LayerKind::rest_gain).sum())
    }

    pub(crate) fn reset(&mut self) {
        each_kind!(self, g => g.reset())
    }

    /// End of a block on channel `c` ([`LayerKind::end_block`]).
    #[inline]
    pub(crate) fn end_block(&mut self, c: usize) {
        each_kind!(self, g => g.end_block(c))
    }

    /// One single-channel group per channel.
    pub(crate) fn split_channels(&mut self) -> Vec<LayerGroup> {
        match self {
            LayerGroup::Flux(g) => g
                .split_channels()
                .into_iter()
                .map(LayerGroup::Flux)
                .collect(),
            LayerGroup::Hysteresis(g) => g
                .split_channels()
                .into_iter()
                .map(LayerGroup::Hysteresis)
                .collect(),
            LayerGroup::Dynamic(g) => g
                .split_channels()
                .into_iter()
                .map(LayerGroup::Dynamic)
                .collect(),
            LayerGroup::Load(g) => g
                .split_channels()
                .into_iter()
                .map(LayerGroup::Load)
                .collect(),
            LayerGroup::Clip(g) => g
                .split_channels()
                .into_iter()
                .map(LayerGroup::Clip)
                .collect(),
        }
    }
}

impl LayerGroup {
    /// Its parts a readout simulates on their own, single channel and at
    /// rest ([`crate::harmonics::readouts::sim`], "Separable tones").
    /// Flux layers have a closed form: none.
    pub(crate) fn sim_units(&self) -> Vec<SimUnit> {
        match self {
            LayerGroup::Flux(_) => Vec::new(),
            LayerGroup::Hysteresis(g) => g
                .cores
                .iter()
                .zip(&g.indices)
                .enumerate()
                .map(|(j, (core, &i))| SimUnit {
                    indices: vec![i],
                    group: LayerGroup::Hysteresis(Group {
                        gains: g.gains.get(j).map(|r| vec![*r]).unwrap_or_default(),
                        ..Group::new(core.clone(), i, 1)
                    }),
                })
                .collect(),
            LayerGroup::Dynamic(g) => vec![SimUnit {
                indices: g.indices.clone(),
                group: LayerGroup::Dynamic(Supply {
                    cores: g.cores.clone(),
                    indices: g.indices.clone(),
                    states: vec![DynamicsState::default(); g.cores.len()],
                    channels: 1,
                    lambda: g.lambda,
                    terms: g.terms.clone(),
                }),
            }],
            // Each on its own supply: each alone (a closed-form group has
            // none).
            LayerGroup::Load(g) if self.simulated() => g
                .cores
                .iter()
                .zip(&g.indices)
                .map(|(core, &i)| SimUnit {
                    indices: vec![i],
                    group: LayerGroup::Load(Group::new_load(core.clone(), i, 1)),
                })
                .collect(),
            LayerGroup::Load(_) => Vec::new(),
            // With the follow's gain on its drive, as it plays.
            LayerGroup::Clip(g) => g
                .cores
                .iter()
                .zip(&g.indices)
                .enumerate()
                .map(|(j, (core, &i))| SimUnit {
                    indices: vec![i],
                    group: LayerGroup::Clip(Group {
                        gains: g.gains.get(j).map(|r| vec![*r]).unwrap_or_default(),
                        ..Group::new(core.clone(), i, 1)
                    }),
                })
                .collect(),
        }
    }

    /// Its path alone for the clamped input `xc` on
    /// channel 0, from rest, with its slow state presettled on `xc[..period]`
    /// looped (`period == 0`: not presettled), run in one block as the stage
    /// runs one `process` call.
    ///
    /// A group that runs late ([`Self::latency`]) is read `latency` samples
    /// on, its input continued by repeating its last `period` samples (zeros
    /// with `period == 0`), so the path lines up with `xc` as every other
    /// kind's does.
    pub(crate) fn path(&self, xc: &[f64], period: usize) -> Vec<f64> {
        let mut g = self.clone();
        g.reset();
        if period > 0 {
            g.presettle(0, &xc[..period.min(xc.len())]);
        }
        // A path that answers `latency` samples late runs that much further
        // (the input continued periodically, or silence) and is read from
        // there, so it lines up with its input as the stage aligns it.
        let lat = self.latency();
        let n = xc.len();
        let mut input = xc.to_vec();
        input.extend((0..lat).map(|j| {
            if period > 0 && period <= n {
                xc[n - period + j % period]
            } else {
                0.0
            }
        }));
        let mut out = vec![0.0; input.len()];
        g.run(0, &input, &mut out, 0);
        g.end_block(0);
        out.drain(..lat);
        out
    }
}
