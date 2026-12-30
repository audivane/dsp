//! The stem remix on the audio thread: an exact `f32` delay of the source
//! and the per-stem processing's delta added to it.
//!
//! The stage outputs `delay_D(x) + w · Σ_k (P_k(s_k) − s_k)`, where `s_k`
//! are the separated stems aligned with the delayed source, `P_k` stem
//! `k`'s `StemStrip` and `w` the wet weight (0 while the stems are
//! missing or warming up). A strip runs its sections in order: stereo
//! ([`StereoSection`]: the chain crossfeed's kernel for crossfeed and
//! width, then a balance), EQ (up to [`MAX_STEM_BANDS`] biquads), dynamics
//! ([`DynSection`]: a linked peak compressor) and last the stem gain `g_k`
//! (0 when muted). The delta is summed in `f64` and added once, so the
//! output is rounded to `f32` once, and only when the mix is not neutral.
//!
//! **Residual and fallback.** The residual `r = delay_D(x) − Σ s_k` has a
//! gain `g_r` of its own (gain and mute only), adding `(g_r − 1) · r` to
//! the delta; muted, the output at full wet is `Σ P_k(s_k)`, just the
//! stems. While the wet weight is below 1 the source either plays
//! (`dry`) or fades with it (`silence`: the source is weighted by a floor
//! that ramps between 1 and 0 over [`MIX_RAMP_MS`]), so with silence the
//! output is `w · (delay_D(x) + Δ)` and muted material never returns on
//! a miss.
//!
//! **Why the delta form.** With the residual `r = delay_D(x) − Σ s_k`,
//! the explicit remix `r + Σ P_k(s_k)` is the same signal, for nonlinear
//! `P_k` too. The delta form costs nothing extra and keeps three
//! properties the explicit one loses: a neutral stem is skipped (idle
//! stems cost nothing), neutral output is the delayed input bit for bit,
//! and a miss fades only the delta while the source keeps playing.
//!
//! **Exact neutral.** A stem at exactly unity gain with no section (and no
//! crossfade) is skipped. With every stem skipped, the output is the
//! delayed input bit for bit, whatever `w` is.
//!
//! **Edits** apply immediately on the aligned stems: gains ramp linearly
//! over [`MIX_RAMP_MS`] and land exactly on the target (so a stem returned
//! to 0 dB is skipped again); a change to the sections runs the old and
//! new copies side by side and crossfades their outputs over
//! [`MIX_RAMP_MS`] (the new copy starts from the old one's state).
//! Coefficients are designed off the audio thread ([`MixTarget::design`]).
//!
//! **State.** Filter history goes stale while the wet weight sits at 0 and
//! is cleared before the stems play again. A compressor's gain reduction
//! instead holds over such a gap (no samples, no update) and starts from
//! none only at [`StemMixer::reset`] (a new epoch of stems).
//!
//! Nothing here allocates after construction.

use crate::eq::biquad::Coeffs;
use crate::stereo::crossfeed::{Crossfeed, Kernel};
use audivane_protocol::ipc::{STEMS_EQ_MAX_BANDS, StemControl, StemDynamics, StemStereo};
use audivane_protocol::{Band, CrossfeedConfig, StereoWidthShape};

/// Most stems a model plays.
pub const MAX_STEMS: usize = 6;
/// Most stereo slots in a worker output record: the stems now; later
/// stages may add their own (a stem rendered on the worker).
pub const MAX_SLOTS: usize = MAX_STEMS;
/// Most EQ sections per stem.
pub const MAX_STEM_BANDS: usize = STEMS_EQ_MAX_BANDS;
/// Gain ramp and section crossfade length.
pub const MIX_RAMP_MS: f64 = 20.0;
/// Channels the stage runs (the models are stereo).
pub const STEM_CHANNELS: usize = 2;

/// Frames for `ms` at `rate`, at least 1.
pub fn ms_frames(ms: f64, rate: f64) -> u32 {
    ((ms * rate / 1000.0).round() as u32).max(1)
}

/// A stem's stereo section: the chain crossfeed's kernel (crossfeed, then
/// width) and a constant-power balance. Designed off the audio thread.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StereoSection {
    kernel: Kernel,
    /// The kernel changes the signal.
    kernel_on: bool,
    /// Left and right gains of the balance.
    pan: [f64; STEM_CHANNELS],
}

