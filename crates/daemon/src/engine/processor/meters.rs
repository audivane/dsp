//! The per-channel meters the processor accumulates into atomics.

use crate::api::StageLoad;
use audivane_dsp_core::chain::StageTiming;
use audivane_dsp_core::level::ab_measure::AbHop;
use audivane_dsp_core::output::dither::ClipStats;
use audivane_protocol::ipc::Meters;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

pub const MAX_METER_CHANNELS: usize = 8;
const MAX_METER_CHANNELS_OR_DEFAULT: usize = MAX_METER_CHANNELS;
const SILENCE_FLOOR_DB: f64 = -160.0;
const STAGE_LOAD_SCALE: f64 = 4_096.0;

/// Lock-free atomic metering bank updated once per RT audio block and reset
/// on each [`MeterBank::read_and_reset`] call.
pub struct MeterBank {
    pub(super) channels: AtomicU32,
    peak_bits: [AtomicU64; MAX_METER_CHANNELS_OR_DEFAULT],
    input_peak_bits: [AtomicU64; MAX_METER_CHANNELS_OR_DEFAULT],
    chain_peak_bits: [AtomicU64; MAX_METER_CHANNELS_OR_DEFAULT],
    /// Blocks in the current window whose float peaks were measured.
    chain_blocks: AtomicU64,
    limiter_active: AtomicBool,
    limiter_headroom: AtomicU64,
    limiter_learned: AtomicU64,
    limiter_reduction: AtomicU64,
    limiter_events: AtomicU64,
    sum_sq_fixed: [AtomicU64; MAX_METER_CHANNELS_OR_DEFAULT],
    sample_count: [AtomicU64; MAX_METER_CHANNELS_OR_DEFAULT],
    clipped: AtomicU64,
    clipped_ch: [AtomicU64; MAX_METER_CHANNELS_OR_DEFAULT],
    /// Circuit solver samples at the clip and without a converged solve,
    /// since daemon start.
    circuit_clipped: AtomicU64,
    circuit_fallback: AtomicU64,
    /// A chain with a circuit played since daemon start.
    circuit_seen: AtomicBool,
    /// A/B overs counted to A and B (`f64` bits), since the last
    /// [`Self::reset_ab_overs`]; not cleared by a meter read.
    ab_overs_bits: [AtomicU64; 2],
    /// An A/B pair's shared headroom after the last block (`f64` bits; NaN
    /// when that block was not an A/B pair's, or since a pair was installed
    /// or the chain reset).
    ab_headroom_bits: AtomicU64,
    /// The last block was bypass away from x1 without a chain for the
    /// ratio, written as silence ([`Self::bypass_muted`]).
    bypass_muted: AtomicBool,
    /// Fault code only. Format the diagnostic off the audio thread.
    speaker_fault: AtomicU32,
    codec_fault: AtomicBool,
    /// Stage overlap delay on the active route, in output frames.
    stage_overlap_delay: AtomicU32,
    pub(in crate::engine) cpu_projection: crate::engine::cpu_projection::ProjectionMeter,
    /// Swap sequence (low 22 bits), then three 14-bit period shares.
    stage_load: AtomicU64,
    pub(crate) custom_hold: CustomHold,
    pub(crate) chain_swap_seq: AtomicU64,
    pub(crate) class_ab_cap: crate::control::overload::class_ab::CapMailbox,
    /// The running A/B level measurement's epoch, 0 when none runs.
    pub(super) ab_measure_epoch: AtomicU32,
    /// Swap sequence of the fully audible pair (0 when no pair is audible).
    pub(crate) ab_audible_swap_seq: AtomicU64,
    /// Its hops, from the audio thread to the control plane.
    pub(super) ab_hops: AbHopRing,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum CustomTarget {
    #[default]
    Inactive,
    Ready(u64),
    Held,
}

/// One word joins the request to its target. The processor advances the
/// epoch on every change of chain, playing revision or stream. Bit 1 says
/// a custom circuit is eligible, bit 0 requests its hold. A stale control
/// write fails even if the same circuit resumes after a stop.
#[derive(Default)]
pub(crate) struct CustomHold(AtomicU64);

impl CustomHold {
    const ACTIVE: u64 = 2;
    const REQUEST: u64 = 1;

    pub(crate) fn token(&self) -> u64 {
        let state = self.0.load(Ordering::Acquire);
        match state & 3 {
            Self::ACTIVE => state,
            0 => 0,
            _ => crate::api::CUSTOM_HELD,
        }
    }

