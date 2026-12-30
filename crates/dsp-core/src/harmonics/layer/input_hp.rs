//! The sub-sonic high-pass at a fitted device's input
//! ([`audivane_protocol::HarmonicsInputHighPass`]): the coupling capacitors,
//! DC servo or transformer low corner of the circuit an Approximation stands
//! for, measured from that circuit when it is fitted.
//!
//! # Sections
//!
//! Each corner `f_c` is one first-order section `s / (s + 2π f_c)` by the
//! bilinear transform, prewarped so the corner stays at `f_c` at every rate:
//!
//! ```text
//! K = tan(π f_c / f_s),   b0 = 1 / (1 + K),   p = (1 − K) / (1 + K),
//! y[n] = b0 (x[n] − x[n−1]) + p y[n−1].
//! ```
//!
//! The zero sits exactly at `z = 1` (the input difference), so DC is blocked
//! exactly whatever the rounding, and the gain is exactly 1 at Nyquist. With
//! corners at most 50 Hz the section is within 0.01 dB of unity from 1 kHz
//! up at every supported rate. The state per channel and section is the last
//! input and output; outputs below 2^-100 are flushed to 0 sample by sample,
//! so a tail decaying in silence never reaches subnormals (whatever the block
//! length). Non-finite input samples count as 0, as the layers read them.
//! Allocation-free and lock-free on the audio thread.
//!
//! **Start.** A new or reset high-pass starts at rest (every state 0), as
//! its circuit's coupling capacitors do: held DC at the input passes at
//! first and decays at the corners, and an impulse into a fresh stage reads
//! as the impulse response. A live rebuild carries the playing filter's
//! state over, channel by channel, wherever either chain runs its Harmonics
//! (whole, per channel or as overlap jobs; [`InputHighPass::inherit_channel`]),
//! so held DC the playing stage has settled stays settled. A lane still out
//! after a deadline miss contributes its state from before dispatch. The
//! handover pairs by device ID, loaded system and fit circuit. A preset
//! switch starts at rest, as the circuits do. It carries only between
//! the same number of sections, each
//! corner within [`CARRY_RATIO`] of the playing one at the same rate (a
//! refit of the same circuit): the state is then the playing filter's own,
//! and what it decays from under the new corners differs by at most that
//! ratio. Any other change starts at rest, so rejected bass is never taken
//! for DC. A device with no playing filter starts at rest too, and the
//! rebuild crossfades into it as into every other filter and circuit.
//!
//! # Bound
//!
//! A linear filter's peak gain for inputs within `±R` is `R ‖h‖₁`. One
//! section's impulse response is `b0` and then `−b0 (1 − p) p^(n−1)`, so
//! `‖h‖₁ = 2 b0` (just under 2: a sub-sonic square within `±1` reaches
//! `±2` after it). For a cascade the norm is computed on the realised
//! response: `h[n]` for `n >= 1` is a sum of `m` decaying exponentials (one
//! per section), which changes sign at most `m − 1` times, and the response
//! sums to `H(1) = 0`. Once `m − 1` sign changes have been seen the rest of
//! the response keeps one sign and sums to minus what came before, so
//! `‖h‖₁ = Σ_{n<N} |h[n]| + |Σ_{n<N} h[n]|` exactly. Until then the tail is
//! bounded by superposition: past sample `N` the cascade's output is each
//! section's free response (`|−b0 x₁ + p y₁| / (1 − p)` in norm, from its
//! state) through the sections after it (`2 b0` each). Whichever ends the
//! sum first is taken, with `1e-9` relative added for rounding.

use audivane_protocol::HarmonicsInputHighPass;

/// Outputs below this (2^-100) are flushed to 0.
const FLUSH_BELOW: f64 = crate::FLUSH_BELOW_2_POW_MINUS_100;

/// The most a corner may move (as a ratio) for a rebuild to carry the
/// playing filter's state (module docs, "Start").
const CARRY_RATIO: f64 = 1.01;

/// One first-order section's coefficients.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Section {
    b0: f64,
    p: f64,
}

