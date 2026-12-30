//! Real-time audio processor (`DaemonProcessor`) implementing
//! `audivane_io_core::driver::EngineAudioProcessor`.
//!
//! Runs strictly allocation-free and lock-free on the ALSA RT thread:
//! - Lock-free `rtrb` command queue receives rebuilt `Chain` / `AbChain` objects,
//!   A/B select switches, and injected self-test jobs.
//! - Old `Chain` / `AbChain` allocations are returned via a second `rtrb` queue
//!   to be dropped off the RT thread.
//! - Chain swaps crossfade using a pre-allocated scratch buffer or fade
//!   through silence when latency changes or two PP triode chains would overlap.
//! - Per-channel peak and RMS meters are accumulated into lock-free atomics.

mod block;
mod chain;
mod cmd;
mod meters;
mod mode;
mod swap;
#[cfg(test)]
pub(super) mod tests;
mod traits;
mod volume;

use crate::engine::harmonics_live::HarmonicsLiveRt;
use crate::engine::measure::{MasterMeasure, MeasureSlot};
use crate::engine::spectrum::SpectrumRt;
use crate::engine::tee::{StageView, TeeRt};
use crate::engine::varispeed::{VarispeedApplied, VarispeedRt, VarispeedRtCmd};
use audivane_dsp_core::level::gain::{MuteRamp, StereoGainRamp};
use audivane_dsp_core::output::dac_headroom::DacHeadroom;
use audivane_dsp_core::output::dither::TpdfDither;
use audivane_dsp_core::time::drift::FRAME;
use audivane_dsp_core::time::varispeed::Varispeed;
use audivane_protocol::RateRatio;
use block::out_rate;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, AtomicU32, AtomicU64, Ordering};
use swap::Transition;

pub use chain::ActiveChain;
pub(crate) use chain::{
    DspIn, FollowerSwapWindow, SerialHandover, SwapRender, handover_budget, warm_ring_cap,
};
pub use cmd::{PendingSwap, PlayMode, RtDspCmd, SelfTestJob};
pub use meters::{MAX_METER_CHANNELS, MeterBank};
pub(crate) use swap::{
    OutFade, SWAP_CROSSFADE_MS, SWAP_FADE_HALF_MS, SerialFadeIn, SwapFade, SwapPhase,
};
pub use volume::{SharedVolume, VolumeTarget};

const RECYCLE_STASH_CAP: usize = 4;
/// Recent load calibration landings the processor keeps for chains still
/// on their way ([`RtDspCmd::LoadCalibration`]).
pub(crate) const LOAD_LANDED: usize = 4;

/// The producer and consumer count the same FIFO of successful selects.
/// Clearing a pair retires its commands without enqueueing an audible
/// switch on the outgoing chain. Selections within a pair keep their order.
#[derive(Clone, Default)]
pub(super) struct AbSelectCursor {
    count: u64,
    retired_through: Arc<AtomicU64>,
}

impl AbSelectCursor {
    pub(super) fn sent(&mut self) {
        self.count += 1;
    }

    pub(super) fn retire_pair(&self) {
        self.retired_through.store(self.count, Ordering::Release);
    }

    fn receive(&mut self) -> bool {
        self.count += 1;
        self.count > self.retired_through.load(Ordering::Acquire)
    }
}

