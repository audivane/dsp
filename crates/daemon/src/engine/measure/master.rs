//! The master processor's measurement state: arming, injection, the mute,
//! the keepalive after the chain and the drain.

use super::MAX_BLOCK;
use super::OutputPairState;
use super::inject::{Injector, PostKeepalive};
use super::job::{MeasureDevice, MeasureFault, MeasureJob};
use super::params::{MUTE_RAMP_MS, rc};
use super::slot::MeasureSlot;
use audivane_protocol::RateRatio;
use audivane_protocol::ipc::{MeasureChain, OutputChannels, SinkChoice};
use std::sync::Arc;
use std::sync::atomic::Ordering;

/// The master's mute of the other streams: a raised-cosine ramp on the
/// source before the tee.
#[derive(Clone, Copy, Debug)]
struct SourceMute {
    /// 1 = open, 0 = muted (the ramp's phase).
    phase: f64,
    step: f64,
}

impl SourceMute {
    fn target(&mut self, muted: bool, rate: u32) {
        let step = 1.0 / (MUTE_RAMP_MS * 1e-3 * f64::from(rate.max(1))).max(1.0);
        self.step = if muted { -step } else { step };
    }

    fn gain(&self) -> f64 {
        rc(self.phase)
    }

    fn settled_open(&self) -> bool {
        self.phase >= 1.0
    }
}

/// What the master's processor knows about a block when it arms or checks
/// a measurement.
#[derive(Clone, Copy, Debug)]
pub struct BlockCtx {
    /// The DSP sink with DSP on (`PlayMode::Full`).
    pub full: bool,
    pub sink: SinkChoice,
    /// A varispeed plan or stage runs (Keep pitch included).
    pub staged: bool,
    pub ratio: RateRatio,
    pub graph_rate: u32,
    /// The block's source index, frames.
    pub index: u64,
    pub frames: usize,
    /// The alignment delay, frames, and whether it is changing.
    pub delay: usize,
    pub delay_fading: bool,
    /// The chain's latency and its tail (latency included), output frames.
    pub chain_latency: usize,
    pub chain_tail: usize,
    /// Full pre-arm history in output frames, including filter decay.
    pub pre_mute: usize,
    /// Chains installed so far (a swap counts one), and a swap audible now
    /// (its crossfade or its fade through silence).
    pub chain_installs: u64,
    pub chain_swapping: bool,
    pub chain_ready: bool,
    pub chain_generation: u64,
    /// Blocks of the playing chain a late channel worker made silent (a
    /// chain warming up beside it, unheard, does not count; once a swap is
    /// heard, `chain_swapping` faults an `active` run anyway).
    pub late_blocks: u64,
}

/// The master processor's measurement state (audio thread).
#[derive(Debug)]
pub struct MasterMeasure {
    inj: Injector,
    mute: SourceMute,
    channels: usize,
    /// Scratch: the muted source (interleaved `f32`) and the active
    /// input (planar `f64`), [`MAX_BLOCK`] frames each, taken out while a
    /// block runs.
    pub mute_buf: Vec<f32>,
    pub planar: Vec<Vec<f64>>,
    armed: bool,
    /// First full block of muted source before arming a capped run.
    muted_from: Option<u64>,
    output_pair_matches: Option<bool>,
    /// An active measurement may have entered the DSP history. Keep this
    /// after an unpost until the samples drain or a fresh stream resets it.
    reset_on_restart: bool,
    /// What it armed with.
    ratio: RateRatio,
    graph_rate: u32,
    delay: usize,
    chain_latency: usize,
    chain_tail: usize,
    chain_installs: u64,
    late_blocks: u64,
    /// `active`: the keepalive after the chain.
    post: PostKeepalive,
    /// `bypass`: the file position of the next output frame.
    k_out: i64,
    /// The master's output frames so far (its count for `start_frame`).
    out_total: u64,
    /// The output rate it armed at.
    out_rate: u32,
}

impl MasterMeasure {
    pub fn new(slot: Arc<MeasureSlot>, channels: usize) -> Self {
        let ch = channels.max(1);
        Self {
            inj: Injector::new(slot, 0x6d65_6173_7572_6531),
            mute: SourceMute {
                phase: 1.0,
                step: 0.0,
            },
            channels: ch,
            mute_buf: vec![0.0; MAX_BLOCK * ch],
            planar: vec![vec![0.0; MAX_BLOCK]; ch],
            armed: false,
            muted_from: None,
            output_pair_matches: None,
            reset_on_restart: false,
            ratio: RateRatio::ONE,
            graph_rate: 0,
            delay: 0,
            chain_latency: 0,
            chain_tail: 0,
            chain_installs: 0,
            late_blocks: 0,
            post: PostKeepalive::new(0x6b65_6570_616c_6976),
            k_out: 0,
            out_total: 0,
            out_rate: 0,
        }
    }

