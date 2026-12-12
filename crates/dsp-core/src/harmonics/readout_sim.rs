//! Readout tones: the simulated units, series simulation and point shaping.

use super::HarmonicsAnalysisConfig;
use super::{
    Harmonics, READOUT_LEN, READOUT_SETTLE_SECONDS, ReadoutPlan, SimTone, ToneSpectrum,
    clamp_input, folded_hz, keep_sampled_bins, spectrum_point,
};
use crate::Stage;
use crate::harmonics::layer::dispatch::LayerGroup;
use crate::harmonics::output_stage::{OutputFilter, OutputRun};
use crate::harmonics::readouts::sim::{
    ReadoutCache, SimUnit, ToneKey, max_threads, tone_key, unit_key,
};
use crate::level::loudness::{
    STAGE_LOUDNESS_RATE, stage_loudness_change, stage_loudness_reference,
};
use crate::math::db::db_to_lin;
use audivane_protocol::RateRatio;
use audivane_protocol::ipc::HarmonicsReadoutPoint;
use realfft::RealFftPlanner;
use std::f64::consts::PI;

/// Where a readout's tones come from.
pub(super) enum ToneSource<'a> {
    /// Separable ([`crate::harmonics::readouts::sim`]): the closed form of the stage as
    /// built at the output rate plus `s ×` each slow unit's path, simulated
    /// alone at `rate`.
    Separable {
        built: &'a Harmonics,
        units: Vec<SimUnit>,
        keys: Vec<String>,
        rate: f64,
    },
    /// The stage, simulated whole ([`StageSim`]) at `rate`, cached as
    /// one unit.
    Whole {
        sim: StageSim,
        key: String,
        rate: f64,
    },
}

impl<'a> ToneSource<'a> {
    /// `built` at the output rate; `sim` the same config at `rate` when a
    /// layer has no closed form.
    pub(super) fn new(
        built: &'a Harmonics,
        sim: Option<&Harmonics>,
        config: &HarmonicsAnalysisConfig,
        rate: f64,
    ) -> Self {
        let units = sim.map(Harmonics::sim_units).unwrap_or_default();
        let keys = units.iter().map(|u| u.key(config)).collect();
        Self::Separable {
            built,
            units,
            keys,
            rate,
        }
    }

    /// The whole stage `sim` (built at `rate`).
    pub(super) fn whole(sim: &Harmonics, config: &HarmonicsAnalysisConfig, rate: f64) -> Self {
        let sim = StageSim::new(sim);
        let key = sim.key(config);
        Self::Whole { sim, key, rate }
    }
}

/// Readout cost of each layer of a series stage on top of its own, in tape
/// layers: in series even a closed-form layer is simulated (its bank or flux
/// filters, its clamp and DC blocker, per sample). Measured: three static
/// layers in series take about 0.4× the readout time of a static curve,
/// flux and tape in series.
pub(super) const SERIES_LAYER_COST: f64 = 0.2;

/// How a [`StageSim`] presettles each layer's sag and bias envelopes.
#[derive(Clone, Copy, Debug)]
enum Settle {
    /// On the layer's whole input, looped (the level change's reference).
    Loop,
    /// On one period of the layer's input after `settle` samples, a tone of
    /// period `n` ([`tone_signal`]), rotated to the input's start.
    Tone { settle: usize, n: usize },
}

/// A stage simulated whole in a readout, with its layers built at the
/// simulation rate.
#[derive(Clone, Debug)]
pub(super) struct StageSim {
    layers: Vec<Harmonics>,
    linked: Option<Box<Harmonics>>,
    /// The stage's output stage, applied after the layers' cached path
    /// in the level change (the tones get it in closed form, [`Tones`]).
    output: Option<OutputRun>,
}

