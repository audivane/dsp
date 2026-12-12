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
const FLUSH_BELOW: f64 = 7.888_609_052_210_118e-31;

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
mod tests {
    use super::*;
    use crate::Complex64;
    use std::f64::consts::TAU;

    fn hp(corners: &[f64], rate: f64, channels: usize) -> InputHighPass {
        InputHighPass::new(
            &HarmonicsInputHighPass {
                corners_hz: corners.to_vec(),
            },
            rate,
            channels,
        )
        .unwrap()
        .unwrap()
    }

    fn response(h: &InputHighPass, f: f64, rate: f64) -> Complex64 {
        let zi = Complex64::from_polar(1.0, -TAU * f / rate);
        h.sections
            .iter()
            .map(|s| s.b0 * (1.0 - zi) / (1.0 - s.p * zi))
            .product()
    }

    /// The L1 norm by brute force: the impulse response summed far past
    /// its decay.
    fn brute_l1(h: &InputHighPass, rate: f64, corner: f64) -> f64 {
        let mut st = vec![[0.0; 2]; h.sections.len()];
        let n = (40.0 * rate / (TAU * corner)) as usize;
        (0..n)
            .map(|i| {
                let mut y = if i == 0 { 1.0 } else { 0.0 };
                for (s, st) in h.sections.iter().zip(st.iter_mut()) {
                    y = s.tick(st, y);
                }
                y.abs()
            })
            .sum()
    }

    #[test]
    fn corners_hold_at_every_rate_and_dc_is_blocked() {
        for rate in [44_100.0, 48_000.0, 96_000.0, 192_000.0, 384_000.0] {
            for corner in [0.01, 0.05, 1.7, 20.0, 50.0] {
                let h = hp(&[corner], rate, 1);
                let at = 20.0 * response(&h, corner, rate).norm().log10();
                assert!((at + 3.0103).abs() < 1e-3, "{rate} {corner}: {at}");
                let mid = 20.0 * response(&h, 1_000.0, rate).norm().log10();
                assert!(mid.abs() < 0.011, "{rate} {corner}: {mid}");
            }
            // A held input settles to exactly 0 through two sections.
            let mut h = hp(&[3.0, 1.0], rate, 2);
            let mut l = vec![0.25; rate as usize * 12];
            let mut r = vec![-0.5; rate as usize * 12];
            l[0] = 0.0;
            r[0] = 0.0;
            for (a, b) in l.chunks_mut(256).zip(r.chunks_mut(256)) {
                h.process(&mut [a, b]);
            }
            assert!(
                l.last().unwrap().abs() < 1e-12,
                "{rate}: {}",
                l.last().unwrap()
            );
            assert!(
                r.last().unwrap().abs() < 1e-12,
                "{rate}: {}",
                r.last().unwrap()
            );
        }
    }

    #[test]
    fn the_bound_is_the_norm() {
        for rate in [44_100.0, 384_000.0] {
            for corners in [
                vec![2.0],
                vec![2.0, 2.0],
                vec![0.7, 3.0],
                vec![1.0, 1.5, 6.0],
                vec![4.0, 4.0, 4.0, 4.0],
            ] {
                let h = hp(&corners, rate, 1);
                let lowest = corners.iter().copied().fold(f64::INFINITY, f64::min);
                let brute = brute_l1(&h, rate, lowest);
                assert!(
                    h.l1() >= brute && h.l1() <= brute * (1.0 + 1e-6),
                    "{rate} {corners:?}: {} vs {brute}",
                    h.l1()
                );
            }
            // One section: exactly `2 b0`.
            let h = hp(&[5.0], rate, 1);
            assert!((h.l1() / (2.0 * h.sections[0].b0) - 1.0).abs() < 1e-8);
        }
        // Two coincident corners: about 2.27 (+7.1 dB), well under the
        // product of the sections' norms (4).
        let h = hp(&[1.0, 1.0], 48_000.0, 1);
        assert!((h.l1() - 2.2707).abs() < 1e-3, "{}", h.l1());
    }

    #[test]
    fn silence_flushes_and_channels_split() {
        let mut h = hp(&[1.0], 48_000.0, 2);
        let mut l = vec![1.0; 4800];
        let mut r = vec![-1.0; 4800];
        h.process(&mut [&mut l, &mut r]);
        let split = h.split_channels();
        assert_eq!(split.len(), 2);
        assert_eq!(split[0].state[0], h.state[0]);
        assert_eq!(split[1].state[0], h.state[1]);
        // Silence decays to exactly 0 (never subnormal) in one long block.
        let mut tail = vec![0.0; 48_000 * 60];
        let mut other = vec![0.0; 1];
        h.process(&mut [&mut tail, &mut other]);
        assert!(tail.iter().all(|v| *v == 0.0 || v.abs() >= FLUSH_BELOW));
        assert_eq!(*tail.last().unwrap(), 0.0);
        h.reset();
        assert!(h.state.iter().all(|s| *s == [0.0; 2]));
    }

