//! A/B pair construction and level estimates before playback.

use super::super::pipeline::Pipeline;
use super::super::{Chain, ChainError, ChainSpec, DEFAULT_SEED, build_limiter};
use super::{AbChain, DelayLine, Fade, MatchDelay, MusicCut, Side, SideEnd, VolumeSides};
use crate::eq::biquad::Eq;
use crate::eq::dc_block::DcBlock;
use crate::harmonics::Harmonics;
use crate::harmonics::volume::load_gain::{CalibrationRamp, LoadCalibration};
use crate::level::ab_level::{AbGains, AbLevel, AbOffset, ConvTerm, SideTerms};
use crate::level::ab_measure::AbHopMeter;
use crate::level::loudness::Weighting;
use crate::output::dac_headroom::SwitchFall;
use crate::output::dither::Quantizer;
use crate::stereo::binaural::BinauralSet;
use crate::stereo::crossfeed::Crossfeed;
use crate::{Stage, math::db::db_to_lin};
use audivane_protocol::{ChainConfig, resolve_rate_ratio};
use std::sync::Arc;

impl AbChain {
    /// Build both sides. The two specs must agree on sample rate, channels,
    /// resolved upsampling ratio, limiter and output headroom. B's bits and
    /// dither may differ from A's: B then gets its own quantizer.
    /// `level` gives B's offset (analytic offsets are computed here, from
    /// the built stages and the IRs) and the shared headroom.
    pub fn new(a: ChainSpec, b: ChainSpec, level: AbLevel) -> Result<Self, ChainError> {
        Self::new_with_binaural(a, b, level, None, None)
    }