impl StageSim {
    /// The running layer or chain from rest.
    pub(super) fn new(stage: &Harmonics) -> Self {
        let mut linked = stage
            .shared_supply
            .as_ref()
            .map(|_| Box::new(stage.clone()));
        if let Some(linked) = &mut linked {
            linked.reset();
        }
        let layers = if linked.is_some() {
            &[]
        } else if stage.is_series() {
            &stage.series[..]
        } else {
            std::slice::from_ref(stage)
        };
        let layers = layers
            .iter()
            .map(|l| {
                let mut l = l.clone();
                l.reset();
                l
            })
            .collect();
        Self {
            layers,
            linked,
            output: stage.output.clone(),
        }
    }

    /// Its cache key: the active layers' parameters and resolved supply
    /// links, plus the stage settings that affect their paths.
    fn key(&self, config: &HarmonicsAnalysisConfig) -> String {
        // An inactive donor restores the receiver's own sag. A donor with
        // zero sag holds it at steady B+. Neither has a runtime tap.
        let config = super::supply::resolve(config);
        let unit = unit_key(&config, &active_indices(&config));
        let Some(supply) = self
            .linked
            .as_ref()
            .and_then(|stage| stage.shared_supply.as_ref())
        else {
            return format!("whole {unit}");
        };
        // The unit key omits inactive layers, so a donor's config index
        // can point to a different active stage without changing that key.
        let taps: Vec<_> = supply
            .taps
            .iter()
            .map(|tap| (tap.receiver, tap.donor))
            .collect();
        format!("whole {unit} supply={taps:?}")
    }

    /// Its output for `input` (one channel) from rest, run in one block per
    /// layer as the stage runs one `process` call, each layer's envelopes
    /// presettled on its own input as `settle` says.
    fn run(&self, input: &[f64], settle: Settle) -> Vec<f64> {
        let mut x = input.to_vec();
        if let Some(linked) = self.linked.as_deref() {
            let mut linked = linked.clone();
            match settle {
                Settle::Loop => linked.presettle(input),
                Settle::Tone { settle, n } => {
                    let period = (0..n)
                        .map(|t| input[settle + (n - settle % n + t) % n])
                        .collect::<Vec<_>>();
                    linked.presettle(&period);
                }
            }
            linked.process_layers(&mut [x.as_mut_slice()]);
            return x;
        }
        for layer in &self.layers {
            let mut layer = layer.clone();
            if layer.dynamic_layers() > 0 {
                match settle {
                    Settle::Loop => layer.presettle(&x),
                    Settle::Tone { settle, n } => {
                        let r = settle % n;
                        let period: Vec<f64> =
                            (0..n).map(|t| x[settle + (n - r + t) % n]).collect();
                        layer.presettle(&period);
                    }
                }
            }
            layer.process_layers(&mut [x.as_mut_slice()]);
        }
        x
    }

    /// The steady-state tone ([`tone_signal`], settled and measured for the
    /// plan's lengths, or longer if a layer asks) of the whole stage.
    fn tone(&self, rate: f64, freq: f64, amp: f64, plan: ReadoutPlan) -> SimTone {
        let settle_s = self
            .layers
            .iter()
            .chain(self.linked.as_deref())
            .map(Harmonics::readout_settle_s)
            .fold(plan.settle_s.max(READOUT_SETTLE_SECONDS), f64::max);
        let (buf, settle, n, w, cycles) = tone_signal(rate, freq, amp, settle_s, plan.measure_s);
        let out = self.run(&buf, Settle::Tone { settle, n });
        let tail = &out[settle..];
        SimTone {
            h: coherent_dft(tail, n, w),
            extra: tone_aliases(tail, n, cycles, rate, amp),
        }
    }

