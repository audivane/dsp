//! The tape machine around a tape layer's core ([`crate::hysteresis`]): its
//! record EQ, its playback response, and the oversampling the core runs at.
//! Built off the audio thread; the runtime only reads the coefficients.
//!
//! # Record EQ, the core and short-wavelength saturation
//!
//! A tape recorder is aligned so small signals play back flat: the flux
//! left on the tape follows the standard's curve (IEC, NAB, AES time
//! constants) and the record EQ boosts whatever recording loses on the
//! way. The treble reaches the core at its reproduced level: real decks'
//! H3 stays flat with frequency at their loudest level (the Aalto deck's
//! within 1 to 3 dB from 200 Hz to 6.3 kHz at 7.5 and 3.75 ips) while their
//! treble compresses, so the treble does not saturate by hitting the loop
//! harder. Only NAB's 3180 us bass boost goes into the core (`P`, out
//! through `P⁻¹` on the residual), flattened below a quarter of its corner
//! (12.5 Hz: the record amplifier's finite bass gain).
//!
//! The treble saturates on its own, after the core ([`ShortWave`]): the
//! flux a short wavelength can hold falls with the wavelength
//! (self-demagnetization and the signal's own erasure in the recording
//! zone), so a tone's level against that ceiling takes its own
//! wavelengths away (the band follows the loud content's frequency, so a
//! loud treble leaves the mids), the tone peaking at its saturation output
//! level (SOL) and staying down past it. The ceiling's scale is the
//! formulation's, fitted at build so a level sweep at 15 ips IEC peaks the
//! datasheet's gap below the 1 kHz MOL (3 % H3); other speeds and curves
//! follow by wavelength and the standard's flux.
//!
//! # Playback response (on the music too)
//!
//! - **Bias**: the alignment over-biases by a set amount at a reference
//!   wavelength (10 kHz at 15 ips, the same wavelength at other speeds).
//!   More over-bias erases more treble in the recording zone: the treble
//!   output falls by about the extra over-bias at the reference and twice
//!   that in the top octaves (a high shelf with its midpoint there, after
//!   the core, so the treble SOL falls with it). The bias field
//!   linearizes the tape: the core's loop width scales by `2^(-bias/3)`
//!   (under-bias: a wider loop, more distortion at every level).
//! - **Head bump**: the playback head's contour ripples the bass: a peak at
//!   `f_b` (3.33 Hz per ips by default), a smaller dip an octave below and
//!   the fall below that (a 2nd-order high-pass at `f_b / 4`).
//! - **Gap loss**: the playback gap averages the flux over its length `g`:
//!   `sin(x) / x` with `x = pi g f / v`, a moving average over the
//!   aperture `g / v` at the output rate, on the music and the distortion
//!   together ([`GapLoss`]). It is centred a fixed delay back at each rate
//!   (the widest aperture's half), so a stage's tape layers line up.
//!
//! # Oversampling
//!
//! The core runs at `R` times the output rate (`R` the smallest power of two
//! putting it at 705.6 kHz or more; none from 705.6 kHz up), between a
//! polyphase Kaiser interpolator and decimator of `m R + 1` taps (80 dB, pass
//! band to 20 kHz or more, stop band from `rate − 20 kHz`, so nothing folds
//! into the audio band from the core's own rate). Both are linear phase:
//! together `m` output samples of latency, then the gap's delay: the
//! layer's latency, which the stage aligns its other paths to (`Harmonics`,
//! "latency").

use crate::Complex64;
use crate::biquad::Coeffs;
use audivane_protocol::{Band, FilterType, TapeMachine};
use std::f64::consts::PI;
use std::sync::Arc;

