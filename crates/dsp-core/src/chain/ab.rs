//! A/B comparison: the two chains, their aligned mix, level match and
//! shared headroom.

mod build;
mod fault;
mod parallel;
mod process;
use parallel::Parallel;

use super::pipeline::Pipeline;
use super::{Chain, HarmonicsTap};
use crate::chain::workers::LanePool;
use crate::harmonics::volume::MatchTrim;
use crate::harmonics::volume::load_gain::{
    CalibrationRamp, LOAD_GAIN_FALL_S, LOAD_GAIN_RISE_S, LoadCalibration,
};
use crate::level::ab_level::AbGains;
use crate::level::ab_measure::{AbHop, AbHopMeter};
use crate::level::gain::StereoGainRamp;
use crate::output::dac_headroom::{DacHeadroom, NeedRamp, SwitchFall};
use crate::output::dither::Quantizer;
use crate::output::limiter::{Limiter, PeakNeed};
use crate::{Stage, math::db::db_to_lin};
use audivane_protocol::{ChainConfig, RateRatio};
use std::f64::consts::PI;
use std::fmt;
use std::sync::Arc;

/// A fixed-length multichannel delay line used to time-align A/B.
pub(super) struct DelayLine {
    len: usize,
    pos: usize,
    buf: Vec<Vec<f64>>,
}

impl DelayLine {
    pub(super) fn active(&self) -> bool {
        self.len != 0
    }

