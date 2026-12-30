//! Linked look-ahead peak protection (the output limiter: a limiter only;
//! the virtual DAC headroom is [`crate::output::dac_headroom`]). Only the detector interpolates: audio
//! remains an exact delayed copy whenever the gain is one.
//!
//! A bounded-slope attack is scheduled before the entire detector support,
//! then held across that support. Monotonic queues make scheduling amortized
//! O(1) per frame, independent of look-ahead and caller block size. Without
//! support (the samples alone, from 8x) nothing is held: the frame leaving
//! the delay carries the requirement that matures.

use crate::upsampling::design::paths::fir::windows::bessel_i0_series;
use crate::{Stage, math::db::db_to_lin};
use audivane_protocol::{LimiterConfig, LimiterMode, LimiterStatus};
use std::{collections::VecDeque, f64::consts::PI};

const TAPS: usize = 192;
/// Kaiser window of the detector phases, chosen against a Blackman window of
/// the same length: 0.003 dB of passband ripple for a much sharper edge,
/// under 0.012 dB magnitude error up to 0.49 cycles per sample instead of
/// 0.26 dB, which is what near-Nyquist content needs.
const KAISER_BETA: f64 = 6.0;
const DETECTOR_MARGIN_DB: f64 = 0.2;
/// Detection points per base-rate (44.1/48 kHz) sample.
const DETECTION_DENSITY: u32 = 8;
/// Limit-mode onsets re-arm once the reduction is below this (0.01 dB).
const ONSET_REARM: f64 = 0.998_849_369_936_505_2;
/// Gains this close to their release target snap to it, so a released
/// limiter is bit-exact again.
const SNAP: f64 = 1e-12;

/// Detector phases per output sample, from the rate family: eight points per
/// 44.1/48 kHz sample at the base rate, four at 2x, two at 4x and the output
/// samples alone from 8x (352.8 kHz) up, whether or not the chain upsamples.
pub fn detection_factor(output_rate: u32) -> usize {
    let base = if output_rate.is_multiple_of(11_025) {
        44_100
    } else {
        48_000
    };
    (DETECTION_DENSITY * base)
        .div_ceil(output_rate.max(1))
        .max(1) as usize
}

struct Minimum {
    entries: VecDeque<(u64, f64)>,
    slope: f64,
}

impl Minimum {
    fn new(capacity: usize, slope: f64) -> Self {
        Self {
            entries: VecDeque::with_capacity(capacity),
            slope,
        }
    }

    fn push(&mut self, end: u64, value: f64) {
        while self
            .entries
            .back()
            .is_some_and(|&(old_end, v)| value + self.slope * (end - old_end) as f64 <= v)
        {
            self.entries.pop_back();
        }
        self.entries.push_back((end, value));
    }

    fn get(&mut self, time: u64) -> f64 {
        while self.entries.front().is_some_and(|&(end, _)| end < time) {
            self.entries.pop_front();
        }
        self.entries.front().map_or(f64::INFINITY, |&(end, v)| {
            v + self.slope * (end - time) as f64
        })
    }
}

/// The detector's one dot product. Always inlined, so each caller's
/// compiled form (portable, or [`Limiter`]'s AVX2 copy) vectorises it with no
/// call per phase. Either form performs the same unfused products and sums in
/// the same order, so they agree bit for bit.
#[cfg(not(all(target_family = "wasm", target_feature = "simd128")))]
#[inline(always)]
fn dot(taps: &[f64; TAPS], x: &[f64]) -> f64 {
    // Eight independent sums let the compiler vectorise the loop.
    let mut acc = [0.0_f64; 8];
    let (taps, _) = taps.as_chunks::<8>();
    let (x, _) = x[..TAPS].as_chunks::<8>();
    for (t, x) in taps.iter().zip(x) {
        for k in 0..8 {
            acc[k] += t[k] * x[k];
        }
    }
    ((acc[0] + acc[4]) + (acc[1] + acc[5])) + ((acc[2] + acc[6]) + (acc[3] + acc[7]))
}

