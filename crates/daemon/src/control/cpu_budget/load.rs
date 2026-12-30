//! What a config costs the busiest thread: its upsamplers, an output
//! compare's second quantizer, filter matrices and convolvers.

use audivane_dsp_core::upsampling::cpu_bench::KernelRates;
use audivane_dsp_core::upsampling::design::budget::CallbackPeriod;
use audivane_dsp_core::upsampling::design::{self, BuildContext, FilterDesign};
use audivane_protocol::ipc::{DeviceCapabilities, EngineConfig};
use audivane_protocol::{RateRatio, RateTarget, SampleFormat, UpsamplerConfig};

use super::machine::CHANNELS;

/// Seconds of CPU per second of audio for one upsampler pipeline (all
/// channels) running `up` at `ratio` from `source_rate`, with chain blocks
/// of `max_block` input frames: the design's callback work
/// ([`design::budget::callback`]) priced with `rates`. Zero at unity. `up`
/// has its automatic budget resolved ([`crate::control::config::upsampler_variants`]).
pub fn upsampler_load(
    rates: &KernelRates,
    up: &UpsamplerConfig,
    source_rate: u32,
    ratio: RateRatio,
    max_block: usize,
    pipelines: usize,
    period: CallbackPeriod,
) -> Result<f64, String> {
    if ratio.is_unity() || up.target == RateTarget::Off {
        return Ok(0.0);
    }
    let named = design::Named::of(up).map_err(|e| e.to_string())?;
    let d = &named.design;
    let cx = BuildContext {
        source_rate,
        ratio,
        channels: CHANNELS,
        max_block,
        pipelines,
        output: audivane_protocol::OutputConfig::default(),
        workspace: design::budget::design_workspace(),
    };
    let work = if ratio.is_integer() {
        design::budget::callback(d, &cx)
    } else {
        design::fractional::plan(d, &cx, true, Some(rates)).map(|plan| plan.callback)
    }
    .map_err(|e| match (named.preset, d) {
        (Some(p), FilterDesign::Cascade(_) | FilterDesign::Interpolator(_))
        | (Some(p), FilterDesign::BlockFft(_)) => {
            format!("{} runs at integer ratios only", p.name())
        }
        _ => e.to_string(),
    })?;
    let per_channel = work
        .seconds_for_period(rates, source_rate, max_block, period)
        .map_err(|e| e.to_string())?;
    Ok(per_channel * CHANNELS as f64)
}

/// Seconds of CPU per second of audio for A/B's second quantizer at
/// `output_rate` (all channels) when the device opens in `format`: zero
/// unless B's bits or dither still differ from A's once both bits are
/// capped to the container, as the engine caps them before it builds the
/// pair ([`audivane_dsp_core::chain::AbChain::compares_output`]).
pub fn second_quantizer_load(
    rates: &KernelRates,
    a: &audivane_protocol::OutputConfig,
    b: &audivane_protocol::OutputConfig,
    output_rate: u32,
    format: Option<SampleFormat>,
) -> f64 {
    let cap = |bits| audivane_protocol::effective_dither_bits(bits, format);
    if cap(a.bits) == cap(b.bits) && a.dither == b.dither {
        return 0.0;
    }
    CHANNELS as f64 * f64::from(output_rate) / rates.quantizer_rate(b.dither)
}

/// The formats the device may open in at `output_rate`, as the driver
/// picks one (the first of the config's preference list the device takes
/// there): that one with the device's capabilities, every format of the
/// list without them (or when it takes none there).
pub(super) fn candidate_formats(
    cfg: &EngineConfig,
    caps: Option<&DeviceCapabilities>,
    output_rate: u32,
) -> Vec<SampleFormat> {
    let formats: &[SampleFormat] = if cfg.formats.is_empty() {
        &audivane_io_core::output_plan::FORMAT_PREFERENCE
    } else {
        &cfg.formats
    };
    caps.filter(|c| c.device == cfg.device)
        .and_then(|c| formats.iter().find(|&&f| c.supports(output_rate, f)))
        .map_or_else(|| formats.to_vec(), |&f| vec![f])
}

/// Threads the upsamplers of `cfg` run on, as admission prices them: one
/// per channel with channel workers on (as far as the machine has cores
/// and the pool's threads started), else one. One as well while any
/// follower is enabled, to keep the conservative master configuration
/// budget. Follower landings always price both channels on one thread.
pub fn lanes(cfg: &EngineConfig) -> usize {
    if !cfg.channel_workers || followers_enabled(cfg) {
        1
    } else {
        crate::engine::workers::available_lanes()
    }
}

pub(super) fn followers_enabled(cfg: &EngineConfig) -> bool {
    cfg.outputs.playing().iter().any(|f| f.enabled)
}