    /// An inert state (no slot anyone posts to): what a processor built
    /// without one runs.
    pub fn inert(channels: usize) -> Self {
        Self::new(Arc::new(MeasureSlot::default()), channels)
    }

    /// Nothing to do: no job and the source open.
    #[inline]
    pub fn idle(&self) -> bool {
        self.inj.posted().is_none() && self.mute.settled_open()
    }

    pub fn poll(&mut self) {
        if self.inj.poll() {
            self.armed = false;
            self.muted_from = None;
            self.output_pair_matches = None;
            self.post.reset();
        }
    }

    pub fn note_output_route(&mut self, device: &str, pair: OutputChannels) {
        self.output_pair_matches = self
            .inj
            .job()
            .and_then(|job| job.output_pairs.as_ref())
            .and_then(|pairs| pairs.master.as_ref())
            .map(|(want_device, want_pair)| want_device == device && *want_pair == pair);
    }

    /// The master's device and the frames after its injection point
    /// (`active`: the chain's tail).
    fn tail(&self, job: &MeasureJob) -> f64 {
        match job.chain {
            MeasureChain::Active => self.chain_tail.max(self.chain_latency) as f64,
            MeasureChain::Bypass => 0.0,
        }
    }

    /// Before a block: arm a waiting job, or check that an armed one can
    /// go on. Returns whether a measurement runs on this block (inject).
    pub fn begin_block(&mut self, b: BlockCtx) -> bool {
        let Some((job, di)) = self.inj.posted() else {
            self.mute.target(false, b.graph_rate);
            return false;
        };
        let dev = job.devices.get(di);
        let rate = b.graph_rate.max(1);
        let out_rate = b.ratio.output_rate(b.graph_rate).unwrap_or(b.graph_rate);
        let pairs = job.output_pairs.as_ref();
        if !self.armed {
            // If readiness is interrupted, start counting quiet frames anew.
            let muted_from = self.muted_from.take();
            if let Some(guard) = job.arm_guard.get()
                && !job.ending()
            {
                let current = guard.current();
                if current != guard.epoch && current % 2 == 0 {
                    job.set_fault(MeasureFault::Precondition);
                } else if current != guard.epoch
                    || (guard.calibration
                        && (!b.chain_ready
                            || b.chain_generation < guard.revision.required_main_generation()
                            || guard.pending()
                            || job.devices.iter().any(|d| {
                                d.follower.is_some() && !d.chain_ready.load(Ordering::Acquire)
                            })))
                {
                    return false;
                }
            }
            if job.ending() || job.release.load(Ordering::Acquire) {
                if let Some(d) = dev {
                    d.finish_unstarted();
                }
                self.finish(job, rate);
                return false;
            }
            // Only prepare or arm while the DSP path plays plainly.
            if !b.full
                || b.sink != SinkChoice::Dsp
                || b.delay_fading
                || b.chain_swapping
                || b.frames > MAX_BLOCK
            {
                return false;
            }
            if b.staged {
                job.set_fault(MeasureFault::Varispeed);
                return false;
            }
            if let Some(pairs) = pairs {
                let accepted = job.accepted_output_pairs();
                if accepted == OutputPairState::Waiting {
                    return false;
                }
                let mut waiting = false;
                let states = job
                    .devices
                    .iter()
                    .filter(|d| d.follower.is_some())
                    .map(|d| OutputPairState::load(&d.output_pair_state));
                for state in std::iter::once(accepted).chain(states) {
                    match state {
                        OutputPairState::Mismatch => {
                            job.set_fault(MeasureFault::OutputPair);
                            return false;
                        }
                        OutputPairState::Waiting => waiting = true,
                        OutputPairState::Matching => {}
                    }
                }
                if self.output_pair_matches == Some(false) {
                    job.set_fault(MeasureFault::OutputPair);
                    return false;
                }
                if waiting || (pairs.has_master() && self.output_pair_matches.is_none()) {
                    return false;
                }
            }
            // The rates the job was built for.
            if b.graph_rate != job.graph_rate || dev.is_some_and(|d| d.device_rate != out_rate) {
                job.set_fault(MeasureFault::Rate);
                return false;
            }
            // The explicit cap covers the whole PCM block from the first
            // keepalive sample. Fade ordinary playback out *before* that
            // block and let its history leave all routed paths. Keep s0
            // unset and the arm CAS pending during this bounded wait so
            // Stop and configuration changes can still prevent playback.
            if job.mute_others && job.ceiling.is_some() {
                self.mute.target(true, rate);
                if self.mute.phase > 0.0 {
                    return false;
                }
                let quiet = muted_from.unwrap_or(b.index);
                self.muted_from = Some(quiet);
                let tail = b.ratio.max_frames_in_for(b.pre_mute);
                let drain = b.delay.saturating_add(if dev.is_some() { tail } else { 0 });
                job.note_pre_mute_frames(drain as u64);
                if b.index.saturating_sub(quiet) < drain as u64
                    || job.devices.iter().any(|d| {
                        d.follower.is_some() && d.drained_source.load(Ordering::Acquire) < quiet
                    })
                {
                    return false;
                }
            }
            if job.ending() || !job.try_arm() {
                return false;
            }
            self.armed = true;
            self.ratio = b.ratio;
            self.graph_rate = b.graph_rate;
            self.delay = b.delay;
            self.chain_latency = b.chain_latency;
            self.chain_tail = b.chain_tail;
            self.chain_installs = b.chain_installs;
            self.late_blocks = b.late_blocks;
            self.out_rate = out_rate;
            let s0 = b.index as i64 - b.delay as i64 + job.lead_graph as i64;
            job.s0.store(s0, Ordering::Release);
            if let Some(d) = dev {
                self.reset_on_restart |= job.chain == MeasureChain::Active;
                // Bypass: the lead-in starts with this block's first
                // output frame (`lead_graph` is a multiple of the ratio's
                // `down`, so its output length is exact).
                self.k_out = -(d.lead as i64);
                let chain = match job.chain {
                    MeasureChain::Active => b.chain_latency as f64,
                    MeasureChain::Bypass => 0.0,
                };
                d.chain_frames.store(chain.to_bits(), Ordering::Release);
                d.tail_frames
                    .store(self.tail(job).to_bits(), Ordering::Release);
            }
        } else {
            let fault = if job.accepted_output_pairs() == OutputPairState::Mismatch {
                MeasureFault::OutputPair
            } else if job.arm_guard.get().is_some_and(|g| g.current() != g.epoch) {
                MeasureFault::Precondition
            } else if !b.full || b.sink != SinkChoice::Dsp {
                MeasureFault::Path
            } else if b.staged {
                MeasureFault::Varispeed
            } else if b.ratio != self.ratio || b.graph_rate != self.graph_rate {
                MeasureFault::Rate
            } else if b.delay != self.delay || b.delay_fading {
                MeasureFault::Alignment
            } else if b.frames > MAX_BLOCK {
                MeasureFault::Block
            } else if dev.is_some_and(MeasureDevice::live) {
                self.chain_fault(job, &b)
            } else {
                MeasureFault::None
            };
            if fault != MeasureFault::None && !job.release.load(Ordering::Acquire) {
                job.set_fault(fault);
            }
        }
        let can_inject = b.full && b.sink == SinkChoice::Dsp && b.frames <= MAX_BLOCK && !b.staged;
        if !can_inject
            && let Some(d) = dev
            && !d.fed.load(Ordering::Relaxed)
        {
            // Nothing plays the file here any more: what was written
            // drains (the injection cut, not faded).
            if job.any_fault() == MeasureFault::None {
                job.set_fault(MeasureFault::Path);
            }
            d.fed_end.store(self.k_out, Ordering::Release);
            d.stim_over.store(true, Ordering::Release);
            d.fed.store(true, Ordering::Release);
            if d.started.load(Ordering::Relaxed) {
                d.set_last_frame(self.out_total as f64 + self.tail(job));
            } else {
                d.finish_unstarted();
            }
        }
        // The mute holds until release.
        let lift = job.release.load(Ordering::Acquire);
        self.mute.target(job.mute_others && !lift, rate);
        if lift && self.mute.settled_open() {
            self.finish(job, rate);
        }
        can_inject
    }

