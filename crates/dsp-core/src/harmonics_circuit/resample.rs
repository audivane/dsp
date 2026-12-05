//! Streaming integer-ratio resampling around a circuit that runs at its own
//! rate.
//!
//! The circuit normally runs near 176.4 or 192 kHz (the study: the
//! response is within 0.02 dB of a 768 kHz solver from 88.2 kHz up, and
//! aliasing into clipping falls to -70 dBc at 176.4 kHz). With the output
//! below it the circuit runs `L` times faster (`L` an integer): each output
//! sample is interpolated to `L` circuit samples and the `L` results are
//! filtered and decimated back. With the output above it, by `M`, each `M`
//! output-rate samples are filtered and decimated to one circuit sample and
//! its result interpolated back. Both are one sample in, one out, with no
//! block delay: a polyphase linear-phase FIR (Kaiser-windowed sinc) on each
//! side, its passband to 0.4535 of the lower rate and its stopband from
//! 0.5465 of it at 110 dB, so nothing folds into the passband and the
//! circuit's harmonics past the output's Nyquist are removed instead of
//! aliased. The added delay is the two kernels' together, `N - 1`
//! high-rate samples ([`Resampler::latency_frames`]).

use crate::dot::{Dot1, Dot2, Kernels};
use crate::window::{bessel_i0, kaiser_beta_for_attenuation};
use audivane_protocol::CircuitSolverRate;

/// Stopband attenuation of the kernels, dB.
const ATTENUATION_DB: f64 = 110.0;
/// Passband and stopband edges, fraction of the lower rate.
const PASS: f64 = 0.4535;
const STOP: f64 = 0.5465;

/// The circuit's rate for output rate `rate`: the integer multiple or
/// divisor of it nearest 176.4 or 192 kHz from above (at least 160 kHz).
pub fn circuit_rate(rate: f64) -> (f64, Ratio) {
    compatible_rate(rate, 160_000.0)
}

fn compatible_rate(rate: f64, minimum: f64) -> (f64, Ratio) {
    if rate < minimum {
        let l = (minimum / rate).ceil().max(1.0) as usize;
        (rate * l as f64, Ratio::Up(l))
    } else {
        let m = (rate / minimum).floor().max(1.0) as usize;
        if m <= 1 {
            (rate, Ratio::Up(1))
        } else {
            (rate / m as f64, Ratio::Down(m))
        }
    }
}

fn family_rate(output: f64) -> f64 {
    if output % 11_025.0 == 0.0 {
        44_100.0
    } else {
        48_000.0
    }
}

/// Whether a solver at `rate` runs at its family's Low tier rate (88.2 or
/// 96 kHz), the tier the feedback amp's adaptive overload steps are tuned
/// for.
pub(super) fn is_low_tier_rate(rate: f64) -> bool {
    rate == 2.0 * family_rate(rate)
}

pub(super) fn feedback_low_rate(output: f64) -> (f64, Ratio) {
    compatible_rate(output, 2.0 * family_rate(output))
}

/// Resolve a requested tier without changing the DAC rate.
pub(super) fn selected_rate(output: f64, tier: CircuitSolverRate) -> Result<(f64, Ratio), String> {
    let family = family_rate(output);
    let solver = match tier {
        CircuitSolverRate::Standard | CircuitSolverRate::Auto => return Ok(circuit_rate(output)),
        CircuitSolverRate::Output => return Ok((output, Ratio::Up(1))),
        CircuitSolverRate::Low | CircuitSolverRate::Reduced => family * 2.0,
        CircuitSolverRate::High => family * 8.0,
        CircuitSolverRate::Highest => family * 16.0,
    };
    #[cfg(feature = "classab-research")]
    let solver = if tier == CircuitSolverRate::Highest {
        solver * super::research::build().highest_factor
    } else {
        solver
    };
    if solver % output == 0.0 {
        Ok((solver, Ratio::Up((solver / output) as usize)))
    } else if output % solver == 0.0 {
        Ok((solver, Ratio::Down((output / solver) as usize)))
    } else if tier == CircuitSolverRate::Reduced {
        Ok(circuit_rate(output))
    } else {
        Err(format!(
            "{solver} Hz solver needs an integer ratio with the {output} Hz output"
        ))
    }
}

