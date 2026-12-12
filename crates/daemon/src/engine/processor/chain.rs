//! The active chain the processor plays (`Chain`, `AbChain` or bypass) and
//! the planar input a call hands it.

use super::meters::{MAX_METER_CHANNELS, MeterBank};
use crate::control::cpu_budget::RT_BUDGET;
use crate::engine::harmonics_live::HarmonicsLiveRt;
use audivane_dsp_core::chain::{AbChain, Chain, Side};
use audivane_dsp_core::harmonics::volume::load_gain::LoadCalibration;
use audivane_dsp_core::level::gain::StereoGainRamp;
use audivane_dsp_core::output::dac_headroom::DacHeadroom;
use audivane_dsp_core::output::dither::ClipStats;
use audivane_protocol::RateRatio;
use audivane_protocol::ipc::AbSide;
use std::sync::Arc;
use std::time::Instant;

/// The most of a new convolution's ring a swap warms up for, ms: past it
/// a room or reverb tail is far down, and the edit has waited long enough.
pub(crate) const WARMUP_RING_CAP_MS: u64 = 1_000;

/// Extra output frames to settle a fresh chain after its latency and ring.
const WARMUP_SETTLE_MARGIN_FRAMES: usize = 1024;

/// The share of a period a swap's state handover may take on the audio
/// thread ([`ActiveChain::inherit_filter_state`]: a copy on top of that
/// callback's DSP), at [`HANDOVER_BYTES_PER_S`].
const HANDOVER_SHARE: f64 = 0.25;
/// A conservative copy rate for large, cold buffers, bytes/s (a fast machine
/// copies 7 to 8 GB/s; a laptop under load, less).
const HANDOVER_BYTES_PER_S: f64 = 2e9;

/// The most convolution state a swap copies in one callback of `frames`
/// at `rate`, with up to [`HANDOVER_SHARE`] of the callback left after
/// rendering. Larger histories warm up from silence. 0 without a period.
pub(crate) fn handover_budget(frames: usize, rate: u32, render_load: f64) -> usize {
    if rate == 0 {
        return 0;
    }
    let share = (RT_BUDGET - render_load).clamp(0.0, HANDOVER_SHARE);
    (frames as f64 / f64::from(rate) * share * HANDOVER_BYTES_PER_S) as usize
}

/// [`WARMUP_RING_CAP_MS`] in output frames at `rate` x `ratio`.
pub(crate) fn warm_ring_cap(rate: u32, ratio: RateRatio) -> usize {
    (u64::from(rate) * WARMUP_RING_CAP_MS / 1_000) as usize * ratio.up as usize
        / (ratio.down as usize).max(1)
}

/// Active DSP chain owned by the RT processor. Its ratio and input rate
/// are its identity: a chain only plays (and a resume only completes) at
/// the ratio and graph rate it was built for.
pub enum ActiveChain {
    Bypass,
    Single(Box<Chain>),
    Ab(Box<AbChain>),
    /// The engine bypass resampler's chain for Direct and DSP off at a
    /// ratio other than x1 (the upsampler alone, digital volume, dither):
    /// it only plays in [`PlayMode::ResampleOnly`](crate::engine::processor::PlayMode::ResampleOnly),
    /// and the DSP chains only
    /// outside it.
    Resample(Box<Chain>),
}

pub(crate) struct FollowerBlock {
    pub complete: bool,
    pub late: bool,
}

pub(crate) struct FollowerSwapWindow {
    pub deadline: Option<Instant>,
    pub worker_window: Option<Instant>,
    pub master_volume: f64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum SwapRender {
    Ready,
    Late,
    Unavailable,
}

pub(crate) struct SwapBlock {
    pub render: SwapRender,
    /// A complete block can still have missed the period or worker deadline.
    pub missed_deadline: bool,
}

pub(crate) struct SerialHandover<'a> {
    pub outgoing: &'a mut ActiveChain,
    pub copy_budget: usize,
    pub ring_cap: usize,
    pub out_rate: u32,
}

impl ActiveChain {
    /// The chain's circuit clip and fallback totals since its build
    /// (`None`: no circuit). Real-time safe.
    pub(crate) fn circuit_totals(
        &self,
    ) -> Option<audivane_dsp_core::harmonics::circuit::channel::CircuitTotals> {
        match self {
            Self::Single(c) => c.circuit_totals(),
            Self::Ab(ab) => ab.circuit_totals(),
            Self::Bypass | Self::Resample(_) => None,
        }
    }

    /// The engine bypass resampler's chain ([`Self::Resample`]).
    pub fn is_resample(&self) -> bool {
        matches!(self, Self::Resample(_))
    }