/// Explicit wasm SIMD128 form of [`dot`]: the same eight partial sums in
/// four `f64x2` accumulators, the same unfused products and sums, and the
/// same final reduction order, so it is bit for bit the scalar result.
#[cfg(all(target_family = "wasm", target_feature = "simd128"))]
#[inline(always)]
fn dot(taps: &[f64; TAPS], x: &[f64]) -> f64 {
    wasm_simd::dot(taps, x)
}

#[cfg(all(target_family = "wasm", target_feature = "simd128"))]
mod wasm_simd {
    use super::TAPS;
    use core::arch::wasm32::*;

    #[inline(always)]
    fn load2(p: *const f64) -> v128 {
        // SAFETY: callers only pass pointers to two live taps or samples.
        unsafe { v128_load(p.cast()) }
    }

    #[inline(always)]
    pub(super) fn dot(taps: &[f64; TAPS], x: &[f64]) -> f64 {
        let x = &x[..TAPS];
        let tp = taps.as_ptr();
        let xp = x.as_ptr();
        let z = f64x2_splat(0.0);
        let (mut a0, mut a1, mut a2, mut a3) = (z, z, z, z);
        let mut i = 0;
        while i < TAPS {
            // SAFETY: i is a multiple of 8 below TAPS = 192, so i + 8 <= TAPS.
            unsafe {
                a0 = f64x2_add(a0, f64x2_mul(load2(tp.add(i)), load2(xp.add(i))));
                a1 = f64x2_add(a1, f64x2_mul(load2(tp.add(i + 2)), load2(xp.add(i + 2))));
                a2 = f64x2_add(a2, f64x2_mul(load2(tp.add(i + 4)), load2(xp.add(i + 4))));
                a3 = f64x2_add(a3, f64x2_mul(load2(tp.add(i + 6)), load2(xp.add(i + 6))));
            }
            i += 8;
        }
        // ((acc0 + acc4) + (acc1 + acc5)) + ((acc2 + acc6) + (acc3 + acc7))
        let g0 = f64x2_add(a0, a2);
        let g1 = f64x2_add(a1, a3);
        (f64x2_extract_lane::<0>(g0) + f64x2_extract_lane::<1>(g0))
            + (f64x2_extract_lane::<0>(g1) + f64x2_extract_lane::<1>(g1))
    }
}

/// The detector's interpolation phases for `factor` points per output
/// sample (none at 1: the samples alone).
fn detector_phases(factor: usize) -> Vec<[f64; TAPS]> {
    let i0_beta = bessel_i0_series(KAISER_BETA);
    let half = (TAPS / 2) as f64;
    (1..factor)
        .map(|phase| {
            let frac = phase as f64 / factor as f64;
            let mut taps = std::array::from_fn(|i| {
                let x = i as f64 - (TAPS / 2 - 1) as f64 - frac;
                let sinc = (PI * x).sin() / (PI * x);
                let t = x / half;
                let w = bessel_i0_series(KAISER_BETA * (1.0 - t * t).max(0.0).sqrt()) / i0_beta;
                sinc * w
            });
            let sum: f64 = taps.iter().sum();
            for tap in &mut taps {
                *tap /= sum;
            }
            taps
        })
        .collect()
}

