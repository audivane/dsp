//! The single chain's f64 pipeline: build, block start and finish, and the
//! worker split.

use super::overlap::{StageOverlap, stage_wall};
use super::tail::{ChannelTail, HarmonicTail, SplitTail, TailLane};
use super::tap::{HarmTap, mono_into, touched_vec};
use super::upstream::{Outgoing, fade_in};
use super::{ChainError, MAX_CHANNELS, StageTiming};
use crate::ab_level::{ConvTerm, SideTerms};
use crate::binaural::BinauralSet;
use crate::biquad::Eq;
use crate::conv::Convolver;
use crate::crossfeed::Crossfeed;
use crate::dac_headroom::{DacHeadroom, stepped_need_db};
use crate::dc_block::DcBlock;
use crate::fade_bound::FadeBound;
use crate::harmonics::Harmonics;
use crate::harmonics::process::CircuitTiming;
use crate::harmonics_circuit::FeedbackWork;
use crate::matrix::{ConvIrs, MatrixConvolver};
use crate::pitch::PitchShifter;
use crate::presets::UpsamplerRuntime;
use crate::workers::{Lane, LanePool};
use crate::{Complex64, Stage, db_to_lin};
use audivane_protocol::{ChainConfig, RateRatio};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The f64 part of one chain: DC block → pitch → crossfeed → EQ →
/// convolution → upsampler → harmonics, with all scratch.
pub(super) struct Pipeline {
    pub(super) channels: usize,
    /// Input rate (the workers' deadline is in its blocks).
    pub(super) sample_rate: u32,
    pub(super) ratio: RateRatio,
    /// Input frames processed since construction or reset, modulo
    /// `ratio.down` (the position on the rational frame grid).
    pub(super) pos: u64,
    pub(super) dc_block: Option<DcBlock>,
    pub(super) pitch: Option<PitchShifter>,
    pub(super) crossfeed: Option<Crossfeed>,
    pub(super) eq: Option<Eq>,
    pub(super) conv: Option<Convolver>,
    /// The convolution as a filter matrix (instead of `conv`). It couples
    /// the channels: on a split pipeline it stays whole, with the EQ before
    /// it, and runs in [`Pipeline::start`].
    pub(super) matrix: Option<MatrixConvolver>,
    pub(super) up: Option<Box<dyn UpsamplerRuntime>>,
    pub(super) fractional_rung: Option<u32>,
    pub(super) upsampler_hash: u64,
    pub(super) upsampler_callback: crate::design::budget::Callback,
    pub(super) swap_load: f64,
    pub(super) harmonics: Option<Harmonics>,
    pub(super) stage_timing: Option<StageTiming>,
    pub(super) class_ab_work_cap: Option<audivane_protocol::ipc::ClassAbWorkCap>,
    /// The circuits' clip and fallback totals (`None`: no circuit).
    pub(super) circuit_counts: Option<std::sync::Arc<crate::harmonics_circuit::CircuitCounts>>,
    /// The harmonics stage's peak bounds (one per layer in series; empty
    /// without the stage, [`Harmonics::peak_bounds`]), kept for the A/B
    /// headroom after [`Pipeline::split`] moved the stage into the lanes.
    pub(super) harmonics_peaks: Vec<crate::harmonics::LayerReach>,
    /// The harmonics output stage's L1 norm ([`Harmonics::output_l1`]).
    pub(super) harmonics_l1: f64,
    /// The effective master volume the harmonics stage's drive follows
    /// ([`super::Chain::set_harmonics_master_volume`]; NaN: none set yet),
    pub(super) harm_volume: f64,
    /// The A/B trim at the physical knob for this block.
    pub(super) match_trim: crate::harmonics_volume::MatchTrim,
    /// The level the stage's knob plays, dB: `harm_volume`, or 0 dB with
    /// the volume after the path.
    pub(super) stage_volume: f64,
    /// The wired Harmonics path's Source point (the virtual DAC,
    /// [`crate::harmonics_volume`]); `None` without one.
    pub(super) source: Option<SourceState>,
    /// The output's virtual DAC headroom ([`crate::dac_headroom`]): the
    /// pipeline's own until the output attaches its store
    /// ([`Self::attach_headroom`]).
    pub(super) dac: Arc<DacHeadroom>,
    /// The store the pipeline was built with, kept once another is attached
    /// (dropped with the pipeline, off the audio thread).
    dac_own: Option<Arc<DacHeadroom>>,
    /// The chain is audible: it may raise the need and count steps.
    pub(super) learning: bool,
    /// The live tap of the harmonics stage ([`super::HarmonicsTap`]); `None`
    /// without the stage.
    pub(super) harm_tap: Option<HarmTap>,
    /// Interleaved input is deinterleaved here, at the source rate.
    pub(super) planar: Vec<Vec<f64>>,
    /// Upsampler output (only allocated when `up` is `Some`).
    pub(super) upsampled: Vec<Vec<f64>>,
    /// Total delay in output frames.
    pub(super) latency_out: usize,
    /// The convolution's own delay, input frames: its IRs' bulk delay
    /// ([`ConvIrs::bulk_delay`]) plus the convolver's partition block. 0
    /// without convolution.
    pub(super) conv_latency: usize,
    /// [`Self::latency_out`] plus how long the convolution still rings
    /// after it (its IR), output frames: what the stream-end flush feeds.
    pub(super) tail_out: usize,
    /// The stages after crossfeed, split into per-channel lanes for the
    /// channel workers ([`Pipeline::split`]). Shared Harmonics stays here
    /// and runs on the whole output block.
    pub(super) split: Option<SplitTail>,
    /// The pipeline runs a convolution (whole or in the lanes), and the
    /// bytes of its state ([`Pipeline::inherit_filter_state`] copies them).
    pub(super) has_conv: bool,
    pub(super) conv_bytes: usize,
    /// The convolution's state is all zeros: nothing has run through it
    /// since construction or the last reset. [`Self::reset_to`] then
    /// leaves it (clearing a long IR's state takes milliseconds).
    pub(super) conv_clean: bool,
    /// The convolution's fade bound ([`FadeBound`]); `None` without a
    /// convolution or with one too long to measure (no upstream takeover).
    pub(super) fade_bound: Option<Arc<FadeBound>>,
    /// The EQ's response per channel at the bound's fine points (all ones
    /// without an EQ; empty without a bound, or with an EQ section too
    /// narrow for them, [`crate::fade_bound::eq_resolved`]): an edit's
    /// size at a takeover.
    pub(super) up_resp: Vec<Vec<Complex64>>,
    /// The edit's size per channel and band at a takeover (`channels x
    /// BANDS`, allocated with the bound).
    pub(super) edit_buf: Vec<f64>,
    /// The last takeover's fade, input frames, and its bound (FS).
    pub(super) fade_chosen: Option<(usize, f64)>,
    /// The last takeover's hold before its ramp, input frames.
    pub(super) fade_hold: usize,
    /// The slowest time constant (input frames) of the stages before the
    /// convolution that start fresh: all of them until
    /// [`Self::inherit_filter_state`] takes some over.
    pub(super) fresh_decay: f64,
    /// An upstream edit's outgoing stages, run beside this pipeline's own
    /// while the fade before the convolution lasts
    /// ([`Pipeline::take_over_upstream`]).
    pub(super) out: Outgoing,
    /// The outgoing stages' signal during that fade, `channels` x
    /// `max_block` (allocated with a convolution, empty without one).
    pub(super) fade_buf: Vec<Vec<f64>>,
}

