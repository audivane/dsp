//! Pipeline assembly, channel worker setup, and stage overlap setup.

use super::super::overlap::StageOverlap;
use super::super::tail::{ChannelTail, HarmonicTail, SplitTail, TailLane};
use super::super::tap::{HarmTap, touched_vec};
use super::super::upstream::Outgoing;
use super::super::{ChainError, StageTiming};
use super::{KnobPlace, Pipeline, SourceState};
use crate::chain::workers::{Lane, LanePool};
use crate::convolution::conv::Convolver;
use crate::convolution::fade_bound::FadeBound;
use crate::convolution::matrix::{ConvIrs, MatrixConvolver};
use crate::eq::biquad::Eq;
use crate::harmonics::Harmonics;
use crate::harmonics::circuit::FeedbackWork;
use crate::harmonics::circuit::policy::CircuitPolicy;
use crate::harmonics::process::{CircuitTiming, InputHighPassSnapshot};
use crate::output::dac_headroom::DacHeadroom;
use crate::stereo::binaural::BinauralSet;
use crate::stereo::crossfeed::Crossfeed;
use crate::time::pitch::PitchShifter;
use crate::{Complex64, Stage};
use audivane_protocol::{ChainConfig, RateRatio};
use std::sync::Arc;
use std::time::{Duration, Instant};

