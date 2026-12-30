//! Measuring an upsampler: a unit impulse through the engine, and the
//! summary of what comes out (the response plot, the passband ripple, the
//! stopband and the threshold crossings).

use crate::math::fft::RealFftPair;
use crate::upsampling::design::budget::RATIONAL_SWAP_PIPELINES;
use crate::upsampling::design::paths::standard::{UpsamplerDesign, design_ratio};
use audivane_protocol::ipc::{
    RESPONSE_CROSSING_LEVELS_DB, RESPONSE_WINDOW_MAX_POINTS, ResponseWindow, ResponseWindowRequest,
    UpsamplerResponse,
};
use audivane_protocol::{
    FilterPhase, FilterPreset, RateRatio, UpsamplerConfig, WindowKind, resolve_rate_ratio,
};
use rustfft::num_complex::Complex64;
use std::f64::consts::PI;

use super::crossings::{CROSSING_STOPBAND_MARGIN_DB, find_earliest_crossings};
use super::cutoff::kaiser_attenuation_db;
use super::dft::{DirectDft, dft_complex, dft_magnitudes};
use super::engine::Upsampler;
use super::stopband::{StopbandStart, TaylorFft, stopband_summary};

/// `20 log10(x)`, floored at -400 dB (also for 0).
fn lin_to_db_floor(x: f64) -> f64 {
    if x > 1.0e-20 {
        20.0 * x.log10()
    } else {
        -400.0
    }
}

/// FFT length for the measured upsampler response: the next power of two at or
/// above `2 * impulse_len`, guaranteeing FFT bin spacing `<= 0.5 * output_rate / taps`.
fn response_fft_len(impulse_len: usize) -> Result<usize, String> {
    impulse_len
        .checked_mul(2)
        .and_then(|n| n.checked_next_power_of_two())
        .map(|n| n.max(4))
        .ok_or_else(|| format!("impulse length {impulse_len} is too large to FFT"))
}

/// Internal partition block for the offline response measurement.
///
/// The real-time upsampler clamps to 1024 frames for bounded latency, but the
/// measurement feeds one impulse and only cares about total work: a larger
/// block cuts the number of partitions and therefore the partitioned
/// convolution work roughly proportionally, without changing the measured
/// response (the block latency is included in the impulse window).
fn measurement_block(taps: usize, ratio: usize) -> usize {
    let per_block = 512usize.saturating_mul(ratio.max(1));
    taps.div_ceil(per_block).next_power_of_two().clamp(64, 4096)
}

/// Frequency grid of [`upsampler_response`]: 0, ~600 log-spaced points up to
/// the output Nyquist, plus dense linear points over the transition around the
/// source Nyquist (0.8x .. 1.25x), sorted and deduplicated.
fn response_freqs(source_rate: u32, output_rate: u64) -> Vec<f64> {
    let nyquist_out = output_rate as f64 / 2.0;
    let nyquist_in = source_rate as f64 / 2.0;
    let lo = 20.0_f64.min(nyquist_out / 2.0).max(1.0);
    let mut freqs = Vec::with_capacity(1024);
    freqs.push(0.0);
    for i in 0..600 {
        let t = i as f64 / 599.0;
        freqs.push(lo * (nyquist_out / lo).powf(t));
    }
    let from = 0.8 * nyquist_in;
    let to = (1.25 * nyquist_in).min(nyquist_out);
    if to > from {
        for i in 0..=400 {
            freqs.push(from + (to - from) * (i as f64 / 400.0));
        }
    }
    freqs.retain(|f| *f >= 0.0 && *f <= nyquist_out + 1.0e-9);
    freqs.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    freqs.dedup_by(|a, b| (*a - *b).abs() <= 1.0e-9);
    freqs
}

/// The engine's upsampler measured once: the summary response plus the
/// impulse it came from, so zoom windows can be evaluated later without
/// measuring again.
#[derive(Clone, Debug)]
pub struct MeasuredUpsampler {
    /// Summary response (no window).
    pub response: UpsamplerResponse,
    /// The whole measured impulse at the output rate (leading and trailing
    /// exact zeros trimmed; a shift does not change the magnitude).
    pub(super) impulse: Vec<f64>,
    /// Divides the raw DFT magnitude so the passband reads 0 dB.
    pub(super) gain: f64,
    /// Sample rate of `impulse`: the output rate, or the intermediate grid
    /// rate for a rational ratio.
    impulse_rate: u64,
    factored: Option<Factored>,
    /// The plan of the prepared design (none at x1).
    plan: Option<crate::upsampling::design::Plan>,
}

impl MeasuredUpsampler {
    /// Measured relative amplitude error in protected bands, whose edges
    /// are fractions of the input Nyquist (of the lower of the two
    /// Nyquists at a rational ratio, as the design takes them). Uses the
    /// full engine impulse, on its own grid ([`design_ratio`] impulse
    /// samples per sample at the lower rate).
    pub fn protected_band_error(&self, passband_end: f64, stopband_start: f64) -> f64 {
        if let Some(factored) = &self.factored {
            let nyquist = f64::from(self.response.source_rate.min(self.response.output_rate)) / 2.0;
            return factored
                .scan(passband_end * nyquist, stopband_start * nyquist, self.gain)
                .0;
        }
        let scale = 2.0 * design_ratio(self.response.rate_ratio) as f64;
        crate::upsampling::design::auto::protected_error(
            &self.impulse,
            self.gain,
            passband_end / scale,
            stopband_start / scale,
        )
    }

    pub fn output_rate(&self) -> u32 {
        self.response.output_rate
    }

    /// The plan of the design as prepared (an automatic length searched);
    /// `None` at x1.
    pub fn plan(&self) -> Option<&crate::upsampling::design::Plan> {
        self.plan.as_ref()
    }

    /// Record the prepared design `p` of `cfg` (its resolved design and
    /// plan, the bounded-input peak).
    fn with_prepared(
        mut self,
        cfg: &UpsamplerConfig,
        p: &crate::upsampling::design::Prepared,
    ) -> Self {
        let based_on = cfg
            .preset
            .clone()
            .or_else(|| cfg.design.as_ref().and_then(|d| d.based_on.clone()));
        self.response.design = Some(audivane_protocol::StoredDesign {
            based_on,
            design: p.design.clone(),
        });
        let mut plan = p.plan.wire(None, Some(p.safety.l1_db));
        plan.tunable = crate::upsampling::design::tunable::report(&p.design, p.source_rate);
        self.response.plan = Some(plan);
        self.plan = Some(p.plan);
        self
    }

    /// Rate the response runs to the Nyquist of: the output rate, or the
    /// intermediate grid rate (source x `up`) for a rational ratio.
    pub fn impulse_rate(&self) -> u64 {
        self.impulse_rate
    }

    /// Number of impulse samples kept (for cache accounting).
    pub fn impulse_len(&self) -> usize {
        self.impulse.len()
            + self
                .factored
                .as_ref()
                .map_or(0, |f| f.primary.len() + f.bridge.len())
    }

    /// Wrapped phase in radians at frequencies in Hz, relative to sample
    /// zero of the retained impulse (the composed kernel for factored designs).
    pub fn phase_rad_at(&self, freqs: &[f64]) -> Vec<f64> {
        let values = match &self.factored {
            Some(factored) => factored.complex(freqs),
            None => dft_complex(&self.impulse, self.impulse_rate as f64, freqs),
        };
        values.into_iter().map(|v| v.arg()).collect()
    }

    /// Magnitude in dB at each frequency, evaluated directly from the
    /// impulse.
    pub fn magnitude_db_at(&self, freqs: &[f64]) -> Vec<f64> {
        if let Some(factored) = &self.factored {
            return factored
                .complex(freqs)
                .into_iter()
                .map(|v| crate::math::db::lin_to_db((v.norm() / self.gain).max(1.0e-30)))
                .collect();
        }
        let rate = self.impulse_rate as f64;
        dft_magnitudes(&self.impulse, rate, freqs)
            .into_iter()
            .map(|m| crate::math::db::lin_to_db((m / self.gain).max(1.0e-30)))
            .collect()
    }

