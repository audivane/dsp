//! A follower's measurement state: the injector, the bypass tap and its
//! crossfade at the device output.

use super::OutputPairState;
use super::inject::{Injector, PostKeepalive};
use super::job::{MeasureDevice, MeasureFault, MeasureJob};
use super::params::{CEILING, XFADE_MS, rc};
use super::slot::MeasureSlot;
use audivane_protocol::RateRatio;
use audivane_protocol::ipc::{MeasureChain, OutputChannels};
use std::sync::Arc;
use std::sync::atomic::Ordering;

/// A follower's measurement state (its audio thread): the injector, the
/// bypass tap's scratch and its crossfade at the device output.
#[derive(Debug)]
pub struct FollowerMeasure {
    pub inj: Injector,
    /// The routed channels' stage output, taken around the chain
    /// (`bypass`), planar.
    pub tap: Vec<Vec<f64>>,
    pub tapped: usize,
    pub(crate) output_pair: OutputChannels,
    /// The tap's weight at the output (raised-cosine phase, 0..1) at the
    /// call's start, and its direction this call.
    xo: f64,
    xo_dir: f64,
    xo_step: f64,
    /// The stage output has carried the stimulus's last frame: the tap
    /// fades out.
    tap_ending: bool,
    /// `active`: the keepalive after the chain.
    post: PostKeepalive,
}

impl FollowerMeasure {
    pub fn new(slot: Arc<MeasureSlot>, channels: usize, max_frames: usize) -> Self {
        Self {
            inj: Injector::new(slot, 0x666f_6c6c_6f77_6572),
            tap: vec![vec![0.0; max_frames]; channels.max(1)],
            tapped: 0,
            output_pair: OutputChannels::DEFAULT,
            xo: 0.0,
            xo_dir: 0.0,
            xo_step: 0.0,
            tap_ending: false,
            post: PostKeepalive::new(0x666b_6565_7061_6c76),
        }
    }

    /// Take a newly posted job.
    pub fn poll(&mut self) {
        if self.inj.poll() {
            self.xo = 0.0;
            self.xo_dir = 0.0;
            self.xo_step = 0.0;
            self.tap_ending = false;
            self.tapped = 0;
            self.post.reset();
        }
    }

    /// The job and this device's part, once the master armed: (job, device,
    /// s0).
    fn armed(&self) -> Option<(&MeasureJob, &MeasureDevice, u64)> {
        let (job, i) = self.inj.posted()?;
        let d = job.devices.get(i)?;
        Some((job, d, job.s0()?))
    }

    /// The device plays a measurement in `chain` mode and its output may
    /// still carry it (the start and the end are tracked): `s0`.
    pub fn tracking(&self) -> Option<(MeasureChain, u64)> {
        let (job, d, s0) = self.armed()?;
        d.last_frame().is_none().then_some((job.chain, s0))
    }

    /// Report whether the accepted configuration has reached this output.
    /// A guarded run still checks this before any of its input reaches the chain.
    pub fn check_guard(&self, ready: bool, rejected: bool) {
        if let Some((job, i)) = self.inj.posted()
            && let Some(d) = job.devices.get(i)
        {
            if let Some(pairs) = &job.output_pairs
                && let Some(name) = &d.follower
            {
                let matches = pairs.followers.get(name) == Some(&self.output_pair);
                let state = if matches {
                    OutputPairState::Matching
                } else {
                    OutputPairState::Mismatch
                };
                state.store(&d.output_pair_state);
            }
            if let Some(guard) = job.arm_guard.get() {
                let current = guard.current() == guard.epoch;
                d.chain_ready.store(ready && current, Ordering::Release);
                if (guard.calibration && rejected)
                    || (job.s0().is_some() && (!current || (guard.calibration && !ready)))
                {
                    d.set_fault(MeasureFault::Precondition);
                }
            }
        }
    }

    pub(crate) fn output_closed(&self) {
        if let Some(d) = self.inj.device() {
            OutputPairState::Waiting.store(&d.output_pair_state);
        }
    }

    /// The injection runs: the master armed, not fed yet. Faults the run
    /// (`Rate`, `Ratio`) when the follower's rates differ from the
    /// prepared ones; the injector then ends it.
    pub fn inject_s0(
        &self,
        graph_rate: u32,
        device_rate: u32,
        ratio: RateRatio,
    ) -> Option<(MeasureChain, u64)> {
        let (job, d, s0) = self.armed()?;
        if d.fed.load(Ordering::Relaxed) {
            return None;
        }
        if graph_rate != job.graph_rate || device_rate != d.device_rate {
            d.set_fault(MeasureFault::Rate);
        } else if job.chain == MeasureChain::Bypass && !ratio.is_unity() {
            d.set_fault(MeasureFault::Ratio);
        }
        Some((job.chain, s0))
    }