    /// While the run plays on the main device: its chain swapped (`active`:
    /// any swap, the file runs through it; `bypass`: one that moved its
    /// latency), or the active chain reported a missed worker deadline.
    fn chain_fault(&self, job: &MeasureJob, b: &BlockCtx) -> MeasureFault {
        match job.chain {
            MeasureChain::Active => {
                if b.chain_installs != self.chain_installs || b.chain_swapping {
                    MeasureFault::ChainSwap
                } else if b.late_blocks != self.late_blocks {
                    MeasureFault::Worker
                } else {
                    MeasureFault::None
                }
            }
            MeasureChain::Bypass if b.chain_latency != self.chain_latency => {
                MeasureFault::ChainSwap
            }
            MeasureChain::Bypass => MeasureFault::None,
        }
    }

    fn finish(&mut self, job: &MeasureJob, rate: u32) {
        self.mute.target(false, rate);
        if self.mute.settled_open() {
            job.released.store(true, Ordering::Release);
        }
    }

    /// Mute the source (interleaved `f32`) into `scratch` when the mute is
    /// down or moving. Returns whether `scratch` holds the block.
    pub fn mute_source(&mut self, input: &[f32], scratch: &mut [f32]) -> bool {
        let ch = self.channels;
        let moving = (self.mute.step < 0.0 && self.mute.phase > 0.0)
            || (self.mute.step > 0.0 && self.mute.phase < 1.0);
        if !moving && self.mute.settled_open() {
            return false;
        }
        if input.len() > scratch.len() {
            // Too large for the scratch (not reached: blocks are smaller).
            return false;
        }
        if !moving {
            scratch[..input.len()].fill(0.0);
            return true;
        }
        for (i, frame) in input.chunks_exact(ch).enumerate() {
            self.mute.phase = (self.mute.phase + self.mute.step).clamp(0.0, 1.0);
            let g = self.mute.gain() as f32;
            for (c, x) in frame.iter().enumerate() {
                scratch[i * ch + c] = x * g;
            }
        }
        true
    }