/// A detector of the music's need at a plain virtual DAC (a chain's end
/// without a Harmonics Source point): what each channel's peaks (the
/// limiter's detector: the samples and the interpolated points between
/// them) need below `ceiling`, in [`crate::output::dac_headroom::STEP_DB`] steps,
/// raised into the output's store ([`crate::output::dac_headroom::DacHeadroom`])
/// when a peak crosses the ceiling less the need so far. The need itself
/// lives in the store; this holds the detector's history and a copy of the
/// thresholds ([`Self::sync`]).
///
/// The interpolation runs only on frames whose detector window holds a
/// sample that could take the interpolated peak over the threshold (a
/// sample over the threshold divided by the phases' largest L1 norm), so
/// quiet passages cost a comparison per sample. Fixed-size after
/// construction; [`Self::push`] is allocation-free.
#[derive(Clone, Debug)]
pub struct PeakNeed {
    phases: Vec<[f64; TAPS]>,
    history: Vec<[f64; TAPS * 2]>,
    pos: usize,
    /// Frames each channel's window still holds a sample over `threshold / l1`.
    hot: Vec<usize>,
    l1: f64,
    ceiling: f64,
    need_db: Vec<f64>,
    /// `ceiling` less each channel's need, linear.
    threshold: Vec<f64>,
    epoch: Option<u64>,
}

impl PeakNeed {
    /// Needs below `ceiling_dbfs` for `channels` at `factor` detection
    /// points per sample ([`detection_factor`]; 1 for the samples alone,
    /// what a quantizer clips on).
    pub fn new(channels: usize, ceiling_dbfs: f64, factor: usize) -> Self {
        let phases = detector_phases(factor.max(1));
        let l1 = phases
            .iter()
            .map(|t| t.iter().map(|v| v.abs()).sum::<f64>())
            .fold(1.0_f64, f64::max);
        let ceiling = db_to_lin(ceiling_dbfs);
        Self {
            history: if phases.is_empty() {
                Vec::new()
            } else {
                vec![[0.0; TAPS * 2]; channels]
            },
            phases,
            pos: 0,
            hot: vec![0; channels],
            l1,
            ceiling,
            need_db: vec![0.0; channels],
            threshold: vec![ceiling; channels],
            epoch: None,
        }
    }

    /// The detector a limiter of `config` at `output_rate` uses, or the
    /// samples against full scale without a limiter.
    pub fn for_limiter(config: &LimiterConfig, output_rate: u32, channels: usize) -> Self {
        if config.mode == LimiterMode::Off {
            Self::new(channels, 0.0, 1)
        } else {
            Self::new(
                channels,
                config.ceiling_dbfs - DETECTOR_MARGIN_DB,
                detection_factor(output_rate),
            )
        }
    }

    /// Each channel's need as last synced or learnt (dB, >= 0, a multiple
    /// of the step).
    pub fn need_db(&self) -> &[f64] {
        &self.need_db
    }

    /// Take the store's needs (a reset store: from scratch, with the
    /// detector history).
    pub fn sync(&mut self, store: &crate::output::dac_headroom::DacHeadroom) {
        let epoch = store.epoch();
        if self.epoch != Some(epoch) {
            self.epoch = Some(epoch);
            self.history.fill([0.0; TAPS * 2]);
            self.pos = 0;
            self.hot.fill(0);
            self.need_db.fill(0.0);
            self.threshold.fill(self.ceiling);
        }
        for c in 0..self.need_db.len() {
            let n = store.need_db(c);
            if n > self.need_db[c] {
                self.need_db[c] = n;
                self.threshold[c] = self.ceiling * db_to_lin(n);
            }
        }
    }

    /// Raise the store to the needs learnt. Returns whether any rose.
    pub fn publish(&self, store: &crate::output::dac_headroom::DacHeadroom) -> bool {
        let mut rose = false;
        for (c, &n) in self.need_db.iter().enumerate() {
            rose |= store.raise(c, n);
        }
        rose
    }