    /// [`Self::new`] with each side's measured binaural responses (a
    /// `binaural` crossfeed on that side; loaded off the audio thread).
    pub fn new_with_binaural(
        a: ChainSpec,
        b: ChainSpec,
        level: AbLevel,
        binaural_a: Option<&BinauralSet>,
        binaural_b: Option<&BinauralSet>,
    ) -> Result<Self, ChainError> {
        Chain::validate(&a)?;
        Chain::validate(&b)?;
        if a.sample_rate != b.sample_rate {
            return Err(ChainError::RateMismatch {
                a: a.sample_rate,
                b: b.sample_rate,
            });
        }
        if a.channels != b.channels {
            return Err(ChainError::ChannelMismatch {
                a: a.channels,
                b: b.channels,
            });
        }
        if a.config.limiter != b.config.limiter {
            return Err(ChainError::Limiter("A/B limiter configs must match".into()));
        }
        let ratio_a = resolve_rate_ratio(a.config.upsampler.target, a.sample_rate);
        let ratio_b = resolve_rate_ratio(b.config.upsampler.target, b.sample_rate);
        if ratio_a.output_rate(a.sample_rate).is_none() {
            return Err(ChainError::Upsampler(format!(
                "{} Hz x {ratio_a} is not a whole output rate",
                a.sample_rate
            )));
        }
        if ratio_a != ratio_b {
            return Err(ChainError::RatioMismatch {
                a: ratio_a,
                b: ratio_b,
            });
        }

        let channels = a.channels;
        let max_block = a.max_block.min(b.max_block);
        let sr = f64::from(a.sample_rate);
        let analytic = matches!(level.offset, AbOffset::Analytic(_));
        let wants_terms =
            analytic || matches!(level.headroom, audivane_protocol::ipc::AbHeadroom::Auto);
        let conv_term = |spec: &ChainSpec| match &spec.irs {
            Some(irs) if wants_terms && spec.config.convolution.iter().any(|c| c.enabled) => {
                ConvTerm::of_conv(irs, sr)
            }
            _ => ConvTerm::Gain(1.0),
        };
        let conv_a = conv_term(&a);
        let conv_b = conv_term(&b);
        let mut pipeline_a = Pipeline::new(
            &a.config,
            a.sample_rate,
            channels,
            a.max_block,
            a.irs,
            ratio_a,
            binaural_a,
            2 * crate::upsampling::design::budget::RATIONAL_SWAP_PIPELINES,
        )?;
        // B's stages are built with A's bits and dither: an automatic
        // (`match_output`) filter budget then resolves the same on both
        // sides, so a bits or dither compare changes the quantizer only.
        let b_design = ChainConfig {
            output: audivane_protocol::OutputConfig {
                bits: a.config.output.bits,
                dither: a.config.output.dither,
            },
            ..b.config.clone()
        };
        let mut pipeline_b = Pipeline::new(
            &b_design,
            b.sample_rate,
            channels,
            b.max_block,
            b.irs,
            ratio_b,
            binaural_b,
            2 * crate::upsampling::design::budget::RATIONAL_SWAP_PIPELINES,
        )?;

        let bundle_lead = |c: &ChainConfig| {
            c.convolution
                .iter()
                .find(|c| c.calibration && c.enabled)
                .map(|c| c.ir_lead.map_or(0.0, |lead| lead.seconds()))
        };
        let output_rate = ratio_a.output_rate(a.sample_rate).unwrap_or(a.sample_rate);
        let advance_b = match (bundle_lead(&a.config), bundle_lead(&b.config)) {
            (Some(a), Some(b)) => ((b - a) * f64::from(output_rate)).round() as i64,
            _ => 0,
        };
        // Match the bundles' native time origins. Publish A's processing
        // path including its pad so followers remain on A's timeline.
        let delta = pipeline_b.latency_out as i64 - pipeline_a.latency_out as i64 - advance_b;
        let delays = [
            delta.max(0) as usize,
            delta.saturating_neg().max(0) as usize,
        ];
        let latency_out = pipeline_a.latency_out + delays[0];
        let [delay_a, delay_b] = delays.map(|delay| DelayLine::new(channels, delay));
        let max_out = ratio_a.max_frames_out(max_block);
        let mix = vec![vec![0.0; max_out]; channels];
        // `auto` learns the Harmonics sides' needs at their Source points
        // whatever the limiter's mode: one shared need for the pair.
        if matches!(level.headroom, audivane_protocol::ipc::AbHeadroom::Auto) {
            for p in [&mut pipeline_a, &mut pipeline_b] {
                if let Some(s) = &mut p.source {
                    s.auto = true;
                }
            }
        }
        let vol_in = [pipeline_a.knob_in_stage(), pipeline_b.knob_in_stage()];
        let level_delays = std::array::from_fn(|side| {
            let p = [&pipeline_a, &pipeline_b][side];
            if p.knob_in_stage() {
                let tail = p
                    .harmonics
                    .as_ref()
                    .and_then(Harmonics::knob_to_output_frames)
                    .unwrap_or(0);
                MatchDelay::new(tail + delays[side])
            } else {
                MatchDelay::new(0)
            }
        });
        let dac_src = [pipeline_a.source.is_some(), pipeline_b.source.is_some()];
        // One rule for the pair: the knob covers the shared need only when
        // every Harmonics side has it at its Source point; otherwise both
        // sides take the whole need, whatever the volume.
        let gives_back = [&pipeline_a, &pipeline_b]
            .iter()
            .all(|p| p.source.is_none_or(|s| s.gives_back));
        for p in [&mut pipeline_a, &mut pipeline_b] {
            if let Some(s) = &mut p.source {
                s.gives_back = gives_back;
            }
        }
        // The output limiter runs last on the whole mix, on every side. A
        // Harmonics side's Source point holds its virtual DAC headroom, so
        // with one in the pair the limiter only limits.
        let limiter = build_limiter(&a.config, a.sample_rate, channels, ratio_a)?;
        // One virtual DAC headroom for the pair: B reads A's store (the
        // output attaches its own to both, [`Self::attach_headroom`]).
        pipeline_b.attach_headroom(&pipeline_a.dac);
        let latency_out = latency_out + limiter.as_ref().map_or(0, Stage::latency_frames);
        // Until told otherwise, the knob is where the sides were built.
        let built_knob_db = if vol_in[0] {
            pipeline_a.harm_volume
        } else if vol_in[1] {
            pipeline_b.harm_volume
        } else {
            0.0
        };
        let vol = (dac_src[0] || dac_src[1]).then(|| VolumeSides {
            side: [&pipeline_a, &pipeline_b].map(|p| {
                p.source.is_some().then(|| SideEnd {
                    mix: vec![vec![0.0; max_out]; channels],
                    end: crate::level::gain::StereoGainRamp::unity(output_rate),
                    primed: false,
                })
            }),
        });
        // Each side's tail behind the shared alignment delay.
        let tail_out = (pipeline_a.tail_out + delays[0]).max(pipeline_b.tail_out + delays[1]);

        // The upsampler enters the level terms only where the two designs
        // differ; the same design on both sides cancels.
        let (up_a, up_b) = if wants_terms && a.config.upsampler != b.config.upsampler {
            let measure = |p: &mut Pipeline, block: usize| {
                p.up.as_mut().map(|up| {
                    crate::level::ab_level::upsampler_spectrum(
                        up.as_mut(),
                        channels,
                        block,
                        sr,
                        1.0,
                    )
                })
            };
            (
                measure(&mut pipeline_a, a.max_block),
                measure(&mut pipeline_b, b.max_block),
            )
        } else {
            (None, None)
        };
        let (offset_db, peak_db) = if wants_terms {
            let analytic = matches!(level.offset, AbOffset::Analytic(_));
            let rate = f64::from(output_rate);
            let ta = pipeline_a.level_terms(&a.config, rate, conv_a, up_a, analytic)?;
            let tb = pipeline_b.level_terms(&b.config, rate, conv_b, up_b, analytic)?;
            let offset_db = match level.offset {
                AbOffset::Analytic(w) => crate::level::ab_level::analytic_offset_db(&ta, &tb, w),
                AbOffset::Fixed(db) => db,
            };
            (offset_db, Some([ta.peak_gain_db(), tb.peak_gain_db()]))
        } else {
            let AbOffset::Fixed(db) = level.offset else {
                unreachable!("analytic offsets always want the terms")
            };
            // A fixed offset and headroom need no terms: the readout says
            // it was not computed rather than report a bound of 0.
            (db, None)
        };
        let gains = AbGains::new(offset_db, level.headroom, peak_db);
        let level_rate = f64::from(output_rate);
        let mut levels = CalibrationRamp::default();
        levels.set_levels_db(
            [gains.gain_a_db, gains.gain_b_db, 0.0, 0.0],
            level_rate,
            2,
            None,
        );
        let limiter_delay = limiter.as_ref().map_or(0, Stage::latency_frames);
        let cut = matches!(level.headroom, audivane_protocol::ipc::AbHeadroom::Auto).then(|| {
            MusicCut::new(
                &a.config.limiter,
                output_rate,
                channels,
                [!dac_src[0], !dac_src[1]],
                gives_back,
            )
        });
        let fixed_cut = if cut.is_some() {
            1.0
        } else {
            db_to_lin(-gains.headroom_db)
        };
        let quantizer =
            |output| Quantizer::with_sample_rate(output, channels, DEFAULT_SEED, output_rate);
        let out_b = &b.config.output;
        let quantizer_b = (out_b.bits != a.config.output.bits
            || out_b.dither != a.config.output.dither)
            .then(|| quantizer(out_b));
        let discard = if quantizer_b.is_some() {
            vec![0; max_out * channels]
        } else {
            Vec::new()
        };

        Ok(Self {
            channels,
            max_block,
            ratio: ratio_a,
            sample_rate: a.sample_rate,
            a: pipeline_a,
            b: pipeline_b,
            live_configs: [Arc::new(a.config.clone()), Arc::new(b_design)],
            delay_a,
            delay_b,
            mix,
            weights: vec![0.0; max_out],
            quantizer: quantizer(&a.config.output),
            quantizer_b,
            discard,
            limiter,
            headroom: level.headroom,
            cut,
            fall: SwitchFall::new(output_rate),
            volume_db: [0.0; 3],
            gains,
            fixed_cut,
            coef_a: vec![0.0; max_out],
            coef_b: vec![0.0; max_out],
            lvl_a: vec![0.0; max_out],
            lvl_b: vec![0.0; max_out],
            meter_gain: [vec![1.0; max_out], vec![1.0; max_out]],
            weights_out: vec![0.0; max_out],
            weight_delay: vec![0.0; limiter_delay],
            weight_pos: 0,
            overs: [0.0; 2],
            meter: AbHopMeter::new(f64::from(output_rate), channels),
            fade: Fade::new(0.0),
            current: Side::A,
            tap_on: false,
            latency_out,
            tail_out,
            knob_db: built_knob_db,
            vol_in,
            dac_src,
            vol,
            analytic_offset: analytic.then_some(offset_db),
            load_cal: [LoadCalibration::default(); 2],
            load_held: [false; 2],
            levels,
            level_delays,
            trim_in_flight: false,
            queued_levels: None,
            level_rate,
        })
    }