    /// `active`: the chain's input for a block of delayed source `tap`
    /// (interleaved) whose first frame carries source index `first`, the
    /// file on the routed channels, into `planar`. Returns whether it
    /// injected (the input is `planar`) and whether it is `f32`-exact.
    pub fn active_input(
        &mut self,
        tap: &[f32],
        first: u64,
        planar: &mut [Vec<f64>],
    ) -> Option<bool> {
        if !self.armed {
            return None;
        }
        let (job, di) = self.inj.posted()?;
        if job.chain != MeasureChain::Active {
            return None;
        }
        let d = job.devices.get(di)?;
        if d.fed.load(Ordering::Relaxed) {
            return None;
        }
        let exact = job.f32_exact;
        let s0 = job.s0()?;
        let ch = self.channels;
        let n = tap.len() / ch;
        if n > MAX_BLOCK || planar.len() < ch {
            return None;
        }
        for (i, frame) in tap.chunks_exact(ch).enumerate() {
            for (c, x) in frame.iter().enumerate() {
                planar[c][i] = f64::from(*x);
            }
        }
        let k0 = first as i64 - s0 as i64;
        let starts_here = d.start_frame().is_none() && k0 <= 0 && k0 + n as i64 > 0;
        self.inj.fill_planar(planar, n, k0, true);
        let at_out = |j: i64| self.out_total as f64 + self.ratio.frames_out(0, j as usize) as f64;
        if starts_here {
            // File frame 0 is input frame `-k0` here; it leaves the chain
            // its latency later.
            let at = at_out(-k0) + self.chain_latency as f64;
            d.start_frame.store(at.to_bits(), Ordering::Release);
        }
        if let Some(end) = d.fed_end()
            && d.last_frame().is_none()
        {
            let j = (end - k0).clamp(0, n as i64);
            d.set_last_frame(at_out(j) + self.tail(job));
        }
        Some(exact)
    }

    /// `bypass`: after the chain, write the file on the routed channels of
    /// `out` (this block's output), with the master's digital volume
    /// `gains` (`unity`: settled at 1, exact).
    pub fn bypass_output(&mut self, out: &mut [i32], gains: [f64; 3], unity: bool, bits: u32) {
        if !self.armed {
            return;
        }
        let Some((job, di)) = self.inj.posted() else {
            return;
        };
        if job.chain != MeasureChain::Bypass {
            return;
        }
        let Some(d) = job.devices.get(di) else {
            return;
        };
        if d.fed.load(Ordering::Relaxed) {
            return;
        }
        let ch = self.channels;
        let n = out.len() / ch;
        let k0 = self.k_out;
        if d.start_frame().is_none() && k0 <= 0 && k0 + n as i64 > 0 {
            let at = self.out_total as f64 + (-k0) as f64;
            d.start_frame.store(at.to_bits(), Ordering::Release);
        }
        self.inj.fill_i32(out, ch, k0, gains, unity, bits);
        self.k_out += n as i64;
        if let Some(end) = d.fed_end() {
            let j = (end - k0).clamp(0, n as i64);
            d.set_last_frame(self.out_total as f64 + j as f64);
        }
    }