impl StereoSection {
    /// The section for `st` at `rate` (`None`: neutral, or parameters the
    /// control plane would have refused).
    pub fn design(st: &StemStereo, rate: f64) -> Option<StereoSection> {
        if st.is_neutral() || !st.pan.is_finite() {
            return None;
        }
        let config = CrossfeedConfig {
            enabled: true,
            mode: st.crossfeed.mode(),
            width: st.width,
            // The shape does nothing at width 1: one design for both.
            width_shape: if st.width == 1.0 {
                StereoWidthShape::Flat
            } else {
                st.width_shape
            },
            width_corner_hz: st.width_corner_hz,
            ..CrossfeedConfig::default()
        };
        let kernel = Crossfeed::try_new(&config, rate, STEM_CHANNELS)
            .ok()?
            .kernel()?;
        let p = st.pan.clamp(-1.0, 1.0);
        let pan = if p == 0.0 {
            [1.0, 1.0]
        } else if p == 1.0 {
            [0.0, std::f64::consts::SQRT_2]
        } else if p == -1.0 {
            [std::f64::consts::SQRT_2, 0.0]
        } else {
            let a = std::f64::consts::FRAC_PI_4 * (1.0 + p);
            [
                std::f64::consts::SQRT_2 * a.cos(),
                std::f64::consts::SQRT_2 * a.sin(),
            ]
        };
        Some(StereoSection {
            kernel,
            kernel_on: !kernel.is_identity(),
            pan,
        })
    }

    /// Left and right balance gains.
    pub fn pan_gains(&self) -> [f64; STEM_CHANNELS] {
        self.pan
    }

    /// Same design (the filter state aside).
    fn same(&self, o: &StereoSection) -> bool {
        self.kernel.same_design(&o.kernel) && self.pan == o.pan
    }

    #[inline]
    fn run(&mut self, x: [f64; STEM_CHANNELS]) -> [f64; STEM_CHANNELS] {
        let (mut l, mut r) = if self.kernel_on {
            self.kernel.frame(x[0], x[1])
        } else {
            (x[0], x[1])
        };
        if self.pan != [1.0, 1.0] {
            l *= self.pan[0];
            r *= self.pan[1];
        }
        [l, r]
    }

    fn clear(&mut self) {
        self.kernel.reset();
    }
}

/// Gain reduction below this, dB, is none (a release ends).
const GR_FLOOR_DB: f64 = 1e-6;
/// `20 · log10(2)`: dB per octave of level.
const DB_PER_LOG2: f64 = 6.020_599_913_279_624;

/// A stem's compressor: a stereo-linked peak detector, a soft-knee gain
/// computer and attack and release on the gain reduction (in dB), then the
/// makeup gain. No lookahead, so it adds no latency. Designed off the
/// audio thread; the state is the gain reduction.
///
/// Per frame, with `p = max(|L|, |R|)` and `x = 20 · log10(p)`, the static
/// curve asks for `GR(x)`: 0 below `T − W/2`, `s · (x − T + W/2)² / (2W)`
/// in the knee and `s · (x − T)` above it (`s = 1 − 1/ratio`). The
/// reduction follows it with `exp(−1 / (t · rate))` per frame (`t` the
/// attack while it rises, the release while it falls). The output is
/// `makeup · 10^(−GR/20)` times the input. Below the knee with no reduction
/// left, no logarithm or exponential runs.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DynSection {
    threshold_db: f64,
    knee_db: f64,
    /// `1 − 1/ratio`.
    slope: f64,
    /// Linear level where the knee starts (no reduction at or below it).
    knee_start: f64,
    attack: f64,
    release: f64,
    makeup: f64,
    /// Gain reduction, dB (0 or more).
    gr: f64,
    /// The largest `gr` since [`Self::take_peak`].
    peak: f64,
}

impl DynSection {
    /// The section for `d` at `rate` (`None`: neutral, or parameters the
    /// control plane would have refused).
    pub fn design(d: &StemDynamics, rate: f64) -> Option<DynSection> {
        let finite = [
            d.threshold_db,
            d.ratio,
            d.attack_ms,
            d.release_ms,
            d.knee_db,
            d.makeup_db,
        ]
        .iter()
        .all(|v| v.is_finite());
        if d.is_neutral() || !finite || d.ratio < 1.0 || rate <= 0.0 {
            return None;
        }
        let coef = |ms: f64| (-1000.0 / (ms.max(0.01) * rate)).exp();
        let knee = d.knee_db.max(0.0);
        Some(DynSection {
            threshold_db: d.threshold_db,
            knee_db: knee,
            slope: 1.0 - 1.0 / d.ratio,
            knee_start: 10f64.powf((d.threshold_db - knee / 2.0) / 20.0),
            attack: coef(d.attack_ms),
            release: coef(d.release_ms),
            makeup: if d.makeup_db == 0.0 {
                1.0
            } else {
                10f64.powf(d.makeup_db / 20.0)
            },
            gr: 0.0,
            peak: 0.0,
        })
    }

    /// The static curve: the reduction asked for at a level of `x` dB.
    pub fn curve_db(&self, x: f64) -> f64 {
        let over = x - self.threshold_db;
        let w = self.knee_db;
        if 2.0 * over <= -w {
            0.0
        } else if 2.0 * over < w {
            let k = over + w / 2.0;
            self.slope * k * k / (2.0 * w)
        } else {
            self.slope * over
        }
    }

    /// The gain reduction now, dB.
    pub fn gain_reduction_db(&self) -> f64 {
        self.gr
    }

    /// The largest gain reduction since the last call, dB.
    pub fn take_peak(&mut self) -> f64 {
        std::mem::take(&mut self.peak)
    }