    /// Analytic offset (dB to apply to B) from two configs alone, via
    /// [`crate::level::ab_level::analytic_offset_db`]: DC block, EQ, crossfeed at
    /// [`crate::stereo::crossfeed::MATCHED_CORRELATION`], the harmonics stage's
    /// simulated loudness change, and each enabled convolution's `gain_db` only (the IR samples are not known here). The
    /// built pair ([`Self::new`]) uses the IRs' and upsamplers' magnitudes
    /// as well.
    pub fn analytic_offset_db(
        a: &ChainConfig,
        b: &ChainConfig,
        sample_rate: u32,
        weighting: Weighting,
    ) -> Result<f64, String> {
        let level = AbLevel {
            offset: AbOffset::Analytic(weighting),
            headroom: audivane_protocol::ipc::AbHeadroom::Fixed { db: 0.0 },
        };
        Ok(Self::estimate_gains(a, b, sample_rate, level)?.offset_db)
    }

    /// The gains [`Self::new`] would apply, from the configs alone (the
    /// estimate of [`Self::analytic_offset_db`]; convolution enters by its
    /// `gain_db`). For status before a pair is built.
    pub fn estimate_gains(
        a: &ChainConfig,
        b: &ChainConfig,
        sample_rate: u32,
        level: AbLevel,
    ) -> Result<AbGains, String> {
        Self::estimate_gains_with(a, b, sample_rate, level, None, None)
    }