    pub(super) fn new(channels: usize, len: usize) -> Self {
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
    pub(super) fn process(&mut self, chans: &mut [Vec<f64>], frames: usize) {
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

    pub(super) fn reset(&mut self) {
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
/// ([`crate::output::dac_headroom`]). The plain sides (no Harmonics Source point:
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
            crate::level::gain::ramp_frames_for_rate(output_rate)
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
    /// [`crate::output::dac_headroom::applied_cut_db`], as the plain sides do).
    fn source_need_db(&self, volume_db: &[f64; 3]) -> f64 {
        crate::output::dac_headroom::need_under(self.need.applied(), |c| balance_db(volume_db, c))
    }

    /// The cut its rule decides at the volume `volume_db`, dB, without a
    /// switch's fall.
    fn target_db(&self, volume_db: &[f64; 3]) -> f64 {
        if self.gives_back {
            crate::output::dac_headroom::cut_db(self.need.applied(), |c| volume_db[c.min(2)])
        } else {
            // The balance still counts, the master does not.
            crate::output::dac_headroom::applied_cut_db(self.source_need_db(volume_db))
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
/// never-boost gain and the shared headroom ([`crate::level::ab_level`]), and the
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
    faults: fault::Faults,
    channels: usize,
    max_block: usize,
    ratio: RateRatio,
    sample_rate: u32,
    pub(super) a: Pipeline,
    pub(super) b: Pipeline,
    parallel: Option<Parallel>,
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
    /// ([`crate::level::ab_measure`]); idle unless a measurement runs.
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

impl VolumeSides {
    fn update_ends(&mut self, gain: &StereoGainRamp, knob: f64, vol_in: [bool; 2], recover: bool) {
        // A Harmonics side's end: the caller's gain without the knob
        // where its stage carries it. Never a boost (as a single
        // chain's end).
        for (k, side) in self.side.iter_mut().enumerate() {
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
            let normalize = |t: f64| (t * scale).min(1.0);
            if recover {
                side.end = gain.map_levels(normalize);
            } else {
                side.end
                    .set_targets(gain.target().map(normalize), side.primed);
            }
            side.primed = true;
        }
    }

    fn skip(&mut self, gain: &StereoGainRamp, knob: f64, vol_in: [bool; 2], frames: usize) {
        self.update_ends(gain, knob, vol_in, true);
        for side in self.side.iter_mut().flatten() {
            side.end.advance(frames);
        }
    }
}

struct SideEnd {
    mix: Vec<Vec<f64>>,
    end: crate::level::gain::StereoGainRamp,
    primed: bool,
}

impl AbChain {
    /// [`Chain::attach_workers`] for both sides (one block hands out both
    /// sides' lanes, then waits). Returns whether either side uses them.
    pub fn attach_workers(&mut self, pool: &Arc<LanePool>) -> bool {
        if self.parallel.is_some() {
            return false;
        }
        // A/B sides keep a fitted chassis inline.
        let a = self.a.split(pool, true, false);
        let b = self.b.split(pool, true, false);
        a || b
    }

    /// Both sides skip frames if either cannot render. Even a handover
    /// of A alone must reject history from that gap.
    pub(super) fn can_inherit_filter_state(&self) -> bool {
        !self.faults.muted()
            && !self.parallel.as_ref().is_some_and(Parallel::pending)
            && self.a.can_inherit_filter_state()
            && self.b.can_inherit_filter_state()
    }

    /// [`Chain::inherit_filter_state`] for a pair: each side from the
    /// playing pair's same side, both sides' convolution state together at
    /// most `max_copy_bytes`. Real-time safe.
    pub fn inherit_filter_state(&mut self, from: &mut AbChain, max_copy_bytes: usize) -> bool {
        if !self.can_inherit_filter_state() || !from.can_inherit_filter_state() {
            return false;
        }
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
        if !self.can_inherit_filter_state() {
            return false;
        }
        let cold = |p: &Pipeline| p.has_conv || p.has_codec_history() || p.speaker.is_some();
        let a = if from.passthrough {
            !cold(&self.a)
        } else {
            let copy = self.a.conv_bytes <= max_copy_bytes;
            self.a.inherit_filter_state(&mut from.pipeline, copy)
        };
        a && !cold(&self.b)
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
        self.a.late_blocks()
            + self.b.late_blocks()
            + self.parallel.as_ref().map_or(0, Parallel::late)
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
            Side::B => self.b.harm_tap.is_some() || self.parallel.is_some(),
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
    /// (`Self::tap_side`).
    pub fn has_harmonics(&self) -> bool {
        self.side_has_harmonics(self.tap_side())
    }

    /// [`Chain::set_harmonics_tap`]: the live view follows the side
    /// playing, or the other side when only it has a harmonics stage
    /// (`Self::tap_side`); each block taps one side, chosen when it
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
        if self.faults.muted() {
            return None;
        }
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
    /// [`crate::level::ab_measure`]). A new epoch restarts the meter.
    /// Allocation-free.
    pub fn set_measure_epoch(&mut self, epoch: u32) {
        self.meter
            .set_epoch(if self.faults.muted() { 0 } else { epoch });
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
    pub fn circuit_totals(&self) -> Option<crate::harmonics::circuit::channel::CircuitTotals> {
        let [a, b] = [&self.a, &self.b].map(|p| p.circuit_counts.as_ref().map(|c| c.totals()));
        match (a, b) {
            (Some(a), Some(b)) => Some(crate::harmonics::circuit::channel::CircuitTotals {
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

    pub fn upsampler_callbacks(&self) -> [crate::upsampling::design::budget::Callback; 2] {
        [self.a.upsampler_callback, self.b.upsampler_callback]
    }

    /// Identities of the prepared upsamplers on sides A and B.
    pub fn upsampler_hashes(&self) -> [u64; 2] {
        [self.a.upsampler_hash, self.b.upsampler_hash]
    }

    pub fn swap_load(&self) -> f64 {
        self.a.swap_load.share([
            self.a.split.is_some(),
            self.b.split.is_some() || self.parallel.is_some(),
        ])
    }

    pub fn set_callback_load(&mut self, load: super::SwapLoad) {
        self.a.swap_load = load;
    }

    pub fn callback_projection(
        &self,
    ) -> (Option<f64>, Option<audivane_protocol::ipc::CpuStage>, bool) {
        self.a.swap_load.projection([
            self.a.split.is_some(),
            self.b.split.is_some() || self.parallel.is_some(),
        ])
    }

    pub fn set_swap_load(&mut self, load: f64) {
        self.a.swap_load = super::SwapLoad {
            base: load,
            ..Default::default()
        };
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

    /// [`Chain::pre_mute_out_frames`] for the slower aligned side, including
    /// the shared output limiter.
    pub fn pre_mute_out_frames(&self) -> usize {
        let history = |p: &Pipeline, pad: &DelayLine| {
            p.tail_out
                .saturating_add(p.pre_mute_extra)
                .saturating_add(pad.len)
        };
        history(&self.a, &self.delay_a)
            .max(history(&self.b, &self.delay_b))
            .saturating_add(self.limiter.as_ref().map_or(0, Stage::latency_frames))
    }

    /// Only the side playing ([`Self::current`]) reports its custom
    /// circuits in status. Real-time safe.
    pub(super) fn mark_heard(&self) {
        for (pipeline, side) in [(&self.a, Side::A), (&self.b, Side::B)] {
            if let Some(counts) = &pipeline.circuit_counts {
                counts.set_heard(side == self.current);
            }
        }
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
        self.mark_heard();
        self.fade.start(side.weight_b(), crossfade_frames);
        self.overs = [0.0; 2];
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
        self.faults = Default::default();
        self.reset_pair(pos, false);
    }

    fn reset_pair(&mut self, pos: u64, recovering: bool) {
        if let Some((db, seconds)) = self.queued_levels.take() {
            self.levels.set_levels_db(db, self.level_rate, 2, seconds);
        }
        self.levels.settle();
        self.trim_in_flight = false;
        reset_level_delays(&mut self.level_delays, self.levels.gains());
        if recovering {
            for (k, side) in [&mut self.a, &mut self.b].into_iter().enumerate() {
                let trim = if self.vol_in[k] {
                    self.levels.match_trim(k, 0)
                } else {
                    MatchTrim::default()
                };
                side.prepare_recovery(self.knob_db, trim);
            }
        }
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
        self.weight_delay.fill(self.current.weight_b());
        self.weight_pos = 0;
    }
}

fn reset_level_delays(delays: &mut [MatchDelay; 2], [a, b, ca, cb]: [f64; 4]) {
    delays[0].reset(a / ca);
    delays[1].reset(b / cb);
}