/// Rate the core runs at least at, Hz (16 × 44.1 kHz: a full-scale 20 kHz
/// tone's high orders that fold about the core's rate land 60 dB under it
/// on the hottest presets at 352.8 kHz, 70 dB here).
const CORE_RATE_HZ: f64 = 705_600.0;
/// Most oversampling.
const MAX_FACTOR: usize = 16;
/// Stop-band attenuation of the interpolator and decimator, dB.
const ATTEN_DB: f64 = 80.0;
/// Top of the audio band, Hz.
const BAND_HZ: f64 = 20_000.0;
/// Most taps per interpolator phase, and of the decimator.
pub(crate) const UP_MAX: usize = 64;
pub(crate) const DOWN_MAX: usize = 1024;
/// Longest music ring: the latency plus one (the alignment and the gap's
/// delay: 211 at 3.072 MHz).
pub(crate) const ALIGN_MAX: usize = 256;
/// NAB's bass boost flattens below this fraction of its corner.
const NAB_FLOOR: f64 = 0.25;
/// Reference wavelength of the bias alignment: 10 kHz at 15 ips.
const BIAS_REF_HZ_PER_IPS: f64 = 10_000.0 / 15.0;
/// Width scale per dB of over-bias (`2^(-bias/3)`).
const BIAS_WIDTH_DB_PER_OCTAVE: f64 = 3.0;
/// Head bump defaults: dip an octave below at this fraction of the peak,
/// high-pass at a quarter.
const BUMP_DIP: f64 = 0.5;
const BUMP_DIP_DEPTH: f64 = 0.5;
const BUMP_HIGH_PASS: f64 = 0.25;
/// Short-wavelength saturation: the wavelength below which the loss sets
/// in (its detector's second high-pass), metres.
const SHORT_WAVE_M: f64 = 70e-6;
/// The band it takes away: the complement of a low-pass of this many
/// one-pole stages with its corner this far below the loud content (its
/// floor there about -14 dB; a tone an octave and more below keeps
/// within a dB).
const SHORT_POLES: usize = 3;
const SHORT_CORNER_RATIO: f64 = 1.4;
/// Its level detector's smoothing (three one-pole stages on the square:
/// its ripple at twice a treble tone stays 80 dB down), seconds.
const SHORT_SMOOTH_S: f64 = 0.5e-3;

/// A first-order section `(b0 + b1 z⁻¹) / (1 + a1 z⁻¹)` (transposed direct
/// form II, one state word).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct FirstOrder {
    b0: f64,
    b1: f64,
    a1: f64,
}

impl FirstOrder {
    /// Bilinear `(s + zero) / (s + pole)` (rad/s, both prewarped) at `rate`.
    fn new(zero_hz: f64, pole_hz: f64, rate: f64) -> Self {
        let warp = |f: f64| 2.0 * rate * (PI * f / rate).tan();
        let (z, p) = (warp(zero_hz), warp(pole_hz));
        let k = 2.0 * rate;
        let a0 = k + p;
        Self {
            b0: (k + z) / a0,
            b1: (z - k) / a0,
            a1: (p - k) / a0,
        }
    }

    /// Its inverse (poles and zeros swapped).
    fn inverse(self) -> Self {
        Self {
            b0: 1.0 / self.b0,
            b1: self.a1 / self.b0,
            a1: self.b1 / self.b0,
        }
    }

    fn scaled(self, g: f64) -> Self {
        Self {
            b0: self.b0 * g,
            b1: self.b1 * g,
            a1: self.a1,
        }
    }

    fn response(&self, w: f64) -> Complex64 {
        let z1 = Complex64::from_polar(1.0, -w);
        (self.b0 + self.b1 * z1) / (1.0 + self.a1 * z1)
    }

    /// Exact L1 norm of its impulse response.
    fn l1(&self) -> f64 {
        self.b0.abs() + (self.b1 - self.a1 * self.b0).abs() / (1.0 - self.a1.abs())
    }

    #[inline(always)]
    pub(crate) fn tick(&self, s: &mut f64, x: f64) -> f64 {
        let y = self.b0 * x + *s;
        *s = self.b1 * x - self.a1 * y;
        y
    }
}

/// A biquad in transposed direct form II.
#[inline(always)]
pub(crate) fn biquad_tick(c: &Coeffs, s: &mut [f64; 2], x: f64) -> f64 {
    let y = c.b0 * x + s[0];
    s[0] = c.b1 * x - c.a1 * y + s[1];
    s[1] = c.b2 * x - c.a2 * y;
    y
}