    pub(crate) fn upsampler_callbacks(
        &self,
    ) -> [audivane_dsp_core::upsampling::design::budget::Callback; 2] {
        use audivane_dsp_core::upsampling::design::budget::Callback;
        match self {
            Self::Single(chain) | Self::Resample(chain) => {
                [chain.upsampler_callback(), Callback::None]
            }
            Self::Ab(chain) => chain.upsampler_callbacks(),
            Self::Bypass => [Callback::None; 2],
        }
    }

    #[cfg(test)]
    pub(crate) fn set_swap_load(&mut self, load: f64) {
        match self {
            Self::Single(chain) | Self::Resample(chain) => chain.set_swap_load(load),
            Self::Ab(chain) => chain.set_swap_load(load),
            Self::Bypass => {}
        }
    }

    pub(crate) fn swap_load(&self) -> f64 {
        match self {
            Self::Single(chain) | Self::Resample(chain) => chain.swap_load(),
            Self::Ab(chain) => chain.swap_load(),
            Self::Bypass => 0.0,
        }
    }

    pub(crate) fn callback_projection(
        &self,
        recent_load: f64,
    ) -> Option<audivane_protocol::ipc::CpuProjection> {
        let (load, dominant_stage, high_solver_pinned) = match self {
            Self::Single(chain) => chain.callback_projection(),
            Self::Ab(chain) => chain.callback_projection(),
            Self::Resample(_) | Self::Bypass => return None,
        };
        dominant_stage.map(|dominant_stage| audivane_protocol::ipc::CpuProjection {
            load,
            dominant_stage,
            pinned_solver_overload: high_solver_pinned && recent_load > RT_BUDGET,
        })
    }

    pub(crate) fn combined_swap_load(&self, next: &Self, recent_load: f64) -> f64 {
        self.swap_load().max(recent_load) + next.swap_load()
    }

    /// Connected or ordered circuits, push-pull tube circuits, raised
    /// solver rates and stage overlap can use the period's worker headroom.
    /// Render one chain at a time when swapping into or out of one.
    pub(crate) fn needs_serial_circuit_handover(&self) -> bool {
        let Self::Single(c) = self else {
            return false;
        };
        c.uses_stage_overlap() || c.needs_serial_harmonics_handover()
    }

    pub(super) fn uses_stage_overlap(&self) -> bool {
        matches!(self, Self::Single(c) if c.uses_stage_overlap())
    }

    /// The input (graph) rate the chain was built for; `None` for bypass,
    /// which runs at any.
    pub fn input_rate(&self) -> Option<u32> {
        match self {
            Self::Bypass => None,
            Self::Single(c) | Self::Resample(c) => Some(c.sample_rate()),
            Self::Ab(ab) => Some(ab.sample_rate()),
        }
    }

    pub fn ratio(&self) -> RateRatio {
        match self {
            Self::Bypass => RateRatio::ONE,
            Self::Single(c) | Self::Resample(c) => c.ratio(),
            Self::Ab(ab) => ab.ratio(),
        }
    }

    /// Output frames the next call with `frames` input frames writes.
    pub fn output_frames(&self, frames: usize) -> usize {
        match self {
            Self::Bypass => frames,
            Self::Single(c) | Self::Resample(c) => c.output_frames(frames),
            Self::Ab(ab) => ab.output_frames(frames),
        }
    }

    /// Where the chain is on the rational frame grid (input frames modulo
    /// the ratio's `down`).
    pub fn input_pos(&self) -> u64 {
        match self {
            Self::Bypass => 0,
            Self::Single(c) | Self::Resample(c) => c.input_pos(),
            Self::Ab(ab) => ab.input_pos(),
        }
    }

    /// Put a chain that is not on the frame grid of a stream at input
    /// position `pos` onto it (clearing its state). A no-op for integer
    /// ratios and for a chain already there, so a running chain is never
    /// disturbed.
    /// Returns whether it cleared the state (the chain was off the grid).
    pub fn align_to(&mut self, pos: u64) -> bool {
        let ratio = self.ratio();
        if ratio.is_integer() || self.input_pos() == pos % u64::from(ratio.down) {
            return false;
        }
        self.reset_to(pos);
        true
    }

    /// Clear filter history while retaining the stream's rational frame grid.
    pub(crate) fn reset_to(&mut self, pos: u64) {
        match self {
            Self::Bypass => {}
            Self::Single(c) | Self::Resample(c) => c.reset_to(pos),
            Self::Ab(ab) => ab.reset_to(pos),
        }
    }

    /// The warm-up a chain that starts from cleared state needs, output
    /// frames, including its convolution ring if present (capped).
    pub(crate) fn cold_warm_frames(&self, ring_cap: usize) -> usize {
        self.warm_frames(self.conv_ring_frames().min(ring_cap), false)
    }