    /// The injection's end, once fed.
    pub fn fed_end(&self) -> Option<i64> {
        self.inj.device()?.fed_end()
    }

    /// Whether `channel` carries the file here.
    pub fn routed(&self, channel: usize) -> bool {
        self.inj
            .device()
            .is_some_and(|d| d.route_of(channel).is_some())
    }

    /// `bypass`: whether this call taps the stage output (`m` frames at
    /// `rate`), and the tap's start weight and direction for it.
    pub fn begin_tap(&mut self, rate: u32) -> bool {
        self.tapped = 0;
        let Some((MeasureChain::Bypass, _)) = self.tracking() else {
            self.xo = 0.0;
            self.xo_dir = 0.0;
            return false;
        };
        if self.xo_step == 0.0 {
            self.xo_step = 1.0 / (XFADE_MS * 1e-3 * f64::from(rate.max(1))).max(1.0);
        }
        self.xo_dir = if self.tap_ending { -1.0 } else { 1.0 };
        true
    }

    /// The tap's weight at the output on frame `f` of this call.
    #[inline]
    pub fn tap_weight(&self, f: usize) -> f64 {
        rc(self.xo + self.xo_dir * self.xo_step * (f + 1) as f64)
    }

    /// After the call's `m` tapped frames went out (`first..first + m`
    /// device frames): the tap's weight moves on, and when it faded out
    /// the device's last frame is known.
    pub fn end_tap(&mut self, m: usize, first: u64) {
        if self.tapped == 0 {
            return;
        }
        self.xo = (self.xo + self.xo_dir * self.xo_step * m as f64).clamp(0.0, 1.0);
        if self.tap_ending
            && self.xo <= 0.0
            && let Some(d) = self.inj.device()
        {
            d.set_last_frame((first + m as u64) as f64);
        }
    }

    /// The stimulus's last frame has left the stage (`bypass`: the tap
    /// fades out from the next call).
    pub fn note_tap_drained(&mut self) {
        self.tap_ending = true;
    }

    /// The device's part (for the end and the start).
    pub fn device(&self) -> Option<&MeasureDevice> {
        self.inj.device()
    }

    /// The ceiling applies to this device's whole output now (either
    /// mode, from its first touched frame until it drained).
    pub fn clamps_output(&self) -> bool {
        self.armed().is_some_and(|(_, d, _)| {
            d.started.load(Ordering::Relaxed) && !d.done.load(Ordering::Relaxed)
        })
    }

    /// Clamp `out` (interleaved) at [`CEILING`], counting.
    pub fn clamp_output(&self, out: &mut [i32], first: u64, channels: usize, bits: u32) {
        if let Some((job, d, _)) = self.armed() {
            d.guard_output(job.ceiling, out, first, channels, bits);
        }
    }

    /// Clamp one tapped sample at [`CEILING`], counting.
    pub fn ceiling(&self, x: f64) -> f64 {
        if x.abs() > CEILING
            && let Some((job, d, _)) = self.armed()
            && job.ceiling.is_none()
        {
            d.count_clamps(1);
            x.clamp(-CEILING, CEILING)
        } else {
            x
        }
    }

    /// `active`: the keepalive after the chain on the routed channels of
    /// `out` (interleaved, `channels`; device frames from `first`, at
    /// `rate`), on the `bits` word ([`PostKeepalive`]).
    pub fn post_keepalive(
        &mut self,
        out: &mut [i32],
        channels: usize,
        first: u64,
        rate: u32,
        bits: u32,
    ) {
        let Some((job, i)) = self.inj.posted() else {
            return;
        };
        if job.s0().is_none() {
            return;
        }
        let Some(d) = job.devices.get(i) else {
            return;
        };
        self.post.add(job, d, out, channels, first, rate, bits);
    }

    /// The device's chain is swapped now (`latency_changed`: to one of
    /// another latency): a fault while the run plays here (`active`: any
    /// swap, the file runs through the chain; `bypass`: the tap skips it,
    /// but a latency change moves where the file is placed).
    pub fn chain_swapped(&self, latency_changed: bool) {
        if let Some((job, d, _)) = self.armed()
            && d.live()
            && !job.release.load(Ordering::Relaxed)
            && (job.chain == MeasureChain::Active || latency_changed)
        {
            d.set_fault(MeasureFault::ChainSwap);
        }
    }

    /// A fault on this device's part.
    pub fn fault(&self, f: MeasureFault) {
        if let Some(d) = self.inj.device() {
            d.set_fault(f);
        }
    }

    /// The device's stream restarted (an xrun): the file's timing is lost.
    pub fn interrupted(&self) {
        if let Some(d) = self.inj.device()
            && d.started.load(Ordering::Relaxed)
            && !d.done.load(Ordering::Relaxed)
        {
            d.set_fault(MeasureFault::Interrupted);
        }
    }
}