    /// Same design (the state aside).
    fn same(&self, o: &DynSection) -> bool {
        self.threshold_db == o.threshold_db
            && self.knee_db == o.knee_db
            && self.slope == o.slope
            && self.attack == o.attack
            && self.release == o.release
            && self.makeup == o.makeup
    }

    #[inline]
    fn run(&mut self, x: [f64; STEM_CHANNELS]) -> [f64; STEM_CHANNELS] {
        let p = x[0].abs().max(x[1].abs());
        let want = if p > self.knee_start {
            self.curve_db(DB_PER_LOG2 * p.log2())
        } else {
            0.0
        };
        if want != 0.0 || self.gr != 0.0 {
            let c = if want > self.gr {
                self.attack
            } else {
                self.release
            };
            let gr = want + c * (self.gr - want);
            self.gr = if gr < GR_FLOOR_DB { 0.0 } else { gr };
            if self.gr > self.peak {
                self.peak = self.gr;
            }
        }
        let g = if self.gr == 0.0 {
            self.makeup
        } else {
            self.makeup * (-self.gr / DB_PER_LOG2).exp2()
        };
        [x[0] * g, x[1] * g]
    }

    fn reset(&mut self) {
        self.gr = 0.0;
    }
}

/// One stem's mix, designed off the audio thread.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StemTarget {
    /// Linear gain (0 when muted).
    pub gain: f64,
    /// Width, pan and crossfeed (`None`: unchanged).
    pub stereo: Option<StereoSection>,
    pub bands: [Coeffs; MAX_STEM_BANDS],
    /// Sections in use (`bands[..n_bands]`).
    pub n_bands: usize,
    /// The compressor (`None`: none).
    pub dynamics: Option<DynSection>,
}

impl StemTarget {
    pub const NEUTRAL: StemTarget = StemTarget {
        gain: 1.0,
        stereo: None,
        bands: [Coeffs::IDENTITY; MAX_STEM_BANDS],
        n_bands: 0,
        dynamics: None,
    };

    /// The target for `control` at `rate`. Gain and band gains are taken as
    /// given (the control plane validates their ranges); disabled and
    /// degenerate bands are left out, as are bands past
    /// [`MAX_STEM_BANDS`].
    pub fn from_control(control: &StemControl, rate: f64) -> StemTarget {
        let gain = if control.muted {
            0.0
        } else if control.gain_db == 0.0 {
            1.0
        } else {
            10f64.powf(control.gain_db / 20.0)
        };
        let mut t = StemTarget {
            gain,
            stereo: control
                .stereo
                .as_ref()
                .and_then(|st| StereoSection::design(st, rate)),
            dynamics: control
                .dynamics
                .as_ref()
                .and_then(|d| DynSection::design(d, rate)),
            ..StemTarget::NEUTRAL
        };
        for band in control.eq.iter().filter(|b| b.enabled) {
            if t.n_bands == MAX_STEM_BANDS {
                break;
            }
            let c = Coeffs::design(band, rate);
            if c != Coeffs::IDENTITY {
                t.bands[t.n_bands] = c;
                t.n_bands += 1;
            }
        }
        t
    }

    /// Same filter sections (the gain and filter state aside).
    fn same_sections(&self, other: &StemTarget) -> bool {
        let same_stereo = match (&self.stereo, &other.stereo) {
            (None, None) => true,
            (Some(a), Some(b)) => a.same(b),
            _ => false,
        };
        let same_dynamics = match (&self.dynamics, &other.dynamics) {
            (None, None) => true,
            (Some(a), Some(b)) => a.same(b),
            _ => false,
        };
        same_stereo
            && same_dynamics
            && self.n_bands == other.n_bands
            && self.bands[..self.n_bands] == other.bands[..other.n_bands]
    }
}

/// The whole mix, in the model's stem order.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MixTarget {
    pub stems: [StemTarget; MAX_STEMS],
    /// The residual's linear gain (0 when muted).
    pub residual_gain: f64,
    /// Missing stems play silence instead of the source.
    pub silent_fallback: bool,
}

impl Default for MixTarget {
    fn default() -> Self {
        Self::NEUTRAL
    }
}

impl MixTarget {
    pub const NEUTRAL: MixTarget = MixTarget {
        stems: [StemTarget::NEUTRAL; MAX_STEMS],
        residual_gain: 1.0,
        silent_fallback: false,
    };

    /// Design the mix at `rate`: `controls[k]` is stem `k`'s control (`None`:
    /// neutral).
    pub fn design(controls: &[Option<&StemControl>], rate: f64) -> MixTarget {
        let mut m = MixTarget::NEUTRAL;
        for (slot, c) in m.stems.iter_mut().zip(controls) {
            if let Some(c) = c {
                *slot = StemTarget::from_control(c, rate);
            }
        }
        m
    }

    /// The residual's control (gain and mute; other fields are not used)
    /// and the fallback.
    pub fn with_residual(mut self, residual: Option<&StemControl>, silent_fallback: bool) -> Self {
        self.residual_gain = residual.map_or(1.0, |c| {
            if c.muted {
                0.0
            } else if c.gain_db == 0.0 {
                1.0
            } else {
                10f64.powf(c.gain_db / 20.0)
            }
        });
        self.silent_fallback = silent_fallback;
        self
    }

