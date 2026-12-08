//! The audio thread's injector: the file into the routed channels, the stop
//! fade, the crossfade, and the keepalive after the chain.

use super::job::{MeasureDevice, MeasureFault, MeasureJob};
use super::params::{CEILING, CEILING_I32, STOP_FADE_MS, XFADE_MS, rc};
use super::slot::{MeasureSlot, Posted, free, posted};
use audivane_protocol::ipc::MeasureChain;
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::Ordering;

/// A small, fast generator for the keepalive (xorshift64*).
#[derive(Clone, Copy, Debug)]
struct Noise(u64);

impl Noise {
    /// Uniform in `[-1, 1)`.
    #[inline]
    fn next(&mut self) -> f64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        let r = x.wrapping_mul(0x2545_f491_4f6c_dd1d);
        (r >> 11) as f64 / (1u64 << 52) as f64 - 1.0
    }
}

/// One device's audio-thread state: the job it plays, its noise, its stop
/// fade and its crossfade.
#[derive(Debug)]
pub struct Injector {
    slot: Arc<MeasureSlot>,
    /// The box taken from the slot (null: none yet).
    cur: *mut Posted,
    noise: Noise,
    /// The stop fade's gain and step (per injection frame).
    fade: f64,
    fade_step: f64,
    /// The crossfade's length, injection frames (0: not set).
    xfade: i64,
    /// Where the stop fade ended (the file position), once it did.
    stop_end: Option<i64>,
}

// SAFETY: `cur` is a box this injector owns until it hands it back through
// the slot; the job behind it is `Sync`.
unsafe impl Send for Injector {}

impl Drop for Injector {
    fn drop(&mut self) {
        // The processor's teardown, off the audio loop.
        free(self.cur);
    }
}

impl Injector {
    pub fn new(slot: Arc<MeasureSlot>, seed: u64) -> Self {
        Self {
            slot,
            cur: ptr::null_mut(),
            noise: Noise(seed | 1),
            fade: 1.0,
            fade_step: 0.0,
            xfade: 0,
            stop_end: None,
        }
    }

    /// Take a newly posted job. Returns whether it changed.
    pub fn poll(&mut self) -> bool {
        let changed = self.slot.take(&mut self.cur);
        if changed {
            self.fade = 1.0;
            self.fade_step = 0.0;
            self.xfade = 0;
            self.stop_end = None;
        }
        changed
    }