    /// The level change on music ([`Harmonics::loudness_change_db`]): the
    /// reference through the whole stage, each layer presettled on its
    /// input looped; the output from `cache` or simulated.
    pub(super) fn loudness_change_db(
        &self,
        config: &HarmonicsAnalysisConfig,
        cache: &ReadoutCache,
        threads: usize,
    ) -> f64 {
        let input = stage_loudness_reference();
        let paths = cache.paths(&[self.key(config)], STAGE_LOUDNESS_RATE, threads, |_| {
            self.run(&input, Settle::Loop)
        });
        match &self.output {
            Some(out) => {
                let mut y = paths[0].to_vec();
                out.apply_fresh(&mut y);
                stage_loudness_change(&input, &y)
            }
            None => stage_loudness_change(&input, &paths[0]),
        }
    }
}

/// The config indices of the layers a stage runs, in order: enabled
/// with an amount above 0 ([`Harmonics::try_analysis`]).
fn active_indices(config: &HarmonicsAnalysisConfig) -> Vec<usize> {
    config
        .layers
        .iter()
        .enumerate()
        .filter(|(_, l)| l.enabled() && l.amount() > 0.0)
        .map(|(i, _)| i)
        .collect()
}

/// How a readout measures its tones.
pub(super) struct Tones<'a> {
    pub(super) output_rate: f64,
    pub(super) plan: ReadoutPlan,
    pub(super) cache: &'a ReadoutCache,
    /// The output stage at the output rate (`None`: none).
    pub(super) output: Option<&'a OutputFilter>,
}