    /// Take over filter history on the stream's grid, then count the
    /// frames needed before the incoming chain can be heard. If the
    /// convolution cannot be copied, include its ring up to the cap.
    pub(crate) fn handover_warm_frames(
        &mut self,
        from: &mut Self,
        budget: usize,
        ring_cap: usize,
        out_rate: u32,
        force_margin: bool,
    ) -> usize {
        let ring = if self.inherit_filter_state(from, budget) {
            0
        } else {
            self.conv_ring_frames().min(ring_cap)
        };
        // A delayed room tap can still contain a fresh EQ's startup
        // transient after that EQ settles. Let the room tail clear it.
        let warm = ring.saturating_add(self.settle_out_frames(out_rate));
        self.warm_frames(warm, force_margin)
    }

    /// Align the incoming chain for the next block, then obtain the copy
    /// budget and take compatible input history from the silent outgoing
    /// chain. An edited upstream filter still needs the usual warm-up.
    pub(crate) fn prepare_serial_handover<'a>(
        &mut self,
        next_pos: u64,
        handover: impl FnOnce(&Self) -> SerialHandover<'a>,
    ) -> usize {
        self.align_to(next_pos);
        let SerialHandover {
            outgoing,
            copy_budget,
            ring_cap,
            out_rate,
        } = handover(self);
        if let (Self::Single(dst), Self::Single(src)) = (&mut *self, &mut *outgoing) {
            if dst.uses_stage_overlap() || src.uses_stage_overlap() {
                if let Some(delay) = dst.take_stage_overlap_input_state(src) {
                    // Solver operating points may need to settle after
                    // their intrinsic delay. The input history is live.
                    return delay
                        + if dst.harmonics_uses_solver() {
                            WARMUP_SETTLE_MARGIN_FRAMES
                        } else {
                            0
                        };
                }
            } else if dst.take_input_filter_state(src) {
                return self.warm_frames(0, true);
            }
        }
        self.handover_warm_frames(outgoing, copy_budget, ring_cap, out_rate, true)
    }

    fn warm_frames(&self, ring: usize, force_margin: bool) -> usize {
        let lat = self.latency_out_frames();
        if lat == 0 && ring == 0 && !force_margin {
            0
        } else {
            lat + ring + WARMUP_SETTLE_MARGIN_FRAMES
        }
    }

    pub(super) fn fractional_rungs(&self) -> u32 {
        let [a, b] = match self {
            Self::Single(c) => [c.fractional_rung(), None],
            Self::Ab(ab) => ab.fractional_rungs(),
            _ => [None, None],
        };
        a.unwrap_or(0) | (b.unwrap_or(0) << 8)
    }

    pub fn latency_out_frames(&self) -> usize {
        match self {
            Self::Bypass => 0,
            Self::Single(c) | Self::Resample(c) => c.latency_out_frames(),
            Self::Ab(ab) => ab.latency_out_frames(),
        }
    }

    /// The convolution's own delay, graph-rate frames
    /// (the chain's; the playing side's in A/B).
    pub fn conv_latency_frames(&self) -> usize {
        match self {
            Self::Bypass => 0,
            Self::Single(c) | Self::Resample(c) => c.conv_latency_frames(),
            Self::Ab(ab) => ab.conv_latency_frames(),
        }
    }

    /// Output frames the chain plays after its last input frame: its
    /// latency plus a convolution IR's ring ([`Chain::tail_out_frames`]).
    pub fn tail_out_frames(&self) -> usize {
        match self {
            Self::Bypass => 0,
            Self::Single(c) | Self::Resample(c) => c.tail_out_frames(),
            Self::Ab(ab) => ab.tail_out_frames(),
        }
    }

    /// Read and learn the output's virtual DAC headroom `store` from the
    /// next block on ([`audivane_dsp_core::output::dac_headroom`]): the output
    /// attaches it to every chain it plays, so a swap keeps the need
    /// without copying it. Real-time safe.
    pub(crate) fn attach_headroom(&mut self, store: &Arc<DacHeadroom>) {
        match self {
            Self::Bypass => {}
            Self::Single(c) | Self::Resample(c) => c.attach_headroom(store),
            Self::Ab(ab) => ab.attach_headroom(store),
        }
    }

    /// Carry DC-blocker filter history over from `from` when cutoff, sample
    /// rate, and channel count match (single chain or matching A/B sides), so
    /// an EQ-only edit does not restart the filter from zero.
    pub(crate) fn inherit_dc_block_state(&mut self, from: &ActiveChain) {
        match (self, from) {
            (Self::Single(dst), Self::Single(src)) => {
                if let (Some(d), Some(s)) = (dst.dc_block_mut(), src.dc_block()) {
                    d.inherit_state(s);
                }
            }
            (Self::Ab(dst), Self::Ab(src)) => {
                if let (Some(d), Some(s)) = (dst.dc_block_a_mut(), src.dc_block_a()) {
                    d.inherit_state(s);
                }
                if let (Some(d), Some(s)) = (dst.dc_block_b_mut(), src.dc_block_b()) {
                    d.inherit_state(s);
                }
            }
            (Self::Ab(dst), Self::Single(src)) => {
                if let Some(s) = src.dc_block() {
                    if let Some(d) = dst.dc_block_a_mut() {
                        d.inherit_state(s);
                    }
                    if let Some(d) = dst.dc_block_b_mut() {
                        d.inherit_state(s);
                    }
                }
            }
            (Self::Single(dst), Self::Ab(src)) => {
                // Disabling A/B builds the single chain from chain A, so always
                // carry outgoing side A's state regardless of which side was audible.
                if let (Some(d), Some(s)) = (dst.dc_block_mut(), src.dc_block_a()) {
                    d.inherit_state(s);
                }
            }
            _ => {}
        }
    }

    /// Carry the playing chain's filter state over to this one, which
    /// warms up next to it for a swap ([`Chain::inherit_filter_state`]): an
    /// edit that keeps the convolution and its input (nothing before it
    /// changed) plays the convolver on rather than starting it from
    /// silence. Returns whether the convolution was handed over (true
    /// without one); one that was not needs [`Self::conv_ring_frames`] of
    /// warm-up to play its whole response. Real-time safe.
    ///
    /// Call it once the chain is on the stream's frame grid
    /// ([`Self::align_to`] clears state): an align that clears it later
    /// undoes the handover. `max_copy_bytes` bounds the convolution state
    /// copied ([`handover_budget`]); a larger one is not handed over.
    pub(crate) fn inherit_filter_state(
        &mut self,
        from: &mut ActiveChain,
        max_copy_bytes: usize,
    ) -> bool {
        match (self, from) {
            (Self::Single(dst), Self::Single(src)) => dst.inherit_filter_state(src, max_copy_bytes),
            (Self::Ab(dst), Self::Ab(src)) => dst.inherit_filter_state(src, max_copy_bytes),
            (Self::Ab(dst), Self::Single(src)) => {
                dst.inherit_filter_state_from_single(src, max_copy_bytes)
            }
            (Self::Single(dst), Self::Ab(src)) => {
                dst.inherit_filter_state_from_ab(src, max_copy_bytes)
            }
            (dst, _) => dst.conv_ring_frames() == 0,
        }
    }

    /// Take the playing chain over in place for an edit before an
    /// unchanged convolution ([`Chain::take_over_upstream`]: its
    /// convolution and later stages move here, the edit fades in at the
    /// convolution's input): this chain then replaces it at once. Single
    /// chains only (an A/B pair warms up). `max_copy_bytes` bounds the state
    /// copied ([`handover_budget`]). Real-time safe.
    pub(crate) fn take_over_upstream(
        &mut self,
        from: &mut ActiveChain,
        max_copy_bytes: usize,
    ) -> bool {
        match (self, from) {
            (Self::Single(dst), Self::Single(src)) => dst.take_over_upstream(src, max_copy_bytes),
            _ => false,
        }
    }

    /// How long fresh upstream stages take to settle, in output frames,
    /// capped at the takeover's longest hold. For A/B, use the slower side.
    pub(crate) fn settle_out_frames(&self, out_rate: u32) -> usize {
        let cap = f64::from(out_rate) * audivane_dsp_core::chain::UPSTREAM_SETTLE_MAX_MS / 1000.0;
        let settle = match self {
            Self::Single(c) | Self::Resample(c) => c.settle_out_frames(),
            Self::Ab(ab) => ab.settle_out_frames(),
            Self::Bypass => 0.0,
        };
        if settle.is_finite() {
            settle.min(cap) as usize
        } else {
            cap as usize
        }
    }

    /// An upstream edit's fade is running in this chain
    /// ([`Chain::upstream_fading`]): the next swap waits for its end.
    pub(crate) fn upstream_fading(&self) -> bool {
        match self {
            Self::Single(c) | Self::Resample(c) => c.upstream_fading(),
            _ => false,
        }
    }

    /// Output frames a convolution rings past the chain's latency
    /// ([`Chain::conv_ring_frames`]; 0 without one).
    pub(crate) fn conv_ring_frames(&self) -> usize {
        match self {
            Self::Bypass => 0,
            Self::Single(c) | Self::Resample(c) => c.conv_ring_frames(),
            Self::Ab(ab) => ab.conv_ring_frames(),
        }
    }

    /// A chain warming up renders audio that is not played (and starts
    /// mid-signal, so its detector sees a start transient): it must not
    /// raise the need or count events until it becomes the audible one, and
    /// then starts a switch's fall from the cut heard.
    pub(crate) fn set_limiter_audible(&mut self, audible: bool) {
        match self {
            Self::Bypass => {}
            Self::Single(c) | Self::Resample(c) => c.set_learning(audible),
            Self::Ab(ab) => ab.set_learning(audible),
        }
    }

    /// The word the chain quantizes to, bits (32: none, the bypass).
    pub(crate) fn output_bits(&self) -> u32 {
        match self {
            Self::Bypass => 32,
            Self::Single(c) | Self::Resample(c) => c.output_bits(),
            Self::Ab(ab) => ab.output_bits(),
        }
    }

    /// Blocks of this chain a late channel worker made silent (its own:
    /// a chain warming up beside it does not count; 0 without workers).
    pub(crate) fn worker_late_blocks(&self) -> u64 {
        match self {
            Self::Bypass => 0,
            Self::Single(c) | Self::Resample(c) => c.worker_late_blocks(),
            Self::Ab(ab) => ab.worker_late_blocks(),
        }
    }

    pub fn max_block(&self) -> usize {
        match self {
            Self::Bypass => usize::MAX,
            Self::Single(c) | Self::Resample(c) => c.max_block(),
            Self::Ab(ab) => ab.max_block(),
        }
    }

    pub fn ab_select(&mut self, side: Side, crossfade_frames: usize) {
        if let Self::Ab(ab) = self {
            ab.select(side, crossfade_frames);
        }
    }

    /// Each Harmonics side's output calibration for the load in use, with
    /// the key of what it is measured for (A, B; a single chain takes A's),
    /// as the chain is built. Off the audio thread.
    pub(crate) fn set_load_calibration(&mut self, cal: [LoadCalibration; 2]) {
        match self {
            Self::Single(c) => c.set_load_calibration_info(cal[0]),
            Self::Ab(ab) => ab.set_load_calibration_info(cal),
            Self::Bypass | Self::Resample(_) => {}
        }
    }

    /// A calibration only reaches a side that was built for its key.
    pub(crate) fn land_load_calibration(&mut self, key: u64, required_db: Option<f64>) -> bool {
        match self {
            Self::Single(c) => c.land_load_measurement(key, required_db),
            Self::Ab(ab) => ab.land_load_measurement(key, required_db),
            Self::Bypass | Self::Resample(_) => false,
        }
    }

    fn load_calibration(&self) -> [LoadCalibration; 2] {
        match self {
            Self::Single(c) => [c.load_calibration_info(), LoadCalibration::default()],
            Self::Ab(ab) => ab.load_calibration_info(),
            _ => [LoadCalibration::default(); 2],
        }
    }

    fn live_load_db(&self) -> [f64; 2] {
        match self {
            Self::Single(c) => [c.live_load_db(), 0.0],
            Self::Ab(ab) => ab.live_load_db(),
            _ => [0.0; 2],
        }
    }

    pub(super) fn load_edit_from(&self, old: &Self) -> bool {
        std::mem::discriminant(self) == std::mem::discriminant(old)
            && self
                .load_calibration()
                .into_iter()
                .zip(old.load_calibration())
                .any(|(new, old)| new.edits_load(old))
    }

    /// Seed a replacement from the predicted level at the last played
    /// correction. EQ rebuilds of a path mid-ramp inherit that correction.
    pub(super) fn seed_load_from(&mut self, old: &Self) -> bool {
        if std::mem::discriminant(self) != std::mem::discriminant(old) {
            return false;
        }
        let new_cal = self.load_calibration();
        let old_cal = old.load_calibration();
        let db = old.live_load_db();
        let (old_trim, new_trim) = match (&*self, old) {
            (Self::Ab(new), Self::Ab(old)) => (old.load_match_trims().0, new.load_match_trims().1),
            _ => ([0.0; 2], [0.0; 2]),
        };
        let edited = new_cal
            .into_iter()
            .zip(old_cal)
            .any(|(new, old)| new.edits_load(old));
        let seed = std::array::from_fn(|k| {
            let (new, old) = (new_cal[k], old_cal[k]);
            // A load edit can change the other side's analytic trim,
            // even when that side has Harmonics off (both keys are zero).
            let trim_changed = (old_trim[k] - new_trim[k]).abs() > 1e-9;
            let continuing =
                new.key == old.key && (db[k] != new.target_db() || (edited && trim_changed));
            (new.edits_load(old) || continuing)
                .then(|| new.entry_db(old, db[k] + old_trim[k], new_trim[k]))
        });
        match self {
            Self::Single(c) => {
                let Some(db) = seed[0] else { return false };
                c.seed_load_db(db);
            }
            Self::Ab(ab) if seed != [None; 2] => ab.seed_load_db(seed),
            _ => return false,
        }
        true
    }

    fn moving_load(&self) -> [bool; 2] {
        let db = self.live_load_db();
        let cal = self.load_calibration();
        std::array::from_fn(|k| (db[k] - cal[k].target_db()).abs() > 1e-9)
    }

    pub(super) fn load_settled(&self) -> bool {
        self.moving_load() == [false; 2]
    }

    pub(super) fn freeze_load(&mut self) {
        let held = self.moving_load();
        match self {
            Self::Single(c) if held[0] => c.seed_load_db(c.live_load_db()),
            Self::Ab(ab) => ab.freeze_load(held),
            _ => {}
        }
    }

    pub(super) fn release_load(&mut self) {
        match self {
            Self::Single(c) => c.release_load(),
            Self::Ab(ab) => ab.release_load(),
            _ => {}
        }
    }

    /// A new offset for B on an A/B pair (a 50 ms ramp); nothing for any
    /// other chain. Allocation-free.
    pub fn ab_set_level_offset(&mut self, offset_db: f64) {
        if let Self::Ab(ab) = self {
            ab.set_level_offset_db(offset_db);
        }
    }

    /// Meter an A/B pair for the measurement `epoch` (0 stops); nothing
    /// for any other chain.
    pub(super) fn set_ab_measure_epoch(&mut self, epoch: u32) {
        if let Self::Ab(ab) = self {
            ab.set_measure_epoch(epoch);
        }
    }

    /// Hand an A/B pair's completed measurement hops to `meters`.
    pub(super) fn drain_ab_hops(&mut self, meters: &MeterBank, swap_seq: u64) {
        if let Self::Ab(ab) = self {
            while let Some(hop) = ab.pop_measure_hop() {
                meters.ab_hops.push(swap_seq, hop);
            }
        }
    }

    /// Apply an A/B side without a crossfade.
    ///
    /// The selection is engine state, not chain-build metadata: this is used
    /// off-RT right before a chain is published and on RT when a queued chain is
    /// about to be installed, so a later selection is never lost.
    pub fn apply_ab_side(&mut self, side: AbSide) {
        if let Self::Ab(ab) = self {
            let side = match side {
                AbSide::A => Side::A,
                AbSide::B => Side::B,
            };
            ab.select(side, 0);
        }
    }

    pub fn reset(&mut self) {
        match self {
            Self::Bypass => {}
            Self::Single(c) | Self::Resample(c) => c.reset(),
            Self::Ab(ab) => ab.reset(),
        }
    }

    /// Process either block form: the source's
    /// interleaved `f32`, or the varispeed stage's planar `f64` output (the
    /// same block for every chain).
    pub(crate) fn process_in_with_gain(
        &mut self,
        input: DspIn<'_>,
        out: &mut [i32],
        channels: usize,
        max_chunk: usize,
        gain: &mut StereoGainRamp,
        tap: Option<&mut [f32]>,
    ) -> ClipStats {
        self.process_in_with_gain_live(input, out, channels, max_chunk, gain, tap, None)
    }

    /// Render one swap chunk. The main processor renders synchronously.
    /// The follower checks its PCM deadline before preparing the buffers.
    #[inline]
    pub(crate) fn render_swap_block<'input, 'output>(
        &mut self,
        buffers: impl FnOnce() -> (DspIn<'input>, &'output mut [i32]),
        channels: usize,
        max_chunk: usize,
        gain: &mut StereoGainRamp,
        follower: Option<FollowerSwapWindow>,
    ) -> SwapBlock {
        if let Some(window) = &follower {
            if window.deadline.is_some_and(|limit| Instant::now() >= limit) {
                return SwapBlock {
                    render: SwapRender::Late,
                    missed_deadline: true,
                };
            }
            self.set_harmonics_master_volume(window.master_volume);
        }
        let (input, out) = buffers();
        let follower_render = follower.map(|window| {
            (
                window.deadline,
                self.begin_follower_render(window.worker_window),
            )
        });

        self.process_in_with_gain(input, out, channels, max_chunk, gain, None);

        if let Some((deadline, late_before)) = follower_render {
            let block = self.finish_follower_render(late_before);
            let missed_deadline =
                block.late || deadline.is_some_and(|limit| Instant::now() >= limit);
            let render = if block.complete {
                SwapRender::Ready
            } else if self.follower_worker_poisoned() {
                SwapRender::Unavailable
            } else {
                SwapRender::Late
            };
            SwapBlock {
                render,
                missed_deadline,
            }
        } else {
            SwapBlock {
                render: SwapRender::Ready,
                missed_deadline: false,
            }
        }
    }

    /// Render a follower's chunk and report output availability and pressure.
    pub(crate) fn process_follower(
        &mut self,
        input: DspIn<'_>,
        out: &mut [i32],
        channels: usize,
        max_chunk: usize,
        gain: &mut StereoGainRamp,
        worker_window: Option<Instant>,
    ) -> FollowerBlock {
        let before = self.begin_follower_render(worker_window);
        self.process_in_with_gain(input, out, channels, max_chunk, gain, None);
        self.finish_follower_render(before)
    }

    fn begin_follower_render(&mut self, worker_window: Option<Instant>) -> u64 {
        let late_before = self.worker_late_blocks();
        if let Self::Single(chain) = self {
            chain.set_follower_worker_window(worker_window);
        }
        late_before
    }

    fn finish_follower_render(&self, late_before: u64) -> FollowerBlock {
        FollowerBlock {
            complete: !matches!(self, Self::Single(c) if !c.follower_render_complete()),
            late: self.worker_late_blocks() != late_before,
        }
    }

    pub(crate) fn follower_worker_pending(&self) -> bool {
        matches!(self, Self::Single(c) if c.follower_worker_pending())
    }

    pub(crate) fn follower_worker_poisoned(&self) -> bool {
        matches!(self, Self::Single(c) if c.follower_worker_poisoned())
    }

    /// The effective master volume for a harmonics stage whose drive
    /// follows it ([`Chain::set_harmonics_master_volume`]); a store,
    /// real-time safe.
    pub(crate) fn set_harmonics_master_volume(&mut self, volume_db: f64) {
        match self {
            Self::Single(c) => c.set_harmonics_master_volume(volume_db),
            Self::Ab(ab) => ab.set_harmonics_master_volume(volume_db),
            Self::Bypass | Self::Resample(_) => {}
        }
    }

    /// Copy the harmonics stage's input and output (the side playing) from the next
    /// block on ([`Chain::set_harmonics_tap`]); a flag, real-time safe.
    pub(crate) fn set_harmonics_tap(&mut self, on: bool) {
        match self {
            Self::Single(c) => c.set_harmonics_tap(on),
            Self::Ab(ab) => ab.set_harmonics_tap(on),
            Self::Bypass | Self::Resample(_) => {}
        }
    }

    /// [`Self::process_in_with_gain`], each chain call's harmonics tap
    /// queued to `live` at its output rate.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn process_in_with_gain_live(
        &mut self,
        input: DspIn<'_>,
        out: &mut [i32],
        channels: usize,
        max_chunk: usize,
        gain: &mut StereoGainRamp,
        mut tap: Option<&mut [f32]>,
        mut live: Option<(&mut HarmonicsLiveRt, u32)>,
    ) -> ClipStats {
        let in_frames = input.frames(channels);
        #[cfg(test)]
        crate::engine::processor::tests::pp_swap::RENDERED_FRAMES
            .update(|n| n.map(|n| n + in_frames));
        if let Some((l, rate)) = live.as_mut()
            && matches!(self, Self::Bypass)
        {
            l.push(None, false, *rate, None);
        }
        match self {
            Self::Bypass => {
                match input {
                    DspIn::F32(input) => {
                        if let Some(tap) = tap.as_deref_mut() {
                            let n = input.len().min(tap.len());
                            tap[..n].copy_from_slice(&input[..n]);
                        }
                        gain.process_interleaved_f32_to_i32(input, out, channels);
                    }
                    // The stage never feeds a bypass chain that plays
                    // alone (`DaemonProcessor::varispeed`), but a swap's
                    // outgoing one hears its block while the incoming chain
                    // takes over: it plays it as the source, scaled the same.
                    DspIn::Planar { chans, frames, .. } => {
                        for f in 0..frames {
                            let g = gain.next_frame();
                            for (c, chan) in chans.iter().enumerate().take(channels) {
                                let x = chan.get(f).copied().unwrap_or(0.0);
                                let i = f * channels + c;
                                if let Some(t) = tap.as_deref_mut().and_then(|t| t.get_mut(i)) {
                                    *t = x as f32;
                                }
                                if let Some(o) = out.get_mut(i) {
                                    *o = (x * g[c.min(2)] * 2_147_483_648.0).round() as i32;
                                }
                            }
                        }
                    }
                }
                ClipStats::default()
            }
            Self::Single(c) | Self::Resample(c) => {
                let limit = c.max_block().min(max_chunk).max(1);
                let mut total = ClipStats::default();
                let mut done = 0usize;
                let mut out_at = 0usize;
                while done < in_frames || (in_frames == 0 && done == 0) {
                    let take = (in_frames - done).min(limit);
                    let n_out = c.output_frames(take) * channels;
                    let out_s = &mut out[out_at..out_at + n_out];
                    let tap_s = tap.as_deref_mut().map(|t| &mut t[out_at..]);
                    let stats = match input.slice(channels, done, take) {
                        DspIn::F32(in_s) => {
                            c.process_f32_with_gain_tapped(in_s, out_s, gain, tap_s)
                        }
                        DspIn::Planar {
                            chans, transparent, ..
                        } => c.process_planar_with_gain_tapped(
                            &chans[..channels],
                            out_s,
                            gain,
                            tap_s,
                            transparent,
                        ),
                    };
                    if let Some((l, rate)) = live.as_mut() {
                        let tap = c.harmonics_tap();
                        if c.uses_stage_overlap() && n_out > 0 && tap.is_none() {
                            l.mark_gap();
                        }
                        l.push(
                            tap,
                            c.has_harmonics(),
                            *rate,
                            Some(c.harmonics_tap_config()),
                        );
                    }
                    if in_frames <= limit {
                        return stats;
                    }
                    total.merge(stats);
                    done += take;
                    out_at += n_out;
                }
                total
            }
            Self::Ab(ab) => {
                let limit = ab.max_block().min(max_chunk).max(1);
                let mut total = ClipStats::default();
                let mut done = 0usize;
                let mut out_at = 0usize;
                while done < in_frames || (in_frames == 0 && done == 0) {
                    let take = (in_frames - done).min(limit);
                    let n_out = ab.output_frames(take) * channels;
                    let out_s = &mut out[out_at..out_at + n_out];
                    let tap_s = tap.as_deref_mut().map(|t| &mut t[out_at..]);
                    let stats = match input.slice(channels, done, take) {
                        DspIn::F32(in_s) => {
                            ab.process_f32_with_gain_tapped(in_s, out_s, gain, tap_s)
                        }
                        DspIn::Planar {
                            chans, transparent, ..
                        } => ab.process_planar_with_gain_tapped(
                            &chans[..channels],
                            out_s,
                            gain,
                            tap_s,
                            transparent,
                        ),
                    };
                    if let Some((l, rate)) = live.as_mut() {
                        let tap = ab.harmonics_tap();
                        let config = tap.as_ref().map(|t| ab.harmonics_tap_config(t.side));
                        l.push(tap, ab.has_harmonics(), *rate, config);
                    }
                    if in_frames <= limit {
                        return stats;
                    }
                    total.merge(stats);
                    done += take;
                    out_at += n_out;
                }
                total
            }
        }
    }
}