/// How the circuit's rate relates to the output's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ratio {
    /// The circuit runs `L` times faster (1: at the output rate).
    Up(usize),
    /// The circuit runs `M` times slower.
    Down(usize),
}

#[cfg(test)]
#[test]
fn output_tier_has_no_conversion_at_the_highest_or_nonstandard_dac_rates() {
    for rate in [44_100.0, 50_000.0, 2_822_400.0, 3_072_000.0] {
        let (solver, ratio) = selected_rate(rate, CircuitSolverRate::Output).unwrap();
        assert_eq!((solver, ratio), (rate, Ratio::Up(1)));
        let kernel = std::sync::Arc::new(Kernel::new(ratio, false));
        assert_eq!(Resampler::new(kernel, ratio).latency_frames(), 0);
    }
}

impl Ratio {
    fn factor(self) -> usize {
        match self {
            Ratio::Up(l) => l,
            Ratio::Down(m) => m,
        }
    }
}

/// The shared kernel: `taps` coefficients at the high rate, odd length
/// `2 R K + 1`, unity DC gain per polyphase branch times `R`.
#[derive(Clone, Debug)]
pub struct Kernel {
    h: Vec<f64>,
    r: usize,
    packed: Option<Packed>,
}

/// Contiguous tap rows in oldest-first order for the shared dot kernel.
#[derive(Clone, Debug)]
struct Packed {
    phases: Vec<Vec<f64>>,
    decim: Vec<f64>,
    dot: Dot1,
    dot_pair: Dot2,
}

impl Kernel {
    pub fn new(ratio: Ratio, pack_phases: bool) -> Self {
        let r = ratio.factor();
        if r <= 1 {
            return Self {
                h: vec![1.0],
                r: 1,
                packed: None,
            };
        }
        // Normalised to the high rate: the transition is (STOP - PASS) / r.
        let dw = std::f64::consts::TAU * (STOP - PASS) / r as f64;
        let beta = kaiser_beta_for_attenuation(ATTENUATION_DB);
        let n_est = ((ATTENUATION_DB - 7.95) / (2.285 * dw)).ceil() as usize + 1;
        let k = n_est.div_ceil(2 * r).max(2);
        let n = 2 * r * k + 1;
        let mid = (n - 1) as f64 / 2.0;
        let fc = 0.5 / r as f64; // cutoff at the lower rate's Nyquist
        let i0b = bessel_i0(beta);
        let mut h: Vec<f64> = (0..n)
            .map(|i| {
                let t = i as f64 - mid;
                let sinc = if t == 0.0 {
                    2.0 * fc
                } else {
                    (std::f64::consts::TAU * fc * t).sin() / (std::f64::consts::PI * t)
                };
                let x = t / mid;
                sinc * bessel_i0(beta * (1.0 - x * x).max(0.0).sqrt()) / i0b
            })
            .collect();
        let sum: f64 = h.iter().sum();
        for c in &mut h {
            *c /= sum;
        }
        let packed = pack_phases.then(|| {
            let kernels = Kernels::detect();
            Packed {
                phases: (0..r)
                    .map(|p| {
                        let mut row: Vec<_> = h.iter().skip(p).step_by(r).copied().collect();
                        row.reverse();
                        row
                    })
                    .collect(),
                decim: h.iter().rev().copied().collect(),
                dot: kernels.dot1,
                dot_pair: kernels.dot2,
            }
        });
        Self { h, r, packed }
    }

    /// The kernel's own delay, high-rate samples.
    fn delay(&self) -> usize {
        (self.h.len() - 1) / 2
    }
}

/// One channel's resampling state (both directions).
#[derive(Clone, Debug)]
pub struct Resampler {
    kernel: std::sync::Arc<Kernel>,
    ratio: Ratio,
    /// Low-rate history for the interpolator (ring, `taps / r` long).
    lo: Vec<f64>,
    lo_pos: usize,
    /// High-rate history for the decimator (ring, `taps` long).
    hi: Vec<f64>,
    hi_pos: usize,
    /// Phase within the high-rate group (Down only).
    phase: usize,
}

/// Match oldest-first tap rows to the two contiguous parts of the ring.
#[inline]
fn dot_ring(dot: Dot1, taps: &[f64], ring: &[f64], pos: usize) -> f64 {
    let (recent, older) = ring.split_at(pos + 1);
    let recent_len = taps.len().min(recent.len());
    let (b, a) = taps.split_at(taps.len() - recent_len);
    let value = dot(a, &recent[recent.len() - a.len()..]);
    if b.is_empty() {
        value
    } else {
        value + dot(b, &older[older.len() - b.len()..])
    }
}