    /// Feed frame `i` of `chans` (one slice per channel) scaled by `scale`
    /// (a gain at or below unity after the detector's point, such as an
    /// A/B side's level). Returns whether a need rose. Allocation-free.
    #[inline]
    pub fn push<C: AsRef<[f64]>>(&mut self, chans: &[C], i: usize, scale: f64) -> bool {
        let mut rose = false;
        let interpolate = !self.phases.is_empty();
        for (c, chan) in chans.iter().enumerate().take(self.need_db.len()) {
            let x = chan.as_ref()[i] * scale;
            // Signed into the detector, rectified after it: the points
            // between samples of opposite signs can peak higher than either.
            let x = if x.is_finite() { x } else { 0.0 };
            let threshold = self.threshold[c];
            let mut peak = x.abs();
            if interpolate {
                let history = &mut self.history[c];
                history[self.pos] = x;
                history[self.pos + TAPS] = x;
                if peak * self.l1 > threshold {
                    self.hot[c] = TAPS;
                }
                if self.hot[c] > 0 {
                    self.hot[c] -= 1;
                    let window = &history[self.pos + 1..self.pos + 1 + TAPS];
                    for taps in &self.phases {
                        peak = peak.max(dot(taps, window).abs());
                    }
                }
            }
            if peak > threshold {
                let needed = crate::output::dac_headroom::stepped_need_db(
                    20.0 * (peak / self.ceiling).log10(),
                );
                if needed > self.need_db[c] {
                    self.need_db[c] = needed;
                    self.threshold[c] = self.ceiling * db_to_lin(needed);
                    rose = true;
                }
            }
        }
        if interpolate {
            self.pos = (self.pos + 1) % TAPS;
        }
        rose
    }
}

/// How a [`Limiter`] runs its detector, chosen once when it is built.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Detector {
    /// Factor one: the samples alone, with no interpolation history.
    Samples,
    /// The interpolated phases in portable code.
    Portable,
    /// The same code compiled for AVX2: identical bits, wider registers.
    #[cfg(target_arch = "x86_64")]
    Avx2,
}

impl Detector {
    fn select(factor: usize) -> Self {
        if factor == 1 {
            return Self::Samples;
        }
        #[cfg(target_arch = "x86_64")]
        if std::arch::is_x86_feature_detected!("avx2") {
            return Self::Avx2;
        }
        Self::Portable
    }
}

/// The output limiter: a ceiling, a look-ahead and a release, nothing
/// learnt. The virtual DAC headroom is the output's
/// ([`crate::output::dac_headroom`]), applied before it.
pub struct Limiter {
    config: LimiterConfig,
    mode: LimiterMode,
    ceiling: f64,
    detector_ceiling: f64,
    delay: Vec<Vec<f64>>,
    /// Mirrored detector input per channel; empty for [`Detector::Samples`].
    history: Vec<[f64; TAPS * 2]>,
    phases: Vec<[f64; TAPS]>,
    detector: Detector,
    delay_pos: usize,
    history_pos: usize,
    attack: usize,
    /// Requirements maturing after the attack, and their hold across the
    /// support; both empty without support ([`Detector::Samples`]).
    pending: Vec<f64>,
    pending_pos: usize,
    future: Minimum,
    hold: Minimum,
    time: u64,
    gain: f64,
    applied: f64,
    min_applied: f64,
    /// The next gain decrease counts as an onset.
    armed: bool,
    release: f64,
    /// Whether onsets count (see [`Limiter::set_learning`]).
    learning: bool,
    events: u64,
    /// Frame of the last peak over the detector ceiling (event attribution).
    last_over: u64,
}