/// Real-time audio processor bridging `PlatformDriver` and `dsp-core`.
pub struct DaemonProcessor {
    active_chain: ActiveChain,
    fractional_rungs: Arc<AtomicU32>,
    active_generation: u64,
    custom_hold_target: meters::CustomTarget,
    cap_landing: Option<crate::control::overload::class_ab::CapLanding>,
    active_generation_atomic: Arc<AtomicU64>,
    /// Packed `(active_generation << 1) | u64::from(in_flight)` updated
    /// atomically after `swap_phase` / `held_swap` transitions so readers
    /// never see a promoted generation before `in_flight` flips on.
    swap_state: Arc<AtomicU64>,
    active_swap_seq: u64,
    requested_swap_seq: Option<Arc<AtomicU64>>,
    newest_queued_seq: u64,
    /// Recent fraction of the callback period spent processing audio.
    processing_load: Option<f64>,
    last_processing_load: Option<f64>,
    /// Chains installed so far (a measurement faults on a swap).
    chain_installs: u64,
    swap_phase: SwapPhase,
    dsp_enabled: bool,
    /// The last DSP toggle has the chain for its new mode on its way
    /// ([`RtDspCmd::SetDspEnabledHolding`]); cleared when that chain installs
    /// (the DSP chain with DSP on, the resample-only one with DSP off), when no
    /// chain does (a reopen to x1), or by a plain [`RtDspCmd::SetDspEnabled`]
    /// (the engine cancels it). An older swap of the outgoing kind installing
    /// (an edit just before the toggle) keeps it.
    hold_outgoing: bool,
    max_block: usize,
    active_rate: u32,
    /// The device ratio of the last update or block ([`Self::plays_active`]).
    running_ratio: RateRatio,
    /// Input position the next DSP block starts at (the driver's frame
    /// grid; see `EngineAudioProcessor::process_block`). New chains join
    /// the stream here.
    next_pos: u64,
    ab_side: Arc<AtomicU8>,
    ab_selects: Option<AbSelectCursor>,
    shared_volume: Arc<SharedVolume>,
    volume_gen: u64,
    volume_target: VolumeTarget,
    dsp_gain: StereoGainRamp,
    direct_mute: MuteRamp,
    /// Dither for the Direct / bypass paths while their digital gain is not
    /// unity, at the DAC's bit depth ([`Self::dac_bits_handle`]; 32 = none).
    direct_dither: TpdfDither,
    dac_bits: Arc<AtomicU32>,
    meters: Arc<MeterBank>,
    meter_after_injection: bool,
    cmd_rx: rtrb::Consumer<RtDspCmd>,
    swap_rx: rtrb::Consumer<PendingSwap>,
    recycle_tx: rtrb::Producer<ActiveChain>,
    recycle_stash: [Option<ActiveChain>; RECYCLE_STASH_CAP],
    swap_scratch: Vec<i32>,
    /// Floating-point chain output for the post spectrum tap, captured just
    /// before the quantizer/dither.
    post_scratch: Vec<f32>,
    selftest_scratch: Vec<i32>,
    spectrum: Option<SpectrumRt>,
    /// The harmonics live view's rings ([`HarmonicsLiveRt`]).
    harmonics_live: Option<HarmonicsLiveRt>,
    /// The varispeed stage's slot (before every chain).
    vs: VarispeedRt,
    /// The toggle and fade in flight ([`Transition`]): on top of whatever
    /// a chain swap does, so a swap never eats a fade.
    transition: Transition,
    /// The newest queued swap, taken (coalesced, latest wins) but not
    /// begun: it waits while the swap phase is busy or a transition holds
    /// it for its switch.
    held_swap: Option<PendingSwap>,
    /// Negotiated period. Use the latest block only without a live PCM.
    device_period: Option<u32>,
    period_frames: usize,
    /// Multi-device: the followers' tee, the master's position at the DAC,
    /// the command log and the alignment delay (`tee`). Inert until a
    /// follower is attached.
    tee: TeeRt,
    /// Stem playback: one shared stage on the source ahead of the tee
    /// (`engine::stems`). Inert until a host installs a stage.
    stems: crate::engine::stems::StemsSlot,
    /// Measurement playback (`measure_play`): the mute of other streams
    /// and the file on the routed channels. Inert until a job is posted.
    measure: MasterMeasure,
    /// The output's virtual DAC headroom ([`audivane_dsp_core::output::dac_headroom`]):
    /// every chain it plays reads and learns it; reset with the stream.
    dac_headroom: Arc<DacHeadroom>,
    /// The latest [`RtDspCmd::LoadCalibration`] landings (key, dB; key 0:
    /// empty), oldest first: a chain built before its value landed takes
    /// it as it arrives (`prepare_incoming`).
    load_landed: [(u64, Option<f64>); LOAD_LANDED],
}