    /// The summary response plus, when asked, `points` frequencies from
    /// `f_lo_hz` to `f_hi_hz` (inclusive, evenly spaced) evaluated directly.
    /// The caller validates the window; `points` is clamped to
    /// 2 ..= [`RESPONSE_WINDOW_MAX_POINTS`].
    pub fn with_window(&self, window: Option<ResponseWindowRequest>) -> UpsamplerResponse {
        let mut response = self.response.clone();
        response.window = window.map(|w| {
            let points = w.points.clamp(2, RESPONSE_WINDOW_MAX_POINTS) as usize;
            let step = (w.f_hi_hz - w.f_lo_hz) / (points - 1) as f64;
            let freqs_hz: Vec<f64> = (0..points)
                .map(|i| {
                    if i + 1 == points {
                        w.f_hi_hz
                    } else {
                        w.f_lo_hz + step * i as f64
                    }
                })
                .collect();
            let magnitude_db = self.magnitude_db_at(&freqs_hz);
            ResponseWindow {
                f_lo_hz: w.f_lo_hz,
                f_hi_hz: w.f_hi_hz,
                freqs_hz,
                magnitude_db,
            }
        });
        response
    }
}

/// Measure what the engine's own [`Upsampler`] does for `cfg` at
/// `source_rate` (see [`measure_upsampler`]).
pub fn upsampler_response(
    cfg: &UpsamplerConfig,
    source_rate: u32,
) -> Result<UpsamplerResponse, String> {
    measure_upsampler(cfg, source_rate).map(|m| m.response)
}

/// The engine block [`measure_upsampler`] reports the latency for: the
/// [`crate::upsampling::design::BuildContext`] default.
pub const DEFAULT_MEASURE_MAX_BLOCK: usize = 1024;

/// [`measure_upsampler_at`] for an engine whose largest input block is
/// [`DEFAULT_MEASURE_MAX_BLOCK`].
pub fn measure_upsampler(
    cfg: &UpsamplerConfig,
    source_rate: u32,
) -> Result<MeasuredUpsampler, String> {
    measure_upsampler_at(cfg, source_rate, DEFAULT_MEASURE_MAX_BLOCK)
}

/// Stopband detection threshold (dB) used when measuring a [`FilterPreset`]
/// (presets do not carry a Kaiser beta).
const PRESET_STOPBAND_TARGET_DB: f64 = 150.0;

/// Where a block FFT design's images start, as a multiple of the source
/// Nyquist. Its brick wall sits exactly at the Nyquist and its passband
/// keeps that bin (the response there is only about 1 dB down), so the
/// passband edge cannot count as the stopband. The block window's sidelobe
/// skirt then falls away within a small fraction of the Nyquist, and from
/// 10% above it the images' worst level is the same at every source rate
/// and ratio (about 70 dB down for `block_fft` and `block_fft_fast`, 95 for
/// `block_fft_large`).
const BLOCK_FFT_IMAGE_BAND_START: f64 = 1.1;

/// Measure what the engine's own [`Upsampler`] (or a [`FilterPreset`] runtime)
/// does for `cfg` at `source_rate`.
///
/// A full-scale unit impulse is pushed through the runtime (a kernel the
/// engine runs as an [`Upsampler`] is taken as that impulse directly,
/// after the block latency); only the actual
/// impulse tail (`impulse_span_out_frames` for presets, or kernel length at the
/// output rate plus block latency for manual designs) is clocked through and
/// FFTed. The transform is sized to the next power of two at or above that
/// length, so zero padding is at most 2x. The FFT gives the stats and brackets
/// the threshold crossings; the plotted points and the crossings themselves
/// are evaluated directly from the impulse, so a zoom window agrees with them
/// exactly. Ratio 1 is reported as flat without building a filter.
///
/// For presets, `taps` reports the measured non-zero impulse span,
/// `stopband_start_hz` uses a fixed `-150 dB` target (`PRESET_STOPBAND_TARGET_DB`)
/// in place of a Kaiser beta, and `filter_window` / `effective_cutoff` /
/// `effective_kaiser_beta` carry neutral placeholders (`Kaiser` / `1.0` / `0.0`).
/// Time-varying block FFT presets (`block_fft*`) give the response for one
/// block position (an impulse at the start of a block). Their passband keeps
/// the source Nyquist bin, so their stopband starts
/// `BLOCK_FFT_IMAGE_BAND_START` times the source Nyquist up, where the
/// images are, rather than at the passband's own edge.
///
/// `latency_samples` is the delay the live engine adds for this design, in
/// output frames, when its largest input block is `max_block` (the daemon
/// builds its chains with `scaled_quantum(quantum, rate)` clamped to
/// 512..8192): the filter's own delay (linear phase: half the kernel;
/// otherwise its impulse peak) plus the partitioned convolution's block, as
/// `status.filter_latency_ms` counts it for a chain with no other delayed
/// stage. The offline partition block, chosen for speed, does not count.
///
/// Returns an error when the sizes do not fit in `usize` or the preset cannot
/// be built (the control plane validates the config before calling this).
pub fn measure_upsampler_at(
    cfg: &UpsamplerConfig,
    source_rate: u32,
    max_block: usize,
) -> Result<MeasuredUpsampler, String> {
    measure_upsampler_for_playback(cfg, source_rate, max_block, RATIONAL_SWAP_PIPELINES)
}

/// Stage `stage` of the tunable cascade `cfg` designs, measured alone
/// ([`crate::upsampling::design::tunable::stage_alone`]): the response of
/// its own design, as the list from `source_rate` uses it, at the rates it
/// runs at (input `source_rate x 2^stage`, output twice that). Its latency
/// is its own peak plus, for a FIR stage, its block buffering. The
/// response names the whole list ([`UpsamplerResponse::design`]) and the
/// stage ([`UpsamplerResponse::stage`]).
pub fn measure_tunable_stage(
    cfg: &UpsamplerConfig,
    source_rate: u32,
    stage: usize,
) -> Result<MeasuredUpsampler, String> {
    use crate::upsampling::design::{FilterDesign, Named, tunable};
    use audivane_protocol::design::{TunableCascade, TunableStage};
    let named = Named::of(cfg).map_err(|e| e.to_string())?;
    let FilterDesign::TunableCascade(t) = &named.design else {
        return Err("a stage can be measured alone only in a tunable cascade".into());
    };
    let row = t
        .stages
        .get(stage)
        .ok_or_else(|| format!("stage must be below {} (got {stage})", t.stages.len()))?;
    let input_rate = u32::try_from(u64::from(source_rate) << stage)
        .map_err(|_| format!("stage {}'s input rate overflows", stage + 1))?;
    let output_rate = input_rate
        .checked_mul(2)
        .ok_or_else(|| format!("stage {}'s output rate overflows", stage + 1))?;
    let (s, mut output) = tunable::stage_alone(t, source_rate, stage).map_err(|e| e.to_string())?;
    let (taps, buffering) = match &s.filter {
        tunable::StageFilter::Fir(h) => (
            Some(h.len()),
            2 * h.len().div_ceil(2).next_power_of_two().max(8),
        ),
        _ => (None, 0),
    };
    let len = output.len().max(1);
    let output_len = len.next_multiple_of(2);
    output.resize(output_len, 0.0);
    let n_fft = response_fft_len(len)?;
    let peak = output
        .iter()
        .enumerate()
        .fold((0usize, f64::NEG_INFINITY), |(bi, bv), (i, v)| {
            if v.abs() > bv { (i, v.abs()) } else { (bi, bv) }
        })
        .0;
    let target_atten_db = match *row {
        TunableStage::Fixed { .. } => PRESET_STOPBAND_TARGET_DB,
        TunableStage::Kaiser { stop_db, .. }
        | TunableStage::Elliptic { stop_db, .. }
        | TunableStage::InverseChebyshev { stop_db, .. } => stop_db,
    };
    let phase = FilterDesign::TunableCascade(TunableCascade { stages: vec![*row] }).filter_phase();
    let mut m = analyze_measured_impulse(
        output,
        output_len,
        n_fft,
        MeasuredMeta {
            source_rate: input_rate,
            output_rate,
            ratio: 2,
            taps_override: taps,
            phase,
            filter_window: WindowKind::default(),
            effective_cutoff: s.pass,
            effective_kaiser_beta: 0.0,
            target_atten_db,
            stopband_from: None,
            latency_samples: peak + buffering,
            preset: None,
        },
    );
    let based_on = cfg.design.as_ref().and_then(|d| d.based_on.clone());
    m.response.design = Some(audivane_protocol::StoredDesign {
        based_on,
        design: named.design.clone(),
    });
    m.response.stage = Some(stage as u32);
    Ok(m)
}