impl Pipeline {
    pub(super) fn set_harmonics_tap(&mut self, on: bool) {
        if let Some(t) = &mut self.harm_tap {
            if on && !t.on {
                t.clear_rings();
            }
            t.on = on;
            if !on {
                t.frames = 0;
            }
        }
    }

    /// Mark the tap empty (a block that does not reach the stage).
    pub(super) fn clear_harmonics_tap(&mut self) {
        if let Some(t) = &mut self.harm_tap {
            t.frames = 0;
        }
    }

    /// Worker deadline misses and inline fallbacks that exceeded the budget.
    pub(super) fn late_blocks(&self) -> u64 {
        self.split.as_ref().map_or(0, |s| s.late)
    }

    /// Charge the feedback fallback once, after the block's output is ready.
    pub(super) fn complete_feedback_block(&mut self, frames: usize) {
        let Some(split) = &mut self.split else { return };
        let work = std::mem::take(&mut split.feedback_work);
        if work == FeedbackWork::TimedOut
            || work == FeedbackWork::InlineFallback
                && split.period_start.elapsed().as_secs_f64()
                    >= frames as f64 / f64::from(self.sample_rate)
        {
            split.pool.note_late();
            split.late += 1;
        }
    }
}

/// What a pipeline can do with the next block ([`Pipeline::ready`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Readiness {
    Ready,
    /// Back from a stall: reset the chain, then run the block.
    Recovered,
    /// Play silence (still stalled, or poisoned by a panic).
    Silent,
}

