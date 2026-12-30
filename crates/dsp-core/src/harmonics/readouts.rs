//! The harmonics stage's readouts: plans, sweeps and cached measurements.

pub(crate) mod alias;
pub(crate) mod sim;
pub(crate) mod spectrum;

use super::HarmonicsAnalysisConfig;
use super::follow;
use super::{Harmonics, HarmonicsError, ToneSource, Tones};
use crate::harmonics::layer::{layer_warnings, prebuild_slow_cores};
use crate::harmonics::readouts::sim::{READOUT_CACHE, ReadoutCache};
use crate::level::loudness::STAGE_LOUDNESS_RATE;
use audivane_protocol::HarmonicsLayer;
use audivane_protocol::ipc::{HarmonicsBiasLimit, HarmonicsCleanRate, HarmonicsReadout};

/// Input levels of the readout points, dBFS: full scale and typical music.
pub const READOUT_LEVELS_DBFS: [f64; 2] = [0.0, -18.0];
/// Test tones of the readout points, Hz: mid band, and low bass (where flux
/// layers distort).
pub const READOUT_FREQS_HZ: [f64; 2] = [1_000.0, 40.0];
/// Floor of the readout levels, dB (an absent harmonic).
pub(crate) const READOUT_FLOOR_DB: f64 = -200.0;

/// The optional level sweep: sines from `SWEEP_STEPS.start() × SWEEP_STEP_DB`
/// (-40 dBFS) to 0 dBFS.
pub(crate) const SWEEP_STEPS: std::ops::RangeInclusive<i32> = -20..=0;
pub(crate) const SWEEP_STEP_DB: f64 = 2.0;

/// Highest rate the readout tones are simulated at.
pub(crate) const READOUT_MAX_SIM_RATE: f64 = 96_000.0;
/// Settling time and measured length of a simulated readout tone with one
/// tape layer, seconds ([`ReadoutPlan`]; a layer may ask for more,
/// [`crate::harmonics::layer::LayerKind::readout_settle_s`]).
pub(crate) const READOUT_SETTLE_SECONDS: f64 = 0.5;
const READOUT_SECONDS: f64 = 0.25;
/// Frequencies of the readout against frequency (`freq_sweep`), Hz: the
/// third-octave series from 20 Hz to 20 kHz.
pub const READOUT_SWEEP_FREQS_HZ: [f64; 31] = [
    20.0, 25.0, 31.5, 40.0, 50.0, 63.0, 80.0, 100.0, 125.0, 160.0, 200.0, 250.0, 315.0, 400.0,
    500.0, 630.0, 800.0, 1_000.0, 1_250.0, 1_600.0, 2_000.0, 2_500.0, 3_150.0, 4_000.0, 5_000.0,
    6_300.0, 8_000.0, 10_000.0, 12_500.0, 16_000.0, 20_000.0,
];

/// How a readout samples its tones: every `level_step`-th level of the
/// sweep, every `freq_step`-th frequency of the sweep against frequency,
/// and (simulated tones) the settling and measured lengths.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct ReadoutPlan {
    pub(super) level_step: usize,
    pub(super) freq_step: usize,
    pub(super) settle_s: f64,
    pub(super) measure_s: f64,
}