/// The same tap row and circular position apply to both chassis channels.
#[inline]
fn dot_ring_pair(dot: Dot2, taps: &[f64], left: &[f64], right: &[f64], pos: usize) -> [f64; 2] {
    let split = pos + 1;
    let recent_len = taps.len().min(split);
    let (older, recent) = taps.split_at(taps.len() - recent_len);
    let (a, b) = dot(
        recent,
        &left[split - recent_len..split],
        &right[split - recent_len..split],
    );
    if older.is_empty() {
        [a, b]
    } else {
        let start = left.len() - older.len();
        let (c, d) = dot(older, &left[start..], &right[start..]);
        [a + c, b + d]
    }
}

impl Resampler {
    pub fn new(kernel: std::sync::Arc<Kernel>, ratio: Ratio) -> Self {
        let n = kernel.h.len();
        let per = n.div_ceil(kernel.r);
        Self {
            kernel,
            ratio,
            lo: vec![0.0; per],
            lo_pos: 0,
            hi: vec![0.0; n],
            hi_pos: 0,
            phase: 0,
        }
    }

    /// Delay the pair adds, output frames.
    pub fn latency_frames(&self) -> usize {
        let d = 2 * self.kernel.delay();
        match self.ratio {
            Ratio::Up(l) => d / l,
            Ratio::Down(_) => d,
        }
    }

    /// Take `other`'s state (the same kernel and ratio). Real-time safe:
    /// copies into the existing buffers.
    pub fn copy_from(&mut self, other: &Resampler) {
        self.lo.copy_from_slice(&other.lo);
        self.hi.copy_from_slice(&other.hi);
        self.lo_pos = other.lo_pos;
        self.hi_pos = other.hi_pos;
        self.phase = other.phase;
    }

    /// Interpolate the newest low-rate sample: high-rate sample `p` of
    /// its group (`0..r`), from the history `lo`.
    #[inline]
    fn interp(kernel: &Kernel, lo: &[f64], lo_pos: usize, p: usize) -> f64 {
        // y[n r + p] = r Σ_j h[p + j r] x[n - j].
        let r = kernel.r;
        if let Some(packed) = &kernel.packed {
            return dot_ring(packed.dot, &packed.phases[p], lo, lo_pos) * r as f64;
        }
        let h = &kernel.h;
        let per = lo.len();
        let mut acc = 0.0;
        let mut idx = lo_pos;
        let mut t = p;
        for _ in 0..per {
            if t >= h.len() {
                break;
            }
            acc += h[t] * lo[idx];
            t += r;
            idx = if idx == 0 { per - 1 } else { idx - 1 };
        }
        acc * r as f64
    }

    /// The decimated sample from the high-rate history `hi` (newest at
    /// `hi_pos`).
    #[inline]
    fn decim(kernel: &Kernel, hi: &[f64], hi_pos: usize) -> f64 {
        let h = &kernel.h;
        if let Some(packed) = &kernel.packed {
            return dot_ring(packed.dot, &packed.decim, hi, hi_pos);
        }
        let n = hi.len();
        let (a, b) = hi.split_at(hi_pos + 1);
        // Newest first: h[0] meets hi[hi_pos], h[1] hi[hi_pos - 1], ...
        let mut acc = 0.0;
        let mut k = 0;
        for &x in a.iter().rev() {
            acc += h[k] * x;
            k += 1;
        }
        for &x in b.iter().rev() {
            if k >= n {
                break;
            }
            acc += h[k] * x;
            k += 1;
        }
        acc
    }

