//! Build, validate and report warnings for configured Harmonics layers.

use super::AUDIO_BAND_HZ;
use super::dispatch::LayerGroup;
use super::group::Group;
use super::supply::Supply;
use crate::harmonics::layer::clip::ClipCore;
use crate::harmonics::layer::flux::{FluxConfig, FluxCore};
use crate::harmonics::layer::hysteresis::{HysteresisConfig, HysteresisCore};
use crate::harmonics::layer::load::LoadCore;
use crate::harmonics::layer::tube_dynamics::{DynamicsCore, TubeDynamicsConfig};
use crate::harmonics::readouts::sim::{cached_core, cached_scaled_core, max_threads, par_map};
use crate::harmonics::{HarmonicsAnalysisConfig, HarmonicsError, check_chebyshev};
use audivane_protocol::{ALLOWED_RATES, HARMONICS_ORDERS, HIGH_OUTPUT_RATES, HarmonicsLayer};

/// Rate the daemon calibrates flux layers at when it validates them
/// ([`validate_layer`]).
const VALIDATION_RATE_HZ: f64 = 96_000.0;

/// A slow layer's built core: what its build calibrates and probes (cached
/// across builds, [`crate::harmonics::readouts::sim`]).
#[derive(Clone, Debug)]
#[allow(clippy::large_enum_variant)] // Off the audio thread, a few dozen at most.
pub(crate) enum SlowCore {
    Hysteresis(HysteresisCore),
    Dynamics(DynamicsCore),
}

/// Build every slow layer's core of `config` (tape, sag/bias, a load
/// emphasis) at each of `rates` on the worker threads, so the stage builds
/// that follow find them in the core cache. Errors are left for those
/// builds to report.
pub(crate) fn prebuild_slow_cores(config: &HarmonicsAnalysisConfig, rates: &[f64]) {
    let config = &*crate::harmonics::supply::resolve(config);
    let mut jobs: Vec<(usize, f64)> = Vec::new();
    let output = crate::harmonics::layer::load::output_of(config);
    for (i, layer) in config.layers.iter().enumerate() {
        let slow = match layer {
            HarmonicsLayer::Hysteresis(_) => true,
            HarmonicsLayer::Chebyshev(l) => {
                l.is_dynamic() || crate::harmonics::layer::load::applies(l, config)
            }
            HarmonicsLayer::Flux(_) | HarmonicsLayer::RectifiedSet(_) => false,
        };
        if slow && layer.enabled() {
            for &rate in rates {
                if !jobs.contains(&(i, rate)) {
                    jobs.push((i, rate));
                }
            }
        }
    }
    if jobs.len() > 1 {
        par_map(&jobs, max_threads(), |&(i, rate)| {
            let _ = build_layer(&config.layers[i], i, rate, 1, config.dc_block, output);
        });
    }
}

/// What a config layer becomes in the stage.
pub(crate) enum Built {
    /// A static Chebyshev layer: merged into the bank.
    Bank,
    /// Its own run (a group of one).
    Layer(LayerGroup),
    /// Its own run and its crossover error beside it (a sag/bias or load
    /// layer inside its edge: `crate::harmonics::layer::clip`, "Crossover").
    Crossing(LayerGroup, LayerGroup),
    /// Nothing to apply (off, or amount 0).
    Silent,
}

/// `group` with layer `l`'s crossover error beside it when it crosses over
/// (a crossover-only clip core: inside its edge it adds the error alone).
fn with_crossing(
    l: &audivane_protocol::ChebyshevLayer,
    index: usize,
    rate: f64,
    channels: usize,
    dc_block: bool,
    group: LayerGroup,
) -> Result<Built, HarmonicsError> {
    if !(l.amount > 0.0 && l.has_crossover()) {
        return Ok(Built::Layer(group));
    }
    let core = ClipCore::build(l, rate, dc_block)?;
    Ok(Built::Crossing(
        group,
        LayerGroup::Clip(Group::new(core, index, channels)),
    ))
}