impl ReadoutPlan {
    /// Closed form: every point (the tones cost microseconds).
    const CLOSED_FORM: Self = Self {
        level_step: 1,
        freq_step: 1,
        settle_s: 0.0,
        measure_s: 0.0,
    };
    /// Simulated, cheapest last: every level and every third frequency
    /// (octave steps) for one tape layer, then fewer points and shorter
    /// tones as the cost grows.
    const SIMULATED: [Self; 4] = [
        Self {
            level_step: 1,
            freq_step: 3,
            settle_s: READOUT_SETTLE_SECONDS,
            measure_s: READOUT_SECONDS,
        },
        Self {
            level_step: 2,
            freq_step: 3,
            settle_s: READOUT_SETTLE_SECONDS,
            measure_s: READOUT_SECONDS,
        },
        // The settle stays at the full 0.5 s in every plan: a shorter one
        // leaves the low tones unsettled and puts false even harmonics into
        // the 20-40 Hz points (10-35 dB too high with three tape layers).
        // Cost is cut with fewer points and a shorter measurement instead.
        Self {
            level_step: 2,
            freq_step: 6,
            settle_s: READOUT_SETTLE_SECONDS,
            measure_s: 0.25,
        },
        Self {
            level_step: 4,
            freq_step: 6,
            settle_s: READOUT_SETTLE_SECONDS,
            measure_s: 0.125,
        },
    ];
    /// A series stage's plans: its level sweep keeps every 2 dB step (series
    /// curves bend with level; the cross terms rise steeply) and the
    /// measurement shortens first, then the frequencies thin out, at about
    /// the cost of the single-layer plans.
    const SERIES: [Self; 4] = [
        Self::SIMULATED[0],
        Self {
            level_step: 1,
            freq_step: 3,
            settle_s: READOUT_SETTLE_SECONDS,
            measure_s: 0.125,
        },
        Self {
            level_step: 1,
            freq_step: 6,
            settle_s: READOUT_SETTLE_SECONDS,
            measure_s: 0.125,
        },
        Self::SIMULATED[3],
    ];
    /// Most a simulated readout with sweeps may cost, relative to one tape
    /// layer at the first simulated plan.
    const BUDGET: f64 = 1.5;

    /// Seconds of tone a readout with sweeps simulates.
    fn seconds(&self) -> f64 {
        let levels = SWEEP_STEPS.clone().step_by(self.level_step).count();
        let freqs = READOUT_SWEEP_FREQS_HZ
            .iter()
            .step_by(self.freq_step)
            .count();
        let tones = READOUT_LEVELS_DBFS.len() * READOUT_FREQS_HZ.len()
            + READOUT_FREQS_HZ.len() * levels
            + READOUT_LEVELS_DBFS.len() * freqs;
        tones as f64 * (self.settle_s + self.measure_s)
    }

    /// Seconds of tone the under-load level sweep simulates.
    fn load_seconds(&self) -> f64 {
        let levels = SWEEP_STEPS.clone().step_by(self.level_step).count();
        (READOUT_FREQS_HZ.len() * levels) as f64 * (self.settle_s + self.measure_s)
    }

    /// The plan for a readout whose static tones cost `cost` tape layers to
    /// simulate (0: closed form) and whose under-load sweep costs `load`
    /// (0: none): the first that fits the budget, else the cheapest
    /// ([`Self::SERIES`] for a series stage).
    fn for_costs(cost: f64, load: f64, series: bool) -> Self {
        if cost <= 0.0 && load <= 0.0 {
            return Self::CLOSED_FORM;
        }
        let plans = if series {
            Self::SERIES
        } else {
            Self::SIMULATED
        };
        let budget = Self::BUDGET * Self::SIMULATED[0].seconds();
        plans
            .into_iter()
            .find(|p| p.seconds() * cost + p.load_seconds() * load <= budget)
            .unwrap_or(plans[plans.len() - 1])
    }
}

/// Where a readout's sweeps run (each `None`: the fixed tones).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ReadoutSweeps {
    /// The level sweep's (and the under-load sweep's) one tone, Hz, in
    /// [`MIN_SWEEP_HZ`]..=[`MAX_SWEEP_HZ`] (default: each of
    /// [`READOUT_FREQS_HZ`]).
    pub level_sweep_hz: Option<f64>,
    /// The sweep against frequency's one level, dBFS, in
    /// [`MIN_SWEEP_DBFS`]..=0 (default: each of [`READOUT_LEVELS_DBFS`]).
    pub freq_sweep_dbfs: Option<f64>,
}

/// Range of [`ReadoutSweeps::level_sweep_hz`], Hz.
pub const MIN_SWEEP_HZ: f64 = 10.0;
pub const MAX_SWEEP_HZ: f64 = 20_000.0;
/// Lowest [`ReadoutSweeps::freq_sweep_dbfs`], dBFS.
pub const MIN_SWEEP_DBFS: f64 = -120.0;