pub fn measure_upsampler_for_playback(
    cfg: &UpsamplerConfig,
    source_rate: u32,
    max_block: usize,
    pipelines: usize,
) -> Result<MeasuredUpsampler, String> {
    let max_block = max_block.max(1);
    let source_rate = source_rate.max(1);
    let rate_ratio = resolve_rate_ratio(cfg.target, source_rate);
    if !rate_ratio.is_integer() {
        return measure_rational(cfg, source_rate, rate_ratio, max_block, pipelines);
    }
    let ratio = rate_ratio.up;
    let output_rate = source_rate
        .checked_mul(ratio)
        .ok_or_else(|| format!("output rate for {source_rate} Hz x{ratio} overflows"))?;

    let named = crate::upsampling::design::Named::of(cfg).map_err(|e| e.to_string())?;
    let standard_manual = if named.preset.is_none()
        && let crate::upsampling::design::FilterDesign::Kernel(k) = &named.design
        && k.numerics.path == crate::upsampling::design::ArithmeticPath::Standard
    {
        crate::upsampling::design::paths::standard::legacy_config(k, source_rate).ok()
    } else {
        None
    };

    if ratio == 1 {
        let freqs = response_freqs(source_rate, u64::from(output_rate));
        let (taps, filter_window, effective_kaiser_beta) = match &standard_manual {
            Some(m) => (m.taps, m.window, m.kaiser_beta),
            None => (0, WindowKind::default(), 0.0),
        };
        return Ok(MeasuredUpsampler {
            response: UpsamplerResponse {
                source_rate,
                output_rate,
                ratio,
                rate_ratio: RateRatio::ONE,
                taps,
                phase: named.design.filter_phase(),
                filter_window,
                effective_cutoff: 1.0,
                effective_kaiser_beta,
                sample_leak_db: -400.0,
                magnitude_db: vec![0.0; freqs.len()],
                freqs_hz: freqs,
                impulse: vec![1.0],
                impulse_peak: 0,
                passband_ripple_db: 0.0,
                minus_0_1_db_hz: 0.0,
                minus_3_db_hz: 0.0,
                stopband_start_hz: 0.0,
                stopband_atten_db: 0.0,
                latency_samples: 0,
                crossings: Vec::new(),
                window: None,
                preset: named.preset,
                design: None,
                plan: None,
                stage: None,
                device_landings: Vec::new(),
            },
            impulse: vec![1.0],
            gain: 1.0,
            impulse_rate: u64::from(output_rate),
            factored: None,
            plan: None,
        });
    }

    let Some(manual) = standard_manual else {
        // Built as the engine builds it, so its latency is the live one.
        let cx = crate::upsampling::design::BuildContext {
            source_rate,
            ratio: rate_ratio,
            channels: 1,
            max_block,
            pipelines: RATIONAL_SWAP_PIPELINES,
            output: audivane_protocol::OutputConfig::default(),
            workspace: crate::upsampling::design::budget::design_workspace(),
        };
        let prepared = crate::upsampling::design::upsampler::prepare(&named, &cx)
            .map_err(|e| e.to_string())?;
        // A kernel taken as built reports its own length (the analysed span
        // drops the kernel's zero end taps); a clocked impulse its span.
        let (output, output_len, n_fft, latency_samples, taps_override) =
            match kernel_impulse(&prepared, &cx) {
                Some(impulse) => {
                    let (output, output_len, n_fft, latency) = impulse?;
                    let taps = prepared.kernel.as_ref().map(|k| k.taps.len());
                    (output, output_len, n_fft, latency, taps)
                }
                None => {
                    let mut rt = crate::upsampling::design::build(&prepared, &cx, 0.0)
                        .map_err(|e| e.to_string())?
                        .ok_or_else(|| format!("no upsampler at {rate_ratio}"))?;
                    let latency_samples = rt.latency_out_frames();
                    let impulse_len = rt.impulse_span_out_frames().max(1);
                    let (output, output_len, n_fft) =
                        clock_impulse(&mut *rt, ratio as usize, max_block, impulse_len)?;
                    (output, output_len, n_fft, latency_samples, None)
                }
            };

        // A block FFT's brick wall sits at the source Nyquist and its
        // passband keeps that bin, so its stopband starts where the images
        // do, above the window's own skirt.
        let stopband_from = matches!(
            named.design,
            crate::upsampling::design::FilterDesign::BlockFft(_)
        )
        .then(|| BLOCK_FFT_IMAGE_BAND_START * f64::from(source_rate) / 2.0);
        let phase = named.design.filter_phase();
        return Ok(analyze_measured_impulse(
            output,
            output_len,
            n_fft,
            MeasuredMeta {
                source_rate,
                output_rate,
                ratio,
                taps_override,
                phase,
                filter_window: WindowKind::default(),
                effective_cutoff: 1.0,
                effective_kaiser_beta: 0.0,
                target_atten_db: PRESET_STOPBAND_TARGET_DB,
                stopband_from,
                latency_samples,
                preset: named.preset,
            },
        )
        .with_prepared(cfg, &prepared));
    };

    // The kernel as the engine prepares it at this very ratio (the source
    // rate here need not be one validation saw): the length, workspace
    // and ratio rules, and the safety gate.
    let cx = crate::upsampling::design::BuildContext {
        source_rate,
        ratio: rate_ratio,
        channels: 1,
        max_block: 1024,
        pipelines: RATIONAL_SWAP_PIPELINES,
        output: audivane_protocol::OutputConfig::default(),
        workspace: crate::upsampling::design::budget::design_workspace(),
    };
    let prepared =
        crate::upsampling::design::upsampler::prepare(&named, &cx).map_err(|e| e.to_string())?;
    let kernel = prepared
        .kernel
        .clone()
        .ok_or_else(|| "the design was not prepared".to_string())?;
    // The resolved design (an automatic length is cached): its metadata
    // and the offline partition block.
    let design =
        UpsamplerDesign::try_from_config(&manual, ratio as usize).map_err(|e| e.to_string())?;
    let block_in = measurement_block(design.taps, ratio as usize);
    let mut up =
        Upsampler::from_kernel_with_block(&kernel.taps, ratio as usize, kernel.delay, 1, block_in);
    let block_latency = up.block_latency_out_frames();
    // The live engine's block, not the offline one: what
    // `Upsampler::from_kernel` with `max_block` delays.
    let latency_samples = crate::upsampling::design::budget::engine_block(max_block)
        * ratio as usize
        + (up.latency_out_frames() - block_latency);

    // The response is the kernel tail (`taps` output frames) shifted by the
    // upsampler's block latency. Anything after that is exactly zero, so there
    // is no need to push a fixed multiple of the kernel through.
    let kernel_taps = up.kernel_taps();
    let impulse_len = kernel_taps
        .checked_add(block_latency)
        .ok_or_else(|| format!("{kernel_taps} taps is too large"))?;
    let (output, output_len, n_fft) =
        clock_impulse(&mut up, ratio as usize, block_in, impulse_len)?;
    // Free the partitioned convolver before the response FFT: that is where
    // most of the remaining peak memory would otherwise overlap.
    drop(up);

    let target_atten_db = kaiser_attenuation_db(design.kaiser_beta).clamp(40.0, 230.0);
    Ok(analyze_measured_impulse(
        output,
        output_len,
        n_fft,
        MeasuredMeta {
            source_rate,
            output_rate,
            ratio,
            taps_override: Some(kernel_taps),
            phase: design.phase,
            filter_window: design.window,
            effective_cutoff: design.cutoff,
            effective_kaiser_beta: design.kaiser_beta,
            target_atten_db,
            stopband_from: None,
            latency_samples,
            preset: None,
        },
    )
    .with_prepared(cfg, &prepared))
}