/// Build config layer `index` at `rate` for `channels` (off the audio
/// thread: flux and hysteresis layers are calibrated here, sag/bias layers
/// certified, load emphases fitted). `dc_block` is the stage's, `output`
/// its enabled output stage.
fn build_layer(
    layer: &HarmonicsLayer,
    index: usize,
    rate: f64,
    channels: usize,
    dc_block: bool,
    output: Option<&audivane_protocol::output_stage::OutputStage>,
) -> Result<Built, HarmonicsError> {
    build_layer_scaled(
        layer,
        index,
        rate,
        channels,
        dc_block,
        output,
        1.0,
        Held::default(),
        true,
    )
}

/// What the drive follow holds at the reference when it builds a layer at
/// another drive ([`crate::harmonics::follow`]): a sag/bias core's bias
/// reach (a load-following layer's in its units) and a load-following or
/// clipping layer's direct gain (`None`: the layer's own).
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Held {
    pub(crate) reach: Option<f64>,
    pub(crate) linear: Option<f64>,
    /// A clipping layer the follow drives: the range of gains on its drive
    /// its bound is taken over (`None`: not one; [`ClipCore::bound_at`]).
    pub(crate) clip_gain: Option<(f64, f64)>,
    /// The wired input voltage can reach this fitted layer's clip tail.
    pub(crate) wired_clip: bool,
}

/// [`build_layer`] with a flux or tape layer's drive times `scale` (the
/// drive follow, [`crate::harmonics::follow`]; a tape layer's scale is capped
/// where its loop stops integrating stably, [`HysteresisCore::drive_scale`]),
/// a sag/bias core certified at the bias reach `held` gives and a
/// load-following layer at its direct gain (the follow's bound holds the
/// reference's, [`Held`]) and from the core cache only with `cache`
/// (the follow's bound builds one at every offset of its grid).
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_layer_scaled(
    layer: &HarmonicsLayer,
    index: usize,
    rate: f64,
    channels: usize,
    dc_block: bool,
    output: Option<&audivane_protocol::output_stage::OutputStage>,
    scale: f64,
    held: Held,
    cache: bool,
) -> Result<Built, HarmonicsError> {
    let reach = held.reach;
    if !layer.enabled() {
        return Ok(Built::Silent);
    }
    Ok(match layer {
        // Driven past its edge: the device's own curve there, its load law,
        // sag and bias in front (`crate::harmonics::layer::clip`, "Load, sag and
        // bias").
        HarmonicsLayer::Chebyshev(l) if l.amount > 0.0 && (l.drive_db > 0.0 || held.wired_clip) => {
            let output = output.filter(|_| l.follows_load());
            let build = if held.wired_clip {
                ClipCore::build_wired
            } else {
                ClipCore::build_driven
            };
            let mut core = build(l, rate, dc_block, output).map_err(|e| match e {
                HarmonicsError::InvalidLevel(m) if l.follows_load() || l.is_dynamic() => {
                    HarmonicsError::Dynamics(index, m)
                }
                e => e,
            })?;
            if let Some(linear) = held.linear {
                core.hold_linear(linear);
            }
            if let Some((g, g_hi)) = held.clip_gain {
                core.set_followed();
                core.bound_at(g, g_hi);
            }
            Built::Layer(LayerGroup::Clip(Group::new(core, index, channels)))
        }
        HarmonicsLayer::Chebyshev(l) if l.follows_load() && output.is_some() => {
            let stage = output.expect("checked");
            let mut core = LoadCore::build_reach(l, index, stage, rate, dc_block, reach)?;
            if let Some(linear) = held.linear {
                core.set_follow_linear(linear);
            }
            with_crossing(
                l,
                index,
                rate,
                channels,
                dc_block,
                LayerGroup::Load(Group::new_load(core, index, channels)),
            )?
        }
        HarmonicsLayer::Chebyshev(l) if l.is_dynamic() => {
            let build = || {
                let cfg = TubeDynamicsConfig::from_dynamic_layer(l, dc_block)
                    .map_err(|e| HarmonicsError::Dynamics(index, e.to_string()))?;
                DynamicsCore::try_new_plate(&cfg, rate, reach, l.shared_plate_depth())
                    .map(SlowCore::Dynamics)
                    .map_err(|e| HarmonicsError::Dynamics(index, e.to_string()))
            };
            let core = if cache && reach.is_none() {
                cached_core(layer, rate, dc_block, build)?
            } else {
                build()?
            };
            let SlowCore::Dynamics(core) = core else {
                unreachable!("a sag/bias layer's core")
            };
            with_crossing(
                l,
                index,
                rate,
                channels,
                dc_block,
                LayerGroup::Dynamic(Supply::new(core, index, channels)),
            )?
        }
        HarmonicsLayer::Chebyshev(l) if l.clips() => {
            let core = ClipCore::build(l, rate, dc_block)?;
            Built::Layer(LayerGroup::Clip(Group::new(core, index, channels)))
        }
        HarmonicsLayer::Chebyshev(_) => Built::Bank,
        HarmonicsLayer::RectifiedSet(_) => Built::Silent,
        HarmonicsLayer::Flux(l) => {
            // A linked transformer core drives the stage's real load; one on
            // its own has its own winding.
            let linked = output.filter(|_| l.followed_low_hz(output).is_some());
            let mut core = FluxCore::try_new_linked(&FluxConfig::from(l), rate, linked)
                .map_err(|e| HarmonicsError::Flux(index, e))?;
            if scale != 1.0 {
                core = core.scaled(scale);
            }
            Built::Layer(LayerGroup::Flux(Group::new(core, index, channels)))
        }
        HarmonicsLayer::Hysteresis(l) => {
            // Built (validated and calibrated) even at amount 0.
            let core = cached_scaled_core(layer, scale, rate, dc_block, || {
                HysteresisCore::try_new_scaled(&HysteresisConfig::from(l), rate, scale)
                    .map(|(c, _)| SlowCore::Hysteresis(c))
                    .map_err(|e| HarmonicsError::Hysteresis(index, e))
            })?;
            let SlowCore::Hysteresis(core) = core else {
                unreachable!("a tape layer's core")
            };
            if l.amount > 0.0 {
                Built::Layer(LayerGroup::Hysteresis(Group::new(core, index, channels)))
            } else {
                Built::Silent
            }
        }
    })
}