    /// One output-rate sample through `circuit` (which takes and returns
    /// circuit-rate samples). Real-time safe.
    #[inline]
    pub fn tick(&mut self, x: f64, mut circuit: impl FnMut(f64) -> f64) -> f64 {
        match self.ratio {
            Ratio::Up(1) => circuit(x),
            Ratio::Up(l) => {
                self.lo_pos = (self.lo_pos + 1) % self.lo.len();
                self.lo[self.lo_pos] = x;
                // Decimated at phase 0 of each group, so the delay is a
                // whole number of output frames (2 K).
                let mut out = 0.0;
                for p in 0..l {
                    let u = Self::interp(&self.kernel, &self.lo, self.lo_pos, p);
                    let y = circuit(u);
                    self.hi_pos = (self.hi_pos + 1) % self.hi.len();
                    self.hi[self.hi_pos] = y;
                    if p == 0 {
                        out = Self::decim(&self.kernel, &self.hi, self.hi_pos);
                    }
                }
                out
            }
            Ratio::Down(m) => {
                self.hi_pos = (self.hi_pos + 1) % self.hi.len();
                self.hi[self.hi_pos] = x;
                if self.phase == m - 1 {
                    let u = Self::decim(&self.kernel, &self.hi, self.hi_pos);
                    let y = circuit(u);
                    self.lo_pos = (self.lo_pos + 1) % self.lo.len();
                    self.lo[self.lo_pos] = y;
                }
                // The zero-stuffed circuit output sits at phase m - 1 of
                // each group: output sample n reads branch (n + 1) mod m.
                self.phase = (self.phase + 1) % m;
                let p = self.phase;
                Self::interp(&self.kernel, &self.lo, self.lo_pos, p)
            }
        }
    }
}

impl Resampler {
    pub(super) fn max_solver_steps(&self, frames: usize) -> usize {
        match self.ratio {
            Ratio::Up(ratio) => frames.saturating_mul(ratio),
            Ratio::Down(ratio) => frames.div_ceil(ratio),
        }
    }

    #[inline]
    fn interp_pair(left: &Self, right: &Self, phase: usize) -> [f64; 2] {
        if std::sync::Arc::ptr_eq(&left.kernel, &right.kernel)
            && left.lo_pos == right.lo_pos
            && let Some(packed) = &left.kernel.packed
        {
            dot_ring_pair(
                packed.dot_pair,
                &packed.phases[phase],
                &left.lo,
                &right.lo,
                left.lo_pos,
            )
            .map(|v| v * left.kernel.r as f64)
        } else {
            [left, right].map(|lane| Self::interp(&lane.kernel, &lane.lo, lane.lo_pos, phase))
        }
    }

    #[inline]
    fn decim_pair(left: &Self, right: &Self) -> [f64; 2] {
        if std::sync::Arc::ptr_eq(&left.kernel, &right.kernel)
            && left.hi_pos == right.hi_pos
            && let Some(packed) = &left.kernel.packed
        {
            dot_ring_pair(
                packed.dot_pair,
                &packed.decim,
                &left.hi,
                &right.hi,
                left.hi_pos,
            )
        } else {
            [left, right].map(|lane| Self::decim(&lane.kernel, &lane.hi, lane.hi_pos))
        }
    }

    /// Advance both channels together at the internal solver rate.
    pub(super) fn tick_pair(
        &mut self,
        right: &mut Self,
        input: [f64; 2],
        mut step: impl FnMut([f64; 2]) -> [f64; 2],
    ) -> [f64; 2] {
        debug_assert_eq!(self.ratio, right.ratio);
        debug_assert_eq!(self.phase, right.phase);
        let mut lanes = [self, right];
        match lanes[0].ratio {
            Ratio::Up(1) => step(input),
            Ratio::Up(ratio) => {
                for (lane, sample) in lanes.iter_mut().zip(input) {
                    lane.lo_pos = (lane.lo_pos + 1) % lane.lo.len();
                    lane.lo[lane.lo_pos] = sample;
                }
                let mut out = [0.0; 2];
                for p in 0..ratio {
                    let u = Self::interp_pair(lanes[0], lanes[1], p);
                    let y = step(u);
                    for (lane, sample) in lanes.iter_mut().zip(y) {
                        lane.hi_pos = (lane.hi_pos + 1) % lane.hi.len();
                        lane.hi[lane.hi_pos] = sample;
                    }
                    if p == 0 {
                        out = Self::decim_pair(lanes[0], lanes[1]);
                    }
                }
                out
            }
            Ratio::Down(ratio) => {
                for (lane, sample) in lanes.iter_mut().zip(input) {
                    lane.hi_pos = (lane.hi_pos + 1) % lane.hi.len();
                    lane.hi[lane.hi_pos] = sample;
                }
                if lanes[0].phase == ratio - 1 {
                    let u = Self::decim_pair(lanes[0], lanes[1]);
                    for (lane, sample) in lanes.iter_mut().zip(step(u)) {
                        lane.lo_pos = (lane.lo_pos + 1) % lane.lo.len();
                        lane.lo[lane.lo_pos] = sample;
                    }
                }
                for lane in &mut lanes {
                    lane.phase = (lane.phase + 1) % ratio;
                }
                Self::interp_pair(lanes[0], lanes[1], lanes[0].phase)
            }
        }
    }
}