    /// `active`: the keepalive after the chain on the routed channels of
    /// this block's output ([`PostKeepalive`]), on the `bits` word.
    pub fn post_keepalive(&mut self, out: &mut [i32], bits: u32) {
        if !self.armed {
            return;
        }
        let Some((job, di)) = self.inj.posted() else {
            return;
        };
        let Some(d) = job.devices.get(di) else {
            return;
        };
        let rate = self.out_rate;
        self.post
            .add(job, d, out, self.channels, self.out_total, rate, bits);
    }

    /// Clamp the whole output at [`CEILING`](super::params::CEILING) while the
    /// measurement runs on
    /// this device (from its first touched frame until it drained), either
    /// mode, whatever the chain's limiter does (a no-op under a limiter).
    pub fn clamp_output(&self, out: &mut [i32], bits: u32) {
        if !self.armed {
            return;
        }
        let Some((job, di)) = self.inj.posted() else {
            return;
        };
        let Some(d) = job.devices.get(di) else {
            return;
        };
        d.guard_output(job.ceiling, out, self.out_total, self.channels, bits);
    }

    /// After a block of `frames` output frames (whatever played).
    pub fn end_block(&mut self, frames: usize, late_blocks: u64) {
        if self.armed
            && late_blocks != self.late_blocks
            && let Some((job, di)) = self.inj.posted()
            && job.chain == MeasureChain::Active
            && job.devices.get(di).is_some_and(MeasureDevice::live)
            && !job.release.load(Ordering::Acquire)
        {
            job.set_fault(MeasureFault::Worker);
        }
        self.out_total += frames as u64;
    }

    /// A DAC reading (see `EngineAudioProcessor::dac_read`): the start's
    /// time and the queue once the file's first frame is out, and the
    /// drain.
    pub fn dac_read(&mut self, delay: i64, time_ns: u64) {
        let Some(d) = self.inj.device() else {
            return;
        };
        let at_dac = self.out_total as f64 - delay as f64;
        d.note_reading(self.out_total as i64 - delay, time_ns);
        if self.armed && d.done.load(Ordering::Acquire) {
            self.reset_on_restart = false;
        }
        let Some(sf) = d.start_frame() else {
            return;
        };
        if d.start_time_ns.load(Ordering::Relaxed) != 0 || self.out_rate == 0 {
            return;
        }
        if sf > self.out_total as f64 {
            // Not written yet (active: still in the chain).
            return;
        }
        let t = time_ns as f64 + (sf - at_dac) * 1e9 / f64::from(self.out_rate);
        d.start_time_ns
            .store(t.max(1.0).round() as u64, Ordering::Release);
        d.queue_frames
            .store((delay as f64).to_bits(), Ordering::Release);
    }

    pub fn take_reset_on_restart(&mut self) -> bool {
        std::mem::take(&mut self.reset_on_restart)
    }

    /// Call after the driver discarded the old queue and the processor
    /// cleared its history. The old job cannot feed the fresh stream.
    pub fn output_restarted(&mut self) {
        self.interrupted();
        self.muted_from = None;
        let was_armed = std::mem::take(&mut self.armed);
        self.output_pair_matches = None;
        self.post.reset();
        if was_armed
            && let Some(d) = self.inj.device()
            && !d.done.load(Ordering::Relaxed)
        {
            d.fed_end
                .store(d.pos.load(Ordering::Relaxed), Ordering::Release);
            d.stim_over.store(true, Ordering::Release);
            d.fed.store(true, Ordering::Release);
            d.output_gone.store(true, Ordering::Release);
        }
    }

    /// The stream restarted (a stop, a reopen, an underrun recovery): an
    /// armed measurement that still plays cannot keep its timing.
    pub fn interrupted(&mut self) {
        if self.armed
            && let Some(job) = self.inj.job()
            && !job.release.load(Ordering::Acquire)
            && job.devices.iter().any(|d| !d.done.load(Ordering::Relaxed))
        {
            job.set_fault(MeasureFault::Interrupted);
        }
    }
}