/// A layer's warnings at an output rate.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct LayerWarnings {
    /// Orders (index 0 = H2) that fold back into the audio band: harmonic
    /// `k` of a 20 kHz tone lands at `k × 20 kHz`, which aliases below
    /// 20 kHz when `k × 20 kHz > fs − 20 kHz`. Applied anyway, as at 1×.
    pub aliased_orders: [bool; HARMONICS_ORDERS],
    /// A layer that aliases significantly into the audio band below its
    /// clean rate: that rate, when the output rate is below it (none since
    /// tape layers run oversampled; kept for the readout's field).
    pub clean_rate_hz: Option<f64>,
}

/// The warnings of `layer` at `output_rate` (none when it is off or its
/// amount is 0). Flux layers are anti-aliased (ADAA): none. Sag and bias
/// never raise a curve's degree (the sag's gain modulation adds only narrow
/// sidebands around each harmonic): the Chebyshev order rule holds.
pub fn layer_warnings(layer: &HarmonicsLayer, output_rate: f64) -> LayerWarnings {
    let mut w = LayerWarnings::default();
    let on = layer.enabled() && layer.amount() > 0.0;
    if !on {
        return w;
    }
    match layer {
        HarmonicsLayer::Chebyshev(l) => {
            for (i, (o, level)) in w.aliased_orders.iter_mut().zip(&l.levels_db).enumerate() {
                let k = (i + 2) as f64;
                *o = level.is_some() && k * AUDIO_BAND_HZ > output_rate - AUDIO_BAND_HZ;
            }
        }
        // Tape layers run oversampled (`crate::hysteresis_machine`): none.
        HarmonicsLayer::Flux(_)
        | HarmonicsLayer::Hysteresis(_)
        | HarmonicsLayer::RectifiedSet(_) => {}
    }
    w
}