/// An impulse response as [`clock_impulse`] returns it, and the latency.
type KernelImpulse = (Vec<f64>, usize, usize, usize);

/// The impulse response the engine's runtime for `p` gives in `cx`, as
/// [`clock_impulse`] returns it, with its latency, when `p` is a kernel
/// run by [`Upsampler::from_kernel`] (an integer ratio, no bridge): the
/// kernel itself after the block latency, so nothing is built or clocked
/// (the clocked impulse is the same up to the convolution's FFT rounding).
/// `None` for the other runtimes.
fn kernel_impulse(
    p: &crate::upsampling::design::Prepared,
    cx: &crate::upsampling::design::BuildContext,
) -> Option<Result<KernelImpulse, String>> {
    let (crate::upsampling::design::FilterDesign::Kernel(_), Some(k), Some(ratio)) =
        (&p.design, &p.kernel, p.ratio.as_integer())
    else {
        return None;
    };
    if p.plan.bridge.is_some() || ratio < 2 || cx.channels == 0 {
        return None;
    }
    let ratio = ratio as usize;
    // `Upsampler::from_kernel`'s block latency and impulse span.
    let block_latency = crate::upsampling::design::budget::engine_block(cx.max_block) * ratio;
    let latency_samples = block_latency + k.delay;
    let impulse_len = (block_latency + k.taps.len()).max(1);
    Some((|| {
        let total_in = impulse_len.div_ceil(ratio).max(1);
        let output_len = total_in
            .checked_mul(ratio)
            .ok_or_else(|| format!("{total_in} output frames is too large"))?;
        let n_fft = response_fft_len(impulse_len)?;
        let mut output = vec![0.0; output_len];
        output[block_latency..block_latency + k.taps.len()].copy_from_slice(&k.taps);
        Ok((output, output_len, n_fft, latency_samples))
    })())
}

fn clock_impulse(
    rt: &mut dyn crate::upsampling::presets::UpsamplerRuntime,
    ratio: usize,
    block_in: usize,
    impulse_len: usize,
) -> Result<(Vec<f64>, usize, usize), String> {
    let total_in = impulse_len.div_ceil(ratio).max(1);
    let output_len = total_in
        .checked_mul(ratio)
        .ok_or_else(|| format!("{total_in} output frames is too large"))?;
    let n_fft = response_fft_len(impulse_len)?;

    let mut input = vec![0.0; total_in];
    input[0] = 1.0;
    let mut output = vec![0.0; output_len];
    let mut block_out = vec![0.0; block_in * ratio];
    let mut offset = 0;
    while offset < total_in {
        let take = (total_in - offset).min(block_in);
        let out_len = take * ratio;
        rt.process(
            &[&input[offset..offset + take]],
            &mut [&mut block_out[..out_len]],
        );
        output[offset * ratio..(offset + take) * ratio].copy_from_slice(&block_out[..out_len]);
        offset += take;
    }
    Ok((output, output_len, n_fft))
}

struct MeasuredMeta {
    source_rate: u32,
    output_rate: u32,
    ratio: u32,
    taps_override: Option<usize>,
    phase: FilterPhase,
    filter_window: WindowKind,
    effective_cutoff: f64,
    effective_kaiser_beta: f64,
    target_atten_db: f64,
    /// A stopband start in Hz the design itself fixes (a block FFT's image
    /// band); otherwise it is derived from `target_atten_db`.
    stopband_from: Option<f64>,
    latency_samples: usize,
    preset: Option<FilterPreset>,
}