impl Section {
    fn new(corner_hz: f64, rate: f64) -> Self {
        let k = (std::f64::consts::PI * corner_hz / rate).tan();
        Self {
            b0: 1.0 / (1.0 + k),
            p: (1.0 - k) / (1.0 + k),
        }
    }

    /// One sample through the section with its state `(x₁, y₁)`.
    #[inline(always)]
    fn tick(&self, st: &mut [f64; 2], x: f64) -> f64 {
        let y = self.b0 * (x - st[0]) + self.p * st[1];
        let y = if y.abs() < FLUSH_BELOW { 0.0 } else { y };
        *st = [x, y];
        y
    }
}

/// The input high-pass with its per-channel state (module docs).
#[derive(Clone, Debug)]
pub(crate) struct InputHighPass {
    sections: Vec<Section>,
    /// The corners, Hz, and the rate (what a rebuild compares).
    corners: Vec<f64>,
    rate: f64,
    channels: usize,
    /// `(x₁, y₁)` per channel and section, channel-major.
    state: Vec<[f64; 2]>,
    /// Certified L1 norm of the impulse response (module docs, "Bound").
    l1: f64,
    /// The loaded system and device it filters: a rebuild pairs filters by
    /// it (module docs, "Start").
    owner: Box<str>,
}

impl InputHighPass {
    /// The cascade of `config` at `rate` on `channels` (`None` without a
    /// corner: nothing to filter). Off the audio thread.
    pub(crate) fn new(
        config: &HarmonicsInputHighPass,
        rate: f64,
        channels: usize,
    ) -> Result<Option<Self>, String> {
        config.validate()?;
        if config.corners_hz.is_empty() {
            return Ok(None);
        }
        if !(rate.is_finite() && rate > 0.0) {
            return Err("input high-pass needs a positive rate".into());
        }
        if let Some(&hz) = config.corners_hz.iter().find(|&&hz| hz >= 0.25 * rate) {
            return Err(format!(
                "input high-pass corner {hz} Hz is too high for {rate} Hz"
            ));
        }
        let sections: Vec<Section> = config
            .corners_hz
            .iter()
            .map(|&hz| Section::new(hz, rate))
            .collect();
        let l1 = certify_l1(&sections);
        if !(l1.is_finite() && l1 > 0.0) {
            return Err(format!("input high-pass could not be bounded (L1 {l1})"));
        }
        Ok(Some(Self {
            state: vec![[0.0; 2]; channels * sections.len()],
            sections,
            corners: config.corners_hz.clone(),
            rate,
            channels,
            l1,
            owner: Box::default(),
        }))
    }

    pub(crate) fn filter_decay_s(&self) -> f64 {
        self.sections
            .iter()
            .map(|section| -1.0 / (self.rate * section.p.abs().ln()))
            .sum()
    }

    /// The same filter, on device `device` of the loaded system `system`
    /// (`None`: a graph not loaded from one).
    pub(crate) fn owned_by(mut self, system: Option<&str>, device: &str) -> Self {
        self.owner = format!("{}\u{1f}{device}", system.unwrap_or_default()).into();
        self
    }

    /// The system and device it filters ([`Self::owned_by`]).
    pub(crate) fn owner(&self) -> &str {
        &self.owner
    }

    /// Its certified peak gain for inputs within `±1` (the L1 norm).
    pub(crate) fn l1(&self) -> f64 {
        self.l1
    }

    /// Every channel in place. Real-time safe.
    #[inline]
    pub(crate) fn process(&mut self, chans: &mut [&mut [f64]]) {
        let n = self.sections.len();
        for (c, chan) in chans.iter_mut().enumerate().take(self.channels) {
            let Some(states) = self.state.get_mut(c * n..(c + 1) * n) else {
                continue;
            };
            for v in chan.iter_mut() {
                if !v.is_finite() {
                    *v = 0.0;
                }
            }
            for (section, st) in self.sections.iter().zip(states) {
                let mut s = *st;
                for v in chan.iter_mut() {
                    *v = section.tick(&mut s, *v);
                }
                *st = s;
            }
        }
    }