impl Pipeline {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        config: &ChainConfig,
        sample_rate: u32,
        channels: usize,
        max_block: usize,
        irs: Option<ConvIrs>,
        ratio: RateRatio,
        binaural: Option<&BinauralSet>,
        upsampler_pipelines: usize,
    ) -> Result<Self, ChainError> {
        let sr = f64::from(sample_rate);

        let dc_block = match config.dc_block.as_ref().filter(|d| d.is_active()) {
            Some(cfg) => Some(DcBlock::try_new(cfg, sr, channels).map_err(ChainError::DcBlock)?),
            None => None,
        };

        let pitch = if config.pitch.is_active() {
            Some(
                PitchShifter::try_new(
                    sample_rate,
                    channels,
                    max_block,
                    config.pitch.effective_cents(),
                    config.pitch.quality,
                )
                .map_err(|e| ChainError::Pitch(e.to_string()))?,
            )
        } else {
            None
        };

        let crossfeed = match config.crossfeed.as_ref().filter(|c| c.is_active()) {
            Some(cfg) => Some(
                Crossfeed::try_new_with(cfg, sr, channels, max_block, binaural)
                    .map_err(ChainError::Crossfeed)?,
            ),
            None => None,
        };

        let eq = config
            .eq
            .as_ref()
            .map(|p| Eq::new(p, sr, channels))
            .transpose()
            .map_err(ChainError::Eq)?;

        // How an upstream edit's fade at the convolution's input can pass
        // both settings' (measured here, off the audio thread, cached), and
        // the EQ's response it is weighed by at a takeover.
        let conv_on = config.convolution.iter().any(|c| c.enabled);
        let fade_bound = irs
            .as_ref()
            .filter(|_| conv_on)
            .and_then(|irs| FadeBound::of(irs, channels, sample_rate));
        let resolved = config
            .eq
            .as_ref()
            .is_none_or(crate::fade_bound::eq_resolved);
        let up_resp = if fade_bound.is_some() && resolved {
            let freqs = crate::fade_bound::fine_grid(sample_rate);
            (0..channels)
                .map(|ch| {
                    freqs
                        .iter()
                        .map(|&f| {
                            eq.as_ref()
                                .map_or(Complex64::new(1.0, 0.0), |e| e.response_channel(ch, f))
                        })
                        .collect()
                })
                .collect()
        } else {
            Vec::new()
        };

        let mut conv_bulk = 0;
        let (conv, matrix) = if conv_on {
            let irs = irs.ok_or(ChainError::MissingIr)?;
            conv_bulk = irs.bulk_delay();
            match irs {
                ConvIrs::Channels(irs) => {
                    if irs.is_empty() || irs.iter().any(|ir| ir.is_empty()) {
                        return Err(ChainError::EmptyIr);
                    }
                    if irs.len() != 1 && irs.len() != channels {
                        return Err(ChainError::IrCount {
                            irs: irs.len(),
                            channels,
                        });
                    }
                    let max_len = irs.iter().map(Vec::len).max().unwrap_or(0);
                    if max_len > crate::conv::MAX_COMBINED_IR_TAPS {
                        return Err(ChainError::IrTooLong {
                            taps: max_len,
                            max: crate::conv::MAX_COMBINED_IR_TAPS,
                        });
                    }
                    (Some(Convolver::new(&irs, channels, max_block)), None)
                }
                ConvIrs::Matrix(m) => {
                    if m.channels() != channels {
                        return Err(ChainError::Matrix(format!(
                            "a {0}x{0} filter matrix on {channels} channels",
                            m.channels()
                        )));
                    }
                    if m.entries().next().is_none() {
                        return Err(ChainError::Matrix("a filter matrix has no entries".into()));
                    }
                    if m.entries().any(|(_, _, ir)| ir.is_empty()) {
                        return Err(ChainError::EmptyIr);
                    }
                    if m.max_len() > crate::conv::MAX_COMBINED_IR_TAPS {
                        return Err(ChainError::IrTooLong {
                            taps: m.max_len(),
                            max: crate::conv::MAX_COMBINED_IR_TAPS,
                        });
                    }
                    (None, Some(MatrixConvolver::new(&m, max_block)))
                }
            }
        } else {
            (None, None)
        };

        // The upsampler: its design checked, designed and built for this
        // rate (none at a unity ratio).
        let (up, upsampler_callback, upsampler_hash) = if ratio.is_unity() {
            (None, crate::design::budget::Callback::None, 0)
        } else {
            let named = crate::design::Named::of(&config.upsampler)
                .map_err(|e| ChainError::Upsampler(e.to_string()))?;
            let cx = crate::design::BuildContext {
                source_rate: sample_rate,
                ratio,
                channels,
                max_block,
                pipelines: upsampler_pipelines.max(2),
                output: config.output,
                workspace: crate::design::budget::design_workspace(),
            };
            crate::design::upsampler::upsampler_path(&named, &cx, 0.0, upsampler_pipelines == 0)
                .map_err(|e| ChainError::Upsampler(e.to_string()))?
        };

        // Pitch, crossfeed and convolution run at the input rate: their
        // delays in output frames are scaled by the ratio. Harmonics run at
        // the output rate. The sum is rounded once, to the nearest frame.
        let output_rate = f64::from(ratio.output_rate(sample_rate).ok_or_else(|| {
            ChainError::Upsampler(format!(
                "{sample_rate} Hz x {ratio} is not a whole output rate"
            ))
        })?);
        let mut harmonics = match config.harmonics.as_ref().filter(|h| h.is_active()) {
            Some(cfg) => {
                let mut h = Harmonics::try_new(cfg, output_rate, channels)
                    .map_err(ChainError::Harmonics)?;
                // Playback: the Source point is the virtual DAC's output.
                h.set_source_clip(true);
                Some(h)
            }
            None => None,
        };
        let circuit_counts = harmonics.as_mut().and_then(|h| {
            let counts = std::sync::Arc::default();
            h.share_circuit_counts(&counts).then_some(counts)
        });
        let input_rate_latency = dc_block.as_ref().map_or(0, Stage::latency_frames)
            + pitch.as_ref().map_or(0, Stage::latency_frames)
            + crossfeed.as_ref().map_or(0, Stage::latency_frames)
            + conv.as_ref().map_or(0, Stage::latency_frames)
            + matrix.as_ref().map_or(0, Stage::latency_frames);
        let conv_latency = if conv.is_some() || matrix.is_some() {
            conv.as_ref().map_or(0, Stage::latency_frames)
                + matrix.as_ref().map_or(0, Stage::latency_frames)
                + conv_bulk
        } else {
            0
        };
        let up_latency = up.as_ref().map_or(0.0, |u| u.latency_out_exact());
        let harmonics_latency = harmonics.as_ref().map_or(0, Stage::latency_frames);
        let latency_exact =
            input_rate_latency as f64 * ratio.as_f64() + up_latency + harmonics_latency as f64;
        let ir_tail = conv.as_ref().map_or(0, Convolver::ir_tail_frames)
            + matrix.as_ref().map_or(0, MatrixConvolver::ir_tail_frames)
            + crossfeed.as_ref().map_or(0, Crossfeed::ir_tail_frames);
        // The ordered path's resampling FIRs extend as far past their
        // center delays as they do before them, including layer spans.
        let ordered = config
            .harmonics
            .as_ref()
            .is_some_and(|h| h.active_circuits().next().is_some());
        let ordered_fir_tail = usize::from(ordered) * harmonics_latency;
        let tail_exact = latency_exact + ir_tail as f64 * ratio.as_f64() + ordered_fir_tail as f64;
        let upsampled = if up.is_some() {
            vec![vec![0.0; ratio.max_frames_out(max_block)]; channels]
        } else {
            Vec::new()
        };

        let has_conv = conv.is_some() || matrix.is_some();
        let fresh_decay = eq
            .as_ref()
            .map_or(0.0, Eq::decay_frames)
            .max(dc_block.as_ref().map_or(0.0, DcBlock::decay_frames));
        let conv_bytes = conv.as_ref().map_or(0, Convolver::state_bytes)
            + matrix.as_ref().map_or(0, MatrixConvolver::state_bytes)
            + crossfeed.as_ref().map_or(0, Crossfeed::state_bytes);
        Ok(Self {
            channels,
            sample_rate,
            ratio,
            pos: 0,
            dc_block,
            pitch,
            crossfeed,
            eq,
            conv,
            matrix,
            fractional_rung: up.as_ref().and_then(|up| up.fractional_rung()),
            upsampler_hash,
            upsampler_callback,
            swap_load: 0.0,
            up,
            stage_timing: config
                .harmonics
                .as_ref()
                .filter(|h| {
                    // Auto circuits, and circuits with a floor above Low
                    // (the overload notice names them when they are late).
                    h.active_circuits().any(|(_, c)| {
                        c.solver_rate.is_adaptive()
                            || c.model.min_solver_rate()
                                != audivane_protocol::CircuitSolverRate::Low
                    })
                })
                .map(|_| StageTiming::default()),
            class_ab_work_cap: config
                .harmonics
                .as_ref()
                .filter(|h| {
                    h.active_circuits().any(|(_, c)| {
                        matches!(c.model, audivane_protocol::CircuitModel::SsFeedback(_))
                            && crate::harmonics_circuit::at_solver_floor(
                                &c.model,
                                c.solver_rate,
                                output_rate,
                            )
                    })
                })
                .map(|_| Default::default()),
            circuit_counts,
            harmonics_peaks: harmonics
                .as_ref()
                .map_or_else(Vec::new, Harmonics::peak_bounds),
            harmonics_l1: harmonics.as_ref().map_or(1.0, Harmonics::output_l1),
            // Until told otherwise, the knob is where the stage was built.
            harm_volume: config
                .harmonics
                .as_ref()
                .and_then(|h| h.volume_db)
                .filter(|v| v.is_finite())
                .unwrap_or(0.0),
            match_trim: Default::default(),
            stage_volume: f64::NAN,
            source: harmonics
                .as_ref()
                .filter(|h| h.has_source_point())
                .map(|h| SourceState {
                    place: if !config.harmonics.as_ref().is_some_and(|c| c.volume_inside()) {
                        KnobPlace::After
                    } else if h.knob_at_source() {
                        KnobPlace::Source
                    } else {
                        KnobPlace::Stage
                    },
                    auto: config.limiter.mode == audivane_protocol::LimiterMode::AutoHeadroom,
                    need_db: 0.0,
                    excess_db: 0.0,
                    headroom_db: 0.0,
                    events: 0,
                    gives_back: h.knob_at_source()
                        && config.harmonics.as_ref().is_some_and(|c| c.volume_inside()),
                    clips: 0,
                }),
            dac: DacHeadroom::new_shared(),
            dac_own: None,
            learning: true,
            harm_tap: harmonics.as_ref().map(|h| {
                let len = if ratio.is_unity() {
                    max_block
                } else {
                    ratio.max_frames_out(max_block)
                };
                HarmTap::new(len, h.linear_gain(), channels, h.latency_frames())
            }),
            harmonics,
            planar: vec![vec![0.0; max_block]; channels],
            upsampled,
            latency_out: (latency_exact + 0.5).floor() as usize,
            conv_latency,
            tail_out: tail_exact.ceil() as usize,
            split: None,
            has_conv,
            conv_bytes,
            conv_clean: true,
            edit_buf: if up_resp.is_empty() {
                Vec::new()
            } else {
                vec![0.0; channels * crate::fade_bound::BANDS]
            },
            fade_bound,
            up_resp,
            fade_chosen: None,
            fade_hold: 0,
            fresh_decay,
            out: Outgoing::default(),
            // Written first on the audio thread, in a fade: touched now.
            fade_buf: if has_conv {
                (0..channels).map(|_| touched_vec(max_block)).collect()
            } else {
                Vec::new()
            },
        })
    }

    /// Move independent stages after crossfeed into per-channel lanes run
    /// by the pool and the audio thread ([`super::Chain::attach_workers`]).
    /// A filter matrix keeps the EQ and convolution whole before the
    /// lanes. Harmonics with shared state and its headroom stay whole
    /// after the lanes. Returns false when there is no lane work or when
    /// the upsampler cannot split.
    pub(super) fn split(&mut self, pool: &Arc<LanePool>, feedback_workers: bool) -> bool {
        let channels = self.channels;
        let lanes = channels.min(pool.workers() + 1).min(64);
        // A filter matrix couples the channels: it and the EQ before it
        // stay whole and run in `start`, the lanes take the rest.
        let whole_eq = self.matrix.is_some();
        let joint_harmonics = self
            .harmonics
            .as_ref()
            .is_some_and(Harmonics::shares_channel_state);
        let has_tail = (self.eq.is_some() && !whole_eq)
            || self.conv.is_some()
            || self.up.is_some()
            || (!joint_harmonics && self.harmonics.is_some());
        if self.split.is_some() || lanes < 2 || !has_tail {
            return false;
        }
        let mut ups = match &mut self.up {
            Some(up) => match up.split_channels() {
                Some(parts) => {
                    assert_eq!(parts.len(), channels, "upsampler split per channel");
                    parts.into_iter().map(Some).collect()
                }
                None => return false,
            },
            None => Vec::new(),
        };
        self.up = None;
        let mut eqs = if whole_eq {
            None
        } else {
            self.eq.take().map(|mut e| e.split_channels().into_iter())
        };
        let mut convs = self.conv.take().map(|mut c| c.split_channels().into_iter());
        let mut harms = if joint_harmonics {
            None
        } else {
            self.harmonics
                .take()
                .map(|mut h| h.split_channels().into_iter())
        };
        let mut tails = Vec::with_capacity(channels);
        for c in 0..channels {
            tails.push(ChannelTail {
                eq: eqs.as_mut().and_then(Iterator::next),
                out_eq: None,
                out_input: if self.has_conv {
                    touched_vec(self.planar[c].len())
                } else {
                    Vec::new()
                },
                fade: None,
                conv: convs.as_mut().and_then(Iterator::next),
                up: ups.get_mut(c).and_then(Option::take),
                timed: self.stage_timing.is_some(),
                up_time: Duration::ZERO,
                harm: HarmonicTail {
                    harmonics: harms.as_mut().and_then(Iterator::next),
                    circuit_time: CircuitTiming::default(),
                    tap: false,
                    tap_in: self
                        .harm_tap
                        .as_ref()
                        .map_or_else(Vec::new, |t| touched_vec(t.input.len())),
                    tap_out: self
                        .harm_tap
                        .as_ref()
                        .map_or_else(Vec::new, |t| touched_vec(t.output.len())),
                    tap_scale: 1.0 / channels as f64,
                },
                input: vec![0.0; self.planar[c].len()],
                output: self
                    .upsampled
                    .get(c)
                    .map_or_else(Vec::new, |u| vec![0.0; u.len()]),
            });
        }
        let mut tails = tails.into_iter();
        let lanes = (0..lanes)
            .map(|k| {
                let n = (k + 1) * channels / lanes - k * channels / lanes;
                Lane::new(TailLane {
                    tails: tails.by_ref().take(n).collect(),
                    frames: 0,
                    out_frames: 0,
                    time_completion: false,
                    timing: None,
                })
            })
            .collect();
        if feedback_workers
            && joint_harmonics
            && let Some(harmonics) = &mut self.harmonics
        {
            let frames = self.upsampled.first().unwrap_or(&self.planar[0]).len();
            harmonics.attach_feedback_workers(pool, frames);
        }
        self.split = Some(SplitTail {
            pool: Arc::clone(pool),
            overlap: None,
            follower: None,
            lanes,
            submitted: 0,
            deadline: Instant::now(),
            stalled: false,
            period_start: Instant::now(),
            feedback_work: FeedbackWork::Normal,
            late: 0,
        });
        true
    }

    pub(super) fn overlap_block_frames(&self) -> Option<usize> {
        self.split
            .as_ref()?
            .overlap
            .as_ref()
            .map(|o| o.block_frames)
    }

    pub(super) fn enable_stage_overlap(
        &mut self,
        pool: &Arc<LanePool>,
        block_frames: usize,
    ) -> bool {
        let Some(split) = &mut self.split else {
            return false;
        };
        if self.channels != 2
            || !self.conv_clean
            || self.ratio.up <= self.ratio.down
            || self.harm_tap.is_none()
            || pool.workers() < 2
            || Arc::ptr_eq(pool, &split.pool)
            || block_frames == 0
            || split.overlap.is_some()
        {
            return false;
        }
        let delay = self.ratio.max_frames_out(block_frames);
        let [left, right] = split.lanes.as_mut_slice() else {
            return false;
        };
        let timed = self.stage_timing.is_some();
        let jobs = [left, right].map(|lane| {
            let job = lane.get_mut().expect("a fresh pipeline owns its lanes");
            job.time_completion = timed;
            job
        });
        let tails = self.harmonics.is_none().then(|| {
            jobs.map(|job| {
                let tail = &mut job.tails[0].harm;
                HarmonicTail {
                    harmonics: tail.harmonics.take(),
                    circuit_time: CircuitTiming::default(),
                    tap: false,
                    tap_in: std::mem::take(&mut tail.tap_in),
                    tap_out: std::mem::take(&mut tail.tap_out),
                    tap_scale: tail.tap_scale,
                }
            })
        });
        split.overlap = Some(StageOverlap::new(pool, block_frames, delay, tails, timed));
        self.latency_out += delay;
        self.tail_out += delay;
        true
    }

    /// The lanes of this pipeline whose workers are idle now, as a bit mask
    /// (bit `k` for lane `k`). A lane whose worker is still busy (with a late
    /// job) runs on the audio thread instead.
    pub(super) fn idle_lanes(&self) -> u64 {
        self.split.as_ref().map_or(0, |s| {
            (1..s.lanes.len())
                .filter(|&k| s.pool.is_idle(k - 1))
                .fold(0, |m, k| m | 1 << k)
        })
    }

    /// Whether the next block can run: always without workers.
    pub(super) fn ready(&self) -> Readiness {
        let Some(split) = &self.split else {
            return Readiness::Ready;
        };
        // Idle first: a lane's return publishes its poison flag, so a late
        // lane that panicked is seen poisoned the moment it is seen back.
        let idle = split.all_idle();
        if idle && split.poisoned() {
            Readiness::Silent
        } else if !split.stalled {
            Readiness::Ready
        } else if idle {
            Readiness::Recovered
        } else {
            Readiness::Silent
        }
    }

    /// Advance the frame grid over a block without running it (silence).
    pub(super) fn skip(&mut self, frames: usize) -> usize {
        let out_frames = self.output_frames(frames);
        self.pos = (self.pos + frames as u64) % u64::from(self.ratio.down);
        out_frames
    }

    /// Output frames the next `process(frames)` produces.
    pub(super) fn output_frames(&self, frames: usize) -> usize {
        self.ratio.frames_out(self.pos, frames)
    }

    /// The stages the A/B level terms read ([`crate::ab_level`]).
    pub(super) fn level_terms<'a>(
        &'a self,
        config: &'a ChainConfig,
        output_rate: f64,
        conv: ConvTerm,
        upsampler: Option<crate::ab_level::PowerSpectrum>,
        analytic: bool,
    ) -> Result<SideTerms<'a>, ChainError> {
        // The harmonics simulation feeds only the analytic offset: its
        // small-signal gain through the circuit and the output calibration
        // (the knob is each side's own, applied at its volume point).
        let harmonics_db = match config.harmonics.as_ref() {
            Some(h) if analytic => Harmonics::small_signal_loudness_db_at(h, output_rate)
                .map_err(ChainError::Harmonics)?,
            _ => 0.0,
        };
        Ok(SideTerms {
            sample_rate: f64::from(self.sample_rate),
            dc: self.dc_block.as_ref(),
            crossfeed: self.crossfeed.as_ref(),
            eq: self.eq.as_ref(),
            eq_profile: config.eq.as_ref(),
            conv,
            upsampler,
            harmonics_gain: db_to_lin(harmonics_db),
            harmonics_peaks: &self.harmonics_peaks,
            harmonics_l1: self.harmonics_l1,
        })
    }

    /// The first part of a block: the stages before the split point (DC
    /// block, pitch, crossfeed) on the first `frames` samples of `planar`
    /// and, on a split pipeline, the lanes in `idle` handed to their
    /// workers. Returns the block's output frames, [`Self::output_frames`]
    /// `(frames)`; [`Self::finish`] runs the rest.
    pub(super) fn start(&mut self, frames: usize, idle: u64) -> usize {
        let out_frames = self.output_frames(frames);
        self.sync_source_point();
        if let (Some(harm), Some(level)) = (&mut self.harmonics, self.class_ab_work_cap) {
            harm.set_class_ab_work_cap(level);
        }
        self.conv_clean = false;
        self.pos = (self.pos + frames as u64) % u64::from(self.ratio.down);
        let Self {
            dc_block,
            pitch,
            crossfeed,
            eq,
            matrix,
            planar,
            channels,
            split,
            sample_rate,
            harm_tap,
            out,
            fade_buf,
            ..
        } = self;
        if let Some(split) = split {
            split.period_start = Instant::now();
            split.feedback_work = FeedbackWork::Normal;
        }
        if let Some(t) = harm_tap.as_mut() {
            t.frames = 0;
        }

        // An upstream edit's fade: the outgoing stages on the same input.
        if out.active {
            for (b, p) in fade_buf.iter_mut().zip(planar.iter()).take(*channels) {
                b[..frames].copy_from_slice(&p[..frames]);
            }
            if let Some(dc) = &mut out.dc_block {
                make_chans!(chans, fade_buf, *channels, frames);
                dc.process(chans);
            }
            if let Some(cf) = &mut out.crossfeed {
                make_chans!(chans, fade_buf, *channels, frames);
                cf.process(chans);
            }
        }
        if let Some(dc) = dc_block {
            make_chans!(chans, planar, *channels, frames);
            dc.process(chans);
        }
        if let Some(pitch) = pitch {
            make_chans!(chans, planar, *channels, frames);
            pitch.process(chans);
        }
        if let Some(cf) = crossfeed {
            make_chans!(chans, planar, *channels, frames);
            cf.process(chans);
        }
        // A split pipeline keeps a filter matrix (and the EQ before it)
        // whole, here; unsplit, both run in `finish`.
        if split.is_some() && matrix.is_some() {
            if let Some(eq) = eq {
                make_chans!(chans, planar, *channels, frames);
                eq.process(chans);
            }
            fade_in(out, fade_buf, planar, *channels, frames);
            if let Some(m) = matrix {
                make_chans!(chans, planar, *channels, frames);
                m.process(chans);
            }
        }
        if let Some(split) = split {
            let start = split.overlap.is_some().then(Instant::now);
            let tap = harm_tap.as_ref().is_some_and(|t| t.on);
            if let Some(overlap) = &mut split.overlap {
                overlap.started_at = self.stage_timing.as_ref().and(start);
                overlap.start(
                    &split.pool,
                    out_frames,
                    self.stage_volume,
                    tap,
                    self.class_ab_work_cap,
                );
            }
            split.submitted = 0;
            // Without a matrix the fade runs in the lanes, after each
            // channel's EQ (the outgoing branch's signal goes with it).
            let fade = if matrix.is_none() {
                out.advance(frames)
            } else {
                None
            };
            let mut c = 0;
            for (k, lane) in split.lanes.iter_mut().enumerate() {
                let job = lane.get_mut().expect("a ready pipeline holds every lane");
                for tail in &mut job.tails {
                    tail.input[..frames].copy_from_slice(&planar[c][..frames]);
                    tail.fade = fade.filter(|_| tail.out_input.len() >= frames);
                    if tail.fade.is_some() {
                        tail.out_input[..frames].copy_from_slice(&fade_buf[c][..frames]);
                    }
                    tail.harm.tap = tap;
                    if let Some(h) = &mut tail.harm.harmonics {
                        h.set_volume_with_trim(self.stage_volume, self.match_trim);
                        if let Some(level) = self.class_ab_work_cap {
                            h.set_class_ab_work_cap(level);
                        }
                    }
                    c += 1;
                }
                job.frames = frames;
                job.out_frames = out_frames;
                let submitted = match &split.overlap {
                    Some(overlap) => {
                        let pool = &overlap.upsampler_pool;
                        pool.is_idle(k) && pool.submit(k, lane)
                    }
                    None => {
                        k > 0
                            && idle & (1 << k) != 0
                            && split.follower.as_ref().is_none_or(|f| {
                                f.assigned.load(std::sync::atomic::Ordering::Acquire)
                                    && f.deadline.is_some_and(|limit| Instant::now() < limit)
                            })
                            && split.pool.submit(k - 1, lane)
                    }
                };
                if submitted {
                    split.submitted |= 1 << k;
                }
            }
            split.deadline =
                split
                    .pool
                    .deadline(start.unwrap_or_else(Instant::now), frames, *sample_rate);
            if let Some(deadline) = split.follower.as_ref().and_then(|f| f.deadline) {
                split.deadline = split.deadline.min(deadline);
            }
        }
        out_frames
    }

    /// The rest of a block [`Self::start`] began: the stages after
    /// crossfeed. Returns the output-rate buffer (upsampled, or `planar`
    /// when ratio 1) and its length. On a split pipeline: this thread's
    /// lanes (and any whose worker was busy), the wait for the others and
    /// the copy of every channel's result; `None` when a worker missed the
    /// deadline (the pipeline is then stalled) or a lane is poisoned.
    pub(super) fn finish(
        &mut self,
        frames: usize,
        out_frames: usize,
    ) -> Option<(&mut [Vec<f64>], usize)> {
        let Self {
            out,
            fade_buf,
            eq,
            conv,
            matrix,
            up,
            harmonics,
            planar,
            upsampled,
            channels,
            split,
            harm_tap,
            stage_volume: harm_volume,
            match_trim,
            stage_timing,
            ..
        } = self;

        if let Some(split) = split {
            let pool = &split.pool;
            let out = if upsampled.is_empty() {
                &mut planar[..*channels]
            } else {
                &mut upsampled[..*channels]
            };
            let mut joint_time = CircuitTiming::default();
            if let Some(overlap) = &mut split.overlap {
                if let Some(harm) = harmonics.as_mut() {
                    for (c, buffer) in out.iter_mut().enumerate() {
                        overlap.read_queued(c, &mut buffer[..out_frames]);
                    }
                    joint_time = render_harmonics(
                        harm,
                        harm_tap,
                        out,
                        out_frames,
                        overlap.unprimed_frames().min(out_frames),
                        (*harm_volume, *match_trim),
                        stage_timing.is_some(),
                    );
                    split.feedback_work = harm.take_feedback_work();
                } else {
                    overlap.run_local(pool, out_frames);
                }
            }
            let up_pool = split
                .overlap
                .as_ref()
                .map_or(pool, |overlap| &overlap.upsampler_pool);
            let separated = split.overlap.is_some();
            for (k, lane) in split.lanes.iter_mut().enumerate() {
                if split.submitted & (1 << k) == 0 {
                    if (separated || k > 0)
                        && split.follower.as_ref().is_none_or(|f| f.deadline.is_some())
                    {
                        up_pool.note_inline();
                    }
                    lane.run_here();
                }
            }
            let deadline = split.deadline;
            let overlap_start = split.overlap.as_ref().and_then(|o| o.started_at);
            let mut up_wait = None;
            let up_back = split.lanes.iter().enumerate().all(|(k, lane)| {
                if lane.is_idle() {
                    return true;
                }
                let worker = if separated { k } else { k - 1 };
                let back = up_pool.wait(worker, lane, deadline);
                if overlap_start.is_some() {
                    up_wait = Some(Instant::now());
                }
                back
            });
            let mut harm_wait = None;
            let harm_back = split
                .overlap
                .as_ref()
                .is_none_or(|o| up_back && o.wait(pool, deadline, &mut harm_wait));
            let back = up_back && harm_back;
            if let (Some(timing), Some(overlap), Some(start)) =
                (stage_timing.as_mut(), split.overlap.as_mut(), overlap_start)
            {
                let mut inline_up = Duration::ZERO;
                let up = std::array::from_fn(|c| {
                    let work = split.lanes[c].get_mut()?.timing?;
                    if split.submitted & (1 << c) != 0 {
                        Some(work)
                    } else {
                        // These lanes ran after inline Harmonics. Charge
                        // their own work without its time before they ran.
                        inline_up += work.stage;
                        None
                    }
                });
                timing.upsampler += stage_wall(start, up, up_wait).max(inline_up);
                timing.circuit += if let Some(jobs) = &mut overlap.jobs {
                    let harm = std::array::from_fn(|c| jobs[c].get_mut()?.timing);
                    timing.class_ab += harm
                        .iter()
                        .flatten()
                        .map(|job| job.class_ab)
                        .max()
                        .unwrap_or_default();
                    stage_wall(start, harm, harm_wait)
                } else {
                    timing.class_ab += joint_time.class_ab;
                    joint_time.total
                };
                timing.frames += frames as u64;
            }
            if let Some(timing) = stage_timing
                && split.overlap.is_none()
            {
                let (mut up_time, mut circuit_time) = (Duration::ZERO, Duration::ZERO);
                let (mut inline_up, mut inline_circuit) = (Duration::ZERO, Duration::ZERO);
                let (mut class_ab, mut inline_class_ab) = (Duration::ZERO, Duration::ZERO);
                for (k, lane) in split.lanes.iter_mut().enumerate() {
                    // If a worker is late, use timing from the work that
                    // completed. Its in-flight lane remains untouched.
                    let Some(job) = lane.get_mut() else {
                        continue;
                    };
                    let up = job.tails.iter().map(|t| t.up_time).sum();
                    let circuit: CircuitTiming =
                        job.tails.iter().map(|t| t.harm.circuit_time).sum();
                    if split.submitted & (1 << k) == 0 {
                        inline_up += up;
                        inline_circuit += circuit.total;
                        inline_class_ab += circuit.class_ab;
                    } else {
                        up_time = up_time.max(up);
                        circuit_time = circuit_time.max(circuit.total);
                        class_ab = class_ab.max(circuit.class_ab);
                    }
                }
                timing.upsampler += up_time.max(inline_up);
                timing.circuit += circuit_time.max(inline_circuit);
                timing.class_ab += class_ab.max(inline_class_ab);
                timing.frames += frames as u64;
            }
            if !back {
                if let Some(follower) = &mut split.follower {
                    // Use the returned state inline after the timeout.
                    follower.stop_dispatching();
                }
                split.stalled = true;
                split.note_silence();
                split.feedback_work = FeedbackWork::Normal;
                return None;
            }
            // A lane that panicked in this block (or before) holds stale or
            // half-written buffers: never copied, the block is silence (and
            // so is every later one, see `ready`).
            if split.poisoned() {
                if split.follower.is_some() {
                    split.note_silence();
                }
                return None;
            }
            split.note_follower_overrun();
            let mut c = 0;
            let mut tap = harm_tap
                .as_mut()
                .filter(|t| t.on && t.input.len() >= out_frames);
            if let Some(t) = tap.as_deref_mut().filter(|_| harmonics.is_none()) {
                t.input[..out_frames].fill(0.0);
                t.output[..out_frames].fill(0.0);
                t.n_layers = 0;
                t.dc = None;
            }
            for lane in &mut split.lanes {
                let job = lane.get_mut().expect("every lane is back");
                for tail in &job.tails {
                    if let Some(overlap) = &mut split.overlap {
                        overlap.replace(c, tail.result(out_frames));
                        if let Some(jobs) = &mut overlap.jobs {
                            let job = jobs[c].get_mut().expect("every job is back");
                            out[c][..out_frames].copy_from_slice(&job.signal[..out_frames]);
                            if let Some(t) = tap.as_deref_mut() {
                                merge_harmonics_tap(t, &job.tail, c, out_frames);
                            }
                        }
                    } else {
                        out[c][..out_frames].copy_from_slice(tail.result(out_frames));
                        if let Some(t) = tap.as_deref_mut() {
                            merge_harmonics_tap(t, &tail.harm, c, out_frames);
                        }
                    }
                    c += 1;
                }
            }
            if let Some(overlap) = &mut split.overlap {
                overlap.advance(out_frames);
            } else if let Some(harm) = harmonics {
                let elapsed = render_harmonics(
                    harm,
                    harm_tap,
                    out,
                    out_frames,
                    0,
                    (*harm_volume, *match_trim),
                    stage_timing.is_some(),
                );
                split.feedback_work = harm.take_feedback_work();
                if let Some(timing) = stage_timing {
                    timing.circuit += elapsed.total;
                    timing.class_ab += elapsed.class_ab;
                }
            }
            if let Some(t) = harm_tap
                .as_mut()
                .filter(|t| t.on && t.input.len() >= out_frames)
            {
                t.align(out_frames);
                t.frames = out_frames;
                t.volume_db = *harm_volume + match_trim.db(0);
            }
            return Some((out, out_frames));
        }

        if let Some(eq) = eq {
            make_chans!(chans, planar, *channels, frames);
            eq.process(chans);
        }
        fade_in(out, fade_buf, planar, *channels, frames);
        if let Some(conv) = conv {
            make_chans!(chans, planar, *channels, frames);
            conv.process(chans);
        }
        if let Some(m) = matrix {
            make_chans!(chans, planar, *channels, frames);
            m.process(chans);
        }

        let out = if let Some(up) = up {
            debug_assert_eq!(up.output_frames(frames), out_frames);
            make_chans_ref!(inputs, planar, *channels, frames);
            let mut outputs: [&mut [f64]; MAX_CHANNELS] =
                std::array::from_fn(|_| &mut [] as &mut [f64]);
            for (slot, chan) in outputs.iter_mut().zip(upsampled.iter_mut()) {
                *slot = &mut chan[..out_frames];
            }
            let start = stage_timing.is_some().then(Instant::now);
            up.process(inputs, &mut outputs[..*channels]);
            if let (Some(timing), Some(start)) = (stage_timing.as_mut(), start) {
                timing.upsampler += start.elapsed();
            }
            &mut upsampled[..*channels]
        } else {
            &mut planar[..*channels]
        };
        if let Some(harm) = harmonics {
            let elapsed = render_harmonics(
                harm,
                harm_tap,
                out,
                out_frames,
                0,
                (*harm_volume, *match_trim),
                stage_timing.is_some(),
            );
            if let Some(timing) = stage_timing {
                timing.circuit += elapsed.total;
                timing.class_ab += elapsed.class_ab;
                timing.frames += frames as u64;
            }
            if let Some(t) = harm_tap
                .as_mut()
                .filter(|t| t.on && t.input.len() >= out_frames)
            {
                t.align(out_frames);
                t.frames = out_frames;
                t.volume_db = *harm_volume + match_trim.db(0);
            }
        }
        Some((out, out_frames))
    }
}