impl ReadoutSweeps {
    pub(super) fn validate(&self) -> Result<(), HarmonicsError> {
        if let Some(f) = self.level_sweep_hz
            && !(MIN_SWEEP_HZ..=MAX_SWEEP_HZ).contains(&f)
        {
            return Err(HarmonicsError::InvalidLevel(format!(
                "sweep_freq_hz must be in {MIN_SWEEP_HZ}..={MAX_SWEEP_HZ} (got {f})"
            )));
        }
        if let Some(l) = self.freq_sweep_dbfs
            && !(MIN_SWEEP_DBFS..=0.0).contains(&l)
        {
            return Err(HarmonicsError::InvalidLevel(format!(
                "sweep_level_dbfs must be in {MIN_SWEEP_DBFS}..=0 (got {l})"
            )));
        }
        Ok(())
    }

    pub(crate) fn level_freqs(&self) -> Vec<f64> {
        self.level_sweep_hz
            .map_or_else(|| READOUT_FREQS_HZ.to_vec(), |f| vec![f])
    }

    pub(crate) fn freq_levels(&self) -> Vec<f64> {
        self.freq_sweep_dbfs
            .map_or_else(|| READOUT_LEVELS_DBFS.to_vec(), |l| vec![l])
    }
}

/// `config` with every layer's sag and bias off: the curves at rest.
fn at_rest(config: &HarmonicsAnalysisConfig) -> HarmonicsAnalysisConfig {
    let mut c = config.clone();
    for layer in &mut c.layers {
        if let HarmonicsLayer::Chebyshev(l) = layer {
            l.sag = None;
            l.bias = None;
            l.shared_supply = None;
        }
    }
    c
}

/// The stage's readouts at `output_rate`: level change on music (as A/B
/// matching counts it), peak gain, small-signal gain, aliased orders,
/// bias reaches cut by the bound, and
/// harmonics, THD and GedLee `Gm` for sines at [`READOUT_LEVELS_DBFS`] ×
/// [`READOUT_FREQS_HZ`]; with `sweep`, also at every 2 dB from -40 to
/// 0 dBFS at each of [`READOUT_FREQS_HZ`], and at [`READOUT_LEVELS_DBFS`] ×
/// [`READOUT_SWEEP_FREQS_HZ`].
///
/// Those tones are the curves at rest (sag and bias off). A single layer
/// uses its closed form at the output rate where available. Its slow parts
/// are simulated at the output rate or 96 kHz, depending on the layer kind.
/// A chain is simulated whole, at the output rate when it includes a
/// load-following, clipping or tape layer. A load-following layer with a
/// separate crossover also runs whole at the output rate, so the readout
/// measures their combined aliases. Orders that share a sampled bin count
/// together with their phase. Extra folded bins above order 15 are listed
/// when measured at the output rate or available from the closed form.
/// Sweeps thin out with simulation cost.
///
/// With `sweep` and sag or bias on, `under_load` is the level sweep through
/// the real stage, each tone after its envelopes settle. Tones, level-change
/// paths and built cores are cached process-wide. Off the audio thread.
pub fn readout(
    config: &HarmonicsAnalysisConfig,
    output_rate: f64,
    sweep: bool,
) -> Result<HarmonicsReadout, HarmonicsError> {
    readout_with(
        &follow::resolved(config),
        output_rate,
        sweep,
        &READOUT_CACHE,
    )
}

/// [`readout`] with its sweeps at `sweeps` (the level sweep at one tone,
/// the sweep against frequency at one level, as given; the readout points
/// stay at the fixed tones). The thinning plan is the default sweeps', so
/// one tone costs at most as much as the default readout. Off the audio
/// thread, cached like [`readout`].
pub fn readout_sweeps(
    config: &HarmonicsAnalysisConfig,
    output_rate: f64,
    sweeps: ReadoutSweeps,
) -> Result<HarmonicsReadout, HarmonicsError> {
    sweeps.validate()?;
    readout_cached(
        &follow::resolved(config),
        output_rate,
        Some(sweeps),
        &READOUT_CACHE,
    )
}