    /// The job and this thread's device index.
    pub(super) fn posted<'a>(&self) -> Option<(&'a MeasureJob, usize)> {
        posted(self.cur)
    }

    pub fn job(&self) -> Option<&MeasureJob> {
        self.posted().map(|(j, _)| j)
    }

    /// This thread's device in the job (`None`: no route here, or no job).
    pub fn device(&self) -> Option<&MeasureDevice> {
        let (j, i) = self.posted()?;
        j.devices.get(i)
    }

    /// The device still injects: a job, a route here, not fed.
    pub fn playing(&self) -> bool {
        self.device()
            .is_some_and(|d| !d.fed.load(Ordering::Relaxed))
    }

    /// Prepare the stop fade and the crossfade at the injection rate.
    fn ensure_steps(&mut self, rate: u32) {
        if self.fade_step == 0.0 {
            let r = f64::from(rate.max(1));
            self.fade_step = 1.0 / (STOP_FADE_MS * 1e-3 * r).max(1.0);
            self.xfade = (XFADE_MS * 1e-3 * r).round().max(1.0) as i64;
        }
    }

    /// The stimulus's end: the file's, or the stop fade's.
    fn end(&self, len: i64) -> i64 {
        self.stop_end.map_or(len, |e| e.min(len))
    }

    /// The next injected value on one route at file position `k` (before
    /// the crossfade), with the stop fade `g`.
    #[inline]
    fn value(&mut self, samples: &[f64], k: i64, ka: f64, g: f64) -> f64 {
        let mut v = 0.0;
        if ka > 0.0 {
            v += self.noise.next() * ka;
        }
        if k >= 0
            && let Some(s) = samples.get(k as usize)
        {
            v += *s;
        }
        v * g
    }

    /// One frame's stop fade and crossfade weight at file position `k`:
    /// `None` past the window (the routed channels are the source again).
    #[inline]
    fn step(&mut self, k: i64, lead: i64, len: i64, ending: bool) -> Option<(f64, f64)> {
        let mut g = 1.0;
        if k < self.end(len) && ending {
            self.fade -= self.fade_step;
            if self.fade < 0.5 * self.fade_step {
                self.fade = 0.0;
            }
            if self.fade <= 0.0 && self.stop_end.is_none() {
                self.stop_end = Some(k);
            }
            g = self.fade;
        }
        let end = self.end(len);
        if k >= end + self.xfade {
            return None;
        }
        let x = self.xfade as f64;
        let rise = (k + lead + 1) as f64 / x;
        let fall = (end + self.xfade - k) as f64 / x;
        let g = if k < end { g } else { 0.0 };
        Some((g, rc(rise.min(fall))))
    }

    /// Fill frames `0..n` of `chans` (planar, the device's channels) on the
    /// routed channels with the file from position `k0` (injection frames),
    /// crossfaded with what they carry at the window's ends. Counts the
    /// position and marks the injection's end. `open`: the device's own
    /// path is in sync (a follower); a frame of the window played while not
    /// is a fault.
    pub fn fill_planar(&mut self, chans: &mut [Vec<f64>], n: usize, k0: i64, open: bool) {
        let Some((job, i)) = self.posted() else {
            return;
        };
        let Some(d) = job.devices.get(i) else {
            return;
        };
        if d.fed.load(Ordering::Relaxed) {
            return;
        }
        self.ensure_steps(d.rate);
        let lead = d.lead as i64;
        let len = d.len as i64;
        // `active` plays the keepalive after the chain instead
        // ([`PostKeepalive`]): one copy at the set level whatever the chain
        // does to its input.
        let ka = match job.chain {
            MeasureChain::Active => 0.0,
            MeasureChain::Bypass => job.keepalive * 3f64.sqrt(),
        };
        let mut ending = job.ending() || d.fault() != MeasureFault::None;
        if ending && !d.started.load(Ordering::Relaxed) {
            d.finish_unstarted();
            return;
        }
        let in_window = k0 + n as i64 > -lead && k0 < self.end(len) + self.xfade;
        if in_window && !open && !ending {
            d.set_fault(MeasureFault::LostSync);
            ending = true;
            if !d.started.load(Ordering::Relaxed) {
                d.finish_unstarted();
                return;
            }
        }
        let exact = job.f32_exact;
        let mut over = None;
        let mut clamps = 0u64;
        for f in 0..n {
            let k = k0 + f as i64;
            if k < -lead {
                continue;
            }
            let Some((g, w)) = self.step(k, lead, len, ending) else {
                over = Some(k);
                break;
            };
            d.started.store(true, Ordering::Relaxed);
            for (c, samples) in &d.routes {
                let v = self.value(samples, k, ka, g);
                let Some(chan) = chans.get_mut(*c) else {
                    continue;
                };
                let v = if job.ceiling.is_none() && v.abs() > CEILING {
                    clamps += 1;
                    v.clamp(-CEILING, CEILING)
                } else {
                    v
                };
                let x = if w >= 1.0 {
                    v
                } else {
                    chan[f] * (1.0 - w) + v * w
                };
                chan[f] = if exact { f64::from(x as f32) } else { x };
            }
        }
        d.count_clamps(clamps);
        let next = k0 + n as i64;
        d.pos.store(next.min(len), Ordering::Relaxed);
        if next >= self.end(len) {
            d.stim_over.store(true, Ordering::Release);
        }
        if let Some(k) = over {
            d.fed_end.store(k, Ordering::Release);
            d.stim_over.store(true, Ordering::Release);
            d.fed.store(true, Ordering::Release);
        }
    }

    /// Write frames of the file into interleaved left-justified `i32`
    /// output on the routed channels from position `k0`, crossfaded with
    /// what they carry at the window's ends: exact at unity `gains`
    /// (`[L, R, rest]`), otherwise scaled and TPDF-dithered to `bits`.
    pub fn fill_i32(
        &mut self,
        out: &mut [i32],
        channels: usize,
        k0: i64,
        gains: [f64; 3],
        unity: bool,
        bits: u32,
    ) {
        let ch = channels.max(1);
        let n = out.len() / ch;
        let Some((job, i)) = self.posted() else {
            return;
        };
        let Some(d) = job.devices.get(i) else {
            return;
        };
        if d.fed.load(Ordering::Relaxed) {
            return;
        }
        self.ensure_steps(d.rate);
        let lead = d.lead as i64;
        let len = d.len as i64;
        let ka = job.keepalive * 3f64.sqrt();
        let ending = job.ending() || d.fault() != MeasureFault::None;
        if ending && !d.started.load(Ordering::Relaxed) {
            d.finish_unstarted();
            return;
        }
        let bits = bits.clamp(8, 32);
        let lsb = (1u64 << (32 - bits)) as f64;
        let scale = 2_147_483_648.0;
        let mut over = None;
        let mut clamps = 0u64;
        for f in 0..n {
            let k = k0 + f as i64;
            if k < -lead {
                continue;
            }
            let Some((g, w)) = self.step(k, lead, len, ending) else {
                over = Some(k);
                break;
            };
            d.started.store(true, Ordering::Relaxed);
            for (c, samples) in &d.routes {
                let v = self.value(samples, k, ka, g);
                if *c >= ch {
                    continue;
                }
                let exact = unity && g == 1.0 && w >= 1.0;
                let t = if exact { v } else { v * gains[(*c).min(2)] };
                let t = if job.ceiling.is_none() && t.abs() > CEILING {
                    clamps += 1;
                    t.clamp(-CEILING, CEILING)
                } else {
                    t
                };
                let o = &mut out[f * ch + c];
                let x = if exact && t == v {
                    v * scale
                } else {
                    let m = f64::from(*o) * (1.0 - w) + t * scale * w;
                    if bits < 32 {
                        // TPDF over one LSB of the device word, rounded to it.
                        let dz = (self.noise.next() + self.noise.next()) * 0.5 * lsb;
                        ((m + dz) / lsb).round() * lsb
                    } else {
                        m
                    }
                };
                *o = x.round().clamp(i32::MIN as f64, i32::MAX as f64) as i32;
            }
        }
        d.count_clamps(clamps);
        let next = k0 + n as i64;
        d.pos.store(next.min(len), Ordering::Relaxed);
        if next >= self.end(len) {
            d.stim_over.store(true, Ordering::Release);
        }
        if let Some(k) = over {
            d.fed_end.store(k, Ordering::Release);
            d.stim_over.store(true, Ordering::Release);
            d.fed.store(true, Ordering::Release);
        }
    }
}