/// Validate the load-following layers of `config` as the engine builds
/// them: each Chebyshev layer with a load law, enabled or not, built into
/// the output stage, enabled or not (checked first:
/// [`crate::harmonics::output_stage::validate`]), at 96 kHz. What can fail there does
/// not depend on the rate (the layer's curve, read at its raised drive in
/// polynomial form, and its sag, bias and tilt); the emphasis is fitted per
/// rate, smooth and within ±12 dB. Messages name `field` (e.g.
/// `chain.harmonics`). Off the audio thread (tens of milliseconds per
/// layer the fit cache has not seen).
pub fn validate_load_layers(field: &str, config: &HarmonicsAnalysisConfig) -> Result<(), String> {
    let config = &*crate::harmonics::supply::resolve(config);
    let Some(stage) = &config.output_stage else {
        return Ok(());
    };
    for (i, layer) in config.layers.iter().enumerate() {
        let HarmonicsLayer::Chebyshev(l) = layer else {
            continue;
        };
        // A layer driven past its edge runs its load law in its clip core
        // (built and checked with the stage).
        if l.follows_load() && l.drive_db <= 0.0 {
            let core = LoadCore::build(l, i, stage, VALIDATION_RATE_HZ, config.dc_block)
                .map_err(|e| format!("{field}.layers[{i}]: {e}"))?;
            // With the drive following the volume, at the drives it reaches
            // too (with the reference's bias reach, as the stage builds them).
            let reach = Some(core.layer_reach());
            for d in crate::harmonics::follow::plan::checked_drives(config, i) {
                let at = audivane_protocol::ChebyshevLayer {
                    drive_db: d,
                    ..l.clone()
                };
                LoadCore::build_reach(&at, i, stage, VALIDATION_RATE_HZ, config.dc_block, reach)
                    .map_err(|e| {
                        format!(
                            "{field}.layers[{i}]: at drive {d:.2} dB (the volume reaches it): {e}"
                        )
                    })?;
            }
        }
    }
    Ok(())
}

/// Validate one layer's parameters, enabled or not (so turning it on cannot
/// pick up an invalid value); messages name `field` (e.g.
/// `chain.harmonics.layers[1]`). Flux layers are also calibrated once at
/// 96 kHz and hysteresis layers at every engine rate, so a target they
/// cannot reach fails here rather than when the chain builds. Off the audio
/// thread.
pub fn validate_layer(field: &str, layer: &HarmonicsLayer) -> Result<(), String> {
    match layer {
        HarmonicsLayer::Chebyshev(l) => check_chebyshev(l).map_err(|e| format!("{field}.{e}")),
        HarmonicsLayer::RectifiedSet(l) => l.validate().map_err(|e| format!("{field}.{e}")),
        HarmonicsLayer::Flux(l) => {
            if let Some(link) = &l.follow_output {
                link.validate().map_err(|e| format!("{field}.{e}"))?;
            }
            if let Some(t) = &l.transformer {
                t.validate().map_err(|e| format!("{field}.{e}"))?;
            }
            FluxCore::try_new(&FluxConfig::from(l), VALIDATION_RATE_HZ)
                .map(drop)
                .map_err(|e| format!("{field}: {e}"))
        }
        HarmonicsLayer::Hysteresis(l) => {
            // A bass EQ or machine that is switched off is checked too.
            if let Some(eq) = &l.bass_eq {
                eq.validate()
                    .map_err(|e| format!("{field}: hysteresis: {e}"))?;
            }
            if let Some(m) = &l.machine {
                m.validate()
                    .map_err(|e| format!("{field}: hysteresis: {e}"))?;
            }
            // Calibrated at every engine rate: the drive is rate independent
            // only up to the probe's resolution, and a layer that fails at one
            // rate must fail here, not when the chain builds there.
            let cfg = HysteresisConfig::from(l);
            for &rate in ALLOWED_RATES.iter().chain(HIGH_OUTPUT_RATES) {
                HysteresisCore::check(&cfg, f64::from(rate))
                    .map_err(|e| format!("{field}: {e} (at {rate} Hz)"))?;
            }
            Ok(())
        }
    }
}