impl DaemonProcessor {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        initial_chain: ActiveChain,
        dsp_enabled: bool,
        channels: usize,
        max_block: usize,
        max_ratio: usize,
        initial_rate: u32,
        ab_side: Arc<AtomicU8>,
        meters: Arc<MeterBank>,
        cmd_rx: rtrb::Consumer<RtDspCmd>,
        swap_rx: rtrb::Consumer<PendingSwap>,
        recycle_tx: rtrb::Producer<ActiveChain>,
    ) -> Self {
        let dac_headroom = DacHeadroom::new_shared();
        let mut initial_chain = initial_chain;
        initial_chain.attach_headroom(&dac_headroom);
        let scratch_max_block = max_block.max(8192);
        let scratch_len = scratch_max_block * max_ratio.max(16) * channels.max(1);
        let rate = initial_rate.max(8_000);
        Self {
            fractional_rungs: Arc::new(AtomicU32::new(initial_chain.fractional_rungs())),
            active_chain: initial_chain,
            active_generation: 0,
            custom_hold_target: Default::default(),
            cap_landing: None,
            active_generation_atomic: Arc::new(AtomicU64::new(0)),
            swap_state: Arc::new(AtomicU64::new(0)),
            active_swap_seq: 0,
            requested_swap_seq: None,
            newest_queued_seq: 0,
            processing_load: None,
            last_processing_load: None,
            chain_installs: 0,
            swap_phase: SwapPhase::Idle,
            dsp_enabled,
            hold_outgoing: false,
            max_block: scratch_max_block,
            active_rate: rate,
            running_ratio: RateRatio::ONE,
            next_pos: 0,
            ab_side,
            ab_selects: None,
            shared_volume: Arc::new(SharedVolume::default()),
            volume_gen: 0,
            volume_target: VolumeTarget::default(),
            dsp_gain: StereoGainRamp::unity(rate),
            direct_mute: MuteRamp::unmuted(rate),
            direct_dither: TpdfDither::new(0x5eed_d17e),
            dac_bits: Arc::new(AtomicU32::new(32)),
            meters,
            meter_after_injection: false,
            cmd_rx,
            swap_rx,
            recycle_tx,
            recycle_stash: std::array::from_fn(|_| None),
            swap_scratch: vec![0i32; scratch_len],
            post_scratch: vec![0.0f32; scratch_len],
            selftest_scratch: vec![0i32; 4096 * channels.max(1)],
            spectrum: None,
            harmonics_live: None,
            vs: VarispeedRt::inert(),
            transition: Transition::Idle,
            held_swap: None,
            device_period: None,
            period_frames: 0,
            tee: TeeRt::inert(),
            stems: crate::engine::stems::StemsSlot::inert(),
            measure: MasterMeasure::inert(channels),
            dac_headroom,
            load_landed: [(0, None); LOAD_LANDED],
        }
    }
}

impl DaemonProcessor {
    /// Attach the slot measurement jobs arrive by (`measure_play`).
    pub fn with_measure(mut self, slot: Arc<MeasureSlot>, channels: usize) -> Self {
        self.measure = MasterMeasure::new(slot, channels);
        self
    }

    /// Attach the multi-device tee slot (built off-RT with its host,
    /// `tee::TeeHost::pair`, before the audio thread starts).
    pub fn with_tee(mut self, tee: TeeRt) -> Self {
        self.tee = tee;
        self
    }

    /// Attach the stem stage slot (`stems::StemsHost::pair`, before the
    /// audio thread starts).
    pub fn with_stems(mut self, stems: crate::engine::stems::StemsSlot) -> Self {
        self.stems = stems;
        self
    }

    /// The tee slot (tests).
    #[cfg(test)]
    pub(crate) fn tee(&self) -> &TeeRt {
        &self.tee
    }