fn analyze_measured_impulse(
    mut output: Vec<f64>,
    output_len: usize,
    n_fft: usize,
    meta: MeasuredMeta,
) -> MeasuredUpsampler {
    let nyquist_in = f64::from(meta.source_rate) / 2.0;
    let nyquist_out = f64::from(meta.output_rate) / 2.0;

    // The first of several equal peaks (`max_by` would pick the last), so a
    // flat hold kernel is plotted from its first sample.
    let peak_index = output
        .iter()
        .enumerate()
        .fold((0usize, f64::NEG_INFINITY), |(bi, bv), (i, v)| {
            if v.abs() > bv { (i, v.abs()) } else { (bi, bv) }
        })
        .0;
    let mut impulse_start = peak_index.saturating_sub(128);
    let mut impulse_end = (impulse_start + 256).min(output.len());
    if impulse_end - impulse_start < 256 {
        impulse_start = impulse_end.saturating_sub(256);
    }
    // Refresh the end in case the window moved back.
    impulse_end = (impulse_start + 256).min(output.len());
    let impulse = output[impulse_start..impulse_end].to_vec();
    let impulse_peak = peak_index - impulse_start;
    let sample_leak_db = {
        let top = output[peak_index].abs();
        let r = meta.ratio as usize;
        let mut leak = 0.0_f64;
        let mut i = peak_index % r;
        while i < output.len() {
            if i != peak_index {
                leak = leak.max(output[i].abs());
            }
            i += r;
        }
        if top > 0.0 {
            lin_to_db_floor(leak / top)
        } else {
            0.0
        }
    };

    // One forward plan and its buffers serve the response FFT here and the
    // stopband bound's FFTs after it (planning a long transform is about
    // as slow as running it).
    let plan = realfft::RealFftPlanner::<f64>::new().plan_fft_forward(n_fft);
    let mut time = vec![0.0; n_fft];
    let mut spec = plan.make_output_vec();
    let mut scratch = plan.make_scratch_vec();
    // Zero-padded to `n_fft`; rounding the input to a whole number of output
    // frames can add a few trailing zeros, so clip to the transform length.
    let used = output_len.min(n_fft);
    time[..used].copy_from_slice(&output[..used]);
    plan.process_with_scratch(&mut time, &mut spec, &mut scratch)
        .expect("response FFT");
    // The kernel sums to the ratio (zero-stuffing divides the spectrum by the
    // ratio), so passband gain is unity after this normalisation.
    let gain = meta.ratio as f64;
    let inv_ratio = 1.0 / gain;
    let mag: Vec<f64> = spec.iter().map(|c| c.norm() * inv_ratio).collect();
    // Record bins where the phase of a linear-phase centered spectrum flips
    // (>= 60 deg) in the transition/stopband: a zero crossing can fall between
    // two FFT samples that are both above a deep threshold.
    let rot = Complex64::from_polar(1.0, -2.0 * PI * peak_index as f64 / n_fft as f64);
    let max_bin = n_fft / 2;
    let bin_hz = f64::from(meta.output_rate) / n_fft as f64;
    let mut phase_flip = vec![0u64; max_bin.div_ceil(64)];
    if meta.phase == FilterPhase::Linear {
        for k in 0..max_bin {
            if mag[k] < 0.5 && mag[k + 1] < 0.5 {
                let prod = spec[k] * spec[k + 1].conj() * rot;
                let cos_thresh = 0.5 * spec[k].norm() * spec[k + 1].norm();
                if prod.re <= cos_thresh {
                    phase_flip[k >> 6] |= 1u64 << (k & 63);
                }
            }
        }
    }
    let taylor_fft = TaylorFft {
        plan,
        time,
        spec,
        scratch,
    };

    // Keep only the non-zero part of the impulse for direct evaluation.
    let first = output[..used].iter().position(|&x| x != 0.0).unwrap_or(0);
    let last = output[..used]
        .iter()
        .rposition(|&x| x != 0.0)
        .map_or(first, |i| i + 1);
    output.truncate(last);
    output.drain(..first);
    output.shrink_to_fit();
    let kept = output;
    let taps = meta.taps_override.unwrap_or(kept.len());

    // The FFT grid is at or below 0.5 samples per impulse length, so linear
    // interpolation between bins resolves the stats grid below.
    let magnitude_at = |f: f64| -> f64 {
        let x = (f / f64::from(meta.output_rate) * n_fft as f64).clamp(0.0, max_bin as f64);
        let k = x.floor() as usize;
        let frac = x - k as f64;
        let k2 = (k + 1).min(max_bin);
        mag[k] * (1.0 - frac) + mag[k2] * frac
    };

    // Stats on a dense linear grid so the transition is resolved well.
    const STAT_POINTS: usize = 16_384;
    let stat_freq = |i: usize| -> f64 {
        if i == 0 {
            0.0
        } else {
            nyquist_out * (i as f64) / (STAT_POINTS as f64)
        }
    };
    let stat_mag: Vec<f64> = (0..=STAT_POINTS)
        .map(|i| magnitude_at(stat_freq(i)))
        .collect();
    let stat_db = |i: usize| -> f64 { crate::math::db::lin_to_db(stat_mag[i].max(1.0e-30)) };

    let passband_last = ((0.9 * nyquist_in / nyquist_out) * STAT_POINTS as f64) as usize;
    let (mut min_db, mut max_db) = (f64::INFINITY, f64::NEG_INFINITY);
    for i in 1..=passband_last.min(STAT_POINTS) {
        let db = stat_db(i);
        min_db = min_db.min(db);
        max_db = max_db.max(db);
    }
    let passband_ripple_db = if min_db.is_finite() {
        max_db - min_db
    } else {
        0.0
    };

    // Contract K: the stopband starts above the source Nyquist. The transition
    // band is still descending there, so start at the first frequency after
    // which the response never rises above the design's own target
    // attenuation (Kaiser beta -> stopband attenuation), unless the design
    // fixes its own start (a block FFT's image band, above its passband's own
    // edge). The reported attenuation is then the worst level from that
    // frequency to the output Nyquist, i.e. all points at or after it stay at
    // or below -attenuation. Both come from certified bounds on the continuous
    // response, not from grid samples (see `stopband_summary`).
    let rate = f64::from(meta.output_rate);
    let start = match meta.stopband_from {
        Some(hz) => StopbandStart::At {
            hz,
            target_db: meta.target_atten_db,
        },
        None => StopbandStart::Target(meta.target_atten_db),
    };
    let dft = DirectDft::new(&kept);
    let summary = stopband_summary(&dft, taylor_fft, rate, gain, &mag, nyquist_in, start);
    let stopband_start_hz = summary.start_hz;

    // The plotted points, evaluated directly from the impulse.
    let freqs_hz = response_freqs(meta.source_rate, u64::from(meta.output_rate));
    let magnitude_db: Vec<f64> = dft
        .magnitudes(rate, &freqs_hz)
        .into_iter()
        .map(|m| crate::math::db::lin_to_db((m / gain).max(1.0e-30)))
        .collect();
    // The plotted points are exact values, so they never exceed the bound;
    // include them anyway so the summary can never contradict the plot.
    let worst_plotted = freqs_hz
        .iter()
        .zip(&magnitude_db)
        .filter(|(f, _)| **f >= stopband_start_hz)
        .map(|(_, db)| *db)
        .fold(f64::NEG_INFINITY, f64::max);
    let stopband_atten_db = (-summary.peak_db.max(worst_plotted)).max(0.0);

    // Threshold crossings: adaptive bracketing from the FFT grid (with phase
    // flip and local-dip detection so intervening ripple troughs and narrow
    // nulls are subdivided with direct evaluation), followed by batched
    // bisection on the direct evaluation.
    let active_levels: Vec<f64> = RESPONSE_CROSSING_LEVELS_DB
        .iter()
        .copied()
        // The -0.1 and -3 dB points are always reported: a shallow
        // stopband (e.g. a block FFT preset judged against the fixed preset
        // target) must not hide them.
        .filter(|&level| {
            level == -0.1
                || level == -3.0
                || level >= -(stopband_atten_db - CROSSING_STOPBAND_MARGIN_DB)
        })
        .collect();
    let crossings =
        find_earliest_crossings(&dft, rate, gain, &mag, &phase_flip, bin_hz, &active_levels);
    drop(mag);
    drop(phase_flip);
    let crossing_at = |level: f64| {
        crossings
            .iter()
            .find(|c| c.level_db == level)
            .map_or(0.0, |c| c.freq_hz)
    };
    let minus_0_1_db_hz = crossing_at(-0.1);
    let minus_3_db_hz = crossing_at(-3.0);

    MeasuredUpsampler {
        response: UpsamplerResponse {
            source_rate: meta.source_rate,
            output_rate: meta.output_rate,
            ratio: meta.ratio,
            rate_ratio: RateRatio::integer(meta.ratio),
            taps,
            phase: meta.phase,
            filter_window: meta.filter_window,
            effective_cutoff: meta.effective_cutoff,
            effective_kaiser_beta: meta.effective_kaiser_beta,
            sample_leak_db,
            freqs_hz,
            magnitude_db,
            impulse,
            impulse_peak,
            passband_ripple_db,
            minus_0_1_db_hz,
            minus_3_db_hz,
            stopband_start_hz,
            stopband_atten_db,
            latency_samples: meta.latency_samples,
            crossings,
            window: None,
            preset: meta.preset,
            design: None,
            plan: None,
            stage: None,
            device_landings: Vec::new(),
        },
        impulse: kept,
        gain,
        impulse_rate: u64::from(meta.output_rate),
        factored: None,
        plan: None,
    }
}

/// [`measure_upsampler`] for a rational ratio: the response of the kernel on
/// the intermediate grid (rate `source x up`), which every output phase
/// samples. The band edge is the lower Nyquist; the stopband runs to the
/// grid's Nyquist, because everything there is folded into the output band
/// by the decimation. The latency is the kernel delay in output frames.
fn measure_rational(
    cfg: &UpsamplerConfig,
    source_rate: u32,
    ratio: RateRatio,
    max_block: usize,
    pipelines: usize,
) -> Result<MeasuredUpsampler, String> {
    let output_rate = ratio
        .output_rate(source_rate)
        .ok_or_else(|| format!("{source_rate} Hz x {ratio} is not a whole output rate"))?;
    let grid_rate = source_rate
        .checked_mul(ratio.up)
        .ok_or_else(|| format!("the {ratio} grid rate from {source_rate} Hz overflows"))?;
    let band_rate = source_rate.min(output_rate);
    let up = ratio.up;

    struct Built {
        kernel: Vec<f64>,
        delay: f64,
        phase: FilterPhase,
        window: WindowKind,
        cutoff: f64,
        beta: f64,
        target_db: f64,
        taps: Option<usize>,
    }
    let named = crate::upsampling::design::Named::of(cfg).map_err(|e| e.to_string())?;
    let standard_manual = if named.preset.is_none()
        && let crate::upsampling::design::FilterDesign::Kernel(k) = &named.design
        && k.numerics.path == crate::upsampling::design::ArithmeticPath::Standard
    {
        crate::upsampling::design::paths::standard::legacy_config(k, source_rate).ok()
    } else {
        None
    };
    let cx = crate::upsampling::design::BuildContext {
        source_rate,
        ratio,
        channels: 2,
        max_block,
        pipelines,
        output: audivane_protocol::OutputConfig::default(),
        workspace: crate::upsampling::design::budget::design_workspace(),
    };
    let prepared =
        crate::upsampling::design::upsampler::prepare(&named, &cx).map_err(|e| e.to_string())?;
    if let Some(bridge) = prepared.plan.bridge {
        return measure_staged(cfg, prepared, bridge, output_rate, &cx);
    }
    let b = if let Some(manual) = standard_manual {
        let k = prepared
            .kernel
            .clone()
            .ok_or_else(|| "the design was not prepared".to_string())?;
        let design = UpsamplerDesign::try_for_ratio(&manual, ratio).map_err(|e| e.to_string())?;
        let (kernel, delay) = (k.taps, k.delay_exact);
        let taps = kernel.len();
        Built {
            kernel,
            delay,
            phase: design.phase,
            window: design.window,
            cutoff: design.cutoff,
            beta: design.kaiser_beta,
            target_db: kaiser_attenuation_db(design.kaiser_beta).clamp(40.0, 230.0),
            taps: Some(taps),
        }
    } else {
        let phase = named.design.filter_phase();
        let k = prepared
            .kernel
            .clone()
            .ok_or_else(|| "the design has no single kernel".to_string())?;
        Built {
            kernel: k.taps,
            delay: k.delay as f64,
            phase,
            window: WindowKind::default(),
            cutoff: 1.0,
            beta: 0.0,
            target_db: PRESET_STOPBAND_TARGET_DB,
            taps: None,
        }
    };
    let len = b.kernel.len().max(1);
    let n_fft = response_fft_len(len)?;
    let mut m = analyze_measured_impulse(
        b.kernel,
        len,
        n_fft,
        MeasuredMeta {
            source_rate: band_rate,
            output_rate: grid_rate,
            ratio: up,
            taps_override: b.taps,
            phase: b.phase,
            filter_window: b.window,
            effective_cutoff: b.cutoff,
            effective_kaiser_beta: b.beta,
            target_atten_db: b.target_db,
            stopband_from: None,
            latency_samples: (b.delay / f64::from(ratio.down) + 0.5).floor() as usize,
            preset: named.preset,
        },
    );
    m.response.source_rate = source_rate;
    m.response.output_rate = output_rate;
    m.response.ratio = 0;
    m.response.rate_ratio = ratio;
    if up == 1 {
        // Decimation: the output keeps no input instants, so a leak at them
        // means nothing.
        m.response.sample_leak_db = 0.0;
    }
    Ok(m.with_prepared(cfg, &prepared))
}

