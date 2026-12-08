//! A/B comparison: the two chains, their aligned mix, level match and
//! shared headroom.

use super::block::{BlockIn, planar_peaks, silence};
use super::pipeline::{Pipeline, Readiness};
use super::{
    Chain, ChainError, ChainSpec, DEFAULT_SEED, HarmonicsTap, MAX_CHANNELS, build_limiter,
};
use crate::ab_level::{AbGains, AbLevel, AbOffset, ConvTerm, SideTerms};
use crate::ab_measure::{AbHop, AbHopMeter};
use crate::binaural::BinauralSet;
use crate::biquad::Eq;
use crate::crossfeed::Crossfeed;
use crate::dac_headroom::{DacHeadroom, NeedRamp, SwitchFall};
use crate::dc_block::DcBlock;
use crate::dither::{ClipStats, Quantizer};
use crate::gain::StereoGainRamp;
use crate::harmonics::Harmonics;
use crate::harmonics_volume::{
    CalibrationRamp, LOAD_GAIN_FALL_S, LOAD_GAIN_RISE_S, LoadCalibration, MatchTrim,
};
use crate::limiter::{Limiter, PeakNeed};
use crate::loudness::Weighting;
use crate::workers::LanePool;
use crate::{Stage, db_to_lin, lin_to_db};
use audivane_protocol::{ChainConfig, RateRatio, resolve_rate_ratio};
use std::f64::consts::PI;
use std::fmt;
use std::sync::Arc;

/// A fixed-length multichannel delay line used to time-align A/B.
struct DelayLine {
    len: usize,
    pos: usize,
    buf: Vec<Vec<f64>>,
}

impl DelayLine {
    fn new(channels: usize, len: usize) -> Self {
        Self {
            len,
            pos: 0,
            buf: if len == 0 {
                Vec::new()
            } else {
                vec![vec![0.0; len]; channels]
            },
        }
    }

    /// Delay every channel in place by exactly `len` frames.
    fn process(&mut self, chans: &mut [Vec<f64>], frames: usize) {
        if self.len == 0 {
            return;
        }
        for (chan, buf) in chans.iter_mut().zip(self.buf.iter_mut()) {
            let mut pos = self.pos;
            for s in chan[..frames].iter_mut() {
                std::mem::swap(&mut buf[pos], s);
                pos += 1;
                if pos == self.len {
                    pos = 0;
                }
            }
        }
        self.pos = (self.pos + frames) % self.len;
    }

    fn reset(&mut self) {
        for buf in &mut self.buf {
            buf.fill(0.0);
        }
        self.pos = 0;
    }
}

/// Trim actually applied at the knob, travelling with the audio to the
/// meter. Calibration stays on the mix clock.
struct MatchDelay {
    gains: Vec<f64>,
    pos: usize,
}

impl MatchDelay {
    fn new(frames: usize) -> Self {
        Self {
            gains: vec![1.0; frames],
            pos: 0,
        }
    }

    fn reset(&mut self, gain: f64) {
        self.gains.fill(gain);
        self.pos = 0;
    }

    #[inline]
    fn next(&mut self, gain: f64) -> f64 {
        if self.gains.is_empty() {
            return gain;
        }
        let old = std::mem::replace(&mut self.gains[self.pos], gain);
        self.pos += 1;
        if self.pos == self.gains.len() {
            self.pos = 0;
        }
        old
    }
}

/// A click-free equal-gain crossfade. Weights sum to one, which is right for
/// the correlated signals of two EQ profiles; a raised cosine has no slope
/// discontinuity at either end.
struct Fade {
    /// Current weight of B, in [0, 1].
    value: f64,
    from: f64,
    to: f64,
    pos: usize,
    len: usize,
}

impl Fade {
    fn new(value: f64) -> Self {
        Self {
            value,
            from: value,
            to: value,
            pos: 0,
            len: 0,
        }
    }

    fn start(&mut self, to: f64, frames: usize) {
        if frames == 0 || to == self.value {
            self.value = to;
            self.to = to;
            self.pos = 0;
            self.len = 0;
            return;
        }
        self.from = self.value;
        self.to = to;
        self.pos = 0;
        self.len = frames;
    }

    /// Advance one frame and return the current B weight.
    fn next(&mut self) -> f64 {
        if self.pos < self.len {
            self.pos += 1;
            if self.pos >= self.len {
                self.value = self.to;
            } else {
                let t = self.pos as f64 / self.len as f64;
                let shape = 0.5 - 0.5 * (PI * t).cos();
                self.value = self.from + (self.to - self.from) * shape;
            }
        }
        self.value
    }

    fn reset_to(&mut self, value: f64) {
        *self = Self::new(value);
    }
}

/// `auto`'s shared headroom: the pair's one need, the output's
/// ([`crate::dac_headroom`]). The plain sides (no Harmonics Source point:
/// their virtual DAC is their chain's end) learn it on their output after
/// their level gain, a Harmonics side at its Source point; every side
/// applies the same cut: a plain side at the mix, a Harmonics side at its
/// Source point. A need that rises reaches the cut over a raised-cosine
/// ramp in dB (the volume's ramp length with a limiter,
/// [`BARE_RISE_SECONDS`] without one); the cut is evaluated frame by frame
/// at the frame's volume while anything moves, so a volume ramp never runs
/// ahead of it. Fixed-size after construction; allocation-free.
struct MusicCut {
    needs: [PeakNeed; 2],
    need: NeedRamp,
    /// The sides whose virtual DAC is their chain's end (no Harmonics
    /// path): they learn from their output and take the cut at the mix.
    plain: [bool; 2],
    /// Each side's gain from the cut at the mix (1 on a Harmonics side).
    side_lin: [f64; 2],
    /// The volume covers the cut (off when a Harmonics side has its
    /// volume after its Source point: the whole need is cut whatever the
    /// volume, on both sides).
    gives_back: bool,
    /// The cut now (dB, with a switch's fall) and its linear gain.
    db: f64,
    lin: f64,
    /// Steps that raised the need since the last status.
    events: u64,
}

/// A need's rise without a limiter after the pair: short, so little of a
/// new peak clips, and smooth, so the cut does not click.
const BARE_RISE_SECONDS: f64 = 0.002;

/// The output limiter's reduction, dB, from which a measurement hop counts
/// as limited ([`AbHop::limited`]).
const LIMITED_DB: f64 = 0.1;

/// Each channel's balance against the volume, dB (0 when the volume is
/// muted or not finite: the whole need counts).
#[inline]
fn balance_db(volume_db: &[f64; 3], c: usize) -> f64 {
    let b = volume_db[c.min(2)] - volume_db[2];
    if b.is_nan() { 0.0 } else { b.min(0.0) }
}

impl MusicCut {
    fn new(
        limiter: &audivane_protocol::LimiterConfig,
        output_rate: u32,
        channels: usize,
        plain: [bool; 2],
        gives_back: bool,
    ) -> Self {
        use audivane_protocol::LimiterMode;
        let need = || PeakNeed::for_limiter(limiter, output_rate, channels);
        let rise = if limiter.mode == LimiterMode::Off {
            (BARE_RISE_SECONDS * f64::from(output_rate)).round() as usize
        } else {
            crate::gain::ramp_frames_for_rate(output_rate)
        };
        Self {
            needs: [need(), need()],
            need: NeedRamp::new(channels, rise),
            plain,
            side_lin: [1.0; 2],
            gives_back,
            db: 0.0,
            lin: 1.0,
            events: 0,
        }
    }