impl Pipeline {
    /// Clear all state and continue the rational frame grid at `pos`. A
    /// clean convolution ([`Self::conv_clean`]) is left as it is: a new
    /// chain that joins a running one off its grid costs no clear.
    pub(super) fn reset_to(&mut self, pos: u64) {
        // A fade in flight ends: the new stages play from here.
        self.out.active = false;
        let clear_conv = !std::mem::replace(&mut self.conv_clean, true);
        if let Some(dc) = &mut self.dc_block {
            dc.reset();
        }
        if let Some(pitch) = &mut self.pitch {
            pitch.reset();
        }
        if let Some(cf) = &mut self.crossfeed {
            cf.reset();
        }
        if let Some(eq) = &mut self.eq {
            eq.reset();
        }
        if clear_conv {
            if let Some(conv) = &mut self.conv {
                conv.reset();
            }
            if let Some(m) = &mut self.matrix {
                m.reset();
            }
        }
        self.pos = pos % u64::from(self.ratio.down);
        if let Some(up) = &mut self.up {
            up.reset_to(self.pos);
        }
        if let Some(harm) = &mut self.harmonics {
            harm.reset();
        }
        // The Source point's cut follows the store again from the next
        // block (the need itself is the output's: a new stream resets it
        // there).
        if let Some(state) = &mut self.source {
            state.excess_db = 0.0;
            state.clips = 0;
        }
        // The live tap's delayed input and its block are from before.
        if let Some(t) = &mut self.harm_tap {
            t.clear_rings();
            t.frames = 0;
        }
        if let Some(split) = &mut self.split {
            let pos = self.pos;
            let mut out = false;
            for lane in &mut split.lanes {
                match lane.get_mut() {
                    Some(job) => job
                        .tails
                        .iter_mut()
                        .for_each(|t| t.reset_to(pos, clear_conv)),
                    // Still with a worker (a stall): reset once it is back.
                    None => out = true,
                }
            }
            if let Some(overlap) = &mut split.overlap {
                out |= !overlap.reset();
            }
            split.stalled = out;
            // Its convolver was not cleared: not clean, so the reset when
            // it is back clears it (else it would replay what it had).
            if out {
                self.conv_clean = false;
            }
        }
    }
}