    /// Multi-device: the master's map and the command log after a block of
    /// `out_frames` device frames (only while a follower is attached).
    /// `index`: the block's source index; `v0`: the stage before its call
    /// (`None`: no stage ran).
    #[allow(clippy::too_many_arguments)]
    fn track_master(
        &mut self,
        full: bool,
        planned: bool,
        index: u64,
        src_frames: usize,
        v0: Option<StageView>,
        ran: bool,
        out_frames: usize,
        ratio: RateRatio,
    ) {
        let chain_graph = self.active_chain.latency_out_frames() as f64 / ratio.as_f64();
        self.tee.note_chain_latency(chain_graph);
        let v1 = self.vs.tee_view();
        let span = match (full, ran, v0, v1) {
            (true, true, Some(v0), Some(v1)) => {
                let origin = self.tee.stage_origin(index, v0);
                let tee = &self.tee;
                self.vs
                    .drain_issued(|at, cmd| tee.log(origin + (at >> 1) as i128, cmd));
                // The next output frame sits a core output after the
                // core's next position (the ÷2 took one less at the
                // stage's start).
                let next = v1.acc.wrapping_add(v1.step);
                self.tee
                    .stage_block(origin + (next >> 1) as i128, v1.settled_state());
                Some((
                    self.tee.stage_span(index, v0, v1, chain_graph),
                    (v0.speed, v1.speed),
                    v0.ramping || v1.ramping,
                ))
            }
            (true, false, _, _) if !planned => {
                let first = self.tee.input_position(index);
                self.tee
                    .plain_block(first, first + src_frames as i128 * FRAME);
                Some((
                    self.tee.plain_span(index, src_frames, chain_graph),
                    (1.0, 1.0),
                    false,
                ))
            }
            _ => None,
        };
        match span {
            Some((span, speed, ramping)) => {
                self.tee.note_block(Some(span), out_frames, speed, ramping);
            }
            None => self.tee.note_block(None, out_frames, (1.0, 1.0), false),
        }
    }

    /// Where retired stretches (Keep pitch) go, to the same reaper as the
    /// varispeed stages (after [`Self::with_varispeed`]).
    pub fn with_stretch_recycle(
        mut self,
        recycle: rtrb::Producer<Box<audivane_dsp_core::time::tempo::TempoStretch>>,
    ) -> Self {
        self.vs =
            std::mem::replace(&mut self.vs, VarispeedRt::inert()).with_stretch_recycle(recycle);
        self
    }

    /// Attach the varispeed slot: stages arrive on `rx` and retire into
    /// `recycle` (constructed off-RT, before the audio thread starts; the
    /// buffers for `channels` channels are allocated here).
    pub fn with_varispeed(
        mut self,
        rx: rtrb::Consumer<VarispeedRtCmd>,
        recycle: rtrb::Producer<Box<Varispeed>>,
        channels: usize,
    ) -> Self {
        self.vs = VarispeedRt::new(rx, recycle, Arc::new(VarispeedApplied::default()), channels);
        self
    }

    /// The channel count blocks run at (the meters').
    fn vs_channels(&self) -> usize {
        self.meters.channels.load(Ordering::Relaxed) as usize
    }

    /// What the varispeed stage applies (published after every block).
    pub fn varispeed_applied(&self) -> Arc<VarispeedApplied> {
        self.vs.applied()
    }

    /// Attach the harmonics live view's rings (constructed off-RT, before
    /// the audio thread starts).
    pub fn with_harmonics_live(mut self, live: HarmonicsLiveRt) -> Self {
        self.harmonics_live = Some(live);
        self
    }

    /// Attach the live-spectrum rings (constructed off-RT, before the audio
    /// thread starts).
    pub fn with_spectrum(mut self, spectrum: SpectrumRt) -> Self {
        self.spectrum = Some(spectrum);
        self
    }

    /// Copy the pre tap and a quantized post tap. Used on paths that have no
    /// floating-point output (Direct / bypass / muted mismatch). No-op (and no
    /// atomics) until a client subscribes; allocation-free either way.
    #[inline]
    fn tap_spectrum_i32(&mut self, pre: &[f32], out: &[i32], graph_rate: u32, ratio: RateRatio) {
        let Some(spectrum) = self.spectrum.as_mut() else {
            return;
        };
        spectrum.push_pre(pre, graph_rate);
        spectrum.push_post_i32(out, out_rate(graph_rate, ratio));
    }

    #[cfg(test)]
    pub(crate) fn set_dsp_enabled_for_test(&mut self, enabled: bool) {
        self.dsp_enabled = enabled;
    }

    #[cfg(test)]
    pub(crate) fn meters(&self) -> &MeterBank {
        &self.meters
    }