impl Resampler {
    /// The decimation phase the next output frame starts from.
    pub(super) fn phase(&self) -> usize {
        self.phase
    }

    /// The input half of [`Self::tick_pair`]: one output frame's
    /// solver-rate inputs, in order. Only the input history moves; `phase`
    /// is this half's own copy of the decimation phase, starting from
    /// [`Self::phase`]. Run [`Self::drain_pair`] for the same frames
    /// afterwards, in order, with the solved samples.
    pub(super) fn stage_pair(
        &mut self,
        right: &mut Self,
        input: [f64; 2],
        phase: &mut usize,
        mut push: impl FnMut([f64; 2]),
    ) {
        debug_assert_eq!(self.ratio, right.ratio);
        let mut lanes = [self, right];
        match lanes[0].ratio {
            Ratio::Up(1) => push(input),
            Ratio::Up(ratio) => {
                for (lane, sample) in lanes.iter_mut().zip(input) {
                    lane.lo_pos = (lane.lo_pos + 1) % lane.lo.len();
                    lane.lo[lane.lo_pos] = sample;
                }
                for p in 0..ratio {
                    push(Self::interp_pair(lanes[0], lanes[1], p));
                }
            }
            Ratio::Down(ratio) => {
                for (lane, sample) in lanes.iter_mut().zip(input) {
                    lane.hi_pos = (lane.hi_pos + 1) % lane.hi.len();
                    lane.hi[lane.hi_pos] = sample;
                }
                if *phase == ratio - 1 {
                    push(Self::decim_pair(lanes[0], lanes[1]));
                }
                *phase = (*phase + 1) % ratio;
            }
        }
    }

    /// The output half of [`Self::tick_pair`]: one output frame from the
    /// solved samples `next` yields, in the order [`Self::stage_pair`]
    /// pushed their inputs.
    pub(super) fn drain_pair(
        &mut self,
        right: &mut Self,
        mut next: impl FnMut() -> [f64; 2],
    ) -> [f64; 2] {
        debug_assert_eq!(self.phase, right.phase);
        let mut lanes = [self, right];
        match lanes[0].ratio {
            Ratio::Up(1) => next(),
            Ratio::Up(ratio) => {
                let mut out = [0.0; 2];
                for p in 0..ratio {
                    for (lane, sample) in lanes.iter_mut().zip(next()) {
                        lane.hi_pos = (lane.hi_pos + 1) % lane.hi.len();
                        lane.hi[lane.hi_pos] = sample;
                    }
                    if p == 0 {
                        out = Self::decim_pair(lanes[0], lanes[1]);
                    }
                }
                out
            }
            Ratio::Down(ratio) => {
                if lanes[0].phase == ratio - 1 {
                    for (lane, sample) in lanes.iter_mut().zip(next()) {
                        lane.lo_pos = (lane.lo_pos + 1) % lane.lo.len();
                        lane.lo[lane.lo_pos] = sample;
                    }
                }
                for lane in &mut lanes {
                    lane.phase = (lane.phase + 1) % ratio;
                }
                Self::interp_pair(lanes[0], lanes[1], lanes[0].phase)
            }
        }
    }
}

impl Kernel {
    /// Worst interpolation phase and decimation L1 norms.
    pub(crate) fn peak_norms(&self) -> (f64, f64) {
        let up = (0..self.r)
            .map(|p| {
                self.r as f64
                    * self
                        .h
                        .iter()
                        .skip(p)
                        .step_by(self.r)
                        .map(|x| x.abs())
                        .sum::<f64>()
            })
            .fold(0.0, f64::max);
        let down = self.h.iter().map(|x| x.abs()).sum::<f64>();
        // Rounding in products, sums and interpolation's factor.
        (up * (1.0 + 1e-12), down * (1.0 + 1e-12))
    }
}