    /// Bands of a band list that the designer keeps (for checks).
    pub fn kept_bands(bands: &[Band], rate: f64) -> usize {
        bands
            .iter()
            .filter(|b| b.enabled && Coeffs::design(b, rate) != Coeffs::IDENTITY)
            .count()
            .min(MAX_STEM_BANDS)
    }
}

/// A linear ramp that lands exactly on its target.
#[derive(Clone, Copy, Debug)]
pub struct Ramp {
    cur: f64,
    target: f64,
    step: f64,
    left: u32,
}

impl Ramp {
    pub const fn at(v: f64) -> Ramp {
        Ramp {
            cur: v,
            target: v,
            step: 0.0,
            left: 0,
        }
    }

    /// Head for `target` over `frames` (0: jump).
    pub fn set(&mut self, target: f64, frames: u32) {
        if target == self.target && (self.left == 0 || frames >= self.left) {
            return;
        }
        self.target = target;
        if frames == 0 || self.cur == target {
            self.cur = target;
            self.left = 0;
        } else {
            self.left = frames;
            self.step = (target - self.cur) / f64::from(frames);
        }
    }

    /// The value for the next frame.
    #[inline]
    pub fn step(&mut self) -> f64 {
        if self.left > 0 {
            self.left -= 1;
            if self.left == 0 {
                self.cur = self.target;
            } else {
                self.cur += self.step;
            }
        }
        self.cur
    }

    /// Advance `n` frames at once.
    pub fn skip(&mut self, n: usize) {
        if self.left == 0 {
            return;
        }
        if n >= self.left as usize {
            self.left = 0;
            self.cur = self.target;
        } else {
            self.left -= n as u32;
            self.cur += self.step * n as f64;
        }
    }

    pub fn value(&self) -> f64 {
        self.cur
    }

    pub fn target(&self) -> f64 {
        self.target
    }

    pub fn settled(&self) -> bool {
        self.left == 0
    }

    /// Frames left in the ramp.
    pub fn left(&self) -> u32 {
        self.left
    }