/// The record EQ into the core `P` (NAB's bass boost) and its inverse.
#[derive(Clone, Copy, Debug)]
pub(crate) struct RecordEq {
    pub(crate) pre: [FirstOrder; 1],
    pub(crate) post: [FirstOrder; 1],
    /// Certified `‖P⁻¹‖₁`.
    pub(crate) post_l1: f64,
    rate: f64,
}

impl RecordEq {
    /// The record EQ of `m` at `rate` (`None` without a bass time
    /// constant).
    pub(crate) fn new(m: &TapeMachine, rate: f64) -> Option<Self> {
        let (_, t1) = m.time_constants_us().ok()?;
        let f1 = 1e6 / (2.0 * PI * t1?);
        let lf = FirstOrder::new(f1, NAB_FLOOR * f1, rate);
        let w = 2.0 * PI * 1_000.0 / rate;
        let pre = [lf.scaled(1.0 / lf.response(w).norm())];
        let post = pre.map(FirstOrder::inverse);
        Some(Self {
            pre,
            post,
            post_l1: post.iter().map(FirstOrder::l1).product(),
            rate,
        })
    }

    /// `|P(f)|`.
    pub(crate) fn gain(&self, f: f64) -> f64 {
        let w = 2.0 * PI * f / self.rate;
        self.pre
            .iter()
            .map(|s| s.response(w))
            .product::<Complex64>()
            .norm()
    }
}

/// Short-wavelength saturation after the core: at short wavelengths the
/// tape's treble output saturates far below its long-wavelength ceiling
/// (self-demagnetization and the signal's own erasure in the recording
/// zone), and past its saturation output level (SOL) a hotter tone plays
/// back quieter. Its harmonics are not the core's: the treble compresses
/// as a whole, as on real decks, whose H3 stays flat with frequency at
/// their loudest level while the treble compresses.
///
/// A level `u` (the flux relative to the ceiling at that wavelength, in
/// units of the layer's MOL) takes the band around the loud wavelength
/// away by `u² / (1 + u²)`, so a tone's output peaks near `u = 1` (its
/// SOL) and stays down past it as real tape's treble does when overdriven.
/// `u` is the smoothed peak level through `W(f) = (f / f_0) F(f) HP(f /
/// f_w)`: the standard flux `F` (the recorded flux of a tone at a given
/// playback level), a ceiling falling with the wavelength (`f_0 = v /
/// λ_0`, the formulation's), and its onset at `λ_w` ([`SHORT_WAVE_M`]; with
/// it the gap between the 1 kHz MOL and the 10 kHz SOL follows the
/// datasheets from 7.5 to 15 ips within a dB).
///
/// The loss is per wavelength, as self-erasure is: the band taken away is
/// the complement of a low-pass whose corner follows the frequency of what
/// the detector sees (the RMS of its first difference over its own RMS,
/// exact for a tone), [`SHORT_CORNER_RATIO`] below it. A loud 10 kHz tone
/// takes from its own wavelengths and leaves the mids an octave and more
/// below within a dB. The low-pass is [`SHORT_POLES`] one-pole stages
/// `y += a (x − y)`, `0 < a ≤ 1` even as `a` moves, so the output is a
/// convex mix of the input and that low-pass and stays within the input's
/// range.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ShortWave {
    /// The detector `W`: high-passes at the standard's treble corner (with
    /// the ceiling's gain `f_2 / f_0`) and at the onset.
    det: [FirstOrder; 2],
    /// The detector's one-pole smoothing coefficient.
    smooth: f64,
    rate: f64,
}

/// [`ShortWave`]'s per-channel state.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct ShortWaveState {
    det: [f64; 2],
    /// The detector's previous output (for its first difference).
    prev: f64,
    /// The smoothed squares of the detector's output and its difference.
    env: [f64; 3],
    diff: [f64; 3],
    split: [f64; SHORT_POLES],
}