/// The external-grid FIR is the stride-L expansion of the primary convolved
/// with the bridge, retaining only every Gth coefficient.
#[derive(Clone, Debug)]
struct Factored {
    primary: Vec<f64>,
    bridge: Vec<f64>,
    geometry: crate::upsampling::design::fractional::Bridge,
    grid_rate: u64,
    decimation: u64,
}

impl Factored {
    fn complex(&self, freqs: &[f64]) -> Vec<Complex64> {
        let fi = f64::from(self.geometry.intermediate_rate);
        let l = self.geometry.ratio.up as usize;
        let g = self.decimation as usize;
        let f0 = self.grid_rate as f64;
        let mut result = vec![Complex64::default(); freqs.len()];
        // Group factors by residue before evaluating the same coherent
        // sum. In primary residue i, only bridge residue -i*L survives
        // decimation. Each FIR's taps are visited once per frequency.
        for i in 0..g {
            let k = (g - (i * l) % g) % g;
            let primary: Vec<_> = self.primary.iter().skip(i).step_by(g).copied().collect();
            let bridge: Vec<_> = self.bridge.iter().skip(k).step_by(g).copied().collect();
            if primary.is_empty() || bridge.is_empty() {
                continue;
            }
            let primary = dft_complex(&primary, fi / g as f64, freqs);
            let bridge = dft_complex(&bridge, f0, freqs);
            let shift = ((i * l + k) / g) as f64;
            for (((out, p), b), &f) in result.iter_mut().zip(primary).zip(bridge).zip(freqs) {
                let rot = Complex64::from_polar(1.0, -2.0 * PI * (f / f0) * shift);
                *out += p * b * rot;
            }
        }
        result
    }

    fn coefficient(&self, external_index: u64) -> f64 {
        let index = external_index * self.decimation;
        let l = u64::from(self.geometry.ratio.up);
        let first = index
            .saturating_sub(self.bridge.len() as u64 - 1)
            .div_ceil(l);
        let last = (index / l).min(self.primary.len() as u64 - 1);
        (first..=last)
            .map(|i| self.primary[i as usize] * self.bridge[(index - i * l) as usize])
            .sum()
    }

    fn len(&self) -> u64 {
        ((self.primary.len() as u64 - 1) * u64::from(self.geometry.ratio.up)
            + self.bridge.len() as u64
            - 1)
            / self.decimation
            + 1
    }

    /// Scan the principal bands on the primary FFT grid. Away from them the
    /// sparse grid tracks the bridge's image floor. Point and zoom
    /// evaluations use the exact factorization.
    fn scan(&self, pass: f64, stop: f64, gain: f64) -> (f64, f64) {
        let (error, peak, _) = self.scan_bands(pass, stop, gain, None, &[]);
        (error, peak)
    }

    /// Measure the bands, optionally finding the last threshold crossing
    /// of the composed FIR above the lower Nyquist.
    fn scan_bands(
        &self,
        pass: f64,
        mut stop: f64,
        gain: f64,
        stop_target: Option<f64>,
        plotted: &[(f64, f64)],
    ) -> (f64, f64, f64) {
        let fi = f64::from(self.geometry.intermediate_rate);
        let fg = fi * f64::from(self.geometry.ratio.up);
        let p = NativeSpectrum::new(&self.primary, fi);
        let b = NativeSpectrum::new(&self.bridge, fg);
        let nyquist = self.grid_rate as f64 / 2.0;
        let amplitude = |f: f64| {
            let mut result = Complex64::default();
            for a in 0..self.decimation {
                let f = f + (a * self.grid_rate) as f64;
                result += p.at(f) * b.at(f);
            }
            result.norm() / (self.decimation as f64 * gain)
        };
        let bin_hz = fi / p.len as f64;
        let last = fi.min(nyquist);
        let frequencies = || {
            (0..=(last / bin_hz) as usize)
                .map(|i| i as f64 * bin_hz)
                .chain(
                    (1..=4096)
                        .filter(|_| last < nyquist)
                        .map(|i| last + (nyquist - last) * f64::from(i) / 4096.0),
                )
        };
        let mut refined_peak = None;
        if let Some(target) = stop_target {
            // Start at the last exact plot point above the target, when one
            // exists. A later lobe may fall between the plotted points.
            let from = plotted
                .iter()
                .rfind(|&&(f, db)| f >= stop && db > lin_to_db_floor(target))
                .map_or(stop, |&(f, _)| f);
            let edges: Vec<_> = std::iter::once(from)
                .chain(frequencies().filter(|&f| f > from && f < nyquist))
                .chain(std::iter::once(nyquist))
                .collect();
            if let Some((start, peak)) = self.refine_stopband(&edges, amplitude, gain, target) {
                stop = start;
                refined_peak = Some(peak);
            }
        }

        let mut pass_error = (amplitude(pass) - 1.0).abs();
        let mut stop_peak = refined_peak.unwrap_or_else(|| amplitude(stop));
        for f in frequencies() {
            if f <= pass {
                pass_error = pass_error.max((amplitude(f) - 1.0).abs());
            }
            if refined_peak.is_none() && f >= stop {
                stop_peak = stop_peak.max(amplitude(f));
            }
        }
        (pass_error.max(stop_peak), stop_peak, stop)
    }