    #[test]
    fn a_fresh_high_pass_starts_at_rest() {
        // An impulse into a fresh stage reads as the impulse response (the
        // live analyser's quiet probe), split or not.
        let corners = [1.7, 0.5];
        let mut h = hp(&corners, 48_000.0, 2);
        let mut l = vec![0.0; 64];
        l[0] = 1.0;
        let mut r = l.clone();
        h.split_channels()[1].process(&mut [&mut r]);
        h.process(&mut [&mut l]);
        let b0: f64 = corners
            .iter()
            .map(|&hz| Section::new(hz, 48_000.0).b0)
            .product();
        assert_eq!(l[0], b0);
        assert_eq!(l, r);
        // After a reset, held DC passes at first and decays at the
        // corners; a non-finite sample reads as 0.
        h.reset();
        let mut dc = vec![0.3; 48_000 * 4];
        h.process(&mut [&mut dc]);
        assert!((dc[0] - 0.3 * b0).abs() < 1e-12);
        assert!(
            dc.last().unwrap().abs() < 1e-3 * 0.3,
            "{}",
            dc.last().unwrap()
        );
        h.reset();
        let mut l = vec![0.5, f64::NAN, 0.5, 0.5];
        h.process(&mut [&mut l]);
        assert!(l.iter().all(|v| v.is_finite()));
        assert_eq!(l[0], 0.5 * b0);
        assert!(l[1] < 0.0, "{l:?}");
    }

    #[test]
    fn a_handover_continues_the_playing_filter() {
        // Ten seconds of a held offset with music on top, then 100 ms more.
        const N: usize = 480_000;
        let left = |i: usize| 0.1 + 0.3 * (TAU * 997.0 * i as f64 / 48_000.0).sin();
        let history = || -> (Vec<f64>, Vec<f64>) { ((0..N).map(left).collect(), vec![-0.2; N]) };
        let next =
            || -> (Vec<f64>, Vec<f64>) { ((N..N + 4_800).map(left).collect(), vec![-0.2; 4_800]) };
        let mut playing = hp(&[0.6356], 48_000.0, 2).owned_by(Some("system"), "amp");
        let (mut l, mut r) = history();
        playing.process(&mut [&mut l, &mut r]);
        for corners in [vec![0.6356], vec![0.6356 + 0.001]] {
            let mut handed = hp(&corners, 48_000.0, 2).owned_by(Some("system"), "amp");
            // Channel by channel, crossed over: a split stage's channel is
            // its own channel 0.
            assert!(handed.inherit_channel(0, &playing, 1));
            assert!(handed.inherit_channel(1, &playing, 0));
            assert_eq!(handed.owner(), playing.owner());
            assert_eq!(handed.split_channels()[1].owner(), playing.owner());
            let (mut got_r, mut got_l) = next();
            handed.process(&mut [&mut got_l, &mut got_r]);
            // As if the new corners had always played: the offset stays
            // held back, and the music goes on.
            let mut always = hp(&corners, 48_000.0, 2);
            let (mut l, mut r) = history();
            always.process(&mut [&mut l, &mut r]);
            let (mut want_l, mut want_r) = next();
            always.process(&mut [&mut want_l, &mut want_r]);
            let worst = got_l
                .iter()
                .zip(&want_r)
                .chain(got_r.iter().zip(&want_l))
                .fold(0.0_f64, |m, (g, w)| m.max((g - w).abs()));
            assert!(worst < 1e-4, "{corners:?}: {worst}");
        }
        assert_ne!(
            playing.owner(),
            hp(&[0.6356], 48_000.0, 2)
                .owned_by(Some("other"), "amp")
                .owner()
        );
        // Another rate or number of sections, or a corner further away,
        // starts at rest.
        for (corners, rate) in [
            (vec![0.6356], 96_000.0),
            (vec![0.6356, 3.0], 48_000.0),
            (vec![0.6356 * 1.02], 48_000.0),
        ] {
            let mut other = hp(&corners, rate, 2);
            assert!(!other.inherit_channel(0, &playing, 0));
            assert!(other.state.iter().all(|s| *s == [0.0; 2]));
        }
    }

    /// A large corner change starts at rest: what the playing filter held
    /// back of a bass tone is not DC (review: 5 Hz to 0.01 Hz on a 20 Hz
    /// tone left a 0.16 FS mean).
    #[test]
    fn rejected_bass_never_becomes_dc() {
        let tone = |i: usize| 0.8 * (TAU * 20.0 * i as f64 / 48_000.0).sin();
        let mut playing = hp(&[5.0], 48_000.0, 1);
        let mut x: Vec<f64> = (0..480_000).map(tone).collect();
        playing.process(&mut [&mut x]);
        let mut next = hp(&[0.01], 48_000.0, 1);
        assert!(!next.inherit_channel(0, &playing, 0));
        let mut y: Vec<f64> = (480_000..480_000 + 2_400).map(tone).collect();
        next.process(&mut [&mut y]);
        let mean = y.iter().sum::<f64>() / y.len() as f64;
        assert!(mean.abs() < 1e-3, "{mean}");
    }

    #[test]
    fn empty_is_none_and_bad_corners_fail() {
        let none = HarmonicsInputHighPass {
            corners_hz: Vec::new(),
        };
        assert!(InputHighPass::new(&none, 48_000.0, 2).unwrap().is_none());
        for bad in [vec![0.0], vec![f64::NAN], vec![60.0], vec![1.0; 5]] {
            let config = HarmonicsInputHighPass { corners_hz: bad };
            assert!(InputHighPass::new(&config, 48_000.0, 2).is_err());
        }
    }
}