fn render_harmonics(
    harm: &mut Harmonics,
    tap: &mut Option<HarmTap>,
    out: &mut [Vec<f64>],
    frames: usize,
    padding: usize,
    (volume, trim): (f64, crate::harmonics_volume::MatchTrim),
    timed: bool,
) -> CircuitTiming {
    let mut tap = tap.as_mut().filter(|t| t.on && t.input.len() >= frames);
    let channels = out.len();
    let second = if channels > 1 { 1 } else { 0 };
    if let Some(t) = tap.as_deref_mut() {
        mono_into(&mut t.input, out, channels, frames);
        for (dst, chan) in [(&mut t.input0, 0), (&mut t.input1, second)] {
            for (d, &v) in dst[..frames].iter_mut().zip(&out[chan][..frames]) {
                *d = v as f32;
            }
        }
    }
    let elapsed = if padding < frames {
        harm.set_volume_with_trim(volume, trim);
        let mut chans: [&mut [f64]; MAX_CHANNELS] =
            std::array::from_fn(|_| &mut [] as &mut [f64]);
        for (slot, chan) in chans.iter_mut().zip(out.iter_mut()) {
            *slot = &mut chan[padding..frames];
        }
        let elapsed = harm.process_layers_timed(&mut chans[..channels], timed);
        harm.process_output(&mut chans[..channels]);
        elapsed
    } else {
        CircuitTiming::default()
    };
    if let Some(t) = tap {
        mono_into(&mut t.output, out, channels, frames);
        t.n_layers = harm.live_layers(&mut t.layers);
        t.linear_gain = harm.linear_gain();
        t.drive_offset_db = harm.drive_offset_db();
        t.take_levels(harm);
        t.dc = harm
            .live_dc(0)
            .zip(harm.live_dc(second))
            .map(|(a, b)| [a, b]);
    }
    elapsed
}