    /// The native FFT products are a search guide. Interpolation can
    /// depress a sidelobe's peak, so check intervals within 6 dB of the
    /// target on the exact composition before trusting a crossing.
    fn refine_stopband(
        &self,
        edges: &[f64],
        amplitude: impl Fn(f64) -> f64,
        gain: f64,
        target: f64,
    ) -> Option<(f64, f64)> {
        let exact = |f| self.complex(&[f])[0].norm() / gain;
        let nyquist = *edges.last()?;
        let mut peak = exact(nyquist);
        if peak > target {
            return None;
        }
        let scout_peak = edges.iter().map(|&f| amplitude(f)).fold(0.0, f64::max);
        let candidate_level = target.min(scout_peak) * 0.5;
        let from = edges[0];
        let from_level = exact(from);
        let mut candidates = edges.windows(2).rev().filter(|span| {
            let [lo, hi] = [span[0], span[1]];
            (lo == from && from_level > target)
                || amplitude(lo)
                    .max(amplitude(hi))
                    .max(amplitude((lo + hi) * 0.5))
                    >= candidate_level
        });
        let mut hi = nyquist;
        loop {
            // Batch nearby candidate intervals to share the exact DFT work.
            let points: Vec<_> = candidates
                .by_ref()
                .take(32)
                .flat_map(|span| {
                    let [lo, hi] = [span[0], span[1]];
                    (0..=8)
                        .rev()
                        .map(move |i| lo + (hi - lo) * f64::from(i) / 8.0)
                })
                .collect();
            if points.is_empty() {
                return Some((from, peak.max(from_level)));
            }
            let values = self.complex(&points);
            for (f, v) in points.into_iter().zip(values) {
                let level = v.norm() / gain;
                if level > target {
                    let mut lo = f;
                    while hi - lo > 0.001 {
                        let middle = (hi + lo) * 0.5;
                        if exact(middle) <= target {
                            hi = middle;
                        } else {
                            lo = middle;
                        }
                    }
                    return Some((hi, peak.max(exact(hi))));
                }
                peak = peak.max(level);
                hi = f;
            }
        }
    }
}

/// A native-grid FFT with the impulse centred before interpolation.
struct NativeSpectrum {
    bins: Vec<Complex64>,
    len: usize,
    centre: usize,
    rate: f64,
}

impl NativeSpectrum {
    fn new(h: &[f64], rate: f64) -> Self {
        let len = response_fft_len(h.len()).expect("bounded prepared kernel");
        let centre = h.len() / 2;
        let mut fft = RealFftPair::new(len);
        let mut x = vec![0.0; len];
        x[..h.len() - centre].copy_from_slice(&h[centre..]);
        x[len - centre..].copy_from_slice(&h[..centre]);
        let mut bins = vec![Complex64::default(); fft.spec_len()];
        fft.forward_padded_complex(&x, &mut bins);
        Self {
            bins,
            len,
            centre,
            rate,
        }
    }

    fn at(&self, f: f64) -> Complex64 {
        let cycles = (f / self.rate).rem_euclid(1.0);
        let negative = cycles > 0.5;
        let fraction = if negative { 1.0 - cycles } else { cycles };
        let at = fraction * self.len as f64;
        let k = at as usize;
        let t = at - k as f64;
        let upper = (k + 1).min(self.bins.len() - 1);
        let v = self.bins[k] * (1.0 - t) + self.bins[upper] * t;
        let v = if negative { v.conj() } else { v };
        v * Complex64::from_polar(1.0, -2.0 * PI * (cycles * self.centre as f64).fract())
    }
}

fn measure_staged(
    cfg: &UpsamplerConfig,
    mut prepared: crate::upsampling::design::Prepared,
    geometry: crate::upsampling::design::fractional::Bridge,
    output_rate: u32,
    cx: &crate::upsampling::design::BuildContext,
) -> Result<MeasuredUpsampler, String> {
    let source_rate = prepared.source_rate;
    let delay_fifo =
        crate::upsampling::design::budget::engine_block(cx.max_block) * geometry.rung as usize;
    let ratio = prepared.ratio;
    let kernel = prepared.kernel.take().ok_or("missing primary kernel")?;
    let bridge = prepared
        .bridge_taps
        .take()
        .ok_or("missing fractional bridge")?;
    let grid_rate = u64::from(source_rate) * u64::from(ratio.up);
    let decimation =
        u64::from(geometry.intermediate_rate) * u64::from(geometry.ratio.up) / grid_rate;
    let factored = Factored {
        primary: kernel.taps,
        bridge,
        geometry,
        grid_rate,
        decimation,
    };
    let gain = factored.complex(&[0.0])[0].norm();
    let primary_delay = kernel.delay_exact + geometry.delay as f64;
    let peak = (primary_delay * f64::from(geometry.ratio.up) / decimation as f64).round() as u64;
    let search = u64::from(geometry.ratio.up).div_ceil(decimation) * 2 + 128;
    let peak = (peak.saturating_sub(search)..=(peak + search).min(factored.len() - 1))
        .max_by(|&a, &b| {
            factored
                .coefficient(a)
                .abs()
                .total_cmp(&factored.coefficient(b).abs())
        })
        .unwrap_or(peak);
    let start = peak
        .saturating_sub(128)
        .min(factored.len().saturating_sub(256));
    let impulse = (start..(start + 256).min(factored.len()))
        .map(|n| factored.coefficient(n))
        .collect::<Vec<_>>();
    let input_stride = u64::from(ratio.up);
    let peak_mag = factored.coefficient(peak).abs();
    let leakiest = (peak % input_stride..factored.len())
        .step_by(ratio.up as usize)
        .filter(|&n| n != peak)
        .map(|n| factored.coefficient(n).abs())
        .fold(0.0, f64::max);
    let cutoff_rate = source_rate.min(output_rate);
    let nyquist = f64::from(cutoff_rate) * 0.5;
    let freqs_hz = response_freqs(cutoff_rate, grid_rate);
    let magnitude_db: Vec<_> = factored
        .complex(&freqs_hz)
        .iter()
        .map(|v| lin_to_db_floor(v.norm() / gain))
        .collect();
    let mut brackets: Vec<_> = RESPONSE_CROSSING_LEVELS_DB
        .iter()
        .filter_map(|&level| {
            let i = magnitude_db.iter().position(|&v| v <= level)?;
            Some((level, freqs_hz[i.saturating_sub(1)], freqs_hz[i]))
        })
        .collect();
    while brackets.iter().any(|&(_, lo, hi)| hi - lo > 0.001) {
        let points: Vec<_> = brackets
            .iter()
            .map(|&(_, lo, hi)| (lo + hi) * 0.5)
            .collect();
        let values = factored.complex(&points);
        for (((level, lo, hi), f), value) in brackets.iter_mut().zip(points).zip(values) {
            if lin_to_db_floor(value.norm() / gain) <= *level {
                *hi = f;
            } else {
                *lo = f;
            }
        }
    }
    let crossings: Vec<_> = brackets
        .into_iter()
        .map(
            |(level_db, _, freq_hz)| audivane_protocol::ipc::ResponseCrossing { level_db, freq_hz },
        )
        .collect();
    let crossing_at = |level| {
        crossings
            .iter()
            .find(|c| c.level_db == level)
            .map_or(0.0, |c| c.freq_hz)
    };
    let (minimum, maximum) = freqs_hz
        .iter()
        .zip(&magnitude_db)
        .take_while(|(f, _)| **f <= 0.9 * nyquist)
        .fold((0.0_f64, 0.0_f64), |(lo, hi), (_, &v)| {
            (lo.min(v), hi.max(v))
        });
    let band = crate::upsampling::design::band_of(&prepared.design);
    let preset = crate::upsampling::design::Named::of(cfg)
        .map_err(|e| e.to_string())?
        .preset;
    let stop = band.map_or(nyquist, |b| b.stopband_start * nyquist);
    let stop_target = (band.is_none() && preset.is_some())
        .then(|| crate::math::db::db_to_lin(-PRESET_STOPBAND_TARGET_DB));
    let plotted: Vec<_> = freqs_hz
        .iter()
        .copied()
        .zip(magnitude_db.iter().copied())
        .collect();
    let (_, stop_peak, stopband_start_hz) =
        factored.scan_bands(0.0, stop, gain, stop_target, &plotted);
    let worst_plotted = plotted
        .iter()
        .filter(|&&(f, _)| f >= stopband_start_hz)
        .map(|&(_, db)| db)
        .fold(f64::NEG_INFINITY, f64::max);
    let latency = (delay_fifo as f64 + primary_delay) * geometry.ratio.as_f64();
    let standard_meta = if let crate::upsampling::design::FilterDesign::Kernel(k) = &prepared.design
        && k.numerics.path == crate::upsampling::design::ArithmeticPath::Standard
    {
        use crate::upsampling::design::paths::standard;
        let grid = crate::upsampling::design::Grid::primary(source_rate, ratio, geometry.rung);
        let cx = crate::upsampling::design::BuildContext {
            ratio: grid.ratio,
            ..*cx
        };
        let design = standard::combos::twin(k);
        let (r, _) =
            standard::primary_recipe(&design, &cx, &grid, true).map_err(|e| e.to_string())?;
        Some((
            r.window,
            r.cutoff * grid.reference_ratio() / grid.up as f64,
            r.kaiser_beta,
        ))
    } else {
        None
    };
    let (filter_window, effective_cutoff, effective_kaiser_beta) =
        standard_meta.unwrap_or((WindowKind::default(), 1.0, 0.0));
    let response = UpsamplerResponse {
        source_rate,
        output_rate,
        ratio: 0,
        rate_ratio: ratio,
        taps: factored.primary.len(),
        phase: prepared.design.filter_phase(),
        filter_window,
        effective_cutoff,
        effective_kaiser_beta,
        sample_leak_db: if ratio.up == 1 || peak_mag == 0.0 {
            0.0
        } else {
            lin_to_db_floor(leakiest / peak_mag)
        },
        freqs_hz,
        magnitude_db,
        impulse,
        impulse_peak: (peak - start) as usize,
        passband_ripple_db: maximum - minimum,
        minus_0_1_db_hz: crossing_at(-0.1),
        minus_3_db_hz: crossing_at(-3.0),
        stopband_start_hz,
        stopband_atten_db: (-lin_to_db_floor(stop_peak).max(worst_plotted)).max(0.0),
        latency_samples: latency.round() as usize,
        crossings,
        window: None,
        preset,
        design: None,
        plan: None,
        stage: None,
        device_landings: Vec::new(),
    };
    Ok(MeasuredUpsampler {
        response,
        impulse: Vec::new(),
        gain,
        impulse_rate: grid_rate,
        factored: Some(factored),
        plan: None,
    }
    .with_prepared(cfg, &prepared))
}