    /// Start at `target` (settled, no ramp) instead of unity, so audio that
    /// plays before the builder's first volume publication is never louder
    /// than the stored volume. Construction only, before the audio thread.
    pub fn with_initial_volume(mut self, target: VolumeTarget) -> Self {
        self.shared_volume.store(target);
        self.volume_gen = 0;
        if let Some(t) = self.shared_volume.read_if_changed(&mut self.volume_gen) {
            self.volume_target = t;
            self.dsp_gain.set_volume_targets(
                t.volume_db,
                t.balance_db,
                t.muted,
                false,
                false,
                false,
            );
            self.direct_mute.set_muted(t.muted, false);
        }
        self
    }

    pub fn volume_handle(&self) -> Arc<SharedVolume> {
        Arc::clone(&self.shared_volume)
    }

    /// Hand the knob to every chain that runs this block (the one
    /// playing, and one warming up or fading), from the same read as the
    /// gain they get ([`Self::sync_volume_state`]): a chain whose Harmonics
    /// stage carries the knob divides it out of that gain for its end.
    fn sync_harmonics_volume(&mut self) -> f64 {
        let v = self.volume_target.knob_db;
        if !v.is_finite() {
            return v;
        }
        self.active_chain.set_harmonics_master_volume(v);
        match &mut self.swap_phase {
            SwapPhase::Warming { new_chain: c, .. }
            | SwapPhase::Crossfading { fading_old: c, .. }
            | SwapPhase::FadeOutOld { pending_new: c, .. }
            | SwapPhase::SerialFadeOut { pending_new: c, .. } => c.set_harmonics_master_volume(v),
            SwapPhase::Idle | SwapPhase::FadeInNew(_) | SwapPhase::SerialFadeIn(_) => {}
        }
        v
    }

    /// The DAC format's bit depth, set by the builder on every negotiation.
    pub fn dac_bits_handle(&self) -> Arc<AtomicU32> {
        Arc::clone(&self.dac_bits)
    }

    fn sync_volume_state(&mut self, out_rate: u32, ramp: bool) {
        let out_rate = out_rate.max(8_000);
        self.dsp_gain.set_sample_rate(out_rate);
        self.direct_mute.set_sample_rate(out_rate);
        if let Some(target) = self.shared_volume.read_if_changed(&mut self.volume_gen) {
            self.volume_target = target;
            self.dsp_gain.set_volume_targets(
                target.volume_db,
                target.balance_db,
                target.muted,
                false,
                false,
                ramp,
            );
            self.direct_mute.set_muted(target.muted, ramp);
        }
    }

    pub fn active_generation(&self) -> u64 {
        self.active_generation
    }

    /// Connect the builder before either end of the command ring runs.
    /// A standalone processor receives its selections from the ring alone.
    pub(super) fn bind_ab_selects(&mut self) -> AbSelectCursor {
        let sent = AbSelectCursor::default();
        self.ab_selects = Some(sent.clone());
        sent
    }

    pub(crate) fn with_requested_swap_seq(mut self, sequence: Arc<AtomicU64>) -> Self {
        self.requested_swap_seq = Some(sequence);
        self
    }

    fn requested_swap(&self) -> u64 {
        self.requested_swap_seq.as_ref().map_or_else(
            || self.newest_queued_seq.max(self.active_swap_seq),
            |seq| seq.load(Ordering::Acquire),
        )
    }

    pub fn fractional_rungs_handle(&self) -> Arc<AtomicU32> {
        Arc::clone(&self.fractional_rungs)
    }