/// [`readout`] with the simulated tones and paths from `cache`: the slow
/// layers' cores built first on the worker threads (for the three rates the
/// readout builds the stage at), then the level change on its own thread
/// while the tones run on the workers.
fn readout_with(
    config: &HarmonicsAnalysisConfig,
    output_rate: f64,
    sweep: bool,
    cache: &ReadoutCache,
) -> Result<HarmonicsReadout, HarmonicsError> {
    readout_cached(
        config,
        output_rate,
        sweep.then(ReadoutSweeps::default),
        cache,
    )
}

/// [`readout_with`] with the sweeps at `sweeps` (`None`: no sweeps).
fn readout_cached(
    config: &HarmonicsAnalysisConfig,
    output_rate: f64,
    sweep: Option<ReadoutSweeps>,
    cache: &ReadoutCache,
) -> Result<HarmonicsReadout, HarmonicsError> {
    if config.active_rectified_set().is_some() {
        return crate::harmonics::circuit::readout::readout(config, output_rate, sweep);
    }
    prebuild_slow_cores(
        config,
        &[
            output_rate,
            output_rate.min(READOUT_MAX_SIM_RATE),
            STAGE_LOUDNESS_RATE,
        ],
    );
    std::thread::scope(|s| {
        // The aliasing (at the output rate; closed form or cached in most
        // edits) and the level change on a thread each: a tape layer's
        // oversampled paths take a few hundred milliseconds apiece.
        let aliasing = s.spawn(|| {
            Harmonics::try_analysis(config, output_rate, 1).map(|stage| {
                crate::harmonics::readouts::alias::measure_cached(config, &stage, output_rate)
            })
        });
        let level = s.spawn(|| Harmonics::loudness_change_db_from(config, cache, 1));
        let mut r = readout_tones(config, output_rate, sweep, cache)?;
        fn join<T>(h: std::thread::ScopedJoinHandle<'_, T>) -> T {
            h.join()
                .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
        }
        r.aliasing = join(aliasing)?;
        r.level_vs_off_db = join(level)?;
        Ok(r)
    })
}

/// What simulating `stage`'s tones at `rate` costs against `sim_rate`:
/// the rate ratio, or for a tape layer its core's (it oversamples to a
/// floor: at 192 kHz its core runs as fast as at 96 kHz), the larger when
/// both kinds run.
fn sim_cost_ratio(stage: &Harmonics, rate: f64, sim_rate: f64) -> f64 {
    if rate <= sim_rate {
        return 1.0;
    }
    let plain = rate / sim_rate;
    if !stage.has_tape() {
        return plain;
    }
    let core = |r: f64| r * crate::harmonics::layer::hysteresis::machine::factor_at(r) as f64;
    let tape = core(rate) / core(sim_rate);
    if stage.loads_in_series() || stage.loads_dynamically() {
        tape.max(plain)
    } else {
        tape
    }
}