impl Tones<'_> {
    /// The tone `h` at `freq` through the output stage: each order times
    /// the filter's magnitude where it lands, so harmonic `k` changes by
    /// `|H(k f)| / |H(f)|` against the fundamental (module docs, "Output
    /// stage"; the phases stay the layers', so the signs and `Gm` are the
    /// curve's).
    fn shape(&self, h: &mut ToneSpectrum, freq: f64) {
        if let Some(f) = self.output {
            for (k, y) in h.iter_mut().enumerate() {
                *y *= f.response(folded_hz(k, freq, self.output_rate)).norm();
            }
        }
    }

    /// [`Self::shape`] of each extra alias (its own folded frequency) above
    /// order 15.
    fn shape_aliases(&self, extra: &mut [crate::harmonics::layer::load::ExtraAlias]) {
        if let Some(f) = self.output {
            for (_, hz, v) in extra {
                *v *= f.response(*hz).norm();
            }
        }
    }

    /// The readout points of `source` for `(freq, level_db)` tones, in
    /// order: the slow units' tones from the cache or simulated on the
    /// worker threads, each added to the closed form of the rest.
    pub(super) fn points(
        &self,
        source: &ToneSource,
        tones: &[(f64, f64)],
    ) -> Vec<HarmonicsReadoutPoint> {
        let plan = self.plan;
        let (built, units, keys, rate) = match source {
            ToneSource::Separable {
                built,
                units,
                keys,
                rate,
            } => (*built, units, keys, *rate),
            ToneSource::Whole { sim, key, rate } => {
                return self.whole_points(sim, key, *rate, tones);
            }
        };
        let n_units = units.len();
        let requests: Vec<(usize, ToneKey)> = tones
            .iter()
            .flat_map(|&(freq, level_db)| {
                let key = tone_key(freq, db_to_lin(level_db), plan.settle_s, plan.measure_s);
                (0..n_units).map(move |u| (u, key))
            })
            .collect();
        let simulated = if requests.is_empty() {
            Vec::new()
        } else {
            self.cache
                .tones(keys, rate, max_threads() - 2, &requests, |u, [f, a, ..]| {
                    unit_tone(
                        &units[u].group,
                        rate,
                        f64::from_bits(f),
                        f64::from_bits(a),
                        plan,
                    )
                })
        };
        tones
            .iter()
            .enumerate()
            .map(|(i, &(freq, level_db))| {
                let amp = db_to_lin(level_db);
                let (mut h, extra) = built.steady_tone_with_aliases(self.output_rate, freq, amp);
                // In this path, only one source contributes aliases:
                // the closed-form layer or the simulated parts of one layer.
                let mut sampled = Vec::new();
                if built.enabled {
                    for unit in &simulated[i * n_units..(i + 1) * n_units] {
                        let mut h_unit = unit.h;
                        if rate >= self.output_rate {
                            // Sampled at the output rate: each bin once, and
                            // the folded bins above order 15 where playback
                            // puts them.
                            keep_sampled_bins(&mut h_unit, freq, rate);
                            sampled.extend_from_slice(&unit.extra);
                        }
                        for (y, u) in h.iter_mut().zip(h_unit) {
                            *y += u;
                        }
                    }
                }
                if n_units > 1 {
                    sampled.sort_by_key(|a| a.0);
                    sampled.dedup_by(|later, earlier| {
                        if later.0 == earlier.0 {
                            earlier.2 += later.2;
                            true
                        } else {
                            false
                        }
                    });
                }
                debug_assert!(extra.is_empty() || sampled.is_empty());
                let mut extra = if sampled.is_empty() { extra } else { sampled };
                self.shape(&mut h, freq);
                self.shape_aliases(&mut extra);
                spectrum_point(level_db, freq, amp, &h, &extra, self.output_rate)
            })
            .collect()
    }

    /// [`Self::points`] through the whole
    /// stage, from the cache or simulated on the worker threads.
    fn whole_points(
        &self,
        sim: &StageSim,
        key: &str,
        rate: f64,
        tones: &[(f64, f64)],
    ) -> Vec<HarmonicsReadoutPoint> {
        let plan = self.plan;
        let requests: Vec<(usize, ToneKey)> = tones
            .iter()
            .map(|&(freq, level_db)| {
                (
                    0,
                    tone_key(freq, db_to_lin(level_db), plan.settle_s, plan.measure_s),
                )
            })
            .collect();
        let simulated = self.cache.tones(
            &[key.to_string()],
            rate,
            max_threads() - 2,
            &requests,
            |_, [f, a, ..]| sim.tone(rate, f64::from_bits(f), f64::from_bits(a), plan),
        );
        tones
            .iter()
            .zip(&simulated)
            .map(|(&(freq, level_db), sim)| {
                let mut h = sim.h;
                let mut extra = Vec::new();
                // The aliases above order 15 fold at the rate they were
                // measured at: only the output rate's are playback's.
                if rate >= self.output_rate {
                    keep_sampled_bins(&mut h, freq, rate);
                    extra.extend(sim.extra.iter().copied());
                }
                self.shape(&mut h, freq);
                self.shape_aliases(&mut extra);
                spectrum_point(
                    level_db,
                    freq,
                    db_to_lin(level_db),
                    &h,
                    &extra,
                    self.output_rate,
                )
            })
            .collect()
    }
}

/// A cosine at about `freq` (made coherent with the window) and peak `amp`
/// at `rate`, for `settle_s` then the measured length: the samples, the
/// settle and measured lengths, the coherent frequency (rad/sample) and the
/// whole cycles of it in the measured length.
pub(crate) fn tone_signal(
    rate: f64,
    freq: f64,
    amp: f64,
    settle_s: f64,
    measure_s: f64,
) -> (Vec<f64>, usize, usize, f64, usize) {
    let cycles = (freq * measure_s).round().max(4.0);
    let n = (cycles * rate / freq).round() as usize;
    let settle = (settle_s * rate) as usize;
    let w = 2.0 * PI * cycles / n as f64;
    let buf: Vec<f64> = (0..settle + n)
        .map(|i| amp * (w * (i as f64 - settle as f64)).cos())
        .collect();
    (buf, settle, n, w, cycles as usize)
}