    /// Follow the store before a block.
    fn sync(&mut self, store: &DacHeadroom) {
        for (k, need) in self.needs.iter_mut().enumerate() {
            if self.plain[k] {
                need.sync(store);
            }
        }
        self.need.sync(store);
    }

    /// Feed frame `i` of the plain sides, each scaled by its level gain;
    /// a need that rose goes to the store and starts a rise. Returns
    /// whether one rose.
    #[inline]
    fn push(
        &mut self,
        a: &[Vec<f64>],
        b: &[Vec<f64>],
        i: usize,
        scale: (f64, f64),
        store: &DacHeadroom,
    ) -> bool {
        let rose = (self.plain[0] && self.needs[0].push(a, i, scale.0))
            | (self.plain[1] && self.needs[1].push(b, i, scale.1));
        if rose {
            let mut raised = false;
            for (k, need) in self.needs.iter().enumerate() {
                if self.plain[k] {
                    raised |= need.publish(store);
                }
            }
            if raised {
                self.events += 1;
            }
            self.need.sync(store);
        }
        rose
    }

    /// The need the Harmonics sides apply at their Source points, dB
    /// before the master volume: the largest need under each channel's
    /// balance, not capped (the Source point caps it with the master in,
    /// [`crate::dac_headroom::applied_cut_db`], as the plain sides do).
    fn source_need_db(&self, volume_db: &[f64; 3]) -> f64 {
        crate::dac_headroom::need_under(self.need.applied(), |c| balance_db(volume_db, c))
    }

    /// The cut its rule decides at the volume `volume_db`, dB, without a
    /// switch's fall.
    fn target_db(&self, volume_db: &[f64; 3]) -> f64 {
        if self.gives_back {
            crate::dac_headroom::cut_db(self.need.applied(), |c| volume_db[c.min(2)])
        } else {
            // The balance still counts, the master does not.
            crate::dac_headroom::applied_cut_db(self.source_need_db(volume_db))
        }
    }

    /// The cut at the volume `volume_db`, with a switch's fall of
    /// `excess_db` on top.
    #[inline]
    fn update(&mut self, volume_db: &[f64; 3], excess_db: f64) {
        self.db = self.target_db(volume_db) + excess_db;
        self.lin = db_to_lin(-self.db);
        for s in 0..2 {
            self.side_lin[s] = if self.plain[s] { self.lin } else { 1.0 };
        }
    }
}

/// A gain slot's linear gain in dB (`-inf` when muted, 0 when not finite).
#[inline]
fn slot_db(g: f64) -> f64 {
    if !g.is_finite() {
        0.0
    } else if g > 1e-6 {
        20.0 * g.log10()
    } else {
        f64::NEG_INFINITY
    }
}

#[inline]
fn slots_db(g: [f64; 3]) -> [f64; 3] {
    g.map(slot_db)
}

/// Length of an A/B level change ramp.
const LEVEL_RAMP_SECONDS: f64 = 0.05;

/// Which side of an A/B comparison is audible.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Side {
    A,
    B,
}

impl Side {
    pub fn other(self) -> Self {
        match self {
            Self::A => Self::B,
            Self::B => Self::A,
        }
    }

    fn weight_b(self) -> f64 {
        match self {
            Self::A => 0.0,
            Self::B => 1.0,
        }
    }
}

impl fmt::Display for Side {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::A => "A",
            Self::B => "B",
        })
    }
}

/// Two full chains running in parallel with a shared quantizer, for click-free
/// A/B switching with static level matching.
///
/// Both f64 paths run on every block; the side with the lower latency is
/// delayed so the two stay time-aligned, each side is scaled by its
/// never-boost gain and the shared headroom ([`crate::ab_level`]), and the
/// selected mix is quantized once.
///
/// # Output compare
///
/// When B's `output.bits` or `output.dither` differ from A's, the pair runs a
/// second quantizer with B's settings. Both quantize the same shared mix
/// (after the volume and the limiter) on every block, so each one's dither
/// sequence and shaper state stay continuous and neither starts cold at a
/// switch. Two quantized streams cannot be crossfaded without quantizing
/// again, so the output is a hard cut: output frame `i` comes from B's
/// quantizer when the crossfade's B weight of that frame leaving the limiter
/// is at least one half, and from A's otherwise. The cut lands at the middle
/// of the fade, where the f64 mix is half of each side. Both streams carry the
/// same signal, so the step at the cut is the difference of their noise (a few
/// LSB of the coarser quantizer, plus a fixed-coefficient mode's reserved
/// headroom, up to 16 LSB of attenuation at full scale). Clips then count to
/// the side whose quantizer produced the frame. With the same bits and dither
/// on both sides there is one quantizer and the output is unchanged. B's
/// stages are built with A's bits and dither, so B's own settings change its
/// quantization only.
pub struct AbChain {
    channels: usize,
    max_block: usize,
    ratio: RateRatio,
    sample_rate: u32,
    pub(super) a: Pipeline,
    b: Pipeline,
    live_configs: [Arc<ChainConfig>; 2],
    delay_a: DelayLine,
    delay_b: DelayLine,
    mix: Vec<Vec<f64>>,
    weights: Vec<f64>,
    quantizer: Quantizer,
    /// B's own quantizer, when B's bits or dither differ from A's (see
    /// "Output compare" above), and the scratch its discarded frames (and
    /// A's) are written to.
    quantizer_b: Option<Quantizer>,
    discard: Vec<i32>,
    limiter: Option<Limiter>,
    headroom: audivane_protocol::ipc::AbHeadroom,
    /// `auto`'s shared headroom, learnt on each side's output before the
    /// gains ([`MusicCut`]); `None` for a fixed one.
    cut: Option<MusicCut>,
    /// A switch's slow fall from the cut heard, in every headroom mode
    /// ([`SwitchFall`]): a pair that becomes audible cutting less than the
    /// chain heard before never steps up.
    fall: SwitchFall,
    /// The digital volume after the last block, per gain slot (dB).
    volume_db: [f64; 3],
    gains: AbGains,
    /// A fixed headroom's linear gain (1 for `auto`, which has its own).
    fixed_cut: f64,
    /// Per-frame mix coefficients of A and B (fade weight times gain).
    coef_a: Vec<f64>,
    coef_b: Vec<f64>,
    /// Each side's level gain and cut per frame, without the fade weight
    /// (`coef_*` with it).
    lvl_a: Vec<f64>,
    lvl_b: Vec<f64>,
    /// While a measurement runs: each side's meter gain per frame
    /// ([`measure_sides`]).
    meter_gain: [Vec<f64>; 2],
    /// The B weight of each frame leaving the limiter (`weights` delayed by
    /// its latency), for the clips counted at the quantizer.
    weights_out: Vec<f64>,
    /// Ring of the B weights of the last limiter-latency frames that
    /// entered the limiter, oldest at `weight_pos`.
    weight_delay: Vec<f64>,
    weight_pos: usize,
    overs: [f64; 2],
    /// Per-side K-weighted hop energies for a measured level match
    /// ([`crate::ab_measure`]); idle unless a measurement runs.
    meter: AbHopMeter,
    fade: Fade,
    current: Side,
    /// The live harmonics view is on ([`Self::set_harmonics_tap`]).
    tap_on: bool,
    latency_out: usize,
    /// [`Chain::tail_out_frames`] for the pair: the longer side's tail.
    tail_out: usize,
    /// The knob the processor set last, dB (NaN: none yet).
    knob_db: f64,
    /// Which sides carry the knob in their Harmonics stage: each side's
    /// level offset then applies there too, at its own volume point.
    vol_in: [bool; 2],
    /// Which sides have a Harmonics path, whose Source point is their
    /// virtual DAC (the pair's one need applied there).
    dac_src: [bool; 2],
    /// With a Harmonics side: each such side's buffer and end gain
    /// ([`VolumeSides`]).
    vol: Option<VolumeSides>,
    /// The offset is the analytic one as built (each side's Harmonics path
    /// without its load calibration); off once an offset is set.
    analytic_offset: Option<f64>,
    /// Each side's load calibration, dB, and the key of what it was
    /// measured for (0: none; [`Self::set_load_calibration`]).
    load_cal: [LoadCalibration; 2],
    load_held: [bool; 2],
    /// Combined playback gain (A, B), then calibration alone (A, B) for
    /// the meter and the offset that goes inside the Harmonics stage.
    levels: CalibrationRamp<4>,
    level_delays: [MatchDelay; 2],
    trim_in_flight: bool,
    queued_levels: Option<([f64; 4], Option<f64>)>,
    level_rate: f64,
}