    pub(crate) fn request(&self, token: u64) {
        if token & 3 == Self::ACTIVE {
            let _ = self.0.compare_exchange(
                token,
                token | Self::REQUEST,
                Ordering::Release,
                Ordering::Relaxed,
            );
        }
    }

    pub(super) fn requested(&self) -> bool {
        self.0.load(Ordering::Acquire) & Self::REQUEST != 0
    }
}

/// Hops an [`AbHopRing`] holds (25.6 s; the control plane drains it every
/// 100 ms). When full, new hops are dropped.
const AB_HOP_RING: usize = 256;

/// Single-producer (the audio thread), single-consumer ring of A/B
/// measurement hops: wait-free on the producer side. The consumer side
/// takes a mutex, off the audio thread only.
pub(super) struct AbHopRing {
    /// Hops written and read so far.
    written: AtomicU64,
    read: AtomicU64,
    /// `[epoch (and bit 32: limited), A bits, B bits, swap seq]` per slot.
    slots: [[AtomicU64; 4]; AB_HOP_RING],
    consumer: std::sync::Mutex<()>,
}

impl AbHopRing {
    fn new() -> Self {
        Self {
            written: AtomicU64::new(0),
            read: AtomicU64::new(0),
            slots: std::array::from_fn(|_| std::array::from_fn(|_| AtomicU64::new(0))),
            consumer: std::sync::Mutex::new(()),
        }
    }

    /// Audio thread only. Allocation-, lock- and wait-free.
    #[inline]
    pub(super) fn push(&self, swap_seq: u64, hop: AbHop) {
        let w = self.written.load(Ordering::Relaxed);
        if w.wrapping_sub(self.read.load(Ordering::Acquire)) >= AB_HOP_RING as u64 {
            return;
        }
        let slot = &self.slots[(w % AB_HOP_RING as u64) as usize];
        slot[0].store(
            u64::from(hop.epoch) | (u64::from(hop.limited) << 32),
            Ordering::Relaxed,
        );
        slot[1].store(hop.a.to_bits(), Ordering::Relaxed);
        slot[2].store(hop.b.to_bits(), Ordering::Relaxed);
        slot[3].store(swap_seq, Ordering::Relaxed);
        self.written.store(w.wrapping_add(1), Ordering::Release);
    }

    fn drain(&self, out: &mut Vec<(u64, AbHop)>) {
        let _consumer = self.consumer.lock().unwrap_or_else(|e| e.into_inner());
        let w = self.written.load(Ordering::Acquire);
        let mut r = self.read.load(Ordering::Relaxed);
        while r != w {
            let slot = &self.slots[(r % AB_HOP_RING as u64) as usize];
            let head = slot[0].load(Ordering::Relaxed);
            out.push((
                slot[3].load(Ordering::Relaxed),
                AbHop {
                    epoch: head as u32,
                    a: f64::from_bits(slot[1].load(Ordering::Relaxed)),
                    b: f64::from_bits(slot[2].load(Ordering::Relaxed)),
                    limited: head >> 32 & 1 == 1,
                },
            ));
            r = r.wrapping_add(1);
        }
        self.read.store(r, Ordering::Release);
    }
}

const FIXED_SCALE: f64 = 4_294_967_296.0; // 2^32

/// Lock-free atomic maximum on non-negative `f64` values stored as IEEE-754
/// bits in an [`AtomicU64`]. Positive finite floats compare identically to
/// unsigned integers, and `0.0_f64.to_bits() == 0`.
#[inline]
fn atomic_fetch_max_nonneg_f64(slot: &AtomicU64, value: f64) {
    if value.is_nan() || value <= 0.0 {
        return;
    }
    let bits = value.min(f64::MAX).to_bits();
    let mut cur = slot.load(Ordering::Relaxed);
    while bits > cur {
        match slot.compare_exchange_weak(cur, bits, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => break,
            Err(actual) => cur = actual,
        }
    }
}

/// Lock-free atomic add of a non-negative `f64` to one stored as bits.
#[inline]
fn atomic_add_nonneg_f64(slot: &AtomicU64, value: f64) {
    if value.is_nan() || value <= 0.0 {
        return;
    }
    let mut cur = slot.load(Ordering::Relaxed);
    loop {
        let next = (f64::from_bits(cur) + value).to_bits();
        match slot.compare_exchange_weak(cur, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => break,
            Err(actual) => cur = actual,
        }
    }
}

impl MeterBank {
    pub(crate) fn codec_fault(&self) -> Option<&'static str> {
        self.codec_fault.load(Ordering::Relaxed).then_some(
            "Live codec muted after an invalid sample or codec failure. Check the input, then switch the codec off and on."
        )
    }