impl Resampler {
    #[inline]
    pub(crate) fn up_group(&mut self, x: f64, out: &mut [f64]) {
        let Ratio::Up(r) = self.ratio else {
            unreachable!()
        };
        debug_assert_eq!(out.len(), r);
        self.lo_pos = (self.lo_pos + 1) % self.lo.len();
        self.lo[self.lo_pos] = x;
        for (p, v) in out.iter_mut().enumerate() {
            *v = Self::interp(&self.kernel, &self.lo, self.lo_pos, p);
        }
    }

    #[inline]
    pub(crate) fn down_group(&mut self, input: &[f64]) -> f64 {
        let Ratio::Up(r) = self.ratio else {
            unreachable!()
        };
        debug_assert_eq!(input.len(), r);
        let mut y = 0.0;
        for (p, &x) in input.iter().enumerate() {
            self.hi_pos = (self.hi_pos + 1) % self.hi.len();
            self.hi[self.hi_pos] = x;
            if p == 0 {
                y = Self::decim(&self.kernel, &self.hi, self.hi_pos);
            }
        }
        y
    }

    pub(crate) fn clear(&mut self) {
        self.lo.fill(0.0);
        self.hi.fill(0.0);
        self.lo_pos = 0;
        self.hi_pos = 0;
        self.phase = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stereo_clock_matches_independent_resamplers_for_an_independent_transfer() {
        for ratio in [Ratio::Up(1), Ratio::Up(4), Ratio::Down(4)] {
            let mut left = Resampler::new(std::sync::Arc::new(Kernel::new(ratio, false)), ratio);
            let mut right = left.clone();
            let mut pair_left = left.clone();
            let mut pair_right = right.clone();
            for i in 0..513 {
                let input = [(0.17 * f64::from(i)).sin(), (0.42 * f64::from(i)).cos()];
                let step = |x: f64| x * x + 0.5 * x;
                let paired = pair_left.tick_pair(&mut pair_right, input, |x| x.map(step));
                assert_eq!(
                    paired,
                    [left.tick(input[0], step), right.tick(input[1], step)]
                );
            }
        }
    }

    /// Staging a run of frames, solving it, then draining it gives the
    /// per-frame clock exactly, for a stateful step and uneven runs.
    #[test]
    fn staged_halves_match_the_stereo_clock() {
        for ratio in [Ratio::Up(1), Ratio::Up(4), Ratio::Down(2), Ratio::Down(4)] {
            for packed in [false, true] {
                let kernel = std::sync::Arc::new(Kernel::new(ratio, packed));
                let mut left = Resampler::new(kernel, ratio);
                let mut right = left.clone();
                let mut pair_left = left.clone();
                let mut pair_right = right.clone();
                let mut state = [0.0; 2];
                let mut staged_state = [0.0; 2];
                let step = |state: &mut [f64; 2], x: [f64; 2]| {
                    std::array::from_fn(|i| {
                        state[i] = 0.7 * state[i] + x[i] * x[i];
                        state[i] - x[i]
                    })
                };
                let input = |i: usize| [(0.17 * i as f64).sin(), (0.42 * i as f64).cos()];
                let want: Vec<[f64; 2]> = (0..700)
                    .map(|i| left.tick_pair(&mut right, input(i), |x| step(&mut state, x)))
                    .collect();
                let mut got = Vec::new();
                let mut start = 0;
                for run in [1, 7, 128, 131, 3, 430].into_iter().cycle() {
                    let end = (start + run).min(700);
                    let mut phase = pair_left.phase();
                    let mut solver = Vec::new();
                    for i in start..end {
                        pair_left.stage_pair(&mut pair_right, input(i), &mut phase, |x| {
                            solver.push(x);
                        });
                    }
                    let mut solved = solver.into_iter().map(|x| step(&mut staged_state, x));
                    for _ in start..end {
                        got.push(pair_left.drain_pair(&mut pair_right, || solved.next().unwrap()));
                    }
                    assert!(solved.next().is_none());
                    start = end;
                    if start == 700 {
                        break;
                    }
                }
                assert_eq!(got, want, "{ratio:?}");
            }
        }
    }

    #[test]
    fn packed_phases_keep_the_strided_kernel_output() {
        for ratio in [Ratio::Up(2), Ratio::Up(4), Ratio::Down(4)] {
            let mut strided = Resampler::new(std::sync::Arc::new(Kernel::new(ratio, false)), ratio);
            let mut packed = Resampler::new(std::sync::Arc::new(Kernel::new(ratio, true)), ratio);
            assert_eq!(strided.latency_frames(), packed.latency_frames());
            for i in 0..2048 {
                let x = (f64::from(i) * 0.29).sin();
                let a = strided.tick(x, |u| u * u);
                let b = packed.tick(x, |u| u * u);
                assert!((a - b).abs() < 1e-14, "{a} vs {b}");
            }
        }
    }

    fn tone_gain(rate: f64, f: f64) -> (f64, usize) {
        let (_, ratio) = circuit_rate(rate);
        let k = std::sync::Arc::new(Kernel::new(ratio, false));
        let mut r = Resampler::new(k, ratio);
        let n = (rate * 0.2) as usize;
        let w = std::f64::consts::TAU * f / rate;
        let lat = r.latency_frames();
        let mut err = 0.0f64;
        let mut peak = 0.0f64;
        let out: Vec<f64> = (0..n)
            .map(|i| r.tick((w * i as f64).sin(), |u| u))
            .collect();
        for (i, &y) in out.iter().enumerate().skip(n / 2) {
            let want = (w * (i - lat) as f64).sin();
            err = err.max((y - want).abs());
            peak = peak.max(y.abs());
        }
        assert!(err < 2e-3, "rate {rate} f {f}: err {err}");
        (peak, lat)
    }

    #[test]
    fn rates_and_latency_are_exact_and_the_passband_is_flat() {
        assert_eq!(circuit_rate(44_100.0), (176_400.0, Ratio::Up(4)));
        assert_eq!(circuit_rate(96_000.0), (192_000.0, Ratio::Up(2)));
        assert_eq!(circuit_rate(192_000.0), (192_000.0, Ratio::Up(1)));
        assert_eq!(circuit_rate(768_000.0), (192_000.0, Ratio::Down(4)));
        for rate in [44_100.0, 96_000.0, 192_000.0, 384_000.0, 768_000.0] {
            for f in [100.0, 1000.0, 15_000.0] {
                let (peak, _) = tone_gain(rate, f);
                assert!((peak - 1.0).abs() < 2e-3, "{rate} {f} {peak}");
            }
        }
    }

    #[test]
    fn fixed_tiers_keep_the_output_family_and_rate() {
        use CircuitSolverRate::{High, Highest, Standard};

        assert_eq!(
            selected_rate(48_000.0, Standard).unwrap(),
            circuit_rate(48_000.0)
        );
        assert_eq!(
            selected_rate(44_100.0, High).unwrap(),
            (352_800.0, Ratio::Up(8))
        );
        assert_eq!(
            selected_rate(192_000.0, High).unwrap(),
            (384_000.0, Ratio::Up(2))
        );
        assert_eq!(
            selected_rate(768_000.0, High).unwrap(),
            (384_000.0, Ratio::Down(2))
        );
        assert_eq!(
            selected_rate(705_600.0, Highest).unwrap(),
            (705_600.0, Ratio::Up(1))
        );
        assert!(selected_rate(88_000.0, High).is_err());
    }

    #[test]
    fn auto_starts_at_standard_and_reduces_only_the_qualified_output_rates() {
        use CircuitSolverRate::{Auto, Reduced, Standard};

        for (native, solver) in [(44_100.0, 88_200.0), (48_000.0, 96_000.0)] {
            for (output, ratio) in [
                (native, Ratio::Up(2)),
                (native * 2.0, Ratio::Up(1)),
                (native * 4.0, Ratio::Down(2)),
                (native * 8.0, Ratio::Down(4)),
                (native * 16.0, Ratio::Down(8)),
            ] {
                assert_eq!(selected_rate(output, Auto), selected_rate(output, Standard));
                assert_eq!(selected_rate(output, Reduced).unwrap(), (solver, ratio));
                assert_eq!(
                    selected_rate(output, CircuitSolverRate::Low).unwrap(),
                    (solver, ratio)
                );
            }
            let other_dac = native * 3.0;
            assert_eq!(
                selected_rate(other_dac, Reduced),
                selected_rate(other_dac, Standard)
            );
            assert!(selected_rate(other_dac, CircuitSolverRate::Low).is_err());
        }
    }
}