/// A pair with a Harmonics side: a plain side takes the volume at the end
/// (the caller's gain, after the mix). A Harmonics side has its own end
/// gain: the caller's gain, with the knob divided out where its stage
/// carries the knob.
struct VolumeSides {
    /// Per Harmonics side: its share of the mix and its end gain.
    side: [Option<SideEnd>; 2],
}

struct SideEnd {
    mix: Vec<Vec<f64>>,
    end: crate::gain::StereoGainRamp,
    primed: bool,
}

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
            2 * crate::design::budget::RATIONAL_SWAP_PIPELINES,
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
            2 * crate::design::budget::RATIONAL_SWAP_PIPELINES,
        )?;

        let latency_out = pipeline_a.latency_out.max(pipeline_b.latency_out);
        let delay_a = DelayLine::new(channels, latency_out - pipeline_a.latency_out);
        let delay_b = DelayLine::new(channels, latency_out - pipeline_b.latency_out);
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
        let level_delays = [&pipeline_a, &pipeline_b].map(|p| {
            if p.knob_in_stage() {
                let tail = p
                    .harmonics
                    .as_ref()
                    .and_then(Harmonics::knob_to_output_frames)
                    .unwrap_or(0);
                MatchDelay::new(tail + latency_out - p.latency_out)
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
        let output_rate = ratio_a.output_rate(a.sample_rate).unwrap_or(a.sample_rate);
        let vol = (dac_src[0] || dac_src[1]).then(|| VolumeSides {
            side: [&pipeline_a, &pipeline_b].map(|p| {
                p.source.is_some().then(|| SideEnd {
                    mix: vec![vec![0.0; max_out]; channels],
                    end: crate::gain::StereoGainRamp::unity(output_rate),
                    primed: false,
                })
            }),
        });
        // Each side's tail behind the shared alignment delay.
        let tail_out = (pipeline_a.tail_out + (latency_out - pipeline_a.latency_out))
            .max(pipeline_b.tail_out + (latency_out - pipeline_b.latency_out));

        // The upsampler enters the level terms only where the two designs
        // differ; the same design on both sides cancels.
        let (up_a, up_b) = if wants_terms && a.config.upsampler != b.config.upsampler {
            let measure = |p: &mut Pipeline, block: usize| {
                p.up.as_mut().map(|up| {
                    crate::ab_level::upsampler_spectrum(up.as_mut(), channels, block, sr, 1.0)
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
                AbOffset::Analytic(w) => crate::ab_level::analytic_offset_db(&ta, &tb, w),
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

    /// [`Chain::attach_workers`] for both sides (one block hands out both
    /// sides' lanes, then waits). Returns whether either side uses them.
    pub fn attach_workers(&mut self, pool: &Arc<LanePool>) -> bool {
        let a = self.a.split(pool, true);
        let b = self.b.split(pool, true);
        a || b
    }

    /// [`Chain::inherit_filter_state`] for a pair: each side from the
    /// playing pair's same side, both sides' convolution state together at
    /// most `max_copy_bytes`. Real-time safe.
    pub fn inherit_filter_state(&mut self, from: &mut AbChain, max_copy_bytes: usize) -> bool {
        let copy = self.conv_state_bytes() <= max_copy_bytes;
        let a = self.a.inherit_filter_state(&mut from.a, copy);
        let b = self.b.inherit_filter_state(&mut from.b, copy);
        a && b
    }

    /// [`Chain::inherit_filter_state`] from a single chain (A/B switched
    /// on): side A from it; side B, new, warms up from zero.
    pub fn inherit_filter_state_from_single(
        &mut self,
        from: &mut Chain,
        max_copy_bytes: usize,
    ) -> bool {
        let a = if from.passthrough {
            !self.a.has_conv
        } else {
            let copy = self.a.conv_bytes <= max_copy_bytes;
            self.a.inherit_filter_state(&mut from.pipeline, copy)
        };
        a && !self.b.has_conv
    }

    /// Bytes of convolution state [`Self::inherit_filter_state`] would copy
    /// (both sides).
    pub fn conv_state_bytes(&self) -> usize {
        self.a.conv_bytes + self.b.conv_bytes
    }

    /// [`Chain::conv_ring_frames`] for the pair: the longer side's.
    pub fn conv_ring_frames(&self) -> usize {
        self.tail_out.saturating_sub(self.latency_out)
    }

    /// Upstream settling time of the slower side, in output frames.
    pub fn settle_out_frames(&self) -> f64 {
        self.a.settle_out_frames().max(self.b.settle_out_frames())
    }

    /// Either side runs its per-channel stages on workers.
    pub fn uses_workers(&self) -> bool {
        self.a.split.is_some() || self.b.split.is_some()
    }

    /// [`Chain::worker_late_blocks`] of both sides together.
    pub fn worker_late_blocks(&self) -> u64 {
        self.a.late_blocks() + self.b.late_blocks()
    }

    /// The word A's quantizer writes, bits.
    pub fn output_bits(&self) -> u32 {
        self.quantizer.bits()
    }

    /// Whether only the A chain is routed to the output.
    pub fn settled_on_a(&self) -> bool {
        self.current == Side::A && self.fade.pos >= self.fade.len
    }

    fn side_has_harmonics(&self, side: Side) -> bool {
        match side {
            Side::A => self.a.harm_tap.is_some(),
            Side::B => self.b.harm_tap.is_some(),
        }
    }

    /// The side the live view taps: the side playing ([`Self::current`]),
    /// or the other one when only that one runs a harmonics stage (both
    /// sides run every block, so the stage of the side not heard still
    /// shows what it adds).
    fn tap_side(&self) -> Side {
        let other = self.current.other();
        if !self.side_has_harmonics(self.current) && self.side_has_harmonics(other) {
            other
        } else {
            self.current
        }
    }

    /// [`Chain::has_harmonics`] of the side the live view taps
    /// ([`Self::tap_side`]).
    pub fn has_harmonics(&self) -> bool {
        self.side_has_harmonics(self.tap_side())
    }

    /// [`Chain::set_harmonics_tap`]: the live view follows the side
    /// playing, or the other side when only it has a harmonics stage
    /// ([`Self::tap_side`]); each block taps one side, chosen when it
    /// starts, so a switch never mixes them.
    pub fn set_harmonics_tap(&mut self, on: bool) {
        self.tap_on = on;
        self.route_harmonics_tap();
    }

    /// [`Chain::set_harmonics_master_volume`]: each side whose Harmonics
    /// stage carries the knob gets it with its own level offset (its volume
    /// point is its knob), from the next block on.
    pub fn set_harmonics_master_volume(&mut self, volume_db: f64) {
        if volume_db.is_finite() {
            self.knob_db = volume_db;
        }
    }

    /// Whether a side carries the knob in its Harmonics stage.
    pub fn volume_in_harmonics(&self) -> bool {
        self.vol_in[0] || self.vol_in[1]
    }

    fn route_harmonics_tap(&mut self) {
        let on = self.tap_on;
        let side = self.tap_side();
        self.a.set_harmonics_tap(on && side == Side::A);
        self.b.set_harmonics_tap(on && side == Side::B);
    }

    /// [`Chain::harmonics_tap`] of the side the last block tapped
    /// ([`HarmonicsTap::side`] says which).
    pub fn harmonics_tap(&self) -> Option<HarmonicsTap<'_>> {
        self.a
            .harm_tap
            .as_ref()
            .and_then(|t| t.view(0))
            .or_else(|| self.b.harm_tap.as_ref().and_then(|t| t.view(1)))
    }

    /// Applied configuration of the side identified by the last tap.
    pub fn harmonics_tap_config(&self, side: u8) -> &Arc<ChainConfig> {
        &self.live_configs[usize::from(side.min(1))]
    }

    /// True when B has its own quantizer (its bits or dither differ from
    /// A's): the pair cuts between two quantized streams at a switch.
    pub fn compares_output(&self) -> bool {
        self.quantizer_b.is_some()
    }

    /// B's level offset (dB): B plus this is as loud as A.
    pub fn level_offset_db(&self) -> f64 {
        self.gains.offset_db
    }

    /// The gains the pair applies: never-boost per side, shared headroom.
    pub fn gains(&self) -> AbGains {
        self.gains
    }

    /// Replace B's offset, e.g. after a measured match. Both sides ramp
    /// their playback gains together without touching the side fade.
    pub fn set_level_offset_db(&mut self, offset_db: f64) {
        let was_analytic = self.analytic_offset.take().is_some();
        self.retarget_levels(offset_db, (!was_analytic).then_some(LEVEL_RAMP_SECONDS));
    }

    /// Each side's Harmonics output calibration for the load in use, dB,
    /// with the key of what it was measured for (A, B; see
    /// [`Chain::set_load_calibration`]), set when the pair is built.
    /// Allocation-free.
    pub fn set_load_calibration(&mut self, cal: [(u64, f64); 2]) {
        self.set_load_calibration_info(cal.map(|(key, db)| LoadCalibration {
            key,
            required_db: Some(db),
            ..Default::default()
        }));
    }

    pub fn set_load_calibration_info(&mut self, mut cal: [LoadCalibration; 2]) {
        for (k, side) in [Side::A, Side::B].into_iter().enumerate() {
            if !self.side_has_harmonics(side) {
                cal[k] = LoadCalibration::default();
            }
        }
        self.load_cal = cal;
        self.retarget_load();
    }

    /// Each side takes a result only if it was built for that key.
    pub fn land_load_calibration(&mut self, key: u64, db: f64) -> bool {
        self.land_load_measurement(key, Some(db))
    }

    pub fn land_load_measurement(&mut self, key: u64, required_db: Option<f64>) -> bool {
        let mut changed = false;
        for cal in &mut self.load_cal {
            changed |= cal.land(key, required_db);
        }
        if changed {
            self.retarget_load();
        }
        changed
    }

    pub fn load_calibration_info(&self) -> [LoadCalibration; 2] {
        self.load_cal
    }

    pub fn load_calibration_keys(&self) -> [u64; 2] {
        self.load_cal.map(|cal| cal.key)
    }

    pub fn load_calibration_db(&self) -> [f64; 2] {
        self.load_cal.map(LoadCalibration::target_db)
    }

    pub fn live_load_db(&self) -> [f64; 2] {
        let [_, _, a, b] = self.levels.current_db();
        [a, b]
    }

    /// Match trims at the common mix clock and their targets, in dB.
    pub fn load_match_trims(&self) -> ([f64; 2], [f64; 2]) {
        let [a, b, ca, cb] = self.levels.current_db();
        (
            [a - ca, b - cb],
            [self.gains.gain_a_db, self.gains.gain_b_db],
        )
    }

    /// Set each incoming side's correction before it can be heard.
    pub fn seed_load_db(&mut self, db: [Option<f64>; 2]) {
        self.load_held = db.map(|db| db.is_some());
        let [a, b] = std::array::from_fn(|k| db[k].unwrap_or(self.load_cal[k].target_db()));
        self.levels
            .seed([self.gains.gain_a_db + a, self.gains.gain_b_db + b, a, b]);
        self.queued_levels = None;
        self.trim_in_flight = false;
        reset_level_delays(&mut self.level_delays, self.levels.gains());
    }

    pub fn freeze_load(&mut self, held: [bool; 2]) {
        if held != self.load_held {
            self.load_held = held;
            self.levels.freeze_load(held);
            self.retarget_load();
        }
    }

    pub fn release_load(&mut self) {
        if self.load_held != [false; 2] {
            self.load_held = [false; 2];
            self.retarget_load();
        }
    }

    /// Convert the analytic offset before calibration to the offset
    /// between the calibrated paths.
    fn retarget_load(&mut self) {
        let [a, b] = self.load_calibration_db();
        let offset = self
            .analytic_offset
            .map_or(self.gains.offset_db, |raw| raw + a - b);
        self.retarget_levels(offset, None);
    }

    fn retarget_levels(&mut self, offset_db: f64, seconds: Option<f64>) {
        let heard = self.gains.headroom_db;
        self.gains = self.gains.with_offset(offset_db, self.headroom);
        if self.cut.is_some() {
            self.gains.headroom_db = heard;
        }
        let targets = self.load_calibration_db();
        let live = self.live_load_db();
        let [a, b] = std::array::from_fn(|k| {
            if self.load_held[k] {
                live[k]
            } else {
                targets[k]
            }
        });
        let db = [self.gains.gain_a_db + a, self.gains.gain_b_db + b, a, b];
        if self.trim_in_flight && self.levels.moving() {
            // A knob has already emitted frames of this trajectory. Keep
            // the newest target until those frames reach the mix.
            self.queued_levels = Some((db, seconds));
        } else {
            self.queued_levels = None;
            self.start_levels(db, seconds);
        }
    }

    fn start_levels(&mut self, db: [f64; 4], seconds: Option<f64>) {
        let delay = self
            .level_delays
            .iter()
            .map(|d| d.gains.len())
            .max()
            .unwrap_or(0);
        self.trim_in_flight = delay != 0 && self.levels.trim_changes(db, self.vol_in);
        let current = self.levels.current_db();
        let seconds = if db[2..] == current[2..] {
            seconds
        } else if db.into_iter().zip(current).any(|(to, from)| to > from) {
            // Do not let a match edit speed up the load correction.
            Some(LOAD_GAIN_RISE_S)
        } else {
            Some(seconds.unwrap_or(LOAD_GAIN_FALL_S).max(LOAD_GAIN_FALL_S))
        };
        self.levels.set_levels_db(db, self.level_rate, 4, seconds);
        if self.trim_in_flight {
            // The longest path starts now. Every shorter path starts later
            // so the trims and calibration arrive together at the mix.
            self.levels.delay_start(delay);
        }
    }

    /// The shared headroom applied now (dB): the fixed cut, or what `auto`
    /// has learnt at the current volume.
    pub fn headroom_db(&self) -> f64 {
        self.gains.headroom_db
    }

    /// Whether the pair is audible (see [`Chain::set_learning`]): while
    /// off, the need does not rise and no events count. Allocation-free.
    pub fn set_learning(&mut self, learning: bool) {
        self.a.learning = learning;
        self.b.learning = learning;
        if let Some(limiter) = &mut self.limiter {
            limiter.set_learning(learning);
        }
        if !learning {
            self.fall.arm();
        }
    }

    /// [`Chain::attach_headroom`] for both sides: the pair reads and learns
    /// the output's one store. Real-time safe.
    pub fn attach_headroom(&mut self, store: &Arc<DacHeadroom>) {
        self.a.attach_headroom(store);
        self.b.attach_headroom(store);
    }

    /// The virtual DAC headroom store the pair uses.
    pub fn headroom_store(&self) -> &Arc<DacHeadroom> {
        &self.a.dac
    }

    /// Meter both sides for the measurement `epoch` (0 stops; see
    /// [`crate::ab_measure`]). A new epoch restarts the meter.
    /// Allocation-free.
    pub fn set_measure_epoch(&mut self, epoch: u32) {
        self.meter.set_epoch(epoch);
    }

    /// The oldest completed measurement hop not yet taken.
    pub fn pop_measure_hop(&mut self) -> Option<AbHop> {
        self.meter.pop()
    }

    /// Overs counted to A and B since the pair was built or the last
    /// [`Self::select`]: each limiter event (a held-headroom step or a
    /// limiting onset) and each output frame the quantizer clips, split by
    /// the crossfade weight of the frame it belongs to. With two quantizers
    /// ([`Self::compares_output`]) a clipped frame counts whole to the side
    /// whose quantizer produced it.
    pub fn overs(&self) -> [f64; 2] {
        self.overs
    }

    pub fn output_rate(&self) -> u32 {
        self.ratio
            .output_rate(self.sample_rate)
            .unwrap_or(self.sample_rate)
    }

    /// Both sides' circuit clip and fallback totals together (`None`: no
    /// circuit on either side). Real-time safe.
    pub fn circuit_totals(&self) -> Option<crate::harmonics_circuit::CircuitTotals> {
        let [a, b] = [&self.a, &self.b].map(|p| p.circuit_counts.as_ref().map(|c| c.totals()));
        match (a, b) {
            (Some(a), Some(b)) => Some(crate::harmonics_circuit::CircuitTotals {
                clipped: a.clipped + b.clipped,
                fallback: a.fallback + b.fallback,
                cap_denials: a.cap_denials + b.cap_denials,
            }),
            (a, b) => a.or(b),
        }
    }

    pub fn channels(&self) -> usize {
        self.channels
    }

    /// The peak limiter stage, when the config enables one.
    pub fn limiter(&self) -> Option<&Limiter> {
        self.limiter.as_ref()
    }

    pub fn limiter_mut(&mut self) -> Option<&mut Limiter> {
        self.limiter.as_mut()
    }

    /// The input (graph) rate the chain was built for.
    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    pub fn dc_block_a(&self) -> Option<&DcBlock> {
        self.a.dc_block.as_ref()
    }

    pub fn dc_block_a_mut(&mut self) -> Option<&mut DcBlock> {
        self.a.dc_block.as_mut()
    }

    pub fn dc_block_b(&self) -> Option<&DcBlock> {
        self.b.dc_block.as_ref()
    }

    pub fn dc_block_b_mut(&mut self) -> Option<&mut DcBlock> {
        self.b.dc_block.as_mut()
    }

    pub fn upsampler_callbacks(&self) -> [crate::design::budget::Callback; 2] {
        [self.a.upsampler_callback, self.b.upsampler_callback]
    }

    /// Identities of the prepared upsamplers on sides A and B.
    pub fn upsampler_hashes(&self) -> [u64; 2] {
        [self.a.upsampler_hash, self.b.upsampler_hash]
    }

    pub fn swap_load(&self) -> f64 {
        self.a.swap_load
    }

    pub fn set_swap_load(&mut self, load: f64) {
        self.a.swap_load = load;
    }

    pub fn fractional_rungs(&self) -> [Option<u32>; 2] {
        [self.a.fractional_rung, self.b.fractional_rung]
    }

    pub fn ratio(&self) -> RateRatio {
        self.ratio
    }

    /// Output frames the next call with `frames` input frames writes (both
    /// sides run on the same frame grid).
    pub fn output_frames(&self, frames: usize) -> usize {
        self.a.output_frames(frames)
    }

    /// Largest input block both sides can process in one call.
    pub fn max_block(&self) -> usize {
        self.max_block
    }

    /// Most output frames one call with `max_block` input frames can write.
    pub fn max_output_frames(&self) -> usize {
        self.ratio.max_frames_out(self.max_block)
    }

    /// Input frames processed, modulo `ratio.down` (see
    /// [`Chain::input_pos`]).
    pub fn input_pos(&self) -> u64 {
        self.a.pos
    }

    /// Latency of the time-aligned pair, in output frames.
    pub fn latency_out_frames(&self) -> usize {
        self.latency_out
    }

    /// [`Chain::conv_latency_frames`] of the side playing (the one being
    /// switched to while a crossfade runs).
    pub fn conv_latency_frames(&self) -> usize {
        match self.current {
            Side::A => self.a.conv_latency,
            Side::B => self.b.conv_latency,
        }
    }

    /// [`Chain::tail_out_frames`] for the pair (the longer side's).
    pub fn tail_out_frames(&self) -> usize {
        self.tail_out
    }

    /// The side being switched to (immediately after `select`, before the
    /// crossfade has finished).
    pub fn current(&self) -> Side {
        self.current
    }

    /// Switch to `side` over `crossfade_frames` output frames (0 = hard cut).
    /// Equal-gain raised-cosine; switching again mid-fade starts from the
    /// current mix, so repeated clicks never produce a jump.
    ///
    /// Restarts the over counts ([`Self::overs`]).
    pub fn select(&mut self, side: Side, crossfade_frames: usize) {
        self.current = side;
        self.fade.start(side.weight_b(), crossfade_frames);
        self.overs = [0.0; 2];
    }

    /// `out`: interleaved left-justified i32, at least
    /// [`Self::output_frames`]`(frames) * channels` samples.
    pub fn process_f32(&mut self, input: &[f32], out: &mut [i32]) -> ClipStats {
        let mut unity = StereoGainRamp::unity(self.output_rate());
        self.process_f32_with_gain(input, out, &mut unity)
    }

    /// Like [`AbChain::process_f32`], applying `gain` in `f64` immediately
    /// before the shared limiter and quantizer/dither.
    pub fn process_f32_with_gain(
        &mut self,
        input: &[f32],
        out: &mut [i32],
        gain: &mut StereoGainRamp,
    ) -> ClipStats {
        self.process_f32_with_gain_tapped(input, out, gain, None)
    }

    /// Like [`AbChain::process_f32_with_gain`], additionally copying the
    /// shared pre-quantizer mix into `tap` as interleaved `f32`.
    pub fn process_f32_with_gain_tapped(
        &mut self,
        input: &[f32],
        out: &mut [i32],
        gain: &mut StereoGainRamp,
        tap: Option<&mut [f32]>,
    ) -> ClipStats {
        self.process_block_in(BlockIn::F32(input), out, gain, tap)
    }

    /// Like [`AbChain::process_f32_with_gain_tapped`], from planar `f64`
    /// input (see [`Chain::process_planar_with_gain_tapped`]; an A/B pair
    /// has no passthrough shortcut, so the flag only documents the input).
    pub fn process_planar_with_gain_tapped(
        &mut self,
        input: &[&[f64]],
        out: &mut [i32],
        gain: &mut StereoGainRamp,
        tap: Option<&mut [f32]>,
        transparent: bool,
    ) -> ClipStats {
        self.process_block_in(BlockIn::Planar { input, transparent }, out, gain, tap)
    }

    fn process_block_in(
        &mut self,
        input: BlockIn<'_>,
        out: &mut [i32],
        gain: &mut StereoGainRamp,
        tap: Option<&mut [f32]>,
    ) -> ClipStats {
        let mut stats = self.process_block(input, out, gain, tap);
        // Every block of a pair reports its headroom, a silent one too.
        stats.ab_headroom_db = Some(self.gains.headroom_db);
        stats
    }

    fn process_block(
        &mut self,
        input: BlockIn<'_>,
        out: &mut [i32],
        gain: &mut StereoGainRamp,
        tap: Option<&mut [f32]>,
    ) -> ClipStats {
        let channels = self.channels;
        let frames = input.frames(channels);
        assert!(
            frames <= self.max_block,
            "{frames} frames is more than the {} frame max_block",
            self.max_block
        );
        let out_frames = self.output_frames(frames);
        assert!(
            out.len() >= out_frames * channels,
            "output buffer too small: {} samples for {out_frames} output frames x {channels}",
            out.len()
        );
        self.a.clear_harmonics_tap();
        self.b.clear_harmonics_tap();
        self.route_harmonics_tap();
        if frames == 0 {
            return ClipStats::default();
        }

        let (ready_a, ready_b) = (self.a.ready(), self.b.ready());
        if ready_a == Readiness::Silent || ready_b == Readiness::Silent {
            self.a.skip(frames);
            self.b.skip(frames);
            return silence(out, out_frames, channels, tap, gain);
        }
        if ready_a == Readiness::Recovered || ready_b == Readiness::Recovered {
            self.reset_to(self.a.pos);
        }

        if !self.levels.moving()
            && let Some((db, seconds)) = self.queued_levels.take()
        {
            self.start_levels(db, seconds);
        }
        let Self {
            a,
            b,
            delay_a,
            delay_b,
            mix,
            weights,
            quantizer,
            quantizer_b,
            discard,
            limiter,
            fade,
            coef_a,
            coef_b,
            lvl_a,
            lvl_b,
            meter_gain,
            weights_out,
            weight_delay,
            weight_pos,
            overs,
            meter,
            cut,
            fall,
            volume_db: last_volume,
            gains,
            fixed_cut,
            knob_db,
            vol_in,
            dac_src,
            vol,
            levels,
            level_delays,
            ..
        } = self;
        let vol_in = *vol_in;
        let dac_src = *dac_src;
        if !levels.has_played() {
            reset_level_delays(level_delays, levels.gains());
        }
        let trims: [MatchTrim; 2] =
            std::array::from_fn(|k| levels.match_trim(k, level_delays[k].gains.len()));
        if knob_db.is_finite() {
            for (k, side) in [&mut *a, &mut *b].into_iter().enumerate() {
                side.harm_volume = *knob_db;
                if vol_in[k] {
                    side.match_trim = trims[k];
                }
            }
        }
        let measuring = meter.epoch() != 0;
        // One virtual DAC headroom for the pair, the output's store: the
        // need as the pair applies it, and a switch's fall, before the
        // stages run (a reference count for the block: no allocation).
        let store = Arc::clone(&a.dac);
        let learning = a.learning;
        let now = slots_db(gain.current());
        match cut.as_mut() {
            Some(cut) => {
                cut.sync(&store);
                fall.start_block(&store, cut.target_db(&now), learning);
                let need = cut.source_need_db(&now);
                for (k, side) in [&mut *a, &mut *b].into_iter().enumerate() {
                    if let Some(s) = side.source.as_mut().filter(|_| dac_src[k]) {
                        s.need_db = need;
                        s.excess_db = fall.excess_db();
                    }
                }
            }
            None => {
                // The fixed cut at the mix, a Harmonics side's Source cut
                // on top. Continue from the cut heard on the selected
                // side, or the active blend during a side fade.
                let knob = if knob_db.is_finite() { *knob_db } else { 0.0 };
                let source = [&mut *a, &mut *b].map(|side| match &mut side.source {
                    Some(s) => {
                        s.need_db = if s.auto {
                            store.max_need_db(channels)
                        } else {
                            0.0
                        };
                        s.excess_db = 0.0;
                        s.target_db(knob)
                    }
                    None => 0.0,
                });
                let heard = blended_cut_db(source, fade.value);
                fall.start_block(&store, gains.headroom_db + heard, learning);
            }
        }

        input.load(&mut a.planar, frames, channels);
        input.load(&mut b.planar, frames, channels);
        // Both sides' lanes go out before either side's own lane runs; the
        // workers are checked once, before A's take them.
        let idle = a.idle_lanes() | b.idle_lanes();
        a.start(frames, idle);
        b.start(frames, idle);
        let sources = [a.source, b.source];
        let a_out = a.finish(frames, out_frames);
        let b_out = b.finish(frames, out_frames);
        let (Some((a_buf, _)), Some((b_buf, _))) = (a_out, b_out) else {
            a.complete_feedback_block(frames);
            b.complete_feedback_block(frames);
            return silence(out, out_frames, channels, tap, gain);
        };
        delay_a.process(a_buf, out_frames);
        delay_b.process(b_buf, out_frames);
        let knob = if knob_db.is_finite() { *knob_db } else { 0.0 };
        // While a measurement runs, each side's loudest sample as it would
        // play alone ([`measure_sides`]).
        let mut side_peaks = [0.0; 2];

        // `auto`: each frame's peaks, then the cut at that frame's level
        // gains and volume (a peek at the volume ramp, which runs after the
        // mix), recomputed only while something moves.
        if let Some(cut) = cut.as_mut() {
            let volume_ramps = gain.is_ramping();
            let mut volume = *gain;
            let mut v = slots_db(gain.current());
            // The need may have snapped and a fall started with the block.
            let mut dirty = true;
            for i in 0..out_frames {
                let w = fade.next();
                let ([ga, gb], [ca, cb]) =
                    mix_levels(levels, level_delays, trims, vol_in, i, measuring);
                let rose = learning && cut.push(a_buf, b_buf, i, (ga, gb), &store);
                // The frame a rise or a fall ends on still moves the cut.
                let moving = cut.need.moving() || fall.active();
                cut.need.advance();
                fall.advance();
                if volume_ramps {
                    v = slots_db(volume.next_frame());
                }
                if dirty || rose || moving || volume_ramps {
                    cut.update(&v, fall.excess_db());
                    dirty = false;
                }
                weights[i] = w;
                // The shared cut on the plain sides (a Harmonics side
                // takes it at its Source point).
                let [a, b] = cut.side_lin;
                lvl_a[i] = ga * a;
                lvl_b[i] = gb * b;
                if measuring {
                    meter_gain[0][i] = ca * a;
                    meter_gain[1][i] = cb * b;
                }
                coef_a[i] = (1.0 - w) * lvl_a[i];
                coef_b[i] = w * lvl_b[i];
            }
            *last_volume = v;
            // The cut heard: the plain sides' at the mix, a Harmonics
            // side's at its Source point (the same need, so the same cut
            // at a centred balance).
            let mut heard = if cut.plain[0] || cut.plain[1] {
                cut.db
            } else {
                0.0
            };
            for k in 0..2 {
                if let Some(s) = sources[k].filter(|_| dac_src[k]) {
                    heard = heard.max(s.heard_db(knob));
                }
            }
            gains.headroom_db = heard;
            if learning {
                store.set_heard_db(heard);
            }
        } else {
            let mut excess = db_to_lin(-fall.excess_db());
            for i in 0..out_frames {
                let w = fade.next();
                let ([ga, gb], [ca, cb]) =
                    mix_levels(levels, level_delays, trims, vol_in, i, measuring);
                if fall.active() {
                    fall.advance();
                    excess = db_to_lin(-fall.excess_db());
                }
                weights[i] = w;
                let cut = *fixed_cut * excess;
                lvl_a[i] = ga * cut;
                lvl_b[i] = gb * cut;
                if measuring {
                    meter_gain[0][i] = ca * cut;
                    meter_gain[1][i] = cb * cut;
                }
                coef_a[i] = (1.0 - w) * lvl_a[i];
                coef_b[i] = w * lvl_b[i];
            }
            if learning {
                let source = sources.map(|s| s.map_or(0.0, |s| s.heard_db(knob)));
                let heard = blended_cut_db(source, fade.value);
                store.set_heard_db(gains.headroom_db + heard + fall.excess_db());
            }
        }
        let chain_peaks = match vol {
            None => {
                if measuring {
                    side_peaks = measure_sides(
                        [a_buf, b_buf],
                        out_frames,
                        [lvl_a, lvl_b],
                        *gain,
                        [None, None],
                        meter_gain,
                    );
                    meter.push_gains(a_buf, b_buf, out_frames, [&meter_gain[0], &meter_gain[1]]);
                }
                for (c, dst) in mix.iter_mut().enumerate() {
                    let ac = &a_buf[c];
                    let bc = &b_buf[c];
                    for (i, s) in dst[..out_frames].iter_mut().enumerate() {
                        *s = coef_a[i] * ac[i] + coef_b[i] * bc[i];
                    }
                }
                let chain_peaks = planar_peaks(mix, out_frames);
                gain.process_planar(mix, out_frames);
                chain_peaks
            }
            Some(v) => {
                // A Harmonics side's end: the caller's gain without the knob
                // where its stage carries it. Never a boost (as a single
                // chain's end).
                for (k, side) in v.side.iter_mut().enumerate() {
                    let Some(side) = side else { continue };
                    let scale = if vol_in[k] {
                        let knob = db_to_lin(knob);
                        if knob.is_finite() && knob > 0.0 {
                            1.0 / knob
                        } else {
                            0.0
                        }
                    } else {
                        1.0
                    };
                    let target = gain.target().map(|t| (t * scale).min(1.0));
                    side.end.set_targets(target, side.primed);
                    side.primed = true;
                }
                for c in 0..channels {
                    let (ac, bc) = (&a_buf[c], &b_buf[c]);
                    for i in 0..out_frames {
                        let (pa, pb) = (coef_a[i] * ac[i], coef_b[i] * bc[i]);
                        let mut rest = 0.0;
                        for (k, x) in [(0, pa), (1, pb)] {
                            match &mut v.side[k] {
                                Some(side) => side.mix[c][i] = x,
                                None => rest += x,
                            }
                        }
                        mix[c][i] = rest;
                    }
                }
                if measuring {
                    side_peaks = measure_sides(
                        [a_buf, b_buf],
                        out_frames,
                        [lvl_a, lvl_b],
                        *gain,
                        [0, 1].map(|k| v.side[k].as_ref().map(|s| s.end)),
                        meter_gain,
                    );
                    meter.push_gains(a_buf, b_buf, out_frames, [&meter_gain[0], &meter_gain[1]]);
                }
                gain.process_planar(mix, out_frames);
                for side in v.side.iter_mut().flatten() {
                    side.end.process_planar(&mut side.mix, out_frames);
                    for (m, l) in mix.iter_mut().zip(&side.mix) {
                        for (x, y) in m[..out_frames].iter_mut().zip(&l[..out_frames]) {
                            *x += y;
                        }
                    }
                }
                planar_peaks(mix, out_frames)
            }
        };
        let mut block_overs = [0.0; 2];
        let count = |overs: &mut [f64; 2], w: f64| {
            overs[0] += 1.0 - w;
            overs[1] += w;
        };
        if let Some(limiter) = limiter {
            make_chans!(limited, mix, channels, out_frames);
            // The frame that caused an event entered `age` frames earlier:
            // in this block, or still in the ring of the previous ones.
            let len = weight_delay.len();
            limiter.process_with(limited, |i, age| {
                let w = if age <= i {
                    weights[i - age]
                } else {
                    weight_delay[(*weight_pos + len - (age - i).min(len)) % len]
                };
                count(&mut block_overs, w);
            });
        }
        // The frames leaving the limiter entered it its latency earlier.
        if weight_delay.is_empty() {
            weights_out[..out_frames].copy_from_slice(&weights[..out_frames]);
        } else {
            for (out, &w) in weights_out[..out_frames]
                .iter_mut()
                .zip(&weights[..out_frames])
            {
                *out = std::mem::replace(&mut weight_delay[*weight_pos], w);
                *weight_pos = (*weight_pos + 1) % weight_delay.len();
            }
        }
        make_chans_ref!(inputs, mix, channels, out_frames);
        if let Some(tap) = tap {
            assert!(
                tap.len() >= out_frames * channels,
                "tap buffer too small: {} samples for {out_frames} frames x {channels}",
                tap.len()
            );
            for i in 0..out_frames {
                for (ch, chan) in inputs.iter().enumerate() {
                    tap[i * channels + ch] = chan[i] as f32;
                }
            }
        }
        let mut stats = match quantizer_b {
            None => {
                // One over per clipped frame, whatever the channels.
                let mut last_clip = usize::MAX;
                quantizer.process_with(inputs, &mut out[..out_frames * channels], |i| {
                    if i != last_clip {
                        last_clip = i;
                        count(&mut block_overs, weights_out[i]);
                    }
                })
            }
            Some(quantizer_b) => {
                // Runs of frames from one quantizer: B's where the frame's B
                // weight is at least one half. Both quantize every frame;
                // the other one's frames go to `discard`.
                let mut stats = ClipStats::default();
                let mut start = 0;
                while start < out_frames {
                    let from_b = weights_out[start] >= 0.5;
                    let end = weights_out[start..out_frames]
                        .iter()
                        .position(|&w| (w >= 0.5) != from_b)
                        .map_or(out_frames, |n| start + n);
                    let mut run: [&[f64]; MAX_CHANNELS] = [&[]; MAX_CHANNELS];
                    for (slot, chan) in run.iter_mut().zip(inputs.iter()) {
                        *slot = &chan[start..end];
                    }
                    let run = &run[..channels];
                    let (heard, other) = if from_b {
                        (&mut *quantizer_b, &mut *quantizer)
                    } else {
                        (&mut *quantizer, &mut *quantizer_b)
                    };
                    let samples = start * channels..end * channels;
                    let side = usize::from(from_b);
                    let mut last_clip = usize::MAX;
                    stats.merge(heard.process_with(run, &mut out[samples.clone()], |i| {
                        if i != last_clip {
                            last_clip = i;
                            block_overs[side] += 1.0;
                        }
                    }));
                    other.process(run, &mut discard[samples]);
                    start = end;
                }
                stats
            }
        };
        overs[0] += block_overs[0];
        overs[1] += block_overs[1];
        stats.chain_peak_ch = chain_peaks;
        stats.ab_overs = block_overs;
        stats.limiter = limiter.as_mut().map_or(
            audivane_protocol::LimiterStatus::default(),
            Limiter::take_status,
        );
        // Limiting (the cut is applied before the limiter): a measured
        // match must not lock on it silently. On either side: the one not
        // heard would be limited as much when selected.
        let ceiling = limiter.as_ref().map_or(0.0, Limiter::ceiling_dbfs);
        if stats.limiter.gain_reduction_db > LIMITED_DB
            || side_peaks
                .iter()
                .any(|&p| lin_to_db(p) - ceiling > LIMITED_DB)
        {
            meter.note_limited();
        }
        // The pair's virtual DAC headroom: the cut at the mix and the
        // output's need.
        if let Some(cut) = cut.as_mut() {
            let l = &mut stats.limiter;
            l.active = true;
            l.headroom_db = gains.headroom_db;
            l.learned_db = store.max_need_db(channels);
            l.events += std::mem::take(&mut cut.events);
        }
        // The Harmonics sides' virtual DAC headroom (their Source points).
        for side in [&mut *a, &mut *b] {
            if let Some((headroom_db, learned_db, events)) = side.take_source_status() {
                let l = &mut stats.limiter;
                l.active = true;
                l.headroom_db = l.headroom_db.max(headroom_db);
                l.learned_db = l.learned_db.max(learned_db);
                l.events += events;
            }
        }
        a.complete_feedback_block(frames);
        b.complete_feedback_block(frames);
        stats
    }

    /// A new stream: [`Self::reset_to`] at 0, and the virtual DAC headroom
    /// store it uses forgets the music.
    pub fn reset(&mut self) {
        self.a.dac.reset();
        self.reset_to(0);
    }

    /// [`Self::reset`], continuing the rational frame grid at `pos` (see
    /// [`Chain::reset_to`]).
    pub fn reset_to(&mut self, pos: u64) {
        if let Some(limiter) = &mut self.limiter {
            limiter.reset();
        }
        self.a.reset_to(pos);
        self.b.reset_to(pos);
        self.delay_a.reset();
        self.delay_b.reset();
        self.meter.reset();
        self.quantizer.reset();
        if let Some(q) = &mut self.quantizer_b {
            q.reset();
        }
        self.fade.reset_to(self.current.weight_b());
        // The cut follows the store again (a new stream resets it in
        // [`Self::reset`]).
        self.fall.clear();
        if let Some(cut) = &mut self.cut {
            cut.sync(&self.a.dac);
            cut.update(&self.volume_db, 0.0);
            self.gains.headroom_db = cut.db;
        }
        if let Some((db, seconds)) = self.queued_levels.take() {
            self.levels.set_levels_db(db, self.level_rate, 2, seconds);
        }
        self.levels.settle();
        self.trim_in_flight = false;
        reset_level_delays(&mut self.level_delays, self.levels.gains());
        self.weight_delay.fill(self.current.weight_b());
        self.weight_pos = 0;
    }

    /// Analytic offset (dB to apply to B) from two configs alone, via
    /// [`crate::ab_level::analytic_offset_db`]: DC block, EQ, crossfeed at
    /// [`crate::crossfeed::MATCHED_CORRELATION`], the harmonics stage's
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
                .map(crate::ab_level::config_conv_gain)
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
            AbOffset::Analytic(w) => crate::ab_level::analytic_offset_db(&ta, &tb, w),
            AbOffset::Fixed(db) => db,
        };
        Ok(AbGains::new(
            offset_db,
            level.headroom,
            Some([ta.peak_gain_db(), tb.peak_gain_db()]),
        ))
    }
}

fn reset_level_delays(delays: &mut [MatchDelay; 2], [a, b, ca, cb]: [f64; 4]) {
    delays[0].reset(a / ca);
    delays[1].reset(b / cb);
}

/// The knob has already applied its trim at the correct sample. Keep the
/// actual trim history for the meter, and apply calibration now on both sides.
#[inline]
fn mix_levels(
    levels: &mut CalibrationRamp<4>,
    delays: &mut [MatchDelay; 2],
    trims: [MatchTrim; 2],
    vol_in: [bool; 2],
    frame: usize,
    measuring: bool,
) -> ([f64; 2], [f64; 2]) {
    let [a, b, ca, cb] = levels.next_frame();
    let mut playback = [a, b];
    let mut meter = [ca, cb];
    for k in 0..2 {
        if vol_in[k] {
            let trim = delays[k].next(trims[k].gain(frame));
            playback[k] = meter[k];
            if measuring {
                meter[k] /= trim.max(f64::MIN_POSITIVE);
            }
        }
    }
    (playback, meter)
}

/// Finish each side's meter gain by removing the master volume while
/// retaining its calibration and headroom. Also return each side's peak
/// as it would play alone, including volume and level match.
fn measure_sides(
    bufs: [&[Vec<f64>]; 2],
    frames: usize,
    lvl: [&[f64]; 2],
    mut volume: StereoGainRamp,
    mut ends: [Option<StereoGainRamp>; 2],
    meter_gain: &mut [Vec<f64>; 2],
) -> [f64; 2] {
    let mut peaks = [0.0_f64; 2];
    for i in 0..frames {
        let vol = volume.next_frame();
        for k in 0..2 {
            let (play, applied) = match &mut ends[k] {
                Some(end) => {
                    let e = end.next_frame();
                    (e, e[2] / vol[2])
                }
                None => (vol, 1.0),
            };
            let g = applied * meter_gain[k][i];
            meter_gain[k][i] = if g.is_finite() && g > 0.0 { g } else { 1.0 };
            for (c, chan) in bufs[k].iter().enumerate() {
                let p = (chan[i] * lvl[k][i] * play[c.min(2)]).abs();
                if p.is_finite() {
                    peaks[k] = peaks[k].max(p);
                }
            }
        }
    }
    peaks
}

/// The amplitude-weighted Source cut during a side fade.
fn blended_cut_db([a, b]: [f64; 2], weight_b: f64) -> f64 {
    if weight_b == 0.0 || a == b {
        a
    } else if weight_b == 1.0 {
        b
    } else {
        -lin_to_db((1.0 - weight_b) * db_to_lin(-a) + weight_b * db_to_lin(-b))
    }
}