/// The fraction of one core the busiest thread spends on a filter that
/// costs `per_channel_secs` per second of audio on one channel, under
/// `cfg`: what admission prices ([`lanes`]), and what `cpu_load` reports.
pub fn thread_load(per_channel_secs: f64, cfg: &EngineConfig) -> f64 {
    per_channel_secs * CHANNELS as f64 / lanes(cfg) as f64
}

/// The worst case of a config: the rate and the load.
#[derive(Clone, Debug, PartialEq)]
pub struct Worst {
    pub source_rate: u32,
    pub output_rate: u32,
    /// Fraction of one core on the busiest thread, every pipeline included:
    /// with [`Self::lanes`] threads, each runs its share of the upsamplers.
    pub load: f64,
    /// Threads the upsamplers' channels are spread over ([`lanes`]).
    pub lanes: usize,
    /// A/B's side B share of [`Self::load`] (`None` without A/B): its
    /// upsampler, in an output compare its own quantizer, and its filter
    /// matrix.
    pub load_b: Option<f64>,
    /// Inline packet reservation, already included in the busiest thread.
    pub load_codec: f64,
    /// The speaker's inline FIRs and model, included in `load_conv`.
    pub load_speaker: f64,
    /// The speaker and filter matrices' share of [`Self::load`] (both sides, with the
    /// EQ before them, [`room_convolution_load`]); 0 without one.
    pub load_conv: f64,
    /// The tunable cascades' share of [`Self::load`] (both sides,
    /// [`advisory_upsampler`]): shown, never a reason to refuse or step
    /// down ([`Self::binding_load`]); 0 without one.
    pub load_advisory: f64,
    /// Side B's part of [`Self::load_advisory`] (0 without A/B or when
    /// side B is not a tunable cascade).
    pub load_b_advisory: f64,
    /// Largest contribution to the admission estimate, before Harmonics.
    pub(crate) dominant_stage: Option<(audivane_protocol::ipc::CpuStage, f64)>,
}

impl Worst {
    /// What admission holds to [`super::RT_BUDGET`]: [`Self::load`]
    /// without the tunable cascades' estimate. Owner rule (F5 design note,
    /// "Owner decisions", Dec 14): a list that runs in real time runs; only
    /// real overload (dropouts, the overload fallback) stops it.
    pub fn binding_load(&self) -> f64 {
        (self.load - self.load_advisory).max(0.0)
    }

    /// Side B's share of [`Self::binding_load`]: [`Self::load_b`] without
    /// its tunable cascade's estimate.
    pub fn binding_b(&self) -> Option<f64> {
        self.load_b.map(|b| (b - self.load_b_advisory).max(0.0))
    }
}

/// Whether `up`'s price is advisory ([`Worst::load_advisory`]): a tunable
/// cascade that is not one of the cascade presets (those run, and are
/// priced, as the preset).
pub fn advisory_upsampler(up: &UpsamplerConfig) -> bool {
    up.target != RateTarget::Off
        && design::Named::of(up).is_ok_and(
            |n| matches!(&n.design, FilterDesign::TunableCascade(t) if t.legacy().is_none()),
        )
}

/// Taps of the WAV at `path` once resampled to `rate`, from its header
/// (`None`: unreadable; the config check reports that).
fn wav_taps(
    path: &std::path::Path,
    rate: u32,
    lead: Option<audivane_protocol::CalibrationIrLead>,
) -> Option<usize> {
    let reader = hound::WavReader::open(path).ok()?;
    let native = reader.spec().sample_rate;
    let removed = lead.map_or(Some(0), |lead| lead.frames_exact(native))?;
    let frames = u64::from(reader.duration()).checked_sub(removed as u64)?;
    if native == 0 || frames == 0 {
        return None;
    }
    Some((frames * u64::from(rate)).div_ceil(u64::from(native)) as usize)
}