fn merge_harmonics_tap(t: &mut HarmTap, tail: &HarmonicTail, c: usize, out_frames: usize) {
    let Some(h) = &tail.harmonics else {
        return;
    };
    for (m, &v) in t.input[..out_frames].iter_mut().zip(&tail.tap_in) {
        *m += v;
    }
    // Channels 0 and 1 alone (the share times the
    // count: exact for one and two channels).
    let n = t.channels as f32;
    if c == 0 {
        for (d, &v) in t.input0[..out_frames].iter_mut().zip(&tail.tap_in) {
            *d = v * n;
        }
    }
    if c == 1 || (c == 0 && t.channels == 1) {
        for (d, &v) in t.input1[..out_frames].iter_mut().zip(&tail.tap_in) {
            *d = v * n;
        }
    }
    for (m, &v) in t.output[..out_frames].iter_mut().zip(&tail.tap_out) {
        *m += v;
    }
    h.live_layers_into(&mut t.layers, &mut t.n_layers);
    if c == 0 {
        // The curve moves with the drive following the
        // volume.
        t.linear_gain = h.linear_gain();
        t.drive_offset_db = h.drive_offset_db();
        t.take_levels(h);
        t.dc = h.live_dc(0).map(|z| [z, z]);
    } else if c == 1
        && let (Some(d), Some(z)) = (t.dc.as_mut(), h.live_dc(0))
    {
        d[1] = z;
    }
}