impl Pipeline {
    #[allow(clippy::too_many_arguments)]
    pub(in crate::chain) fn new(
        config: &ChainConfig,
        sample_rate: u32,
        channels: usize,
        max_block: usize,
        irs: Option<ConvIrs>,
        ratio: RateRatio,
        binaural: Option<&BinauralSet>,
        speaker: Option<super::super::Speaker>,
        upsampler_pipelines: usize,
        prepared: super::super::codec::PreparedCodec,
    ) -> Result<Self, ChainError> {
        // Shared by legacy constructors, A/B and feature-disabled builds:
        // an enabled speaker must never fall back to an unprocessed path.
        if config.speaker.as_ref().is_some_and(|s| s.enabled) && speaker.is_none() {
            return Err(ChainError::Speaker("requires a loaded speaker fit".into()));
        }
        let codec = prepared.stage;
        let sr = f64::from(sample_rate);

        let pitch = if config.pitch.is_active() {
            Some(
                PitchShifter::try_new(
                    sample_rate,
                    channels,
                    max_block,
                    config.pitch.effective_cents(),
                    config.pitch.quality,
                    config.pitch.preserve_formants,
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
            .is_none_or(crate::convolution::fade_bound::eq_resolved);
        let up_resp = if fade_bound.is_some() && resolved {
            let freqs = crate::convolution::fade_bound::fine_grid(sample_rate);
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
                    if max_len > crate::convolution::conv::MAX_COMBINED_IR_TAPS {
                        return Err(ChainError::IrTooLong {
                            taps: max_len,
                            max: crate::convolution::conv::MAX_COMBINED_IR_TAPS,
                        });
                    }
                    (
                        Some(Convolver::with_base_block(
                            &irs,
                            channels,
                            max_block,
                            crate::convolution::conv::ROOM_CONVOLUTION_BLOCK,
                        )),
                        None,
                    )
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
                    if m.max_len() > crate::convolution::conv::MAX_COMBINED_IR_TAPS {
                        return Err(ChainError::IrTooLong {
                            taps: m.max_len(),
                            max: crate::convolution::conv::MAX_COMBINED_IR_TAPS,
                        });
                    }
                    (
                        None,
                        Some(MatrixConvolver::with_base_block(
                            &m,
                            max_block,
                            crate::convolution::conv::ROOM_CONVOLUTION_BLOCK,
                        )),
                    )
                }
            }
        } else {
            (None, None)
        };

        // The upsampler: its design checked, designed and built for this
        // rate (none at a unity ratio).
        let (up, upsampler_callback, upsampler_hash) = if ratio.is_unity() {
            (None, crate::upsampling::design::budget::Callback::None, 0)
        } else {
            let named = crate::upsampling::design::Named::of(&config.upsampler)
                .map_err(|e| ChainError::Upsampler(e.to_string()))?;
            let cx = crate::upsampling::design::BuildContext {
                source_rate: sample_rate,
                ratio,
                channels,
                max_block,
                pipelines: upsampler_pipelines.max(2),
                output: config.output,
                workspace: crate::upsampling::design::budget::design_workspace(),
            };
            crate::upsampling::design::upsampler::upsampler_path(
                &named,
                &cx,
                0.0,
                upsampler_pipelines == 0,
            )
            .map_err(|e| ChainError::Upsampler(e.to_string()))?
        };

        // Pitch, speaker, crossfeed and convolution run at the input rate: their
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
        #[cfg(all(
            feature = "coupled-fit",
            any(not(target_family = "wasm"), target_os = "wasi")
        ))]
        let (speaker_delay, speaker_tail) = speaker.as_ref().map_or((0, 0), |s| {
            (s.model.latency_frames(), s.model.ir_tail_frames())
        });
        #[cfg(not(all(
            feature = "coupled-fit",
            any(not(target_family = "wasm"), target_os = "wasi")
        )))]
        let (speaker_delay, speaker_tail) = (0, 0);
        let input_rate_latency = prepared.pad
            + codec.as_ref().map_or(0, |c| c.latency_frames())
            + pitch.as_ref().map_or(0, Stage::latency_frames)
            + speaker_delay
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
        let ir_tail = speaker_tail
            + conv.as_ref().map_or(0, Convolver::ir_tail_frames)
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
        let fresh_decay = eq.as_ref().map_or(0.0, Eq::decay_frames);
        // The stream-end tail already includes the upsampler's delay,
        // which can be much shorter than its impulse in minimum phase.
        // Cache the full filtering history here, before fresh_decay starts
        // tracking only the sections replaced on a handover.
        let ring = up.as_ref().map_or(0, |u| {
            u.impulse_span_out_frames()
                .saturating_sub(up_latency.floor() as usize)
        });
        let settle = (crate::chain::SETTLE_TIME_CONSTANTS * fresh_decay * ratio.as_f64()).ceil();
        let conv_bytes = conv.as_ref().map_or(0, Convolver::state_bytes)
            + matrix.as_ref().map_or(0, MatrixConvolver::state_bytes)
            + crossfeed.as_ref().map_or(0, Crossfeed::state_bytes);
        Ok(Self {
            channels,
            sample_rate,
            ratio,
            pos: 0,
            pitch,
            codec,
            codec_pad: super::super::ab::DelayLine::new(channels, prepared.pad),
            codec_fault: false,
            speaker,
            crossfeed,
            eq,
            conv,
            matrix,
            fractional_rung: up.as_ref().and_then(|up| up.fractional_rung()),
            upsampler_hash,
            upsampler_callback,
            swap_load: Default::default(),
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
                        CircuitPolicy::of(&c.model, c.solver_rate, output_rate)
                            .is_ok_and(|policy| policy.caps.selectable())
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
            missed_volume: false,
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
            pre_mute_extra: ring.saturating_add(settle as usize),
            split: None,
            has_conv,
            conv_bytes,
            conv_clean: true,
            edit_buf: if up_resp.is_empty() {
                Vec::new()
            } else {
                vec![0.0; channels * crate::convolution::fade_bound::BANDS]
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
    /// by the pool and the audio thread ([`crate::chain::Chain::attach_workers`]).
    /// A filter matrix keeps the EQ and convolution whole before the
    /// lanes. Harmonics with shared state and its headroom stay whole
    /// after the lanes. With `fitted_supply_worker` (and the feedback
    /// workers) a fitted chassis long enough per callback renders its
    /// right channel on the worker. Returns false when there is no lane
    /// work or when the upsampler cannot split.
    pub(in crate::chain) fn split(
        &mut self,
        pool: &Arc<LanePool>,
        feedback_workers: bool,
        fitted_supply_worker: bool,
    ) -> bool {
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
        // A joint stage can hand off a chassis lane or an independent
        // line stage even without a per-channel tail.
        let frames = self
            .upsampled
            .first()
            .or(self.planar.first())
            .map_or(0, Vec::len);
        let fitted_supply_worker = feedback_workers
            && fitted_supply_worker
            && joint_harmonics
            && self
                .harmonics
                .as_ref()
                .is_some_and(|h| h.has_fitted_supply_worker_stage(frames));
        let chassis_worker = fitted_supply_worker
            || (feedback_workers
                && joint_harmonics
                && self
                    .harmonics
                    .as_ref()
                    .is_some_and(Harmonics::has_circuit_worker));
        if self.split.is_some() || lanes < 2 || !(has_tail || chassis_worker) {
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
        let input_hp = tails
            .iter()
            .map(|tail| {
                tail.harm
                    .harmonics
                    .as_ref()
                    .map_or_else(InputHighPassSnapshot::default, InputHighPassSnapshot::new)
            })
            .collect();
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
            harmonics.attach_feedback_workers(pool, frames);
            if fitted_supply_worker {
                harmonics.attach_fitted_supply_workers(pool, frames);
            }
        }
        self.split = Some(SplitTail {
            pool: Arc::clone(pool),
            overlap: None,
            follower: None,
            lanes,
            bare: !has_tail,
            input_hp,
            submitted: 0,
            deadline: Instant::now(),
            stalled: false,
            period_start: Instant::now(),
            feedback_work: FeedbackWork::Normal,
            late: 0,
        });
        true
    }

    pub(in crate::chain) fn enable_stage_overlap(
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
        // Overlapped Harmonics keeps its fitted chassis inline.
        if let Some(harmonics) = &mut self.harmonics {
            harmonics.detach_fitted_supply_workers();
        }
        self.latency_out += delay;
        self.tail_out += delay;
        true
    }
}