impl Limiter {
    /// `output_rate` is the rate the stage runs at; it alone sets the
    /// detection density (see [`detection_factor`]).
    pub fn new(config: &LimiterConfig, output_rate: u32, channels: usize) -> Result<Self, String> {
        config.validate()?;
        if !(44_100..=3_072_000).contains(&output_rate) || channels == 0 || channels > 128 {
            return Err("limiter needs 44.1..3072 kHz and 1..128 channels".into());
        }
        let factor = detection_factor(output_rate);
        let support = if factor > 1 { TAPS - 1 } else { 0 };
        let latency = (f64::from(output_rate) * config.lookahead_ms / 1000.0).ceil() as usize;
        if latency <= support {
            return Err("limiter look-ahead is shorter than detector support at this rate".into());
        }
        let phases = detector_phases(factor);
        let attack = latency - support;
        let detector_db = config.ceiling_dbfs - DETECTOR_MARGIN_DB;
        Ok(Self {
            config: config.clone(),
            mode: config.mode,
            ceiling: db_to_lin(config.ceiling_dbfs),
            detector_ceiling: db_to_lin(detector_db),
            delay: vec![vec![0.0; latency]; channels],
            history: if phases.is_empty() {
                Vec::new()
            } else {
                vec![[0.0; TAPS * 2]; channels]
            },
            phases,
            detector: Detector::select(factor),
            delay_pos: 0,
            history_pos: 0,
            attack,
            pending: vec![1.0; if support > 0 { attack } else { 0 }],
            pending_pos: 0,
            future: Minimum::new(latency + 2, 1.0 / attack as f64),
            hold: Minimum::new(if support > 0 { latency + 2 } else { 0 }, 0.0),
            time: 0,
            gain: 1.0,
            applied: 1.0,
            min_applied: 1.0,
            armed: true,
            release: -(-1.0 / (f64::from(output_rate) * config.release_ms / 1000.0)).exp_m1(),
            learning: true,
            events: 0,
            last_over: 0,
        })
    }

    /// The ceiling it limits to, dBFS.
    pub fn ceiling_dbfs(&self) -> f64 {
        self.config.ceiling_dbfs
    }

    /// Drain the counters: limiting onsets since the last drain and the
    /// largest gain reduction since the last drain. The virtual DAC
    /// headroom fields are the chain's to fill.
    pub fn take_status(&mut self) -> LimiterStatus {
        let reduction = -20.0 * self.min_applied.max(f64::MIN_POSITIVE).log10();
        self.min_applied = self.applied;
        LimiterStatus {
            active: self.mode != LimiterMode::Off,
            headroom_db: 0.0,
            learned_db: 0.0,
            gain_reduction_db: reduction.max(0.0),
            events: std::mem::take(&mut self.events),
        }
    }

    /// While off no onsets count; limiting itself is unchanged. The daemon
    /// turns it off while a replacement chain warms up on audio that is not
    /// played.
    pub fn set_learning(&mut self, learning: bool) {
        self.learning = learning;
    }
}

impl Limiter {
    /// [`Stage::process`], calling `on_event(frame, age)` for every onset it
    /// counts (`limit` mode; with `auto_headroom` the events are the
    /// headroom's steps, counted by the chain): `frame` is the index in
    /// this block, and the frame that caused it entered the stage `age`
    /// frames before (at most [`Stage::latency_frames`]): the last peak
    /// that entered over the detector, or the frame leaving when the exact
    /// sample ceiling acts. Allocation-free.
    pub fn process_with(&mut self, chans: &mut [&mut [f64]], on_event: impl FnMut(usize, usize)) {
        assert_eq!(chans.len(), self.delay.len());
        if self.mode == LimiterMode::Off {
            return;
        }
        let frames = chans[0].len();
        assert!(chans.iter().all(|c| c.len() == frames));
        match self.detector {
            Detector::Samples => self.run::<false, false>(chans, on_event),
            Detector::Portable => self.run::<true, true>(chans, on_event),
            #[cfg(target_arch = "x86_64")]
            Detector::Avx2 => {
                // SAFETY: selected only after detecting AVX2.
                unsafe { self.run_avx2(chans, on_event) }
            }
        }
    }

    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2")]
    fn run_avx2(&mut self, chans: &mut [&mut [f64]], on_event: impl FnMut(usize, usize)) {
        self.run::<true, true>(chans, on_event);
    }