    pub fn active_generation_handle(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.active_generation_atomic)
    }

    /// Packed `(active_generation << 1) | u64::from(in_flight)` handle for
    /// tear-free observation of the promoted generation together with whether
    /// any swap phase or held swap is still in flight on the RT thread.
    pub fn swap_state_handle(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.swap_state)
    }

    fn publish_swap_state(&self) {
        let in_flight = !matches!(self.swap_phase, SwapPhase::Idle) || self.held_swap.is_some();
        // Generations count config edits from 0: 2^63 of them (the top bit
        // this packing drops) cannot happen.
        let word = (self.active_generation << 1) | u64::from(in_flight);
        self.swap_state.store(word, Ordering::Release);
    }

    /// The generation of the chain warming up next to the active one (it
    /// runs on the audio thread, unheard, before it takes over), else the
    /// active one's.
    fn newest_running_generation(&self) -> u64 {
        match &self.swap_phase {
            SwapPhase::Warming { generation, .. } | SwapPhase::FadeOutOld { generation, .. } => {
                (*generation).max(self.active_generation)
            }
            _ => self.active_generation,
        }
    }

    pub fn active_swap_seq(&self) -> u64 {
        self.active_swap_seq
    }

    fn clear_custom_target(&mut self) {
        if self.custom_hold_target != meters::CustomTarget::Inactive {
            self.custom_hold_target = meters::CustomTarget::Inactive;
            self.meters.change_custom_target(self.custom_hold_target);
        }
    }

    fn set_active_swap(&mut self, generation: u64, swap_seq: u64) {
        self.clear_custom_target();
        // Negotiation can install a fresh chain at the same rates and
        // config generation. Its work cap starts fresh with the chain.
        if let Some(landing) = self.cap_landing.take() {
            self.meters.class_ab_cap.retire(landing);
            self.meters.class_ab_cap.inactive();
        }
        self.active_generation = generation;
        self.active_generation_atomic
            .store(generation, Ordering::Release);
        self.active_swap_seq = swap_seq;
        self.meters
            .chain_swap_seq
            .store(swap_seq, Ordering::Release);
    }
}

impl DaemonProcessor {
    /// Number of retired chains currently queued in the RT-owned bounded
    /// recycle stash (for testing / diagnostics).
    pub fn recycle_stash_len(&self) -> usize {
        self.recycle_stash.iter().filter(|s| s.is_some()).count()
    }

    fn free_stash_slots(&self) -> usize {
        self.recycle_stash.iter().filter(|s| s.is_none()).count()
    }

    /// Available slots to retire `ActiveChain` instances off-RT while keeping
    /// one emergency stash slot reserved for `reset_dsp_state`.
    fn recycle_capacity(&self) -> usize {
        self.recycle_tx.slots() + self.free_stash_slots().saturating_sub(1)
    }

    /// Flush any RT-stashed chains into `recycle_tx` without dropping.
    fn flush_recycle_stash(&mut self) {
        for slot in &mut self.recycle_stash {
            if let Some(chain) = slot.take()
                && let Err(rtrb::PushError::Full(returned)) = self.recycle_tx.push(chain)
            {
                *slot = Some(returned);
                break;
            }
        }
    }

    /// Retire `chain` off-RT if `recycle_tx` has capacity, else hold it in a
    /// pre-allocated RT stash slot.
    ///
    /// RT swap callers (`can_accept_swap()`, `clear_unadvanceable_swap_phase()`)
    /// require `recycle_capacity() >= 1`, which reserves one of the
    /// `RECYCLE_STASH_CAP` (4) slots for `reset_dsp_state()`, so a free stash
    /// slot always exists when `recycle_tx` is full. The fallback below is
    /// therefore unreachable unless that invariant is violated, and leaks via
    /// `std::mem::forget` rather than deallocating on the RT thread.
    fn push_recycle(&mut self, chain: ActiveChain) {
        self.flush_recycle_stash();
        if let Err(rtrb::PushError::Full(returned)) = self.recycle_tx.push(chain) {
            for slot in &mut self.recycle_stash {
                if slot.is_none() {
                    *slot = Some(returned);
                    return;
                }
            }
            // Reachable only if invariants were bypassed; leak rather than
            // deallocating on the RT thread.
            debug_assert!(
                false,
                "push_recycle invariant violated: recycle ring and stash both full"
            );
            std::mem::forget(returned);
        }
    }

    /// Only accept a new swap when no swap is currently in progress and there is
    /// guaranteed capacity to retire the old chain without ever dropping on RT.
    fn can_accept_swap(&self) -> bool {
        matches!(self.swap_phase, SwapPhase::Idle) && self.recycle_capacity() >= 1
    }

    fn apply_dsp_enabled(&mut self, en: bool, holding: bool) {
        self.dsp_enabled = en;
        self.hold_outgoing = holding;
    }
}

// The Class AB research harness (`classab-research`, the `classab-measure`
// example). At the end of the file so the production code's line numbers,
// and so the default binary, do not change.
#[cfg(feature = "classab-research")]
#[doc(hidden)]
pub mod class_ab_adaptive_measure;