    /// [`Self::estimate_gains`] with each side's measured binaural responses
    /// (a `binaural` crossfeed on that side; loaded off the audio thread).
    pub fn estimate_gains_with(
        a: &ChainConfig,
        b: &ChainConfig,
        sample_rate: u32,
        level: AbLevel,
        binaural_a: Option<&BinauralSet>,
        binaural_b: Option<&BinauralSet>,
    ) -> Result<AbGains, String> {
        let sr = f64::from(sample_rate);
        let dc = |c: &ChainConfig| {
            c.dc_block
                .as_ref()
                .filter(|d| d.is_active())
                .map(|d| DcBlock::try_new(d, sr, 2))
                .transpose()
                .map_err(|e| e.to_string())
        };
        let crossfeed = |c: &ChainConfig, binaural: Option<&BinauralSet>| {
            c.crossfeed
                .as_ref()
                .filter(|x| x.is_active())
                .map(|x| Crossfeed::try_new_with(x, sr, 2, 1024, binaural))
                .transpose()
                .map_err(|e| e.to_string())
        };
        let eq = |c: &ChainConfig| c.eq.as_ref().map(|p| Eq::new(p, sr, 2)).transpose();
        let conv_gain = |c: &ChainConfig| -> f64 {
            c.convolution
                .iter()
                .filter(|conv| conv.enabled)
                .map(crate::level::ab_level::config_conv_gain)
                .product()
        };
        let harmonics_terms = |c: &ChainConfig| -> Result<_, String> {
            let Some(config) = c.harmonics.as_ref().filter(|h| h.is_active()) else {
                return Ok((1.0, Vec::new(), 1.0));
            };
            let ratio = resolve_rate_ratio(c.upsampler.target, sample_rate);
            let rate = ratio
                .output_rate(sample_rate)
                .ok_or_else(|| format!("{sample_rate} Hz x {ratio} is not a whole output rate"))?;
            let rate = f64::from(rate);
            let stage = Harmonics::try_new(config, rate, 1).map_err(|e| e.to_string())?;
            let gain = if matches!(level.offset, AbOffset::Analytic(_)) {
                db_to_lin(
                    Harmonics::small_signal_loudness_db_at(config, rate)
                        .map_err(|e| e.to_string())?,
                )
            } else {
                1.0
            };
            Ok((gain, stage.peak_bounds(), stage.output_l1()))
        };
        let (dc_a, dc_b) = (dc(a)?, dc(b)?);
        let (xf_a, xf_b) = (crossfeed(a, binaural_a)?, crossfeed(b, binaural_b)?);
        let (eq_a, eq_b) = (eq(a)?, eq(b)?);
        let (gain_a, peaks_a, l1_a) = harmonics_terms(a)?;
        let (gain_b, peaks_b, l1_b) = harmonics_terms(b)?;
        let ta = SideTerms {
            sample_rate: sr,
            dc: dc_a.as_ref(),
            crossfeed: xf_a.as_ref(),
            eq: eq_a.as_ref(),
            eq_profile: a.eq.as_ref(),
            conv: ConvTerm::Gain(conv_gain(a)),
            upsampler: None,
            harmonics_gain: gain_a,
            harmonics_peaks: &peaks_a,
            harmonics_l1: l1_a,
        };
        let tb = SideTerms {
            sample_rate: sr,
            dc: dc_b.as_ref(),
            crossfeed: xf_b.as_ref(),
            eq: eq_b.as_ref(),
            eq_profile: b.eq.as_ref(),
            conv: ConvTerm::Gain(conv_gain(b)),
            upsampler: None,
            harmonics_gain: gain_b,
            harmonics_peaks: &peaks_b,
            harmonics_l1: l1_b,
        };
        let offset_db = match level.offset {
            AbOffset::Analytic(w) => crate::level::ab_level::analytic_offset_db(&ta, &tb, w),
            AbOffset::Fixed(db) => db,
        };
        Ok(AbGains::new(
            offset_db,
            level.headroom,
            Some([ta.peak_gain_db(), tb.peak_gain_db()]),
        ))
    }
}