    /// The frame loop for every detector. `INTERPOLATE` runs the phases over
    /// the mirrored history; without it (factor one, no phases) the peak is
    /// the samples' alone, as the phase loop over no phases would give.
    /// `HOLD` queues each requirement until it matures and holds it across
    /// the support; without it (no support) the requirement maturing is
    /// recomputed from the frame leaving the delay.
    #[inline(always)]
    fn run<const INTERPOLATE: bool, const HOLD: bool>(
        &mut self,
        chans: &mut [&mut [f64]],
        mut on_event: impl FnMut(usize, usize),
    ) {
        debug_assert!(HOLD || self.attack == self.delay[0].len());
        let frames = chans[0].len();
        for i in 0..frames {
            let mut peak = 0.0_f64;
            if INTERPOLATE {
                for (chan, history) in chans.iter_mut().zip(&mut self.history) {
                    let x = if chan[i].is_finite() { chan[i] } else { 0.0 };
                    chan[i] = x;
                    history[self.history_pos] = x;
                    history[self.history_pos + TAPS] = x;
                    let mut channel_peak = x.abs();
                    let window = &history[self.history_pos + 1..self.history_pos + 1 + TAPS];
                    for taps in &self.phases {
                        channel_peak = channel_peak.max(dot(taps, window).abs());
                    }
                    peak = peak.max(channel_peak);
                }
                self.history_pos = (self.history_pos + 1) % TAPS;
            } else {
                for chan in chans.iter_mut() {
                    let x = if chan[i].is_finite() { chan[i] } else { 0.0 };
                    chan[i] = x;
                    peak = peak.max(x.abs());
                }
            }
            let required = if peak > self.detector_ceiling {
                self.detector_ceiling / peak
            } else {
                1.0
            };
            let end = self.time + self.attack as u64;
            if required < 1.0 {
                self.future.push(end, required);
                self.last_over = self.time;
            }
            let mut delayed_peak = 0.0_f64;
            for delay in &self.delay {
                delayed_peak = delayed_peak.max(delay[self.delay_pos].abs());
            }
            let held = if HOLD {
                let mature = self.pending[self.pending_pos];
                self.pending[self.pending_pos] = required;
                self.pending_pos = (self.pending_pos + 1) % self.pending.len();
                let support = self.delay[0].len() - self.attack;
                self.hold.push(self.time + support as u64, mature);
                self.hold.get(self.time)
            } else if delayed_peak > self.detector_ceiling {
                // The requirement of the frame leaving the delay, an attack
                // ago: the same sanitized samples and the same expression,
                // so exactly what the hold would return. The future minimum
                // alone can round a later, dominating entry an ulp above it.
                self.detector_ceiling / delayed_peak
            } else {
                1.0
            };
            let target = self.future.get(self.time).min(held).clamp(0.0, 1.0);
            self.gain = target.min(self.gain + self.release * (1.0 - self.gain));
            if target - self.gain < SNAP {
                self.gain = target;
            }
            // Exact sample ceiling even for extreme inputs or estimator error.
            let safe = if delayed_peak > self.ceiling {
                self.ceiling / delayed_peak
            } else {
                1.0
            };
            let gain = self.gain.min(safe);
            if gain < self.applied && self.armed {
                if self.mode == LimiterMode::Limit && self.learning {
                    self.events = self.events.saturating_add(1);
                    let latency = self.delay[0].len();
                    let age = if safe < self.gain {
                        latency
                    } else {
                        (self.time - self.last_over).min(latency as u64) as usize
                    };
                    on_event(i, age);
                }
                self.armed = false;
            } else if gain >= ONSET_REARM {
                self.armed = true;
            }
            self.applied = gain;
            self.min_applied = self.min_applied.min(gain);
            for (chan, delay) in chans.iter_mut().zip(&mut self.delay) {
                let x = std::mem::replace(&mut delay[self.delay_pos], chan[i]);
                let y = x * gain;
                chan[i] = y.clamp(-self.ceiling, self.ceiling);
            }
            self.delay_pos = (self.delay_pos + 1) % self.delay[0].len();
            self.time += 1;
        }
    }
}

impl Stage for Limiter {
    fn process(&mut self, chans: &mut [&mut [f64]]) {
        self.process_with(chans, |_, _| {});
    }