impl ShortWave {
    /// `m`'s at `rate`, its ceiling at `f0_per_ips` Hz per ips.
    pub(crate) fn new(m: &TapeMachine, f0_per_ips: f64, rate: f64) -> Option<Self> {
        let (t2, _) = m.time_constants_us().ok()?;
        if !(f0_per_ips.is_finite() && f0_per_ips > 0.0) {
            return None;
        }
        let top = 0.45 * rate;
        let v = m.speed_ips * 0.0254;
        let f2 = (1e6 / (2.0 * PI * t2)).min(top);
        let f0 = f0_per_ips * m.speed_ips;
        let det = [
            FirstOrder::new(0.0, f2, rate).scaled(f2 / f0),
            FirstOrder::new(0.0, (v / SHORT_WAVE_M).min(top), rate),
        ];
        Some(Self {
            det,
            smooth: 1.0 - (-1.0 / (SHORT_SMOOTH_S * rate)).exp(),
            rate,
        })
    }

    /// Its detector `k` times as sensitive (the level in units of the
    /// layer's MOL: `k` its drive over the field at MOL).
    pub(crate) fn scaled(mut self, k: f64) -> Self {
        self.det[0] = self.det[0].scaled(k);
        self
    }

    /// The taken-away share at the level `u²`.
    #[inline(always)]
    fn loss(u2: f64) -> f64 {
        u2 / (1.0 + u2)
    }

    /// The one-pole coefficient of the low-pass for content whose
    /// difference has `q` times its power (`4 sin²(w / 2)` for a tone at
    /// `w`): each pole passes that tone at `1 / √(1 + κ²)` at any rate
    /// (`κ²a² + qa − q = 0`; the analog corner `w / κ` at low `w`).
    #[inline(always)]
    fn coefficient(q: f64) -> f64 {
        let k2 = SHORT_CORNER_RATIO * SHORT_CORNER_RATIO;
        ((q * q + 4.0 * k2 * q).sqrt() - q) / (2.0 * k2)
    }

    /// `|W(f)|`.
    pub(crate) fn detector_gain(&self, f: f64) -> f64 {
        let w = 2.0 * PI * f / self.rate;
        (self.det[0].response(w) * self.det[1].response(w)).norm()
    }

    /// The level `u` of a tone of peak `c` at `f`.
    pub(crate) fn level_at(&self, f: f64, c: f64) -> f64 {
        self.detector_gain(f) * c
    }

    /// The steady response at `f` to a tone of peak `c` there, at `amount`.
    pub(crate) fn steady(&self, f: f64, c: f64, amount: f64) -> Complex64 {
        self.steady_at(f, f, self.level_at(f, c), amount)
    }

    /// The response at `f` with a tone at `tone` Hz at the level `u`
    /// setting the loss and its band.
    pub(crate) fn steady_at(&self, f: f64, tone: f64, u: f64, amount: f64) -> Complex64 {
        let a = Self::coefficient(4.0 * (PI * tone / self.rate).sin().powi(2));
        let z1 = Complex64::from_polar(1.0, -2.0 * PI * f / self.rate);
        let lp = (a / (1.0 - (1.0 - a) * z1)).powu(SHORT_POLES as u32);
        1.0 - (1.0 - lp) * (amount * Self::loss(u * u))
    }

    /// One sample of `x`, its level sensed at `det · x` (the drive's own
    /// scale: the level before the volume with the drive following it).
    #[inline(always)]
    pub(crate) fn tick(&self, st: &mut ShortWaveState, x: f64, det: f64, amount: f64) -> f64 {
        let [s0, s1] = &mut st.det;
        let d = self.det[1].tick(s1, self.det[0].tick(s0, x)) * det;
        let dd = d - st.prev;
        st.prev = d;
        let k = self.smooth;
        st.env[0] += k * (d * d - st.env[0]);
        st.env[1] += k * (st.env[0] - st.env[1]);
        st.env[2] += k * (st.env[1] - st.env[2]);
        st.diff[0] += k * (dd * dd - st.diff[0]);
        st.diff[1] += k * (st.diff[0] - st.diff[1]);
        st.diff[2] += k * (st.diff[1] - st.diff[2]);
        // A tone's difference has `4 sin²(w / 2)` times its power; nothing
        // sensed: the low-pass passes the input.
        let a = if st.env[2] > 0.0 {
            Self::coefficient((st.diff[2] / st.env[2]).min(4.0))
        } else {
            1.0
        };
        let mut lp = x;
        for y in &mut st.split {
            *y += a * (lp - *y);
            lp = *y;
        }
        let flush = |v: f64| if v.abs() < 1e-30 { 0.0 } else { v };
        st.det = st.det.map(flush);
        st.prev = flush(st.prev);
        st.env = st.env.map(flush);
        st.diff = st.diff.map(flush);
        st.split = st.split.map(flush);
        x - amount * Self::loss(2.0 * st.env[2]) * (x - lp)
    }
}