/// [`readout_with`] without the level change (0).
fn readout_tones(
    config: &HarmonicsAnalysisConfig,
    output_rate: f64,
    sweeps: Option<ReadoutSweeps>,
    cache: &ReadoutCache,
) -> Result<HarmonicsReadout, HarmonicsError> {
    let sweep = sweeps.is_some();
    let sweeps = sweeps.unwrap_or_default();
    let (level_freqs, freq_levels) = (sweeps.level_freqs(), sweeps.freq_levels());
    let stage = Harmonics::try_analysis(config, output_rate, 1)?;
    let dynamic = stage.dynamic_layers() > 0;
    // The static tones: the curves at rest.
    let rest_config = dynamic.then(|| at_rest(config));
    let rest_config = rest_config.as_ref().unwrap_or(config);
    let rest = if dynamic {
        Harmonics::try_analysis(rest_config, output_rate, 1)?
    } else {
        stage.clone()
    };
    // Chebyshev (tilted or not) and flux layers have a closed-form steady
    // state ([`Harmonics::steady_tone`]): computed at the real rate in
    // microseconds. Hysteresis and sag/bias have none, so their paths are
    // simulated alone ([`crate::harmonics::readouts::sim`]), at most at
    // READOUT_MAX_SIM_RATE: the levels of H2-H9 of 40 Hz and 1 kHz don't
    // depend on the rate above it, and a 768 kHz sweep would take over a
    // second per call (the app asks after every edit).
    let sim_rate = output_rate.min(READOUT_MAX_SIM_RATE);
    // The settled sweep measures the actual folds of load following in a
    // chain, dynamic load following, and oversampled tape and clipping.
    let load_rate = if stage.shared_supply.is_some()
        || stage.resamples_load()
        || stage.loads_dynamically()
        || stage.loads_in_series()
        || stage.has_tape()
        || stage.clips()
        || stage.has_load_and_crossover()
    {
        output_rate
    } else {
        sim_rate
    };
    let at = |cfg: &HarmonicsAnalysisConfig, built: &Harmonics, rate: f64| {
        if rate >= output_rate {
            Ok(built.clone())
        } else {
            Harmonics::try_analysis(cfg, rate, 1)
        }
    };
    // A series stage with a load-following layer is simulated at the
    // output rate as well: at a lower one the harmonics of a high tone fold
    // onto other orders' bins, which playback does not have (its cost
    // scaled by the rate, so the plan thins).
    // So is a stage with a clipping or tape layer (its oversampled curve is
    // what playback hears; a 96 kHz copy misses the folding at a high rate).
    let rest_rate = if rest.resamples_load()
        || rest.loads_in_series()
        || rest.clips()
        || rest.has_tape()
        || rest.has_load_and_crossover()
    {
        output_rate
    } else {
        sim_rate
    };
    let rest_sim = if rest.simulated() {
        Some(at(rest_config, &rest, rest_rate)?)
    } else {
        None
    };
    let load_sim = if dynamic && sweep {
        Some(at(config, &stage, load_rate)?)
    } else {
        None
    };
    let plan = ReadoutPlan::for_costs(
        rest_sim.as_ref().map_or(0.0, |s| {
            s.readout_cost(rest_rate) * sim_cost_ratio(s, rest_rate, sim_rate)
        }),
        load_sim.as_ref().map_or(0.0, |s| {
            let preroll = s.shared_supply.as_ref().map_or(0.0, |s| {
                s.settle_frames as f64 / (load_rate * READOUT_SETTLE_SECONDS)
            });
            s.readout_cost(load_rate) * sim_cost_ratio(s, load_rate, sim_rate) * (1.0 + preroll)
        }),
        stage.is_series(),
    );
    // Every point when the static tones are closed form.
    let static_plan = if rest_sim.is_some() {
        plan
    } else {
        ReadoutPlan::CLOSED_FORM
    };
    let tones = Tones {
        output_rate,
        plan,
        cache,
        output: stage.output_filter(),
    };
    fn source<'a>(
        built: &'a Harmonics,
        sim: Option<&Harmonics>,
        cfg: &HarmonicsAnalysisConfig,
        rate: f64,
    ) -> ToneSource<'a> {
        match sim.filter(|s| s.is_series() || s.has_load_and_crossover()) {
            Some(sim) => ToneSource::whole(sim, cfg, rate),
            None => ToneSource::new(built, sim, cfg, rate),
        }
    }
    let rest_source = source(&rest, rest_sim.as_ref(), rest_config, rest_rate);
    let mut static_tones: Vec<(f64, f64)> = Vec::new();
    for &level_db in &READOUT_LEVELS_DBFS {
        for &freq in &READOUT_FREQS_HZ {
            static_tones.push((freq, level_db));
        }
    }
    let n_points = static_tones.len();
    if sweep {
        for &freq in &level_freqs {
            for step in SWEEP_STEPS.clone().step_by(static_plan.level_step) {
                static_tones.push((freq, f64::from(step) * SWEEP_STEP_DB));
            }
        }
    }
    let n_sweep = static_tones.len() - n_points;
    if sweep {
        for &level_db in &freq_levels {
            for &freq in READOUT_SWEEP_FREQS_HZ.iter().step_by(static_plan.freq_step) {
                static_tones.push((freq, level_db));
            }
        }
    }
    let mut points = tones.points(&rest_source, &static_tones);
    let freq_points = points.split_off(n_points + n_sweep);
    let sweep_points = points.split_off(n_points);
    let load_points = match &load_sim {
        Some(sim) => {
            let mut load_tones = Vec::new();
            for &freq in &level_freqs {
                for step in SWEEP_STEPS.clone().step_by(plan.level_step) {
                    load_tones.push((freq, f64::from(step) * SWEEP_STEP_DB));
                }
            }
            tones.points(&source(&stage, Some(sim), config, load_rate), &load_tones)
        }
        None => Vec::new(),
    };
    Ok(HarmonicsReadout {
        small_signal_failure: None,
        level_failure: None,
        solver_rate_hz: None,
        rate_hz: output_rate,
        level_vs_off_db: 0.0,
        peak_gain_db: stage.peak_gain_db(),
        small_signal_gain_db: stage.small_signal_gain_db(),
        aliasing: crate::harmonics::readouts::alias::none(output_rate),
        below_clean_rate: below_clean_rate(config, output_rate)
            .into_iter()
            .map(|(layer, clean_rate_hz)| HarmonicsCleanRate {
                layer: layer as u32,
                clean_rate_hz,
            })
            .collect(),
        bias_limited: stage
            .bias_limits()
            .into_iter()
            .map(|(layer, depth, reach)| HarmonicsBiasLimit {
                layer: layer as u32,
                depth,
                reach,
            })
            .collect(),
        clipping: clipping(config, output_rate),
        points,
        sweep: sweep_points,
        freq_sweep: freq_points,
        under_load: load_points,
        output_stage: match (config.output_stage.as_ref(), stage.output_filter()) {
            (Some(os), Some(filter)) => Some(
                crate::harmonics::output_stage::readout(os, filter)
                    .map_err(HarmonicsError::OutputStage)?,
            ),
            _ => None,
        },
        circuit_load: None,
        drive_follow: config
            .enabled
            .then(|| follow::drive_readout(config))
            .flatten(),
        amp_protection_db: None,
        amp_clip_db: None,
        clip_probe: None,
        custom_circuits: Vec::new(),
        stale: false,
    })
}