    fn latency_frames(&self) -> usize {
        if self.mode == LimiterMode::Off {
            0
        } else {
            self.delay[0].len()
        }
    }

    fn reset(&mut self) {
        for delay in &mut self.delay {
            delay.fill(0.0);
        }
        self.history.fill([0.0; TAPS * 2]);
        self.pending.fill(1.0);
        self.future.entries.clear();
        self.hold.entries.clear();
        self.delay_pos = 0;
        self.history_pos = 0;
        self.pending_pos = 0;
        self.time = 0;
        self.gain = 1.0;
        self.applied = 1.0;
        self.min_applied = 1.0;
        self.armed = true;
        self.events = 0;
        self.last_over = 0;
    }
}

#[cfg(test)]
mod parity;

#[cfg(test)]
mod tests {
    use super::*;

    /// Repeating `[0.75, 0.75, -0.75, -0.75]` peaks at about +0.5 dBFS
    /// between the samples (-2.5 dBFS on them): the need reads the
    /// interpolated signed signal, as the limiter does.
    #[test]
    fn peak_need_sees_intersample_overs() {
        let x: Vec<f64> = (0..4_800)
            .map(|i| if i % 4 < 2 { 0.75 } else { -0.75 })
            .collect();
        let factor = detection_factor(48_000);
        let mut need = PeakNeed::new(1, 0.0, factor);
        for i in 0..x.len() {
            need.push(&[x.as_slice()], i, 1.0);
        }
        assert_eq!(need.need_db(), &[1.0], "+0.51 dBFS over a 0 dBFS ceiling");
        // The samples alone stay under it.
        let mut samples = PeakNeed::new(1, 0.0, 1);
        for i in 0..x.len() {
            samples.push(&[x.as_slice()], i, 1.0);
        }
        assert_eq!(samples.need_db(), &[0.0]);
    }

    #[test]
    fn detector_phases_have_unity_dc_and_flat_audio_passband() {
        let config = LimiterConfig {
            mode: LimiterMode::Limit,
            ..Default::default()
        };
        for rate in [44_100, 48_000, 88_200, 96_000, 176_400, 192_000] {
            let limiter = Limiter::new(&config, rate, 1).unwrap();
            for taps in limiter.phases {
                // Only the actual detector support contributes to a frame.
                let dc: f64 = taps.iter().take(TAPS).sum();
                assert!((dc - 1.0).abs() < 1e-12);
                for bin in 0..=49 {
                    let frequency = bin as f64 / 100.0;
                    let (mut real, mut imag) = (0.0, 0.0);
                    for (i, tap) in taps.iter().take(TAPS).enumerate() {
                        let angle = 2.0 * PI * frequency * i as f64;
                        real += tap * angle.cos();
                        imag += tap * angle.sin();
                    }
                    // 0.0015 is about 0.013 dB.
                    assert!(
                        (real.hypot(imag) - 1.0).abs() < 0.0015,
                        "{rate} Hz, {frequency}"
                    );
                }
            }
        }
    }

    #[test]
    fn scheduled_minimum_matches_brute_force_even_after_long_uptime() {
        for slope in [0.0, 1.0 / 49.0] {
            let mut ordinary = Minimum::new(256, slope);
            let mut late = Minimum::new(256, slope);
            let mut events = Vec::new();
            let epoch = 1_u64 << 60;
            for time in 0..500 {
                let value = ((time * 37) % 101) as f64 / 100.0;
                let end = time + 49;
                ordinary.push(end, value);
                late.push(epoch + end, value);
                events.push((end, value));
                let expected = events
                    .iter()
                    .filter(|&&(end, _)| end >= time)
                    .map(|&(end, value)| value + slope * (end - time) as f64)
                    .fold(f64::INFINITY, f64::min);
                assert_eq!(ordinary.get(time), expected);
                assert_eq!(late.get(epoch + time), expected);
            }
        }
    }
}