/// The playback response after the core (bias, head bump), on everything.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Playback {
    pub(crate) sections: [Coeffs; 4],
    pub(crate) n: usize,
    rate: f64,
}

impl Playback {
    /// `None` when flat.
    pub(crate) fn new(m: &TapeMachine, rate: f64) -> Option<Self> {
        let mut sections = [Coeffs::IDENTITY; 4];
        let mut n = 0;
        let mut push = |kind: FilterType, f: f64, gain_db: f64, q: f64| {
            let c = Coeffs::design(
                &Band {
                    kind,
                    freq_hz: f.min(0.45 * rate),
                    gain_db,
                    q,
                    enabled: true,
                },
                rate,
            );
            sections[n] = c;
            n += 1;
        };
        if m.head_bump_db > 0.0 {
            let fb = m.head_bump_hz();
            push(FilterType::Peaking, fb, m.head_bump_db, 1.2);
            push(
                FilterType::Peaking,
                BUMP_DIP * fb,
                -BUMP_DIP_DEPTH * m.head_bump_db,
                1.5,
            );
            push(FilterType::HighPass, BUMP_HIGH_PASS * fb, 0.0, 0.707);
        }
        if m.bias_db != 0.0 {
            push(
                FilterType::HighShelf,
                BIAS_REF_HZ_PER_IPS * m.speed_ips,
                -2.0 * m.bias_db,
                std::f64::consts::FRAC_1_SQRT_2,
            );
        }
        (n > 0).then_some(Self { sections, n, rate })
    }

    pub(crate) fn response(&self, f: f64) -> Complex64 {
        self.sections[..self.n]
            .iter()
            .map(|c| c.response(f, self.rate))
            .product()
    }
}

/// The loop width at `bias_db` of over-bias.
pub(crate) fn biased_width(width: f64, bias_db: f64) -> f64 {
    (width * 2f64.powf(-bias_db / BIAS_WIDTH_DB_PER_OCTAVE)).clamp(0.0, 1.0)
}

/// A linear-phase Kaiser-windowed sinc low-pass of `n` taps (delay
/// `(n − 1)/2`), cutoff `cut` cycles per sample, unity at DC.
fn lowpass(n: usize, cut: f64, beta: f64) -> Vec<f64> {
    let centre = (n - 1) as f64 / 2.0;
    let w = crate::window::kaiser(n, beta);
    let mut taps: Vec<f64> = (0..n)
        .map(|i| {
            let t = i as f64 - centre;
            let s = if t == 0.0 {
                2.0 * cut
            } else {
                (2.0 * PI * cut * t).sin() / (PI * t)
            };
            s * w[i]
        })
        .collect();
    let sum: f64 = taps.iter().sum();
    for t in &mut taps {
        *t /= sum;
    }
    taps
}

/// The playback gap loss at the output rate, on the music and the
/// distortion together (the gap reads everything on the tape), centred
/// [`Oversampler::gap_delay`] samples back.
#[derive(Clone, Debug)]
pub(crate) enum GapLoss {
    /// No gap loss: a plain delay.
    None,
    /// A fractional moving average over the aperture `A` (samples): weight
    /// 1 inside `|k| < k_end`, `edge` at `|k| = k_end`, over `norm`; `edge`
    /// is set so its second moment is the analog boxcar's (`A² / 12`). Its
    /// response is `sin(x)/x` within 0.12 dB through the main lobe and its
    /// null 40 dB deep or more at every rate (measured: 3.75 ips, 10 um,
    /// 44.1 kHz to 768 kHz). A running sum: two adds per sample at any
    /// aperture.
    Boxcar {
        k_end: usize,
        edge: f64,
        inv_norm: f64,
    },
}