/// Complex amplitudes `[DC, H1, …, H15]` of the `n` samples `tail` of a tone
/// at `w` rad/sample (coherent: a whole number of cycles in `n`).
pub(crate) fn coherent_dft(tail: &[f64], n: usize, w: f64) -> ToneSpectrum {
    let cycles = (w * n as f64 / (2.0 * PI)).round() as usize;
    let mut out = [crate::Complex64::new(0.0, 0.0); READOUT_LEN];
    for (k, slot) in out.iter_mut().enumerate() {
        let step = crate::Complex64::from_polar(1.0, -w * k as f64);
        let mut z = crate::Complex64::new(1.0, 0.0);
        let mut acc = crate::Complex64::new(0.0, 0.0);
        for (i, &y) in tail.iter().enumerate() {
            acc += z * y;
            z *= step;
            if i % 1024 == 1023 {
                // Keep the phasor on the unit circle.
                z = crate::Complex64::from_polar(1.0, -w * k as f64 * (i + 1) as f64);
            }
        }
        let bin = (k * cycles) % n;
        let real = bin == 0 || 2 * bin == n;
        *slot = acc * if real { 1.0 } else { 2.0 } / n as f64;
    }
    out
}

/// Folded bins of a coherent simulated tone whose lowest order is above
/// both H15 and Nyquist. Over one reduced period `q`, orders `k` and
/// `q - k` are conjugates. Every lower positive order holds a different
/// bin because the cycles and period are coprime.
fn tone_aliases(
    tail: &[f64],
    n: usize,
    cycles: usize,
    rate: f64,
    amp: f64,
) -> Vec<crate::harmonics::layer::load::ExtraAlias> {
    let ratio = RateRatio::new(cycles as u32, n as u32);
    let p = ratio.up as usize;
    let q = ratio.down as usize;
    let first = READOUT_LEN.max(q / (2 * p) + 1);
    let end = q.div_ceil(2); // exclude DC and Nyquist
    if first >= end {
        return Vec::new();
    }

    // Sum repeated periods before the FFT. Dividing by the original
    // window length then gives the same DFT amplitude at coherent bins.
    let mut period = tail[..q].to_vec();
    for copy in tail[q..].chunks_exact(q) {
        for (sample, x) in period.iter_mut().zip(copy) {
            *sample += x;
        }
    }
    let fft = RealFftPlanner::<f64>::new().plan_fft_forward(q);
    let mut bins = fft.make_output_vec();
    fft.process(&mut period, &mut bins)
        .expect("period length matches FFT");
    let norm = 2.0 / n as f64;
    // Measure extra bins above one part in 2^24 of the input tone, about
    // -144.5 dB. Below the graph's f32 precision, the window also picks
    // up roundoff and settling tails that are not harmonic folds.
    let floor = (amp * f64::from(f32::EPSILON) * 0.5).powi(2);
    let mut extra = Vec::new();
    let mut bin = (first as u64 * p as u64 % q as u64) as usize;
    for order in first..end {
        let folded = bin.min(q - bin);
        let value = bins[folded] * norm;
        let value = if bin == folded { value } else { value.conj() };
        if value.norm_sqr() > floor {
            extra.push((order as u32, folded as f64 * rate / q as f64, value));
        }
        bin = (bin + p) % q;
    }
    extra
}

/// The steady-state tone ([`tone_signal`], settled and measured for the
/// plan's lengths, or longer if the unit asks) of a slow unit's path alone,
/// without the output scale; its slow envelopes start on their periodic
/// steady state.
fn unit_tone(group: &LayerGroup, rate: f64, freq: f64, amp: f64, plan: ReadoutPlan) -> SimTone {
    let settle_s = plan.settle_s.max(group.readout_settle_s());
    let (buf, settle, n, w, cycles) = tone_signal(rate, freq, amp, settle_s, plan.measure_s);
    let mut xc = vec![0.0; buf.len()];
    clamp_input(&buf, &mut xc);
    let path = group.path(&xc, n.min(xc.len()));
    let tail = &path[settle..];
    SimTone {
        h: coherent_dft(tail, n, w),
        extra: tone_aliases(tail, n, cycles, rate, amp),
    }
}