/// A block for the chains: the source's interleaved `f32` (the stage off:
/// each chain's first step converts it exactly, so this is the same block
/// for all of them), or the varispeed stage's planar `f64` output, handed
/// to every chain as it is (no rounding back to `f32`).
#[derive(Clone, Copy)]
pub(crate) enum DspIn<'a> {
    F32(&'a [f32]),
    Planar {
        chans: [&'a [f64]; MAX_METER_CHANNELS],
        frames: usize,
        /// The samples are the source's exactly (never, after the stage).
        transparent: bool,
    },
}

impl<'a> DspIn<'a> {
    /// As [`Self::planar`], `transparent` when the samples are `f32` values
    /// a client could have sent (a measurement's file).
    pub(crate) fn planar_with(bufs: &'a [Vec<f64>], frames: usize, transparent: bool) -> Self {
        match Self::planar(bufs, frames) {
            Self::Planar { chans, frames, .. } => Self::Planar {
                chans,
                frames,
                transparent,
            },
            other => other,
        }
    }

    /// The first `frames` frames of `bufs` (at most [`MAX_METER_CHANNELS`]).
    pub(crate) fn planar(bufs: &'a [Vec<f64>], frames: usize) -> Self {
        let mut chans: [&[f64]; MAX_METER_CHANNELS] = [&[]; MAX_METER_CHANNELS];
        for (c, b) in chans.iter_mut().zip(bufs.iter()) {
            *c = &b[..frames];
        }
        Self::Planar {
            chans,
            frames,
            transparent: false,
        }
    }

    pub(crate) fn frames(&self, channels: usize) -> usize {
        match self {
            Self::F32(x) => x.len() / channels.max(1),
            Self::Planar { frames, .. } => *frames,
        }
    }

    /// Frames `start..start + len`.
    pub(crate) fn slice(&self, channels: usize, start: usize, len: usize) -> Self {
        match *self {
            Self::F32(x) => Self::F32(&x[start * channels..(start + len) * channels]),
            Self::Planar {
                chans, transparent, ..
            } => {
                let mut out = chans;
                for c in out.iter_mut().take(channels) {
                    *c = &c[start..start + len];
                }
                Self::Planar {
                    chans: out,
                    frames: len,
                    transparent,
                }
            }
        }
    }
}