/// The oversampling around the core and the gap loss: everything with a
/// latency.
#[derive(Clone, Debug)]
pub(crate) struct Oversampler {
    /// The output rate.
    pub(crate) rate: f64,
    /// Oversampling factor (1: none).
    pub(crate) factor: usize,
    /// Interpolator taps per phase and the taps, phase-major, each phase
    /// oldest input first.
    pub(crate) up_taps: usize,
    pub(crate) up: Arc<[f64]>,
    /// Decimator taps (symmetric low-pass).
    pub(crate) down: Arc<[f64]>,
    /// Output samples from the core's input to the decimated residual: it
    /// lines up with the input this many samples back.
    pub(crate) align: usize,
    /// The gap loss and its centre's delay (the same for every tape layer
    /// at this rate, from the widest aperture any machine has, so a stage's
    /// tape layers line up).
    pub(crate) gap: GapLoss,
    pub(crate) gap_delay: usize,
    /// Output samples from input to output: `align + gap_delay`.
    pub(crate) latency: usize,
    /// Certified `‖D‖₁` of the decimator.
    pub(crate) down_l1: f64,
}

/// Longest gap ring: the moving average's window at 3.072 MHz, 3.75 ips and
/// the widest gap (about 327 samples).
pub(crate) const GAP_RING_MAX: usize = 512;

/// The widest aperture any machine has at `rate`, samples: the widest gap
/// at the slowest speed.
fn widest_aperture(rate: f64) -> f64 {
    use audivane_protocol::{TAPE_MAX_GAP_UM, TAPE_SPEEDS_IPS};
    let slowest = TAPE_SPEEDS_IPS
        .iter()
        .copied()
        .fold(f64::INFINITY, f64::min);
    TAPE_MAX_GAP_UM * 1e-6 / (slowest * 0.0254) * rate
}

/// The gap delay at `rate`: the widest aperture's half, and one.
fn gap_delay_at(rate: f64) -> usize {
    ((0.5 * widest_aperture(rate)).ceil() as usize + 1).min(GAP_RING_MAX / 2 - 1)
}

/// The moving average over `a` samples: `(k_end, edge, 1 / norm)` with
/// its second moment `a² / 12` (module docs, "Gap loss").
fn boxcar(a: f64) -> (usize, f64, f64) {
    let target = a * a / 12.0;
    for k in 1..GAP_RING_MAX {
        let kf = k as f64;
        // `Σ_{0<j<k} 2 j²`.
        let q = (kf - 1.0) * kf * (2.0 * kf - 1.0) / 3.0;
        let edge = (target * (2.0 * kf - 1.0) - q) / (2.0 * kf * kf - 2.0 * target);
        if (0.0..=1.0).contains(&edge) {
            return (k, edge, 1.0 / (2.0 * kf - 1.0 + 2.0 * edge));
        }
    }
    (1, 0.0, 1.0)
}

/// The oversampling factor at `rate`: the smallest power of two putting the
/// core at [`CORE_RATE_HZ`] or more, at most [`MAX_FACTOR`].
pub(crate) fn factor_at(rate: f64) -> usize {
    let core = CORE_RATE_HZ;
    let mut factor = 1;
    while rate * (factor as f64) < core * (1.0 - 1e-9) && factor < MAX_FACTOR {
        factor *= 2;
    }
    factor
}