/// The layers of `config` driven past their edge, for the readout
/// ([`audivane_protocol::ipc::HarmonicsReadout::clipping`]).
pub(super) fn clipping(
    config: &HarmonicsAnalysisConfig,
    rate: f64,
) -> Vec<audivane_protocol::ipc::HarmonicsClipping> {
    let m = crate::harmonics::layer::clip::oversampler::factor(rate);
    config
        .layers
        .iter()
        .enumerate()
        .filter_map(|(i, l)| match l {
            HarmonicsLayer::Chebyshev(c)
                if config.enabled && c.enabled && c.amount > 0.0 && c.drive_db > 0.0 =>
            {
                Some(audivane_protocol::ipc::HarmonicsClipping {
                    layer: i as u32,
                    onset_dbfs: -c.drive_db,
                    oversampling: m as u32,
                    latency_frames: crate::harmonics::layer::clip::oversampler::latency(rate)
                        as u32,
                })
            }
            _ => None,
        })
        .collect()
}

/// `(layer index, clean rate)` of each enabled, non-zero layer of `config`
/// that aliases significantly into the audio band at `output_rate`, below
/// the rate it needs ([`crate::harmonics::LayerWarnings::clean_rate_hz`]; no layer has one
/// now: tape layers run oversampled). Empty when the stage is off.
pub fn below_clean_rate(config: &HarmonicsAnalysisConfig, output_rate: f64) -> Vec<(usize, f64)> {
    if !config.enabled {
        return Vec::new();
    }
    config
        .layers
        .iter()
        .enumerate()
        .filter_map(|(i, l)| {
            layer_warnings(l, output_rate)
                .clean_rate_hz
                .map(|hz| (i, hz))
        })
        .collect()
}