/// Where a chain's master volume sits against its Harmonics path
/// ([`audivane_protocol::HarmonicsVolumePosition`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum KnobPlace {
    /// At the Source point, before the virtual DAC's full scale.
    Source,
    /// At a knob stage after the Source point (a pot, a device's own pot).
    Stage,
    /// After the path (the chain's end): the stage runs at 0 dB.
    After,
}

/// A chain's Source point ([`Pipeline::source`]): the virtual DAC.
///
/// The music's need `N` (the output's, [`crate::dac_headroom`]; the Source
/// point raises it from its own peaks) is a cut at the virtual DAC. With
/// the volume digital (the knob at the Source, before the DAC's full
/// scale) the knob's own attenuation covers it as far as it goes: the cut
/// heard is `max(0, N + v)` for the volume `v` (dB <= 0). With the volume
/// after the Source point (a pot, a device's pot, after the path) the cut
/// stays `N` whatever the volume: hot material plays that much quieter,
/// and the volume is never raised to make up for it. An A/B pair with such
/// a side cuts both sides by the same `N` ([`Self::gives_back`] off on
/// both).
#[derive(Clone, Copy, Debug)]
pub(super) struct SourceState {
    pub(super) place: KnobPlace,
    /// Learns from the music (`auto_headroom`).
    pub(super) auto: bool,
    /// The need to apply, dB before the volume, set by the chain or the
    /// pair before each block (the Source point's own steps count too).
    pub(super) need_db: f64,
    /// A switch's slow fall on top of the cut, dB
    /// ([`crate::dac_headroom::SwitchFall`]), set with `need_db`.
    pub(super) excess_db: f64,
    /// The headroom the Source point applies, dB.
    pub(super) headroom_db: f64,
    /// The knob covers the need (the volume digital, and in an A/B pair
    /// every Harmonics side's).
    pub(super) gives_back: bool,
    pub(super) clips: u64,
    /// Steps it took since the last status.
    pub(super) events: u64,
}