    /// Channel `c` continues from channel `from_c` of `from`, the playing
    /// filter of the same owner, when it filters nearly the same way (module
    /// docs, "Start"); else it stays as it is. Returns whether it carried.
    /// Real-time safe (a copy into this one's own state).
    pub(crate) fn inherit_channel(&mut self, c: usize, from: &Self, from_c: usize) -> bool {
        let n = self.sections.len();
        let near = self.rate == from.rate
            && n == from.sections.len()
            && self
                .corners
                .iter()
                .zip(&from.corners)
                .all(|(&a, &b)| a.max(b) <= CARRY_RATIO * a.min(b));
        let (Some(dst), Some(src)) = (
            self.state.get_mut(c * n..(c + 1) * n),
            from.state.get(from_c * n..(from_c + 1) * n),
        ) else {
            return false;
        };
        if near {
            dst.copy_from_slice(src);
        }
        near
    }

    /// Refresh the saved state of this same mono filter before dispatch.
    pub(crate) fn copy_mono_state_from(&mut self, from: &Self) {
        debug_assert_eq!(self.channels, 1);
        debug_assert_eq!(from.channels, 1);
        self.state.copy_from_slice(&from.state);
    }

    pub(crate) fn reset(&mut self) {
        self.state.fill([0.0; 2]);
    }

    /// One single-channel high-pass per channel, from this one's state.
    pub(crate) fn split_channels(&self) -> Vec<InputHighPass> {
        let n = self.sections.len();
        (0..self.channels)
            .map(|c| InputHighPass {
                sections: self.sections.clone(),
                corners: self.corners.clone(),
                rate: self.rate,
                channels: 1,
                state: self.state[c * n..(c + 1) * n].to_vec(),
                l1: self.l1,
                owner: self.owner.clone(),
            })
            .collect()
    }
}

/// The certified L1 norm of a cascade's impulse response (module docs,
/// "Bound").
fn certify_l1(sections: &[Section]) -> f64 {
    const CHECK_EVERY: usize = 4096;
    const MAX_SAMPLES: usize = 1 << 28;
    let m = sections.len();
    let mut st = vec![[0.0; 2]; m];
    let (mut sum_abs, mut sum) = (0.0f64, 0.0f64);
    let (mut changes, mut last_sign) = (0usize, 0.0f64);
    for n in 0..MAX_SAMPLES {
        let mut y = if n == 0 { 1.0 } else { 0.0 };
        for (section, s) in sections.iter().zip(st.iter_mut()) {
            y = section.tick(s, y);
        }
        sum_abs += y.abs();
        sum += y;
        if n >= 1 && y != 0.0 {
            let sign = y.signum();
            if last_sign != 0.0 && sign != last_sign {
                changes += 1;
            }
            last_sign = sign;
            if changes + 1 >= m {
                // The rest keeps this sign and sums to `−sum`.
                return (sum_abs + sum.abs()) * (1.0 + 1e-9);
            }
        }
        if n % CHECK_EVERY == CHECK_EVERY - 1 {
            let tail = tail_bound(sections, &st);
            if tail <= 1e-9 * sum_abs {
                return (sum_abs + tail) * (1.0 + 1e-9);
            }
        }
    }
    (sum_abs + tail_bound(sections, &st)) * (1.0 + 1e-9)
}

/// What the cascade can still put out from the states `st` with no more
/// input, in L1 (module docs, "Bound").
fn tail_bound(sections: &[Section], st: &[[f64; 2]]) -> f64 {
    let mut tail = 0.0;
    for (i, (section, s)) in sections.iter().zip(st).enumerate() {
        let free = (-section.b0 * s[0] + section.p * s[1]).abs() / (1.0 - section.p);
        let after: f64 = sections[i + 1..].iter().map(|s| 2.0 * s.b0).product();
        tail += free * after;
    }
    tail
}

#[cfg(test)]
mod tests;