impl Oversampler {
    /// The oversampling at `rate` with the playback gap `gap` (`(gap_um,
    /// ips)`, `None`: no gap loss).
    pub(crate) fn new(rate: f64, gap: Option<(f64, f64)>) -> Self {
        let factor = factor_at(rate);
        let gap_delay = gap_delay_at(rate);
        let gap_loss = match gap.filter(|&(g, _)| g > 0.0) {
            None => GapLoss::None,
            Some((g, ips)) => {
                let a = g * 1e-6 / (ips * 0.0254) * rate;
                let (k_end, edge, inv_norm) = boxcar(a);
                GapLoss::Boxcar {
                    k_end: k_end.min(gap_delay),
                    edge,
                    inv_norm,
                }
            }
        };
        if factor == 1 {
            // No oversampling: the decimator only moves the core's residual
            // (its step's mean, half a sample late) back onto the sample
            // grid, a full-band half-sample delay; every tape layer at this
            // rate shares its delay.
            let n = 2 * ALIGN_R1;
            let down = lowpass(n, 0.5, 8.0);
            let down_l1 = down.iter().map(|v| v.abs()).sum();
            return Self {
                rate,
                factor,
                up_taps: 1,
                up: Arc::from(vec![1.0]),
                down: down.into(),
                align: ALIGN_R1,
                gap: gap_loss,
                gap_delay,
                latency: ALIGN_R1 + gap_delay,
                down_l1,
            };
        }
        let r = factor;
        let hi = rate * r as f64;
        let pass = (0.4535 * rate).min(BAND_HZ.max(0.5 * (rate - BAND_HZ)));
        let stop = rate - BAND_HZ.min(pass);
        let dw = 2.0 * PI * (stop - pass) / hi;
        let need = ((ATTEN_DB - 8.0) / (2.285 * dw)).ceil() as usize + 1;
        let max_m = (DOWN_MAX / r).min(UP_MAX - 1);
        let m = need.saturating_sub(1).div_ceil(r).clamp(2, max_m);
        let n = m * r + 1;
        let cut = 0.5 * (pass + stop) / hi;
        let beta = crate::window::kaiser_beta_for_attenuation(ATTEN_DB);
        // Interpolator: the plain low-pass, `r` times its gain.
        let lp = lowpass(n, cut, beta);
        let up_taps = m + 1;
        let mut up = vec![0.0; r * up_taps];
        for ph in 0..r {
            for j in 0..up_taps {
                let i = j * r + ph;
                if i < n {
                    up[ph * up_taps + j] = r as f64 * lp[i];
                }
            }
            // Each phase passes DC exactly.
            let s: f64 = up[ph * up_taps..(ph + 1) * up_taps].iter().sum();
            for v in &mut up[ph * up_taps..(ph + 1) * up_taps] {
                *v /= s;
            }
        }
        // Decimator: the low-pass, one tap shorter (its delay half a core
        // sample short: the core answers that late).
        let down = lowpass(n - 1, cut, beta);
        let down_l1 = down.iter().map(|v| v.abs()).sum();
        // Oldest input first, as the ring's window reads.
        for ph in 0..r {
            up[ph * up_taps..(ph + 1) * up_taps].reverse();
        }
        Self {
            rate,
            factor,
            up_taps,
            up: up.into(),
            down: down.into(),
            align: m,
            gap: gap_loss,
            gap_delay,
            latency: m + gap_delay,
            down_l1,
        }
    }

    /// None at `rate` (no oversampling, no gap loss: an inactive test
    /// core).
    #[cfg(test)]
    pub(crate) fn identity(rate: f64) -> Self {
        Self {
            rate,
            factor: 1,
            up_taps: 1,
            up: Arc::from(vec![1.0]),
            down: Arc::from(vec![1.0]),
            align: 0,
            gap: GapLoss::None,
            gap_delay: 0,
            latency: 0,
            down_l1: 1.0,
        }
    }

    /// Whether it changes nothing (no oversampling, no gap loss, no
    /// latency: [`Self::identity`] only).
    pub(crate) fn is_identity(&self) -> bool {
        self.latency == 0
    }

    /// Whether the playback has gap loss.
    pub(crate) fn has_gap(&self) -> bool {
        !matches!(self.gap, GapLoss::None)
    }

    /// `|G(f)|` the music and the distortion leave through (gap loss) at
    /// the output rate.
    pub(crate) fn gap_gain(&self, f: f64) -> f64 {
        let w = 2.0 * PI * f / self.rate;
        match &self.gap {
            GapLoss::None => 1.0,
            &GapLoss::Boxcar {
                k_end,
                edge,
                inv_norm,
            } => {
                let inner: f64 = (1..k_end).map(|k| 2.0 * (w * k as f64).cos()).sum();
                ((1.0 + inner + 2.0 * edge * (w * k_end as f64).cos()) * inv_norm).abs()
            }
        }
    }
}

/// The decimator's alignment without oversampling, output samples.
const ALIGN_R1: usize = 48;

/// The gap stage's state: its input ring and (moving average) running sum.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct GapState {
    ring: [f64; 2 * GAP_RING_MAX],
    pos: usize,
    /// The moving average's inner sum, its compensation and how many of
    /// its terms are not zero (0: the sum is exactly 0, so silence stays
    /// exactly zero).
    sum: f64,
    comp: f64,
    nonzero: usize,
    /// Samples since the sum was last taken afresh from the ring.
    fresh: usize,
}