impl SourceState {
    /// The cut its position decides at master volume `knob_db`, dB,
    /// without a switch's fall.
    pub(super) fn target_db(&self, knob_db: f64) -> f64 {
        let knob = if self.gives_back && knob_db.is_finite() {
            knob_db.min(0.0)
        } else {
            0.0
        };
        crate::dac_headroom::applied_cut_db(self.need_db + knob)
    }

    /// The cut heard at master volume `knob_db`, dB ([`SourceState`]).
    pub(super) fn heard_db(&self, knob_db: f64) -> f64 {
        self.target_db(knob_db) + self.excess_db
    }
}

impl Pipeline {
    /// Every Harmonics stage of this pipeline: whole, in the lanes or in
    /// the overlap jobs (only those back from their workers).
    fn each_harmonics(&mut self, mut f: impl FnMut(&mut Harmonics)) {
        if let Some(h) = &mut self.harmonics {
            f(h);
        }
        if let Some(split) = &mut self.split {
            for lane in &mut split.lanes {
                if let Some(job) = lane.get_mut() {
                    for tail in &mut job.tails {
                        if let Some(h) = &mut tail.harm.harmonics {
                            f(h);
                        }
                    }
                }
            }
            if let Some(jobs) = split.overlap.as_mut().and_then(|o| o.jobs.as_mut()) {
                for job in jobs.iter_mut() {
                    if let Some(job) = job.get_mut()
                        && let Some(h) = &mut job.tail.harmonics
                    {
                        f(h);
                    }
                }
            }
        }
    }

    /// Learn the Source point's headroom from the last block's peaks into
    /// the output's store and hand the cut to every stage (one block late:
    /// a first over clips at the virtual DAC, as on a real one).
    /// Real-time safe.
    pub(super) fn sync_source_point(&mut self) {
        let Some(mut state) = self.source else {
            self.stage_volume = self.harm_volume;
            return;
        };
        let mut peak = 0.0_f64;
        let mut clips = 0;
        self.each_harmonics(|h| {
            peak = peak.max(h.take_source_peak());
            clips += h.take_source_clips();
        });
        state.clips += clips;
        if state.auto && self.learning && peak > 1.0 && peak.is_finite() {
            let need = stepped_need_db(20.0 * peak.log10());
            let mut rose = false;
            for c in 0..self.channels {
                rose |= self.dac.raise(c, need);
            }
            if rose {
                state.events += 1;
            }
            state.need_db = state.need_db.max(need);
        }
        // The master knob, without an A/B side's offset (a cut there must
        // not release headroom). With the knob elsewhere the cut is the
        // need whatever the volume.
        let headroom = state.heard_db(self.source_knob_db());
        self.stage_volume = match state.place {
            KnobPlace::Source | KnobPlace::Stage => self.harm_volume,
            KnobPlace::After => 0.0,
        };
        if headroom != state.headroom_db {
            state.headroom_db = headroom;
            self.each_harmonics(|h| h.set_source_headroom_db(headroom));
        }
        self.source = Some(state);
    }

    /// Use the output's store `dac` from now on ([`crate::dac_headroom`]).
    /// Real-time safe: the pipeline's own store is kept, not dropped.
    pub(super) fn attach_headroom(&mut self, dac: &Arc<DacHeadroom>) {
        if Arc::ptr_eq(&self.dac, dac) {
            return;
        }
        let old = std::mem::replace(&mut self.dac, Arc::clone(dac));
        if self.dac_own.is_none() {
            self.dac_own = Some(old);
        }
    }

    /// The knob plays inside the Harmonics stage (not after it).
    pub(super) fn knob_in_stage(&self) -> bool {
        self.source.is_some_and(|s| s.place != KnobPlace::After)
    }

    /// The master knob without an A/B side's offset, dB (0 when none is set).
    pub(super) fn source_knob_db(&self) -> f64 {
        if self.harm_volume.is_finite() {
            self.harm_volume
        } else {
            0.0
        }
    }

    /// The Source point's cut heard now, the need it holds (both dB) and
    /// its new steps since the last call (`None`: no Source point learning).
    pub(super) fn take_source_status(&mut self) -> Option<(f64, f64, u64)> {
        let knob = self.source_knob_db();
        let state = self.source.as_mut().filter(|s| s.auto || s.need_db > 0.0)?;
        Some((
            state.heard_db(knob),
            state.need_db,
            std::mem::take(&mut state.events),
        ))
    }
}