/// Callback load from the product of the enabled convolution items. A
/// cross-channel matrix and its EQ run on the audio thread. A diagonal
/// convolution follows the channel lanes when available.
pub fn room_convolution_load(
    rates: &KernelRates,
    chain: &audivane_protocol::ChainConfig,
    rate: u32,
    callback: CallbackPeriod,
    lanes: usize,
) -> f64 {
    let enabled: Vec<_> = chain.convolution.iter().filter(|c| c.enabled).collect();
    if enabled.is_empty() {
        return 0.0;
    }
    let c = CHANNELS;
    let mut shapes = Vec::with_capacity(enabled.len());
    for conv in enabled {
        let lead = conv.ir_lead.filter(|_| conv.calibration);
        let mut shape = vec![None; c * c];
        match &conv.matrix {
            None => {
                let Some(taps) = wav_taps(&conv.ir_path, rate, lead) else {
                    return 0.0;
                };
                for ch in 0..c {
                    shape[ch * c + ch] = Some(taps);
                }
            }
            Some(entries) => {
                for e in entries {
                    if e.input >= c || e.output >= c {
                        return 0.0;
                    }
                    let Some(taps) = wav_taps(&e.ir_path, rate, lead) else {
                        return 0.0;
                    };
                    shape[e.output * c + e.input] = Some(taps);
                }
            }
        }
        shapes.push(shape);
    }
    let lens = audivane_dsp_core::convolution::matrix::product_shape(&shapes, c);
    let cross = lens
        .iter()
        .enumerate()
        .any(|(k, l)| l.is_some() && k / c != k % c);
    let base = audivane_dsp_core::convolution::conv::ROOM_CONVOLUTION_BLOCK;
    if !cross {
        // One convolver per channel.
        let paths = lens.iter().flatten().map(|&taps| {
            design::budget::convolution_secs_for_period(rates, taps, rate, callback, base)
        });
        return if lanes > 1 {
            paths.fold(0.0_f64, f64::max)
        } else {
            paths.sum::<f64>()
        };
    }
    // A matrix shares its transforms across entries.
    let entries: Vec<(usize, usize, usize)> = lens
        .iter()
        .enumerate()
        .filter_map(|(k, l)| l.map(|taps| (k / c, k % c, taps)))
        .collect();
    let conv =
        design::budget::matrix_convolution_secs_for_period(rates, &entries, rate, callback, base);
    let eq = chain
        .eq
        .as_ref()
        .and_then(|p| audivane_dsp_core::eq::biquad::Eq::new(p, f64::from(rate), c).ok())
        .map_or(0.0, |eq| {
            c as f64 * design::budget::biquad_secs(rates, eq.sections(), rate)
        });
    conv + eq * callback.linear_factor()
}

/// Seconds of CPU per second of audio the binaural crossfeed's 2x2 matrix
/// of responses adds to the audio thread at `rate` with blocks of `max_block`
/// (the stage stays whole before the lanes). 0 without one, or when the
/// file's header cannot be read (the config check reports that).
pub fn binaural_load(
    rates: &KernelRates,
    chain: &audivane_protocol::ChainConfig,
    rate: u32,
    max_block: usize,
    callback: CallbackPeriod,
) -> f64 {
    let Some(cf) = chain.crossfeed.as_ref().filter(|c| c.wants_binaural()) else {
        return 0.0;
    };
    let Ok((native, taps)) = audivane_dsp_brir::taps(&cf.binaural_path) else {
        return 0.0;
    };
    if native == 0 || taps == 0 {
        return 0.0;
    }
    let taps = (taps as u64 * u64::from(rate)).div_ceil(u64::from(native)) as usize;
    // Four paths, LL, LR, RL and RR, in one matrix.
    let entries = [(0, 0, taps), (0, 1, taps), (1, 0, taps), (1, 1, taps)];
    design::budget::matrix_convolution_secs_for_period(
        rates,
        &entries,
        rate,
        callback,
        design::budget::engine_block(max_block),
    )
}

/// Charge each pipeline for the maximum number of packet completions
/// in one callback. A packet can be almost full at the start of the period.
/// This is a scheduling allowance, not a CPU benchmark.
pub(super) fn codec_load(callback: CallbackPeriod, kind: audivane_protocol::LiveCodec) -> f64 {
    let Some(packet) = kind.packet_frames() else {
        // The worker receives 256-frame blocks. Reserve time for queue
        // copies inline, leaving encoding on its own thread.
        let share = if kind.worker_id().is_some() {
            0.025
        } else {
            0.005
        };
        return share * callback.linear_factor();
    };
    let reserve = 1.0 / 8.0;
    reserve * packet as f64 * callback.partitions(packet) as f64 / callback.deadline_input_frames
}

/// The speaker runs both channels inline before the upsampler. Reserve the
/// largest live export even before a profile is loaded, so admission, rate
/// plans and the realized swap all use the same price without reading JSON
/// in the pricing loop. Each FIR has a 64-tap direct head and a partitioned
/// tail. The two modal passes and envelopes run once per input sample.
#[cfg(not(target_family = "wasm"))]
pub(super) fn speaker_load(rates: &KernelRates, callback: CallbackPeriod) -> f64 {
    use audivane_dsp_core::coupled_fit::MAX_LIVE_ROOM_TAPS;
    const RATE: u32 = 48_000;
    const HEAD: usize = 64;
    let linear = f64::from(RATE) * callback.linear_factor();
    let fir = |taps: usize| {
        HEAD as f64 * linear / rates.dot_rate(HEAD * size_of::<f64>())
            + design::budget::convolution_secs_for_period(rates, taps - HEAD, RATE, callback, HEAD)
    };
    // Three quiet FIRs, one crossover, two room paths. Approximate scalar
    // work in dot-equivalent terms for five modes, two passes and features.
    let modal = 512.0 * linear / rates.reference_rate();
    CHANNELS as f64 * (3.0 * fir(16_512) + fir(16_384) + 2.0 * fir(MAX_LIVE_ROOM_TAPS) + modal)
}