impl Default for GapState {
    fn default() -> Self {
        Self {
            ring: [0.0; 2 * GAP_RING_MAX],
            pos: 0,
            sum: 0.0,
            comp: 0.0,
            nonzero: 0,
            fresh: 0,
        }
    }
}

impl GapState {
    /// Add `v` to the compensated sum.
    #[inline(always)]
    fn add(&mut self, v: f64) {
        neumaier_add(&mut self.sum, &mut self.comp, v);
    }
}

/// `v` into the compensated sum `(sum, comp)`.
#[inline(always)]
fn neumaier_add(sum: &mut f64, comp: &mut f64, v: f64) {
    let t = *sum + v;
    if sum.abs() >= v.abs() {
        *comp += (*sum - t) + v;
    } else {
        *comp += (v - t) + *sum;
    }
    *sum = t;
}

impl Oversampler {
    /// One sample of the gap stage: `u` (now) in, the gap loss's output
    /// centred `gap_delay` samples back.
    #[inline(always)]
    pub(crate) fn gap_tick(&self, st: &mut GapState, u: f64) -> f64 {
        let d = self.gap_delay;
        if d == 0 {
            return u;
        }
        let len = 2 * d + 1;
        ring_push(&mut st.ring, &mut st.pos, len, u);
        let win = ring_window(&st.ring, st.pos, len);
        match &self.gap {
            GapLoss::None => win[d],
            &GapLoss::Boxcar {
                k_end: k,
                edge,
                inv_norm,
            } => {
                // The window's centre is `win[d]`; the inner terms are
                // `win[d - k + 1..=d + k - 1]`: one enters, one leaves.
                let enter = win[d + k - 1];
                let leave = win[d - k];
                let ends = win[d - k] + win[d + k];
                st.nonzero += usize::from(enter != 0.0);
                st.nonzero -= usize::from(leave != 0.0).min(st.nonzero);
                st.fresh += 1;
                if st.nonzero == 0 {
                    st.sum = 0.0;
                    st.comp = 0.0;
                } else if st.fresh >= len {
                    // Once per window, the sum afresh: a running sum keeps
                    // the rounding of its loud past at that past's scale,
                    // so a decaying tail would otherwise step down one ulp
                    // of it per sample and ring on far past the music.
                    let (mut sum, mut comp) = (0.0, 0.0);
                    for &v in &win[d + 1 - k..d + k] {
                        neumaier_add(&mut sum, &mut comp, v);
                    }
                    st.fresh = 0;
                    st.sum = sum;
                    st.comp = comp;
                } else {
                    st.add(enter);
                    st.add(-leave);
                }
                (st.sum + st.comp + edge * ends) * inv_norm
            }
        }
    }
}

/// A double-written ring: the last `len` values contiguous at
/// `buf[pos + 1..=pos + len]`, oldest first.
#[inline(always)]
pub(crate) fn ring_push(buf: &mut [f64], pos: &mut usize, len: usize, v: f64) {
    *pos = if *pos + 1 >= len { 0 } else { *pos + 1 };
    buf[*pos] = v;
    buf[*pos + len] = v;
}

/// The last `len` values pushed, oldest first.
#[inline(always)]
pub(crate) fn ring_window(buf: &[f64], pos: usize, len: usize) -> &[f64] {
    &buf[pos + 1..pos + 1 + len]
}

/// `Σ a_i b_i`.
#[inline(always)]
pub(crate) fn dot(a: &[f64], b: &[f64]) -> f64 {
    let mut acc = [0.0; 4];
    let (ca, ra) = a.as_chunks::<4>();
    let (cb, rb) = b.as_chunks::<4>();
    for (x, y) in ca.iter().zip(cb) {
        for k in 0..4 {
            acc[k] += x[k] * y[k];
        }
    }
    let mut s = (acc[0] + acc[1]) + (acc[2] + acc[3]);
    for (x, y) in ra.iter().zip(rb) {
        s += x * y;
    }
    s
}