#[cfg(test)]
mod factored_tests {
    use super::*;
    use crate::upsampling::design::fractional::{Bridge, Staged};
    use crate::upsampling::presets::UpsamplerRuntime;

    #[test]
    fn factored_grid_agrees_with_expanded_fir_and_dac_phases() {
        for (fs, fo, rung) in [
            (96_000, 44_100, 16),
            (44_100, 48_000, 4),
            (192_000, 48_000, 4),
        ] {
            let outer = RateRatio::from_rates(fs, fo);
            let geometry = Bridge::new(fs, outer, rung).unwrap();
            let bridge = geometry.kernel();
            let primary = vec![0.125, 0.5, 1.0, 0.75, -0.125, 0.0625];
            let l = geometry.ratio.up as usize;
            let m = geometry.ratio.down as usize;
            let grid_rate = u64::from(fs) * u64::from(outer.up);
            let g = (u64::from(geometry.intermediate_rate) * l as u64 / grid_rate) as usize;
            let mut expanded = vec![0.0; (primary.len() - 1) * l + bridge.len()];
            for (j, &p) in primary.iter().enumerate() {
                for (k, &b) in bridge.iter().enumerate() {
                    expanded[j * l + k] += p * b;
                }
            }
            let fir: Vec<_> = expanded.into_iter().step_by(g).collect();
            let f = Factored {
                primary: primary.clone(),
                bridge: bridge.clone(),
                geometry,
                grid_rate,
                decimation: g as u64,
            };
            assert_eq!(f.len(), fir.len() as u64);
            for (n, &value) in fir.iter().enumerate() {
                assert_eq!(f.coefficient(n as u64), value);
            }
            let freqs = [0.0, 2000.0, 22050.0, 59000.0, grid_rate as f64 / 2.0];
            for (observed, expected) in
                f.complex(&freqs)
                    .iter()
                    .zip(dft_complex(&fir, grid_rate as f64, &freqs))
            {
                assert!(
                    (*observed - expected).norm() < 5e-12,
                    "{fs} to {fo}: {observed} vs {expected}"
                );
            }

            let max_block = 32;
            let up = Upsampler::from_kernel(&primary, rung as usize, 2, 1, max_block);
            let fifo = up.block_latency_out_frames();
            let mut runtime = Staged::new(outer, geometry, up, 2.5, &bridge, 1, max_block);
            for pos in [0, 1, 9, 17] {
                runtime.reset_to(pos);
                let mut impulse = [0.0; 32];
                impulse[0] = 1.0;
                let first = outer.frames_out_total(pos) as usize;
                let mut written = 0;
                for _ in 0..5 {
                    let mut out = vec![0.0; runtime.output_frames(impulse.len())];
                    runtime.process(&[&impulse], &mut [&mut out]);
                    impulse[0] = 0.0;
                    for (j, &sample) in out.iter().enumerate() {
                        let grid = (first + written + j) * m;
                        let start = (pos as usize * rung as usize + fifo) * l;
                        let expected = grid
                            .checked_sub(start)
                            .and_then(|n| fir.get(n / g))
                            .copied()
                            .unwrap_or(0.0);
                        assert!(
                            (sample - expected).abs() < 2e-13,
                            "{fs} to {fo}, phase {pos}: {sample} vs {expected}"
                        );
                    }
                    written += out.len();
                }
            }
        }
    }
}

#[cfg(test)]
mod kernel_impulse_tests {
    use super::*;

    /// A kernel design's impulse taken from its taps matches the runtime's
    /// clocked impulse: the same latency, length and FFT size, and the same
    /// samples up to the convolution's rounding.
    #[test]
    fn kernel_taps_match_the_clocked_runtime() {
        for (preset, rate, target, max_block) in [
            ("kaiser_steep", 44_100, 176_400, 1024),
            ("kaiser_steep_mp", 48_000, 192_000, 512),
        ] {
            let cfg = UpsamplerConfig {
                target: audivane_protocol::RateTarget::Rate(target),
                preset: Some(preset.into()),
                design: None,
            };
            let named = crate::upsampling::design::Named::of(&cfg).unwrap();
            let ratio = resolve_rate_ratio(cfg.target, rate);
            let cx = crate::upsampling::design::BuildContext {
                source_rate: rate,
                ratio,
                channels: 1,
                max_block,
                pipelines: RATIONAL_SWAP_PIPELINES,
                output: audivane_protocol::OutputConfig::default(),
                workspace: crate::upsampling::design::budget::design_workspace(),
            };
            let p = crate::upsampling::design::upsampler::prepare(&named, &cx).unwrap();
            let (out, out_len, n_fft, latency) = kernel_impulse(&p, &cx).unwrap().unwrap();
            let mut rt = crate::upsampling::design::build(&p, &cx, 0.0)
                .unwrap()
                .unwrap();
            let span = rt.impulse_span_out_frames();
            let (want, want_len, want_fft) =
                clock_impulse(&mut *rt, ratio.up as usize, max_block, span).unwrap();
            assert_eq!(latency, rt.latency_out_frames(), "{preset}");
            assert_eq!((out_len, n_fft), (want_len, want_fft), "{preset}");
            assert_eq!(out.len(), want.len(), "{preset}");
            let peak = want.iter().fold(0.0_f64, |m, v| m.max(v.abs()));
            let err = out
                .iter()
                .zip(&want)
                .fold(0.0_f64, |m, (a, b)| m.max((a - b).abs()));
            assert!(err <= 1e-12 * peak, "{preset}: {err:e} of {peak}");
        }
        // The response reports the kernel's own length, though Lanczos
        // starts with a zero tap that the analysed span drops.
        let cfg = UpsamplerConfig {
            target: audivane_protocol::RateTarget::Rate(88_200),
            preset: Some("lanczos23".into()),
            design: None,
        };
        let m = measure_upsampler(&cfg, 44_100).unwrap();
        assert_eq!(m.response.taps, 94);
    }
}