/// `active`: the keepalive after the chain, on the routed channels of the
/// device's output (the only copy: none goes in at the chain's input), so
/// a chain that would take it down (a sub's low-pass) still leaves the
/// DAC enough to stay awake, at the set level whatever the chain does. It
/// runs from the device's first touched frame (raised-cosine in over
/// [`XFADE_MS`]) until the stimulus is over at the injection (out over
/// the same from there), and never past the measurement's last frame at
/// the output. The chain's output is already on the device's word there
/// (`bits`): the sum is rounded back to it with no dither of its own (the
/// noise dithers itself), so the routed channel's added noise is the
/// keepalive alone.
#[derive(Debug)]
pub struct PostKeepalive {
    noise: Noise,
    /// The ramp's weight phase: 0..1 (up from the start, down once the
    /// stimulus is over).
    phase: f64,
}

impl PostKeepalive {
    pub(super) fn new(seed: u64) -> Self {
        Self {
            noise: Noise(seed | 1),
            phase: 0.0,
        }
    }

    /// A new job: the ramp starts again.
    pub(super) fn reset(&mut self) {
        self.phase = 0.0;
    }

    /// Add the keepalive to `out` (interleaved, `channels`; its first frame
    /// is the device's output frame `first`) at `rate`, when `job` is
    /// `active` and plays on `d` now. Returns the samples clamped.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn add(
        &mut self,
        job: &MeasureJob,
        d: &MeasureDevice,
        out: &mut [i32],
        channels: usize,
        first: u64,
        rate: u32,
        bits: u32,
    ) {
        if job.chain != MeasureChain::Active
            || job.keepalive <= 0.0
            || !d.live()
            || job.release.load(Ordering::Relaxed)
        {
            return;
        }
        let ch = channels.max(1);
        let n = out.len() / ch;
        let ka = job.keepalive * 3f64.sqrt() * 2_147_483_648.0;
        let xfade = (XFADE_MS * 1e-3 * f64::from(rate.max(1))).max(1.0);
        let step = 1.0 / xfade;
        let end = d.last_frame();
        let over = d.stim_over.load(Ordering::Acquire);
        if over && self.phase <= 0.0 {
            return;
        }
        let bits = bits.clamp(8, 32);
        let lsb = (1u64 << (32 - bits)) as f64;
        let mut clamps = 0u64;
        for f in 0..n {
            let o = (first + f as u64) as f64;
            let fall = match end {
                Some(e) if o >= e => break,
                Some(e) => (e - o) / xfade,
                None => 1.0,
            };
            self.phase = if over {
                (self.phase - step).max(0.0)
            } else {
                (self.phase + step).min(1.0)
            };
            let w = rc(self.phase.min(fall));
            if w <= 0.0 {
                if over {
                    break;
                }
                continue;
            }
            for (c, _) in &d.routes {
                let Some(x) = out.get_mut(f * ch + c).filter(|_| *c < ch) else {
                    continue;
                };
                let mut m = f64::from(*x) + self.noise.next() * ka * w;
                if bits < 32 {
                    m = (m / lsb).round() * lsb;
                }
                if job.ceiling.is_none() && m.abs() > CEILING_I32 {
                    clamps += 1;
                    m = m.clamp(-CEILING_I32, CEILING_I32);
                }
                *x = m.round().clamp(i32::MIN as f64, i32::MAX as f64) as i32;
            }
        }
        d.count_clamps(clamps);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(
        rate: u32,
        chain: MeasureChain,
        keepalive: f64,
        lead: u64,
        samples: Vec<f64>,
    ) -> Arc<MeasureJob> {
        Arc::new(MeasureJob::new(
            chain,
            true,
            keepalive,
            lead,
            rate,
            vec![MeasureDevice::new(
                None,
                rate,
                rate,
                vec![(1, samples)],
                lead,
            )],
        ))
    }

    /// The audio side never drops a job: it hands its box back, and the
    /// control side's `reclaim` lets go of it.
    #[test]
    fn the_slot_hands_a_job_over_and_back_without_freeing_on_the_audio_side() {
        let slot = Arc::new(MeasureSlot::default());
        let mut inj = Injector::new(Arc::clone(&slot), 1);
        assert!(!inj.poll());
        let j = job(48_000, MeasureChain::Bypass, 0.0, 4, vec![0.5; 8]);
        slot.post(Some((Arc::clone(&j), 0)));
        assert!(inj.poll());
        assert!(inj.playing());
        assert_eq!(Arc::strong_count(&j), 2);
        slot.post(None);
        assert!(inj.poll());
        assert!(inj.job().is_none());
        // Handed back, not freed.
        assert_eq!(Arc::strong_count(&j), 2);
        slot.reclaim();
        assert_eq!(Arc::strong_count(&j), 1);
        // A post the audio side never took is freed by the next one.
        let k = job(48_000, MeasureChain::Bypass, 0.0, 4, vec![0.5; 8]);
        slot.post(Some((Arc::clone(&k), 0)));
        slot.post(None);
        assert_eq!(Arc::strong_count(&k), 1);
    }

    /// Nothing the measurement adds goes above the ceiling.
    #[test]
    fn the_injection_is_clamped_at_the_ceiling() {
        let slot = Arc::new(MeasureSlot::default());
        let mut inj = Injector::new(Arc::clone(&slot), 1);
        let j = job(1_000, MeasureChain::Bypass, 0.0, 20, vec![0.99; 10]);
        slot.post(Some((Arc::clone(&j), 0)));
        inj.poll();
        let mut out = vec![0; 2 * 30];
        inj.fill_i32(&mut out, 2, -20, [1.0; 3], true, 32);
        let ceiling = (CEILING * 2_147_483_648.0).round() as i32;
        assert!(out.iter().all(|x| x.abs() <= ceiling));
        assert_eq!(out[2 * 20 + 1], ceiling);
        assert_eq!(j.devices[0].clamped.load(Ordering::Relaxed), 10);
        // Planar too.
        let j = job(1_000, MeasureChain::Active, 0.0, 20, vec![-0.99; 10]);
        slot.post(Some((Arc::clone(&j), 0)));
        inj.poll();
        let mut chans = vec![vec![0.0; 30]; 2];
        inj.fill_planar(&mut chans, 30, -20, true);
        assert!(chans[1].iter().all(|x| x.abs() <= CEILING));
        assert_eq!(j.devices[0].clamped.load(Ordering::Relaxed), 10);
    }
}