    pub fn settled_at(&self, v: f64) -> bool {
        self.left == 0 && self.cur == v
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Section {
    z1: f64,
    z2: f64,
}

impl Section {
    #[inline]
    fn step(&mut self, c: &Coeffs, x: f64) -> f64 {
        let y = c.b0 * x + self.z1;
        self.z1 = c.b1 * x - c.a1 * y + self.z2;
        self.z2 = c.b2 * x - c.a2 * y;
        y
    }
}

#[derive(Clone, Copy, Debug)]
struct Bank {
    coeffs: [Coeffs; MAX_STEM_BANDS],
    n: usize,
    state: [[Section; MAX_STEM_BANDS]; STEM_CHANNELS],
}

impl Bank {
    const EMPTY: Bank = Bank {
        coeffs: [Coeffs::IDENTITY; MAX_STEM_BANDS],
        n: 0,
        state: [[Section { z1: 0.0, z2: 0.0 }; MAX_STEM_BANDS]; STEM_CHANNELS],
    };

    #[inline]
    fn run(&mut self, ch: usize, x: f64) -> f64 {
        let mut y = x;
        let st = &mut self.state[ch];
        for i in 0..self.n {
            y = st[i].step(&self.coeffs[i], y);
        }
        y
    }

    fn clear(&mut self) {
        self.state = Bank::EMPTY.state;
    }
}

/// One copy of a stem's sections (stereo, EQ, then dynamics), with their
/// state.
#[derive(Clone, Copy, Debug)]
struct Sections {
    stereo: Option<StereoSection>,
    eq: Bank,
    dynamics: Option<DynSection>,
}

impl Sections {
    const EMPTY: Sections = Sections {
        stereo: None,
        eq: Bank::EMPTY,
        dynamics: None,
    };

    fn design(t: &StemTarget) -> Sections {
        let mut s = Sections::EMPTY;
        s.stereo = t.stereo;
        s.eq.coeffs = t.bands;
        s.eq.n = t.n_bands;
        s.dynamics = t.dynamics;
        s
    }

    fn is_empty(&self) -> bool {
        self.eq.n == 0 && self.stereo.is_none() && self.dynamics.is_none()
    }

    /// The target these sections were designed from (gain 1; compare with
    /// [`StemTarget::same_sections`], as the state is the running one).
    fn target(&self) -> StemTarget {
        StemTarget {
            gain: 1.0,
            stereo: self.stereo,
            bands: self.eq.coeffs,
            n_bands: self.eq.n,
            dynamics: self.dynamics,
        }
    }

    /// Start from `from`'s state where it belongs to the same filter fed
    /// the same signal: the stereo section when its design is unchanged,
    /// and each EQ band whose coefficients and every band before it are
    /// unchanged (behind an unchanged stereo section). Other bands start
    /// from rest rather than another band's history, which could ring
    /// well past the crossfade.
    fn take_state(&mut self, from: &Sections) {
        let stereo_same = match (&mut self.stereo, &from.stereo) {
            (Some(d), Some(s)) => {
                let same =
                    d.kernel.same_design(&s.kernel) && d.kernel_on == s.kernel_on && d.pan == s.pan;
                if same {
                    d.kernel.take_state(&s.kernel);
                }
                same
            }
            (None, None) => true,
            _ => false,
        };
        self.eq.clear();
        if stereo_same {
            let n = self.eq.n.min(from.eq.n);
            let keep = (0..n)
                .take_while(|&i| self.eq.coeffs[i] == from.eq.coeffs[i])
                .count();
            for ch in 0..STEM_CHANNELS {
                self.eq.state[ch][..keep].copy_from_slice(&from.eq.state[ch][..keep]);
            }
        }
        self.take_gain_reduction(from);
    }

    /// Start the compressor from `from`'s gain reduction.
    fn take_gain_reduction(&mut self, from: &Sections) {
        if let (Some(d), Some(s)) = (&mut self.dynamics, &from.dynamics) {
            d.gr = s.gr;
        }
    }

    #[inline]
    fn run(&mut self, x: [f64; STEM_CHANNELS]) -> [f64; STEM_CHANNELS] {
        let x = match &mut self.stereo {
            Some(st) => st.run(x),
            None => x,
        };
        let x = [self.eq.run(0, x[0]), self.eq.run(1, x[1])];
        match &mut self.dynamics {
            Some(d) => d.run(x),
            None => x,
        }
    }

    /// Clear the filter history (stale); a compressor's gain reduction
    /// holds.
    fn clear(&mut self) {
        if let Some(st) = &mut self.stereo {
            st.clear();
        }
        self.eq.clear();
    }

    /// Clear every state, the gain reduction too.
    fn reset(&mut self) {
        self.clear();
        if let Some(d) = &mut self.dynamics {
            d.reset();
        }
    }
}

/// One stem's processing: the filter sections, then the gain (last).
///
/// The sections run in two copies so an edit crossfades: the playing copy
/// and, during a change, the outgoing one; the new copy starts from the
/// old one's state and their outputs crossfade over [`MIX_RAMP_MS`]. The
/// gain ramps on its own and multiplies the crossfaded output.
#[derive(Clone, Copy, Debug)]
struct StemStrip {
    gain: Ramp,
    sections: [Sections; 2],
    active: usize,
    xfade: Ramp,
    /// A change that arrived during a crossfade: applied when it ends.
    pending: Option<StemTarget>,
}

impl StemStrip {
    const fn new() -> Self {
        StemStrip {
            gain: Ramp::at(1.0),
            sections: [Sections::EMPTY; 2],
            active: 0,
            xfade: Ramp::at(1.0),
            pending: None,
        }
    }

    /// The sections pass the stem unchanged and no crossfade runs.
    fn sections_neutral(&self) -> bool {
        self.sections[self.active].is_empty() && self.xfade.settled() && self.pending.is_none()
    }

    /// The strip passes the stem unchanged.
    fn neutral(&self) -> bool {
        self.gain.settled_at(1.0) && self.sections_neutral()
    }

    fn start(&mut self, t: &StemTarget, frames: u32) {
        let old = self.active;
        let new = 1 - old;
        let mut s = Sections::design(t);
        s.take_state(&self.sections[old]);
        self.sections[new] = s;
        self.active = new;
        self.xfade = Ramp::at(0.0);
        self.xfade.set(1.0, frames);
    }

    /// Head for `t`: the gain ramps, changed sections crossfade.
    fn set(&mut self, t: &StemTarget, frames: u32) {
        self.gain.set(t.gain, frames);
        let target_now = self
            .pending
            .unwrap_or_else(|| self.sections[self.active].target());
        if target_now.same_sections(t) {
            return;
        }
        if self.xfade.settled() {
            self.start(t, frames);
        } else {
            self.pending = Some(*t);
        }
    }

    /// Jump the sections to `t` with fresh filter state (nothing playing
    /// through them; a compressor keeps its gain reduction); the gain is
    /// left alone.
    fn reset_sections(&mut self, t: &StemTarget) {
        let mut s = Sections::design(t);
        s.take_gain_reduction(&self.sections[self.active]);
        self.sections = [s, Sections::EMPTY];
        self.active = 0;
        self.xfade = Ramp::at(1.0);
        self.pending = None;
    }

    /// Jump to `t` (gain and sections) with fresh state.
    fn jump_to(&mut self, t: &StemTarget) {
        self.gain = Ramp::at(t.gain);
        self.reset_sections(t);
    }

    /// The next frame: `None` when the strip passes `x` unchanged (skipped).
    #[inline]
    fn run(&mut self, x: [f64; STEM_CHANNELS], frames: u32) -> Option<[f64; STEM_CHANNELS]> {
        let g = self.gain.step();
        if g == 1.0 && self.sections_neutral() {
            return None;
        }
        let a = self.active;
        let y = if self.xfade.settled() {
            if self.sections[a].is_empty() {
                x
            } else {
                self.sections[a].run(x)
            }
        } else {
            let w = self.xfade.step();
            let new = self.sections[a].run(x);
            let old = self.sections[1 - a].run(x);
            let mut y = [0.0; STEM_CHANNELS];
            for c in 0..STEM_CHANNELS {
                y[c] = old[c] + (new[c] - old[c]) * w;
            }
            if self.xfade.settled()
                && let Some(p) = self.pending.take()
            {
                self.start(&p, frames);
            }
            y
        };
        Some([g * y[0], g * y[1]])
    }

    /// Advance `n` frames without audio (the wet weight sits at 0): the
    /// gain and the crossfade move on, a pending change lands fresh.
    fn skip(&mut self, n: usize) {
        self.gain.skip(n);
        if !self.xfade.settled() {
            self.xfade.skip(n);
            if self.xfade.settled()
                && let Some(p) = self.pending.take()
            {
                self.reset_sections(&p);
            }
        }
    }

    fn clear(&mut self) {
        for s in &mut self.sections {
            s.clear();
        }
    }

    fn reset(&mut self) {
        for s in &mut self.sections {
            s.reset();
        }
    }

    /// A compressor runs or is on its way in or out.
    fn has_dynamics(&self) -> bool {
        self.sections[self.active].dynamics.is_some()
            || (!self.xfade.settled() && self.sections[1 - self.active].dynamics.is_some())
            || self.pending.is_some_and(|p| p.dynamics.is_some())
    }

    /// The largest gain reduction since the last call, dB (`None`: no
    /// compressor plays).
    fn take_gain_reduction(&mut self) -> Option<f64> {
        let a = self.active;
        let mut out = None;
        for i in [a, 1 - a] {
            if i != a && self.xfade.settled() {
                continue;
            }
            if let Some(d) = &mut self.sections[i].dynamics {
                let p = d.take_peak();
                out = Some(out.map_or(p, |o: f64| o.max(p)));
            }
        }
        out
    }
}

/// The audio-thread mixer: one `StemStrip` per stem and the wet weight
/// for up to [`MAX_STEMS`] stereo stems.
#[derive(Clone, Debug)]
pub struct StemMixer {
    stems: usize,
    slots: usize,
    ramp_frames: u32,
    strips: [StemStrip; MAX_STEMS],
    wet: Ramp,
    /// The wet weight sat at 0: section history is stale.
    stale: bool,
    peak: f32,
    /// Largest gain reduction per stem since [`Self::take_gain_reduction`]
    /// (negative: no compressor).
    gr: [f32; MAX_STEMS],
    /// The residual's gain.
    residual: Ramp,
    /// The source's weight while the wet weight is below 1: 1 plays it
    /// (`dry`), 0 fades it with the wet weight (`silence`).
    floor: Ramp,
    /// The mix asks for a silent fallback.
    silent: bool,
    /// The caller needs the source (a measurement, a retirement).
    force_dry: bool,
}

impl StemMixer {
    /// A mixer for `stems` stems at `rate`, neutral, with the wet weight at
    /// 0, reading records of `stems` slots.
    pub fn new(stems: usize, rate: f64) -> StemMixer {
        Self::with_slots(stems, stems, rate)
    }

    /// [`Self::new`], reading records of `slots` stereo slots per frame
    /// (stem `k` in slot `k`; later slots are for the worker's own use).
    pub fn with_slots(stems: usize, slots: usize, rate: f64) -> StemMixer {
        assert!(stems <= MAX_STEMS, "at most {MAX_STEMS} stems");
        assert!(
            (stems..=MAX_SLOTS).contains(&slots),
            "{stems} stems need {stems} to {MAX_SLOTS} slots"
        );
        StemMixer {
            stems,
            slots,
            ramp_frames: ms_frames(MIX_RAMP_MS, rate),
            strips: [StemStrip::new(); MAX_STEMS],
            wet: Ramp::at(0.0),
            stale: true,
            peak: 0.0,
            gr: [-1.0; MAX_STEMS],
            residual: Ramp::at(1.0),
            floor: Ramp::at(1.0),
            silent: false,
            force_dry: false,
        }
    }

    /// Carry the fallback over from the mixer this one replaces (a swap, a
    /// rate change), so nothing muted comes back before the next mix.
    pub fn carry_fallback(&mut self, old: &StemMixer) {
        self.silent = old.silent;
        self.force_dry = old.force_dry;
        self.floor = Ramp::at(old.floor.value());
        self.residual = Ramp::at(old.residual.target());
        self.update_floor();
    }

    /// Play the source while the stems are missing whatever the mix asks
    /// (a measurement, a retirement); the change ramps.
    pub fn set_force_dry(&mut self, on: bool) {
        if on != self.force_dry {
            self.force_dry = on;
            self.update_floor();
        }
    }

    /// Missing stems play silence now (or are heading there).
    pub fn silent_fallback(&self) -> bool {
        self.floor.target() == 0.0
    }

    /// The source plays unchanged while the stems are missing (no
    /// silence, no ramp towards it).
    pub fn floor_dry(&self) -> bool {
        self.floor.settled_at(1.0)
    }

    /// Land the floor on its target now (the output is silent anyway).
    pub fn settle_floor(&mut self) {
        self.floor = Ramp::at(self.floor.target());
    }

    fn update_floor(&mut self) {
        let target = if self.silent && !self.force_dry {
            0.0
        } else {
            1.0
        };
        self.floor.set(target, self.ramp_frames);
    }

    pub fn stems(&self) -> usize {
        self.stems
    }

    /// Stereo slots per frame in the stems [`Self::process`] reads.
    pub fn slots(&self) -> usize {
        self.slots
    }

    /// Head for `target` (gains ramp, sections crossfade).
    pub fn set_target(&mut self, target: &MixTarget) {
        let fresh = self.stale && self.wet.settled_at(0.0);
        for k in 0..self.stems {
            let t = &target.stems[k];
            if fresh {
                self.strips[k].gain.set(t.gain, self.ramp_frames);
                self.strips[k].reset_sections(t);
            } else {
                self.strips[k].set(t, self.ramp_frames);
            }
        }
        self.residual.set(target.residual_gain, self.ramp_frames);
        self.silent = target.silent_fallback;
        self.update_floor();
    }

    /// A new epoch of stems: every section starts from rest (filter
    /// history and gain reduction).
    pub fn reset(&mut self) {
        for s in &mut self.strips[..self.stems] {
            s.reset();
        }
    }

    /// A compressor plays (or is on its way in or out): a miss is no
    /// longer a small step, so the caller keeps a longer lead and fades
    /// back in more slowly.
    pub fn has_dynamics(&self) -> bool {
        self.strips[..self.stems]
            .iter()
            .any(StemStrip::has_dynamics)
    }

    /// Each stem's largest gain reduction since the last call, dB (`None`:
    /// no compressor on that stem).
    pub fn take_gain_reduction(&mut self) -> [Option<f32>; MAX_STEMS] {
        let mut out = [None; MAX_STEMS];
        for (o, g) in out.iter_mut().zip(&mut self.gr) {
            if *g >= 0.0 {
                *o = Some(*g);
            }
            *g = -1.0;
        }
        out
    }

    /// Jump to `target` (no stem plays through the mixer now).
    pub fn jump_to(&mut self, target: &MixTarget) {
        for k in 0..self.stems {
            self.strips[k].jump_to(&target.stems[k]);
        }
        self.residual = Ramp::at(target.residual_gain);
        self.silent = target.silent_fallback;
        self.update_floor();
    }

    /// Fade the wet weight to `on` over `frames`.
    pub fn fade_wet(&mut self, on: bool, frames: u32) {
        self.wet.set(if on { 1.0 } else { 0.0 }, frames);
    }

    /// Set the wet weight to 0 now.
    pub fn cut_wet(&mut self) {
        self.wet = Ramp::at(0.0);
    }

    pub fn wet(&self) -> f64 {
        self.wet.value()
    }

    pub fn wet_target(&self) -> f64 {
        self.wet.target()
    }

    pub fn ramp_frames(&self) -> u32 {
        self.ramp_frames
    }

    /// Every stem and the residual play unchanged, the source plays while
    /// stems are missing, and no ramp or crossfade runs: the output is the
    /// delayed input bit for bit.
    pub fn is_neutral(&self) -> bool {
        self.strips[..self.stems].iter().all(StemStrip::neutral)
            && self.residual.settled_at(1.0)
            && self.floor.settled_at(1.0)
    }

    /// Weight `out` frames by the floor (the wet weight at 0).
    fn apply_floor(&mut self, out: &mut [f32]) {
        if self.floor.settled_at(1.0) {
            return;
        }
        if self.floor.settled_at(0.0) {
            out.fill(0.0);
            return;
        }
        for f in out.as_chunks_mut::<STEM_CHANNELS>().0 {
            let g = self.floor.step();
            f[0] = (f64::from(f[0]) * g) as f32;
            f[1] = (f64::from(f[1]) * g) as f32;
        }
    }

    /// The largest absolute output sample since the last call.
    pub fn take_peak(&mut self) -> f32 {
        std::mem::take(&mut self.peak)
    }

    /// Add the delta to `out` (the delayed source, interleaved stereo, in
    /// place). `stems` holds the first `avail` frames' records,
    /// frame-major: `[frame][slot][channel]`. Past `avail` the wet weight
    /// is cut to 0 (the caller fades it out before the stems run short).
    pub fn process(&mut self, out: &mut [f32], stems: &[f32], avail: usize) {
        let frames = out.len() / STEM_CHANNELS;
        let k_n = self.stems;
        let stride = self.slots * STEM_CHANNELS;
        let avail = avail.min(frames).min(stems.len() / stride.max(1));
        if self.is_neutral() {
            // Nothing to add; the wet weight still moves.
            self.wet.skip(avail);
            if avail < frames {
                self.cut_wet();
            }
            self.track_peak(out);
            return;
        }
        if self.wet.settled_at(0.0) {
            // Dry only: ramps and crossfades advance, section history goes
            // stale; the source plays at the floor.
            for s in &mut self.strips[..k_n] {
                s.skip(frames);
            }
            self.residual.skip(frames);
            self.apply_floor(out);
            if !self.stale {
                for s in &mut self.strips[..k_n] {
                    s.clear();
                }
                self.stale = true;
            }
            self.track_peak(out);
            return;
        }
        self.stale = false;
        let rf = self.ramp_frames;
        for t in 0..frames {
            let o = &mut out[t * STEM_CHANNELS..(t + 1) * STEM_CHANNELS];
            if t >= avail {
                self.cut_wet();
                for s in &mut self.strips[..k_n] {
                    s.gain.skip(frames - t);
                }
                self.residual.skip(frames - t);
                self.apply_floor(&mut out[t * STEM_CHANNELS..]);
                break;
            }
            let w = self.wet.step();
            let f = self.floor.step();
            let g_r = self.residual.step();
            let s = &stems[t * stride..(t + 1) * stride];
            let mut d = [0.0f64; STEM_CHANNELS];
            if g_r != 1.0 {
                // (g_r − 1) · (x − Σ s).
                let mut r = [f64::from(o[0]), f64::from(o[1])];
                for k in 0..k_n {
                    r[0] -= f64::from(s[k * STEM_CHANNELS]);
                    r[1] -= f64::from(s[k * STEM_CHANNELS + 1]);
                }
                d[0] += (g_r - 1.0) * r[0];
                d[1] += (g_r - 1.0) * r[1];
            }
            for k in 0..k_n {
                let x = [
                    f64::from(s[k * STEM_CHANNELS]),
                    f64::from(s[k * STEM_CHANNELS + 1]),
                ];
                let Some(y) = self.strips[k].run(x, rf) else {
                    continue;
                };
                d[0] += y[0] - x[0];
                d[1] += y[1] - x[1];
            }
            // The source's weight: 1, or with a silent fallback the wet
            // weight (through the floor's ramp).
            let c = f + (1.0 - f) * w;
            if c == 1.0 {
                if d != [0.0, 0.0] {
                    o[0] = (f64::from(o[0]) + w * d[0]) as f32;
                    o[1] = (f64::from(o[1]) + w * d[1]) as f32;
                }
            } else {
                o[0] = (f64::from(o[0]) * c + w * d[0]) as f32;
                o[1] = (f64::from(o[1]) * c + w * d[1]) as f32;
            }
        }
        self.track_peak(out);
    }

    fn track_peak(&mut self, out: &[f32]) {
        for (g, s) in self.gr.iter_mut().zip(&mut self.strips[..self.stems]) {
            if let Some(r) = s.take_gain_reduction() {
                *g = g.max(r as f32);
            }
        }
        let mut p = self.peak;
        for &v in out {
            let a = v.abs();
            if a > p {
                p = a;
            }
        }
        self.peak = p;
    }
}

/// An exact delay of interleaved `f32` frames (any delay up to its
/// capacity, changed between calls).
#[derive(Clone, Debug)]
pub struct DryDelay {
    buf: Vec<f32>,
    channels: usize,
    frames: usize,
    pos: usize,
}

impl DryDelay {
    /// Room for delays up to `max_delay` frames with blocks of any length.
    pub fn new(max_delay: usize, channels: usize) -> DryDelay {
        let frames = max_delay + 1;
        DryDelay {
            buf: vec![0.0; frames * channels.max(1)],
            channels: channels.max(1),
            frames,
            pos: 0,
        }
    }

    pub fn max_delay(&self) -> usize {
        self.frames - 1
    }

    /// `out[t] = input[t - delay]` (history before is what earlier calls
    /// wrote, zeros after [`Self::clear`]).
    pub fn process(&mut self, input: &[f32], out: &mut [f32], delay: usize) {
        let ch = self.channels;
        let delay = delay.min(self.frames - 1);
        let n = input.len() / ch;
        debug_assert!(out.len() >= n * ch);
        for t in 0..n {
            let w = self.pos;
            let r = (w + self.frames - delay) % self.frames;
            // Write first: a delay of 0 reads this frame.
            self.buf[w * ch..(w + 1) * ch].copy_from_slice(&input[t * ch..(t + 1) * ch]);
            out[t * ch..(t + 1) * ch].copy_from_slice(&self.buf[r * ch..(r + 1) * ch]);
            self.pos = if w + 1 == self.frames { 0 } else { w + 1 };
        }
    }

    /// The last `frames` frames written are all at or below `level`.
    pub fn quiet(&self, frames: usize, level: f32) -> bool {
        let ch = self.channels;
        let frames = frames.min(self.frames);
        (1..=frames).all(|i| {
            let f = (self.pos + self.frames - i) % self.frames;
            self.buf[f * ch..(f + 1) * ch]
                .iter()
                .all(|v| v.abs() <= level)
        })
    }

    pub fn clear(&mut self) {
        self.buf.fill(0.0);
    }
}

#[cfg(test)]
mod tests;