    pub(super) fn set_codec_fault(&self, failed: bool) {
        if self.codec_fault.load(Ordering::Relaxed) != failed {
            self.codec_fault.store(failed, Ordering::Relaxed);
        }
    }

    pub(crate) fn speaker_fault(&self) -> Option<&'static str> {
        match self.speaker_fault.load(Ordering::Relaxed) {
            1 => Some("Speaker muted: invalid stereo layout"),
            2 => Some("Speaker muted: nonfinite input"),
            3 => Some("Speaker muted: profile peak exceeded. Reduce drive and retry."),
            4 => Some("Speaker muted: nonfinite output"),
            _ => None,
        }
    }

    pub(super) fn clear_speaker_fault(&self) {
        if self.speaker_fault.load(Ordering::Relaxed) != 0 {
            self.speaker_fault.store(0, Ordering::Relaxed);
        }
    }

    #[cfg(not(target_family = "wasm"))]
    pub(super) fn record_speaker_fault(&self, chain: &super::ActiveChain) {
        use audivane_dsp_core::coupled_fit::Fault;
        let fault = match chain {
            super::ActiveChain::Single(chain) => chain.speaker_fault(),
            super::ActiveChain::Ab(pair) => pair.speaker_fault(),
            _ => None,
        };
        let code = match fault {
            None => 0,
            Some(Fault::InvalidLayout) => 1,
            Some(Fault::NonfiniteInput) => 2,
            Some(Fault::PeakExceeded) => 3,
            Some(Fault::NonfiniteOutput) => 4,
        };
        if self.speaker_fault.load(Ordering::Relaxed) != code {
            self.speaker_fault.store(code, Ordering::Relaxed);
        }
    }

    pub fn new(channels: usize) -> Arc<Self> {
        Arc::new(Self {
            channels: AtomicU32::new((channels.clamp(1, MAX_METER_CHANNELS)) as u32),
            peak_bits: std::array::from_fn(|_| AtomicU64::new(0)),
            input_peak_bits: std::array::from_fn(|_| AtomicU64::new(0)),
            chain_peak_bits: std::array::from_fn(|_| AtomicU64::new(0)),
            chain_blocks: AtomicU64::new(0),
            limiter_active: AtomicBool::new(false),
            limiter_headroom: AtomicU64::new(0),
            limiter_learned: AtomicU64::new(0),
            limiter_reduction: AtomicU64::new(0),
            limiter_events: AtomicU64::new(0),
            sum_sq_fixed: std::array::from_fn(|_| AtomicU64::new(0)),
            sample_count: std::array::from_fn(|_| AtomicU64::new(0)),
            clipped: AtomicU64::new(0),
            clipped_ch: std::array::from_fn(|_| AtomicU64::new(0)),
            circuit_clipped: AtomicU64::new(0),
            circuit_fallback: AtomicU64::new(0),
            circuit_seen: AtomicBool::new(false),
            ab_overs_bits: std::array::from_fn(|_| AtomicU64::new(0)),
            ab_headroom_bits: AtomicU64::new(f64::NAN.to_bits()),
            bypass_muted: AtomicBool::new(false),
            speaker_fault: AtomicU32::new(0),
            codec_fault: AtomicBool::new(false),
            stage_overlap_delay: AtomicU32::new(0),
            cpu_projection: Default::default(),
            stage_load: AtomicU64::new(0),
            custom_hold: CustomHold::default(),
            chain_swap_seq: AtomicU64::new(0),
            class_ab_cap: Default::default(),
            ab_measure_epoch: AtomicU32::new(0),
            ab_audible_swap_seq: AtomicU64::new(0),
            ab_hops: AbHopRing::new(),
        })
    }

    pub(super) fn set_stage_overlap_delay(&self, delay: usize) {
        self.stage_overlap_delay
            .store(delay as u32, Ordering::Relaxed);
    }

    pub(crate) fn stage_overlap_delay(&self) -> u32 {
        self.stage_overlap_delay.load(Ordering::Relaxed)
    }

    /// Audio thread only. Discard the outgoing timing before publishing
    /// the new hold epoch to the control thread.
    pub(super) fn change_custom_target(&self, target: CustomTarget) {
        self.stage_load.store(0, Ordering::Relaxed);
        let epoch = (self.custom_hold.0.load(Ordering::Relaxed) & !3).wrapping_add(4);
        self.custom_hold.0.store(
            epoch
                | match target {
                    CustomTarget::Inactive => 0,
                    CustomTarget::Ready(_) => CustomHold::ACTIVE,
                    CustomTarget::Held => CustomHold::REQUEST,
                },
            Ordering::Release,
        );
    }

    pub(super) fn record_stage_load(
        &self,
        chain_swap_seq: u64,
        rate: u32,
        period_frames: usize,
        before: StageTiming,
        after: StageTiming,
    ) {
        if period_frames == 0 || after.frames == before.frames {
            return;
        }
        let scale = f64::from(rate) * STAGE_LOAD_SCALE / period_frames as f64;
        let pack =
            |elapsed: std::time::Duration| ((elapsed.as_secs_f64() * scale) as u64).min(0x3fff);
        let upsampler = pack(after.upsampler - before.upsampler);
        let circuit = pack(after.circuit - before.circuit);
        let class_ab = pack(after.class_ab - before.class_ab);
        self.stage_load.store(
            chain_swap_seq << 42 | upsampler << 28 | circuit << 14 | class_ab,
            Ordering::Relaxed,
        );
    }

    /// Add a block's circuit counts. Allocation- and lock-free.
    #[inline]
    pub(super) fn record_circuit(
        &self,
        delta: audivane_dsp_core::harmonics::circuit::channel::CircuitTotals,
    ) {
        if !self.circuit_seen.load(Ordering::Relaxed) {
            self.circuit_seen.store(true, Ordering::Relaxed);
        }
        if delta.clipped > 0 {
            self.circuit_clipped
                .fetch_add(delta.clipped, Ordering::Relaxed);
        }
        if delta.fallback > 0 {
            self.circuit_fallback
                .fetch_add(delta.fallback, Ordering::Relaxed);
        }
    }

    pub(crate) fn take_stage_load(&self, chain_swap_seq: u64) -> Option<StageLoad> {
        let packed = self.stage_load.swap(0, Ordering::Relaxed);
        let load = |shift: u32| ((packed >> shift) & 0x3fff) as f64 / STAGE_LOAD_SCALE;
        (packed & ((1 << 42) - 1) != 0 && packed >> 42 == chain_swap_seq & 0x3f_ffff).then(|| {
            StageLoad {
                upsampler: load(28),
                circuit: load(14),
                class_ab: load(0),
            }
        })
    }

    /// Meter an A/B pair for the level measurement `epoch` (0 stops). The
    /// audio thread picks it up on its next block.
    pub fn set_ab_measure_epoch(&self, epoch: u32) {
        self.ab_measure_epoch.store(epoch, Ordering::Release);
    }

    /// Append the measurement hops the audio thread completed since the
    /// last call to `out` (off the audio thread).
    pub fn take_ab_hops(&self, out: &mut Vec<(u64, AbHop)>) {
        self.ab_hops.drain(out);
    }

    /// Whether the last block was Direct or DSP off away from x1 with no chain
    /// for the ratio yet (a transition): nothing can play the source unchanged
    /// there, so it was silence until the chain or an x1 reopen lands. Status
    /// reports it as an error while playing, so silence is never silent.
    /// Cleared by a reset and by an update at x1, not by a read.
    pub fn bypass_muted(&self) -> bool {
        self.bypass_muted.load(Ordering::Relaxed)
    }

    #[inline]
    pub(super) fn set_bypass_muted(&self, muted: bool) {
        if self.bypass_muted.load(Ordering::Relaxed) != muted {
            self.bypass_muted.store(muted, Ordering::Relaxed);
        }
    }

    /// A/B overs counted to A and B since the last [`Self::reset_ab_overs`].
    pub fn ab_overs(&self) -> [f64; 2] {
        [0, 1].map(|k| f64::from_bits(self.ab_overs_bits[k].load(Ordering::Relaxed)))
    }

    /// The shared headroom the A/B pair applied in its last block (dB),
    /// `None` before an A/B block ran.
    pub fn ab_headroom_db(&self) -> Option<f64> {
        let db = f64::from_bits(self.ab_headroom_bits.load(Ordering::Relaxed));
        (!db.is_nan()).then_some(db)
    }

    /// Forget the live A/B headroom until the next A/B block (a pair
    /// installed, the chain reset): status then reports the pair's own.
    pub(super) fn clear_ab_headroom(&self) {
        self.ab_headroom_bits
            .store(f64::NAN.to_bits(), Ordering::Relaxed);
    }

    /// Restart the A/B over counts (a new comparison or a select).
    pub fn reset_ab_overs(&self) {
        for slot in &self.ab_overs_bits {
            slot.store(0, Ordering::Relaxed);
        }
    }

    /// Per-channel peak of the chain input (before the EQ), same window as
    /// [`Self::record_i32_output`]. Strictly allocation-free and lock-free.
    #[inline]
    pub fn record_input_peaks(&self, input: &[f32], channels: usize) {
        let ch = channels.clamp(1, MAX_METER_CHANNELS);
        if input.is_empty() {
            return;
        }
        let mut peaks = [0.0_f64; MAX_METER_CHANNELS];
        for frame in input.chunks_exact(ch) {
            for (c, &sample) in frame.iter().enumerate() {
                let magnitude = f64::from(sample.abs());
                if magnitude > peaks[c] {
                    peaks[c] = magnitude;
                }
            }
        }
        for (c, &peak) in peaks.iter().enumerate().take(ch) {
            atomic_fetch_max_nonneg_f64(&self.input_peak_bits[c], peak);
        }
    }

    /// The virtual DAC headroom the music asked for, before the volume, as
    /// of the last block (dB), 0 when none is learned. Read-only.
    pub fn limiter_learned_db(&self) -> f64 {
        if self.limiter_active.load(Ordering::Relaxed) {
            f64::from_bits(self.limiter_learned.load(Ordering::Relaxed)).max(0.0)
        } else {
            0.0
        }
    }

    /// The held automatic headroom of the last block (dB), 0 when the
    /// limiter was not in its path. Read-only: nothing resets.
    pub fn limiter_held_db(&self) -> f64 {
        if self.limiter_active.load(Ordering::Relaxed) {
            f64::from_bits(self.limiter_headroom.load(Ordering::Relaxed)).max(0.0)
        } else {
            0.0
        }
    }

    /// Update meters from interleaved left-justified `i32` DAC output frames.
    /// When `clip_stats` carries measured float peaks (DSP path), the output
    /// peak is the float signal just before quantization (after the master
    /// volume, so it can read above 0 dBFS when the quantizer clips) and the
    /// chain peak before the master volume is recorded too; otherwise the peak
    /// comes from the integer output. Allocation-free and lock-free.
    #[inline]
    pub fn record_i32_output(&self, out: &[i32], channels: usize, clip_stats: ClipStats) {
        let ch = channels.clamp(1, MAX_METER_CHANNELS);
        self.channels.store(ch as u32, Ordering::Relaxed);
        let limiter = clip_stats.limiter;
        self.limiter_active.store(limiter.active, Ordering::Relaxed);
        self.limiter_headroom
            .store(limiter.headroom_db.to_bits(), Ordering::Relaxed);
        self.limiter_learned
            .store(limiter.learned_db.to_bits(), Ordering::Relaxed);
        atomic_fetch_max_nonneg_f64(&self.limiter_reduction, limiter.gain_reduction_db);
        self.limiter_events
            .fetch_add(limiter.events, Ordering::Relaxed);
        for (slot, &add) in self.ab_overs_bits.iter().zip(&clip_stats.ab_overs) {
            atomic_add_nonneg_f64(slot, add);
        }
        let ab_headroom = clip_stats.ab_headroom_db.unwrap_or(f64::NAN);
        self.ab_headroom_bits
            .store(ab_headroom.to_bits(), Ordering::Relaxed);
        if clip_stats.clipped > 0 {
            self.clipped
                .fetch_add(clip_stats.clipped, Ordering::Relaxed);
            for (c, &count) in clip_stats.clipped_ch.iter().enumerate().take(ch) {
                if count > 0 {
                    self.clipped_ch[c].fetch_add(count, Ordering::Relaxed);
                }
            }
        }
        if clip_stats.measured {
            for (c, chain_peak) in self.chain_peak_bits.iter().take(ch).enumerate() {
                let slot = c.min(clip_stats.chain_peak_ch.len() - 1);
                atomic_fetch_max_nonneg_f64(chain_peak, clip_stats.chain_peak_ch[slot]);
            }
            self.chain_blocks.fetch_add(1, Ordering::Relaxed);
        }
        self.record_pcm(out, ch, clip_stats);
    }

    pub(super) fn record_measurement_output(&self, out: &[i32], channels: usize) {
        self.record_pcm(
            out,
            channels.clamp(1, MAX_METER_CHANNELS),
            ClipStats::default(),
        );
    }

    fn record_pcm(&self, out: &[i32], ch: usize, clip_stats: ClipStats) {
        let frames = out.len() / ch;
        if frames == 0 {
            return;
        }
        let mut peaks = [0.0_f64; MAX_METER_CHANNELS];
        let mut sum_sq = [0.0_f64; MAX_METER_CHANNELS];
        let inv_i32 = 1.0 / 2_147_483_648.0_f64;

        for frame in out.chunks_exact(ch) {
            for (c, &s) in frame.iter().enumerate() {
                let v = (s as f64) * inv_i32;
                let av = v.abs();
                if av > peaks[c] {
                    peaks[c] = av;
                }
                sum_sq[c] += v * v;
            }
        }

        if clip_stats.measured {
            for (c, peak) in peaks.iter_mut().take(ch).enumerate() {
                *peak = clip_stats.peak_ch[c.min(clip_stats.peak_ch.len() - 1)];
            }
        }
        for c in 0..ch {
            atomic_fetch_max_nonneg_f64(&self.peak_bits[c], peaks[c]);
            let s_fix = (sum_sq[c].clamp(0.0, 1.0e9) * FIXED_SCALE) as u64;
            self.sum_sq_fixed[c].fetch_add(s_fix, Ordering::Relaxed);
            self.sample_count[c].fetch_add(frames as u64, Ordering::Relaxed);
        }
    }

    pub fn read_and_reset(&self, xruns: u64, dsp_load: f64) -> Meters {
        let ch = (self.channels.load(Ordering::Relaxed) as usize).clamp(1, MAX_METER_CHANNELS);
        let mut peak_db = Vec::with_capacity(ch);
        let mut rms_db = Vec::with_capacity(ch);
        let mut input_peak_db = Vec::with_capacity(ch);
        let mut clipped_ch = Vec::with_capacity(ch);
        let chain_measured = self.chain_blocks.swap(0, Ordering::AcqRel) > 0;
        let mut chain_peak_db = Vec::with_capacity(if chain_measured { ch } else { 0 });
        for c in 0..ch {
            let chain_lin = f64::from_bits(self.chain_peak_bits[c].swap(0, Ordering::AcqRel));
            if chain_measured {
                chain_peak_db.push(lin_to_dbfs(chain_lin));
            }
            let peak_lin = f64::from_bits(self.peak_bits[c].swap(0, Ordering::AcqRel));
            let input_peak_lin = f64::from_bits(self.input_peak_bits[c].swap(0, Ordering::AcqRel));
            let s_fix = self.sum_sq_fixed[c].swap(0, Ordering::AcqRel);
            let n = self.sample_count[c].swap(0, Ordering::AcqRel);

            peak_db.push(lin_to_dbfs(peak_lin));
            input_peak_db.push(lin_to_dbfs(input_peak_lin));

            let rms_lin = if n > 0 {
                ((s_fix as f64) / FIXED_SCALE / (n as f64)).sqrt()
            } else {
                0.0
            };
            rms_db.push(lin_to_dbfs(rms_lin));
            clipped_ch.push(self.clipped_ch[c].load(Ordering::Relaxed));
        }

        Meters {
            limiter: Some(audivane_protocol::LimiterStatus {
                active: self.limiter_active.load(Ordering::Relaxed),
                headroom_db: f64::from_bits(self.limiter_headroom.load(Ordering::Relaxed)),
                learned_db: f64::from_bits(self.limiter_learned.load(Ordering::Relaxed)),
                gain_reduction_db: f64::from_bits(
                    self.limiter_reduction.swap(0, Ordering::Relaxed),
                ),
                events: self.limiter_events.load(Ordering::Relaxed),
            }),
            peak_db,
            rms_db,
            clipped: self.clipped.load(Ordering::Relaxed),
            clipped_ch,
            circuit: self.circuit_seen.load(Ordering::Relaxed).then(|| {
                audivane_protocol::ipc::CircuitMeters {
                    clipped: self.circuit_clipped.load(Ordering::Relaxed),
                    fallback: self.circuit_fallback.load(Ordering::Relaxed),
                }
            }),
            input_peak_db,
            chain_peak_db,
            xruns,
            dsp_load,
        }
    }
}

#[inline]
fn lin_to_dbfs(lin: f64) -> f64 {
    if lin <= 1.0e-8 {
        SILENCE_FLOOR_DB
    } else {
        (20.0 * lin.log10()).max(SILENCE_FLOOR_DB)
    }
}
